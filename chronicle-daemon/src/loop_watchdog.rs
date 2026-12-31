//! Ends the process when the daemon stops making progress, so launchd starts
//! a fresh one (CHR-198). The event loop records each `select!` arm it enters
//! in `LoopBeacon`, and a std thread reads it every `WATCHDOG_POLL`.

#![allow(
    clippy::disallowed_macros,
    reason = "once, at startup, if the watchdog thread can't start"
)]

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

/// Longest one arm, or boot, may run. Also the longest the event loop may go
/// without entering an arm once boot is done.
pub(crate) const ARM_LIMIT: Duration = Duration::from_secs(120);
/// Longest the process may run after SIGTERM or SIGINT.
pub(crate) const SIGNAL_DEADLINE: Duration = Duration::from_secs(28);
/// Longest a shutdown may run after the event loop exits with no signal.
pub(crate) const SHUTDOWN_LIMIT: Duration = Duration::from_secs(24);
/// How often the watchdog thread reads the beacon.
pub(crate) const WATCHDOG_POLL: Duration = Duration::from_secs(1);
/// The exit code of every watchdog exit.
pub(crate) const EXIT_CODE: u8 = 5;

/// `arm_state` keeps the arm id in its top 8 bits and the running arm's start
/// time, in microseconds, in these low 56 bits. That holds about 2,285 years.
const SINCE_MASK: u64 = (1 << 56) - 1;

fn pack(arm: LoopArm, now: u64) -> u64 {
    (u64::from(arm as u8) << 56) | (now / 1_000).clamp(1, SINCE_MASK)
}

fn unpack_arm(state: u64) -> Option<LoopArm> {
    LoopArm::from_id((state >> 56) as u8)
}

/// The start time in nanoseconds, or 0 when no arm is running.
fn unpack_since(state: u64) -> u64 {
    (state & SINCE_MASK) * 1_000
}

/// The event loop's `select!` arms, plus `Boot` for the boot reconcile
/// through `provisioning::boot`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub(crate) enum LoopArm {
    Boot = 1,
    Sigint,
    Sigterm,
    MonitorStopped,
    OcrStopped,
    StreamStop,
    ScreenRead,
    MicRead,
    MicCommand,
    CaptureCommand,
    ModelCommand,
    ProvisionEvent,
    Power,
    LockPost,
    StartRetry,
    StallTick,
    LockRecheck,
    HeldResume,
    ExclusionRefresh,
    ExclusionDrop,
    ExclusionDue,
    HoldEvents,
    ExclusionCommand,
}

impl LoopArm {
    const ALL: [LoopArm; 23] = [
        LoopArm::Boot,
        LoopArm::Sigint,
        LoopArm::Sigterm,
        LoopArm::MonitorStopped,
        LoopArm::OcrStopped,
        LoopArm::StreamStop,
        LoopArm::ScreenRead,
        LoopArm::MicRead,
        LoopArm::MicCommand,
        LoopArm::CaptureCommand,
        LoopArm::ModelCommand,
        LoopArm::ProvisionEvent,
        LoopArm::Power,
        LoopArm::LockPost,
        LoopArm::StartRetry,
        LoopArm::StallTick,
        LoopArm::LockRecheck,
        LoopArm::HeldResume,
        LoopArm::ExclusionRefresh,
        LoopArm::ExclusionDrop,
        LoopArm::ExclusionDue,
        LoopArm::HoldEvents,
        LoopArm::ExclusionCommand,
    ];

    fn from_id(id: u8) -> Option<Self> {
        Self::ALL.into_iter().find(|arm| *arm as u8 == id)
    }
}

/// What the event loop and the signal listener record for the watchdog.
/// Each time is nanoseconds from `base` plus 1, so 0 means unset.
pub(crate) struct LoopBeacon {
    base: Instant,
    arm_state: AtomicU64,
    last_entry: AtomicU64,
    signal_at: AtomicU64,
    loop_exited_at: AtomicU64,
}

impl LoopBeacon {
    pub(crate) fn new() -> Self {
        Self {
            base: Instant::now(),
            arm_state: AtomicU64::new(0),
            last_entry: AtomicU64::new(0),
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

    /// Records `arm` as running until the guard drops. `Boot` leaves
    /// `last_entry` unset; `boot_done` starts the stall check.
    pub(crate) fn enter(&self, arm: LoopArm) -> ArmGuard<'_> {
        let now = self.now();
        self.arm_state.store(pack(arm, now), Ordering::Release);
        if arm != LoopArm::Boot {
            self.last_entry.store(now, Ordering::Release);
        }
        ArmGuard(self)
    }

    /// Starts the stall check once boot ends, so the setup before the event
    /// loop's first arm is watched too.
    pub(crate) fn boot_done(&self) {
        self.last_entry.store(self.now(), Ordering::Release);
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
        let state = self.arm_state.load(Ordering::Acquire);
        Snapshot {
            arm: unpack_arm(state),
            arm_since: unpack_since(state),
            last_entry: self.last_entry.load(Ordering::Acquire),
            signal_at: self.signal_at.load(Ordering::Acquire),
            loop_exited_at: self.loop_exited_at.load(Ordering::Acquire),
        }
    }
}

/// Clears the running arm's start time on drop and keeps the arm, so the
/// fatal line can name the arm entered last.
pub(crate) struct ArmGuard<'a>(&'a LoopBeacon);

impl Drop for ArmGuard<'_> {
    fn drop(&mut self) {
        self.0.arm_state.fetch_and(!SINCE_MASK, Ordering::AcqRel);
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
    pub(crate) arm: Option<LoopArm>,
    pub(crate) arm_since: u64,
    pub(crate) last_entry: u64,
    pub(crate) signal_at: u64,
    pub(crate) loop_exited_at: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Verdict {
    Fine,
    SignalDeadline { elapsed: Duration },
    ShutdownHung { elapsed: Duration },
    ArmHung { arm: LoopArm, elapsed: Duration },
    LoopStalled { elapsed: Duration },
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
    if let (Some(arm), Some(e)) = (s.arm, elapsed(now, s.arm_since))
        && e > ARM_LIMIT
    {
        return Verdict::ArmHung { arm, elapsed: e };
    }
    if s.arm_since == 0
        && s.loop_exited_at == 0
        && let Some(e) = elapsed(now, s.last_entry)
        && e > ARM_LIMIT
    {
        return Verdict::LoopStalled { elapsed: e };
    }
    Verdict::Fine
}

fn yes_no(value: bool) -> &'static str {
    if value { "yes" } else { "no" }
}

fn arm_name(arm: Option<LoopArm>) -> String {
    arm.map_or_else(|| "none".to_string(), |arm| format!("{arm:?}"))
}

pub(crate) fn fatal_message(v: Verdict, s: Snapshot) -> Option<String> {
    match v {
        Verdict::Fine => None,
        Verdict::SignalDeadline { elapsed } => Some(format!(
            "process still running {}s after a shutdown signal (event loop exited: {}, last arm {}); exiting with code {EXIT_CODE}",
            elapsed.as_secs(),
            yes_no(s.loop_exited_at != 0),
            arm_name(s.arm),
        )),
        Verdict::ShutdownHung { elapsed } => Some(format!(
            "shutdown did not finish {}s after the event loop exited (last arm {}); exiting with code {EXIT_CODE}",
            elapsed.as_secs(),
            arm_name(s.arm),
        )),
        Verdict::ArmHung { arm, elapsed } => Some(format!(
            "event loop hung in arm {arm:?} for {}s; exiting with code {EXIT_CODE}",
            elapsed.as_secs(),
        )),
        Verdict::LoopStalled { elapsed } => Some(format!(
            "event loop started no arm for {}s (last arm {}); exiting with code {EXIT_CODE}",
            elapsed.as_secs(),
            arm_name(s.arm),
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
                // Clock first: a stamp written after it reads as under 1 µs,
                // so a stall between the reads can't age a finished arm past
                // 120 s.
                let now = beacon.now();
                let snapshot = beacon.snapshot();
                if let Some(message) = fatal_message(decide(snapshot, now), snapshot) {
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
/// lands while the event loop is hung. Both signals register before this
/// returns.
pub(crate) fn spawn_signal_listener(beacon: Arc<LoopBeacon>) -> std::io::Result<()> {
    let mut sigterm = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    let mut sigint = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::interrupt())?;
    tokio::spawn(async move {
        tokio::select! {
            _ = sigterm.recv() => {}
            _ = sigint.recv() => {}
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
            ..Snapshot::default()
        }
    }

    fn running(arm: LoopArm, arm_since: u64, last_entry: u64) -> Snapshot {
        Snapshot {
            arm: Some(arm),
            arm_since,
            last_entry,
            ..Snapshot::default()
        }
    }

    fn idle(last_arm: LoopArm, last_entry: u64) -> Snapshot {
        Snapshot {
            arm: Some(last_arm),
            last_entry,
            ..Snapshot::default()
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
    fn decide_treats_every_stamp_newer_than_now_as_no_time() {
        let s = Snapshot {
            arm: Some(LoopArm::StallTick),
            arm_since: 500 * S,
            last_entry: 500 * S,
            signal_at: 0,
            loop_exited_at: 500 * S,
        };
        assert_eq!(decide(s, S), Verdict::Fine);
        let idle = Snapshot {
            arm_since: 0,
            loop_exited_at: 0,
            ..s
        };
        assert_eq!(decide(idle, S), Verdict::Fine);
    }

    #[test]
    fn decide_treats_a_stamp_newer_than_now_as_no_time() {
        assert_eq!(decide(snap(40 * S, 0), S), Verdict::Fine);
    }

    #[test]
    fn decide_fires_arm_hung_only_after_120_s() {
        let s = running(LoopArm::CaptureCommand, S, S);
        assert_eq!(decide(s, 121 * S), Verdict::Fine);
        assert_eq!(
            decide(s, 121 * S + 1),
            Verdict::ArmHung {
                arm: LoopArm::CaptureCommand,
                elapsed: Duration::from_nanos(120 * S + 1)
            }
        );
    }

    #[test]
    fn decide_names_boot_when_boot_hangs() {
        let beacon = LoopBeacon::new();
        let _boot = beacon.enter(LoopArm::Boot);
        let s = beacon.snapshot();
        let verdict = decide(s, s.arm_since + 120 * S + 1);
        assert!(matches!(
            verdict,
            Verdict::ArmHung {
                arm: LoopArm::Boot,
                ..
            }
        ));
        assert_eq!(
            fatal_message(verdict, s).as_deref(),
            Some("event loop hung in arm Boot for 120s; exiting with code 5")
        );
    }

    #[test]
    fn decide_fires_loop_stalled_after_120_s_without_an_arm() {
        let s = idle(LoopArm::StallTick, S);
        assert_eq!(decide(s, 121 * S), Verdict::Fine);
        assert_eq!(
            decide(s, 121 * S + 1),
            Verdict::LoopStalled {
                elapsed: Duration::from_nanos(120 * S + 1)
            }
        );
    }

    #[test]
    fn decide_keeps_an_idle_loop_with_a_recent_entry_fine() {
        assert_eq!(
            decide(idle(LoopArm::StallTick, 5 * S), 120 * S),
            Verdict::Fine
        );
    }

    #[test]
    fn decide_keeps_the_stall_check_off_until_boot_is_done() {
        assert_eq!(decide(idle(LoopArm::Boot, 0), 3_600 * S), Verdict::Fine);
    }

    #[test]
    fn a_finished_boot_with_no_arm_trips_loop_stalled_after_120_s() {
        let beacon = LoopBeacon::new();
        drop(beacon.enter(LoopArm::Boot));
        beacon.boot_done();
        let s = beacon.snapshot();
        assert_ne!(s.last_entry, 0);
        assert_eq!(decide(s, s.last_entry + 120 * S), Verdict::Fine);
        assert_eq!(
            decide(s, s.last_entry + 120 * S + 1),
            Verdict::LoopStalled {
                elapsed: Duration::from_nanos(120 * S + 1)
            }
        );
    }

    #[test]
    fn decide_keeps_the_stall_check_off_after_the_loop_exits() {
        let s = Snapshot {
            loop_exited_at: 100 * S,
            ..idle(LoopArm::MonitorStopped, S)
        };
        assert_eq!(decide(s, 122 * S), Verdict::Fine);
    }

    #[test]
    fn decide_puts_the_signal_deadline_ahead_of_a_hung_arm() {
        let s = Snapshot {
            signal_at: S,
            ..running(LoopArm::StallTick, S, S)
        };
        assert!(matches!(decide(s, 200 * S), Verdict::SignalDeadline { .. }));
    }

    #[test]
    fn packed_start_times_stay_exact_to_the_microsecond_past_2_pow_56_ns() {
        let late = ((1u64 << 56) / 1_000 + 123_456) * 1_000;
        let state = pack(LoopArm::Power, late);
        assert_eq!(unpack_since(state), late);
        assert_eq!(unpack_arm(state), Some(LoopArm::Power));
        assert_ne!(unpack_since(pack(LoopArm::Power, 1)), 0);
    }

    #[test]
    fn arm_guard_clears_running_and_keeps_the_arm() {
        let beacon = LoopBeacon::new();
        {
            let _arm = beacon.enter(LoopArm::Power);
            let s = beacon.snapshot();
            assert_eq!(s.arm, Some(LoopArm::Power));
            assert_ne!(s.arm_since, 0);
            assert!(s.last_entry.abs_diff(s.arm_since) < 1_000);
        }
        let s = beacon.snapshot();
        assert_eq!(s.arm, Some(LoopArm::Power));
        assert_eq!(s.arm_since, 0);
        assert_ne!(s.last_entry, 0);
    }

    #[test]
    fn boot_entry_leaves_last_entry_unset() {
        let beacon = LoopBeacon::new();
        let _boot = beacon.enter(LoopArm::Boot);
        assert_eq!(beacon.snapshot().last_entry, 0);
    }

    #[test]
    fn every_arm_survives_the_packing() {
        let beacon = LoopBeacon::new();
        for arm in LoopArm::ALL {
            let _guard = beacon.enter(arm);
            assert_eq!(beacon.snapshot().arm, Some(arm));
        }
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
    fn fatal_messages_name_the_verdict_and_the_last_arm() {
        let s = Snapshot {
            signal_at: S,
            loop_exited_at: 2 * S,
            ..idle(LoopArm::Sigterm, S)
        };
        assert_eq!(
            fatal_message(
                Verdict::SignalDeadline {
                    elapsed: Duration::from_secs(28)
                },
                s
            )
            .as_deref(),
            Some(
                "process still running 28s after a shutdown signal (event loop exited: yes, last arm Sigterm); exiting with code 5"
            )
        );
        assert_eq!(
            fatal_message(
                Verdict::ShutdownHung {
                    elapsed: Duration::from_secs(25)
                },
                idle(LoopArm::StreamStop, S)
            )
            .as_deref(),
            Some(
                "shutdown did not finish 25s after the event loop exited (last arm StreamStop); exiting with code 5"
            )
        );
        assert_eq!(
            fatal_message(
                Verdict::LoopStalled {
                    elapsed: Duration::from_secs(121)
                },
                idle(LoopArm::StallTick, S)
            )
            .as_deref(),
            Some("event loop started no arm for 121s (last arm StallTick); exiting with code 5")
        );
        assert_eq!(
            fatal_message(
                Verdict::ShutdownHung {
                    elapsed: Duration::from_secs(25)
                },
                snap(0, S)
            )
            .as_deref(),
            Some(
                "shutdown did not finish 25s after the event loop exited (last arm none); exiting with code 5"
            )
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
