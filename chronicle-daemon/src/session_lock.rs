//! Screen lock state, as loginwindow publishes it through notify(3) (CHR-57).
//!
//! loginwindow sets the notify state of `com.apple.sessionagent.screenIsLocked`
//! to 1 on lock and 0 on unlock. notify(3) is part of libSystem and needs no
//! run loop. The name is undocumented; the CHR-57 spike confirmed it on macOS 27.

use std::ffi::CStr;
use std::io;
use std::os::fd::RawFd;
use std::os::raw::{c_char, c_int};
use std::sync::OnceLock;

use tokio::io::unix::AsyncFd;

unsafe extern "C" {
    fn notify_register_check(name: *const c_char, out_token: *mut c_int) -> u32;
    fn notify_get_state(token: c_int, state64: *mut u64) -> u32;
    fn notify_register_file_descriptor(
        name: *const c_char,
        notify_fd: *mut c_int,
        flags: c_int,
        out_token: *mut c_int,
    ) -> u32;
    fn notify_cancel(token: c_int) -> u32;
}

const NOTIFY_STATUS_OK: u32 = 0;
const NOTIFY_REUSE: c_int = 0x1;
const LOCKED_NAME: &CStr = c"com.apple.sessionagent.screenIsLocked";
const UNLOCKED_NAME: &CStr = c"com.apple.sessionagent.screenIsUnlocked";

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

/// Wakes the event loop on each lock or unlock post. A post only says that
/// something changed. `read` says what.
pub struct SessionLockWatcher {
    // An Option so `Drop` can deregister it from tokio before notify(3)
    // closes the descriptor.
    fd: Option<AsyncFd<RawFd>>,
    tokens: Vec<c_int>,
}

impl SessionLockWatcher {
    pub fn new() -> io::Result<Self> {
        Self::for_names(LOCKED_NAME, UNLOCKED_NAME)
    }

    fn for_names(locked: &CStr, unlocked: &CStr) -> io::Result<Self> {
        let mut watcher = Self {
            fd: None,
            tokens: Vec::with_capacity(2),
        };
        let mut fd: c_int = -1;
        for (name, flags) in [(locked, 0), (unlocked, NOTIFY_REUSE)] {
            let mut token: c_int = 0;
            // SAFETY: `name` is NUL-terminated, and `fd` and `token` outlive the call.
            let status = unsafe {
                notify_register_file_descriptor(name.as_ptr(), &mut fd, flags, &mut token)
            };
            if status != NOTIFY_STATUS_OK {
                return Err(io::Error::other(format!(
                    "notify_register_file_descriptor({name:?}) returned {status}"
                )));
            }
            watcher.tokens.push(token);
        }
        // SAFETY: `fd` is the descriptor notify(3) returned above.
        let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
        // SAFETY: as above.
        if flags == -1 || unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } == -1
        {
            return Err(io::Error::last_os_error());
        }
        // The permission helper is spawned every few seconds and must not
        // inherit the descriptor.
        // SAFETY: as above.
        if unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) } == -1 {
            return Err(io::Error::last_os_error());
        }
        watcher.fd = Some(AsyncFd::new(fd)?);
        Ok(watcher)
    }

    /// Wait for at least one post, then drain every pending one.
    pub async fn changed(&self) -> io::Result<()> {
        let fd = self.fd.as_ref().expect("set by for_names");
        loop {
            let mut guard = fd.readable().await?;
            let mut posts = 0;
            loop {
                let mut token = [0u8; 4];
                // SAFETY: reads at most 4 bytes into a 4-byte buffer.
                let n =
                    unsafe { libc::read(*fd.get_ref(), token.as_mut_ptr().cast(), token.len()) };
                match n {
                    4 => posts += 1,
                    0 => return Err(io::Error::other("notify descriptor closed")),
                    n if n < 0 => {
                        let e = io::Error::last_os_error();
                        match e.kind() {
                            io::ErrorKind::Interrupted => continue,
                            io::ErrorKind::WouldBlock => {
                                guard.clear_ready();
                                break;
                            }
                            _ => return Err(e),
                        }
                    }
                    _ => return Err(io::Error::other("short read from the notify descriptor")),
                }
            }
            if posts > 0 {
                return Ok(());
            }
        }
    }
}

impl Drop for SessionLockWatcher {
    fn drop(&mut self) {
        drop(self.fd.take());
        for &token in &self.tokens {
            // SAFETY: each token came from a successful registration.
            unsafe { notify_cancel(token) };
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::CString;
    use std::time::Duration;

    unsafe extern "C" {
        fn notify_post(name: *const c_char) -> u32;
    }

    fn test_name(suffix: &str) -> CString {
        CString::new(format!(
            "dev.heuss.chronicle.test.{}.{suffix}",
            std::process::id()
        ))
        .unwrap()
    }

    fn post(name: &CStr) {
        // SAFETY: `name` is NUL-terminated.
        assert_eq!(unsafe { notify_post(name.as_ptr()) }, NOTIFY_STATUS_OK);
    }

    #[tokio::test]
    async fn a_post_on_either_name_wakes_the_watcher() {
        let locked = test_name("wake-locked");
        let unlocked = test_name("wake-unlocked");
        let watcher = SessionLockWatcher::for_names(&locked, &unlocked).unwrap();
        for name in [&locked, &unlocked] {
            post(name);
            tokio::time::timeout(Duration::from_secs(5), watcher.changed())
                .await
                .expect("a post wakes the watcher")
                .unwrap();
        }
    }

    #[tokio::test]
    async fn a_spawned_child_does_not_inherit_the_descriptor() {
        let watcher =
            SessionLockWatcher::for_names(&test_name("exec-locked"), &test_name("exec-unlocked"))
                .unwrap();
        let fd = *watcher.fd.as_ref().unwrap().get_ref();
        // SAFETY: `fd` is open for the watcher's lifetime.
        let flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
        assert_ne!(flags, -1);
        assert_ne!(flags & libc::FD_CLOEXEC, 0);
    }

    #[tokio::test]
    async fn queued_posts_drain_in_one_wake() {
        let locked = test_name("drain-locked");
        let unlocked = test_name("drain-unlocked");
        let watcher = SessionLockWatcher::for_names(&locked, &unlocked).unwrap();
        post(&locked);
        post(&unlocked);
        tokio::time::sleep(Duration::from_millis(200)).await;
        tokio::time::timeout(Duration::from_secs(5), watcher.changed())
            .await
            .unwrap()
            .unwrap();
        assert!(
            tokio::time::timeout(Duration::from_millis(300), watcher.changed())
                .await
                .is_err(),
            "both posts were drained by the first wake"
        );
    }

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
