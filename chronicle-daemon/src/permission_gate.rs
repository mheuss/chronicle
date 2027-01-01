//! Pure decisions for the permission monitor's reads (design §3, §4),
//! and for the held Resume reply (CHR-187).
//! Nothing here touches the supervisor, the audio pipeline or the settings file.

#![allow(
    clippy::disallowed_macros,
    reason = "unavailable reads go through a limiter, except one line per gate close by a streak; or one line per held resume reply"
)]

use std::future::Future;
use std::time::Duration;

use chronicle_ipc::MicState;
use tokio::sync::watch;

use crate::capture_supervisor::{Gates, ReconcileOutcome};
use crate::limited_log::LimitedLog;
use crate::permissions::PermissionRead;

/// How often the monitor reads (design §2, AD6).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum MonitorMode {
    Gated,
    Permitted,
    Idle,
}

impl MonitorMode {
    pub(crate) fn interval(self) -> Option<Duration> {
        match self {
            Self::Gated => Some(Duration::from_secs(2)),
            Self::Permitted => Some(Duration::from_secs(5)),
            Self::Idle => None,
        }
    }
}

pub(crate) fn mode_for(g: Gates) -> MonitorMode {
    if g.user_paused || g.system_asleep || g.screen_locked {
        MonitorMode::Idle
    } else if g.sr_denied || g.sr_stale {
        MonitorMode::Gated
    } else {
        MonitorMode::Permitted
    }
}

/// What the monitor watches: its mode, the supervisor's idle epoch and the
/// event loop's mic generation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct MonitorState {
    pub mode: MonitorMode,
    pub epoch: u64,
    pub mic_generation: u64,
}

pub(crate) fn state_for(g: Gates, mic_generation: u64) -> MonitorState {
    MonitorState {
        mode: mode_for(g),
        epoch: g.idle_epoch,
        mic_generation,
    }
}

/// Publish the state only when it changed.
/// An unchanged state must not interrupt the monitor's wait.
pub(crate) fn publish_state(tx: &watch::Sender<MonitorState>, gates: Gates, mic_generation: u64) {
    let state = state_for(gates, mic_generation);
    tx.send_if_modified(|m| {
        if *m == state {
            false
        } else {
            *m = state;
            true
        }
    });
}

/// The screen arm acts on a read only if it was taken in the current idle epoch.
/// Capture must also be neither paused, asleep nor locked. See design §3 Step 1 and AD14.
pub(crate) fn accept_screen_read(read_epoch: u64, g: Gates) -> bool {
    read_epoch == g.idle_epoch && !g.user_paused && !g.system_asleep && !g.screen_locked
}

/// The mic arm acts on a read only if no mic command has succeeded, and no
/// capture start has decided the mic, since the read started (design §3, AD20).
pub(crate) fn accept_mic_read(read_generation: u64, current_generation: u64) -> bool {
    read_generation == current_generation
}

/// True when the reconcile started capture, which reads the mic and decides
/// it. A mic read spawned before that is older than the decision. A failed
/// start returns before it touches the mic.
pub(crate) fn start_decides_mic(outcome: &ReconcileOutcome) -> bool {
    matches!(outcome, ReconcileOutcome::Started)
}

/// Publish the new state before the reconcile runs.
/// The monitor then stops reading before a teardown begins (design §1.2, AD21).
pub(crate) async fn publish_then_reconcile(
    tx: &watch::Sender<MonitorState>,
    gates: Gates,
    mic_generation: u64,
    reconcile: impl Future<Output = ReconcileOutcome>,
) -> ReconcileOutcome {
    publish_state(tx, gates, mic_generation);
    reconcile.await
}

/// Unavailable reads in a row that set the Screen Recording gate (AD7).
pub(crate) const UNAVAILABLE_LIMIT: u8 = 3;

/// Decides the Screen Recording gate from each read (design §3 Step 1).
pub(crate) struct SrGate {
    unavailable_streak: u8,
    /// A flapping helper resets the streak on every answered read, so the
    /// streak's lines go through a limiter (ADR-029), except the line for the
    /// read that closes the gate. If an outage starts within a minute of an
    /// earlier line, its recovery line may be missing or count too few reads.
    /// The gate's own line shows the reopen.
    unavailable: LimitedLog,
}

impl Default for SrGate {
    fn default() -> Self {
        Self {
            unavailable_streak: 0,
            unavailable: LimitedLog::new(module_path!()),
        }
    }
}

impl SrGate {
    fn answered(&mut self) {
        self.unavailable_streak = 0;
        self.unavailable
            .recovered(format_args!("screen recording reads answer again"));
    }

    /// Returns `Some(new_denied)` when `set_sr_denied` must run.
    pub(crate) fn decide(
        &mut self,
        denied_now: bool,
        stale_now: bool,
        read: PermissionRead,
    ) -> Option<bool> {
        match read {
            PermissionRead::Authorized => {
                self.answered();
                (denied_now || stale_now).then_some(false)
            }
            PermissionRead::Denied | PermissionRead::Restricted | PermissionRead::NotDetermined => {
                self.answered();
                (!denied_now).then_some(true)
            }
            PermissionRead::Unavailable => {
                self.unavailable_streak = self.unavailable_streak.saturating_add(1);
                let streak = self.unavailable_streak;
                if streak == UNAVAILABLE_LIMIT && !denied_now {
                    // This read closes the gate, so it logs even inside the
                    // limiter's period.
                    self.unavailable.count();
                    log::warn!("screen recording read unavailable ({streak}/{UNAVAILABLE_LIMIT})");
                } else if streak <= UNAVAILABLE_LIMIT {
                    self.unavailable.failed(
                        log::Level::Warn,
                        format_args!(
                            "screen recording read unavailable ({streak}/{UNAVAILABLE_LIMIT})"
                        ),
                    );
                } else {
                    self.unavailable.count();
                }
                (self.unavailable_streak >= UNAVAILABLE_LIMIT && !denied_now).then_some(true)
            }
        }
    }
}

/// True when the mic arm must call `reapply_mic_gate` (design §3 Step 2).
pub(crate) fn mic_tick_calls_gate(
    read: PermissionRead,
    atom: MicState,
    intent_on: bool,
    capture_running: bool,
) -> bool {
    match read {
        // Drop, whatever the atom holds (AD17).
        PermissionRead::Denied | PermissionRead::Restricted | PermissionRead::NotDetermined => true,
        // Drop, except from Error or NoDevice. The gate would store Off there.
        // The next Authorized read would then restart the mic.
        PermissionRead::Unavailable => !matches!(atom, MicState::Error | MicState::NoDevice),
        // Restart, only after a drop caused by an Unavailable read. Never from
        // Error or NoDevice.
        PermissionRead::Authorized => atom == MicState::Off && intent_on && capture_running,
    }
}

/// The exit code when the start right after a grant fails with no stream left
/// (design §4). A poisoned start falls through to `route_reconcile_outcome`,
/// which exits with code 3. The screen arm's reconcile is the only start that
/// can follow a grant.
pub(crate) fn exit_after_grant(granted: bool, outcome: &ReconcileOutcome) -> Option<u8> {
    (granted
        && matches!(
            outcome,
            ReconcileOutcome::StartFailed {
                partial_teardown: false
            }
        ))
    .then_some(EXIT_RESTART_FOR_PERMISSIONS)
}

/// Exit code 4: restart for fresh permissions (design §4).
pub(crate) const EXIT_RESTART_FOR_PERMISSIONS: u8 = 4;

/// True when a gate change counts as a grant: the gate
/// was denied and the read cleared it. A read that only clears `sr_stale`
/// is not a grant (design §4, R1).
pub(crate) fn grant_cleared(denied_now: bool, new_denied: bool) -> bool {
    denied_now && !new_denied
}

/// How long a held Resume reply waits for the resume's first Screen Recording read (CHR-187).
pub(crate) const RESUME_READ_WAIT: Duration = Duration::from_secs(2);

/// True when only the stale Screen Recording read keeps capture down.
/// The monitor is then Gated, so a fresh read is on its way.
pub(crate) fn resume_waits_for_read(g: Gates, running: bool) -> bool {
    !running
        && g.sr_stale
        && !g.user_paused
        && !g.system_asleep
        && !g.screen_locked
        && !g.sr_denied
        && !g.hold
}

/// Why a held reply must be answered after a reconcile, or `None` to keep it.
pub(crate) fn held_answer_after_gate_change(g: Gates, running: bool) -> Option<AnswerReason> {
    if resume_waits_for_read(g, running) {
        None
    } else if g.screen_locked {
        Some(AnswerReason::Lock)
    } else if g.system_asleep {
        Some(AnswerReason::Sleep)
    } else {
        Some(AnswerReason::GateChanged)
    }
}

/// Why a held Resume reply was answered. Logged, never sent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AnswerReason {
    Read,
    Deadline,
    Command,
    Lock,
    Sleep,
    /// Capture started, or another stop gate turned on.
    GateChanged,
}

struct HeldResume {
    reply: std::sync::mpsc::SyncSender<bool>,
    due: tokio::time::Instant,
}

impl HeldResume {
    fn new(reply: std::sync::mpsc::SyncSender<bool>, now: tokio::time::Instant) -> Self {
        Self {
            reply,
            due: now + RESUME_READ_WAIT,
        }
    }

    fn due(&self) -> tokio::time::Instant {
        self.due
    }

    /// Replies "not paused": the resume was applied.
    fn answer(self, why: AnswerReason) {
        log::info!("held resume answered: {why:?}");
        let _ = self.reply.send(false);
    }
}

/// Pending while nothing is held, so the select arm never fires empty.
pub(crate) async fn held_resume_due(due: Option<tokio::time::Instant>) {
    match due {
        Some(d) => tokio::time::sleep_until(d).await,
        None => std::future::pending().await,
    }
}

/// The event loop's one held Resume reply.
#[derive(Default)]
pub(crate) struct HeldSlot(Option<HeldResume>);

impl HeldSlot {
    fn hold(&mut self, reply: std::sync::mpsc::SyncSender<bool>, now: tokio::time::Instant) {
        debug_assert!(
            self.0.is_none(),
            "answer the held reply before holding another"
        );
        self.0 = Some(HeldResume::new(reply, now));
    }

    /// The capture arm's reply: answers any held reply, then holds this one
    /// if only the stale read keeps capture down, else replies `paused`.
    pub(crate) fn reply_or_hold(
        &mut self,
        g: Gates,
        running: bool,
        reply: std::sync::mpsc::SyncSender<bool>,
        paused: bool,
        now: tokio::time::Instant,
    ) {
        self.on_command();
        if resume_waits_for_read(g, running) {
            self.hold(reply, now);
        } else {
            let _ = reply.send(paused);
        }
    }

    pub(crate) fn due(&self) -> Option<tokio::time::Instant> {
        self.0.as_ref().map(HeldResume::due)
    }

    fn on_command(&mut self) {
        self.answer(AnswerReason::Command);
    }

    pub(crate) fn on_accepted_read(&mut self) {
        self.answer(AnswerReason::Read);
    }

    pub(crate) fn on_deadline(&mut self) {
        self.answer(AnswerReason::Deadline);
    }

    /// Answers when the reconcile started capture or turned on a stop gate.
    pub(crate) fn after_reconcile(&mut self, g: Gates, running: bool) {
        if self.0.is_some()
            && let Some(why) = held_answer_after_gate_change(g, running)
        {
            self.answer(why);
        }
    }

    /// Drops the sender without sending, so the handler sees `Disconnected`.
    pub(crate) fn drain(&mut self) {
        self.0 = None;
    }

    fn answer(&mut self, why: AnswerReason) {
        if let Some(h) = self.0.take() {
            h.answer(why);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use PermissionRead::*;

    fn gates(user_paused: bool, system_asleep: bool, sr_denied: bool, sr_stale: bool) -> Gates {
        Gates {
            user_paused,
            system_asleep,
            sr_denied,
            sr_stale,
            idle_epoch: 0,
            ..Gates::default()
        }
    }

    #[test]
    fn mode_table() {
        assert_eq!(
            mode_for(gates(false, false, false, false)),
            MonitorMode::Permitted
        );
        assert_eq!(
            mode_for(gates(false, false, true, false)),
            MonitorMode::Gated
        );
        assert_eq!(
            mode_for(gates(false, false, false, true)),
            MonitorMode::Gated
        );
        assert_eq!(mode_for(gates(true, false, true, true)), MonitorMode::Idle);
        assert_eq!(
            mode_for(gates(false, true, false, false)),
            MonitorMode::Idle
        );
        assert_eq!(MonitorMode::Gated.interval(), Some(Duration::from_secs(2)));
        assert_eq!(
            MonitorMode::Permitted.interval(),
            Some(Duration::from_secs(5))
        );
        assert_eq!(MonitorMode::Idle.interval(), None);
    }

    #[test]
    fn publish_state_skips_an_unchanged_state() {
        let (tx, mut rx) = watch::channel(state_for(gates(false, false, false, false), 0));
        publish_state(&tx, gates(false, false, false, false), 0);
        assert!(!rx.has_changed().unwrap());
        publish_state(
            &tx,
            Gates {
                idle_epoch: 1,
                ..gates(true, false, false, true)
            },
            2,
        );
        assert!(rx.has_changed().unwrap());
        assert_eq!(
            *rx.borrow_and_update(),
            MonitorState {
                mode: MonitorMode::Idle,
                epoch: 1,
                mic_generation: 2
            }
        );
    }

    #[test]
    fn a_mic_read_from_an_older_generation_is_dropped() {
        assert!(
            !accept_mic_read(0, 1),
            "a read taken before the user's command"
        );
        assert!(accept_mic_read(1, 1));
    }

    #[tokio::test(start_paused = true)]
    async fn publish_happens_before_a_held_open_reconcile() {
        let (tx, rx) = watch::channel(state_for(gates(false, false, false, false), 0));
        let (release, held) = tokio::sync::oneshot::channel::<()>();
        let paused = Gates {
            idle_epoch: 1,
            ..gates(true, false, false, true)
        };
        let task = tokio::spawn(async move {
            publish_then_reconcile(&tx, paused, 0, async move {
                held.await.unwrap();
                ReconcileOutcome::Stopped
            })
            .await
        });
        tokio::time::sleep(Duration::from_millis(10)).await;
        assert_eq!(
            rx.borrow().mode,
            MonitorMode::Idle,
            "the monitor sees Idle during the teardown"
        );
        release.send(()).unwrap();
        assert_eq!(task.await.unwrap(), ReconcileOutcome::Stopped);
    }

    #[test]
    fn a_read_from_an_older_epoch_is_dropped() {
        // The in-flight case: the read started in epoch 0, then a pause and
        // a resume moved the supervisor to epoch 1.
        assert!(!accept_screen_read(
            0,
            Gates {
                idle_epoch: 1,
                ..gates(false, false, false, true)
            }
        ));
        assert!(accept_screen_read(
            1,
            Gates {
                idle_epoch: 1,
                ..gates(false, false, false, true)
            }
        ));
    }

    #[test]
    fn a_read_arriving_while_idle_is_dropped() {
        // The queued case: the read was published before the pause. The loop
        // picked it up after the pause arm ran.
        assert!(!accept_screen_read(0, gates(true, false, false, true)));
        assert!(!accept_screen_read(0, gates(false, true, false, true)));
    }

    #[test]
    fn a_locked_screen_idles_the_monitor() {
        let locked = Gates {
            screen_locked: true,
            ..gates(false, false, false, false)
        };
        assert_eq!(mode_for(locked), MonitorMode::Idle);
        let locked_and_denied = Gates {
            screen_locked: true,
            ..gates(false, false, true, true)
        };
        assert_eq!(mode_for(locked_and_denied), MonitorMode::Idle);
    }

    #[test]
    fn a_read_arriving_while_locked_is_dropped() {
        assert!(!accept_screen_read(
            0,
            Gates {
                screen_locked: true,
                ..gates(false, false, false, false)
            }
        ));
    }

    #[test]
    fn sr_gate_table() {
        let mut g = SrGate::default();
        assert_eq!(g.decide(false, false, Authorized), None);
        assert_eq!(g.decide(true, false, Authorized), Some(false));
        assert_eq!(g.decide(false, true, Authorized), Some(false));
        for read in [Denied, Restricted, NotDetermined] {
            assert_eq!(g.decide(false, false, read), Some(true));
            assert_eq!(g.decide(true, false, read), None);
        }
    }

    #[test]
    fn unavailable_never_clears_the_gate() {
        let mut g = SrGate::default();
        for _ in 0..5 {
            assert_eq!(g.decide(true, true, Unavailable), None);
        }
    }

    #[test]
    fn three_unavailable_reads_set_the_gate() {
        let mut g = SrGate::default();
        assert_eq!(g.decide(false, false, Unavailable), None);
        assert_eq!(g.decide(false, false, Unavailable), None);
        assert_eq!(g.decide(false, false, Unavailable), Some(true));
    }

    #[tokio::test(start_paused = true)]
    async fn a_flapping_sr_helper_stores_a_few_lines_and_a_close_still_logs() {
        let mut g = SrGate::default();
        let lines = crate::test_log::start();
        // Five minutes of reads every 2 s, alternating.
        for i in 0..150 {
            let read = if i % 2 == 0 { Authorized } else { Unavailable };
            assert_eq!(g.decide(false, false, read), None);
            tokio::time::advance(Duration::from_secs(2)).await;
        }
        let flap = lines.take();
        let stored: Vec<_> = flap
            .iter()
            .filter(|l| l.level <= log::Level::Info && l.text.starts_with("screen recording"))
            .map(|l| l.text.as_str())
            .collect();
        assert!(stored.len() <= 12, "{stored:#?}");
        assert_eq!(
            stored[..2],
            [
                "screen recording read unavailable (1/3)",
                "screen recording reads answer again after 1 failures",
            ]
        );
        // Inside the limiter's period, the read that closes the gate still logs.
        assert_eq!(g.decide(false, false, Authorized), None);
        assert_eq!(g.decide(false, false, Unavailable), None);
        assert_eq!(g.decide(false, false, Unavailable), None);
        assert_eq!(g.decide(false, false, Unavailable), Some(true));
        let close = lines.take();
        let warns = crate::test_log::matching(&close, log::Level::Warn, "screen recording");
        let texts: Vec<_> = warns.iter().map(|l| l.text.as_str()).collect();
        assert_eq!(texts, ["screen recording read unavailable (3/3)"]);
    }

    #[tokio::test(start_paused = true)]
    async fn an_sr_outage_after_a_quiet_minute_recovers_with_its_count() {
        let mut g = SrGate::default();
        let lines = crate::test_log::start();
        for _ in 0..10 {
            g.decide(false, false, Unavailable);
            tokio::time::advance(Duration::from_secs(2)).await;
        }
        assert_eq!(g.decide(true, false, Authorized), Some(false));
        let lines = lines.take();
        let stored: Vec<_> = lines
            .iter()
            .filter(|l| l.level <= log::Level::Info && l.text.starts_with("screen recording"))
            .map(|l| l.text.as_str())
            .collect();
        assert_eq!(
            stored,
            [
                "screen recording read unavailable (1/3)",
                "screen recording read unavailable (3/3)",
                "screen recording reads answer again after 10 failures",
            ]
        );
    }

    #[tokio::test(start_paused = true)]
    async fn unavailable_streaks_under_a_closed_gate_stay_limited() {
        let mut g = SrGate::default();
        let lines = crate::test_log::start();
        for _ in 0..38 {
            assert_eq!(g.decide(true, false, Denied), None);
            tokio::time::advance(Duration::from_secs(2)).await;
            for _ in 0..3 {
                assert_eq!(g.decide(true, false, Unavailable), None);
                tokio::time::advance(Duration::from_secs(2)).await;
            }
        }
        let lines = lines.take();
        let stored: Vec<_> = lines
            .iter()
            .filter(|l| l.level <= log::Level::Info && l.text.starts_with("screen recording"))
            .map(|l| l.text.as_str())
            .collect();
        assert!(stored.len() <= 12, "{stored:#?}");
        assert_eq!(
            stored[..2],
            [
                "screen recording read unavailable (1/3)",
                "screen recording reads answer again after 3 failures",
            ]
        );
    }

    #[test]
    fn a_real_read_resets_the_streak() {
        let mut g = SrGate::default();
        g.decide(false, false, Unavailable);
        g.decide(false, false, Unavailable);
        assert_eq!(g.decide(false, false, Authorized), None);
        assert_eq!(g.decide(false, false, Unavailable), None);
        assert_eq!(g.decide(false, false, Unavailable), None);
        assert_eq!(g.decide(false, false, Unavailable), Some(true));
    }

    const READS: [PermissionRead; 5] = [Authorized, Denied, Restricted, NotDetermined, Unavailable];
    const ATOMS: [MicState; 5] = [
        MicState::Off,
        MicState::On,
        MicState::PermissionDenied,
        MicState::Error,
        MicState::NoDevice,
    ];

    /// The design's two cases (design §3 Step 2), written as data rather
    /// than as the function's own match.
    fn expected(read: PermissionRead, atom: MicState, intent: bool, running: bool) -> bool {
        let failed_start = atom == MicState::Error || atom == MicState::NoDevice;
        let drop = read != Authorized && !(read == Unavailable && failed_start);
        let restart = read == Authorized && atom == MicState::Off && intent && running;
        drop || restart
    }

    #[test]
    fn mic_tick_table() {
        for read in READS {
            for atom in ATOMS {
                for intent in [false, true] {
                    for running in [false, true] {
                        assert_eq!(
                            mic_tick_calls_gate(read, atom, intent, running),
                            expected(read, atom, intent, running),
                            "read={read:?} atom={atom:?} intent={intent} running={running}"
                        );
                    }
                }
            }
        }
    }

    /// CHR-95's gate result for one call when every audio pipeline call
    /// succeeds: the atom it stores and whether it keeps the saved intent.
    /// A failed start, or a failed drop on a plain stop, stores Error instead,
    /// which this model omits.
    fn gate_result(read: PermissionRead, intent: bool, running: bool) -> (MicState, bool) {
        let missing = matches!(read, Denied | Restricted | NotDetermined);
        let atom = if read == Authorized && intent && running {
            MicState::On
        } else {
            MicState::Off
        };
        (atom, intent && !missing)
    }

    /// Run a sequence of reads through the tick and the modelled gate.
    fn run_ticks(
        reads: &[PermissionRead],
        mut atom: MicState,
        mut intent: bool,
        running: bool,
    ) -> (MicState, bool) {
        for &read in reads {
            if mic_tick_calls_gate(read, atom, intent, running) {
                (atom, intent) = gate_result(read, intent, running);
            }
        }
        (atom, intent)
    }

    /// The regression sequences (design §3 Step 2, Drop case).
    #[test]
    fn mic_tick_sequences() {
        // On, Unavailable, Denied, Authorized: the mic ends off, intent cleared.
        assert_eq!(
            run_ticks(&[Unavailable, Denied, Authorized], MicState::On, true, true),
            (MicState::Off, false)
        );
        // A Screen Recording teardown left the atom Off in the tick of a mic
        // Denied, with capture not running: the intent is still cleared.
        assert_eq!(
            run_ticks(&[Denied], MicState::Off, true, false),
            (MicState::Off, false)
        );
        // An Unavailable stop alone keeps the intent, and the next Authorized
        // read restarts the mic.
        assert_eq!(
            run_ticks(&[Unavailable, Authorized], MicState::On, true, true),
            (MicState::On, true)
        );
        // From Error, a revoke still clears the intent.
        // The grant after it starts nothing.
        assert_eq!(
            run_ticks(&[Denied, Authorized], MicState::Error, true, true),
            (MicState::Off, false)
        );
        // Error never restarts on an Authorized read.
        assert_eq!(
            run_ticks(&[Authorized], MicState::Error, true, true),
            (MicState::Error, true)
        );
        // An Unavailable read from Error makes no call. The grant after it
        // restarts nothing.
        assert_eq!(
            run_ticks(&[Unavailable, Authorized], MicState::Error, true, true),
            (MicState::Error, true)
        );
    }

    #[test]
    fn mic_tick_leaves_no_device_alone_until_a_revoke() {
        assert_eq!(
            run_ticks(&[Unavailable, Authorized], MicState::NoDevice, true, true),
            (MicState::NoDevice, true)
        );
        assert_eq!(
            run_ticks(&[Denied, Authorized], MicState::NoDevice, true, true),
            (MicState::Off, false)
        );
    }

    #[test]
    fn a_real_read_restarts_the_unavailable_count() {
        let mut gate = SrGate::default();
        assert_eq!(gate.decide(false, false, Unavailable), None);
        assert_eq!(gate.decide(false, false, Unavailable), None);
        assert_eq!(gate.decide(false, false, Denied), Some(true));
        assert_eq!(
            gate.decide(false, false, Unavailable),
            None,
            "count restarted"
        );
        assert_eq!(gate.decide(false, false, Unavailable), None);
        assert_eq!(gate.decide(false, false, Unavailable), Some(true));
    }

    #[test]
    fn authorized_clears_a_gate_that_is_denied_and_stale() {
        let mut gate = SrGate::default();
        assert_eq!(gate.decide(true, true, Authorized), Some(false));
    }

    #[test]
    fn only_a_start_decides_the_mic() {
        assert!(start_decides_mic(&ReconcileOutcome::Started));
        for outcome in [
            ReconcileOutcome::StartFailed {
                partial_teardown: false,
            },
            ReconcileOutcome::Stopped,
            ReconcileOutcome::NoChange,
            ReconcileOutcome::StopPoisoned,
        ] {
            assert!(!start_decides_mic(&outcome), "{outcome:?} reads no mic");
        }
    }

    #[test]
    fn only_clearing_a_real_denial_is_a_grant() {
        // (denied_now, new_denied) -> granted
        assert!(grant_cleared(true, false), "denied to allowed is a grant");
        assert!(
            !grant_cleared(false, false),
            "clearing only sr_stale is not a grant (R1)"
        );
        assert!(!grant_cleared(false, true), "a denial is not a grant");
        assert!(!grant_cleared(true, true), "still denied");
    }

    #[test]
    fn only_a_clean_failed_start_after_a_grant_exits() {
        let failed = ReconcileOutcome::StartFailed {
            partial_teardown: false,
        };
        assert_eq!(exit_after_grant(false, &failed), None, "no grant");
        assert_eq!(exit_after_grant(true, &ReconcileOutcome::Started), None);
        assert_eq!(exit_after_grant(true, &ReconcileOutcome::NoChange), None);
        assert_eq!(exit_after_grant(true, &failed), Some(4));
    }

    #[test]
    fn a_poisoned_start_after_a_grant_is_left_to_the_router() {
        let poisoned = ReconcileOutcome::StartFailed {
            partial_teardown: true,
        };
        assert_eq!(exit_after_grant(true, &poisoned), None);
    }

    fn held_gates() -> Gates {
        Gates {
            sr_stale: true,
            ..Gates::default()
        }
    }

    #[test]
    fn resume_waits_for_read_truth_table() {
        assert!(
            resume_waits_for_read(held_gates(), false),
            "only the stale read holds"
        );
        assert!(!resume_waits_for_read(held_gates(), true), "running");
        let cases: [(&str, Gates); 6] = [
            (
                "paused",
                Gates {
                    user_paused: true,
                    ..held_gates()
                },
            ),
            (
                "asleep",
                Gates {
                    system_asleep: true,
                    ..held_gates()
                },
            ),
            (
                "locked",
                Gates {
                    screen_locked: true,
                    ..held_gates()
                },
            ),
            (
                "denied",
                Gates {
                    sr_denied: true,
                    ..held_gates()
                },
            ),
            (
                "hold",
                Gates {
                    hold: true,
                    ..held_gates()
                },
            ),
            (
                "fresh read",
                Gates {
                    sr_stale: false,
                    ..held_gates()
                },
            ),
        ];
        for (name, g) in cases {
            assert!(!resume_waits_for_read(g, false), "{name}");
        }
    }

    #[test]
    fn resume_read_wait_is_two_seconds() {
        assert_eq!(RESUME_READ_WAIT, Duration::from_secs(2));
    }

    #[test]
    fn held_resume_due_is_resume_read_wait() {
        let (tx, _rx) = std::sync::mpsc::sync_channel::<bool>(1);
        let now = tokio::time::Instant::now();
        assert_eq!(HeldResume::new(tx, now).due(), now + RESUME_READ_WAIT);
    }

    #[test]
    fn held_resume_answer_sends_not_paused() {
        let (tx, rx) = std::sync::mpsc::sync_channel::<bool>(1);
        HeldResume::new(tx, tokio::time::Instant::now()).answer(AnswerReason::Read);
        assert_eq!(rx.try_recv(), Ok(false));
        assert_eq!(
            rx.try_recv(),
            Err(std::sync::mpsc::TryRecvError::Disconnected),
            "sent once"
        );
    }

    #[test]
    fn dropped_held_resume_disconnects() {
        let (tx, rx) = std::sync::mpsc::sync_channel::<bool>(1);
        drop(HeldResume::new(tx, tokio::time::Instant::now()));
        assert_eq!(
            rx.recv_timeout(Duration::from_millis(10)),
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected)
        );
    }

    #[test]
    fn held_slot_exits_empty_the_slot() {
        type Exit = fn(&mut HeldSlot);
        let exits: [(&str, Exit); 3] = [
            ("command", HeldSlot::on_command),
            ("read", HeldSlot::on_accepted_read),
            ("deadline", HeldSlot::on_deadline),
        ];
        for (name, exit) in exits {
            let (tx, rx) = std::sync::mpsc::sync_channel::<bool>(1);
            let mut slot = HeldSlot::default();
            slot.hold(tx, tokio::time::Instant::now());
            exit(&mut slot);
            assert_eq!(rx.try_recv(), Ok(false), "{name}");
            assert_eq!(slot.due(), None, "{name} empties the slot");
        }
    }

    #[test]
    fn held_slot_drain_disconnects() {
        let (tx, rx) = std::sync::mpsc::sync_channel::<bool>(1);
        let mut slot = HeldSlot::default();
        slot.hold(tx, tokio::time::Instant::now());
        slot.drain();
        assert_eq!(
            rx.recv_timeout(Duration::from_millis(10)),
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected)
        );
        assert_eq!(slot.due(), None);
    }

    #[tokio::test(start_paused = true)]
    async fn held_resume_due_pending_without_slot() {
        assert!(
            tokio::time::timeout(Duration::from_secs(3600), held_resume_due(None))
                .await
                .is_err(),
            "nothing held never fires"
        );
        let due = tokio::time::Instant::now() + RESUME_READ_WAIT;
        let mut fut = std::pin::pin!(held_resume_due(Some(due)));
        assert!(
            tokio::time::timeout(RESUME_READ_WAIT - Duration::from_millis(1), &mut fut)
                .await
                .is_err(),
            "not before due"
        );
        assert!(
            tokio::time::timeout(Duration::from_millis(2), &mut fut)
                .await
                .is_ok(),
            "fires at due"
        );
    }

    #[test]
    fn reply_or_hold_holds_a_stale_only_resume() {
        let (tx, rx) = std::sync::mpsc::sync_channel::<bool>(1);
        let mut slot = HeldSlot::default();
        slot.reply_or_hold(held_gates(), false, tx, false, tokio::time::Instant::now());
        assert_eq!(rx.try_recv(), Err(std::sync::mpsc::TryRecvError::Empty));
        assert!(slot.due().is_some());
    }

    #[test]
    fn reply_or_hold_replies_at_once_otherwise() {
        let cases: [(&str, Gates, bool, bool); 3] = [
            ("running", held_gates(), true, false),
            (
                "pause",
                Gates {
                    user_paused: true,
                    ..held_gates()
                },
                false,
                true,
            ),
            (
                "locked",
                Gates {
                    screen_locked: true,
                    ..held_gates()
                },
                false,
                false,
            ),
        ];
        for (name, g, running, paused) in cases {
            let (tx, rx) = std::sync::mpsc::sync_channel::<bool>(1);
            let mut slot = HeldSlot::default();
            slot.reply_or_hold(g, running, tx, paused, tokio::time::Instant::now());
            assert_eq!(rx.try_recv(), Ok(paused), "{name}");
            assert_eq!(slot.due(), None, "{name}");
        }
    }

    #[test]
    fn reply_or_hold_answers_the_held_reply_first() {
        let (first_tx, first_rx) = std::sync::mpsc::sync_channel::<bool>(1);
        let (second_tx, second_rx) = std::sync::mpsc::sync_channel::<bool>(1);
        let mut slot = HeldSlot::default();
        slot.hold(first_tx, tokio::time::Instant::now());
        slot.reply_or_hold(
            held_gates(),
            false,
            second_tx,
            false,
            tokio::time::Instant::now(),
        );
        assert_eq!(
            first_rx.try_recv(),
            Ok(false),
            "the first reply is answered"
        );
        assert_eq!(
            second_rx.try_recv(),
            Err(std::sync::mpsc::TryRecvError::Empty),
            "the second reply is held"
        );
    }

    #[test]
    fn reply_or_hold_pause_answers_then_replies_paused() {
        let (first_tx, first_rx) = std::sync::mpsc::sync_channel::<bool>(1);
        let (second_tx, second_rx) = std::sync::mpsc::sync_channel::<bool>(1);
        let mut slot = HeldSlot::default();
        slot.hold(first_tx, tokio::time::Instant::now());
        let paused = Gates {
            user_paused: true,
            ..held_gates()
        };
        slot.reply_or_hold(paused, false, second_tx, true, tokio::time::Instant::now());
        assert_eq!(
            first_rx.try_recv(),
            Ok(false),
            "the held resume is answered"
        );
        assert_eq!(second_rx.try_recv(), Ok(true), "the pause replies paused");
        assert_eq!(slot.due(), None);
    }

    #[cfg(debug_assertions)]
    #[test]
    #[should_panic(expected = "answer the held reply before holding another")]
    fn hold_over_a_held_reply_panics_in_debug() {
        let (first_tx, _first_rx) = std::sync::mpsc::sync_channel::<bool>(1);
        let (second_tx, _second_rx) = std::sync::mpsc::sync_channel::<bool>(1);
        let mut slot = HeldSlot::default();
        slot.hold(first_tx, tokio::time::Instant::now());
        slot.hold(second_tx, tokio::time::Instant::now());
    }

    #[test]
    fn held_answer_after_gate_change_reasons() {
        assert_eq!(held_answer_after_gate_change(held_gates(), false), None);
        assert_eq!(
            held_answer_after_gate_change(
                Gates {
                    screen_locked: true,
                    ..held_gates()
                },
                false
            ),
            Some(AnswerReason::Lock)
        );
        assert_eq!(
            held_answer_after_gate_change(
                Gates {
                    system_asleep: true,
                    ..held_gates()
                },
                false
            ),
            Some(AnswerReason::Sleep)
        );
        assert_eq!(
            held_answer_after_gate_change(
                Gates {
                    screen_locked: true,
                    system_asleep: true,
                    ..held_gates()
                },
                false
            ),
            Some(AnswerReason::Lock),
            "lock is checked first"
        );
        assert_eq!(
            held_answer_after_gate_change(held_gates(), true),
            Some(AnswerReason::GateChanged)
        );
        assert_eq!(
            held_answer_after_gate_change(
                Gates {
                    user_paused: true,
                    ..held_gates()
                },
                false
            ),
            Some(AnswerReason::GateChanged)
        );
    }

    #[test]
    fn held_slot_after_reconcile_keeps_while_waiting() {
        let (tx, rx) = std::sync::mpsc::sync_channel::<bool>(1);
        let mut slot = HeldSlot::default();
        slot.hold(tx, tokio::time::Instant::now());
        slot.after_reconcile(held_gates(), false);
        assert_eq!(rx.try_recv(), Err(std::sync::mpsc::TryRecvError::Empty));
        assert!(slot.due().is_some());
    }

    #[test]
    fn held_slot_after_reconcile_answers_a_lock() {
        let (tx, rx) = std::sync::mpsc::sync_channel::<bool>(1);
        let mut slot = HeldSlot::default();
        slot.hold(tx, tokio::time::Instant::now());
        slot.after_reconcile(
            Gates {
                screen_locked: true,
                ..held_gates()
            },
            false,
        );
        assert_eq!(rx.try_recv(), Ok(false));
        assert_eq!(slot.due(), None);
    }
}
