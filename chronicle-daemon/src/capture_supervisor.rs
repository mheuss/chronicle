//! Owns the capture runtime and reconciles it against six stop reasons:
//! user pause, system sleep, a locked screen, a missing Screen Recording
//! grant, a stale Screen Recording read, and a hold after a spent stream
//! death budget or a spent poison-exit budget.
//!
//! Display sleep without a lock has no flag. macOS ends the stream with
//! -3815, and StartRetry's fallback restarts capture once displays return.

#![allow(
    clippy::disallowed_macros,
    reason = "a few lines per state change, start or stop; the exclusion refresh line goes through a limiter"
)]

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use chronicle_audio::{AudioPipeline, CHANNEL_COUNT, SAMPLE_RATE};
use chronicle_capture::engine::RefreshResult;
use chronicle_capture::{CaptureConfig, CaptureError, EngineStatusProbe, StopCause, StreamStopped};
use chronicle_storage::Storage;
use chronicle_storage::screen_timeline::EndReason;
use tokio::sync::mpsc;

use crate::capture_runtime::{CaptureRuntime, CaptureRuntimeError, engine_poisoned};
use crate::mic_gate;
use crate::permissions;
use crate::pipeline::counters::PipelineCounters;
use crate::pipeline::sinks::{AppMetadataProvider, OcrSink};
use crate::session_lock::LockReading;
use crate::settings;
use crate::span_recorder::{Moment, SpanRecorder, SpanUpdate};
use crate::stall_watch::{self, StallCheck, StallWatch};

/// Reads the published screen lock state. Production passes `session_lock::read`.
pub type LockReader = Box<dyn Fn() -> LockReading + Send>;

/// What `reconcile()` decided to do, given the flags and current run state.
#[derive(Debug, PartialEq, Eq)]
enum ReconcileAction {
    Start,
    Stop,
    None,
}

/// Pure decision over the run predicate and the current run state. The
/// predicate itself is defined once — `CaptureSupervisor::should_run` — so a
/// new stop reason is added in exactly one place.
fn decide(should_run: bool, running: bool) -> ReconcileAction {
    match (should_run, running) {
        (true, false) => ReconcileAction::Start,
        (false, true) => ReconcileAction::Stop,
        _ => ReconcileAction::None,
    }
}

/// The result of a `reconcile()` call. A poisoned outcome exits
/// (`route_reconcile_outcome`), as does a clean start failure right after a
/// Screen Recording grant (`exit_after_grant`). Callers retry other failures.
///
/// `must_use`: discarding an outcome silently skips the StartRetry arm/reset
/// bookkeeping (`note_reconcile_outcome`) — exactly the bug class CHR-136
/// exists to prevent. Tests that genuinely don't care use `let _ =`.
#[must_use]
#[derive(Debug, PartialEq, Eq)]
pub enum ReconcileOutcome {
    Started,
    Stopped,
    NoChange,
    StartFailed {
        partial_teardown: bool,
    },
    /// A stop that left a stream possibly running.
    StopPoisoned,
}

/// A copy of the supervisor's stop flags.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Gates {
    pub user_paused: bool,
    pub system_asleep: bool,
    /// The screen is locked (CHR-57).
    pub screen_locked: bool,
    pub sr_denied: bool,
    pub sr_stale: bool,
    /// Capture is held after a spent death budget or a spent poison-exit budget.
    /// Only a pause, a sleep, a lock or a Screen Recording denial clears it.
    pub hold: bool,
    /// The supervisor's idle epoch (design §1.2).
    pub idle_epoch: u64,
}

/// What `Status` reports as the capture state. The assert "a phase must fit
/// in four bits" must name the last variant.
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CapturePhase {
    Unset = 0,
    Live,
    Paused,
    PermissionDenied,
    Held,
    Suspended,
    Recovering,
}

impl CapturePhase {
    pub fn from_u8(value: u8) -> Self {
        match value & 0x0F {
            1 => Self::Live,
            2 => Self::Paused,
            3 => Self::PermissionDenied,
            4 => Self::Held,
            5 => Self::Suspended,
            6 => Self::Recovering,
            _ => Self::Unset,
        }
    }
}

/// Why capture is held.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HoldReason {
    /// The stream death budget is spent.
    StreamDeaths,
    /// The daemon exited poisoned `POISON_EXIT_BUDGET` times in the window (ADR-034).
    PoisonExits,
}

impl HoldReason {
    fn bits(self) -> u8 {
        match self {
            Self::StreamDeaths => 1,
            Self::PoisonExits => 2,
        }
    }

    /// The `held_reason` word in `Status`.
    pub fn wire(self) -> &'static str {
        match self {
            Self::StreamDeaths => "stream_deaths",
            Self::PoisonExits => "poison_exits",
        }
    }
}

/// The hold reason in a phase mirror value, while the phase is `Held`.
pub(crate) fn held_reason(raw: u8) -> Option<HoldReason> {
    if CapturePhase::from_u8(raw) != CapturePhase::Held {
        return None;
    }
    match raw >> 4 {
        1 => Some(HoldReason::StreamDeaths),
        2 => Some(HoldReason::PoisonExits),
        _ => None,
    }
}

const _: () = assert!(
    CapturePhase::Recovering as u8 <= 0x0F,
    "a phase must fit in four bits"
);

/// The phase mirror's value: the phase in the low four bits, the hold reason
/// above them. One value, so `Status` reads both in one load.
pub(crate) fn phase_mirror_value(phase: CapturePhase, reason: Option<HoldReason>) -> u8 {
    let bits = match (phase, reason) {
        (CapturePhase::Held, Some(r)) => r.bits(),
        _ => 0,
    };
    phase as u8 | bits << 4
}

/// The first match wins. With no gate set and no runtime, capture waits on a
/// fresh read, a restart or a start retry.
pub fn capture_phase(g: Gates, running: bool) -> CapturePhase {
    if g.user_paused {
        return CapturePhase::Paused;
    }
    if g.sr_denied {
        return CapturePhase::PermissionDenied;
    }
    if g.hold {
        return CapturePhase::Held;
    }
    if g.system_asleep || g.screen_locked {
        return CapturePhase::Suspended;
    }
    if running {
        return CapturePhase::Live;
    }
    CapturePhase::Recovering
}

/// Why capture stops, from the gates at the stop. With none of these four set, a
/// stream failed.
fn end_reason(g: Gates) -> EndReason {
    if g.sr_denied {
        EndReason::Permission
    } else if g.user_paused {
        EndReason::Paused
    } else if g.screen_locked {
        EndReason::Locked
    } else if g.system_asleep {
        EndReason::Asleep
    } else {
        EndReason::Fault
    }
}

/// Retry schedule for failed capture starts at boot, wake, unlock or resume.
///
/// A start that fails at wake+~2 s usually races display re-registration —
/// SCK enumerates a transient, non-startable display (Task 20 runs 1–2 saw
/// transient IDs 146–151 and 4/4 wake-start failures at realistic cadence).
/// A login launch can land in the same window, so boot retries too.
/// Schedule: 5, 10, 20, 30, 30 s, then every 30 s until the incident ends.
/// Any non-StartFailed reconcile outcome ends the incident; the caller resets
/// the schedule. Every arm and every reset bumps the generation, so only the
/// most recently scheduled retry acts.
#[derive(Default)]
pub struct StartRetry {
    attempts: u32,
    in_fallback: bool,
    generation: u64,
}

/// What one failed start schedules next.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RetryStep {
    /// One of the first `MAX_ATTEMPTS` retries.
    Backoff(Duration),
    /// A retry after the backoff ran out. `entered` is true only on the first.
    Fallback { entered: bool },
}

impl RetryStep {
    pub fn delay(self) -> Duration {
        match self {
            Self::Backoff(delay) => delay,
            Self::Fallback { .. } => StartRetry::FALLBACK_DELAY,
        }
    }
}

impl StartRetry {
    pub const MAX_ATTEMPTS: u32 = 5;
    pub const FALLBACK_DELAY: Duration = Duration::from_secs(30);

    pub fn new() -> Self {
        Self::default()
    }

    /// Consume one step and return what to schedule.
    pub fn arm(&mut self) -> RetryStep {
        self.generation += 1;
        if self.attempts < Self::MAX_ATTEMPTS {
            self.attempts += 1;
            let secs = (5u64 << (self.attempts - 1)).min(30);
            return RetryStep::Backoff(Duration::from_secs(secs));
        }
        let entered = !self.in_fallback;
        self.in_fallback = true;
        RetryStep::Fallback { entered }
    }

    /// Backoff attempts armed so far in this incident (for log lines).
    pub fn attempt(&self) -> u32 {
        self.attempts
    }

    /// True once the backoff has run out in this incident.
    pub fn in_fallback(&self) -> bool {
        self.in_fallback
    }

    /// The generation of the latest arm or reset. A retry carries the one it was armed in.
    pub fn generation(&self) -> u64 {
        self.generation
    }

    /// End the incident: restore the schedule and make scheduled retries stale.
    pub fn reset(&mut self) {
        self.attempts = 0;
        self.in_fallback = false;
        self.generation += 1;
    }
}

/// What one stream death does to capture.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeathVerdict {
    Restart,
    Hold,
}

/// Counts stream deaths. Five with no healthy run between them hold capture.
/// Separate from `StartRetry`, which resets on every start.
#[derive(Debug, Default)]
pub struct DeathBudget {
    deaths: u32,
}

impl DeathBudget {
    pub const MAX_DEATHS: u32 = 5;
    pub const HEALTHY_RUN: Duration = Duration::from_secs(60);

    pub fn record(&mut self, ran_for: Duration) -> DeathVerdict {
        if ran_for >= Self::HEALTHY_RUN {
            self.deaths = 0;
        }
        self.deaths += 1;
        if self.deaths >= Self::MAX_DEATHS {
            DeathVerdict::Hold
        } else {
            DeathVerdict::Restart
        }
    }

    pub fn reset(&mut self) {
        self.deaths = 0;
    }
}

/// A stop notice acts only for the current run. A notice from an earlier run
/// must not stop a later runtime. With no runtime left, only a user stop
/// still acts, so a pause that lost the race to a sleep teardown is kept.
fn notice_acts(notice_run: u64, current_run: u64, running: bool, cause: StopCause) -> bool {
    notice_run == current_run && (running || cause == StopCause::UserStopped)
}

/// The level for a line on the start-attempt path. A quiet attempt logs at
/// debug, so the fallback's retries don't persist under oslog (ADR-020).
pub(crate) fn attempt_level(quiet: bool, level: log::Level) -> log::Level {
    if quiet { log::Level::Debug } else { level }
}

/// The level for the start-failure line. A partial teardown keeps error
/// level, quiet or not (design §3.4).
fn start_failure_level(quiet: bool, partial_teardown: bool) -> log::Level {
    attempt_level(quiet && !partial_teardown, log::Level::Error)
}

/// Drives the capture runtime against six stop reasons: user pause, system
/// sleep, a locked screen, a missing Screen Recording grant, a stale Screen
/// Recording read, and a hold after a spent stream death budget or a spent
/// poison-exit budget.
///
/// `AudioPipeline` is deliberately NOT a field. `reconcile()` borrows it as
/// `&'a AudioPipeline` so the borrow checker enforces ADR-009: the audio
/// handler outlives every SCStream registered on it. The `'a` lifetime on
/// the supervisor anchors the runtime's lifetime to the same audio borrow.
pub struct CaptureSupervisor<'a, M: AppMetadataProvider + 'static + ?Sized> {
    user_paused: bool,
    system_asleep: bool,
    /// The screen is locked, per the last reading that wasn't Unavailable.
    screen_locked: bool,
    lock_reader: LockReader,
    /// The last lock reading was Unavailable. Logged on change only.
    lock_unavailable: bool,
    /// Screen Recording is not authorized, per the last helper read (design §1.2).
    sr_denied: bool,
    /// Set on a paused boot and on every pause, sleep and failure that
    /// restarts. Cleared only by an Authorized read.
    /// A resume, wake or restart therefore never starts on a read taken before it.
    sr_stale: bool,
    /// IPC-visible mirror of the phase. Written by `publish_phase`.
    phase_mirror: Arc<AtomicU8>,
    /// Adds 1 on a pause, a sleep, a lock and a failure that restarts,
    /// so a read taken before it can be told apart.
    idle_epoch: u64,
    runtime: Option<CaptureRuntime<'a, M>>,
    storage: Arc<Storage>,
    metadata: Arc<M>,
    counters: Arc<PipelineCounters>,
    ocr_sink: Arc<dyn OcrSink>,
    probe_holder: Arc<Mutex<Option<EngineStatusProbe>>>,
    /// IPC-visible mirror of `user_paused`. Written by `mark_user_paused`,
    /// and kept here so the supervisor owns the persistence atom
    /// alongside the runtime. Unread by `reconcile()` — the supervisor's
    /// own `user_paused` field is the source of truth for decisions.
    capture_paused: Arc<AtomicBool>,
    mic_state_atom: Arc<AtomicU8>,
    base_dir: PathBuf,
    /// Drop counters handed to every engine this supervisor builds.
    ///
    /// Owned by `run` and cloned in here, because `start()` constructs a
    /// fresh `CaptureEngine` on every resume. An engine-owned counter would
    /// reset each cycle, making the reporter's deltas lossy and its totals
    /// non-monotonic.
    capture_drops: Arc<chronicle_capture::CaptureDropCounters>,
    /// The excluded list and filter coverage that every engine this builds
    /// shares.
    exclusion: Arc<chronicle_capture::exclusion::ExclusionState>,
    on_stop_poisoned: Arc<dyn Fn() + Send + Sync>,
    /// Adds 1 on every start attempt. Every stop notice carries the run it
    /// came from.
    run: u64,
    /// Handed to every engine so its stream delegates can report a stop.
    stop_notices: mpsc::Sender<StreamStopped>,
    /// When the last runtime started. A failure measures its run from here.
    started_at: Option<Instant>,
    deaths: DeathBudget,
    /// Set when the death budget or the poison-exit budget is spent. Only a
    /// pause, a sleep, a lock or a Screen Recording denial clears it.
    hold: bool,
    /// Why `hold` is set. `None` while it isn't.
    hold_reason: Option<HoldReason>,
    /// The poison-exit record. Clearing a `PoisonExits` hold deletes it.
    poison_record: Option<PathBuf>,
    /// The engine's frame interval. Both the capture config and the stall
    /// timing read it.
    frame_interval_secs: f64,
    /// Reset on every successful start and cleared when the runtime stops.
    stall: StallWatch,
    spans: SpanRecorder,
    /// Each display's exclusion hold starts and ends, from `exclusion`.
    hold_events: mpsc::UnboundedReceiver<chronicle_capture::exclusion::HoldEvent>,
    /// Limits the exclusion refresh's failure line (ADR-029).
    exclusion_log: crate::limited_log::LimitedLog,
    exclusion_schedule: ExclusionSchedule,
    hold_log: crate::limited_log::LimitedLog,
    hold_end_log: crate::limited_log::LimitedLog,
    hold_dropped_log: crate::limited_log::LimitedLog,
}

impl<'a, M: AppMetadataProvider + 'static + ?Sized> CaptureSupervisor<'a, M> {
    /// Construct a supervisor. `system_asleep` starts `false` — only
    /// `user_paused` is caller-provided because it's loaded from persisted
    /// settings on boot.
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        user_paused: bool,
        storage: Arc<Storage>,
        metadata: Arc<M>,
        counters: Arc<PipelineCounters>,
        ocr_sink: Arc<dyn OcrSink>,
        probe_holder: Arc<Mutex<Option<EngineStatusProbe>>>,
        capture_paused: Arc<AtomicBool>,
        mic_state_atom: Arc<AtomicU8>,
        base_dir: PathBuf,
        capture_drops: Arc<chronicle_capture::CaptureDropCounters>,
    ) -> Self {
        let frame_interval_secs = chronicle_capture::DEFAULT_FRAME_INTERVAL_SECS;
        let (stall_after, heartbeat) = stall_watch::stall_timing(frame_interval_secs);
        let (hold_tx, hold_events) = mpsc::unbounded_channel();
        Self {
            user_paused,
            system_asleep: false,
            screen_locked: false,
            lock_reader: Box::new(|| LockReading::Unlocked),
            lock_unavailable: false,
            sr_denied: false,
            // A boot with capture paused starts stale.
            sr_stale: user_paused,
            phase_mirror: Arc::new(AtomicU8::new(CapturePhase::Unset as u8)),
            idle_epoch: 0,
            runtime: None,
            storage,
            metadata,
            counters,
            ocr_sink,
            probe_holder,
            capture_paused,
            mic_state_atom,
            base_dir,
            capture_drops,
            exclusion: Arc::new(
                chronicle_capture::exclusion::ExclusionState::new(Arc::new(
                    chronicle_capture::windows::MacWindows,
                ))
                .with_hold_events(hold_tx),
            ),
            on_stop_poisoned: Arc::new(|| {}),
            run: 0,
            // Closed until `with_stop_notices`, so a notice sent here is dropped.
            stop_notices: mpsc::channel(1).0,
            started_at: None,
            deaths: DeathBudget::default(),
            hold: false,
            hold_reason: None,
            poison_record: None,
            frame_interval_secs,
            stall: StallWatch::new(stall_after),
            // Closed until `with_span_updates`, so an update sent here is dropped.
            spans: SpanRecorder::new(mpsc::unbounded_channel().0, heartbeat),
            hold_events,
            exclusion_log: crate::limited_log::LimitedLog::new(module_path!()),
            exclusion_schedule: ExclusionSchedule::default(),
            hold_log: crate::limited_log::LimitedLog::new(module_path!()),
            hold_end_log: crate::limited_log::LimitedLog::new(module_path!()),
            hold_dropped_log: crate::limited_log::LimitedLog::new(module_path!()),
        }
    }

    /// Run `hook` as soon as a runtime stop is known to be poisoned, before
    /// the stop waits on the store loop.
    pub fn with_on_stop_poisoned(mut self, hook: impl Fn() + Send + Sync + 'static) -> Self {
        self.on_stop_poisoned = Arc::new(hook);
        self
    }

    /// Clearing a `PoisonExits` hold deletes the record at `path`.
    pub fn with_poison_record(mut self, path: PathBuf) -> Self {
        self.poison_record = Some(path);
        self
    }

    /// Start held when the poison-exit budget is spent (ADR-034). A paused,
    /// locked or denied boot deletes the record instead. Call it after the
    /// poison record, lock reader and Screen Recording gate are set.
    pub fn with_poison_hold(mut self, spent: bool) -> Self {
        if !spent {
            return self;
        }
        debug_assert!(
            self.poison_record.is_some(),
            "with_poison_record runs before with_poison_hold"
        );
        if self.user_paused || self.screen_locked || self.sr_denied {
            log::info!("poison-exit budget spent; clearing it for a paused, locked or denied boot");
            self.clear_poison_record();
            return self;
        }
        self.hold = true;
        self.hold_reason = Some(HoldReason::PoisonExits);
        log::error!(
            "capture held: the daemon exited poisoned {} times within {} min for this build; \
             pause and resume to try again",
            crate::poison_exit_record::POISON_EXIT_BUDGET,
            crate::poison_exit_record::POISON_EXIT_WINDOW.as_secs() / 60
        );
        self.publish_phase();
        self
    }

    fn clear_poison_record(&self) {
        if let Some(path) = &self.poison_record {
            crate::poison_exit_record::clear(path);
        }
    }

    pub fn with_screen_recording_gate(mut self, denied: bool) -> Self {
        self.sr_denied = denied;
        self
    }

    /// Share `mirror` with `Status` and publish the current phase into it.
    /// Attach it after the other builders, so it starts at the boot gates.
    pub fn with_phase_mirror(mut self, mirror: Arc<AtomicU8>) -> Self {
        self.phase_mirror = mirror;
        self.publish_phase();
        self
    }

    pub fn with_stop_notices(mut self, tx: mpsc::Sender<StreamStopped>) -> Self {
        self.stop_notices = tx;
        self
    }

    /// Use `exclusion`, shared with the IPC handler, in place of the
    /// supervisor's own, with `hold_events` from its hold-event sender.
    pub fn with_exclusion(
        mut self,
        exclusion: Arc<chronicle_capture::exclusion::ExclusionState>,
        hold_events: mpsc::UnboundedReceiver<chronicle_capture::exclusion::HoldEvent>,
    ) -> Self {
        self.exclusion = exclusion;
        self.hold_events = hold_events;
        self
    }

    pub fn with_span_updates(mut self, tx: mpsc::UnboundedSender<Vec<SpanUpdate>>) -> Self {
        let heartbeat = stall_watch::stall_timing(self.frame_interval_secs).1;
        self.spans = SpanRecorder::new(tx, heartbeat);
        self
    }

    /// Why capture stops now. It reads the lock itself, because a lock that turns
    /// the display off can end the stream before the daemon has seen the lock.
    fn stop_reason(&self) -> EndReason {
        let mut gates = self.gates();
        gates.screen_locked |= (self.lock_reader)() == LockReading::Locked;
        end_reason(gates)
    }

    /// Close the open capture spans. Call it before any teardown await, so a
    /// stop that hangs still has its end and reason.
    fn note_stopping(&mut self, reason: EndReason) {
        self.on_hold_events();
        let probe = self.runtime.as_ref().map(|rt| rt.status_probe());
        let counts = probe.iter().flat_map(stall_watch::buffer_counts);
        self.spans
            .stopped(Moment::at(Instant::now()), reason, counts);
    }

    /// Apply the queued exclusion hold events to the spans. An event from an
    /// earlier run is dropped.
    pub fn on_hold_events(&mut self) {
        let probe = self.runtime.as_ref().map(|rt| rt.status_probe());
        let counts: std::collections::HashMap<u32, u64> =
            probe.iter().flat_map(stall_watch::buffer_counts).collect();
        while let Ok(event) = self.hold_events.try_recv() {
            if event.run != self.run {
                continue;
            }
            let at = Moment {
                wall_ms: event.wall_ms,
                uptime: event.uptime,
            };
            if event.started {
                self.spans
                    .held(event.display_id, at, counts.iter().map(|(&d, &c)| (d, c)));
            } else {
                let count = counts.get(&event.display_id).copied().unwrap_or(0);
                self.spans
                    .released(event.display_id, at, Moment::at(Instant::now()), count);
            }
        }
    }

    /// Set the lock reader and take the boot lock state from it. Unavailable
    /// reads as unlocked (design §2.1).
    pub fn with_lock_reader(mut self, reader: LockReader) -> Self {
        let reading = reader();
        self.screen_locked = reading == LockReading::Locked;
        if self.screen_locked {
            log::info!("screen is locked at startup; capture waits for unlock");
        }
        self.note_lock_availability(reading);
        self.lock_reader = reader;
        self
    }

    /// Log once when lock readings become unavailable and once when they recover.
    /// Returns true when it logged.
    fn note_lock_availability(&mut self, reading: LockReading) -> bool {
        let unavailable = reading == LockReading::Unavailable;
        if unavailable == self.lock_unavailable {
            return false;
        }
        self.lock_unavailable = unavailable;
        if unavailable {
            log::warn!(
                "screen lock state unavailable; keeping locked={}",
                self.screen_locked
            );
        } else {
            log::info!("screen lock state readable again");
        }
        true
    }

    /// Read the lock state and apply a change. A lock clears the hold and
    /// bumps the idle epoch, as a sleep does, but leaves the Screen Recording
    /// read fresh (design AD4). Returns true on a transition.
    pub fn refresh_lock(&mut self) -> bool {
        let reading = (self.lock_reader)();
        self.note_lock_availability(reading);
        let locked = match reading {
            LockReading::Locked => true,
            LockReading::Unlocked => false,
            LockReading::Unavailable => return false,
        };
        if locked == self.screen_locked {
            return false;
        }
        self.screen_locked = locked;
        if locked {
            self.idle_epoch += 1;
            self.clear_failure();
        }
        self.publish_phase();
        log::info!("screen lock: locked={locked}");
        true
    }

    /// Build the config for one engine start.
    ///
    /// Extracted from `start` so a test can assert the counters are carried.
    /// `CaptureConfig::default()` hands out a *fresh* counter set, so building
    /// this config from the default would silently give each rebuilt engine
    /// its own counters — the exact loss this design exists to remove.
    fn capture_config<'t>(
        &self,
        audio: Option<chronicle_audio::AudioHandlerToken<'t>>,
    ) -> CaptureConfig<'t> {
        // Every field spelled out rather than `..Default::default()`: the
        // default hands out a *fresh* counter set, so a future field added
        // above would quietly reintroduce the per-engine reset this method
        // exists to prevent. The scalars come from named constants rather than
        // `CaptureConfig::default()`, which would allocate a counter set solely
        // to throw it away on every engine start.
        CaptureConfig {
            frame_interval_secs: self.frame_interval_secs,
            channel_buffer_size: chronicle_capture::DEFAULT_CHANNEL_BUFFER_SIZE,
            audio,
            drop_counters: Arc::clone(&self.capture_drops),
            run: self.run,
            stop_notices: Some(self.stop_notices.clone()),
            quiet: false,
            exclusion: Arc::clone(&self.exclusion),
        }
    }

    /// Start a new run and build its config, so the engine's delegates carry
    /// the new run.
    fn start_config<'t>(
        &mut self,
        audio: Option<chronicle_audio::AudioHandlerToken<'t>>,
        quiet: bool,
    ) -> CaptureConfig<'t> {
        self.run += 1;
        CaptureConfig {
            quiet,
            ..self.capture_config(audio)
        }
    }

    pub fn should_run(&self) -> bool {
        !self.user_paused
            && !self.system_asleep
            && !self.screen_locked
            && !self.sr_denied
            && !self.sr_stale
            && !self.hold
    }

    pub fn gates(&self) -> Gates {
        Gates {
            user_paused: self.user_paused,
            system_asleep: self.system_asleep,
            screen_locked: self.screen_locked,
            sr_denied: self.sr_denied,
            sr_stale: self.sr_stale,
            hold: self.hold,
            idle_epoch: self.idle_epoch,
        }
    }

    /// True when a capture runtime exists.
    pub fn is_running(&self) -> bool {
        self.runtime.is_some()
    }

    fn publish_phase(&self) {
        self.phase_mirror.store(
            phase_mirror_value(
                capture_phase(self.gates(), self.is_running()),
                self.hold_reason,
            ),
            Ordering::Release,
        );
    }

    /// Take the runtime and publish the phase. Call it before any teardown await.
    fn detach_runtime(&mut self) -> Option<CaptureRuntime<'a, M>> {
        self.stall.clear();
        let runtime = self.runtime.take();
        self.publish_phase();
        runtime
    }

    /// The exclusion state every engine this builds shares.
    pub fn exclusion(&self) -> Arc<chronicle_capture::exclusion::ExclusionState> {
        Arc::clone(&self.exclusion)
    }

    /// When the next exclusion refresh is due, if one is.
    pub fn next_exclusion_refresh(&self) -> Option<tokio::time::Instant> {
        self.exclusion_schedule.next()
    }

    /// A dropped frame asked for a refresh. It gets the earliest one the
    /// backoff allows, or one at once when a new process caused the drop.
    pub fn on_exclusion_drop(&mut self, now: tokio::time::Instant) {
        self.log_holds();
        if self.exclusion.take_new_blocker() {
            self.exclusion_schedule.on_new_blocker(now);
        }
        self.exclusion_schedule.on_drop(now);
    }

    /// A UI trigger (connect, search, play) wants a refresh at once.
    pub fn on_exclusion_ui_trigger(&mut self, now: tokio::time::Instant) {
        self.exclusion_schedule.on_ui_trigger(now);
    }

    /// Refreshes the running engine's exclusion filters, then schedules a
    /// retry unless they settled. Returns at once when no capture runtime
    /// exists.
    pub async fn refresh_exclusion(&mut self) {
        let result = match self.runtime.as_mut() {
            Some(runtime) => runtime.refresh_exclusion(),
            None => {
                self.exclusion_schedule = ExclusionSchedule::default();
                return;
            }
        };
        // Read after the refresh, which can block for 2 s.
        self.apply_refresh_result(result, tokio::time::Instant::now());
    }

    /// Schedule the next refresh, update the hold's kind, and log.
    fn apply_refresh_result(
        &mut self,
        result: std::result::Result<Option<RefreshResult>, String>,
        now: tokio::time::Instant,
    ) {
        // A refresh that never ran, with no running engine, says nothing.
        let result = match result {
            Ok(None) => {
                self.exclusion_schedule = ExclusionSchedule::default();
                return;
            }
            Ok(Some(r)) => Ok(r),
            Err(e) => Err(e),
        };
        self.exclusion_schedule.after_result(&result, now);
        if let Ok(r) = &result {
            self.exclusion.after_refresh(r.settled);
        }
        self.note_exclusion_refresh(result);
    }

    /// The excluded list changed: refresh at once.
    pub fn on_exclusion_list_change(&mut self, now: tokio::time::Instant) {
        self.exclusion_schedule.on_list_change(now);
    }

    /// Log each queued exclusion hold start and end, with its kind and
    /// duration only. Starts and ends each have a limiter: past one line a
    /// minute, the rest go out at debug. A full queue's losses get a line.
    fn log_holds(&self) {
        let (entries, dropped) = self.exclusion.take_hold_log();
        if dropped > 0 {
            self.hold_dropped_log
                .failed(log::Level::Info, format_args!("hold log dropped {dropped}"));
        }
        for entry in entries {
            if entry.started {
                self.hold_log.failed(
                    log::Level::Info,
                    format_args!(
                        "capture held for app exclusion: kind={}",
                        entry.kind.as_str()
                    ),
                );
            } else {
                self.hold_end_log.failed(
                    log::Level::Info,
                    format_args!(
                        "capture hold for app exclusion ended: kind={} held_ms={}",
                        entry.kind.as_str(),
                        entry.held_ms
                    ),
                );
            }
        }
    }

    /// Logs one exclusion refresh through its limiter.
    fn note_exclusion_refresh(&self, result: std::result::Result<RefreshResult, String>) {
        match result {
            Ok(RefreshResult { settled: true }) => self
                .exclusion_log
                .recovered(format_args!("exclusion refresh works again")),
            Ok(RefreshResult { settled: false }) => {
                let why = self
                    .exclusion
                    .take_update_error()
                    .unwrap_or_else(|| "no answer in time".into());
                self.exclusion_log.failed(
                    log::Level::Warn,
                    format_args!("exclusion refresh left a capture filter unsettled: {why}"),
                )
            }
            Err(why) => self.exclusion_log.failed(
                log::Level::Warn,
                format_args!("exclusion refresh failed: {why}"),
            ),
        }
    }

    /// `reconcile_with` with `quiet` off.
    pub async fn reconcile(&mut self, audio: &'a AudioPipeline) -> ReconcileOutcome {
        self.reconcile_with(audio, false).await
    }

    /// Compare the flags against the current run state and Start, Stop, or
    /// do nothing accordingly. `quiet` drops the reconcile line and a start
    /// failure without a partial teardown to debug, and has the engine hold its
    /// start lines until the start ends.
    ///
    /// Log lines carry only state booleans and the action name — never PII
    /// or captured content.
    pub async fn reconcile_with(
        &mut self,
        audio: &'a AudioPipeline,
        quiet: bool,
    ) -> ReconcileOutcome {
        self.refresh_lock();
        let action = decide(self.should_run(), self.runtime.is_some());
        log::log!(
            attempt_level(quiet, log::Level::Info),
            "reconcile: user_paused={} system_asleep={} screen_locked={} sr_denied={} sr_stale={} hold={} -> {:?}",
            self.user_paused,
            self.system_asleep,
            self.screen_locked,
            self.sr_denied,
            self.sr_stale,
            self.hold,
            action,
        );
        match action {
            ReconcileAction::Start => self.start(audio, quiet),
            ReconcileAction::Stop => self.stop_capture(audio).await,
            ReconcileAction::None => ReconcileOutcome::NoChange,
        }
    }

    /// Build a fresh `CaptureRuntime` and restore the persisted mic state.
    ///
    /// On success this always runs the mic gate on the persisted preference
    /// and writes `mic_state_atom`, whether the preference is true or false.
    /// That is what makes `start()` work for both boot and a flag-driven
    /// resume: a pause, sleep, lock or failure teardown disables the mic, and any later Start
    /// must re-apply the user's intent without relying on the caller. The gate
    /// may clear the preference when the grant is missing (design §1.2), so
    /// `start()` is a settings writer. It must run on the event loop task, or in
    /// the boot `reconcile` before the loop starts.
    ///
    /// Failures log and return `StartFailed`; this method never exits the
    /// process. `route_reconcile_outcome` escalates `partial_teardown` to
    /// exit(3).
    fn start(&mut self, audio: &'a AudioPipeline, quiet: bool) -> ReconcileOutcome {
        let capture_config = self.start_config(audio.token(SAMPLE_RATE, CHANNEL_COUNT), quiet);
        let began = Moment::at(Instant::now());
        match CaptureRuntime::start(
            capture_config,
            Arc::clone(&self.storage),
            Arc::clone(&self.metadata),
            Arc::clone(&self.counters),
            Arc::clone(&self.ocr_sink),
        ) {
            Ok(rt) => {
                let probe = rt.status_probe();
                let now = Instant::now();
                self.stall.reset(now, stall_watch::buffer_counts(&probe));
                self.spans
                    .started(began, Moment::at(now), stall_watch::buffer_counts(&probe));
                *self.probe_holder.lock().unwrap() = Some(probe);
                self.runtime = Some(rt);
                self.publish_phase();
                self.note_started(now);
                log::info!("capture runtime started (audio on primary display)");

                // Apply the gate to the persisted preference. The pause
                // teardown disables the mic, so a resume re-applies the
                // user's intent. The atom mirrors the result so `Status`
                // reflects reality even when the restore is refused.
                let wanted_mic = settings::read_mic_setting(&self.base_dir);
                let state = mic_gate::reapply_mic_gate(
                    audio,
                    &self.base_dir,
                    permissions::fresh_microphone_status,
                    true,
                    &self.mic_state_atom,
                );
                log::info!("restored mic to {wanted_mic}, result={state:?}");

                ReconcileOutcome::Started
            }
            Err(e) => {
                // A stream that started before the failure may have started a
                // hold. Its streams are retired, so clear it as any stop does.
                self.exclusion.on_capture_stopped();
                let CaptureRuntimeError::Engine(engine_err) = &e;
                let partial_teardown = engine_poisoned(engine_err);
                log::log!(
                    start_failure_level(quiet, partial_teardown),
                    "capture startup failed: {e}"
                );
                ReconcileOutcome::StartFailed { partial_teardown }
            }
        }
    }

    /// Doesn't reconcile, so the caller can publish the new state first.
    /// The only setter that writes to disk. The sleep setters are transient.
    pub fn mark_user_paused(&mut self, paused: bool) {
        self.user_paused = paused;
        if paused {
            self.sr_stale = true;
            self.idle_epoch += 1;
            self.clear_failure();
        }
        self.capture_paused.store(paused, Ordering::Release);
        self.publish_phase();
        settings::write_capture_paused(&self.base_dir, paused);
        log::info!("mark_user_paused: paused={paused}");
    }

    /// Set `system_asleep` and mark the read stale on a sleep. Transient.
    pub fn mark_system_asleep(&mut self, asleep: bool) {
        self.system_asleep = asleep;
        if asleep {
            self.sr_stale = true;
            self.idle_epoch += 1;
            self.clear_failure();
        }
        self.publish_phase();
        log::info!("mark_system_asleep: asleep={asleep}");
    }

    pub fn mark_system_awake(&mut self) {
        self.system_asleep = false;
        self.publish_phase();
        log::info!("mark_system_awake: cleared system_asleep");
    }

    /// Set or clear the Screen Recording gate and reconcile. Transient, never
    /// persisted. Clearing it also clears `sr_stale`, because only an
    /// Authorized read clears the gate (design §3 Step 1). Callers drop reads
    /// taken while paused, asleep or locked first, with `accept_screen_read`.
    pub async fn set_sr_denied(
        &mut self,
        denied: bool,
        audio: &'a AudioPipeline,
    ) -> ReconcileOutcome {
        self.apply_sr_read(denied);
        self.reconcile(audio).await
    }

    /// The gate half of `set_sr_denied`, without the reconcile. A denial
    /// clears the hold and resets the death budget. A grant
    /// leaves the hold in place.
    fn apply_sr_read(&mut self, denied: bool) {
        self.sr_denied = denied;
        if denied {
            self.clear_failure();
        } else {
            self.sr_stale = false;
        }
        self.publish_phase();
        log::info!("set_sr_denied: denied={denied}");
    }

    /// True when `on_stream_failed` would act on a notice from `run`.
    pub fn notice_acts(&self, run: u64, cause: StopCause) -> bool {
        notice_acts(run, self.run, self.runtime.is_some(), cause)
    }

    /// Book a stream stop, then stop the runtime. Booking first persists a
    /// user pause, or counts a death for any other stop. The run's
    /// length is measured up to `ended_at`, so the caller decides when the
    /// run stopped being healthy. A notice that doesn't act changes nothing.
    pub async fn on_stream_failed(
        &mut self,
        run: u64,
        cause: StopCause,
        ended_at: Instant,
        audio: &'a AudioPipeline,
    ) -> ReconcileOutcome {
        if !self.notice_acts(run, cause) {
            return ReconcileOutcome::NoChange;
        }
        self.record_failure(cause, ended_at);
        if self.runtime.is_none() {
            return ReconcileOutcome::NoChange;
        }
        self.stop_capture(audio).await
    }

    pub fn stall_heartbeat_period(&self) -> Duration {
        stall_watch::stall_timing(self.frame_interval_secs).1
    }

    /// One heartbeat. With no runtime there is nothing to stall.
    pub fn check_stall(&mut self, now: Instant) -> StallCheck {
        // Before `observe`, so a clock change splits a span a queued release
        // opens.
        self.on_hold_events();
        self.log_holds();
        let Some(rt) = self.runtime.as_ref() else {
            return StallCheck::Quiet;
        };
        let probe = rt.status_probe();
        self.spans
            .observe(Moment::at(now), stall_watch::buffer_counts(&probe));
        match stall_watch::decide_stall(&probe, &mut self.stall, self.run, now) {
            StallCheck::Quiet => decide_stuck(
                &probe,
                &mut self.stall,
                self.run,
                self.exclusion.pending_since(),
                now,
            ),
            check => check,
        }
    }

    /// Book one stream failure. A user stop is a pause. Any other stop
    /// restarts after a fresh read, or holds once the budget is spent.
    fn record_failure(&mut self, cause: StopCause, ended_at: Instant) {
        if cause == StopCause::UserStopped {
            self.mark_user_paused(true);
            return;
        }
        let ran_for = self
            .started_at
            .map_or(Duration::ZERO, |t| ended_at.saturating_duration_since(t));
        match self.deaths.record(ran_for) {
            DeathVerdict::Restart => {
                self.sr_stale = true;
                self.idle_epoch += 1;
            }
            DeathVerdict::Hold => {
                self.hold = true;
                self.hold_reason = Some(HoldReason::StreamDeaths);
                log::warn!(
                    "capture held after {} stream failures with no healthy run; \
                     pause and resume to try again",
                    DeathBudget::MAX_DEATHS
                );
            }
        }
        self.publish_phase();
    }

    /// Record a successful start: the run clock starts.
    fn note_started(&mut self, now: Instant) {
        self.started_at = Some(now);
    }

    /// Clear the hold and the death budget on a pause, a sleep, a lock or a
    /// Screen Recording denial. Only a `PoisonExits` hold deletes the
    /// poison-exit record. Otherwise its entries expire by their window.
    fn clear_failure(&mut self) {
        if self.hold_reason == Some(HoldReason::PoisonExits) {
            self.clear_poison_record();
        }
        self.hold = false;
        self.hold_reason = None;
        self.deaths.reset();
        self.publish_phase();
    }

    /// Stop the runtime deterministically for daemon shutdown. Consumes
    /// `self`, releasing the `&AudioPipeline` borrow so the caller can then
    /// call `audio_pipeline.stop()` (which needs `&mut self`). This is the
    /// ADR-009 borrow-checker dance — see `docs/development/objc2-interop.md`
    /// "Global Shutdown Order".
    ///
    /// Returns `true` if teardown poisoned the engine; `run` escalates this to
    /// `exit(3)`.
    pub async fn shutdown(mut self) -> bool {
        self.note_stopping(EndReason::Quit);
        let Some(rt) = self.detach_runtime() else {
            return false;
        };
        let hook = Arc::clone(&self.on_stop_poisoned);
        match rt.stop(move || hook()).await {
            Ok(()) => {
                log::info!("capture runtime stopped cleanly");
                false
            }
            Err(CaptureRuntimeError::Engine(ref e)) if engine_poisoned(e) => {
                if let CaptureError::PartialTeardown {
                    survivors,
                    stop_errors,
                    ..
                } = e
                {
                    log::error!(
                        "runtime stop failed; engine poisoned. survivors={survivors:?} \
                         stop_errors={stop_errors:?}"
                    );
                } else {
                    log::error!("runtime stop failed; engine poisoned: {e}");
                }
                true
            }
            Err(e) => {
                log::error!("runtime stop failed: {e}");
                false
            }
        }
    }

    /// Disable the mic, tear down the current runtime, then flush the system
    /// segment so a later restart doesn't span the off-period. The flush comes
    /// last because system audio arrives until the stream stops.
    ///
    /// Persisted `capture_paused` is NOT written here. `mark_user_paused`
    /// writes it, for the IPC pause path and a -3817 user stop.
    async fn stop_capture(&mut self, audio: &'a AudioPipeline) -> ReconcileOutcome {
        self.note_stopping(self.stop_reason());
        let runtime = self.detach_runtime();
        let on_stop_poisoned = Arc::clone(&self.on_stop_poisoned);
        // ADR-010: stopping the SCStream doesn't release the mic. Only an
        // explicit mic-off does.
        let stopped = mic_gate::mic_off_then(audio, &self.mic_state_atom, async {
            match runtime {
                Some(rt) => rt.stop(move || on_stop_poisoned()).await,
                None => Ok(()),
            }
        })
        .await;
        let mut poisoned = false;
        if let Err(e) = stopped {
            log::error!("CaptureRuntime stop failed: {e}");
            let CaptureRuntimeError::Engine(engine_err) = &e;
            poisoned = engine_poisoned(engine_err);
        }
        *self.probe_holder.lock().unwrap() = None;
        // After the stop retired every stream, so no frame can start a new
        // exclusion hold behind it.
        self.exclusion.on_capture_stopped();

        // Best-effort: finalize the system accumulator's partial segment so a
        // later restart does not produce one segment spanning the off-period.
        if let Err(e) = audio.flush_system_segment() {
            log::error!("failed to flush system segment on stop: {e}");
        }

        if poisoned {
            ReconcileOutcome::StopPoisoned
        } else {
            ReconcileOutcome::Stopped
        }
    }
}

/// How long a filter update may stay pending before its stream is treated as
/// stalled and restarted (design section 2.5).
pub(crate) const STUCK_UPDATE_LIMIT: Duration = Duration::from_secs(30);

/// A stream whose filter update has been pending for `STUCK_UPDATE_LIMIT`
/// takes the stall path, with the update's submit time as the run's end.
pub(crate) fn decide_stuck(
    probe: &EngineStatusProbe,
    watch: &mut StallWatch,
    run: u64,
    pending: Option<(u32, Instant)>,
    now: Instant,
) -> StallCheck {
    let Some((display_id, since)) = pending else {
        return StallCheck::Quiet;
    };
    let quiet_for = now.saturating_duration_since(since);
    if quiet_for < STUCK_UPDATE_LIMIT {
        return StallCheck::Quiet;
    }
    watch.clear();
    let stall = stall_watch::Stall {
        display_id,
        quiet_for,
    };
    if probe.fail_if_running() {
        StallCheck::Stalled {
            run,
            stall,
            ended_at: since,
        }
    } else {
        StallCheck::Lost(stall)
    }
}

const EXCLUSION_BACKOFF_FIRST: Duration = Duration::from_secs(2);
const EXCLUSION_BACKOFF_MAX: Duration = Duration::from_secs(30);

/// When the next exclusion refresh runs. Every trigger goes through it.
#[derive(Debug)]
pub(crate) struct ExclusionSchedule {
    backoff: Duration,
    next: Option<tokio::time::Instant>,
    /// The earliest a dropped frame may bring the next refresh, after any
    /// refresh.
    not_before: Option<tokio::time::Instant>,
}

impl Default for ExclusionSchedule {
    fn default() -> Self {
        Self {
            backoff: EXCLUSION_BACKOFF_FIRST,
            next: None,
            not_before: None,
        }
    }
}

impl ExclusionSchedule {
    pub(crate) fn next(&self) -> Option<tokio::time::Instant> {
        self.next
    }

    /// Every refresh keeps a drop from bringing the next one before the
    /// backoff, which then doubles up to 30 s. So a hold that a refresh can't
    /// fix refreshes at most every 30 s (design section 2.6). An unsettled
    /// refresh also schedules a retry at that time.
    pub(crate) fn after_refresh(&mut self, settled: bool, now: tokio::time::Instant) {
        let at = now + self.backoff;
        self.not_before = Some(at);
        self.next = (!settled).then_some(at);
        self.backoff = (self.backoff * 2).min(EXCLUSION_BACKOFF_MAX);
    }

    /// A lookup error counts as unsettled.
    pub(crate) fn after_result(
        &mut self,
        result: &std::result::Result<RefreshResult, String>,
        now: tokio::time::Instant,
    ) {
        self.after_refresh(matches!(result, Ok(r) if r.settled), now);
    }

    /// A dropped frame never brings a refresh before the backoff allows. After
    /// 30 s with no refresh due, the backoff starts over.
    pub(crate) fn on_drop(&mut self, now: tokio::time::Instant) {
        if self
            .not_before
            .is_some_and(|t| now >= t + EXCLUSION_BACKOFF_MAX)
        {
            *self = Self::default();
        }
        let earliest = self.not_before.map_or(now, |t| t.max(now));
        self.next = Some(self.next.map_or(earliest, |n| n.min(earliest)));
    }

    pub(crate) fn on_list_change(&mut self, now: tokio::time::Instant) {
        *self = Self::default();
        self.next = Some(now);
    }

    pub(crate) fn on_new_blocker(&mut self, now: tokio::time::Instant) {
        *self = Self::default();
        self.next = Some(now);
    }

    pub(crate) fn on_ui_trigger(&mut self, now: tokio::time::Instant) {
        *self = Self::default();
        self.next = Some(now);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    mod exclusion_schedule {
        use super::super::*;
        use tokio::time::Instant as TInstant;

        fn gap(s: &ExclusionSchedule, now: TInstant) -> Duration {
            s.next().unwrap() - now
        }

        #[test]
        fn retry_backoff_doubles_to_thirty_seconds() {
            let mut s = ExclusionSchedule::default();
            let now = TInstant::now();
            let mut gaps = Vec::new();
            for _ in 0..6 {
                s.after_refresh(false, now);
                gaps.extend([gap(&s, now).as_secs()]);
            }
            assert_eq!(gaps, vec![2, 4, 8, 16, 30, 30]);
            s.after_refresh(true, now);
            assert_eq!(s.next(), None);
        }

        #[test]
        fn a_drop_after_a_settled_first_refresh_waits_the_first_backoff() {
            let mut s = ExclusionSchedule::default();
            let now = TInstant::now();
            for _ in 0..3 {
                s.after_refresh(false, now);
            }
            s.on_new_blocker(now);
            let end = now + Duration::from_millis(300);
            s.after_refresh(true, end);
            assert_eq!(s.next(), None, "a settled refresh schedules no retry");
            s.on_drop(end + Duration::from_millis(100));
            assert_eq!(s.next(), Some(end + Duration::from_secs(2)));
        }

        #[test]
        fn a_list_change_resets_the_backoff() {
            let mut s = ExclusionSchedule::default();
            let now = TInstant::now();
            for _ in 0..3 {
                s.after_refresh(false, now);
            }
            s.on_list_change(now);
            assert_eq!(s.next(), Some(now));
            s.after_refresh(false, now);
            assert_eq!(gap(&s, now), Duration::from_secs(2));
        }

        #[test]
        fn a_new_excluded_process_resets_the_backoff() {
            let mut s = ExclusionSchedule::default();
            let now = TInstant::now();
            for _ in 0..3 {
                s.after_refresh(false, now);
            }
            s.on_new_blocker(now);
            assert_eq!(s.next(), Some(now));
            s.after_refresh(false, now);
            assert_eq!(gap(&s, now), Duration::from_secs(2));
        }

        #[test]
        fn a_removal_that_failed_is_retried() {
            let mut s = ExclusionSchedule::default();
            let now = TInstant::now();
            s.on_list_change(now);
            s.after_refresh(false, now);
            assert_eq!(s.next(), Some(now + Duration::from_secs(2)));
        }

        #[test]
        fn repeated_drops_wait_for_the_backoff_deadline() {
            let mut s = ExclusionSchedule::default();
            let now = TInstant::now();
            s.after_refresh(false, now);
            let due = s.next().unwrap();
            for ms in [10, 500, 1_900] {
                s.on_drop(now + Duration::from_millis(ms));
                assert_eq!(s.next(), Some(due));
            }
        }

        /// Each drop asks for a refresh, and each refresh settles without
        /// clearing the hold.
        #[test]
        fn a_hold_a_refresh_cannot_fix_refreshes_at_2_4_8_16_30_30() {
            let mut s = ExclusionSchedule::default();
            let mut t = TInstant::now();
            s.on_drop(t);
            assert_eq!(s.next(), Some(t), "the first refresh is at once");
            let mut gaps = Vec::new();
            for _ in 0..6 {
                s.after_refresh(true, t);
                s.on_drop(t + Duration::from_millis(100));
                let due = s.next().unwrap();
                gaps.extend([(due - t).as_secs()]);
                t = due;
            }
            assert_eq!(gaps, vec![2, 4, 8, 16, 30, 30]);
        }

        #[test]
        fn a_list_change_new_blocker_or_ui_trigger_refreshes_at_once() {
            type Reset = fn(&mut ExclusionSchedule, TInstant);
            let resets: [(&str, Reset); 3] = [
                ("list change", ExclusionSchedule::on_list_change),
                ("new blocker", ExclusionSchedule::on_new_blocker),
                ("ui trigger", ExclusionSchedule::on_ui_trigger),
            ];
            for (name, reset) in resets {
                let mut s = ExclusionSchedule::default();
                let now = TInstant::now();
                for _ in 0..4 {
                    s.after_refresh(true, now);
                }
                reset(&mut s, now);
                assert_eq!(s.next(), Some(now), "{name}");
                s.after_refresh(true, now);
                s.on_drop(now);
                assert_eq!(
                    gap(&s, now),
                    Duration::from_secs(2),
                    "{name} resets the backoff"
                );
            }
        }

        #[test]
        fn thirty_quiet_seconds_reset_the_backoff() {
            let mut s = ExclusionSchedule::default();
            let now = TInstant::now();
            for _ in 0..4 {
                s.after_refresh(true, now);
            }
            let quiet = s.not_before.unwrap() + Duration::from_secs(30);
            s.on_drop(quiet);
            assert_eq!(s.next(), Some(quiet));
            s.after_refresh(true, quiet);
            s.on_drop(quiet);
            assert_eq!(gap(&s, quiet), Duration::from_secs(2));
        }

        #[test]
        fn a_lookup_error_schedules_a_retry_with_no_frames() {
            let mut s = ExclusionSchedule::default();
            let now = TInstant::now();
            s.after_result(&Err("lookup failed".to_string()), now);
            assert_eq!(s.next(), Some(now + Duration::from_secs(2)));
        }

        #[test]
        fn a_ui_trigger_refreshes_at_once_during_a_backoff() {
            let mut s = ExclusionSchedule::default();
            let now = TInstant::now();
            s.after_refresh(false, now);
            s.after_refresh(false, now);
            let later = now + Duration::from_millis(100);
            s.on_ui_trigger(later);
            assert_eq!(s.next(), Some(later));
        }

        #[test]
        fn an_update_pending_thirty_seconds_restarts_the_stream() {
            use std::sync::atomic::{AtomicU8, AtomicU64, AtomicUsize};
            let probe = chronicle_capture::EngineStatusProbe {
                frames_captured: Arc::new(AtomicU64::new(0)),
                frames_dropped: Arc::new(AtomicU64::new(0)),
                state: Arc::new(AtomicU8::new(chronicle_capture::EngineState::Running as u8)),
                active_displays: Arc::new(AtomicUsize::new(1)),
                display_buffers: Arc::from(Vec::<chronicle_capture::DisplayBuffers>::new()),
                ui_exclusion_known: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            };
            let now = Instant::now();
            let mut watch = StallWatch::new(Duration::from_secs(10));
            let since = now - Duration::from_secs(29);
            assert_eq!(
                decide_stuck(&probe, &mut watch, 3, Some((7, since)), now),
                StallCheck::Quiet
            );
            let since = now - STUCK_UPDATE_LIMIT;
            assert_eq!(
                decide_stuck(&probe, &mut watch, 3, Some((7, since)), now),
                StallCheck::Stalled {
                    run: 3,
                    stall: crate::stall_watch::Stall {
                        display_id: 7,
                        quiet_for: STUCK_UPDATE_LIMIT,
                    },
                    ended_at: since,
                }
            );
            assert_eq!(
                probe.snapshot().state,
                chronicle_capture::EngineState::Failed
            );
            assert_eq!(
                decide_stuck(&probe, &mut watch, 3, None, now),
                StallCheck::Quiet
            );
        }
    }
    use std::sync::atomic::{AtomicBool, AtomicU8};
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use chronicle_audio::{AudioConfig, AudioPipeline};
    use chronicle_ipc::MicState;
    use chronicle_storage::Storage;

    use crate::pipeline::counters::PipelineCounters;
    use crate::pipeline::metadata::CachingAppMetadataProvider;
    use crate::pipeline::sinks::{LiveOcr, TokioOcrSink};

    #[tokio::test(start_paused = true)]
    async fn a_lasting_exclusion_failure_logs_once_then_its_recovery() {
        let (dir, _audio, capture_paused, storage, metadata, counters, probe_holder, mic_atom) =
            supervisor_fixtures().await;
        let supervisor = CaptureSupervisor::new(
            true,
            storage,
            metadata,
            counters,
            no_ocr(),
            probe_holder,
            capture_paused,
            mic_atom,
            dir.path().to_path_buf(),
            Arc::new(chronicle_capture::CaptureDropCounters::default()),
        );
        let log = crate::test_log::start();
        for _ in 0..200 {
            supervisor.note_exclusion_refresh(Err("display 2 not listed".into()));
        }
        supervisor.note_exclusion_refresh(Ok(RefreshResult { settled: false }));
        let skipped = log.take();
        assert!(
            crate::test_log::matching(&skipped, log::Level::Info, "works again").is_empty(),
            "{skipped:#?}"
        );
        supervisor.note_exclusion_refresh(Ok(RefreshResult { settled: true }));
        let mut lines = skipped;
        lines.extend(log.take());
        let warns = crate::test_log::matching(&lines, log::Level::Warn, "exclusion refresh failed");
        assert_eq!(warns.len(), 1, "{lines:#?}");
        assert_eq!(
            warns[0].text,
            "exclusion refresh failed: display 2 not listed"
        );
        let infos =
            crate::test_log::matching(&lines, log::Level::Info, "exclusion refresh works again");
        assert_eq!(infos.len(), 1, "{lines:#?}");
        assert_eq!(
            infos[0].text,
            "exclusion refresh works again after 201 failures"
        );
        crate::test_log::assert_no_path(&lines);
    }

    fn no_ocr() -> Arc<dyn OcrSink> {
        Arc::new(TokioOcrSink::new(
            mpsc::channel(1).0,
            Arc::new(LiveOcr::new()),
        ))
    }

    #[test]
    fn capture_phase_follows_the_gate_precedence() {
        use CapturePhase as P;
        let clear = Gates::default();
        assert_eq!(
            capture_phase(clear, false),
            P::Recovering,
            "no gate, no runtime"
        );
        assert_eq!(capture_phase(clear, true), P::Live);
        let cases: [(Gates, P); 7] = [
            (
                Gates {
                    user_paused: true,
                    sr_denied: true,
                    hold: true,
                    system_asleep: true,
                    ..clear
                },
                P::Paused,
            ),
            (
                Gates {
                    sr_denied: true,
                    hold: true,
                    system_asleep: true,
                    ..clear
                },
                P::PermissionDenied,
            ),
            (
                Gates {
                    hold: true,
                    system_asleep: true,
                    screen_locked: true,
                    ..clear
                },
                P::Held,
            ),
            (
                Gates {
                    system_asleep: true,
                    ..clear
                },
                P::Suspended,
            ),
            (
                Gates {
                    screen_locked: true,
                    ..clear
                },
                P::Suspended,
            ),
            (
                Gates {
                    user_paused: true,
                    ..clear
                },
                P::Paused,
            ),
            (
                Gates {
                    hold: true,
                    ..clear
                },
                P::Held,
            ),
        ];
        for (g, expected) in cases {
            assert_eq!(capture_phase(g, false), expected, "{g:?}");
            assert_eq!(
                capture_phase(g, true),
                expected,
                "a gate outranks a live runtime: {g:?}"
            );
        }
        let stale = Gates {
            sr_stale: true,
            ..clear
        };
        assert_eq!(capture_phase(stale, false), P::Recovering, "a pending read");
        assert_eq!(
            capture_phase(stale, true),
            P::Live,
            "a death before the runtime is taken"
        );
    }

    #[test]
    fn capture_phase_round_trips_through_its_byte() {
        use CapturePhase as P;
        for p in [
            P::Unset,
            P::Live,
            P::Paused,
            P::PermissionDenied,
            P::Held,
            P::Suspended,
            P::Recovering,
        ] {
            assert_eq!(CapturePhase::from_u8(p as u8), p);
        }
        assert_eq!(CapturePhase::from_u8(7), P::Unset);
        assert_eq!(CapturePhase::from_u8(255), P::Unset);
    }

    #[test]
    fn start_retry_backs_off_then_falls_back() {
        let mut r = StartRetry::new();
        let steps: Vec<RetryStep> = (0..7).map(|_| r.arm()).collect();
        assert_eq!(
            steps,
            vec![
                RetryStep::Backoff(Duration::from_secs(5)),
                RetryStep::Backoff(Duration::from_secs(10)),
                RetryStep::Backoff(Duration::from_secs(20)),
                RetryStep::Backoff(Duration::from_secs(30)),
                RetryStep::Backoff(Duration::from_secs(30)),
                RetryStep::Fallback { entered: true },
                RetryStep::Fallback { entered: false },
            ]
        );
        assert_eq!(steps[5].delay(), StartRetry::FALLBACK_DELAY);
        assert_eq!(r.attempt(), StartRetry::MAX_ATTEMPTS);
        assert!(r.in_fallback);
    }

    #[test]
    fn start_retry_reset_restores_the_schedule() {
        let mut r = StartRetry::new();
        assert_eq!(r.arm().delay().as_secs(), 5);
        assert_eq!(r.arm().delay().as_secs(), 10);
        r.reset();
        assert_eq!(r.attempt(), 0);
        assert_eq!(
            r.arm().delay().as_secs(),
            5,
            "reset must restore the schedule"
        );
    }

    #[test]
    fn start_retry_reset_leaves_the_fallback_and_bumps_the_generation() {
        let mut r = StartRetry::new();
        for _ in 0..=StartRetry::MAX_ATTEMPTS {
            let _ = r.arm();
        }
        assert!(r.in_fallback);
        let before = r.generation();
        r.reset();
        assert!(!r.in_fallback);
        assert_eq!(r.generation(), before + 1);
    }

    #[test]
    fn start_retry_each_arm_bumps_the_generation() {
        let mut r = StartRetry::new();
        let before = r.generation();
        let _ = r.arm();
        assert_eq!(r.generation(), before + 1);
        for _ in 0..=StartRetry::MAX_ATTEMPTS {
            let _ = r.arm();
        }
        assert_eq!(
            r.generation(),
            before + 2 + u64::from(StartRetry::MAX_ATTEMPTS)
        );
    }

    #[test]
    fn quiet_attempts_log_at_debug() {
        assert_eq!(attempt_level(true, log::Level::Error), log::Level::Debug);
        assert_eq!(attempt_level(true, log::Level::Info), log::Level::Debug);
        assert_eq!(attempt_level(false, log::Level::Error), log::Level::Error);
        assert_eq!(attempt_level(false, log::Level::Info), log::Level::Info);
        assert_eq!(start_failure_level(true, false), log::Level::Debug);
        assert_eq!(
            start_failure_level(true, true),
            log::Level::Error,
            "a start that may have left streams running keeps its level"
        );
        assert_eq!(start_failure_level(false, false), log::Level::Error);
    }

    #[test]
    fn decide_truth_table() {
        // Should run + not running → start
        assert_eq!(decide(true, false), ReconcileAction::Start);

        // Should run + already running → no change
        assert_eq!(decide(true, true), ReconcileAction::None);

        // Should not run + running → stop
        assert_eq!(decide(false, true), ReconcileAction::Stop);

        // Should not run + not running → no change
        assert_eq!(decide(false, false), ReconcileAction::None);
    }

    #[tokio::test]
    async fn the_stall_heartbeat_fires_well_inside_the_loop_watchdog_arm_limit() {
        let (dir, _audio, capture_paused, storage, metadata, counters, probe_holder, mic_atom) =
            supervisor_fixtures().await;
        let supervisor = CaptureSupervisor::new(
            true,
            storage,
            metadata,
            counters,
            no_ocr(),
            probe_holder,
            capture_paused,
            mic_atom,
            dir.path().to_path_buf(),
            Arc::new(chronicle_capture::CaptureDropCounters::default()),
        );
        let period = supervisor.stall_heartbeat_period();
        assert!(period <= Duration::from_secs(5));
        assert!(period < crate::loop_watchdog::ARM_LIMIT);
    }

    #[tokio::test]
    async fn supervisor_config_carries_its_own_counters() {
        let (dir, _audio, capture_paused, storage, metadata, counters, probe_holder, mic_atom) =
            supervisor_fixtures().await;
        let drops = Arc::new(chronicle_capture::CaptureDropCounters::default());

        let supervisor = CaptureSupervisor::new(
            true,
            storage,
            metadata,
            counters,
            no_ocr(),
            probe_holder,
            capture_paused,
            mic_atom,
            dir.path().to_path_buf(),
            Arc::clone(&drops),
        );

        // Two configs, as two successive starts would build.
        let first = supervisor.capture_config(None);
        let second = supervisor.capture_config(None);

        first.drop_counters.full.fetch_add(3, Ordering::Relaxed);
        second.drop_counters.closed.fetch_add(4, Ordering::Relaxed);

        // Two configs share one allocation, so a rebuilt engine keeps
        // accumulating rather than restarting at zero.
        // The mutation this pins: swap `Arc::clone(&self.capture_drops)` in
        // `capture_config` for `defaults.drop_counters`. Each config then gets
        // its own set, these read zero, and `ptr_eq` below fails — the whole
        // failure this task exists to prevent. (Deleting the field outright
        // would not compile: the literal has no `..Default::default()`.)
        assert_eq!(drops.snapshot().full, 3);
        assert_eq!(drops.snapshot().closed, 4);
        assert!(Arc::ptr_eq(&drops, &first.drop_counters));
        assert!(Arc::ptr_eq(&drops, &second.drop_counters));
    }

    #[tokio::test]
    async fn every_engine_config_shares_the_supervisor_exclusion_state() {
        let (dir, _audio, capture_paused, storage, metadata, counters, probe_holder, mic_atom) =
            supervisor_fixtures().await;
        let supervisor = CaptureSupervisor::new(
            true,
            storage,
            metadata,
            counters,
            no_ocr(),
            probe_holder,
            capture_paused,
            mic_atom,
            dir.path().to_path_buf(),
            Arc::new(chronicle_capture::CaptureDropCounters::default()),
        );
        let first = supervisor.capture_config(None);
        let second = supervisor.capture_config(None);
        assert!(Arc::ptr_eq(&supervisor.exclusion, &first.exclusion));
        assert!(Arc::ptr_eq(&supervisor.exclusion, &second.exclusion));
    }

    #[tokio::test]
    async fn every_start_gets_a_new_run_and_the_loop_channel() {
        let (dir, _audio, capture_paused, storage, metadata, counters, probe_holder, mic_atom) =
            supervisor_fixtures().await;
        let (tx, _rx) = mpsc::channel(4);
        let mut supervisor = CaptureSupervisor::new(
            true,
            storage,
            metadata,
            counters,
            no_ocr(),
            probe_holder,
            capture_paused,
            mic_atom,
            dir.path().to_path_buf(),
            Arc::new(chronicle_capture::CaptureDropCounters::default()),
        )
        .with_stop_notices(tx.clone());

        let first = supervisor.start_config(None, false);
        let second = supervisor.start_config(None, true);
        assert!(
            !first.quiet && second.quiet,
            "a start's config carries its quiet flag"
        );

        // The mutation this pins: `stop_notices: None` in capture_config
        // registers no delegate, and no stream death is ever seen.
        assert_eq!((first.run, second.run), (1, 2));
        assert!(
            first
                .stop_notices
                .as_ref()
                .is_some_and(|s| s.same_channel(&tx))
        );
        assert!(
            second
                .stop_notices
                .as_ref()
                .is_some_and(|s| s.same_channel(&tx))
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn reconcile_with_a_stop_flag_set_is_a_noop() {
        let dir = tempfile::tempdir().unwrap();

        // Build the AudioPipeline BEFORE the supervisor — ADR-009 requires
        // the audio handler to outlive every borrow, and the supervisor's
        // `'a` lifetime parameter is anchored to this borrow.
        let audio_staging = dir.path().join("audio-staging");
        std::fs::create_dir_all(&audio_staging).unwrap();
        let audio_config = AudioConfig {
            output_dir: audio_staging,
            ..AudioConfig::default()
        };
        let (audio, _segment_rx) = AudioPipeline::create(audio_config).unwrap();

        let storage = Arc::new(
            Storage::open(chronicle_storage::StorageConfig {
                base_dir: dir.path().to_path_buf(),
                pool_size: 1,
            })
            .await
            .unwrap(),
        );
        let metadata = Arc::new(CachingAppMetadataProvider::with_default_clock(
            chronicle_capture::get_frontmost_app,
            Duration::from_millis(250),
        ));
        let counters = PipelineCounters::new();
        let probe_holder = Arc::new(Mutex::new(None));
        let capture_paused = Arc::new(AtomicBool::new(true));
        let mic_state_atom = Arc::new(AtomicU8::new(MicState::Off as u8));

        let mut supervisor = CaptureSupervisor::new(
            true, // user_paused — keeps decide() returning None
            storage,
            metadata,
            counters,
            no_ocr(),
            probe_holder,
            capture_paused,
            mic_state_atom,
            dir.path().to_path_buf(),
            Arc::new(chronicle_capture::CaptureDropCounters::default()),
        );

        // The stop flag keeps decide() returning None, so reconcile() never
        // touches ScreenCaptureKit. The Start/Stop I/O paths need a real
        // display and are checked on a signed build, not here.
        let outcome = supervisor.reconcile(&audio).await;

        assert_eq!(outcome, ReconcileOutcome::NoChange);
        assert!(
            supervisor.runtime.is_none(),
            "runtime must stay None when decide() returns None"
        );
    }

    /// Test-only helper: builds the prerequisites for a supervisor. Returns
    /// the temp dir (drop = cleanup), the audio pipeline (caller borrows it
    /// to construct the supervisor so the `'a` lifetime resolves locally),
    /// the `capture_paused` atom, and the rest of the supervisor's args.
    /// Metadata is returned as `Arc<dyn AppMetadataProvider>` so the test
    /// supervisor's `M` parameter resolves without further annotations.
    #[allow(clippy::type_complexity)]
    async fn supervisor_fixtures() -> (
        tempfile::TempDir,
        AudioPipeline,
        Arc<AtomicBool>,
        Arc<Storage>,
        Arc<dyn AppMetadataProvider>,
        Arc<PipelineCounters>,
        Arc<Mutex<Option<EngineStatusProbe>>>,
        Arc<AtomicU8>,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let audio_staging = dir.path().join("audio-staging");
        std::fs::create_dir_all(&audio_staging).unwrap();
        let audio_config = AudioConfig {
            output_dir: audio_staging,
            ..AudioConfig::default()
        };
        let (audio, _segment_rx) = AudioPipeline::create(audio_config).unwrap();

        let storage = Arc::new(
            Storage::open(chronicle_storage::StorageConfig {
                base_dir: dir.path().to_path_buf(),
                pool_size: 1,
            })
            .await
            .unwrap(),
        );
        let metadata: Arc<dyn AppMetadataProvider> =
            Arc::new(CachingAppMetadataProvider::with_default_clock(
                chronicle_capture::get_frontmost_app,
                Duration::from_millis(250),
            ));
        let counters = PipelineCounters::new();
        let probe_holder = Arc::new(Mutex::new(None));
        let capture_paused = Arc::new(AtomicBool::new(false));
        let mic_state_atom = Arc::new(AtomicU8::new(MicState::Off as u8));

        (
            dir,
            audio,
            capture_paused,
            storage,
            metadata,
            counters,
            probe_holder,
            mic_state_atom,
        )
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn gated_reconcile_starts_nothing() {
        let (dir, audio, capture_paused, storage, metadata, counters, probe_holder, mic_atom) =
            supervisor_fixtures().await;
        let phase_mirror = Arc::new(AtomicU8::new(CapturePhase::Unset as u8));
        let mut supervisor = CaptureSupervisor::new(
            false,
            storage,
            metadata,
            counters,
            no_ocr(),
            probe_holder,
            capture_paused,
            mic_atom,
            dir.path().to_path_buf(),
            Arc::new(chronicle_capture::CaptureDropCounters::default()),
        )
        .with_screen_recording_gate(true)
        .with_phase_mirror(Arc::clone(&phase_mirror));

        assert_eq!(
            CapturePhase::from_u8(phase_mirror.load(Ordering::Acquire)),
            CapturePhase::PermissionDenied,
            "the mirror starts at the boot read"
        );
        assert!(!supervisor.should_run());
        assert_eq!(
            supervisor.reconcile(&audio).await,
            ReconcileOutcome::NoChange
        );
        assert!(supervisor.runtime.is_none());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn resume_and_wake_wait_for_a_fresh_read() {
        let (dir, audio, capture_paused, storage, metadata, counters, probe_holder, mic_atom) =
            supervisor_fixtures().await;
        let mut supervisor = CaptureSupervisor::new(
            false,
            storage,
            metadata,
            counters,
            no_ocr(),
            probe_holder,
            capture_paused,
            mic_atom,
            dir.path().to_path_buf(),
            Arc::new(chronicle_capture::CaptureDropCounters::default()),
        )
        .with_screen_recording_gate(false);

        assert_eq!(
            {
                supervisor.mark_user_paused(true);
                supervisor.reconcile(&audio).await
            },
            ReconcileOutcome::NoChange
        );
        assert!(supervisor.gates().sr_stale, "a pause marks the read stale");
        assert_eq!(
            supervisor.gates().idle_epoch,
            1,
            "a pause starts a new epoch"
        );
        assert_eq!(
            {
                supervisor.mark_user_paused(false);
                supervisor.reconcile(&audio).await
            },
            ReconcileOutcome::NoChange
        );
        assert!(supervisor.runtime.is_none(), "no start before a fresh read");

        assert_eq!(
            {
                supervisor.mark_system_asleep(true);
                supervisor.reconcile(&audio).await
            },
            ReconcileOutcome::NoChange
        );
        assert!(supervisor.gates().sr_stale);
        assert_eq!(
            supervisor.gates().idle_epoch,
            2,
            "a sleep starts a new epoch"
        );
        assert_eq!(
            {
                supervisor.mark_system_awake();
                supervisor.reconcile(&audio).await
            },
            ReconcileOutcome::NoChange
        );
        assert!(supervisor.runtime.is_none(), "no start before a fresh read");

        // An Authorized read while asleep clears the stale flag and starts
        // nothing, because the sleep flag still holds.
        assert_eq!(
            {
                supervisor.mark_system_asleep(true);
                supervisor.reconcile(&audio).await
            },
            ReconcileOutcome::NoChange
        );
        assert_eq!(
            supervisor.set_sr_denied(false, &audio).await,
            ReconcileOutcome::NoChange
        );
        assert_eq!(
            supervisor.gates(),
            Gates {
                system_asleep: true,
                idle_epoch: 3,
                ..Gates::default()
            }
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn read_from_before_pause_is_dropped() {
        let (dir, audio, capture_paused, storage, metadata, counters, probe_holder, mic_atom) =
            supervisor_fixtures().await;
        let mut supervisor = clear_supervisor(
            &dir,
            capture_paused,
            storage,
            metadata,
            counters,
            probe_holder,
            mic_atom,
        );
        let before_pause = supervisor.gates().idle_epoch;
        supervisor.mark_user_paused(true);
        assert_eq!(
            supervisor.reconcile(&audio).await,
            ReconcileOutcome::NoChange
        );
        supervisor.mark_user_paused(false);
        assert_eq!(
            supervisor.reconcile(&audio).await,
            ReconcileOutcome::NoChange,
            "no start before a fresh read"
        );

        let g = supervisor.gates();
        assert!(
            !crate::permission_gate::accept_screen_read(before_pause, g),
            "a read stamped before the pause is dropped"
        );
        assert!(
            crate::permission_gate::accept_screen_read(g.idle_epoch, g),
            "a read stamped after the resume is accepted"
        );
        assert!(
            crate::permission_gate::resume_waits_for_read(g, supervisor.is_running()),
            "the resume holds its reply"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn mark_changes_the_gates_without_reconciling() {
        let (dir, _audio, capture_paused, storage, metadata, counters, probe_holder, mic_atom) =
            supervisor_fixtures().await;
        let mut supervisor = CaptureSupervisor::new(
            false,
            storage,
            metadata,
            counters,
            no_ocr(),
            probe_holder,
            capture_paused,
            mic_atom,
            dir.path().to_path_buf(),
            Arc::new(chronicle_capture::CaptureDropCounters::default()),
        );
        supervisor.mark_system_asleep(true);
        assert_eq!(
            supervisor.gates(),
            Gates {
                system_asleep: true,
                sr_stale: true,
                idle_epoch: 1,
                ..Gates::default()
            }
        );
        assert!(supervisor.runtime.is_none());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn boot_paused_starts_stale() {
        let (dir, audio, capture_paused, storage, metadata, counters, probe_holder, mic_atom) =
            supervisor_fixtures().await;
        let mut supervisor = CaptureSupervisor::new(
            true,
            storage,
            metadata,
            counters,
            no_ocr(),
            probe_holder,
            capture_paused,
            mic_atom,
            dir.path().to_path_buf(),
            Arc::new(chronicle_capture::CaptureDropCounters::default()),
        )
        .with_screen_recording_gate(false);

        assert!(
            supervisor.gates().sr_stale,
            "a paused boot is an entry to Idle"
        );
        assert_eq!(
            {
                supervisor.mark_user_paused(false);
                supervisor.reconcile(&audio).await
            },
            ReconcileOutcome::NoChange
        );
        assert!(supervisor.runtime.is_none(), "no start before a fresh read");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn clearing_the_gate_clears_stale() {
        let (dir, audio, capture_paused, storage, metadata, counters, probe_holder, mic_atom) =
            supervisor_fixtures().await;
        let mut supervisor = CaptureSupervisor::new(
            true,
            storage,
            metadata,
            counters,
            no_ocr(),
            probe_holder,
            capture_paused,
            mic_atom,
            dir.path().to_path_buf(),
            Arc::new(chronicle_capture::CaptureDropCounters::default()),
        )
        .with_screen_recording_gate(true);
        // user_paused stays true, so no call below reaches ScreenCaptureKit.
        assert_eq!(
            {
                supervisor.mark_user_paused(true);
                supervisor.reconcile(&audio).await
            },
            ReconcileOutcome::NoChange
        );

        assert_eq!(
            supervisor.set_sr_denied(false, &audio).await,
            ReconcileOutcome::NoChange
        );
        let g = supervisor.gates();
        assert!(!g.sr_denied && !g.sr_stale);

        assert_eq!(
            supervisor.set_sr_denied(true, &audio).await,
            ReconcileOutcome::NoChange
        );
        assert_eq!(
            supervisor.gates(),
            Gates {
                user_paused: true,
                sr_denied: true,
                idle_epoch: 1,
                ..Gates::default()
            },
            "a denial sets the gate and leaves sr_stale alone"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn mark_user_paused_persists_and_updates_atom() {
        let (dir, audio, capture_paused, storage, metadata, counters, probe_holder, mic_atom) =
            supervisor_fixtures().await;

        // Construct with user_paused=false. We pre-set system_asleep below so
        // flipping user_paused never crosses into Start.
        let mut supervisor = CaptureSupervisor::new(
            false,
            storage,
            metadata,
            counters,
            no_ocr(),
            probe_holder,
            Arc::clone(&capture_paused),
            mic_atom,
            dir.path().to_path_buf(),
            Arc::new(chronicle_capture::CaptureDropCounters::default()),
        );
        let _ = {
            supervisor.mark_system_asleep(true);
            supervisor.reconcile(&audio).await
        };
        // Sanity: persisted paused starts false (missing file => false).
        assert!(!settings::read_capture_paused(dir.path()));

        let _ = {
            supervisor.mark_user_paused(true);
            supervisor.reconcile(&audio).await
        };
        assert!(
            settings::read_capture_paused(dir.path()),
            "mark_user_paused(true) must persist"
        );
        assert!(
            capture_paused.load(Ordering::Acquire),
            "capture_paused atom must mirror user_paused=true"
        );

        let _ = {
            supervisor.mark_user_paused(false);
            supervisor.reconcile(&audio).await
        };
        assert!(
            !settings::read_capture_paused(dir.path()),
            "mark_user_paused(false) must persist"
        );
        assert!(
            !capture_paused.load(Ordering::Acquire),
            "capture_paused atom must mirror user_paused=false"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_pause_with_an_unreadable_settings_file_still_pauses() {
        use std::os::unix::fs::PermissionsExt;
        let (dir, audio, capture_paused, storage, metadata, counters, probe_holder, mic_atom) =
            supervisor_fixtures().await;
        let mut supervisor = CaptureSupervisor::new(
            false,
            storage,
            metadata,
            counters,
            no_ocr(),
            probe_holder,
            Arc::clone(&capture_paused),
            mic_atom,
            dir.path().to_path_buf(),
            Arc::new(chronicle_capture::CaptureDropCounters::default()),
        );
        let _ = {
            supervisor.mark_system_asleep(true);
            supervisor.reconcile(&audio).await
        };
        let file = dir.path().join("settings");
        std::fs::write(&file, "capture_paused=false\n").unwrap();
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o000)).unwrap();
        let _ = {
            supervisor.mark_user_paused(true);
            supervisor.reconcile(&audio).await
        };
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o600)).unwrap();
        assert!(
            capture_paused.load(Ordering::Acquire),
            "the pause takes effect though it can't be saved"
        );
        assert_eq!(
            std::fs::read_to_string(&file).unwrap(),
            "capture_paused=false\n"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn mark_system_asleep_flips_flag_without_persisting() {
        let (dir, audio, capture_paused, storage, metadata, counters, probe_holder, mic_atom) =
            supervisor_fixtures().await;

        // user_paused stays false. mark_system_asleep keeps decide() at None
        // because the system_asleep flag is now set.
        let mut supervisor = CaptureSupervisor::new(
            false,
            storage,
            metadata,
            counters,
            no_ocr(),
            probe_holder,
            capture_paused,
            mic_atom,
            dir.path().to_path_buf(),
            Arc::new(chronicle_capture::CaptureDropCounters::default()),
        );
        assert!(!settings::read_capture_paused(dir.path()));
        // No stop flag set must mean run. Catches an inverted flag in should_run().
        assert!(supervisor.should_run(), "no stop flag set must mean run");

        let outcome = {
            supervisor.mark_system_asleep(true);
            supervisor.reconcile(&audio).await
        };

        assert_eq!(
            outcome,
            ReconcileOutcome::NoChange,
            "sleeping with nothing running must reconcile to NoChange"
        );
        assert!(
            !supervisor.should_run(),
            "should_run() must be false while system_asleep is set"
        );
        assert!(
            !settings::read_capture_paused(dir.path()),
            "sleep setters MUST NOT persist user_paused"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn mark_system_awake_clears_system_asleep_only() {
        let (dir, audio, capture_paused, storage, metadata, counters, probe_holder, mic_atom) =
            supervisor_fixtures().await;

        // user_paused stays set throughout so reconcile() never starts.
        let mut supervisor = CaptureSupervisor::new(
            true,
            storage,
            metadata,
            counters,
            no_ocr(),
            probe_holder,
            capture_paused,
            mic_atom,
            dir.path().to_path_buf(),
            Arc::new(chronicle_capture::CaptureDropCounters::default()),
        );
        let _ = {
            supervisor.mark_system_asleep(true);
            supervisor.reconcile(&audio).await
        };

        // Sanity: both flags set.
        let g = supervisor.gates();
        assert!(
            g.user_paused && g.system_asleep,
            "expected both flags set before wake"
        );

        let _ = {
            supervisor.mark_system_awake();
            supervisor.reconcile(&audio).await
        };

        let g = supervisor.gates();
        assert!(
            g.user_paused,
            "user_paused must be untouched by mark_system_awake"
        );
        assert!(
            !g.system_asleep,
            "mark_system_awake must clear system_asleep"
        );
        assert!(
            !supervisor.should_run(),
            "should_run() must stay false while user_paused holds"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn shutdown_with_no_runtime_is_clean() {
        let (dir, _audio, capture_paused, storage, metadata, counters, probe_holder, mic_atom) =
            supervisor_fixtures().await;

        // user_paused = true => runtime never started.
        let supervisor = CaptureSupervisor::new(
            true,
            storage,
            metadata,
            counters,
            no_ocr(),
            probe_holder,
            capture_paused,
            mic_atom,
            dir.path().to_path_buf(),
            Arc::new(chronicle_capture::CaptureDropCounters::default()),
        );
        assert!(supervisor.runtime.is_none());

        let poisoned = supervisor.shutdown().await;
        assert!(!poisoned, "shutdown with no runtime must report no poison");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn is_running_false_without_runtime() {
        let (dir, _audio, capture_paused, storage, metadata, counters, probe_holder, mic_atom) =
            supervisor_fixtures().await;

        let supervisor = CaptureSupervisor::new(
            false,
            storage,
            metadata,
            counters,
            no_ocr(),
            probe_holder,
            capture_paused,
            mic_atom,
            dir.path().to_path_buf(),
            Arc::new(chronicle_capture::CaptureDropCounters::default()),
        );

        assert!(supervisor.should_run(), "no stop flag is set");
        assert!(!supervisor.is_running(), "no runtime has been started");
    }

    /// A supervisor whose gates all start clear. Nothing here reconciles, so
    /// nothing reaches ScreenCaptureKit.
    fn clear_supervisor<'a>(
        dir: &tempfile::TempDir,
        capture_paused: Arc<AtomicBool>,
        storage: Arc<Storage>,
        metadata: Arc<dyn AppMetadataProvider>,
        counters: Arc<PipelineCounters>,
        probe_holder: Arc<Mutex<Option<EngineStatusProbe>>>,
        mic_atom: Arc<AtomicU8>,
    ) -> CaptureSupervisor<'a, dyn AppMetadataProvider> {
        CaptureSupervisor::new(
            false,
            storage,
            metadata,
            counters,
            no_ocr(),
            probe_holder,
            capture_paused,
            mic_atom,
            dir.path().to_path_buf(),
            Arc::new(chronicle_capture::CaptureDropCounters::default()),
        )
        .with_screen_recording_gate(false)
    }

    fn phase(s: &CaptureSupervisor<'_, dyn AppMetadataProvider>) -> CapturePhase {
        CapturePhase::from_u8(s.phase_mirror.load(Ordering::Acquire))
    }

    fn spend_the_budget(s: &mut CaptureSupervisor<'_, dyn AppMetadataProvider>) {
        for _ in 0..DeathBudget::MAX_DEATHS {
            s.record_failure(StopCause::Other, Instant::now());
        }
    }

    fn lock_cell(initial: LockReading) -> (Arc<Mutex<LockReading>>, LockReader) {
        let cell = Arc::new(Mutex::new(initial));
        let reader = Arc::clone(&cell);
        (cell, Box::new(move || *reader.lock().unwrap()))
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_lock_stops_capture_and_an_unlock_starts_it() {
        let (dir, _audio, capture_paused, storage, metadata, counters, probe_holder, mic_atom) =
            supervisor_fixtures().await;
        let (lock, reader) = lock_cell(LockReading::Unlocked);
        let mut supervisor = clear_supervisor(
            &dir,
            capture_paused,
            storage,
            metadata,
            counters,
            probe_holder,
            mic_atom,
        )
        .with_lock_reader(reader);
        assert!(supervisor.should_run());

        *lock.lock().unwrap() = LockReading::Locked;
        assert!(supervisor.refresh_lock(), "a lock is a transition");
        assert!(supervisor.gates().screen_locked);
        assert_eq!(decide(supervisor.should_run(), true), ReconcileAction::Stop);
        assert_eq!(
            decide(supervisor.should_run(), false),
            ReconcileAction::None
        );

        *lock.lock().unwrap() = LockReading::Unlocked;
        assert!(supervisor.refresh_lock(), "an unlock is a transition");
        assert_eq!(
            decide(supervisor.should_run(), false),
            ReconcileAction::Start
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_locked_screen_keeps_capture_down_without_a_lock_event() {
        let (dir, audio, capture_paused, storage, metadata, counters, probe_holder, mic_atom) =
            supervisor_fixtures().await;
        let (lock, reader) = lock_cell(LockReading::Unlocked);
        let mut supervisor = clear_supervisor(
            &dir,
            capture_paused,
            storage,
            metadata,
            counters,
            probe_holder,
            mic_atom,
        )
        .with_lock_reader(reader);

        // The lock post never arrives. Each reconcile reads the state itself.
        *lock.lock().unwrap() = LockReading::Locked;
        assert_eq!(
            supervisor.reconcile(&audio).await,
            ReconcileOutcome::NoChange
        );
        assert_eq!(
            supervisor.reconcile_with(&audio, true).await,
            ReconcileOutcome::NoChange
        );
        assert!(supervisor.gates().screen_locked);
        assert!(!supervisor.is_running());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_supervisor_built_locked_waits_for_unlock() {
        let (dir, audio, capture_paused, storage, metadata, counters, probe_holder, mic_atom) =
            supervisor_fixtures().await;
        let (_lock, reader) = lock_cell(LockReading::Locked);
        let mut supervisor = clear_supervisor(
            &dir,
            capture_paused,
            storage,
            metadata,
            counters,
            probe_holder,
            mic_atom,
        )
        .with_lock_reader(reader);

        assert!(supervisor.gates().screen_locked);
        assert!(!supervisor.should_run());
        assert_eq!(
            supervisor.reconcile(&audio).await,
            ReconcileOutcome::NoChange
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_lock_releases_the_hold_and_never_spends_the_budget() {
        let (dir, _audio, capture_paused, storage, metadata, counters, probe_holder, mic_atom) =
            supervisor_fixtures().await;
        let (lock, reader) = lock_cell(LockReading::Unlocked);
        let mut supervisor = clear_supervisor(
            &dir,
            capture_paused,
            storage,
            metadata,
            counters,
            probe_holder,
            mic_atom,
        )
        .with_lock_reader(reader);

        spend_the_budget(&mut supervisor);
        assert!(supervisor.gates().hold);
        *lock.lock().unwrap() = LockReading::Locked;
        supervisor.refresh_lock();
        assert!(!supervisor.gates().hold);

        for _ in 0..6 {
            *lock.lock().unwrap() = LockReading::Unlocked;
            supervisor.refresh_lock();
            // A run that starts now and ends at the lock lasts well under 60 s.
            supervisor.note_started(Instant::now());
            *lock.lock().unwrap() = LockReading::Locked;
            supervisor.refresh_lock();
        }
        assert!(!supervisor.gates().hold);
        assert_eq!(supervisor.deaths.deaths, 0);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn an_unavailable_read_keeps_the_lock_state() {
        let (dir, _audio, capture_paused, storage, metadata, counters, probe_holder, mic_atom) =
            supervisor_fixtures().await;
        let (lock, reader) = lock_cell(LockReading::Locked);
        let mut supervisor = clear_supervisor(
            &dir,
            capture_paused,
            storage,
            metadata,
            counters,
            probe_holder,
            mic_atom,
        )
        .with_lock_reader(reader);

        *lock.lock().unwrap() = LockReading::Unavailable;
        assert!(!supervisor.refresh_lock());
        assert!(
            supervisor.gates().screen_locked,
            "Unavailable is not an unlock"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn an_unavailable_boot_read_counts_as_unlocked() {
        let (dir, _audio, capture_paused, storage, metadata, counters, probe_holder, mic_atom) =
            supervisor_fixtures().await;
        let (_lock, reader) = lock_cell(LockReading::Unavailable);
        let supervisor = clear_supervisor(
            &dir,
            capture_paused,
            storage,
            metadata,
            counters,
            probe_holder,
            mic_atom,
        )
        .with_lock_reader(reader);

        assert!(!supervisor.gates().screen_locked);
        assert!(supervisor.should_run());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_missed_unlock_clears_on_the_next_reconcile() {
        let (dir, audio, capture_paused, storage, metadata, counters, probe_holder, mic_atom) =
            supervisor_fixtures().await;
        let (lock, reader) = lock_cell(LockReading::Locked);
        let mut supervisor = clear_supervisor(
            &dir,
            capture_paused,
            storage,
            metadata,
            counters,
            probe_holder,
            mic_atom,
        )
        .with_lock_reader(reader);
        // Sleep keeps this reconcile from reaching ScreenCaptureKit.
        supervisor.mark_system_asleep(true);

        *lock.lock().unwrap() = LockReading::Unlocked;
        assert_eq!(
            supervisor.reconcile(&audio).await,
            ReconcileOutcome::NoChange
        );
        assert!(!supervisor.gates().screen_locked);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_lock_leaves_what_a_sleep_leaves_for_status() {
        let (dir, _audio, capture_paused, storage, metadata, counters, probe_holder, mic_atom) =
            supervisor_fixtures().await;
        let (lock, reader) = lock_cell(LockReading::Unlocked);
        let mut locked = clear_supervisor(
            &dir,
            Arc::clone(&capture_paused),
            Arc::clone(&storage),
            Arc::clone(&metadata),
            Arc::clone(&counters),
            Arc::clone(&probe_holder),
            Arc::clone(&mic_atom),
        )
        .with_lock_reader(reader);
        let mut asleep = clear_supervisor(
            &dir,
            capture_paused,
            storage,
            metadata,
            counters,
            probe_holder,
            mic_atom,
        );
        locked.record_failure(StopCause::Other, Instant::now());
        asleep.record_failure(StopCause::Other, Instant::now());

        *lock.lock().unwrap() = LockReading::Locked;
        locked.refresh_lock();
        asleep.mark_system_asleep(true);

        assert_eq!(phase(&locked), phase(&asleep));
        assert_eq!(phase(&locked), CapturePhase::Suspended);
        assert_eq!(locked.is_running(), asleep.is_running());
    }

    #[tokio::test]
    async fn a_missed_unlock_is_handled_within_60s() {
        let (dir, _audio, capture_paused, storage, metadata, counters, probe_holder, mic_atom) =
            supervisor_fixtures().await;
        let (lock, reader) = lock_cell(LockReading::Locked);
        let mut supervisor = clear_supervisor(
            &dir,
            capture_paused,
            storage,
            metadata,
            counters,
            probe_holder,
            mic_atom,
        )
        .with_lock_reader(reader);
        tokio::time::pause();
        let mut tick = crate::lock_recheck_interval();
        let start = tokio::time::Instant::now();

        // The unlock post never arrives.
        *lock.lock().unwrap() = LockReading::Unlocked;
        crate::lock_recheck_due(supervisor.gates().screen_locked, &mut tick).await;
        assert!(crate::recheck_finds_unlock(&mut supervisor));

        // The clock was paused mid-millisecond, and tokio rounds timers up to
        // the next one.
        let resolution = Duration::from_millis(1);
        assert!(
            start.elapsed() <= crate::LOCK_RECHECK_PERIOD + resolution,
            "elapsed={:?}",
            start.elapsed()
        );
        assert!(!supervisor.gates().screen_locked);
        assert!(supervisor.should_run());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_missed_unlock_found_at_wake_gates_the_monitor() {
        let (dir, _audio, capture_paused, storage, metadata, counters, probe_holder, mic_atom) =
            supervisor_fixtures().await;
        let (lock, reader) = lock_cell(LockReading::Locked);
        let mut supervisor = clear_supervisor(
            &dir,
            capture_paused,
            storage,
            metadata,
            counters,
            probe_holder,
            mic_atom,
        )
        .with_lock_reader(reader);
        supervisor.mark_system_asleep(true);

        // The unlock post is missed. The wake's `reconcile_after_gate_change`
        // calls `refresh_lock` first.
        *lock.lock().unwrap() = LockReading::Unlocked;
        supervisor.mark_system_awake();
        assert!(supervisor.refresh_lock());

        assert_eq!(
            crate::permission_gate::mode_for(supervisor.gates()),
            crate::permission_gate::MonitorMode::Gated,
            "the stale Screen Recording read from the sleep must reach the monitor as Gated"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_stream_death_then_a_lock_starts_again_on_a_missed_unlock() {
        let (dir, audio, capture_paused, storage, metadata, counters, probe_holder, mic_atom) =
            supervisor_fixtures().await;
        let (lock, reader) = lock_cell(LockReading::Unlocked);
        let mut supervisor = clear_supervisor(
            &dir,
            capture_paused,
            storage,
            metadata,
            counters,
            probe_holder,
            mic_atom,
        )
        .with_lock_reader(reader);

        // Display sleep under a lock ends the stream with -3815 before the
        // daemon has seen the lock.
        supervisor.record_failure(StopCause::Other, Instant::now());
        *lock.lock().unwrap() = LockReading::Locked;
        // The next Authorized read clears sr_stale. Its reconcile sees the lock.
        assert_eq!(
            supervisor.set_sr_denied(false, &audio).await,
            ReconcileOutcome::NoChange
        );
        assert!(supervisor.gates().screen_locked);

        // No power event and no unlock post. The 60 s re-read finds the unlock.
        *lock.lock().unwrap() = LockReading::Unlocked;
        assert!(crate::recheck_finds_unlock(&mut supervisor));
        assert_eq!(
            decide(supervisor.should_run(), false),
            ReconcileAction::Start
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn an_unlock_seen_inside_the_wake_reconcile_reaches_the_monitor() {
        let (dir, audio, capture_paused, storage, metadata, counters, probe_holder, mic_atom) =
            supervisor_fixtures().await;
        let (lock, reader) = lock_cell(LockReading::Locked);
        let mut supervisor = clear_supervisor(
            &dir,
            capture_paused,
            storage,
            metadata,
            counters,
            probe_holder,
            mic_atom,
        )
        .with_lock_reader(reader);
        supervisor.mark_system_asleep(true);
        let (mode_tx, mode_rx) =
            tokio::sync::watch::channel(crate::permission_gate::state_for(supervisor.gates(), 0));
        let (retry_tx, _retry_rx) = mpsc::channel::<u64>(4);
        let mut start_retry = StartRetry::new();
        let mut mic_generation = 0;

        // The unlock lands before the daemon handles SystemWake, and its post is lost.
        *lock.lock().unwrap() = LockReading::Unlocked;
        supervisor.mark_system_awake();
        let _ = crate::reconcile_after_gate_change(
            &mut supervisor,
            &audio,
            &mode_tx,
            &mut mic_generation,
            &mut start_retry,
            &retry_tx,
            &crate::poison_exit_record::NoSink,
        )
        .await;

        let state = *mode_rx.borrow();
        assert_eq!(
            state.mode,
            crate::permission_gate::MonitorMode::Gated,
            "the monitor must read again so the stale read from the sleep can clear"
        );
        assert_eq!(state.epoch, supervisor.gates().idle_epoch);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_repeated_lock_post_runs_no_reconcile() {
        let (dir, audio, capture_paused, storage, metadata, counters, probe_holder, mic_atom) =
            supervisor_fixtures().await;
        let (lock, reader) = lock_cell(LockReading::Locked);
        let mut supervisor = clear_supervisor(
            &dir,
            capture_paused,
            storage,
            metadata,
            counters,
            probe_holder,
            mic_atom,
        )
        .with_lock_reader(reader);
        // Sleep keeps the reconcile after the unlock from reaching ScreenCaptureKit.
        supervisor.mark_system_asleep(true);
        let (mode_tx, _mode_rx) =
            tokio::sync::watch::channel(crate::permission_gate::state_for(supervisor.gates(), 0));
        let (retry_tx, _retry_rx) = mpsc::channel::<u64>(4);
        let mut start_retry = StartRetry::new();
        let mut mic_generation = 0;
        let mut lock_recheck = crate::lock_recheck_interval();

        // A reconcile ends in NoChange here, which resets the retry schedule
        // and bumps its generation. An unchanged generation means no reconcile.
        let before = start_retry.generation();
        let _ = crate::handle_lock_post(
            &mut supervisor,
            &audio,
            &mode_tx,
            &mut mic_generation,
            &mut start_retry,
            &retry_tx,
            &crate::poison_exit_record::NoSink,
            &mut lock_recheck,
        )
        .await;
        assert_eq!(
            start_retry.generation(),
            before,
            "a repeat post reconciles nothing"
        );

        // The unlock post: the state changed, so the shared tail runs.
        *lock.lock().unwrap() = LockReading::Unlocked;
        let _ = crate::handle_lock_post(
            &mut supervisor,
            &audio,
            &mode_tx,
            &mut mic_generation,
            &mut start_retry,
            &retry_tx,
            &crate::poison_exit_record::NoSink,
            &mut lock_recheck,
        )
        .await;
        assert_eq!(
            start_retry.generation(),
            before + 1,
            "the reconcile's NoChange reset the schedule"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn an_unavailable_read_is_reported_once() {
        let (dir, _audio, capture_paused, storage, metadata, counters, probe_holder, mic_atom) =
            supervisor_fixtures().await;
        let (lock, reader) = lock_cell(LockReading::Unlocked);
        let mut supervisor = clear_supervisor(
            &dir,
            capture_paused,
            storage,
            metadata,
            counters,
            probe_holder,
            mic_atom,
        )
        .with_lock_reader(reader);
        assert!(!supervisor.lock_unavailable);
        assert!(!supervisor.note_lock_availability(LockReading::Unlocked));

        assert!(supervisor.note_lock_availability(LockReading::Unavailable));
        assert!(
            !supervisor.note_lock_availability(LockReading::Unavailable),
            "still unavailable, no new report"
        );
        assert!(supervisor.note_lock_availability(LockReading::Locked));
        assert!(!supervisor.note_lock_availability(LockReading::Unlocked));

        // refresh_lock feeds every reading through the same check.
        *lock.lock().unwrap() = LockReading::Unavailable;
        supervisor.refresh_lock();
        assert!(supervisor.lock_unavailable);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_lock_rejects_a_screen_read_from_before_it() {
        let (dir, _audio, capture_paused, storage, metadata, counters, probe_holder, mic_atom) =
            supervisor_fixtures().await;
        let (lock, reader) = lock_cell(LockReading::Unlocked);
        let mut supervisor = clear_supervisor(
            &dir,
            capture_paused,
            storage,
            metadata,
            counters,
            probe_holder,
            mic_atom,
        )
        .with_lock_reader(reader);
        let epoch = supervisor.gates().idle_epoch;

        *lock.lock().unwrap() = LockReading::Locked;
        supervisor.refresh_lock();
        *lock.lock().unwrap() = LockReading::Unlocked;
        supervisor.refresh_lock();

        assert!(!crate::permission_gate::accept_screen_read(
            epoch,
            supervisor.gates()
        ));
        assert!(
            !supervisor.gates().sr_stale,
            "a lock keeps the read fresh (AD4)"
        );
        assert_eq!(
            crate::permission_gate::mode_for(supervisor.gates()),
            crate::permission_gate::MonitorMode::Permitted,
            "the monitor goes back to Permitted on unlock"
        );
    }

    #[test]
    fn the_fifth_quick_death_holds() {
        let mut budget = DeathBudget::default();
        for _ in 0..4 {
            assert_eq!(budget.record(Duration::ZERO), DeathVerdict::Restart);
        }
        assert_eq!(budget.record(Duration::ZERO), DeathVerdict::Hold);
    }

    #[test]
    fn a_healthy_run_restores_the_death_budget() {
        let mut budget = DeathBudget::default();
        for _ in 0..4 {
            budget.record(Duration::from_secs(59));
        }
        assert_eq!(
            budget.record(DeathBudget::HEALTHY_RUN),
            DeathVerdict::Restart,
            "a 60 s run is healthy, a 59 s run is not"
        );
        assert_eq!(budget.deaths, 1);
    }

    #[test]
    fn reset_restores_the_death_budget() {
        let mut budget = DeathBudget::default();
        for _ in 0..4 {
            budget.record(Duration::ZERO);
        }
        budget.reset();
        assert_eq!(budget.deaths, 0);
    }

    #[test]
    fn a_notice_acts_only_for_the_current_run() {
        use StopCause::{Other, UserStopped};
        assert!(notice_acts(3, 3, true, Other));
        assert!(notice_acts(3, 3, true, UserStopped));
        assert!(!notice_acts(2, 3, true, Other), "an earlier run");
        assert!(!notice_acts(2, 3, true, UserStopped), "an earlier run");
        assert!(!notice_acts(3, 3, false, Other), "no runtime");
        assert!(
            notice_acts(3, 3, false, UserStopped),
            "a user stop outlives the runtime"
        );
        assert!(!notice_acts(2, 3, false, UserStopped));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_notice_with_no_runtime_changes_nothing() {
        let (dir, audio, capture_paused, storage, metadata, counters, probe_holder, mic_atom) =
            supervisor_fixtures().await;
        let mut supervisor = clear_supervisor(
            &dir,
            capture_paused,
            storage,
            metadata,
            counters,
            probe_holder,
            mic_atom,
        );
        let before = supervisor.gates();
        for run in [0, 1] {
            assert_eq!(
                supervisor
                    .on_stream_failed(run, StopCause::Other, Instant::now(), &audio)
                    .await,
                ReconcileOutcome::NoChange
            );
        }
        assert_eq!(supervisor.gates(), before);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_user_stop_after_the_runtime_is_gone_still_pauses() {
        let (dir, audio, capture_paused, storage, metadata, counters, probe_holder, mic_atom) =
            supervisor_fixtures().await;
        let mut supervisor = clear_supervisor(
            &dir,
            capture_paused,
            storage,
            metadata,
            counters,
            probe_holder,
            mic_atom,
        );
        // A sleep teardown dropped the runtime before the notice arrived.
        supervisor.mark_system_asleep(true);

        assert_eq!(
            supervisor
                .on_stream_failed(1, StopCause::UserStopped, Instant::now(), &audio)
                .await,
            ReconcileOutcome::NoChange,
            "a user stop from another run is dropped"
        );
        assert!(!supervisor.gates().user_paused);

        assert_eq!(
            supervisor
                .on_stream_failed(0, StopCause::UserStopped, Instant::now(), &audio)
                .await,
            ReconcileOutcome::NoChange
        );
        assert!(supervisor.gates().user_paused);
        assert!(settings::read_capture_paused(dir.path()));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn held_answer_after_user_stop_notice() {
        let (dir, audio, capture_paused, storage, metadata, counters, probe_holder, mic_atom) =
            supervisor_fixtures().await;
        let mut supervisor = clear_supervisor(
            &dir,
            capture_paused,
            storage,
            metadata,
            counters,
            probe_holder,
            mic_atom,
        );
        supervisor.mark_user_paused(true);
        assert_eq!(
            supervisor.reconcile(&audio).await,
            ReconcileOutcome::NoChange
        );
        supervisor.mark_user_paused(false);
        assert_eq!(
            supervisor.reconcile(&audio).await,
            ReconcileOutcome::NoChange
        );
        assert!(crate::permission_gate::resume_waits_for_read(
            supervisor.gates(),
            supervisor.is_running()
        ));

        // A late user stop for the current run, with no runtime (design §2, stop_rx row).
        assert_eq!(
            supervisor
                .on_stream_failed(0, StopCause::UserStopped, Instant::now(), &audio)
                .await,
            ReconcileOutcome::NoChange
        );
        assert!(supervisor.gates().user_paused);
        assert_eq!(
            crate::permission_gate::held_answer_after_gate_change(
                supervisor.gates(),
                supervisor.is_running()
            ),
            Some(crate::permission_gate::AnswerReason::GateChanged)
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_failure_waits_for_a_fresh_read() {
        let (dir, _audio, capture_paused, storage, metadata, counters, probe_holder, mic_atom) =
            supervisor_fixtures().await;
        let mut supervisor = clear_supervisor(
            &dir,
            capture_paused,
            storage,
            metadata,
            counters,
            probe_holder,
            mic_atom,
        );

        supervisor.record_failure(StopCause::Other, Instant::now());

        assert_eq!(
            supervisor.gates(),
            Gates {
                sr_stale: true,
                idle_epoch: 1,
                ..Gates::default()
            }
        );
        assert_eq!(phase(&supervisor), CapturePhase::Recovering);
        assert!(!supervisor.should_run(), "no start before a fresh read");
        // The gate half of set_sr_denied(false). The full call reconciles,
        // which would start real capture here.
        supervisor.apply_sr_read(false);
        let g = supervisor.gates();
        assert!(
            !g.hold && !g.sr_stale,
            "an Authorized read clears stale and leaves no hold"
        );
        assert!(
            supervisor.should_run(),
            "the next reconcile would start capture"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_stall_waits_for_a_fresh_read() {
        let (dir, _audio, capture_paused, storage, metadata, counters, probe_holder, mic_atom) =
            supervisor_fixtures().await;
        let mut supervisor = clear_supervisor(
            &dir,
            capture_paused,
            storage,
            metadata,
            counters,
            probe_holder,
            mic_atom,
        );
        supervisor.record_failure(StopCause::Stalled, Instant::now());
        assert_eq!(
            supervisor.gates(),
            Gates {
                sr_stale: true,
                idle_epoch: 1,
                ..Gates::default()
            }
        );
        assert_eq!(phase(&supervisor), CapturePhase::Recovering);
        assert!(!supervisor.should_run());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn repeated_starts_that_never_deliver_reach_the_hold() {
        // Measuring each run to the tick that last saw progress, not to the
        // report, is what makes this hold. Measured to the report, a 60 s
        // interval's 300 s threshold would restore the budget before every
        // stall.
        for interval in [chronicle_capture::DEFAULT_FRAME_INTERVAL_SECS, 60.0] {
            let (dir, _audio, capture_paused, storage, metadata, counters, probe_holder, mic_atom) =
                supervisor_fixtures().await;
            let mut supervisor = clear_supervisor(
                &dir,
                capture_paused,
                storage,
                metadata,
                counters,
                probe_holder,
                mic_atom,
            );
            let (threshold, _) = crate::stall_watch::stall_timing(interval);
            let mut watch = StallWatch::new(threshold);
            let mut t = Instant::now();
            for death in 1..=DeathBudget::MAX_DEATHS {
                // A fresh engine per run, with one display that never delivers.
                let probe = EngineStatusProbe {
                    frames_captured: Arc::new(std::sync::atomic::AtomicU64::new(0)),
                    frames_dropped: Arc::new(std::sync::atomic::AtomicU64::new(0)),
                    state: Arc::new(AtomicU8::new(chronicle_capture::EngineState::Running as u8)),
                    active_displays: Arc::new(std::sync::atomic::AtomicUsize::new(1)),
                    display_buffers: Arc::from(vec![chronicle_capture::DisplayBuffers {
                        display_id: 1,
                        count: Arc::new(std::sync::atomic::AtomicU64::new(0)),
                    }]),
                    ui_exclusion_known: Arc::new(AtomicBool::new(false)),
                };
                supervisor.note_started(t);
                watch.reset(t, stall_watch::buffer_counts(&probe));
                let now = t + threshold;
                let StallCheck::Stalled { ended_at, .. } =
                    stall_watch::decide_stall(&probe, &mut watch, death.into(), now)
                else {
                    panic!("interval {interval}: a frozen display stalls at the threshold");
                };
                supervisor.record_failure(StopCause::Stalled, ended_at);
                assert_eq!(
                    supervisor.gates().hold,
                    death == DeathBudget::MAX_DEATHS,
                    "interval {interval}: death {death}"
                );
                supervisor.apply_sr_read(false);
                t = now + Duration::from_secs(1);
            }
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn each_refresh_calls_after_refresh_with_settled() {
        let (dir, _audio, capture_paused, storage, metadata, counters, probe_holder, mic_atom) =
            supervisor_fixtures().await;
        let mut supervisor = clear_supervisor(
            &dir,
            capture_paused,
            storage,
            metadata,
            counters,
            probe_holder,
            mic_atom,
        );
        let now = tokio::time::Instant::now();
        supervisor.apply_refresh_result(Ok(Some(RefreshResult { settled: false })), now);
        assert_eq!(supervisor.exclusion.last_refresh_settled(), Some(false));
        supervisor.apply_refresh_result(Ok(Some(RefreshResult { settled: true })), now);
        assert_eq!(supervisor.exclusion.last_refresh_settled(), Some(true));
        // A refresh that never ran changes nothing.
        supervisor.apply_refresh_result(Ok(None), now);
        assert_eq!(supervisor.exclusion.last_refresh_settled(), Some(true));
        assert_eq!(supervisor.next_exclusion_refresh(), None);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn hold_log_line_has_kind_and_duration_only() {
        let (dir, _audio, capture_paused, storage, metadata, counters, probe_holder, mic_atom) =
            supervisor_fixtures().await;
        let supervisor = clear_supervisor(
            &dir,
            capture_paused,
            storage,
            metadata,
            counters,
            probe_holder,
            mic_atom,
        );
        let log = crate::test_log::start();
        supervisor.exclusion.set_settings_unreadable(true);
        supervisor.exclusion.set_settings_unreadable(false);
        supervisor.log_holds();
        let lines = log.take();
        let held: Vec<_> = lines
            .iter()
            .filter(|l| l.text.contains("app exclusion"))
            .collect();
        assert_eq!(held.len(), 2, "{lines:#?}");
        assert_eq!(
            held[0].text,
            "capture held for app exclusion: kind=settings_unreadable"
        );
        assert!(
            held[1].text.starts_with(
                "capture hold for app exclusion ended: kind=settings_unreadable held_ms="
            ),
            "{lines:#?}"
        );
        assert!(lines.iter().all(|l| !l.text.contains("com.")));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn stuck_updates_restart_until_the_budget_holds() {
        // Hops 1-4 of the stuck-update restart: decide_stuck marks the engine
        // Failed, and the failure it reports restarts capture through the
        // death budget, until the budget holds. The stop, the new start and
        // its coverage need ScreenCaptureKit (checked in the CHR-287 VM run).
        let (dir, _audio, capture_paused, storage, metadata, counters, probe_holder, mic_atom) =
            supervisor_fixtures().await;
        let mut supervisor = clear_supervisor(
            &dir,
            capture_paused,
            storage,
            metadata,
            counters,
            probe_holder,
            mic_atom,
        );
        let mut watch = StallWatch::new(Duration::from_secs(10));
        let mut t = Instant::now();
        for death in 1..=DeathBudget::MAX_DEATHS {
            let probe = EngineStatusProbe {
                frames_captured: Arc::new(std::sync::atomic::AtomicU64::new(0)),
                frames_dropped: Arc::new(std::sync::atomic::AtomicU64::new(0)),
                state: Arc::new(AtomicU8::new(chronicle_capture::EngineState::Running as u8)),
                active_displays: Arc::new(std::sync::atomic::AtomicUsize::new(1)),
                display_buffers: Arc::from(Vec::<chronicle_capture::DisplayBuffers>::new()),
                ui_exclusion_known: Arc::new(AtomicBool::new(false)),
            };
            supervisor.note_started(t);
            let submitted = t + Duration::from_millis(500);
            let now = submitted + STUCK_UPDATE_LIMIT;
            let StallCheck::Stalled { ended_at, .. } =
                decide_stuck(&probe, &mut watch, death.into(), Some((1, submitted)), now)
            else {
                panic!("death {death}: an update pending 30 s stalls");
            };
            assert_eq!(
                probe.snapshot().state,
                chronicle_capture::EngineState::Failed
            );
            supervisor.record_failure(StopCause::Stalled, ended_at);
            let last = death == DeathBudget::MAX_DEATHS;
            assert_eq!(supervisor.gates().hold, last, "death {death}");
            assert_eq!(
                supervisor.sr_stale, !last,
                "death {death} restarts after a fresh read"
            );
            supervisor.apply_sr_read(false);
            t = now + Duration::from_secs(1);
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn no_runtime_means_no_stall() {
        let (dir, _audio, capture_paused, storage, metadata, counters, probe_holder, mic_atom) =
            supervisor_fixtures().await;
        let mut supervisor = clear_supervisor(
            &dir,
            capture_paused,
            storage,
            metadata,
            counters,
            probe_holder,
            mic_atom,
        );
        assert_eq!(
            supervisor.check_stall(Instant::now() + Duration::from_secs(3600)),
            crate::stall_watch::StallCheck::Quiet
        );
        assert_eq!(supervisor.stall_heartbeat_period(), Duration::from_secs(5));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn five_quick_failures_hold_until_a_pause() {
        let (dir, audio, capture_paused, storage, metadata, counters, probe_holder, mic_atom) =
            supervisor_fixtures().await;
        let mut supervisor = clear_supervisor(
            &dir,
            capture_paused,
            storage,
            metadata,
            counters,
            probe_holder,
            mic_atom,
        );
        for _ in 0..4 {
            supervisor.record_failure(StopCause::Other, Instant::now());
            supervisor.apply_sr_read(false);
        }
        supervisor.record_failure(StopCause::Other, Instant::now());

        let g = supervisor.gates();
        assert!(g.hold && !g.sr_stale);
        assert_eq!(phase(&supervisor), CapturePhase::Held);
        assert!(!supervisor.should_run());
        assert_eq!(
            crate::permission_gate::mode_for(supervisor.gates()),
            crate::permission_gate::MonitorMode::Permitted,
            "a held supervisor keeps reading, so a denial can release it"
        );
        assert_eq!(
            supervisor.set_sr_denied(false, &audio).await,
            ReconcileOutcome::NoChange,
            "a grant doesn't release the hold"
        );
        assert!(supervisor.gates().hold);

        supervisor.mark_user_paused(true);
        let g = supervisor.gates();
        assert!(!g.hold);
        assert_eq!(phase(&supervisor), CapturePhase::Paused);
        assert_eq!(supervisor.deaths.deaths, 0);
        supervisor.mark_user_paused(false);
        supervisor.apply_sr_read(false);
        assert!(supervisor.should_run());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn sleep_and_a_denial_release_the_hold() {
        let (dir, audio, capture_paused, storage, metadata, counters, probe_holder, mic_atom) =
            supervisor_fixtures().await;
        let mut supervisor = clear_supervisor(
            &dir,
            capture_paused,
            storage,
            metadata,
            counters,
            probe_holder,
            mic_atom,
        );

        spend_the_budget(&mut supervisor);
        assert!(supervisor.gates().hold);
        supervisor.mark_system_asleep(true);
        assert!(!supervisor.gates().hold);
        assert_eq!(phase(&supervisor), CapturePhase::Suspended);
        supervisor.mark_system_awake();

        spend_the_budget(&mut supervisor);
        assert!(supervisor.gates().hold);
        assert_eq!(
            supervisor.set_sr_denied(true, &audio).await,
            ReconcileOutcome::NoChange
        );
        assert!(!supervisor.gates().hold);
        assert_eq!(phase(&supervisor), CapturePhase::PermissionDenied);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_healthy_run_before_a_failure_restores_the_budget() {
        let (dir, _audio, capture_paused, storage, metadata, counters, probe_holder, mic_atom) =
            supervisor_fixtures().await;
        let mut supervisor = clear_supervisor(
            &dir,
            capture_paused,
            storage,
            metadata,
            counters,
            probe_holder,
            mic_atom,
        );
        let t0 = Instant::now();
        for _ in 0..4 {
            supervisor.record_failure(StopCause::Other, t0);
        }

        supervisor.note_started(t0);
        supervisor.record_failure(StopCause::Other, t0 + DeathBudget::HEALTHY_RUN);

        assert!(!supervisor.gates().hold);
        assert_eq!(supervisor.deaths.deaths, 1);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_start_starts_the_run_clock() {
        let (dir, _audio, capture_paused, storage, metadata, counters, probe_holder, mic_atom) =
            supervisor_fixtures().await;
        let mut supervisor = clear_supervisor(
            &dir,
            capture_paused,
            storage,
            metadata,
            counters,
            probe_holder,
            mic_atom,
        );
        supervisor.record_failure(StopCause::Other, Instant::now());

        supervisor.note_started(Instant::now());

        assert!(supervisor.started_at.is_some());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_user_stop_is_a_persisted_pause() {
        let (dir, _audio, capture_paused, storage, metadata, counters, probe_holder, mic_atom) =
            supervisor_fixtures().await;
        let mut supervisor = clear_supervisor(
            &dir,
            Arc::clone(&capture_paused),
            storage,
            metadata,
            counters,
            probe_holder,
            mic_atom,
        );

        supervisor.record_failure(StopCause::Other, Instant::now());
        supervisor.record_failure(StopCause::UserStopped, Instant::now());

        assert_eq!(
            supervisor.gates(),
            Gates {
                user_paused: true,
                sr_stale: true,
                idle_epoch: 2,
                ..Gates::default()
            },
            "paused like Pause Capture, with the hold clear"
        );
        assert!(
            settings::read_capture_paused(dir.path()),
            "the pause file lands in the temp dir"
        );
        assert!(capture_paused.load(Ordering::Acquire));
        assert_eq!(phase(&supervisor), CapturePhase::Paused);
        assert_eq!(
            supervisor.deaths.deaths, 0,
            "a user stop is not a death, and the pause resets the budget"
        );
        assert!(!supervisor.should_run());
    }

    #[tokio::test(flavor = "multi_thread")]
    #[ignore] // Starts real capture, which needs Screen Recording TCC.
    async fn a_failure_with_a_runtime_books_then_stops() {
        let (dir, audio, capture_paused, storage, metadata, counters, probe_holder, mic_atom) =
            supervisor_fixtures().await;
        let mut supervisor = clear_supervisor(
            &dir,
            capture_paused,
            storage,
            metadata,
            counters,
            probe_holder,
            mic_atom,
        );
        assert_eq!(
            supervisor.reconcile(&audio).await,
            ReconcileOutcome::Started
        );

        let run = supervisor.run;
        assert_eq!(
            supervisor
                .on_stream_failed(run, StopCause::Other, Instant::now(), &audio)
                .await,
            ReconcileOutcome::Stopped
        );
        let g = supervisor.gates();
        assert!(g.sr_stale && !g.hold);
        assert_eq!(phase(&supervisor), CapturePhase::Recovering);
        assert!(!supervisor.is_running());

        supervisor.apply_sr_read(false);
        assert_eq!(
            supervisor.reconcile(&audio).await,
            ReconcileOutcome::Started
        );
        assert_eq!(
            phase(&supervisor),
            CapturePhase::Live,
            "a start publishes Live"
        );
        assert_eq!(supervisor.run, run + 1);

        assert_eq!(
            supervisor
                .on_stream_failed(run + 1, StopCause::UserStopped, Instant::now(), &audio)
                .await,
            ReconcileOutcome::Stopped
        );
        assert!(supervisor.gates().user_paused);
        assert_eq!(phase(&supervisor), CapturePhase::Paused);
        assert!(settings::read_capture_paused(dir.path()));
        assert!(!supervisor.is_running());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn the_phase_mirror_handed_in_follows_the_supervisor() {
        let (dir, _audio, capture_paused, storage, metadata, counters, probe_holder, mic_atom) =
            supervisor_fixtures().await;
        let mirror = Arc::new(AtomicU8::new(u8::MAX));
        let mut supervisor = clear_supervisor(
            &dir,
            capture_paused,
            storage,
            metadata,
            counters,
            probe_holder,
            mic_atom,
        )
        .with_phase_mirror(Arc::clone(&mirror));
        assert_eq!(
            CapturePhase::from_u8(mirror.load(Ordering::Acquire)),
            CapturePhase::Recovering,
            "the mirror starts at the supervisor's phase"
        );

        spend_the_budget(&mut supervisor);

        assert_eq!(
            CapturePhase::from_u8(mirror.load(Ordering::Acquire)),
            CapturePhase::Held
        );
    }

    fn reset_phase(s: &CaptureSupervisor<'_, dyn AppMetadataProvider>) {
        s.phase_mirror
            .store(CapturePhase::Unset as u8, Ordering::Release);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn pause_and_resume_publish_the_phase() {
        let (dir, _audio, capture_paused, storage, metadata, counters, probe_holder, mic_atom) =
            supervisor_fixtures().await;
        let mut s = clear_supervisor(
            &dir,
            capture_paused,
            storage,
            metadata,
            counters,
            probe_holder,
            mic_atom,
        );
        reset_phase(&s);
        s.mark_user_paused(true);
        assert_eq!(phase(&s), CapturePhase::Paused);
        reset_phase(&s);
        s.mark_user_paused(false);
        assert_eq!(
            phase(&s),
            CapturePhase::Recovering,
            "a resume waits for a fresh read"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn sleep_and_wake_publish_the_phase() {
        let (dir, _audio, capture_paused, storage, metadata, counters, probe_holder, mic_atom) =
            supervisor_fixtures().await;
        let mut s = clear_supervisor(
            &dir,
            capture_paused,
            storage,
            metadata,
            counters,
            probe_holder,
            mic_atom,
        );
        reset_phase(&s);
        s.mark_system_asleep(true);
        assert_eq!(phase(&s), CapturePhase::Suspended);
        reset_phase(&s);
        s.mark_system_asleep(false);
        assert_eq!(
            phase(&s),
            CapturePhase::Recovering,
            "the false branch publishes too"
        );
        s.mark_system_asleep(true);
        reset_phase(&s);
        s.mark_system_awake();
        assert_eq!(
            phase(&s),
            CapturePhase::Recovering,
            "a wake waits for a fresh read"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn lock_and_unlock_publish_the_phase() {
        let (dir, _audio, capture_paused, storage, metadata, counters, probe_holder, mic_atom) =
            supervisor_fixtures().await;
        let (lock, reader) = lock_cell(LockReading::Unlocked);
        let mut s = clear_supervisor(
            &dir,
            capture_paused,
            storage,
            metadata,
            counters,
            probe_holder,
            mic_atom,
        )
        .with_lock_reader(reader);
        *lock.lock().unwrap() = LockReading::Locked;
        reset_phase(&s);
        assert!(s.refresh_lock());
        assert_eq!(phase(&s), CapturePhase::Suspended);
        *lock.lock().unwrap() = LockReading::Unlocked;
        reset_phase(&s);
        assert!(s.refresh_lock());
        assert_eq!(phase(&s), CapturePhase::Recovering);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn screen_recording_reads_publish_the_phase() {
        let (dir, _audio, capture_paused, storage, metadata, counters, probe_holder, mic_atom) =
            supervisor_fixtures().await;
        let mut s = clear_supervisor(
            &dir,
            capture_paused,
            storage,
            metadata,
            counters,
            probe_holder,
            mic_atom,
        );
        reset_phase(&s);
        s.apply_sr_read(true);
        assert_eq!(phase(&s), CapturePhase::PermissionDenied);
        reset_phase(&s);
        s.apply_sr_read(false);
        assert_eq!(phase(&s), CapturePhase::Recovering);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn failures_publish_the_phase() {
        let (dir, _audio, capture_paused, storage, metadata, counters, probe_holder, mic_atom) =
            supervisor_fixtures().await;
        let mut s = clear_supervisor(
            &dir,
            capture_paused,
            storage,
            metadata,
            counters,
            probe_holder,
            mic_atom,
        );
        reset_phase(&s);
        s.record_failure(StopCause::Other, Instant::now());
        assert_eq!(
            phase(&s),
            CapturePhase::Recovering,
            "a single death waits for a fresh read, not a hold"
        );
        for _ in 1..DeathBudget::MAX_DEATHS - 1 {
            s.record_failure(StopCause::Other, Instant::now());
        }
        reset_phase(&s);
        s.record_failure(StopCause::Other, Instant::now());
        assert_eq!(phase(&s), CapturePhase::Held);
        reset_phase(&s);
        s.clear_failure();
        assert_eq!(phase(&s), CapturePhase::Recovering);
        reset_phase(&s);
        s.record_failure(StopCause::UserStopped, Instant::now());
        assert_eq!(phase(&s), CapturePhase::Paused);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn detaching_the_runtime_publishes_the_phase() {
        let (dir, _audio, capture_paused, storage, metadata, counters, probe_holder, mic_atom) =
            supervisor_fixtures().await;
        let mut s = clear_supervisor(
            &dir,
            capture_paused,
            storage,
            metadata,
            counters,
            probe_holder,
            mic_atom,
        );
        s.phase_mirror
            .store(CapturePhase::Live as u8, Ordering::Release);
        assert!(s.detach_runtime().is_none());
        assert_eq!(phase(&s), CapturePhase::Recovering);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn shutdown_publishes_the_phase() {
        let (dir, _audio, capture_paused, storage, metadata, counters, probe_holder, mic_atom) =
            supervisor_fixtures().await;
        let mirror = Arc::new(AtomicU8::new(CapturePhase::Unset as u8));
        let s = clear_supervisor(
            &dir,
            capture_paused,
            storage,
            metadata,
            counters,
            probe_holder,
            mic_atom,
        )
        .with_phase_mirror(Arc::clone(&mirror));
        mirror.store(CapturePhase::Live as u8, Ordering::Release);
        assert!(!s.shutdown().await);
        assert_eq!(
            CapturePhase::from_u8(mirror.load(Ordering::Acquire)),
            CapturePhase::Recovering
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn stop_capture_turns_the_mic_off_and_publishes_the_phase() {
        let (dir, audio, capture_paused, storage, metadata, counters, probe_holder, mic_atom) =
            supervisor_fixtures().await;
        let mut s = clear_supervisor(
            &dir,
            capture_paused,
            storage,
            metadata,
            counters,
            probe_holder,
            mic_atom,
        );
        s.phase_mirror
            .store(CapturePhase::Live as u8, Ordering::Release);
        s.mic_state_atom
            .store(MicState::On as u8, Ordering::Release);
        assert_eq!(s.stop_capture(&audio).await, ReconcileOutcome::Stopped);
        assert_eq!(phase(&s), CapturePhase::Recovering);
        assert_eq!(
            MicState::from_u8(s.mic_state_atom.load(Ordering::Acquire)),
            MicState::Off
        );
    }

    #[test]
    fn the_end_reason_follows_the_gate_precedence() {
        let mut g = Gates {
            sr_denied: true,
            user_paused: true,
            screen_locked: true,
            system_asleep: true,
            sr_stale: true,
            hold: true,
            idle_epoch: 0,
        };
        assert_eq!(end_reason(g), EndReason::Permission);
        g.sr_denied = false;
        assert_eq!(end_reason(g), EndReason::Paused);
        g.user_paused = false;
        assert_eq!(end_reason(g), EndReason::Locked);
        g.screen_locked = false;
        assert_eq!(end_reason(g), EndReason::Asleep);
        g.system_asleep = false;
        assert_eq!(end_reason(g), EndReason::Fault, "a hold is a stream fault");
        assert_eq!(end_reason(Gates::default()), EndReason::Fault);
    }

    type Updates = mpsc::UnboundedReceiver<Vec<SpanUpdate>>;

    /// Stops capture with two spans open, by a user pause or a shutdown. With
    /// `writer` off, the receiving end is gone before the stop.
    async fn stop_with_open_spans(shutdown: bool, writer: bool) -> Option<Updates> {
        let (dir, audio, capture_paused, storage, metadata, counters, probe_holder, mic_atom) =
            supervisor_fixtures().await;
        let (tx, rx) = mpsc::unbounded_channel();
        let mut s = clear_supervisor(
            &dir,
            capture_paused,
            storage,
            metadata,
            counters,
            probe_holder,
            mic_atom,
        )
        .with_span_updates(tx);
        let now = Moment::at(Instant::now());
        s.spans.started(now, now, [(1, 0), (2, 0)].into_iter());
        let rx = writer.then_some(rx);
        let stop = async {
            if shutdown {
                assert!(!s.shutdown().await);
            } else {
                s.mark_user_paused(true);
                assert_eq!(s.stop_capture(&audio).await, ReconcileOutcome::Stopped);
            }
        };
        tokio::time::timeout(Duration::from_secs(5), stop)
            .await
            .expect("the span recorder must never hold up a stop");
        rx
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_stop_ends_the_spans_with_a_writer_that_is_stuck() {
        for (shutdown, reason) in [(false, EndReason::Paused), (true, EndReason::Quit)] {
            // Nothing reads the channel until the stop is over.
            let mut rx = stop_with_open_spans(shutdown, true).await.unwrap();
            assert_eq!(rx.try_recv().unwrap().len(), 2, "the start");
            let closed = rx.try_recv().unwrap();
            assert_eq!(closed.len(), 2);
            assert!(closed.iter().all(|u| u.reason == Some(reason)));
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_stop_succeeds_with_no_writer_left() {
        for shutdown in [false, true] {
            stop_with_open_spans(shutdown, false).await;
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_stream_death_under_a_lock_the_daemon_has_not_seen_ends_with_locked() {
        for (reading, reason) in [
            (LockReading::Locked, EndReason::Locked),
            (LockReading::Unlocked, EndReason::Fault),
            (LockReading::Unavailable, EndReason::Fault),
        ] {
            let (dir, audio, capture_paused, storage, metadata, counters, probe_holder, mic_atom) =
                supervisor_fixtures().await;
            let (lock, reader) = lock_cell(LockReading::Unlocked);
            let (tx, mut rx) = mpsc::unbounded_channel();
            let mut s = clear_supervisor(
                &dir,
                capture_paused,
                storage,
                metadata,
                counters,
                probe_holder,
                mic_atom,
            )
            .with_lock_reader(reader)
            .with_span_updates(tx);
            let now = Moment::at(Instant::now());
            s.spans.started(now, now, [(1, 0)].into_iter());
            *lock.lock().unwrap() = reading;
            s.record_failure(StopCause::Other, Instant::now());
            assert_eq!(s.stop_capture(&audio).await, ReconcileOutcome::Stopped);
            rx.try_recv().unwrap();
            assert_eq!(rx.try_recv().unwrap()[0].reason, Some(reason));
            assert!(!s.gates().screen_locked, "the stop leaves the gate alone");
        }
    }

    use chronicle_capture::exclusion::HoldEvent;

    fn hold_event(run: u64, display_id: u32, started: bool) -> HoldEvent {
        HoldEvent {
            run,
            display_id,
            started,
            wall_ms: chrono::Utc::now().timestamp_millis(),
            uptime: Instant::now(),
        }
    }

    /// A supervisor with spans open on displays 1 and 2 in run 2, and the
    /// sending end of its hold events.
    async fn held_spans<'a>() -> (
        AudioPipeline,
        CaptureSupervisor<'a, dyn AppMetadataProvider>,
        Updates,
        mpsc::UnboundedSender<HoldEvent>,
        tempfile::TempDir,
    ) {
        let (dir, audio, capture_paused, storage, metadata, counters, probe_holder, mic_atom) =
            supervisor_fixtures().await;
        let (tx, mut rx) = mpsc::unbounded_channel();
        let mut s = clear_supervisor(
            &dir,
            capture_paused,
            storage,
            metadata,
            counters,
            probe_holder,
            mic_atom,
        )
        .with_span_updates(tx);
        let (events, received) = mpsc::unbounded_channel();
        s.hold_events = received;
        s.run = 2;
        let now = Moment::at(Instant::now());
        s.spans.started(now, now, [(1, 0), (2, 0)].into_iter());
        rx.try_recv().unwrap();
        (audio, s, rx, events, dir)
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_release_from_an_old_run_is_dropped() {
        let (_audio, mut s, mut rx, events, _dir) = held_spans().await;
        events.send(hold_event(2, 1, true)).unwrap();
        s.on_hold_events();
        let closed = rx.try_recv().unwrap();
        assert_eq!(closed[0].reason, Some(EndReason::ExcludedApp));
        events.send(hold_event(1, 1, false)).unwrap();
        s.on_hold_events();
        assert!(rx.try_recv().is_err(), "no span from an old run's release");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn queued_hold_events_are_handled_before_a_pause_closes_spans() {
        let (audio, mut s, mut rx, events, _dir) = held_spans().await;
        events.send(hold_event(2, 1, true)).unwrap();
        s.mark_user_paused(true);
        assert_eq!(s.stop_capture(&audio).await, ReconcileOutcome::Stopped);
        let mut closed: Vec<_> = std::iter::from_fn(|| rx.try_recv().ok())
            .flatten()
            .collect();
        closed.sort_by_key(|u| u.display_id);
        let reasons: Vec<_> = closed.iter().map(|u| (u.display_id, u.reason)).collect();
        assert_eq!(
            reasons,
            [
                (1, Some(EndReason::ExcludedApp)),
                (2, Some(EndReason::Paused))
            ]
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn queued_hold_events_are_handled_before_a_quit_closes_spans() {
        let (_audio, s, mut rx, events, _dir) = held_spans().await;
        events.send(hold_event(2, 2, true)).unwrap();
        assert!(!s.shutdown().await);
        let mut closed: Vec<_> = std::iter::from_fn(|| rx.try_recv().ok())
            .flatten()
            .collect();
        closed.sort_by_key(|u| u.display_id);
        let reasons: Vec<_> = closed.iter().map(|u| (u.display_id, u.reason)).collect();
        assert_eq!(
            reasons,
            [
                (1, Some(EndReason::Quit)),
                (2, Some(EndReason::ExcludedApp))
            ]
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_stall_check_handles_queued_hold_events_first() {
        let (_audio, mut s, mut rx, events, _dir) = held_spans().await;
        events.send(hold_event(2, 1, true)).unwrap();
        s.check_stall(Instant::now());
        let closed = rx.try_recv().unwrap();
        assert_eq!(closed[0].reason, Some(EndReason::ExcludedApp));
    }

    fn poison_record_in(dir: &tempfile::TempDir) -> PathBuf {
        let path = dir.path().join(crate::poison_exit_record::RECORD_NAME);
        std::fs::write(&path, b"{}").unwrap();
        path
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn boot_held_by_poison_exits_tries_no_start() {
        let (dir, audio, capture_paused, storage, metadata, counters, probe_holder, mic_atom) =
            supervisor_fixtures().await;
        let record = poison_record_in(&dir);
        let mut supervisor = clear_supervisor(
            &dir,
            capture_paused,
            storage,
            metadata,
            counters,
            probe_holder,
            mic_atom,
        )
        .with_poison_record(record.clone())
        .with_poison_hold(true);

        assert!(
            !supervisor.should_run(),
            "the hold blocks a start before any reconcile"
        );
        assert_eq!(
            supervisor.reconcile(&audio).await,
            ReconcileOutcome::NoChange
        );
        assert!(!supervisor.should_run());
        assert_eq!(phase(&supervisor), CapturePhase::Held);
        assert_eq!(
            supervisor.phase_mirror.load(Ordering::Acquire),
            phase_mirror_value(CapturePhase::Held, Some(HoldReason::PoisonExits))
        );
        assert!(record.exists(), "holding keeps the record");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn held_by_poison_exits_pause_resume_clears_record() {
        let (dir, _audio, capture_paused, storage, metadata, counters, probe_holder, mic_atom) =
            supervisor_fixtures().await;
        let record = poison_record_in(&dir);
        let mut supervisor = clear_supervisor(
            &dir,
            capture_paused,
            storage,
            metadata,
            counters,
            probe_holder,
            mic_atom,
        )
        .with_poison_record(record.clone())
        .with_poison_hold(true);

        supervisor.mark_user_paused(true);
        assert!(!record.exists(), "the pause deletes the record");
        assert!(!supervisor.gates().hold);

        supervisor.mark_user_paused(false);
        assert!(
            !supervisor.should_run(),
            "resume still waits for a fresh read"
        );
        supervisor.apply_sr_read(false);
        assert_eq!(
            decide(supervisor.should_run(), supervisor.is_running()),
            ReconcileAction::Start
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn stream_deaths_clear_leaves_record() {
        let (dir, _audio, capture_paused, storage, metadata, counters, probe_holder, mic_atom) =
            supervisor_fixtures().await;
        let record = poison_record_in(&dir);
        let mut supervisor = clear_supervisor(
            &dir,
            capture_paused,
            storage,
            metadata,
            counters,
            probe_holder,
            mic_atom,
        )
        .with_poison_record(record.clone());

        spend_the_budget(&mut supervisor);
        assert_eq!(
            supervisor.phase_mirror.load(Ordering::Acquire),
            phase_mirror_value(CapturePhase::Held, Some(HoldReason::StreamDeaths))
        );
        supervisor.mark_user_paused(true);

        assert!(!supervisor.gates().hold);
        assert!(
            record.exists(),
            "a stream-death hold keeps the poison-exit count"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn sleep_without_poison_hold_leaves_record() {
        let (dir, _audio, capture_paused, storage, metadata, counters, probe_holder, mic_atom) =
            supervisor_fixtures().await;
        let record = poison_record_in(&dir);
        let (lock, reader) = lock_cell(LockReading::Unlocked);
        let mut supervisor = clear_supervisor(
            &dir,
            capture_paused,
            storage,
            metadata,
            counters,
            probe_holder,
            mic_atom,
        )
        .with_lock_reader(reader)
        .with_poison_record(record.clone());

        supervisor.mark_system_asleep(true);
        supervisor.mark_system_awake();
        *lock.lock().unwrap() = LockReading::Locked;
        supervisor.refresh_lock();
        supervisor.mark_user_paused(true);

        assert!(
            record.exists(),
            "a sleep, lock or pause with no poison hold keeps the count"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_locked_boot_clears_a_spent_budget() {
        let (dir, _audio, capture_paused, storage, metadata, counters, probe_holder, mic_atom) =
            supervisor_fixtures().await;
        let record = poison_record_in(&dir);
        let (_lock, reader) = lock_cell(LockReading::Locked);
        let supervisor = clear_supervisor(
            &dir,
            capture_paused,
            storage,
            metadata,
            counters,
            probe_holder,
            mic_atom,
        )
        .with_lock_reader(reader)
        .with_poison_record(record.clone())
        .with_poison_hold(true);

        assert!(supervisor.gates().screen_locked);
        assert!(!supervisor.gates().hold);
        assert!(
            !record.exists(),
            "a locked boot is the lock that clears the hold"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_denied_boot_clears_a_spent_budget() {
        let (dir, _audio, capture_paused, storage, metadata, counters, probe_holder, mic_atom) =
            supervisor_fixtures().await;
        let record = poison_record_in(&dir);
        let supervisor = clear_supervisor(
            &dir,
            capture_paused,
            storage,
            metadata,
            counters,
            probe_holder,
            mic_atom,
        )
        .with_screen_recording_gate(true)
        .with_poison_record(record.clone())
        .with_poison_hold(true);

        assert!(supervisor.gates().sr_denied);
        assert!(!supervisor.gates().hold);
        assert!(
            !record.exists(),
            "a denied boot is the denial that clears the hold"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_paused_boot_clears_a_spent_budget() {
        let (dir, _audio, capture_paused, storage, metadata, counters, probe_holder, mic_atom) =
            supervisor_fixtures().await;
        let record = poison_record_in(&dir);
        let supervisor = CaptureSupervisor::new(
            true,
            storage,
            metadata,
            counters,
            no_ocr(),
            probe_holder,
            capture_paused,
            mic_atom,
            dir.path().to_path_buf(),
            Arc::new(chronicle_capture::CaptureDropCounters::default()),
        )
        .with_poison_record(record.clone())
        .with_poison_hold(true);

        assert!(!supervisor.gates().hold);
        assert!(
            !record.exists(),
            "a paused boot is the pause that clears the hold"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn sleep_lock_or_denial_clears_a_poison_hold() {
        for clear in ["sleep", "lock", "denial"] {
            let (dir, audio, capture_paused, storage, metadata, counters, probe_holder, mic_atom) =
                supervisor_fixtures().await;
            let record = poison_record_in(&dir);
            let (lock, reader) = lock_cell(LockReading::Unlocked);
            let mut supervisor = clear_supervisor(
                &dir,
                capture_paused,
                storage,
                metadata,
                counters,
                probe_holder,
                mic_atom,
            )
            .with_lock_reader(reader)
            .with_poison_record(record.clone())
            .with_poison_hold(true);

            match clear {
                "sleep" => supervisor.mark_system_asleep(true),
                "lock" => {
                    *lock.lock().unwrap() = LockReading::Locked;
                    let _ = supervisor.refresh_lock();
                }
                _ => assert_eq!(
                    supervisor.set_sr_denied(true, &audio).await,
                    ReconcileOutcome::NoChange
                ),
            }

            assert!(!supervisor.gates().hold, "{clear}");
            assert!(!record.exists(), "{clear} deletes the record");
        }
    }

    #[test]
    fn held_reason_reads_back_only_while_held() {
        use CapturePhase as P;
        for r in [HoldReason::StreamDeaths, HoldReason::PoisonExits] {
            assert_eq!(held_reason(phase_mirror_value(P::Held, Some(r))), Some(r));
            assert_eq!(held_reason(phase_mirror_value(P::Live, Some(r))), None);
        }
        assert_eq!(held_reason(phase_mirror_value(P::Held, None)), None);
        assert_eq!(
            held_reason(P::Live as u8 | 2 << 4),
            None,
            "a reason outside Held reads as none"
        );
        assert_eq!(HoldReason::PoisonExits.wire(), "poison_exits");
        assert_eq!(HoldReason::StreamDeaths.wire(), "stream_deaths");
    }

    #[test]
    fn the_phase_mirror_keeps_every_phase_under_a_reason() {
        use CapturePhase as P;
        for p in [
            P::Unset,
            P::Live,
            P::Paused,
            P::PermissionDenied,
            P::Held,
            P::Suspended,
            P::Recovering,
        ] {
            for r in [
                None,
                Some(HoldReason::StreamDeaths),
                Some(HoldReason::PoisonExits),
            ] {
                assert_eq!(
                    CapturePhase::from_u8(phase_mirror_value(p, r)),
                    p,
                    "{p:?} {r:?}"
                );
            }
        }
        assert_eq!(
            phase_mirror_value(P::Live, Some(HoldReason::PoisonExits)),
            P::Live as u8
        );
    }
}
