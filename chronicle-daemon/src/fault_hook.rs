//! Debug-only faults that a VM run triggers on purpose (CHR-198), such as a
//! hang. Each one fires once: `take` deletes its trigger file before the fault
//! starts, and never reads the file or follows a symlink.

#![allow(
    clippy::disallowed_macros,
    reason = "debug-build fault hooks, one line each"
)]

use std::ffi::OsStr;
use std::path::{Path, PathBuf};

/// Makes `capture_store_loop` hang once after its frame channel closes.
pub(crate) const HANG_STOP_JOIN: &str = "hang-stop-join";
/// Makes the `StallTick` arm hang once.
pub(crate) const HANG_ARM: &str = "hang-arm";
/// Makes one OCR worker hang once, before its next Vision call.
pub(crate) const HANG_OCR: &str = "hang-ocr";
/// Parks the exclusion checker for a minute, so frames hold as `check_slow`.
pub(crate) const HANG_CHECKER: &str = "hang-checker";
/// Hides listed apps from the filter targets for a minute, so a settled
/// refresh marks a hold `not_listed`.
pub(crate) const EXCLUSION_UNLISTED: &str = "exclusion-unlisted";
/// For a minute, fails the bundle lookup of programs under `~/Downloads`.
pub(crate) const EXCLUSION_DOWNLOADS_FAIL: &str = "exclusion-downloads-fail";
/// The next capture filter update never completes.
pub(crate) const STICK_FILTER_UPDATE: &str = "stick-filter-update";
/// Every capture filter update in the next 5 minutes never completes.
pub(crate) const STICK_FILTER_UPDATES: &str = "stick-filter-updates";

fn trigger_dir(home: &OsStr) -> Option<PathBuf> {
    let home = Path::new(home);
    home.is_absolute()
        .then(|| home.join("Library/Caches/dev.heuss.chronicle"))
}

fn take_in(dir: &Path, name: &str) -> bool {
    let path = dir.join(name);
    std::fs::symlink_metadata(&path).is_ok() && std::fs::remove_file(&path).is_ok()
}

/// Returns true when the trigger file `name` exists under
/// `~/Library/Caches/dev.heuss.chronicle/` and was deleted.
pub(crate) fn take(name: &str) -> bool {
    let home = std::env::var_os("HOME").unwrap_or_default();
    let fired = trigger_dir(&home).is_some_and(|dir| take_in(&dir, name));
    if fired {
        log::warn!("fault hook {name} fired");
    }
    fired
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn take_in_fires_once_and_deletes_the_trigger() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join(HANG_ARM), b"").unwrap();
        assert!(take_in(dir.path(), HANG_ARM));
        assert!(!dir.path().join(HANG_ARM).exists());
        assert!(!take_in(dir.path(), HANG_ARM));
    }

    #[test]
    fn take_in_is_false_without_a_trigger() {
        let dir = tempfile::tempdir().unwrap();
        assert!(!take_in(dir.path(), HANG_STOP_JOIN));
    }

    #[test]
    fn take_in_removes_a_symlink_and_leaves_its_target() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("target");
        std::fs::write(&target, b"keep").unwrap();
        std::os::unix::fs::symlink(&target, dir.path().join(HANG_ARM)).unwrap();
        assert!(take_in(dir.path(), HANG_ARM));
        assert!(std::fs::symlink_metadata(dir.path().join(HANG_ARM)).is_err());
        assert_eq!(std::fs::read(&target).unwrap(), b"keep");
    }

    #[test]
    fn the_release_guard_checks_every_trigger_name() {
        let guard = include_str!("../../scripts/check-no-fault-hook.sh");
        let checked: Vec<&str> = guard
            .lines()
            .find_map(|l| l.trim().strip_prefix("for name in "))
            .and_then(|l| l.strip_suffix("; do"))
            .expect("the guard's name loop")
            .split_whitespace()
            .collect();
        for name in [
            HANG_STOP_JOIN,
            HANG_ARM,
            HANG_OCR,
            HANG_CHECKER,
            EXCLUSION_UNLISTED,
            EXCLUSION_DOWNLOADS_FAIL,
            STICK_FILTER_UPDATE,
            STICK_FILTER_UPDATES,
        ] {
            assert!(
                checked.contains(&name),
                "check-no-fault-hook.sh must check {name}"
            );
        }
    }

    #[test]
    fn trigger_dir_needs_an_absolute_home() {
        assert_eq!(
            trigger_dir(OsStr::new("/Users/someone")),
            Some(PathBuf::from(
                "/Users/someone/Library/Caches/dev.heuss.chronicle"
            ))
        );
        assert_eq!(trigger_dir(OsStr::new("")), None);
        assert_eq!(trigger_dir(OsStr::new("relative")), None);
    }
}
