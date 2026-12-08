//! Ends the process when a shutdown stops making progress, so launchd starts
//! a fresh one (CHR-198). A std thread reads `LoopBeacon` every
//! `WATCHDOG_POLL` and exits with `EXIT_CODE` after a fatal line.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

/// Longest the process may run after SIGTERM or SIGINT.
pub(crate) const SIGNAL_DEADLINE: Duration = Duration::from_secs(28);
/// Longest a shutdown may run after the event loop exits with no signal.
pub(crate) const SHUTDOWN_LIMIT: Duration = Duration::from_secs(24);
/// How often the watchdog thread reads the beacon.
pub(crate) const WATCHDOG_POLL: Duration = Duration::from_secs(1);
/// The exit code of every watchdog exit.
pub(crate) const EXIT_CODE: u8 = 5;

/// What the signal listener and the event loop record for the watchdog.
/// Each time is nanoseconds from `base` plus 1, so 0 means unset.
pub(crate) struct LoopBeacon {
    base: Instant,
    signal_at: AtomicU64,
    loop_exited_at: AtomicU64,
}

impl LoopBeacon {
    pub(crate) fn new() -> Self {
        Self {
            base: Instant::now(),
            signal_at: AtomicU64::new(0),
            loop_exited_at: AtomicU64::new(0),
        }
    }

    /// The current time on the beacon's clock.
    pub(crate) fn now(&self) -> u64 {
        let nanos = Instant::now()
            .saturating_duration_since(self.base)
            .as_nanos();
        u64::try_from(nanos)
            .unwrap_or(u64::MAX - 1)
            .saturating_add(1)
    }

    /// Records the first shutdown signal. A later one keeps the first time.
    pub(crate) fn mark_signal(&self) {
        let _ = self
            .signal_at
            .compare_exchange(0, self.now(), Ordering::AcqRel, Ordering::Acquire);
    }

    /// A guard that records the event loop's exit when it drops.
    pub(crate) fn exit_guard(&self) -> ExitGuard<'_> {
        ExitGuard(self)
    }

    pub(crate) fn snapshot(&self) -> Snapshot {
        Snapshot {
            signal_at: self.signal_at.load(Ordering::Acquire),
            loop_exited_at: self.loop_exited_at.load(Ordering::Acquire),
        }
    }
}

pub(crate) struct ExitGuard<'a>(&'a LoopBeacon);

impl Drop for ExitGuard<'_> {
    fn drop(&mut self) {
        let beacon = self.0;
        let _ = beacon.loop_exited_at.compare_exchange(
            0,
            beacon.now(),
            Ordering::AcqRel,
            Ordering::Acquire,
        );
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Snapshot {
    pub(crate) signal_at: u64,
    pub(crate) loop_exited_at: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Verdict {
    Fine,
    SignalDeadline { elapsed: Duration },
    ShutdownHung { elapsed: Duration },
}

fn elapsed(now: u64, at: u64) -> Option<Duration> {
    (at != 0).then(|| Duration::from_nanos(now.saturating_sub(at)))
}

/// The first verdict whose condition holds.
pub(crate) fn decide(s: Snapshot, now: u64) -> Verdict {
    if let Some(e) = elapsed(now, s.signal_at)
        && e > SIGNAL_DEADLINE
    {
        return Verdict::SignalDeadline { elapsed: e };
    }
    if s.signal_at == 0
        && let Some(e) = elapsed(now, s.loop_exited_at)
        && e > SHUTDOWN_LIMIT
    {
        return Verdict::ShutdownHung { elapsed: e };
    }
    Verdict::Fine
}

fn yes_no(value: bool) -> &'static str {
    if value { "yes" } else { "no" }
}

pub(crate) fn fatal_message(v: Verdict, s: Snapshot) -> Option<String> {
    match v {
        Verdict::Fine => None,
        Verdict::SignalDeadline { elapsed } => Some(format!(
            "process still running {}s after a shutdown signal (event loop exited: {}); exiting with code {EXIT_CODE}",
            elapsed.as_secs(),
            yes_no(s.loop_exited_at != 0),
        )),
        Verdict::ShutdownHung { elapsed } => Some(format!(
            "shutdown did not finish {}s after the event loop exited; exiting with code {EXIT_CODE}",
            elapsed.as_secs(),
        )),
    }
}

/// Starts the watchdog thread, which runs until the process exits.
pub(crate) fn spawn(beacon: Arc<LoopBeacon>) {
    let spawned = std::thread::Builder::new()
        .name("loop-watchdog".into())
        .spawn(move || {
            loop {
                std::thread::sleep(WATCHDOG_POLL);
                let snapshot = beacon.snapshot();
                if let Some(message) = fatal_message(decide(snapshot, beacon.now()), snapshot) {
                    crate::logging::fatal_direct(&message);
                    std::process::exit(i32::from(EXIT_CODE));
                }
            }
        });
    if let Err(e) = spawned {
        log::error!(
            "loop watchdog failed to start: {e}; a hung event loop will not end the process"
        );
    }
}

/// Stamps the first SIGTERM or SIGINT from a task on a tokio worker, so it
/// lands while the event loop is hung. SIGTERM registers before this returns.
pub(crate) fn spawn_signal_listener(beacon: Arc<LoopBeacon>) -> std::io::Result<()> {
    let mut sigterm = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    tokio::spawn(async move {
        tokio::select! {
            _ = sigterm.recv() => {}
            Ok(()) = tokio::signal::ctrl_c() => {}
        }
        beacon.mark_signal();
    });
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const S: u64 = 1_000_000_000;

    fn snap(signal_at: u64, loop_exited_at: u64) -> Snapshot {
        Snapshot {
            signal_at,
            loop_exited_at,
        }
    }

    #[test]
    fn decide_is_fine_when_nothing_is_stamped() {
        assert_eq!(decide(snap(0, 0), 3_600 * S), Verdict::Fine);
    }

    #[test]
    fn decide_fires_the_signal_deadline_only_after_28_s() {
        assert_eq!(decide(snap(S, 0), 29 * S), Verdict::Fine);
        assert_eq!(
            decide(snap(S, 0), 29 * S + 1),
            Verdict::SignalDeadline {
                elapsed: Duration::from_nanos(28 * S + 1)
            }
        );
    }

    #[test]
    fn decide_fires_the_shutdown_limit_only_after_24_s_without_a_signal() {
        assert_eq!(decide(snap(0, S), 25 * S), Verdict::Fine);
        assert_eq!(
            decide(snap(0, S), 25 * S + 1),
            Verdict::ShutdownHung {
                elapsed: Duration::from_nanos(24 * S + 1)
            }
        );
    }

    #[test]
    fn decide_leaves_a_signalled_shutdown_to_the_signal_deadline() {
        assert_eq!(decide(snap(S, 2 * S), 28 * S), Verdict::Fine);
    }

    #[test]
    fn decide_treats_a_stamp_newer_than_now_as_no_time() {
        assert_eq!(decide(snap(40 * S, 0), S), Verdict::Fine);
    }

    #[test]
    fn mark_signal_keeps_the_first_signal() {
        let beacon = LoopBeacon::new();
        beacon.mark_signal();
        let first = beacon.snapshot().signal_at;
        std::thread::sleep(Duration::from_millis(2));
        beacon.mark_signal();
        assert_ne!(first, 0);
        assert_eq!(beacon.snapshot().signal_at, first);
    }

    #[test]
    fn exit_guard_stamps_the_loop_exit_on_an_early_return() {
        fn exits_early(beacon: &LoopBeacon, fail: Result<(), ()>) -> Result<(), ()> {
            let _exit = beacon.exit_guard();
            fail?;
            Ok(())
        }
        let beacon = LoopBeacon::new();
        assert_eq!(beacon.snapshot().loop_exited_at, 0);
        let _ = exits_early(&beacon, Err(()));
        assert_ne!(beacon.snapshot().loop_exited_at, 0);
    }

    #[test]
    fn fatal_messages_name_the_verdict() {
        assert_eq!(
            fatal_message(
                Verdict::SignalDeadline {
                    elapsed: Duration::from_secs(28)
                },
                snap(S, 2 * S)
            )
            .as_deref(),
            Some(
                "process still running 28s after a shutdown signal (event loop exited: yes); exiting with code 5"
            )
        );
        assert_eq!(
            fatal_message(
                Verdict::ShutdownHung {
                    elapsed: Duration::from_secs(25)
                },
                snap(0, S)
            )
            .as_deref(),
            Some("shutdown did not finish 25s after the event loop exited; exiting with code 5")
        );
        assert_eq!(fatal_message(Verdict::Fine, snap(0, 0)), None);
    }

    #[tokio::test]
    async fn a_signal_raised_before_the_first_recv_is_still_received() {
        use tokio::signal::unix::{SignalKind, signal};
        let mut stream = signal(SignalKind::user_defined1()).unwrap();
        // SAFETY: raise sends SIGUSR1 to this process only, and tokio's handler
        // for it is installed above.
        assert_eq!(unsafe { libc::raise(libc::SIGUSR1) }, 0);
        tokio::time::sleep(Duration::from_millis(50)).await;
        let wait = Duration::from_secs(2);
        assert!(
            tokio::time::timeout(wait, stream.recv()).await.is_ok(),
            "a stream created before the signal holds it until the first recv"
        );
    }

    #[tokio::test]
    async fn the_signal_listener_stamps_sigterm() {
        let beacon = Arc::new(LoopBeacon::new());
        spawn_signal_listener(Arc::clone(&beacon)).unwrap();
        // SAFETY: raise sends SIGTERM to this process only, and the listener
        // installed tokio's handler for it before returning.
        assert_eq!(unsafe { libc::raise(libc::SIGTERM) }, 0);
        let deadline = Instant::now() + Duration::from_secs(2);
        while beacon.snapshot().signal_at == 0 && Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_ne!(beacon.snapshot().signal_at, 0);
    }

    #[tokio::test]
    async fn two_listeners_for_one_signal_both_receive_it() {
        use tokio::signal::unix::{SignalKind, signal};
        let mut first = signal(SignalKind::user_defined2()).unwrap();
        let mut second = signal(SignalKind::user_defined2()).unwrap();
        // SAFETY: raise sends SIGUSR2 to this process only, and tokio's handler
        // for it is installed above.
        assert_eq!(unsafe { libc::raise(libc::SIGUSR2) }, 0);
        let wait = Duration::from_secs(2);
        assert!(tokio::time::timeout(wait, first.recv()).await.is_ok());
        assert!(tokio::time::timeout(wait, second.recv()).await.is_ok());
    }
}
