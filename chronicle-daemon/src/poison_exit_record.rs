//! Records poison exits across relaunches, keyed by build and boot session.
//! After `POISON_EXIT_BUDGET` of them in the window, a Mac that keeps
//! poisoning capture comes up held (ADR-034).

#![allow(
    clippy::disallowed_macros,
    reason = "at most one line per failure kind per process: one read failure, one failure to record, one failed clear"
)]

use std::io::Write as _;
use std::os::unix::fs::{OpenOptionsExt as _, PermissionsExt as _};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

/// The record's file name in the data root, beside `ipc.sock`.
pub(crate) const RECORD_NAME: &str = "poison-exits.json";
/// How long an append keeps an entry.
pub(crate) const POISON_EXIT_WINDOW: Duration = Duration::from_secs(10 * 60);
const RECORD_VERSION: u32 = 1;

/// Why the process exits for a fresh one.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum PoisonReason {
    StartPoisoned,
    StopPoisoned,
}

/// Tells one daemon build from another. Dev builds share build number 0, so
/// the executable's size and modification time tell them apart.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct BuildKey {
    pkg_version: String,
    build_number: String,
    exe_size: u64,
    exe_mtime_ns: u64,
}

impl BuildKey {
    /// `None` when the executable's size or modification time can't be read.
    pub(crate) fn current() -> Option<Self> {
        let meta = std::fs::metadata(std::env::current_exe().ok()?).ok()?;
        let mtime = meta.modified().ok()?.duration_since(UNIX_EPOCH).ok()?;
        Some(Self {
            pkg_version: env!("CARGO_PKG_VERSION").to_owned(),
            build_number: env!("CHRONICLE_BUILD_NUMBER").to_owned(),
            exe_size: meta.len(),
            exe_mtime_ns: u64::try_from(mtime.as_nanos()).ok()?,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
struct Entry {
    at_unix_ms: u64,
    reason: PoisonReason,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Record {
    version: u32,
    build: BuildKey,
    boot_session: String,
    exits: Vec<Entry>,
}

/// Records a poison exit before its exit watchdog starts.
pub(crate) trait PoisonExitSink: Send + Sync {
    fn record(&self, reason: PoisonReason);
}

type Clock = Box<dyn Fn() -> Option<u64> + Send + Sync>;

/// The record file for this build and boot session. It writes at most one
/// entry per process.
pub(crate) struct PoisonExitFile {
    path: PathBuf,
    build: Option<BuildKey>,
    boot: Option<String>,
    now_ms: Clock,
    recorded: AtomicBool,
    read_failure_logged: AtomicBool,
}

impl PoisonExitFile {
    pub(crate) fn new(path: PathBuf, build: Option<BuildKey>, boot: Option<String>) -> Self {
        Self {
            path,
            build,
            boot,
            now_ms: Box::new(wall_ms),
            recorded: AtomicBool::new(false),
            read_failure_logged: AtomicBool::new(false),
        }
    }

    #[cfg(test)]
    fn with_clock(mut self, now_ms: impl Fn() -> Option<u64> + Send + Sync + 'static) -> Self {
        self.now_ms = Box::new(now_ms);
        self
    }

    /// Log a read failure once per process. The line holds no path, because
    /// the system log stores every line in plain text (ADR-020).
    fn note_read_failure(&self, what: &str, e: &str) {
        if !self.read_failure_logged.swap(true, Ordering::AcqRel) {
            log::error!("poison-exit record {what}: {e}");
        }
    }
}

impl PoisonExitSink for PoisonExitFile {
    fn record(&self, reason: PoisonReason) {
        if self.recorded.swap(true, Ordering::AcqRel) {
            return;
        }
        let (Some(build), Some(boot), Some(now)) = (&self.build, &self.boot, (self.now_ms)())
        else {
            log::error!(
                "poison exit not recorded: the build key, boot session or clock can't be read"
            );
            return;
        };
        let old = match read(&self.path) {
            Ok(old) => old,
            Err(e) => {
                self.note_read_failure("unreadable, starting over", &e);
                None
            }
        };
        let rec = appended(old, build, boot, now, reason);
        if let Err(e) = write(&self.path, &rec) {
            log::error!("poison exit not recorded: {e}");
        }
    }
}

fn wall_ms() -> Option<u64> {
    u64::try_from(
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .ok()?
            .as_millis(),
    )
    .ok()
}

/// An entry dated after `now_ms` is out, so a clock that moved back drops it.
fn in_window(e: &Entry, now_ms: u64) -> bool {
    let window = u64::try_from(POISON_EXIT_WINDOW.as_millis()).unwrap_or(u64::MAX);
    e.at_unix_ms <= now_ms && now_ms - e.at_unix_ms <= window
}

fn same_key(rec: &Record, build: &BuildKey, boot: &str) -> bool {
    rec.version == RECORD_VERSION && rec.build == *build && rec.boot_session == boot
}

/// A record for another build, boot session or version starts over.
fn appended(
    old: Option<Record>,
    build: &BuildKey,
    boot: &str,
    now_ms: u64,
    reason: PoisonReason,
) -> Record {
    let mut exits = match old {
        Some(rec) if same_key(&rec, build, boot) => rec.exits,
        _ => Vec::new(),
    };
    exits.retain(|e| in_window(e, now_ms));
    exits.push(Entry {
        at_unix_ms: now_ms,
        reason,
    });
    Record {
        version: RECORD_VERSION,
        build: build.clone(),
        boot_session: boot.to_owned(),
        exits,
    }
}

/// `Ok(None)` for a missing file. `Err` for a file that can't be read or parsed.
fn read(path: &Path) -> Result<Option<Record>, String> {
    match std::fs::read(path) {
        Ok(bytes) => serde_json::from_slice(&bytes)
            .map(Some)
            .map_err(|e| format!("unparsable: {e}")),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.to_string()),
    }
}

/// Write through a 0600 temp file and a rename. A reader never sees half a record.
fn write(path: &Path, rec: &Record) -> std::io::Result<()> {
    let tmp = path.with_extension("json.tmp");
    let bytes = serde_json::to_vec(rec).map_err(std::io::Error::other)?;
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(&tmp)?;
    file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
    file.write_all(&bytes)?;
    file.sync_all()?;
    std::fs::rename(&tmp, path)
}

/// This many entries in the window, for one build and boot session, hold capture.
pub(crate) const POISON_EXIT_BUDGET: usize = 3;

fn spent(rec: &Record, build: &BuildKey, boot: &str, now_ms: u64) -> bool {
    same_key(rec, build, boot)
        && rec.exits.iter().filter(|e| in_window(e, now_ms)).count() >= POISON_EXIT_BUDGET
}

impl PoisonExitFile {
    /// True when this build and boot session have `POISON_EXIT_BUDGET` entries
    /// in the window. A record that can't be read never holds.
    pub(crate) fn budget_spent(&self) -> bool {
        let (Some(build), Some(boot), Some(now)) = (&self.build, &self.boot, (self.now_ms)())
        else {
            return false;
        };
        match read(&self.path) {
            Ok(Some(rec)) => spent(&rec, build, boot, now),
            Ok(None) => false,
            Err(e) => {
                self.note_read_failure("ignored", &e);
                false
            }
        }
    }

    pub(crate) fn path(&self) -> &Path {
        &self.path
    }
}

/// Delete the record. A missing file is fine.
pub(crate) fn clear(path: &Path) {
    match std::fs::remove_file(path) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => log::error!("poison-exit record not deleted: {e}"),
    }
}

/// A sink that records nothing, for tests of the routing alone.
#[cfg(test)]
pub(crate) struct NoSink;

#[cfg(test)]
impl PoisonExitSink for NoSink {
    fn record(&self, _: PoisonReason) {}
}

#[cfg(test)]
#[derive(Default)]
pub(crate) struct SeenSink(pub(crate) std::sync::Mutex<Vec<PoisonReason>>);

#[cfg(test)]
impl PoisonExitSink for SeenSink {
    fn record(&self, reason: PoisonReason) {
        self.0.lock().unwrap().push(reason);
    }
}

/// A record file with a fixed build key, boot session and clock.
#[cfg(test)]
pub(crate) fn fixed_file(path: PathBuf, boot: &str, now_ms: u64) -> PoisonExitFile {
    PoisonExitFile::new(path, Some(test_key("a")), Some(boot.to_owned()))
        .with_clock(move || Some(now_ms))
}

/// How many entries the file at `path` holds. 0 for a missing or bad file.
#[cfg(test)]
pub(crate) fn entries(path: &Path) -> usize {
    read(path).ok().flatten().map_or(0, |r| r.exits.len())
}

#[cfg(test)]
fn test_key(build_number: &str) -> BuildKey {
    BuildKey {
        pkg_version: "0.0.0".into(),
        build_number: build_number.into(),
        exe_size: 1,
        exe_mtime_ns: 2,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: u64 = 1_767_225_600_000;
    const MIN: u64 = 60_000;

    fn path_in(dir: &tempfile::TempDir) -> PathBuf {
        dir.path().join(RECORD_NAME)
    }

    #[test]
    fn append_prunes_old_entries() {
        let old = Record {
            version: RECORD_VERSION,
            build: test_key("a"),
            boot_session: "B1".into(),
            exits: vec![
                Entry {
                    at_unix_ms: NOW - 11 * MIN,
                    reason: PoisonReason::StartPoisoned,
                },
                Entry {
                    at_unix_ms: NOW - MIN,
                    reason: PoisonReason::StopPoisoned,
                },
            ],
        };
        let rec = appended(
            Some(old),
            &test_key("a"),
            "B1",
            NOW,
            PoisonReason::StartPoisoned,
        );
        let ats: Vec<u64> = rec.exits.iter().map(|e| e.at_unix_ms).collect();
        assert_eq!(ats, vec![NOW - MIN, NOW]);
    }

    #[test]
    fn append_for_another_key_starts_over() {
        let old = appended(
            None,
            &test_key("a"),
            "B1",
            NOW - MIN,
            PoisonReason::StartPoisoned,
        );
        let other_build = appended(
            Some(old.clone()),
            &test_key("b"),
            "B1",
            NOW,
            PoisonReason::StartPoisoned,
        );
        let other_boot = appended(
            Some(old.clone()),
            &test_key("a"),
            "B2",
            NOW,
            PoisonReason::StartPoisoned,
        );
        let other_version = appended(
            Some(Record {
                version: RECORD_VERSION + 1,
                ..old
            }),
            &test_key("a"),
            "B1",
            NOW,
            PoisonReason::StartPoisoned,
        );
        assert_eq!(other_build.exits.len(), 1);
        assert_eq!(other_boot.exits.len(), 1);
        assert_eq!(other_version.exits.len(), 1);
    }

    #[test]
    fn append_over_corrupt_writes_fresh() {
        let dir = tempfile::tempdir().unwrap();
        let path = path_in(&dir);
        std::fs::write(&path, b"{not json").unwrap();
        let log = crate::test_log::start();
        fixed_file(path.clone(), "B1", NOW).record(PoisonReason::StartPoisoned);
        assert_eq!(entries(&path), 1);
        let lines = log.take();
        let reads = lines
            .iter()
            .filter(|l| l.level == log::Level::Error)
            .filter(|l| l.text.starts_with("poison-exit record unreadable"))
            .count();
        assert_eq!(reads, 1, "{lines:?}");
        crate::test_log::assert_no_path(&lines);
    }

    #[test]
    fn unwritable_dir_logs_and_returns() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("missing").join(RECORD_NAME);
        let log = crate::test_log::start();
        fixed_file(path.clone(), "B1", NOW).record(PoisonReason::StopPoisoned);
        assert!(!path.exists());
        let lines = log.take();
        let writes = lines
            .iter()
            .filter(|l| l.level == log::Level::Error)
            .filter(|l| l.text.starts_with("poison exit not recorded"))
            .count();
        assert_eq!(writes, 1, "{lines:?}");
        crate::test_log::assert_no_path(&lines);
    }

    #[test]
    fn file_mode_is_0600() {
        let dir = tempfile::tempdir().unwrap();
        let path = path_in(&dir);
        fixed_file(path.clone(), "B1", NOW).record(PoisonReason::StartPoisoned);
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        assert!(
            !path.with_extension("json.tmp").exists(),
            "the temp file is renamed away"
        );
    }

    #[test]
    fn write_replaces_the_file_through_a_rename() {
        use std::os::unix::fs::MetadataExt as _;
        let dir = tempfile::tempdir().unwrap();
        let path = path_in(&dir);
        std::fs::write(&path, b"{}").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        let before = std::fs::metadata(&path).unwrap().ino();

        fixed_file(path.clone(), "B1", NOW).record(PoisonReason::StartPoisoned);

        let after = std::fs::metadata(&path).unwrap();
        assert_ne!(after.ino(), before, "a rename puts a new file in place");
        assert_eq!(after.permissions().mode() & 0o777, 0o600);
        assert_eq!(entries(&path), 1);
    }

    #[test]
    fn second_record_in_a_process_is_a_noop() {
        let dir = tempfile::tempdir().unwrap();
        let path = path_in(&dir);
        let file = fixed_file(path.clone(), "B1", NOW);
        file.record(PoisonReason::StopPoisoned);
        file.record(PoisonReason::StopPoisoned);
        assert_eq!(entries(&path), 1);
    }

    #[test]
    fn missing_build_key_records_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let path = path_in(&dir);
        PoisonExitFile::new(path.clone(), None, Some("B1".into()))
            .record(PoisonReason::StartPoisoned);
        PoisonExitFile::new(path.clone(), Some(test_key("a")), None)
            .record(PoisonReason::StartPoisoned);
        assert!(!path.exists());
    }

    #[test]
    fn build_key_reads_the_compiled_build_number() {
        let key = BuildKey::current().expect("the test binary has a size and mtime");
        assert_eq!(key.build_number, env!("CHRONICLE_BUILD_NUMBER"));
        // Only make-app.sh sets CHRONICLE_BUILD_NUMBER. That script runs no tests.
        // A test build gets the dev default.
        assert_eq!(key.build_number, "0");
        assert_eq!(key.pkg_version, env!("CARGO_PKG_VERSION"));
        assert!(key.exe_size > 0);
    }

    fn rec(build: &str, boot: &str, version: u32, ats: &[u64]) -> Record {
        Record {
            version,
            build: test_key(build),
            boot_session: boot.into(),
            exits: ats
                .iter()
                .map(|&at| Entry {
                    at_unix_ms: at,
                    reason: PoisonReason::StartPoisoned,
                })
                .collect(),
        }
    }

    fn spent_with(r: &Record, boot: &str) -> bool {
        let dir = tempfile::tempdir().unwrap();
        let path = path_in(&dir);
        write(&path, r).unwrap();
        fixed_file(path, boot, NOW).budget_spent()
    }

    #[test]
    fn spent_at_budget() {
        assert!(spent_with(
            &rec("a", "B1", RECORD_VERSION, &[NOW - 2 * MIN, NOW - MIN, NOW]),
            "B1"
        ));
    }

    #[test]
    fn not_spent_below_budget() {
        assert!(!spent_with(
            &rec("a", "B1", RECORD_VERSION, &[NOW - MIN, NOW]),
            "B1"
        ));
    }

    #[test]
    fn entries_outside_window_ignored() {
        assert!(!spent_with(
            &rec("a", "B1", RECORD_VERSION, &[NOW - 11 * MIN, NOW - MIN, NOW]),
            "B1"
        ));
    }

    #[test]
    fn future_entry_dropped() {
        assert!(!spent_with(
            &rec("a", "B1", RECORD_VERSION, &[NOW + 5 * MIN, NOW - MIN, NOW]),
            "B1"
        ));
    }

    #[test]
    fn build_change_resets() {
        assert!(!spent_with(
            &rec("b", "B1", RECORD_VERSION, &[NOW - 2 * MIN, NOW - MIN, NOW]),
            "B1"
        ));
    }

    #[test]
    fn reboot_resets() {
        assert!(!spent_with(
            &rec("a", "B1", RECORD_VERSION, &[NOW - 2 * MIN, NOW - MIN, NOW]),
            "B2"
        ));
    }

    #[test]
    fn wrong_version_never_holds() {
        assert!(!spent_with(
            &rec(
                "a",
                "B1",
                RECORD_VERSION + 1,
                &[NOW - 2 * MIN, NOW - MIN, NOW]
            ),
            "B1"
        ));
    }

    #[test]
    fn corrupt_file_never_holds() {
        let dir = tempfile::tempdir().unwrap();
        let path = path_in(&dir);
        std::fs::write(&path, b"{not json").unwrap();
        assert!(!fixed_file(path, "B1", NOW).budget_spent());
    }

    #[test]
    fn append_keeps_a_window_old_entry_and_drops_a_future_one() {
        let old = Record {
            version: RECORD_VERSION,
            build: test_key("a"),
            boot_session: "B1".into(),
            exits: vec![
                Entry {
                    at_unix_ms: NOW - POISON_EXIT_WINDOW.as_millis() as u64,
                    reason: PoisonReason::StopPoisoned,
                },
                Entry {
                    at_unix_ms: NOW + MIN,
                    reason: PoisonReason::StopPoisoned,
                },
            ],
        };
        let r = appended(
            Some(old),
            &test_key("a"),
            "B1",
            NOW,
            PoisonReason::StartPoisoned,
        );
        let ats: Vec<u64> = r.exits.iter().map(|e| e.at_unix_ms).collect();
        assert_eq!(ats, vec![NOW - POISON_EXIT_WINDOW.as_millis() as u64, NOW]);
    }

    #[test]
    fn missing_build_key_or_clock_never_holds() {
        let dir = tempfile::tempdir().unwrap();
        let path = path_in(&dir);
        write(
            &path,
            &rec("a", "B1", RECORD_VERSION, &[NOW - 2 * MIN, NOW - MIN, NOW]),
        )
        .unwrap();
        let no_key =
            PoisonExitFile::new(path.clone(), None, Some("B1".into())).with_clock(|| Some(NOW));
        let no_clock =
            PoisonExitFile::new(path, Some(test_key("a")), Some("B1".into())).with_clock(|| None);
        assert!(!no_key.budget_spent());
        assert!(!no_clock.budget_spent());
    }

    #[test]
    fn missing_boot_session_never_holds() {
        let dir = tempfile::tempdir().unwrap();
        let path = path_in(&dir);
        write(
            &path,
            &rec("a", "B1", RECORD_VERSION, &[NOW - 2 * MIN, NOW - MIN, NOW]),
        )
        .unwrap();
        let reader = PoisonExitFile::new(path, Some(test_key("a")), None).with_clock(|| Some(NOW));
        assert!(!reader.budget_spent());
    }

    #[test]
    fn start_stop_poison_cycles_spend_the_budget() {
        // Three processes that each started capture, then exited on a
        // poisoned stop. Nothing between them deletes the record.
        let dir = tempfile::tempdir().unwrap();
        let path = path_in(&dir);
        for minute in 0..3 {
            let process = fixed_file(path.clone(), "B1", NOW + minute * MIN);
            assert!(!process.budget_spent(), "process {minute} boots unheld");
            process.record(PoisonReason::StopPoisoned);
        }
        assert!(fixed_file(path, "B1", NOW + 3 * MIN).budget_spent());
    }

    #[test]
    fn clear_removes_the_file_and_ignores_a_missing_one() {
        let dir = tempfile::tempdir().unwrap();
        let path = path_in(&dir);
        fixed_file(path.clone(), "B1", NOW).record(PoisonReason::StartPoisoned);
        clear(&path);
        assert!(!path.exists());
        clear(&path);
    }

    #[test]
    fn bad_record_logs_its_read_failure_once() {
        let dir = tempfile::tempdir().unwrap();
        let path = path_in(&dir);
        std::fs::write(&path, b"{not json").unwrap();
        let log = crate::test_log::start();

        let file = fixed_file(path, "B1", NOW);
        assert!(!file.budget_spent());
        file.record(PoisonReason::StopPoisoned);

        let lines = log.take();
        let reads = lines
            .iter()
            .filter(|l| l.text.starts_with("poison-exit record "))
            .count();
        assert_eq!(reads, 1, "{lines:?}");
        crate::test_log::assert_no_path(&lines);
    }
}
