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

/// Reads windows and processes from CoreGraphics, libproc and CFBundle.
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

    fn process_identity(&self, pid: i32) -> Option<ProcessId> {
        // SAFETY: proc_bsdinfo is plain data, so all zeros is a valid value.
        let mut info: libc::proc_bsdinfo = unsafe { std::mem::zeroed() };
        let size = std::mem::size_of::<libc::proc_bsdinfo>() as libc::c_int;
        // SAFETY: the buffer is `size` bytes of writable memory.
        let written = unsafe {
            libc::proc_pidinfo(
                pid,
                libc::PROC_PIDTBSDINFO,
                0,
                (&mut info as *mut libc::proc_bsdinfo).cast(),
                size,
            )
        };
        if written != size {
            return None;
        }
        Some(ProcessId {
            pid,
            started_us: info.pbi_start_tvsec * 1_000_000 + info.pbi_start_tvusec,
        })
    }

    fn executable_path(&self, pid: i32) -> Option<String> {
        let mut buf = vec![0u8; libc::PROC_PIDPATHINFO_MAXSIZE as usize];
        // SAFETY: the buffer is `buf.len()` bytes of writable memory.
        let n = unsafe { libc::proc_pidpath(pid, buf.as_mut_ptr().cast(), buf.len() as u32) };
        if n <= 0 {
            return None;
        }
        buf.truncate(n as usize);
        String::from_utf8(buf).ok()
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
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::exclusion::SystemWindows;

    #[test]
    fn window_source_lists_this_process_identity() {
        let id = MacWindows
            .process_identity(std::process::id() as i32)
            .expect("this process has an identity");
        assert_eq!(id.pid, std::process::id() as i32);
        assert_ne!(id.started_us, 0);
    }
}
