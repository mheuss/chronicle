//! Screen lock state, as loginwindow publishes it through notify(3) (CHR-57).
//!
//! loginwindow sets the notify state of `com.apple.sessionagent.screenIsLocked`
//! to 1 on lock and 0 on unlock. notify(3) is part of libSystem and needs no
//! run loop. The name is undocumented; the CHR-57 spike confirmed it on macOS 27.

use std::ffi::CStr;
use std::os::raw::{c_char, c_int};
use std::sync::OnceLock;

unsafe extern "C" {
    fn notify_register_check(name: *const c_char, out_token: *mut c_int) -> u32;
    fn notify_get_state(token: c_int, state64: *mut u64) -> u32;
}

const NOTIFY_STATUS_OK: u32 = 0;
const LOCKED_NAME: &CStr = c"com.apple.sessionagent.screenIsLocked";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LockReading {
    Locked,
    Unlocked,
    /// notify(3) couldn't answer. Not evidence of either state.
    Unavailable,
}

fn reading_from(status: u32, state: u64) -> LockReading {
    match (status, state) {
        (NOTIFY_STATUS_OK, 0) => LockReading::Unlocked,
        (NOTIFY_STATUS_OK, _) => LockReading::Locked,
        _ => LockReading::Unavailable,
    }
}

/// Read the published lock state. A successful check token is kept for the
/// life of the process. A failed registration is retried on the next read.
pub fn read() -> LockReading {
    static TOKEN: OnceLock<c_int> = OnceLock::new();
    let token = match TOKEN.get() {
        Some(&token) => token,
        None => {
            let mut token: c_int = 0;
            // SAFETY: the name is a NUL-terminated static, and `token` outlives the call.
            let status = unsafe { notify_register_check(LOCKED_NAME.as_ptr(), &mut token) };
            if status != NOTIFY_STATUS_OK {
                return LockReading::Unavailable;
            }
            *TOKEN.get_or_init(|| token)
        }
    };
    let mut state: u64 = 0;
    // SAFETY: `token` came from a successful registration, and `state` outlives the call.
    let status = unsafe { notify_get_state(token, &mut state) };
    reading_from(status, state)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_reading_follows_the_published_state() {
        assert_eq!(reading_from(NOTIFY_STATUS_OK, 0), LockReading::Unlocked);
        assert_eq!(reading_from(NOTIFY_STATUS_OK, 1), LockReading::Locked);
        assert_eq!(reading_from(1, 0), LockReading::Unavailable);
    }

    #[test]
    fn read_reaches_notifyd() {
        assert_ne!(read(), LockReading::Unavailable);
    }
}
