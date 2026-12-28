//! Keeps heavy work at utility QoS. launchd runs the daemon as Interactive, so
//! that permission reads keep up on a busy Mac (CHR-212).

use libc::qos_class_t;

/// Runs `work` with this thread at utility QoS, then puts the thread back.
/// A thread that `work` starts doesn't inherit utility. GCD work does.
pub(crate) fn at_utility<T>(work: impl FnOnce() -> T) -> T {
    let _restore = Restore(current());
    set(qos_class_t::QOS_CLASS_UTILITY);
    work()
}

struct Restore(qos_class_t);

impl Drop for Restore {
    fn drop(&mut self) {
        set(self.0);
    }
}

pub(crate) fn current() -> qos_class_t {
    let mut class = qos_class_t::QOS_CLASS_UNSPECIFIED;
    let mut priority = 0;
    // SAFETY: both pointers are valid for the call.
    unsafe { libc::pthread_get_qos_class_np(libc::pthread_self(), &mut class, &mut priority) };
    match class {
        qos_class_t::QOS_CLASS_UNSPECIFIED => qos_class_t::QOS_CLASS_DEFAULT,
        class => class,
    }
}

static QOS_FAILURE_LOGGED: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

fn set(class: qos_class_t) {
    // SAFETY: it takes no pointers.
    let rc = unsafe { libc::pthread_set_qos_class_self_np(class, 0) };
    if rc != 0 {
        note_qos_failure(&QOS_FAILURE_LOGGED, rc);
    }
}

/// Logs a QoS failure unless one was logged before. Returns whether it logged.
fn note_qos_failure(logged: &std::sync::atomic::AtomicBool, rc: libc::c_int) -> bool {
    let first = !logged.swap(true, std::sync::atomic::Ordering::Relaxed);
    if first {
        #[expect(clippy::disallowed_macros, reason = "latched, once per process")]
        {
            log::warn!("could not set a thread's QoS: error {rc}; later failures aren't logged");
        }
    }
    first
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_qos_failure_logs_once_per_process() {
        let logged = std::sync::atomic::AtomicBool::new(false);
        let log = crate::test_log::start();
        assert!(note_qos_failure(&logged, 22));
        assert!(!note_qos_failure(&logged, 22));
        let lines = log.take();
        let warns =
            crate::test_log::matching(&lines, log::Level::Warn, "could not set a thread's QoS");
        assert_eq!(warns.len(), 1, "{lines:#?}");
        assert_eq!(
            warns[0].text,
            "could not set a thread's QoS: error 22; later failures aren't logged"
        );
    }

    fn raw() -> u32 {
        current() as u32
    }

    #[test]
    fn work_runs_at_utility_and_the_thread_is_put_back() {
        let before = raw();
        let utility = qos_class_t::QOS_CLASS_UTILITY as u32;
        assert_ne!(before, utility);
        assert_eq!(at_utility(raw), utility);
        assert_eq!(raw(), before);
    }

    #[test]
    fn a_panic_puts_the_thread_back() {
        let before = raw();
        let caught = std::panic::catch_unwind(|| at_utility(|| panic!("on purpose")));
        assert!(caught.is_err());
        assert_eq!(raw(), before);
    }
}
