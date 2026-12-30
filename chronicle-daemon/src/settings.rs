//! Daemon settings persisted across restarts.
//!
//! A minimal `key=value` text file at `<base_dir>/settings`. Holds the
//! microphone preference (`mic_enabled`), the capture pause state
//! (`capture_paused`), the selected whisper-model variant
//! (`whisper_model`), and the excluded app list (`excluded_apps`,
//! `excluded_apps_seeded`). Deliberately not JSON — see the CHR-103 design's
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
#[cfg_attr(not(test), expect(dead_code, reason = "no caller outside tests yet"))]
const EXCLUDED_KEY: &str = "excluded_apps";
#[cfg_attr(not(test), expect(dead_code, reason = "no caller outside tests yet"))]
const SEEDED_KEY: &str = "excluded_apps_seeded";

#[cfg_attr(not(test), expect(dead_code, reason = "no caller outside tests yet"))]
pub const MAX_EXCLUDED_APPS: usize = 64;

/// Verified in the CHR-287 spike (design section 4.4).
#[cfg_attr(not(test), expect(dead_code, reason = "no caller outside tests yet"))]
pub const DEFAULT_EXCLUDED_APPS: &[&str] = &[
    "com.apple.Passwords",
    "com.apple.keychainaccess",
    "com.1password.1password",
    "com.bitwarden.desktop",
    "me.proton.pass.electron",
];

/// Read all key=value lines into a BTreeMap. A missing file is an empty map.
/// Any other read failure is returned. Malformed lines (no `=`) are dropped.
fn read_all(base_dir: &Path) -> std::io::Result<BTreeMap<String, String>> {
    Ok(read_file(base_dir)?.map(parse).unwrap_or_default())
}

/// The settings file's text, or `None` when there is no file.
fn read_file(base_dir: &Path) -> std::io::Result<Option<String>> {
    match std::fs::read_to_string(base_dir.join(SETTINGS_FILE)) {
        Ok(contents) => Ok(Some(contents)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

fn parse(contents: String) -> BTreeMap<String, String> {
    let mut map = BTreeMap::new();
    for line in contents.lines() {
        if let Some((key, value)) = line.split_once('=') {
            map.insert(key.trim().to_string(), value.trim().to_string());
        }
    }
    map
}

/// The map to write over, or the read error when the file exists but can't be
/// read. Writing then would replace keys this process never saw.
fn read_for_write(base_dir: &Path) -> std::io::Result<BTreeMap<String, String>> {
    read_all(base_dir).inspect_err(|e| {
        WRITE_LOG.failed(
            log::Level::Warn,
            format_args!(
                "not writing settings: the file can't be read: {:?}",
                e.kind()
            ),
        );
    })
}

/// Persist the full key=value map atomically. Removes any stale `.tmp` from a
/// previous crash, creates a fresh `0600` temp file, then renames it over the
/// destination — so the settings file is never group- or world-readable, even
/// briefly.
///
/// Failures are logged here and also returned, so each caller picks its own
/// policy: `write_mic_setting` and `write_capture_paused` ignore the error
/// (their live state already took effect and stays correct for the session),
/// while `write_whisper_model` and `write_excluded_apps` propagate it, since
/// their callers have to report a choice that didn't persist.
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
        .unwrap_or_default()
        .get(MIC_KEY)
        .map(|v| v == "true")
        .unwrap_or(false)
}

/// Persist the microphone setting. Best-effort: a write failure is logged, not
/// returned — the live toggle has already taken effect. Preserves other keys
/// in the settings file (e.g. `capture_paused`). Writes nothing when the file
/// exists but can't be read.
pub fn write_mic_setting(base_dir: &Path, on: bool) {
    let Ok(mut map) = read_for_write(base_dir) else {
        return;
    };
    map.insert(MIC_KEY.into(), on.to_string());
    let _ = write_all(base_dir, &map);
}

/// Read the persisted capture-paused setting. A missing file, an unreadable
/// file, a missing key, or an unrecognized value all return `false` (not paused).
pub fn read_capture_paused(base_dir: &Path) -> bool {
    read_all(base_dir)
        .unwrap_or_default()
        .get(PAUSED_KEY)
        .map(|v| v == "true")
        .unwrap_or(false)
}

/// Persist the capture-paused setting. Best-effort: a write failure is logged,
/// not returned — the live pause has already taken effect. Preserves other
/// keys in the settings file (e.g. `mic_enabled`). Writes nothing when the
/// file exists but can't be read.
pub fn write_capture_paused(base_dir: &Path, on: bool) {
    let Ok(mut map) = read_for_write(base_dir) else {
        return;
    };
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
        .unwrap_or_default()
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
/// Unlike `write_mic_setting` and `write_capture_paused`, this one is NOT
/// best-effort: it returns the I/O error. Their live state is already
/// correct for the session, so a failed persist costs nothing until restart.
/// A failed model persist is different — the swap succeeded and the UI
/// reports the new variant as active, but the daemon would silently fall back
/// to the old one on next start, so the caller has to be able to SEE that
/// rather than have it swallowed here.
///
/// What the caller then does with it is log it — `handle_provision_event`
/// writes an error line and nothing reaches the status cell or the banner.
/// That is a recorded decision, not an oversight (plan Decisions,
/// 2026-08-08), and this sentence used to claim the user was told.
pub fn write_whisper_model(base_dir: &Path, variant: ModelVariant) -> std::io::Result<()> {
    let mut map = read_for_write(base_dir)?;
    map.insert(WHISPER_MODEL_KEY.into(), variant.as_str().to_string());
    write_all(base_dir, &map)
}

/// A bundle id the excluded list accepts: 1 to 255 ASCII letters, digits,
/// `.`, `-` or `_`, and never ChronicleUI's own id.
#[cfg_attr(not(test), expect(dead_code, reason = "no caller outside tests yet"))]
pub fn validate_bundle_id(id: &str) -> bool {
    (1..=255).contains(&id.len())
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_'))
        && id != chronicle_capture::engine::UI_BUNDLE_ID
}

#[derive(Debug, PartialEq, Eq)]
#[cfg_attr(not(test), expect(dead_code, reason = "no caller outside tests yet"))]
pub enum ExcludedRead {
    /// No settings file yet.
    FirstRun,
    Read {
        ids: Vec<String>,
        seeded: bool,
        /// Stored ids that failed validation and were left out.
        dropped: usize,
    },
}

/// Read the excluded list. A file that exists but can't be read is an error,
/// not an empty list.
#[cfg_attr(not(test), expect(dead_code, reason = "no caller outside tests yet"))]
pub fn read_excluded_apps(base_dir: &Path) -> std::io::Result<ExcludedRead> {
    let Some(contents) = read_file(base_dir)? else {
        return Ok(ExcludedRead::FirstRun);
    };
    let map = parse(contents);
    let mut ids = Vec::new();
    let mut dropped = 0;
    for id in map
        .get(EXCLUDED_KEY)
        .map(String::as_str)
        .unwrap_or("")
        .split(',')
    {
        let id = id.trim();
        if id.is_empty() {
            continue;
        }
        if validate_bundle_id(id) {
            ids.push(id.to_string());
        } else {
            dropped += 1;
        }
    }
    Ok(ExcludedRead::Read {
        ids,
        seeded: map.get(SEEDED_KEY).is_some_and(|v| v == "true"),
        dropped,
    })
}

/// Store `ids` sorted, deduplicated and capped at `MAX_EXCLUDED_APPS`, with
/// the seeded marker set or removed. Returns the stored list.
#[cfg_attr(not(test), expect(dead_code, reason = "no caller outside tests yet"))]
pub fn write_excluded_apps(
    base_dir: &Path,
    ids: &[String],
    seeded: bool,
) -> std::io::Result<Vec<String>> {
    let mut list = ids.to_vec();
    list.sort();
    list.dedup();
    list.truncate(MAX_EXCLUDED_APPS);
    write_list(base_dir, &list, seeded)?;
    Ok(list)
}

#[cfg_attr(not(test), expect(dead_code, reason = "no caller outside tests yet"))]
fn write_list(base_dir: &Path, list: &[String], seeded: bool) -> std::io::Result<()> {
    let mut map = read_for_write(base_dir)?;
    map.insert(EXCLUDED_KEY.into(), list.join(","));
    if seeded {
        map.insert(SEEDED_KEY.into(), "true".into());
    } else {
        map.remove(SEEDED_KEY);
    }
    write_all(base_dir, &map)
}

/// Add the default ids once per install, then set the marker. Returns the list
/// after seeding. Writes only when the marker was missing.
#[cfg_attr(not(test), expect(dead_code, reason = "no caller outside tests yet"))]
pub fn seed_excluded_apps(base_dir: &Path) -> std::io::Result<Vec<String>> {
    let (mut list, seeded) = match read_excluded_apps(base_dir)? {
        ExcludedRead::FirstRun => (Vec::new(), false),
        ExcludedRead::Read { ids, seeded, .. } => (ids, seeded),
    };
    list.sort();
    list.dedup();
    if seeded {
        return Ok(list);
    }
    if list.len() > MAX_EXCLUDED_APPS {
        write_list(base_dir, &list, true)?;
        let missing = DEFAULT_EXCLUDED_APPS
            .iter()
            .filter(|id| !list.iter().any(|have| have == *id))
            .count();
        if missing > 0 {
            log_skipped_defaults(missing);
        }
        return Ok(list);
    }
    let mut skipped = 0;
    for id in DEFAULT_EXCLUDED_APPS {
        if list.iter().any(|have| have == id) {
            continue;
        }
        if list.len() < MAX_EXCLUDED_APPS {
            list.push((*id).to_string());
        } else {
            skipped += 1;
        }
    }
    let stored = write_excluded_apps(base_dir, &list, true)?;
    if skipped > 0 {
        log_skipped_defaults(skipped);
    }
    Ok(stored)
}

#[cfg_attr(not(test), expect(dead_code, reason = "no caller outside tests yet"))]
#[expect(
    clippy::disallowed_macros,
    reason = "once per install: it follows the write that sets the seeded marker"
)]
fn log_skipped_defaults(count: usize) {
    log::info!("excluded app list is full; skipped {count} default apps");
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

    /// Writes `contents` as the settings file, then makes it unreadable.
    fn unreadable_settings(dir: &Path, contents: &str) -> std::path::PathBuf {
        let path = dir.join(SETTINGS_FILE);
        std::fs::write(&path, contents).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o000)).unwrap();
        path
    }

    fn contents_after_restoring(path: &Path) -> String {
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)).unwrap();
        std::fs::read_to_string(path).unwrap()
    }

    fn ids(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn validate_bundle_id_accepts_letters_digits_dot_dash_underscore() {
        assert!(validate_bundle_id("com.Example-App_2"));
        assert!(validate_bundle_id("a"));
        assert!(validate_bundle_id(&"a".repeat(255)));
    }

    #[test]
    fn validate_bundle_id_refuses_empty_long_comma_and_chronicle_ui() {
        assert!(!validate_bundle_id(""));
        assert!(!validate_bundle_id(&"a".repeat(256)));
        assert!(!validate_bundle_id("com.a,com.b"));
        assert!(!validate_bundle_id("com.a b"));
        assert!(!validate_bundle_id("com.a=b"));
        assert!(!validate_bundle_id("com.\u{e9}t\u{e9}"));
        assert!(!validate_bundle_id(chronicle_capture::engine::UI_BUNDLE_ID));
    }

    #[test]
    fn read_excluded_apps_missing_file_is_first_run() {
        let dir = tempdir().unwrap();
        assert_eq!(
            read_excluded_apps(dir.path()).unwrap(),
            ExcludedRead::FirstRun
        );
    }

    #[test]
    fn read_excluded_apps_unreadable_file_is_an_error() {
        let dir = tempdir().unwrap();
        let path = unreadable_settings(dir.path(), "excluded_apps=com.a\n");
        let err = read_excluded_apps(dir.path()).expect_err("an unreadable file is an error");
        assert_eq!(err.kind(), std::io::ErrorKind::PermissionDenied);
        contents_after_restoring(&path);
    }

    #[test]
    fn read_excluded_apps_drops_invalid_ids() {
        let dir = tempdir().unwrap();
        std::fs::write(
            dir.path().join(SETTINGS_FILE),
            "excluded_apps=com.a,bad id,com.b,,dev.heuss.chronicle.ui\nexcluded_apps_seeded=true\n",
        )
        .unwrap();
        assert_eq!(
            read_excluded_apps(dir.path()).unwrap(),
            ExcludedRead::Read {
                ids: ids(&["com.a", "com.b"]),
                seeded: true,
                dropped: 2,
            }
        );
    }

    #[test]
    fn write_excluded_apps_sorts_dedups_and_keeps_other_keys() {
        let dir = tempdir().unwrap();
        write_mic_setting(dir.path(), true);
        let stored =
            write_excluded_apps(dir.path(), &ids(&["com.b", "com.a", "com.b"]), true).unwrap();
        assert_eq!(stored, ids(&["com.a", "com.b"]));
        assert!(read_mic_setting(dir.path()));
        assert_eq!(
            read_excluded_apps(dir.path()).unwrap(),
            ExcludedRead::Read {
                ids: ids(&["com.a", "com.b"]),
                seeded: true,
                dropped: 0,
            }
        );
    }

    #[test]
    fn write_excluded_apps_then_read_returns_the_list() {
        let dir = tempdir().unwrap();
        write_excluded_apps(dir.path(), &ids(&["com.a"]), false).unwrap();
        assert_eq!(
            read_excluded_apps(dir.path()).unwrap(),
            ExcludedRead::Read {
                ids: ids(&["com.a"]),
                seeded: false,
                dropped: 0,
            }
        );
        write_excluded_apps(dir.path(), &[], true).unwrap();
        assert_eq!(
            read_excluded_apps(dir.path()).unwrap(),
            ExcludedRead::Read {
                ids: Vec::new(),
                seeded: true,
                dropped: 0,
            }
        );
    }

    #[test]
    fn write_excluded_apps_reports_write_failure() {
        let dir = tempdir().unwrap();
        let missing = dir.path().join("no-such-subdir");
        let err = write_excluded_apps(&missing, &ids(&["com.a"]), true)
            .expect_err("writing into a missing directory must fail");
        assert_eq!(err.kind(), std::io::ErrorKind::NotFound);
    }

    #[test]
    fn default_excluded_apps_are_the_five_verified_ids() {
        assert_eq!(
            DEFAULT_EXCLUDED_APPS,
            &[
                "com.apple.Passwords",
                "com.apple.keychainaccess",
                "com.1password.1password",
                "com.bitwarden.desktop",
                "me.proton.pass.electron",
            ]
        );
        assert!(
            DEFAULT_EXCLUDED_APPS
                .iter()
                .all(|id| validate_bundle_id(id))
        );
    }

    fn sorted_defaults() -> Vec<String> {
        let mut d = ids(DEFAULT_EXCLUDED_APPS);
        d.sort();
        d
    }

    #[test]
    fn seed_adds_defaults_once_and_sets_the_marker() {
        let dir = tempdir().unwrap();
        assert_eq!(seed_excluded_apps(dir.path()).unwrap(), sorted_defaults());
        let ExcludedRead::Read { seeded, .. } = read_excluded_apps(dir.path()).unwrap() else {
            panic!("the seed writes the file");
        };
        assert!(seeded);

        let fewer = &sorted_defaults()[1..];
        write_excluded_apps(dir.path(), fewer, true).unwrap();
        assert_eq!(seed_excluded_apps(dir.path()).unwrap(), fewer.to_vec());
    }

    #[test]
    fn seed_keeps_an_emptied_list_empty() {
        let dir = tempdir().unwrap();
        std::fs::write(
            dir.path().join(SETTINGS_FILE),
            "excluded_apps=\nexcluded_apps_seeded=true\n",
        )
        .unwrap();
        assert_eq!(
            seed_excluded_apps(dir.path()).unwrap(),
            Vec::<String>::new()
        );
    }

    #[test]
    fn seed_merges_defaults_with_existing_ids() {
        let dir = tempdir().unwrap();
        std::fs::write(
            dir.path().join(SETTINGS_FILE),
            "excluded_apps=org.user.app,com.bitwarden.desktop\n",
        )
        .unwrap();
        let mut want = sorted_defaults();
        want.push("org.user.app".into());
        want.sort();
        assert_eq!(seed_excluded_apps(dir.path()).unwrap(), want);
    }

    #[test]
    fn seed_never_drops_a_user_id_to_fit_the_cap() {
        let dir = tempdir().unwrap();
        let user: Vec<String> = (0..MAX_EXCLUDED_APPS - 1)
            .map(|i| format!("org.user.app{i:02}"))
            .collect();
        write_excluded_apps(dir.path(), &user, false).unwrap();
        let seeded = seed_excluded_apps(dir.path()).unwrap();
        assert_eq!(seeded.len(), MAX_EXCLUDED_APPS);
        assert!(user.iter().all(|id| seeded.contains(id)));

        let over: Vec<String> = (0..MAX_EXCLUDED_APPS + 6)
            .map(|i| format!("org.user.app{i:02}"))
            .collect();
        std::fs::write(
            dir.path().join(SETTINGS_FILE),
            format!("excluded_apps={}\n", over.join(",")),
        )
        .unwrap();
        assert_eq!(seed_excluded_apps(dir.path()).unwrap(), over);
        let ExcludedRead::Read {
            ids: stored,
            seeded,
            ..
        } = read_excluded_apps(dir.path()).unwrap()
        else {
            panic!("the seed writes the file");
        };
        assert_eq!(stored, over);
        assert!(seeded);
    }

    #[test]
    fn seed_with_a_full_list_adds_no_defaults_and_sets_the_marker() {
        let dir = tempdir().unwrap();
        let full: Vec<String> = (0..MAX_EXCLUDED_APPS)
            .map(|i| format!("org.user.app{i:02}"))
            .collect();
        write_excluded_apps(dir.path(), &full, false).unwrap();
        assert_eq!(seed_excluded_apps(dir.path()).unwrap(), full);
        let ExcludedRead::Read { seeded, .. } = read_excluded_apps(dir.path()).unwrap() else {
            panic!("the file exists");
        };
        assert!(seeded);
    }

    #[test]
    fn a_seeded_list_is_not_written_again() {
        let dir = tempdir().unwrap();
        seed_excluded_apps(dir.path()).unwrap();
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o500)).unwrap();
        let again = seed_excluded_apps(dir.path());
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        assert_eq!(again.unwrap(), sorted_defaults());
    }

    #[test]
    fn seed_sorts_and_dedups_a_hand_edited_list() {
        let dir = tempdir().unwrap();
        std::fs::write(
            dir.path().join(SETTINGS_FILE),
            "excluded_apps=org.b, org.a,org.b\n",
        )
        .unwrap();
        let mut want = sorted_defaults();
        want.extend(ids(&["org.a", "org.b"]));
        want.sort();
        assert_eq!(seed_excluded_apps(dir.path()).unwrap(), want);
    }

    #[test]
    fn seed_counts_room_after_dropping_duplicates() {
        let dir = tempdir().unwrap();
        let mut stored: Vec<String> = (0..MAX_EXCLUDED_APPS - 1)
            .map(|i| format!("org.user.app{i:02}"))
            .collect();
        stored.push("org.user.app00".into());
        std::fs::write(
            dir.path().join(SETTINGS_FILE),
            format!("excluded_apps={}\n", stored.join(",")),
        )
        .unwrap();
        let seeded = seed_excluded_apps(dir.path()).unwrap();
        assert_eq!(seeded.len(), MAX_EXCLUDED_APPS);
        assert!(seeded.contains(&DEFAULT_EXCLUDED_APPS[0].to_string()));
    }

    #[test]
    fn seed_returns_a_sorted_list_from_every_path() {
        let dir = tempdir().unwrap();
        let mut over: Vec<String> = (0..MAX_EXCLUDED_APPS + 2)
            .map(|i| format!("org.user.app{i:02}"))
            .collect();
        over.reverse();
        std::fs::write(
            dir.path().join(SETTINGS_FILE),
            format!("excluded_apps={}\n", over.join(",")),
        )
        .unwrap();
        let mut want = over.clone();
        want.sort();
        assert_eq!(seed_excluded_apps(dir.path()).unwrap(), want);

        std::fs::write(
            dir.path().join(SETTINGS_FILE),
            "excluded_apps=org.b,org.a\nexcluded_apps_seeded=true\n",
        )
        .unwrap();
        assert_eq!(
            seed_excluded_apps(dir.path()).unwrap(),
            ids(&["org.a", "org.b"])
        );
    }

    #[test]
    fn excluded_apps_list_is_capped_at_64() {
        let dir = tempdir().unwrap();
        let many: Vec<String> = (0..70).map(|i| format!("org.user.app{i:02}")).collect();
        let stored = write_excluded_apps(dir.path(), &many, true).unwrap();
        assert_eq!(MAX_EXCLUDED_APPS, 64);
        assert_eq!(stored, many[..64].to_vec());
    }

    #[test]
    fn a_mic_write_refuses_to_overwrite_an_unreadable_file() {
        let dir = tempdir().unwrap();
        let path = unreadable_settings(dir.path(), "excluded_apps=com.a\n");
        write_mic_setting(dir.path(), true);
        assert_eq!(contents_after_restoring(&path), "excluded_apps=com.a\n");
    }

    #[test]
    fn a_pause_write_refuses_to_overwrite_an_unreadable_file() {
        let dir = tempdir().unwrap();
        let path = unreadable_settings(dir.path(), "excluded_apps=com.a\n");
        write_capture_paused(dir.path(), true);
        assert_eq!(contents_after_restoring(&path), "excluded_apps=com.a\n");
    }

    #[test]
    fn a_model_write_refuses_to_overwrite_an_unreadable_file() {
        let dir = tempdir().unwrap();
        let path = unreadable_settings(dir.path(), "excluded_apps=com.a\n");
        let err = write_whisper_model(dir.path(), parse_variant("small").unwrap())
            .expect_err("an unreadable file is not overwritten");
        assert_eq!(err.kind(), std::io::ErrorKind::PermissionDenied);
        assert_eq!(contents_after_restoring(&path), "excluded_apps=com.a\n");
    }

    #[test]
    fn an_excluded_apps_write_refuses_to_overwrite_an_unreadable_file() {
        let dir = tempdir().unwrap();
        let path = unreadable_settings(dir.path(), "mic_enabled=true\n");
        let err = write_excluded_apps(dir.path(), &ids(&["com.b"]), true)
            .expect_err("an unreadable file is not overwritten");
        assert_eq!(err.kind(), std::io::ErrorKind::PermissionDenied);
        assert_eq!(contents_after_restoring(&path), "mic_enabled=true\n");
    }
}
