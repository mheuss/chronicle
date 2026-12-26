//! Daemon settings persisted across restarts.
//!
//! A minimal `key=value` text file at `<base_dir>/settings`. Holds the
//! microphone preference (`mic_enabled`), the capture pause state
//! (`capture_paused`), and the selected whisper-model variant
//! (`whisper_model`). Deliberately not JSON — see the CHR-103 design's
//! Data Architecture and anti-scope.

use crate::limited_log::LimitedLog;
use chronicle_transcription::{DEFAULT_VARIANT, ModelVariant, parse_variant};
use std::collections::BTreeMap;
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;

const SETTINGS_FILE: &str = "settings";
const MIC_KEY: &str = "mic_enabled";
const PAUSED_KEY: &str = "capture_paused";
const WHISPER_MODEL_KEY: &str = "whisper_model";

/// Read all key=value lines into a BTreeMap. A missing file or read failure
/// returns an empty map; malformed lines (no `=`) are silently dropped.
fn read_all(base_dir: &Path) -> BTreeMap<String, String> {
    let Ok(contents) = std::fs::read_to_string(base_dir.join(SETTINGS_FILE)) else {
        return BTreeMap::new();
    };
    let mut map = BTreeMap::new();
    for line in contents.lines() {
        if let Some((key, value)) = line.split_once('=') {
            map.insert(key.trim().to_string(), value.trim().to_string());
        }
    }
    map
}

/// Persist the full key=value map atomically. Removes any stale `.tmp` from a
/// previous crash, creates a fresh `0600` temp file, then renames it over the
/// destination — so the settings file is never group- or world-readable, even
/// briefly.
///
/// Failures are logged here and also returned, so each caller picks its own
/// policy: `write_mic_setting` and `write_capture_paused` ignore the error
/// (their live state already took effect and stays correct for the session),
/// while `write_whisper_model` propagates it — a lost model choice is invisible
/// until the next restart, so it needs a signal the caller can act on.
fn write_all(base_dir: &Path, map: &BTreeMap<String, String>) -> std::io::Result<()> {
    write_all_with(base_dir, map, &WRITE_LOG)
}

/// Limits the settings write's failure lines (ADR-029). A failed write can
/// repeat on every permission tick, which writes the mic setting again.
static WRITE_LOG: LimitedLog = LimitedLog::new(module_path!());

fn write_all_with(
    base_dir: &Path,
    map: &BTreeMap<String, String>,
    limit: &LimitedLog,
) -> std::io::Result<()> {
    let path = base_dir.join(SETTINGS_FILE);
    let tmp = base_dir.join(format!("{SETTINGS_FILE}.tmp"));

    // Remove any temp file a crashed run left behind so `create_new` below
    // always makes a fresh, owner-only file rather than reusing a stale mode.
    let _ = std::fs::remove_file(&tmp);

    let mut body = String::new();
    for (k, v) in map {
        body.push_str(k);
        body.push('=');
        body.push_str(v);
        body.push('\n');
    }

    // Create the temp file `0600` up front. Setting the mode at creation means
    // there is no window where the file is group/world-readable, and no
    // failure path that renames a wrongly-permissioned file into place.
    let write_result = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&tmp)
        .and_then(|mut f| f.write_all(body.as_bytes()));
    if let Err(e) = write_result {
        limit.failed(
            log::Level::Warn,
            format_args!("failed to write settings temp file: {:?}", e.kind()),
        );
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }

    if let Err(e) = std::fs::rename(&tmp, &path) {
        limit.failed(
            log::Level::Warn,
            format_args!("failed to persist settings file: {:?}", e.kind()),
        );
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }

    limit.recovered(format_args!("settings are written again"));
    Ok(())
}

/// Read the persisted microphone setting. A missing file, an unreadable file,
/// a missing key, or an unrecognized value all return `false` (microphone off).
pub fn read_mic_setting(base_dir: &Path) -> bool {
    read_all(base_dir)
        .get(MIC_KEY)
        .map(|v| v == "true")
        .unwrap_or(false)
}

/// Persist the microphone setting. Best-effort: a write failure is logged, not
/// returned — the live toggle has already taken effect. Preserves other keys
/// in the settings file (e.g. `capture_paused`).
pub fn write_mic_setting(base_dir: &Path, on: bool) {
    let mut map = read_all(base_dir);
    map.insert(MIC_KEY.into(), on.to_string());
    let _ = write_all(base_dir, &map);
}

/// Read the persisted capture-paused setting. A missing file, an unreadable
/// file, a missing key, or an unrecognized value all return `false` (not paused).
pub fn read_capture_paused(base_dir: &Path) -> bool {
    read_all(base_dir)
        .get(PAUSED_KEY)
        .map(|v| v == "true")
        .unwrap_or(false)
}

/// Persist the capture-paused setting. Best-effort: a write failure is logged,
/// not returned — the live pause has already taken effect. Preserves other
/// keys in the settings file (e.g. `mic_enabled`).
pub fn write_capture_paused(base_dir: &Path, on: bool) {
    let mut map = read_all(base_dir);
    map.insert(PAUSED_KEY.into(), on.to_string());
    let _ = write_all(base_dir, &map);
}

/// Read the persisted whisper-model variant and validate it against the
/// allow-list in `chronicle-transcription`. Anything not in
/// `SUPPORTED_VARIANTS` — including a missing file, missing key, empty
/// string, or unrecognized value — returns `DEFAULT_VARIANT` ("base").
///
/// The returned [`ModelVariant`] can only hold an allow-listed name, so it
/// is safe to interpolate into a model filename without further sanitization.
pub fn read_whisper_model(base_dir: &Path) -> ModelVariant {
    let raw = read_all(base_dir)
        .get(WHISPER_MODEL_KEY)
        .cloned()
        .unwrap_or_default();
    parse_variant(&raw).unwrap_or(DEFAULT_VARIANT)
}

/// Persist the whisper-model variant. Called by the `run()` event loop ONLY on
/// a successful provision (design AD-10) — the persisted value is always the
/// last variant that actually reached Ready. Takes `ModelVariant` so an
/// un-validated string cannot reach the settings file.
///
/// Unlike the sibling writers this one is NOT best-effort: it returns the I/O
/// error. Their live state is already correct for the session, so a failed
/// persist costs nothing until restart. A failed model persist is different —
/// the swap succeeded and the UI reports the new variant as active, but the
/// daemon would silently fall back to the old one on next start, so the
/// caller has to be able to SEE that rather than have it swallowed here.
///
/// What the caller then does with it is log it — `handle_provision_event`
/// writes an error line and nothing reaches the status cell or the banner.
/// That is a recorded decision, not an oversight (plan Decisions,
/// 2026-08-08), and this sentence used to claim the user was told.
pub fn write_whisper_model(base_dir: &Path, variant: ModelVariant) -> std::io::Result<()> {
    let mut map = read_all(base_dir);
    map.insert(WHISPER_MODEL_KEY.into(), variant.as_str().to_string());
    write_all(base_dir, &map)
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::os::unix::fs::PermissionsExt;
    use tempfile::tempdir;

    #[test]
    fn a_lasting_rename_failure_logs_once_then_its_recovery() {
        let dir = tempfile::tempdir().unwrap();
        let blocker = dir.path().join(SETTINGS_FILE);
        std::fs::create_dir(&blocker).unwrap();
        std::fs::write(blocker.join("keep"), b"x").unwrap();
        let map = BTreeMap::from([("mic".to_string(), "off".to_string())]);
        let limit = LimitedLog::new(module_path!());
        let log = crate::test_log::start();
        for _ in 0..200 {
            assert!(write_all_with(dir.path(), &map, &limit).is_err());
        }
        std::fs::remove_dir_all(&blocker).unwrap();
        write_all_with(dir.path(), &map, &limit).unwrap();
        let lines = log.take();
        let warns = crate::test_log::matching(&lines, log::Level::Warn, "settings");
        assert_eq!(warns.len(), 1, "{lines:#?}");
        assert_eq!(
            warns[0].text,
            "failed to persist settings file: IsADirectory"
        );
        let infos =
            crate::test_log::matching(&lines, log::Level::Info, "settings are written again");
        assert_eq!(infos.len(), 1, "{lines:#?}");
        assert_eq!(
            infos[0].text,
            "settings are written again after 200 failures"
        );
        crate::test_log::assert_no_path(&lines);
    }

    #[test]
    fn a_lasting_write_failure_logs_once_then_its_recovery() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("not-yet");
        let map = BTreeMap::from([("mic".to_string(), "off".to_string())]);
        let limit = LimitedLog::new(module_path!());
        let log = crate::test_log::start();
        for _ in 0..200 {
            assert!(write_all_with(&missing, &map, &limit).is_err());
        }
        std::fs::create_dir(&missing).unwrap();
        write_all_with(&missing, &map, &limit).unwrap();
        let lines = log.take();
        let warns = crate::test_log::matching(&lines, log::Level::Warn, "settings");
        assert_eq!(warns.len(), 1, "{lines:#?}");
        assert_eq!(
            warns[0].text,
            "failed to write settings temp file: NotFound"
        );
        let infos =
            crate::test_log::matching(&lines, log::Level::Info, "settings are written again");
        assert_eq!(infos.len(), 1, "{lines:#?}");
        assert_eq!(
            infos[0].text,
            "settings are written again after 200 failures"
        );
        crate::test_log::assert_no_path(&lines);
    }

    #[test]
    fn read_missing_file_is_false() {
        let dir = tempdir().unwrap();
        assert!(!read_mic_setting(dir.path()));
    }

    #[test]
    fn write_then_read_round_trips() {
        let dir = tempdir().unwrap();
        write_mic_setting(dir.path(), true);
        assert!(read_mic_setting(dir.path()));

        write_mic_setting(dir.path(), false);
        assert!(!read_mic_setting(dir.path()));
    }

    #[test]
    fn read_ignores_unknown_keys_and_garbage() {
        let dir = tempdir().unwrap();
        std::fs::write(dir.path().join("settings"), "other=1\njunk\n").unwrap();
        assert!(!read_mic_setting(dir.path()));
    }

    #[test]
    fn written_file_is_owner_only() {
        let dir = tempdir().unwrap();
        write_mic_setting(dir.path(), true);
        let meta = std::fs::metadata(dir.path().join("settings")).unwrap();
        let mode = meta.permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "settings file should be 0600, got {mode:o}");
    }

    #[test]
    fn write_replaces_stale_temp_file() {
        // A crashed run can leave a `settings.tmp` behind. write_mic_setting
        // must clear it and still produce a correct, owner-only settings file.
        let dir = tempdir().unwrap();
        std::fs::write(dir.path().join("settings.tmp"), "stale garbage").unwrap();

        write_mic_setting(dir.path(), true);

        assert!(read_mic_setting(dir.path()));
        let meta = std::fs::metadata(dir.path().join("settings")).unwrap();
        let mode = meta.permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "settings file should be 0600, got {mode:o}");
    }

    #[test]
    fn writing_capture_paused_preserves_mic_enabled() {
        let dir = tempdir().unwrap();
        write_mic_setting(dir.path(), true);
        write_capture_paused(dir.path(), true);
        assert!(read_mic_setting(dir.path()));
        assert!(read_capture_paused(dir.path()));
    }

    #[test]
    fn writing_mic_enabled_preserves_capture_paused() {
        let dir = tempdir().unwrap();
        write_capture_paused(dir.path(), true);
        write_mic_setting(dir.path(), true);
        assert!(read_capture_paused(dir.path()));
        assert!(read_mic_setting(dir.path()));
    }

    #[test]
    fn both_keys_round_trip_independently() {
        let dir = tempdir().unwrap();
        write_mic_setting(dir.path(), true);
        write_capture_paused(dir.path(), false);
        write_mic_setting(dir.path(), false);
        write_capture_paused(dir.path(), true);
        assert!(!read_mic_setting(dir.path()));
        assert!(read_capture_paused(dir.path()));
    }

    #[test]
    fn capture_paused_missing_returns_false() {
        let dir = tempdir().unwrap();
        write_mic_setting(dir.path(), true);
        assert!(!read_capture_paused(dir.path()));
    }

    #[test]
    fn settings_file_remains_0600_after_multi_key_write() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempdir().unwrap();
        write_mic_setting(dir.path(), true);
        write_capture_paused(dir.path(), true);
        let meta = std::fs::metadata(dir.path().join("settings")).unwrap();
        let mode = meta.permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "settings file should be 0600, got {mode:o}");
    }

    #[test]
    fn write_multi_key_replaces_stale_temp_file() {
        // A crashed run can leave a `settings.tmp` behind. The multi-key writer
        // must clear it (just like the single-key writer used to) and still
        // produce a correct, owner-only settings file with both keys preserved.
        use std::os::unix::fs::PermissionsExt;
        let dir = tempdir().unwrap();
        std::fs::write(dir.path().join("settings.tmp"), "stale garbage").unwrap();
        write_mic_setting(dir.path(), true);
        write_capture_paused(dir.path(), true);
        assert!(read_mic_setting(dir.path()));
        assert!(read_capture_paused(dir.path()));
        let meta = std::fs::metadata(dir.path().join("settings")).unwrap();
        let mode = meta.permissions().mode() & 0o777;
        assert_eq!(
            mode, 0o600,
            "settings file should be 0600 after stale-tmp recovery, got {mode:o}"
        );
    }

    #[test]
    fn read_ignores_malformed_lines_and_unknown_keys() {
        // Lines with no `=` separator and unknown keys must be silently
        // ignored — readers fall back to the per-key default (false).
        let dir = tempdir().unwrap();
        std::fs::write(
            dir.path().join("settings"),
            "this-line-has-no-equals\nunknown_key=true\nmic_enabled=true\n",
        )
        .unwrap();
        assert!(read_mic_setting(dir.path()), "known key still readable");
        assert!(
            !read_capture_paused(dir.path()),
            "missing key reads as false"
        );
    }

    #[test]
    fn read_whisper_model_missing_file_returns_default() {
        let dir = tempdir().unwrap();
        assert_eq!(read_whisper_model(dir.path()).as_str(), "base");
    }

    #[test]
    fn read_whisper_model_round_trips_allow_listed_value() {
        let dir = tempdir().unwrap();
        std::fs::write(dir.path().join(SETTINGS_FILE), "whisper_model=small\n").unwrap();
        assert_eq!(read_whisper_model(dir.path()).as_str(), "small");
    }

    #[test]
    fn read_whisper_model_empty_value_returns_default() {
        let dir = tempdir().unwrap();
        std::fs::write(dir.path().join(SETTINGS_FILE), "whisper_model=\n").unwrap();
        assert_eq!(read_whisper_model(dir.path()).as_str(), "base");
    }

    #[test]
    fn read_whisper_model_unknown_value_returns_default() {
        // Settings file edited by hand with a typo — fall back to default
        // rather than carry an unknown variant through to the path layer.
        let dir = tempdir().unwrap();
        std::fs::write(dir.path().join(SETTINGS_FILE), "whisper_model=tiny\n").unwrap();
        assert_eq!(read_whisper_model(dir.path()).as_str(), "base");
    }

    #[test]
    fn read_whisper_model_traversal_attempt_returns_default() {
        let dir = tempdir().unwrap();
        std::fs::write(
            dir.path().join(SETTINGS_FILE),
            "whisper_model=../../etc/passwd\n",
        )
        .unwrap();
        assert_eq!(read_whisper_model(dir.path()).as_str(), "base");
    }

    #[test]
    fn read_whisper_model_preserves_other_keys() {
        // mic_enabled and capture_paused must still parse normally when
        // whisper_model coexists.
        let dir = tempdir().unwrap();
        std::fs::write(
            dir.path().join(SETTINGS_FILE),
            "mic_enabled=true\nwhisper_model=medium\ncapture_paused=false\n",
        )
        .unwrap();
        assert!(read_mic_setting(dir.path()));
        assert_eq!(read_whisper_model(dir.path()).as_str(), "medium");
        assert!(!read_capture_paused(dir.path()));
    }

    #[test]
    fn write_whisper_model_round_trips() {
        let dir = tempdir().unwrap();
        write_whisper_model(dir.path(), parse_variant("small").unwrap()).unwrap();
        assert_eq!(read_whisper_model(dir.path()).as_str(), "small");
    }

    #[test]
    fn write_whisper_model_preserves_other_keys() {
        let dir = tempdir().unwrap();
        write_mic_setting(dir.path(), true);
        write_whisper_model(dir.path(), parse_variant("medium").unwrap()).unwrap();
        assert!(read_mic_setting(dir.path()));
        assert_eq!(read_whisper_model(dir.path()).as_str(), "medium");
    }

    #[test]
    fn write_whisper_model_reports_write_failure() {
        // A base_dir that does not exist makes the temp-file create fail. This
        // is the failure the model-swap path has to be able to see: the swap
        // itself succeeded, so only a returned error stops the daemon from
        // claiming a choice that will not survive the next restart.
        let dir = tempdir().unwrap();
        let missing = dir.path().join("no-such-subdir");
        let err = write_whisper_model(&missing, parse_variant("small").unwrap())
            .expect_err("writing into a missing directory must fail");
        assert_eq!(err.kind(), std::io::ErrorKind::NotFound);
    }

    #[test]
    fn best_effort_writers_stay_silent_on_failure() {
        // The mic and pause writers keep their `()` signature on purpose —
        // their live state already took effect, so a failed persist is logged,
        // not surfaced. Pinned here so making write_all fallible cannot leak
        // an error or a panic into them.
        let dir = tempdir().unwrap();
        let missing = dir.path().join("no-such-subdir");
        write_mic_setting(&missing, true);
        write_capture_paused(&missing, true);
        assert!(!read_mic_setting(&missing));
        assert!(!read_capture_paused(&missing));
    }
}
