//! The system calls behind `SystemWindows`.

use std::ffi::c_void;

use core_foundation::base::{CFType, TCFType};
use core_foundation::bundle::CFBundle;
use core_foundation::number::CFNumber;
use core_foundation::string::CFString;
use core_foundation::url::CFURL;
use core_graphics::window::{
    copy_window_info, kCGNullWindowID, kCGWindowListExcludeDesktopElements,
    kCGWindowListOptionOnScreenOnly,
};

use crate::exclusion::{ProcessId, SystemWindows};

/// Reads windows and processes from CoreGraphics, sysctl, libproc and CFBundle.
pub struct MacWindows;

impl SystemWindows for MacWindows {
    fn on_screen_owners(&self) -> Option<Vec<i32>> {
        let options = kCGWindowListOptionOnScreenOnly | kCGWindowListExcludeDesktopElements;
        let list = copy_window_info(options, kCGNullWindowID)?;
        let key_pid = CFString::new("kCGWindowOwnerPID");
        let mut pids = Vec::with_capacity(list.len() as usize);
        for i in 0..list.len() {
            // SAFETY: `i` is inside the array, which outlives this read.
            let entry = unsafe {
                core_foundation::array::CFArrayGetValueAtIndex(list.as_concrete_TypeRef(), i)
            };
            if entry.is_null() {
                continue;
            }
            // SAFETY: each entry of the window list is a CFDictionary.
            let dict: core_foundation::dictionary::CFDictionary =
                unsafe { TCFType::wrap_under_get_rule(entry as *const _) };
            let pid = dict
                .find(key_pid.as_concrete_TypeRef() as *const c_void)
                .and_then(|v| {
                    // SAFETY: kCGWindowOwnerPID holds a CFNumber.
                    let n: CFNumber = unsafe { TCFType::wrap_under_get_rule(*v as *const _) };
                    n.to_i32()
                });
            if let Some(pid) = pid {
                pids.push(pid);
            }
        }
        Some(pids)
    }

    /// Reads the start time through `sysctl` `KERN_PROC_PID`, which answers for
    /// other users' processes too. `proc_pidinfo` refuses them with EPERM, and
    /// WindowServer always owns on-screen windows.
    fn process_identity(&self, pid: i32) -> Option<ProcessId> {
        // `kinfo_proc` starts with `extern_proc`, whose first field is the
        // `p_starttime` timeval (sys/sysctl.h, sys/proc.h). libc has no
        // binding for either struct, so read only that leading timeval.
        let (buf, len) = read_kinfo_proc(pid)?;
        if len < std::mem::size_of::<libc::timeval>() {
            return None;
        }
        // SAFETY: the buffer is 8-byte aligned and holds a full timeval.
        let start: libc::timeval = unsafe { std::ptr::read(buf.as_ptr().cast()) };
        let started_us = u64::try_from(start.tv_sec)
            .ok()?
            .checked_mul(1_000_000)?
            .checked_add(u64::try_from(start.tv_usec).ok()?)?;
        Some(ProcessId { pid, started_us })
    }

    fn executable_path(&self, pid: i32) -> Option<String> {
        let mut buf = vec![0u8; libc::PROC_PIDPATHINFO_MAXSIZE as usize];
        // SAFETY: the buffer is `buf.len()` bytes of writable memory.
        let n = unsafe { libc::proc_pidpath(pid, buf.as_mut_ptr().cast(), buf.len() as u32) };
        if n <= 0 {
            return None;
        }
        buf.truncate(n as usize);
        let path = String::from_utf8(buf).ok()?;
        #[cfg(debug_assertions)]
        if debug_path_fail::fails_now(&path) {
            return None;
        }
        Some(path)
    }

    fn bundle_id(&self, app_path: &str) -> Option<String> {
        let bundle = CFBundle::new(CFURL::from_path(app_path, true)?)?;
        // core-foundation 0.10.1 has no identifier getter.
        let value: CFType = bundle
            .info_dictionary()
            .find(CFString::new("CFBundleIdentifier"))?
            .clone();
        value.downcast::<CFString>().map(|s| s.to_string())
    }

    fn is_bundle(&self, dir: &str) -> Option<bool> {
        let dir = std::path::Path::new(dir);
        let contents = holds(&dir.join("Contents/Info.plist"), true);
        if contents == Some(true) {
            return Some(true);
        }
        if !crate::exclusion::named_app(&dir.to_string_lossy()) {
            return contents;
        }
        let checks = [
            contents,
            holds(&dir.join("Info.plist"), true),
            holds(&dir.join("WrappedBundle"), false),
        ];
        if checks.contains(&Some(true)) {
            Some(true)
        } else if checks.contains(&None) {
            None
        } else {
            Some(false)
        }
    }
}

/// Whether `path` exists, as a regular file when `file` is set. `None` when
/// the check failed for a reason other than the path being absent, such as a
/// folder the daemon may not read.
fn holds(path: &std::path::Path, file: bool) -> Option<bool> {
    match std::fs::metadata(path) {
        Ok(m) => Some(!file || m.is_file()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Some(false),
        Err(e) if e.raw_os_error() == Some(libc::ENOTDIR) => Some(false),
        Err(_) => None,
    }
}

/// The `kinfo_proc` bytes for `pid` and how many were filled, or `None` when
/// the read fails or there is no such process.
fn read_kinfo_proc(pid: i32) -> Option<(Vec<u64>, usize)> {
    let mut mib = [libc::CTL_KERN, libc::KERN_PROC, libc::KERN_PROC_PID, pid];
    let mut len: libc::size_t = 0;
    // SAFETY: a null buffer asks only for the length, written to `len`.
    let sized = unsafe {
        libc::sysctl(
            mib.as_mut_ptr(),
            mib.len() as libc::c_uint,
            std::ptr::null_mut(),
            &mut len,
            std::ptr::null_mut(),
            0,
        )
    };
    if sized != 0 || len == 0 {
        return None;
    }
    // u64 words keep the buffer aligned for a timeval read.
    let mut buf = vec![0u64; len.div_ceil(8)];
    // SAFETY: `buf` holds at least `len` writable bytes.
    let read = unsafe {
        libc::sysctl(
            mib.as_mut_ptr(),
            mib.len() as libc::c_uint,
            buf.as_mut_ptr().cast(),
            &mut len,
            std::ptr::null_mut(),
            0,
        )
    };
    // A pid with no process reads successfully as zero bytes.
    if read != 0 || len == 0 {
        return None;
    }
    Some((buf, len))
}

/// Debug fault hook: for a while, the path of a program under `~/Downloads`
/// can't be read, so its bundle lookup fails on the gate side, the filter side
/// and the stored-row check.
#[cfg(debug_assertions)]
pub mod debug_path_fail {
    use std::sync::Mutex;
    use std::time::{Duration, Instant};

    static UNTIL: Mutex<Option<Instant>> = Mutex::new(None);

    /// Fails lookups under `~/Downloads` for the next `for_`. Returns whether
    /// the fault was off before this call.
    pub fn fail_for(for_: Duration) -> bool {
        let mut until = UNTIL.lock().unwrap_or_else(|p| p.into_inner());
        let (next, was_off) = renew(*until, Instant::now(), for_);
        *until = Some(next);
        was_off
    }

    pub(crate) fn renew(until: Option<Instant>, now: Instant, for_: Duration) -> (Instant, bool) {
        (now + for_, !until.is_some_and(|t| now < t))
    }

    pub(crate) fn fails(until: Option<Instant>, path: &str, home: &str, now: Instant) -> bool {
        until.is_some_and(|t| now < t) && path.starts_with(&format!("{home}/Downloads/"))
    }

    pub(super) fn fails_now(path: &str) -> bool {
        let until = *UNTIL.lock().unwrap_or_else(|p| p.into_inner());
        let home = std::env::var("HOME").unwrap_or_default();
        !home.is_empty() && fails(until, path, &home, Instant::now())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::exclusion::SystemWindows;

    #[cfg(debug_assertions)]
    #[test]
    fn debug_path_fail_fails_downloads_paths_until_the_deadline() {
        use std::time::{Duration, Instant};
        let now = Instant::now();
        let until = Some(now + Duration::from_secs(60));
        let fails = |path: &str, at: Instant| debug_path_fail::fails(until, path, "/Users/a", at);
        assert!(fails("/Users/a/Downloads/P.app/Contents/MacOS/P", now));
        assert!(!fails("/Applications/P.app/Contents/MacOS/P", now));
        assert!(!fails("/Users/a/DownloadsX/P", now));
        assert!(!fails(
            "/Users/a/Downloads/P.app/Contents/MacOS/P",
            now + Duration::from_secs(60)
        ));
        assert!(!debug_path_fail::fails(
            None,
            "/Users/a/Downloads/P",
            "/Users/a",
            now
        ));
    }

    #[cfg(debug_assertions)]
    #[test]
    fn debug_path_fail_renew_reports_off_only_when_no_deadline_is_ahead() {
        use std::time::{Duration, Instant};
        let now = Instant::now();
        let minute = Duration::from_secs(60);
        assert_eq!(
            debug_path_fail::renew(None, now, minute),
            (now + minute, true)
        );
        let ahead = Some(now + Duration::from_secs(30));
        assert_eq!(
            debug_path_fail::renew(ahead, now, minute),
            (now + minute, false)
        );
        assert_eq!(
            debug_path_fail::renew(Some(now), now, minute),
            (now + minute, true)
        );
    }

    #[test]
    fn window_source_lists_this_process_identity() {
        let id = MacWindows
            .process_identity(std::process::id() as i32)
            .expect("this process has an identity");
        assert_eq!(id.pid, std::process::id() as i32);
        assert_ne!(id.started_us, 0);
    }

    #[test]
    fn another_users_process_has_an_identity() {
        let id = MacWindows
            .process_identity(1)
            .expect("launchd, owned by root, has an identity");
        assert_eq!(id.pid, 1);
        assert_ne!(id.started_us, 0);
    }

    /// `sizeof(struct kinfo_proc)` in the macOS SDK for 64-bit targets, checked
    /// with a `_Static_assert` against sys/sysctl.h.
    const SDK_KINFO_PROC_SIZE: usize = 648;

    #[test]
    fn kinfo_proc_reads_the_sdk_size() {
        for pid in [1, std::process::id() as i32] {
            let (_, len) = read_kinfo_proc(pid).expect("the process exists");
            assert_eq!(len, SDK_KINFO_PROC_SIZE, "pid {pid}");
        }
    }

    #[test]
    fn a_missing_process_has_no_identity() {
        assert_eq!(MacWindows.process_identity(i32::MAX), None);
    }

    #[test]
    fn this_process_path_is_outside_any_app() {
        let path = MacWindows
            .executable_path(std::process::id() as i32)
            .expect("this process has a path");
        assert!(path.starts_with('/'), "{path}");
        assert!(
            crate::exclusion::bundle_dirs(&path, |d| MacWindows.is_bundle(d)).is_empty(),
            "{path}"
        );
    }

    #[test]
    fn bundle_id_reads_a_system_app() {
        assert_eq!(
            MacWindows.bundle_id("/System/Applications/Calculator.app"),
            Some("com.apple.calculator".to_string())
        );
    }

    #[test]
    fn bundle_id_of_a_missing_app_is_none() {
        assert_eq!(MacWindows.bundle_id("/no/such/Thing.app"), None);
    }

    #[test]
    fn is_bundle_needs_an_info_plist() {
        let root = tempfile::tempdir().unwrap();
        let dir = |name: &str| root.path().join(name);
        let mk = |p: std::path::PathBuf| {
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, "").unwrap();
        };
        mk(dir("Game.AppBundle/Contents/Info.plist"));
        mk(dir("Phone.APP/Info.plist"));
        mk(dir("Wrapped.app/WrappedBundle"));
        std::fs::create_dir_all(dir("plain.app")).unwrap();
        std::fs::create_dir_all(dir("x.application")).unwrap();
        let is = |name: &str| MacWindows.is_bundle(dir(name).to_str().unwrap());
        assert_eq!(is("Game.AppBundle"), Some(true));
        assert_eq!(is("Phone.APP"), Some(true));
        assert_eq!(is("Wrapped.app"), Some(true));
        assert_eq!(is("plain.app"), Some(false));
        assert_eq!(is("x.application"), Some(false));
    }

    #[test]
    fn is_bundle_cannot_tell_inside_a_folder_it_may_not_read() {
        use std::os::unix::fs::PermissionsExt;
        let root = tempfile::tempdir().unwrap();
        let locked = root.path().join("Locked");
        let app = locked.join("Sim.app");
        std::fs::create_dir_all(app.join("Contents")).unwrap();
        std::fs::write(app.join("Contents/Info.plist"), "").unwrap();
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();
        let answer = MacWindows.is_bundle(app.to_str().unwrap());
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(answer, None);
    }
}
