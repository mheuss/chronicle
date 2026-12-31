//! App metadata extraction via macOS APIs.
//!
//! Queries the system for the currently focused application's name, bundle
//! identifier, and window title. All fields are best-effort — a missing
//! value is `None`, never an error.

use std::ffi::{CStr, c_char, c_void};
use std::mem::transmute;
use std::sync::LazyLock;
use std::sync::atomic::{AtomicBool, Ordering};

use objc2::rc::autoreleasepool;

/// Metadata about the currently focused application.
#[derive(Debug, Clone, Default)]
pub struct AppMetadata {
    /// The frontmost process, or `None` when the front lookup failed.
    pub pid: Option<i32>,
    /// Display name of the frontmost app (e.g., "Safari").
    pub app_name: Option<String>,
    /// Bundle identifier (e.g., "com.apple.Safari").
    pub app_bundle_id: Option<String>,
    /// Title of the focused window (e.g., "Google - Safari").
    pub window_title: Option<String>,
}

/// `ProcessSerialNumber` from the SDK's `MacTypes.h`.
#[repr(C)]
#[derive(Default)]
struct ProcessSerialNumber {
    high: u32,
    low: u32,
}

type GetFrontProcess = unsafe extern "C" fn(*mut ProcessSerialNumber) -> i16;
type GetProcessPid = unsafe extern "C" fn(*const ProcessSerialNumber, *mut i32) -> i32;

/// `GetFrontProcess` and `GetProcessPID`, or `None` for one this macOS lacks.
///
/// Apple deprecated both in 10.9. Looking them up at run time means a macOS
/// without them costs the app names, not the daemon's start.
static FRONT_PROCESS_FNS: LazyLock<(Option<GetFrontProcess>, Option<GetProcessPid>)> =
    LazyLock::new(|| {
        // SAFETY: each type matches the function's declaration in the SDK's
        // `Processes.h`, and `Option` of a function pointer is null when `None`.
        unsafe {
            (
                transmute::<*mut c_void, Option<GetFrontProcess>>(find_symbol(c"GetFrontProcess")),
                transmute::<*mut c_void, Option<GetProcessPid>>(find_symbol(c"GetProcessPID")),
            )
        }
    });

static LOOKUP_FAILURE_LOGGED: AtomicBool = AtomicBool::new(false);

/// Query macOS for the currently focused application and its window title.
///
/// Never fails. If any macOS API call returns nil or errors, the
/// corresponding field is `None`.
pub fn get_frontmost_app() -> AppMetadata {
    // `NSWorkspace.frontmostApplication` only updates when the main run loop
    // turns. The daemon has none, so it would keep its first answer.
    let (get_front, get_pid) = *FRONT_PROCESS_FNS;
    match front_pid(get_front, get_pid) {
        Ok(pid) => metadata_for_pid(pid),
        Err(e) => {
            warn_once(&LOOKUP_FAILURE_LOGGED, &e);
            AppMetadata::default()
        }
    }
}

/// The address of a function in any loaded library, or null.
fn find_symbol(name: &CStr) -> *mut c_void {
    unsafe extern "C" {
        fn dlsym(handle: *mut c_void, symbol: *const c_char) -> *mut c_void;
    }
    // `RTLD_DEFAULT` in the SDK's `dlfcn.h`.
    let any_library = -2isize as *mut c_void;
    // SAFETY: `name` is a live C string, and `dlsym` accepts this handle.
    unsafe { dlsym(any_library, name.as_ptr()) }
}

/// The pid of the frontmost app.
fn front_pid(
    get_front: Option<GetFrontProcess>,
    get_pid: Option<GetProcessPid>,
) -> Result<i32, String> {
    let get_front = get_front.ok_or("this macOS has no GetFrontProcess")?;
    let get_pid = get_pid.ok_or("this macOS has no GetProcessPID")?;

    let mut psn = ProcessSerialNumber::default();
    // SAFETY: `psn` is a live local that the call fills in.
    let status = unsafe { get_front(&mut psn) };
    if status != 0 {
        return Err(format!("GetFrontProcess returned {status}"));
    }
    let mut pid = 0;
    // SAFETY: `psn` and `pid` are live locals.
    let status = unsafe { get_pid(&psn, &mut pid) };
    if status != 0 {
        return Err(format!("GetProcessPID returned {status}"));
    }
    Ok(pid)
}

/// Name, bundle identifier and window title of one app. All are `None` when no
/// app has this pid, such as one that just quit.
fn metadata_for_pid(pid: i32) -> AppMetadata {
    use objc2_app_kit::NSRunningApplication;

    autoreleasepool(|_| {
        let Some(app) = NSRunningApplication::runningApplicationWithProcessIdentifier(pid) else {
            return AppMetadata {
                pid: Some(pid),
                ..AppMetadata::default()
            };
        };
        AppMetadata {
            pid: Some(pid),
            app_name: app.localizedName().map(|s| s.to_string()),
            app_bundle_id: app.bundleIdentifier().map(|s| s.to_string()),
            window_title: get_window_title_for_pid(pid),
        }
    })
}

/// Log a failed lookup, unless `logged` says one was logged before. Returns
/// whether it logged.
fn warn_once(logged: &AtomicBool, error: &str) -> bool {
    let first = !logged.swap(true, Ordering::Relaxed);
    if first {
        log::warn!(
            "Can't tell which app is in front: {error}. This screenshot gets no app name, \
             and later failures aren't logged."
        );
    }
    first
}

/// Get the title of the topmost normal-layer window for a given PID.
///
/// Uses CGWindowListCopyWindowInfo to enumerate on-screen windows.
/// Returns None if the app has no windows or window titles aren't
/// accessible (Screen Recording permission required for window names).
fn get_window_title_for_pid(target_pid: i32) -> Option<String> {
    use core_foundation::base::TCFType;
    use core_foundation::number::CFNumber;
    use core_foundation::string::CFString;
    use core_graphics::window::{
        copy_window_info, kCGNullWindowID, kCGWindowListExcludeDesktopElements,
        kCGWindowListOptionOnScreenOnly,
    };

    let options = kCGWindowListOptionOnScreenOnly | kCGWindowListExcludeDesktopElements;
    let cf_array = copy_window_info(options, kCGNullWindowID)?;

    let key_owner_pid = CFString::new("kCGWindowOwnerPID");
    let key_layer = CFString::new("kCGWindowLayer");
    let key_name = CFString::new("kCGWindowName");

    for i in 0..cf_array.len() {
        let dict_ptr = unsafe {
            core_foundation::array::CFArrayGetValueAtIndex(cf_array.as_concrete_TypeRef(), i)
        };
        if dict_ptr.is_null() {
            continue;
        }
        let dict: core_foundation::dictionary::CFDictionary =
            unsafe { TCFType::wrap_under_get_rule(dict_ptr as *const _) };

        // Check PID matches.
        let pid = dict
            .find(key_owner_pid.as_concrete_TypeRef() as *const c_void)
            .and_then(|v| unsafe {
                let num: CFNumber = TCFType::wrap_under_get_rule(*v as *const _);
                num.to_i32()
            });
        if pid != Some(target_pid) {
            continue;
        }

        // Only normal window layer (layer 0).
        let layer = dict
            .find(key_layer.as_concrete_TypeRef() as *const c_void)
            .and_then(|v| unsafe {
                let num: CFNumber = TCFType::wrap_under_get_rule(*v as *const _);
                num.to_i32()
            });
        if layer != Some(0) {
            continue;
        }

        // Get window name.
        if let Some(name_ptr) = dict.find(key_name.as_concrete_TypeRef() as *const c_void) {
            let name: CFString = unsafe { TCFType::wrap_under_get_rule(*name_ptr as *const _) };
            let title = name.to_string();
            if !title.is_empty() {
                return Some(title);
            }
        }
    }

    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[ignore] // Requires active GUI session; may fail in headless CI
    fn get_frontmost_app_returns_metadata() {
        let meta = get_frontmost_app();
        assert!(
            meta.app_name.is_some(),
            "expected app_name to be Some, got None"
        );
    }

    #[test]
    fn get_frontmost_app_never_panics() {
        // Call 100 times rapidly — must never panic.
        for _ in 0..100 {
            let _ = get_frontmost_app();
        }
    }

    unsafe extern "C" fn front_ok(psn: *mut ProcessSerialNumber) -> i16 {
        unsafe { *psn = ProcessSerialNumber { high: 1, low: 2 } };
        0
    }

    unsafe extern "C" fn front_fails(_: *mut ProcessSerialNumber) -> i16 {
        -600
    }

    /// Knows only the process that `front_ok` names.
    unsafe extern "C" fn pid_is_42(psn: *const ProcessSerialNumber, pid: *mut i32) -> i32 {
        let psn = unsafe { &*psn };
        if (psn.high, psn.low) != (1, 2) {
            return -600;
        }
        unsafe { *pid = 42 };
        0
    }

    unsafe extern "C" fn pid_fails(_: *const ProcessSerialNumber, _: *mut i32) -> i32 {
        -600
    }

    #[test]
    fn front_pid_comes_from_the_two_calls() {
        assert_eq!(front_pid(Some(front_ok), Some(pid_is_42)), Ok(42));
    }

    #[test]
    fn front_pid_names_a_missing_function() {
        let err = front_pid(None, Some(pid_is_42)).unwrap_err();
        assert!(err.contains("GetFrontProcess"), "{err}");
        let err = front_pid(Some(front_ok), None).unwrap_err();
        assert!(err.contains("GetProcessPID"), "{err}");
    }

    #[test]
    fn front_pid_reports_a_failed_call() {
        let err = front_pid(Some(front_fails), Some(pid_is_42)).unwrap_err();
        assert!(
            err.contains("GetFrontProcess") && err.contains("-600"),
            "{err}"
        );
        let err = front_pid(Some(front_ok), Some(pid_fails)).unwrap_err();
        assert!(
            err.contains("GetProcessPID") && err.contains("-600"),
            "{err}"
        );
    }

    #[test]
    fn this_macos_has_both_functions() {
        let (get_front, get_pid) = *FRONT_PROCESS_FNS;
        assert!(get_front.is_some());
        assert!(get_pid.is_some());
    }

    #[test]
    fn a_pid_with_no_app_has_no_metadata() {
        let meta = metadata_for_pid(i32::MAX);
        assert!(meta.app_name.is_none());
        assert!(meta.app_bundle_id.is_none());
        assert!(meta.window_title.is_none());
    }

    #[test]
    fn only_the_first_failure_is_logged() {
        let logged = AtomicBool::new(false);
        assert!(warn_once(&logged, "first"));
        assert!(!warn_once(&logged, "second"));
    }

    #[test]
    fn app_metadata_default_is_all_none() {
        let meta = AppMetadata::default();
        assert!(meta.app_name.is_none());
        assert!(meta.app_bundle_id.is_none());
        assert!(meta.window_title.is_none());
    }

    #[test]
    fn bundle_id_looks_like_reverse_dns() {
        let meta = get_frontmost_app();
        if let Some(ref bundle_id) = meta.app_bundle_id {
            assert!(
                bundle_id.contains('.'),
                "bundle_id '{bundle_id}' doesn't look like reverse-DNS"
            );
        }
    }

    #[test]
    fn app_metadata_debug_format() {
        let meta = get_frontmost_app();
        let debug_str = format!("{meta:?}");
        assert!(debug_str.contains("AppMetadata"));
    }
}
