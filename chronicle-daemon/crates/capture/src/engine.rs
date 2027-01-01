//! Capture engine managing per-display SCStreams.
//!
//! `CaptureEngine` enumerates all connected displays, creates one `SCStream`
//! per display, and delivers frames over a bounded mpsc channel.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, SyncSender};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use block2::RcBlock;
use dispatch2::DispatchQueue;
use objc2::AnyThread;
use objc2::rc::{Retained, autoreleasepool};
use objc2_core_media::CMTime;
use objc2_foundation::{NSArray, NSError, NSInteger};
use objc2_screen_capture_kit::{
    SCContentFilter, SCDisplay, SCRunningApplication, SCShareableContent, SCStream,
    SCStreamConfiguration, SCStreamErrorCode, SCStreamErrorDomain, SCStreamOutputType,
};
use tokio::sync::mpsc;

use crate::delegate::StreamDelegate;
use crate::deps::EngineDeps;
use crate::drops::send_frame;
use crate::error::{CaptureError, Result};
use crate::exclusion::{ExclusionState, StartRun, StartStep, StreamId, Verdict, start_steps};
use crate::handler::{CaptureOutputHandler, GATE_SLOTS_PER_STREAM, GateItem, GateSender};
use crate::{CaptureConfig, CaptureStatus, CapturedFrame};

// ---------------------------------------------------------------------------
// CoreGraphics FFI for primary display detection
// ---------------------------------------------------------------------------

#[link(name = "CoreGraphics", kind = "framework")]
unsafe extern "C" {
    fn CGMainDisplayID() -> u32;
}

/// Post-construction lifecycle state of `CaptureEngine`.
///
/// Set to `Running` on successful construction. Transitions via `stop()` to
/// `Stopping` and then either `Idle` (clean teardown) or `Poisoned` (one or
/// more streams failed to stop). `Failed` means ScreenCaptureKit stopped a
/// stream while the engine was `Running`. `stop()` tears a failed engine down
/// the same way.
#[derive(Debug, Copy, Clone, PartialEq, Eq)]
#[repr(u8)]
pub enum EngineState {
    Running = 0,
    Stopping = 1,
    Idle = 2,
    Poisoned = 3,
    Failed = 4,
}

impl EngineState {
    pub(crate) fn from_u8(value: u8) -> Self {
        match value {
            0 => EngineState::Running,
            1 => EngineState::Stopping,
            2 => EngineState::Idle,
            4 => EngineState::Failed,
            _ => EngineState::Poisoned,
        }
    }
}

/// Multi-display capture engine.
///
/// Call [`CaptureEngine::start`] to enumerate displays, create one `SCStream`
/// per display, and begin delivering `CapturedFrame`s over the returned
/// receiver. Use [`stop`](CaptureEngine::stop) to tear down all streams and
/// [`status`](CaptureEngine::status) to read health counters.
pub struct CaptureEngine<'a> {
    /// Each started stream with the id it is registered under in `exclusion`.
    streams: Vec<(StreamId, Retained<SCStream>)>,
    handlers: Vec<Retained<CaptureOutputHandler>>,
    /// One per stream when `CaptureConfig::stop_notices` is set, otherwise
    /// empty. The SDK header doesn't say whether SCStream retains its
    /// delegate, so the engine does.
    delegates: Vec<Retained<StreamDelegate>>,
    display_ids: Vec<u32>,
    /// One counter per display this engine started, in start order. `stop()`
    /// leaves it in place, so a reader checks the engine state first.
    display_buffers: Arc<[DisplayBuffers]>,
    _sender: mpsc::Sender<CapturedFrame>,
    frames_captured: Arc<AtomicU64>,
    frames_dropped: Arc<AtomicU64>,
    state_atom: Arc<AtomicU8>,
    active_displays_atom: Arc<AtomicUsize>,
    deps: EngineDeps,
    /// Sorted pids of the ChronicleUI processes every stream's filter
    /// excludes. `None` after a refresh that didn't settle, so the filters are
    /// unknown. A failed lookup leaves it as it was.
    excluded_pids: Option<Vec<i32>>,
    /// True when the filters are known to exclude a running ChronicleUI. That
    /// needs a non-empty `excluded_pids`, a successful last lookup and every
    /// ChronicleUI identity read. Shared through the status probe.
    ui_exclusion_known: Arc<AtomicBool>,
    /// Borrows the `AudioPipeline` for as long as the engine lives. Lets
    /// the borrow checker enforce that callers keep the pipeline alive
    /// until the engine is dropped. Not read in the body — the field's
    /// only job is to keep the borrow alive.
    _audio_token: Option<chronicle_audio::AudioHandlerToken<'a>>,
    /// Every stream in `streams` is retired from it at stop and on drop.
    exclusion: Arc<ExclusionState>,
    /// Checks each frame before it reaches the frame channel. Stopped at stop
    /// and on drop.
    gate: GateThread,
}

/// A start's progress lines. A loud start logs each line at once. A quiet start
/// holds them until it ends, then logs them at their own level if it started and
/// at debug if it failed (design §3.4). Poison lines don't go through it.
struct StartLog {
    quiet: bool,
    held: Vec<(log::Level, String)>,
}

impl StartLog {
    fn new(quiet: bool) -> Self {
        Self {
            quiet,
            held: Vec::new(),
        }
    }

    fn for_config(config: &CaptureConfig<'_>) -> Self {
        Self::new(config.quiet)
    }

    fn line(&mut self, level: log::Level, message: String) {
        if self.quiet {
            self.held.push((level, message));
        } else {
            log::log!(level, "{message}");
        }
    }

    fn release(&mut self, started: bool) -> Vec<(log::Level, String)> {
        std::mem::take(&mut self.held)
            .into_iter()
            .map(|(level, message)| (if started { level } else { log::Level::Debug }, message))
            .collect()
    }

    fn emit(&mut self, started: bool) {
        for (level, message) in self.release(started) {
            log::log!(level, "{message}");
        }
    }

    fn started(mut self) {
        self.emit(true);
    }
}

impl Drop for StartLog {
    fn drop(&mut self) {
        self.emit(false);
    }
}

impl<'a> CaptureEngine<'a> {
    /// Enumerate displays and start one capture stream per display.
    ///
    /// Returns the engine and a receiver that delivers `CapturedFrame`s.
    /// The channel has a bounded buffer of `config.channel_buffer_size`.
    ///
    /// # Errors
    ///
    /// * `CaptureError::NoDisplays` -- no displays found
    /// * `CaptureError::ScreenCaptureKit` -- SCK returned an error
    /// * `CaptureError::PartialTeardown` -- a per-display start step failed and
    ///   rollback could not stop a started stream, or SCK never confirmed a start
    pub fn start(config: CaptureConfig<'a>) -> Result<(Self, mpsc::Receiver<CapturedFrame>)> {
        Self::start_with_deps(config, EngineDeps::default())
    }

    /// Internal entry point that accepts an injectable set of SCK seams.
    ///
    /// Public callers use [`start`](Self::start), which delegates here with
    /// `EngineDeps::default()`. Unit tests substitute alternate implementations
    /// to exercise rollback and failure paths without a real SCK runtime.
    pub(crate) fn start_with_deps(
        config: CaptureConfig<'a>,
        deps: EngineDeps,
    ) -> Result<(Self, mpsc::Receiver<CapturedFrame>)> {
        if config.frame_interval_secs <= 0.0 {
            return Err(CaptureError::ScreenCaptureKit(
                "frame_interval_secs must be positive".into(),
            ));
        }
        if config.channel_buffer_size == 0 {
            return Err(CaptureError::ScreenCaptureKit(
                "channel_buffer_size must be at least 1".into(),
            ));
        }
        let mut start_log = StartLog::for_config(&config);

        let (sender, receiver) = mpsc::channel(config.channel_buffer_size);

        let shareable = (deps.enumerate_shareable)()?;
        let displays = &shareable.displays;
        if displays.is_empty() {
            return Err(CaptureError::NoDisplays);
        }
        start_log.line(
            log::Level::Info,
            format!(
                "Capture filter excludes ChronicleUI: {}",
                !shareable.ui_apps.is_empty()
            ),
        );

        let frames_captured = Arc::new(AtomicU64::new(0));
        let frames_dropped = Arc::new(AtomicU64::new(0));
        // Created before the display loop so every stream delegate shares it.
        let state_atom = Arc::new(AtomicU8::new(EngineState::Running as u8));

        // Build a CMTime for the minimum frame interval.
        // Uses millisecond precision: e.g. 2.0 s -> value=2000, timescale=1000.
        let frame_interval = seconds_to_cmtime(config.frame_interval_secs);

        // Identify the primary display for audio output registration.
        // Fall back to the first display if CGMainDisplayID returns an ID
        // not in the enumerated list (e.g., during display hot-plug).
        let cg_primary = unsafe { CGMainDisplayID() };
        let first_display_id = unsafe { displays[0].displayID() };
        let primary_has_match = displays
            .iter()
            .any(|d| unsafe { d.displayID() } == cg_primary);
        let primary_display_id = if primary_has_match {
            cg_primary
        } else {
            start_log.line(
                log::Level::Warn,
                format!(
                    "Primary display {cg_primary} not found in enumerated displays, \
                     using first display {first_display_id} for audio"
                ),
            );
            first_display_id
        };

        let FilterPlan {
            apps: filter_apps,
            targets,
            ui_pids,
            ui_known,
        } = plan_filter(&config.exclusion, &shareable);

        let mut delegates: Vec<Retained<StreamDelegate>> = Vec::with_capacity(displays.len());
        let mut streams: Vec<(StreamId, Retained<SCStream>)> = Vec::with_capacity(displays.len());
        let mut handlers: Vec<Retained<CaptureOutputHandler>> = Vec::with_capacity(displays.len());
        let mut started_display_ids: Vec<u32> = Vec::with_capacity(displays.len());
        let mut display_buffers: Vec<DisplayBuffers> = Vec::with_capacity(displays.len());

        let (gate_tx, gate_rx) =
            std::sync::mpsc::sync_channel(GATE_SLOTS_PER_STREAM * displays.len());
        let gate = GateThread::for_engine(
            &config,
            gate_rx,
            sender.clone(),
            &frames_captured,
            &frames_dropped,
        )
        .map_err(|e| CaptureError::ScreenCaptureKit(format!("gate thread failed to start: {e}")))?;
        let mut run = StartRun::new(&config.exclusion, config.run);
        let mut built: Vec<Option<Building>> = Vec::with_capacity(displays.len());
        for step in start_steps(displays.len()) {
            match step {
                StartStep::Register(i) => {
                    let stream_id = run.register();
                    match build_stream(
                        stream_id,
                        &config,
                        &displays[i],
                        &filter_apps,
                        &gate_tx,
                        primary_display_id,
                        frame_interval,
                        &frames_dropped,
                        &state_atom,
                        &mut start_log,
                    ) {
                        Ok(b) => built.push(Some(b)),
                        Err(e) => {
                            run.abort();
                            return Err(e);
                        }
                    }
                }
                StartStep::RecordCoverage => {
                    let ids: Vec<(StreamId, u32)> = built
                        .iter()
                        .flatten()
                        .map(|b| (b.stream_id, b.display_id))
                        .collect();
                    if !run.record(&ids, &targets.set) {
                        run.abort();
                        return Err(CaptureError::ScreenCaptureKit(
                            "host clock unreadable".into(),
                        ));
                    }
                }
                StartStep::StartCapture(i) => {
                    let b = built[i].take().expect("every stream is built first");
                    let display_id = b.display_id;
                    if let Err(start_err) = (deps.start_stream)(&b.stream) {
                        run.abort();
                        let (reason, unconfirmed) = match start_err {
                            StartStreamError::Failed(m) => (m, false),
                            StartStreamError::Unconfirmed(m) => (m, true),
                        };
                        let original = CaptureError::ScreenCaptureKit(format!(
                            "failed to start capture on display {display_id}: {reason}"
                        ));
                        let err = rollback_started(
                            &streams,
                            &started_display_ids,
                            |(_, s): &(StreamId, Retained<SCStream>)| (deps.stop_stream)(s),
                            original,
                        );
                        return Err(if unconfirmed {
                            log::error!("start on display {display_id} unconfirmed: {reason}");
                            mark_unconfirmed(err, display_id, reason)
                        } else {
                            err
                        });
                    }

                    start_log.line(
                        log::Level::Info,
                        format!(
                            "Started capture on display {display_id} ({}x{}, scale {}{})",
                            b.width,
                            b.height,
                            b.scale_factor,
                            if b.is_primary { ", primary" } else { "" }
                        ),
                    );
                    streams.push((b.stream_id, b.stream));
                    started_display_ids.push(display_id);
                    handlers.push(b.handler);
                    display_buffers.push(DisplayBuffers {
                        display_id,
                        count: b.buffers,
                    });
                    if let Some(delegate) = b.delegate {
                        delegates.push(delegate);
                    }
                }
            }
        }
        run.finish();

        let active_displays_atom = Arc::new(AtomicUsize::new(streams.len()));
        let engine = Self {
            streams,
            handlers,
            delegates,
            display_ids: started_display_ids,
            display_buffers: Arc::from(display_buffers),
            _sender: sender,
            frames_captured,
            frames_dropped,
            state_atom,
            active_displays_atom,
            deps,
            excluded_pids: Some(ui_pids),
            ui_exclusion_known: Arc::new(AtomicBool::new(ui_known)),
            exclusion: Arc::clone(&config.exclusion),
            gate,
            _audio_token: config.audio,
        };

        start_log.started();
        Ok((engine, receiver))
    }

    /// Stop all active capture streams and collect per-stream teardown errors.
    ///
    /// Idempotent on `Idle` and `Stopping` (returns `Ok(())` without doing
    /// anything). On `Poisoned`, returns `CaptureError::Poisoned` because the
    /// engine cannot be stopped cleanly from a poisoned state. On `Running` or
    /// `Failed`, iterates every stream; any `stop_stream` failure is collected
    /// and the engine transitions to `Poisoned`.
    pub fn stop(&mut self) -> Result<()> {
        match self.state() {
            EngineState::Idle | EngineState::Stopping => return Ok(()),
            EngineState::Poisoned => return Err(CaptureError::Poisoned),
            EngineState::Running | EngineState::Failed => {}
        }
        self.set_state(EngineState::Stopping);

        let mut errors: Vec<(u32, String)> = Vec::new();
        for ((_, stream), display_id) in self.streams.iter().zip(self.display_ids.iter()) {
            if let Err(e) = (self.deps.stop_stream)(stream) {
                log::error!("stop_stream failed for display {display_id}: {e}");
                errors.push((*display_id, e));
            }
        }
        self.retire_streams();
        self.gate.stop();
        self.handlers.clear();
        self.delegates.clear();
        self.display_ids.clear();

        if errors.is_empty() {
            self.active_displays_atom.store(0, Ordering::Release);
            self.set_state(EngineState::Idle);
            Ok(())
        } else {
            let survivors: Vec<u32> = errors.iter().map(|(id, _)| *id).collect();
            self.active_displays_atom
                .store(survivors.len(), Ordering::Release);
            self.set_state(EngineState::Poisoned);
            Err(CaptureError::PartialTeardown {
                survivors,
                stop_errors: errors,
                original: Box::new(CaptureError::ScreenCaptureKit("engine stop failed".into())),
            })
        }
    }

    /// Clear `streams` and retire every one of them from `exclusion`.
    fn retire_streams(&mut self) {
        let ids: Vec<StreamId> = self.streams.drain(..).map(|(id, _)| id).collect();
        self.exclusion.retire_all(&ids);
    }

    fn set_state(&mut self, next: EngineState) {
        self.state_atom.store(next as u8, Ordering::Release);
    }

    /// Return a point-in-time health snapshot.
    pub fn status(&self) -> CaptureStatus {
        CaptureStatus {
            active_displays: self.streams.len(),
            total_frames_captured: self.frames_captured.load(Ordering::Relaxed),
            total_frames_dropped: self.frames_dropped.load(Ordering::Relaxed),
        }
    }

    /// Points every stream's filter at the ChronicleUI processes and listed
    /// apps running now, through the coverage book (design section 2.4).
    /// Blocks for at most 1 s for ScreenCaptureKit's app list, then for each
    /// app's bundle lookup with no time bound, then up to `FILTER_UPDATE_WAIT`
    /// for the updates. A stopped engine returns `None`, since nothing ran. A failed
    /// app-list lookup changes no filter. It clears `ui_exclusion_known` and comes back
    /// as an error for the caller to log.
    pub fn refresh_exclusion(&mut self) -> std::result::Result<Option<RefreshResult>, String> {
        if self.state() != EngineState::Running {
            return Ok(None);
        }
        let shareable = match (self.deps.refresh_shareable)() {
            Ok(shareable) => shareable,
            Err(e) => {
                // A relaunched ChronicleUI may be one the filters miss.
                self.ui_exclusion_known.store(false, Ordering::Release);
                return Err(format!("lookup failed: {e}"));
            }
        };
        let FilterPlan {
            apps,
            targets,
            ui_pids: pids,
            ui_known: _,
        } = plan_filter(&self.exclusion, &shareable);
        let updater = SckUpdater {
            streams: &self.streams,
            display_ids: &self.display_ids,
            displays: &shareable.displays,
            apps: &apps,
        };
        let settled = finish_refresh(
            &self.exclusion,
            &self.ui_exclusion_known,
            &mut self.excluded_pids,
            &targets,
            pids,
            &updater,
        );
        Ok(Some(RefreshResult { settled }))
    }

    /// Return the current post-construction state.
    pub fn state(&self) -> EngineState {
        EngineState::from_u8(self.state_atom.load(Ordering::Acquire))
    }

    /// Return a cloneable probe into the engine's live atomics.
    pub fn status_probe(&self) -> EngineStatusProbe {
        EngineStatusProbe {
            frames_captured: Arc::clone(&self.frames_captured),
            frames_dropped: Arc::clone(&self.frames_dropped),
            state: Arc::clone(&self.state_atom),
            active_displays: Arc::clone(&self.active_displays_atom),
            display_buffers: Arc::clone(&self.display_buffers),
            ui_exclusion_known: Arc::clone(&self.ui_exclusion_known),
        }
    }
}

/// One display's buffer counter, as the engine hands it out on its probe.
#[derive(Debug, Clone)]
pub struct DisplayBuffers {
    pub display_id: u32,
    pub count: Arc<AtomicU64>,
}

/// View of the capture engine's live health state. It can also make the one
/// Running→Failed transition, through `fail_if_running`.
///
/// Lets another task observe capture health without borrowing `CaptureEngine`
/// itself (which lives on the main task and isn't `Send` across that boundary).
#[derive(Clone)]
pub struct EngineStatusProbe {
    pub frames_captured: Arc<AtomicU64>,
    pub frames_dropped: Arc<AtomicU64>,
    pub state: Arc<AtomicU8>,
    pub active_displays: Arc<AtomicUsize>,
    pub display_buffers: Arc<[DisplayBuffers]>,
    /// True only while the filters are known to exclude a running ChronicleUI.
    pub ui_exclusion_known: Arc<AtomicBool>,
}

/// One point-in-time read of engine status.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EngineStatusSnapshot {
    pub frames_captured: u64,
    pub frames_dropped: u64,
    pub state: EngineState,
    pub active_displays: usize,
}

impl EngineStatusProbe {
    /// True only while the filters are known to exclude a running
    /// ChronicleUI. False when the last lookup failed or found none, a
    /// ChronicleUI identity couldn't be read, or a filter update failed.
    pub fn ui_exclusion_known(&self) -> bool {
        self.ui_exclusion_known.load(Ordering::Acquire)
    }

    /// Move the engine from Running to Failed. True only for the call that
    /// made the move.
    pub fn fail_if_running(&self) -> bool {
        crate::delegate::cas_running_to_failed(&self.state)
    }

    /// Load all four values. `Relaxed` for counters (monotonically
    /// increasing), `Acquire` for state/active_displays (they change in
    /// lockstep with engine transitions and readers want to see a coherent
    /// snapshot — a cache-line refresh per `Status` request is fine).
    pub fn snapshot(&self) -> EngineStatusSnapshot {
        EngineStatusSnapshot {
            frames_captured: self.frames_captured.load(Ordering::Relaxed),
            frames_dropped: self.frames_dropped.load(Ordering::Relaxed),
            state: EngineState::from_u8(self.state.load(Ordering::Acquire)),
            active_displays: self.active_displays.load(Ordering::Acquire),
        }
    }
}

impl Drop for CaptureEngine<'_> {
    fn drop(&mut self) {
        for (_, stream) in &self.streams {
            if let Err(e) = (self.deps.stop_stream)(stream) {
                log::warn!("Failed to stop stream on drop: {e}");
            }
        }
        self.retire_streams();
        self.handlers.clear();
        self.delegates.clear();
        self.display_ids.clear();
    }
}

// ---------------------------------------------------------------------------
// SCK helpers
// ---------------------------------------------------------------------------

/// What one exclusion refresh left behind.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RefreshResult {
    /// No update is pending, every stream's filter is its target, and every
    /// ChronicleUI process's identity was read.
    pub settled: bool,
}

/// How long a refresh waits for its updates before timing them out (design
/// section 2.4, step 7).
const FILTER_UPDATE_WAIT: Duration = Duration::from_secs(1);

/// Submit an update to every stream whose filter differs from `set` and has
/// none outstanding, and wait
/// up to `wait` for them. An update with no answer by then is timed out and
/// stays pending. A late answer still lands in the book. Returns whether the
/// book is settled.
pub(crate) fn run_refresh(
    state: &Arc<ExclusionState>,
    set: &std::collections::BTreeSet<crate::exclusion::ProcessId>,
    updater: &dyn crate::exclusion::FilterUpdater,
    wait: Duration,
) -> bool {
    let plan = state.plan_refresh(set, std::time::Instant::now());
    let (tx, rx) = std::sync::mpsc::channel::<StreamId>();
    for (stream, generation, sent) in &plan {
        let (stream, generation) = (*stream, *generation);
        let answered = Arc::clone(state);
        let tx = tx.clone();
        updater.update(
            stream,
            sent,
            Box::new(move |error| {
                answered.finish_update(stream, generation, error, crate::exclusion::host_now());
                let _ = tx.send(stream);
            }),
        );
    }
    drop(tx);
    let deadline = std::time::Instant::now() + wait;
    let mut open: Vec<(StreamId, u64)> = plan.iter().map(|(s, g, _)| (*s, *g)).collect();
    while !open.is_empty() {
        let left = deadline.saturating_duration_since(std::time::Instant::now());
        match rx.recv_timeout(left) {
            Ok(stream) => open.retain(|(s, _)| *s != stream),
            Err(_) => break,
        }
    }
    for (stream, generation) in open {
        state.time_out(stream, generation);
    }
    state.settled()
}

/// A ChronicleUI process whose identity read failed is missing from the set,
/// so no update covers it. The refresh stays unsettled and runs again.
fn refresh_settled(book_settled: bool, targets: &crate::exclusion::Targets) -> bool {
    book_settled && !targets.ui_unresolved
}

pub(crate) fn settle_refresh(
    state: &Arc<ExclusionState>,
    targets: &crate::exclusion::Targets,
    updater: &dyn crate::exclusion::FilterUpdater,
    wait: Duration,
) -> bool {
    refresh_settled(run_refresh(state, &targets.set, updater, wait), targets)
}

/// Settles a refresh. Records ChronicleUI's pids and flag when it settles,
/// and clears them when it doesn't.
fn finish_refresh(
    state: &Arc<ExclusionState>,
    known: &AtomicBool,
    excluded_pids: &mut Option<Vec<i32>>,
    targets: &crate::exclusion::Targets,
    pids: Vec<i32>,
    updater: &dyn crate::exclusion::FilterUpdater,
) -> bool {
    let settled = settle_refresh(state, targets, updater, FILTER_UPDATE_WAIT);
    if settled {
        if excluded_pids.as_ref() != Some(&pids) {
            log::info!("Capture filter excludes ChronicleUI: {}", !pids.is_empty());
        }
        known.store(!pids.is_empty(), Ordering::Release);
        *excluded_pids = Some(pids);
    } else {
        known.store(false, Ordering::Release);
        *excluded_pids = None;
    }
    settled
}

/// Sends a stream's filter update to SCK, built from one refresh's lookup when
/// the update is sent.
struct SckUpdater<'r> {
    streams: &'r [(StreamId, Retained<SCStream>)],
    display_ids: &'r [u32],
    displays: &'r [Retained<SCDisplay>],
    apps: &'r [Retained<SCRunningApplication>],
}

impl SckUpdater<'_> {
    fn stream_and_filter(
        &self,
        stream: StreamId,
    ) -> Option<(&Retained<SCStream>, Retained<SCContentFilter>)> {
        let ((_, sc_stream), display_id) = self
            .streams
            .iter()
            .zip(self.display_ids)
            .find(|((id, _), _)| *id == stream)?;
        let display = self
            .displays
            .iter()
            .find(|d| unsafe { d.displayID() } == *display_id)?;
        Some((sc_stream, content_filter(display, self.apps)))
    }
}

impl crate::exclusion::FilterUpdater for SckUpdater<'_> {
    fn update(
        &self,
        stream: StreamId,
        _set: &std::collections::BTreeSet<crate::exclusion::ProcessId>,
        done: Box<dyn FnOnce(Option<String>) + Send>,
    ) {
        #[cfg(debug_assertions)]
        if debug_stick::take() {
            // Never answered, as a stuck SCK update holds its block.
            std::mem::forget(done);
            return;
        }
        let Some((sc_stream, filter)) = self.stream_and_filter(stream) else {
            done(Some("no stream or display for this update".into()));
            return;
        };
        let done = std::sync::Mutex::new(Some(done));
        let block = RcBlock::new(move |error: *mut NSError| {
            let message =
                (!error.is_null()).then(|| unsafe { (*error).localizedDescription() }.to_string());
            if let Some(done) = done.lock().unwrap_or_else(|p| p.into_inner()).take() {
                done(message);
            }
        });
        unsafe {
            sc_stream.updateContentFilter_completionHandler(&filter, Some(&block));
        }
    }
}

/// Debug fault hooks: filter updates that SCK is never asked for and that
/// never complete, as a stuck update does.
#[cfg(debug_assertions)]
pub mod debug_stick {
    use std::sync::Mutex;
    use std::time::{Duration, Instant};

    struct Stick {
        next: bool,
        until: Option<Instant>,
    }

    impl Stick {
        /// Whether the update being sent now sticks. Uses up `next`.
        fn take(&mut self, now: Instant) -> bool {
            let next = std::mem::take(&mut self.next);
            next || self.until.is_some_and(|t| now < t)
        }
    }

    static STICK: Mutex<Stick> = Mutex::new(Stick {
        next: false,
        until: None,
    });

    /// The next filter update never completes.
    pub fn stick_next() {
        STICK.lock().unwrap_or_else(|p| p.into_inner()).next = true;
    }

    /// Every filter update sent in the next `for_` never completes.
    pub fn stick_for(for_: Duration) {
        STICK.lock().unwrap_or_else(|p| p.into_inner()).until = Some(Instant::now() + for_);
    }

    pub(super) fn take() -> bool {
        STICK
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .take(Instant::now())
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        fn unstuck() -> Stick {
            Stick {
                next: false,
                until: None,
            }
        }

        #[test]
        fn stick_next_sticks_one_update() {
            let now = Instant::now();
            let mut stick = unstuck();
            stick.next = true;
            assert!(stick.take(now));
            assert!(!stick.take(now));
        }

        #[test]
        fn stick_for_sticks_every_update_until_it_ends() {
            let now = Instant::now();
            let mut stick = unstuck();
            stick.until = Some(now + Duration::from_secs(300));
            assert!(stick.take(now));
            assert!(stick.take(now + Duration::from_secs(299)));
            assert!(!stick.take(now + Duration::from_secs(300)));
        }
    }
}

/// How often an idle gate thread checks for stop. Stop waits at most this long
/// plus one frame check.
const GATE_STOP_POLL: Duration = Duration::from_millis(250);

/// The thread between the capture handlers and the frame channel. It checks
/// each frame and forwards only safe ones (design section 1.1).
pub(crate) struct GateThread {
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
    /// The counters the thread writes, kept so a test can check they are the
    /// engine's and the config's.
    #[cfg_attr(not(test), expect(dead_code, reason = "read only by a test"))]
    counters: Option<GateCounters>,
}

#[derive(Clone)]
struct GateCounters {
    captured: Arc<AtomicU64>,
    dropped: Arc<AtomicU64>,
    drops: Arc<crate::CaptureDropCounters>,
}

impl GateThread {
    /// The gate for one engine start: the engine's per-engine counters and the
    /// config's exclusion state and process-lifetime drop counters.
    pub(crate) fn for_engine<T: Send + 'static>(
        config: &CaptureConfig<'_>,
        rx: Receiver<GateItem<T>>,
        out: mpsc::Sender<T>,
        captured: &Arc<AtomicU64>,
        dropped: &Arc<AtomicU64>,
    ) -> std::io::Result<Self> {
        Self::spawn(
            rx,
            Arc::clone(&config.exclusion),
            out,
            Arc::clone(captured),
            Arc::clone(dropped),
            Arc::clone(&config.drop_counters),
        )
    }

    pub(crate) fn spawn<T: Send + 'static>(
        rx: Receiver<GateItem<T>>,
        state: Arc<ExclusionState>,
        out: mpsc::Sender<T>,
        captured: Arc<AtomicU64>,
        dropped: Arc<AtomicU64>,
        drops: Arc<crate::CaptureDropCounters>,
    ) -> std::io::Result<Self> {
        let stop = Arc::new(AtomicBool::new(false));
        let stopping = Arc::clone(&stop);
        let counters = GateCounters {
            captured,
            dropped,
            drops,
        };
        let c = counters.clone();
        let handle = std::thread::Builder::new()
            .name("capture-gate".into())
            .spawn(move || {
                while !stopping.load(Ordering::Acquire) {
                    match rx.recv_timeout(GATE_STOP_POLL) {
                        Ok(item) => {
                            pass_gate(item, &state, &out, &c.captured, &c.dropped, &c.drops)
                        }
                        Err(RecvTimeoutError::Timeout) => {}
                        Err(RecvTimeoutError::Disconnected) => return,
                    }
                }
            })?;
        Ok(Self {
            stop,
            handle: Some(handle),
            counters: Some(counters),
        })
    }

    #[cfg(test)]
    fn stopped() -> Self {
        Self {
            stop: Arc::new(AtomicBool::new(true)),
            handle: None,
            counters: None,
        }
    }

    /// Stop the thread and wait for it. Frames still queued are released
    /// without reaching the channel.
    pub(crate) fn stop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for GateThread {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Check one queued frame, forward it if safe, and free its stream's slot.
pub(crate) fn pass_gate<T>(
    item: GateItem<T>,
    state: &Arc<ExclusionState>,
    out: &mpsc::Sender<T>,
    captured: &AtomicU64,
    dropped: &AtomicU64,
    drops: &crate::CaptureDropCounters,
) {
    let verdict = state.check_frame_at(item.stream_id, item.display_id, item.host_ns, item.at);
    let GateItem { frame, slot, .. } = item;
    if verdict == Verdict::Safe {
        send_frame(out, frame, captured, dropped, drops);
    } else {
        drops.excluded.fetch_add(1, Ordering::Relaxed);
        drop(frame);
    }
    GateItem::<()>::release_slot(&slot);
}

/// Bundle id of the menu bar app, whose audio and windows capture leaves out.
pub const UI_BUNDLE_ID: &str = "dev.heuss.chronicle.ui";

/// Indexes of every ChronicleUI entry in a list of bundle ids. Two can run at
/// once, such as a quitting instance during Quit & Reopen, or a dev build next
/// to the installed app.
fn ui_app_indices<'s>(ids: impl Iterator<Item = &'s str>) -> Vec<usize> {
    ids.enumerate()
        .filter(|(_, id)| *id == UI_BUNDLE_ID)
        .map(|(i, _)| i)
        .collect()
}

/// One app from a `SCShareableContent` lookup, with the pid and bundle id read
/// from that same object.
#[derive(Clone)]
pub(crate) struct AppEntry<A> {
    pub object: A,
    pub pid: i32,
    pub sck_id: String,
}

/// What one `SCShareableContent` lookup returns to the engine.
pub(crate) struct Shareable<A = Retained<SCRunningApplication>> {
    pub displays: Vec<Retained<SCDisplay>>,
    /// Every ChronicleUI app in the snapshot.
    pub ui_apps: Vec<AppEntry<A>>,
    /// Every app in the snapshot, ChronicleUI included.
    pub apps: Vec<AppEntry<A>>,
    /// Taken before the lookup was asked for.
    pub read_at: Instant,
}

/// One lookup's filter. `apps` are the apps to leave out, with ChronicleUI
/// first. `targets` holds the listed apps, the identity set and
/// `ui_unresolved`.
pub(crate) struct FilterPlan<A> {
    pub apps: Vec<A>,
    pub targets: crate::exclusion::Targets,
    /// ChronicleUI's pids, sorted.
    pub ui_pids: Vec<i32>,
    /// ChronicleUI is running and every one of its identities was read.
    pub ui_known: bool,
}

/// The filter a lookup gives every stream. Capture start and the exclusion
/// refresh both build theirs here.
pub(crate) fn plan_filter<A: Clone>(
    exclusion: &ExclusionState,
    shareable: &Shareable<A>,
) -> FilterPlan<A> {
    let mut ui_pids: Vec<i32> = shareable.ui_apps.iter().map(|e| e.pid).collect();
    ui_pids.sort_unstable();
    let keys: Vec<(i32, &str)> = shareable
        .apps
        .iter()
        .map(|e| (e.pid, e.sck_id.as_str()))
        .collect();
    let targets = exclusion.target_for(&ui_pids, &keys, shareable.read_at);
    let ui: Vec<A> = shareable.ui_apps.iter().map(|e| e.object.clone()).collect();
    let all: Vec<A> = shareable.apps.iter().map(|e| e.object.clone()).collect();
    let apps = filter_apps(&ui, &all, &targets.listed);
    let ui_known = !ui_pids.is_empty() && !targets.ui_unresolved;
    FilterPlan {
        apps,
        targets,
        ui_pids,
        ui_known,
    }
}

/// The apps every stream's first filter leaves out: each ChronicleUI process,
/// then each listed app the exclusion list names.
fn filter_apps<T: Clone>(ui_apps: &[T], apps: &[T], picked: &[usize]) -> Vec<T> {
    ui_apps
        .iter()
        .cloned()
        .chain(picked.iter().filter_map(|&i| apps.get(i).cloned()))
        .collect()
}

/// One display's stream, built and not yet started.
struct Building {
    stream_id: StreamId,
    display_id: u32,
    width: u32,
    height: u32,
    scale_factor: f64,
    is_primary: bool,
    stream: Retained<SCStream>,
    handler: Retained<CaptureOutputHandler>,
    buffers: Arc<AtomicU64>,
    delegate: Option<Retained<StreamDelegate>>,
}

/// Build one display's stream with its filter, configuration, outputs and
/// delegate.
#[allow(clippy::too_many_arguments)]
fn build_stream(
    stream_id: StreamId,
    config: &CaptureConfig<'_>,
    display: &SCDisplay,
    excluded_apps: &[Retained<SCRunningApplication>],
    gate_tx: &SyncSender<GateItem<CapturedFrame>>,
    primary_display_id: u32,
    frame_interval: CMTime,
    frames_dropped: &Arc<AtomicU64>,
    state_atom: &Arc<AtomicU8>,
    start_log: &mut StartLog,
) -> Result<Building> {
    let display_id = unsafe { display.displayID() };
    let width = unsafe { display.width() } as u32;
    let height = unsafe { display.height() } as u32;

    // TODO: Detect actual retina scale factor per display. External
    // non-retina monitors (common with Mac mini/Studio/Pro) use 1.0x.
    // The screencapturekit wrapper used SCShareableContentInfo::for_filter
    // for this. We need an objc2 equivalent or a CoreGraphics query
    // (CGDisplayScreenSize + pixel dimensions). For now, default to 2.0
    // which is correct for built-in Apple Silicon displays.
    let scale_factor = 2.0;
    let is_primary = display_id == primary_display_id;

    // Build the content filter and stream configuration.
    let (filter, stream_config) = autoreleasepool(|_| {
        let filter = content_filter(display, excluded_apps);

        let sc_config = unsafe { SCStreamConfiguration::new() };
        unsafe {
            sc_config.setWidth(width as usize);
            sc_config.setHeight(height as usize);
            sc_config.setShowsCursor(true);
            sc_config.setMinimumFrameInterval(frame_interval);
            // BGRA = 'BGRA' as FourCC
            sc_config.setPixelFormat(u32::from_be_bytes(*b"BGRA"));
        }

        // Configure audio capture on the primary display.
        if is_primary && let Some(ref audio) = config.audio {
            unsafe {
                sc_config.setCapturesAudio(true);
                sc_config.setSampleRate(audio.sample_rate as isize);
                sc_config.setChannelCount(audio.channel_count as isize);
                sc_config.setExcludesCurrentProcessAudio(true);
            }
        }

        (filter, sc_config)
    });

    let buffers = Arc::new(AtomicU64::new(0));
    let handler = CaptureOutputHandler::for_display(
        config,
        GateSender::new(gate_tx.clone(), stream_id, display_id),
        display_id,
        scale_factor,
        Arc::clone(frames_dropped),
        Arc::clone(&buffers),
    );
    let delegate = StreamDelegate::for_config(config, display_id, state_atom);

    // Create the SCStream.
    let stream = autoreleasepool(|_| unsafe {
        SCStream::initWithFilter_configuration_delegate(
            SCStream::alloc(),
            &filter,
            &stream_config,
            delegate.as_deref().map(StreamDelegate::as_protocol_object),
        )
    });

    // Register the output handler.
    let queue = DispatchQueue::new(&format!("com.chronicle.capture.display-{display_id}"), None);

    autoreleasepool(|_| unsafe {
        stream
            .addStreamOutput_type_sampleHandlerQueue_error(
                handler.as_protocol_object(),
                SCStreamOutputType::Screen,
                Some(&queue),
            )
            .map_err(|e| {
                CaptureError::ScreenCaptureKit(format!(
                    "failed to add output handler for display {display_id}: {}",
                    e.localizedDescription()
                ))
            })
    })?;

    // Register audio handler on the primary display's stream.
    if is_primary && let Some(ref audio) = config.audio {
        // System audio — hard error. Core functionality.
        let system_handler = audio.handler_clone();
        autoreleasepool(|_| unsafe {
            stream
                .addStreamOutput_type_sampleHandlerQueue_error(
                    &system_handler,
                    SCStreamOutputType::Audio,
                    Some(audio.queue()),
                )
                .map_err(|e| {
                    CaptureError::ScreenCaptureKit(format!(
                        "failed to register audio handler on primary display: {}",
                        e.localizedDescription()
                    ))
                })
        })?;

        start_log.line(
            log::Level::Info,
            format!("Registered audio handler on primary display {display_id}"),
        );
    }

    Ok(Building {
        stream_id,
        display_id,
        width,
        height,
        scale_factor,
        is_primary,
        stream,
        handler,
        buffers,
        delegate,
    })
}

/// The filter for one display, leaving out the windows and audio of `apps`,
/// or nothing when `apps` is empty. A start passes ChronicleUI and the listed
/// apps, and so does the exclusion refresh.
fn content_filter(
    display: &SCDisplay,
    apps: &[Retained<SCRunningApplication>],
) -> Retained<SCContentFilter> {
    let no_windows = NSArray::new();
    match apps {
        [_, ..] => {
            let apps = NSArray::from_retained_slice(apps);
            unsafe {
                SCContentFilter::initWithDisplay_excludingApplications_exceptingWindows(
                    SCContentFilter::alloc(),
                    display,
                    &apps,
                    &no_windows,
                )
            }
        }
        [] => unsafe {
            SCContentFilter::initWithDisplay_excludingWindows(
                SCContentFilter::alloc(),
                display,
                &no_windows,
            )
        },
    }
}

/// Enumerate connected displays and find ChronicleUI via SCShareableContent.
///
/// Uses a synchronous channel + block2 callback to bridge the async SCK API.
pub(crate) fn enumerate_shareable() -> Result<Shareable> {
    enumerate_shareable_within(Duration::from_secs(10))
}

/// As [`enumerate_shareable`], giving up after 1 s, for a running engine's
/// exclusion refresh.
pub(crate) fn refresh_shareable() -> Result<Shareable> {
    enumerate_shareable_within(Duration::from_secs(1))
}

/// As [`enumerate_shareable`], giving up after `timeout`.
fn enumerate_shareable_within(timeout: Duration) -> Result<Shareable> {
    let (tx, rx) = std::sync::mpsc::sync_channel::<std::result::Result<Shareable, String>>(1);
    let read_at = Instant::now();

    let block = RcBlock::new(
        move |content: *mut SCShareableContent, error: *mut NSError| {
            if !error.is_null() {
                let desc = unsafe { (*error).localizedDescription() };
                let _ = tx.send(Err(desc.to_string()));
                return;
            }

            if content.is_null() {
                let _ = tx.send(Err("SCShareableContent was null".into()));
                return;
            }

            let content = unsafe { &*content };
            let displays = unsafe { content.displays() };
            let mut result = Vec::with_capacity(displays.len());
            for i in 0..displays.len() {
                result.push(displays.objectAtIndex(i));
            }
            let apps = unsafe { content.applications() };
            let entries: Vec<AppEntry<Retained<SCRunningApplication>>> = (0..apps.len())
                .map(|i| {
                    let object = apps.objectAtIndex(i);
                    let pid = unsafe { object.processID() };
                    let sck_id = unsafe { object.bundleIdentifier() }.to_string();
                    AppEntry {
                        object,
                        pid,
                        sck_id,
                    }
                })
                .collect();
            let ui_apps = ui_app_indices(entries.iter().map(|e| e.sck_id.as_str()))
                .into_iter()
                .map(|i| entries[i].clone())
                .collect();
            let _ = tx.send(Ok(Shareable {
                displays: result,
                ui_apps,
                apps: entries,
                read_at,
            }));
        },
    );

    unsafe {
        SCShareableContent::getShareableContentWithCompletionHandler(&block);
    }

    match rx.recv_timeout(timeout) {
        Ok(result) => result.map_err(CaptureError::ScreenCaptureKit),
        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => Err(CaptureError::ScreenCaptureKit(
            "display enumeration timed out".into(),
        )),
        Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => Err(
            CaptureError::ScreenCaptureKit("display enumeration channel closed".into()),
        ),
    }
}

/// Why `start_stream` did not confirm a start.
#[derive(Debug)]
pub(crate) enum StartStreamError {
    /// SCK reported an error; the stream did not start.
    Failed(String),
    /// No completion arrived; the stream may still start later.
    Unconfirmed(String),
}

/// Start the SCStream capture, blocking until the completion handler fires.
///
/// Times out after 10 seconds to avoid hanging indefinitely if SCK
/// never invokes the completion handler.
pub(crate) fn start_stream(stream: &SCStream) -> std::result::Result<(), StartStreamError> {
    let (tx, rx) = std::sync::mpsc::sync_channel::<Option<String>>(1);

    let block = RcBlock::new(move |error: *mut NSError| {
        if error.is_null() {
            let _ = tx.send(None);
        } else {
            let desc = unsafe { (*error).localizedDescription() };
            let _ = tx.send(Some(desc.to_string()));
        }
    });

    unsafe {
        stream.startCaptureWithCompletionHandler(Some(&block));
    }

    match rx.recv_timeout(std::time::Duration::from_secs(10)) {
        Ok(None) => Ok(()),
        Ok(Some(err)) => Err(StartStreamError::Failed(err)),
        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => Err(StartStreamError::Unconfirmed(
            "start capture timed out".into(),
        )),
        Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => Err(StartStreamError::Unconfirmed(
            "start capture completion handler channel closed".into(),
        )),
    }
}

/// True when a stop-completion error means the stream was already stopped —
/// the goal state, reached before we asked. macOS tears down secondary-display
/// streams on system sleep faster than our reconcile Stop runs, so this is a
/// routine race, not a teardown failure. Treating it as one would count the
/// stream as a PartialTeardown survivor and falsely poison the engine.
///
/// Safety of the success mapping rests on every `stop_stream` call site
/// running only after `start_stream` completed for that stream — true at all
/// three today (`stop()`, start-rollback, `Drop`). A future call site that
/// could stop a mid-start stream must not inherit this mapping blindly:
/// -3808 from a never-started stream is not success.
fn is_benign_stop_error(is_stream_domain: bool, code: NSInteger) -> bool {
    is_stream_domain && code == SCStreamErrorCode::AttemptToStopStreamState.0
}

/// Stop the SCStream capture, blocking until the completion handler fires.
///
/// Times out after 5 seconds. This is shorter than start because stop runs
/// in the Drop path — a hung stop would make the daemon unkillable.
pub(crate) fn stop_stream(stream: &SCStream) -> std::result::Result<(), String> {
    let (tx, rx) = std::sync::mpsc::sync_channel::<Option<String>>(1);

    let block = RcBlock::new(move |error: *mut NSError| {
        if error.is_null() {
            let _ = tx.send(None);
            return;
        }
        // SAFETY: SCK passes a valid NSError when non-null; read-only access
        // inside the completion callback.
        let (is_stream_domain, code) =
            unsafe { (&*(*error).domain() == SCStreamErrorDomain, (*error).code()) };
        if is_benign_stop_error(is_stream_domain, code) {
            log::debug!("stop_stream: stream already stopped; treating as stopped");
            let _ = tx.send(None);
        } else {
            let desc = unsafe { (*error).localizedDescription() };
            let _ = tx.send(Some(desc.to_string()));
        }
    });

    unsafe {
        stream.stopCaptureWithCompletionHandler(Some(&block));
    }

    match rx.recv_timeout(std::time::Duration::from_secs(5)) {
        Ok(None) => Ok(()),
        Ok(Some(err)) => Err(err),
        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => Err("stop capture timed out".into()),
        Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
            Err("stop capture completion handler channel closed".into())
        }
    }
}

/// Stop every stream that already started, then classify the failure.
/// Generic so tests can pass fake streams.
fn rollback_started<T>(
    streams: &[T],
    display_ids: &[u32],
    stop: impl Fn(&T) -> std::result::Result<(), String>,
    original: CaptureError,
) -> CaptureError {
    debug_assert_eq!(streams.len(), display_ids.len());
    let mut stop_errors: Vec<(u32, String)> = Vec::new();
    let mut survivors: Vec<u32> = Vec::new();
    for (started, started_id) in streams.iter().zip(display_ids.iter()) {
        if let Err(stop_err) = stop(started) {
            log::error!("rollback stop_stream failed for display {started_id}: {stop_err}");
            stop_errors.push((*started_id, stop_err));
            survivors.push(*started_id);
        }
    }
    if stop_errors.is_empty() {
        original
    } else {
        CaptureError::PartialTeardown {
            survivors,
            stop_errors,
            original: Box::new(original),
        }
    }
}

/// A start SCK never confirmed may still come up, so count its display as a
/// survivor.
fn mark_unconfirmed(err: CaptureError, display_id: u32, reason: String) -> CaptureError {
    match err {
        CaptureError::PartialTeardown {
            mut survivors,
            mut stop_errors,
            original,
        } => {
            survivors.push(display_id);
            stop_errors.push((display_id, reason));
            CaptureError::PartialTeardown {
                survivors,
                stop_errors,
                original,
            }
        }
        other => CaptureError::PartialTeardown {
            survivors: vec![display_id],
            stop_errors: vec![(display_id, reason)],
            original: Box::new(other),
        },
    }
}

/// Convert a fractional-seconds interval into a `CMTime`.
///
/// Uses millisecond precision (timescale = 1000) so values like 0.5 s or 2.0 s
/// are represented accurately.
fn seconds_to_cmtime(secs: f64) -> CMTime {
    let millis = (secs * 1000.0).round() as i64;
    unsafe { CMTime::new(millis, 1000) }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::deps::EngineDeps;

    #[test]
    fn a_start_log_takes_quiet_from_its_config() {
        let quiet = CaptureConfig {
            quiet: true,
            ..CaptureConfig::default()
        };
        assert!(StartLog::for_config(&quiet).quiet);
        assert!(!StartLog::for_config(&CaptureConfig::default()).quiet);
    }

    #[test]
    fn a_quiet_start_logs_its_progress_at_debug_only_when_it_fails() {
        let mut started = StartLog::new(true);
        started.line(log::Level::Warn, "w".into());
        started.line(log::Level::Info, "i".into());
        assert_eq!(
            started.release(true),
            vec![
                (log::Level::Warn, "w".into()),
                (log::Level::Info, "i".into())
            ],
            "a quiet start that succeeds keeps each line's level"
        );

        let mut failed = StartLog::new(true);
        failed.line(log::Level::Warn, "w".into());
        failed.line(log::Level::Info, "i".into());
        assert_eq!(
            failed.release(false),
            vec![
                (log::Level::Debug, "w".into()),
                (log::Level::Debug, "i".into())
            ]
        );

        let mut loud = StartLog::new(false);
        loud.line(log::Level::Info, "i".into());
        assert!(
            loud.release(false).is_empty(),
            "a loud start logs each line at once"
        );
    }

    #[test]
    fn seconds_to_cmtime_converts_correctly() {
        let time = seconds_to_cmtime(2.0);
        // CMTime is packed — copy fields to locals to avoid unaligned access.
        let value = { time.value };
        let timescale = { time.timescale };
        assert_eq!(value, 2000);
        assert_eq!(timescale, 1000);
    }

    #[test]
    fn seconds_to_cmtime_fractional() {
        let time = seconds_to_cmtime(0.5);
        let value = { time.value };
        let timescale = { time.timescale };
        assert_eq!(value, 500);
        assert_eq!(timescale, 1000);
    }

    #[test]
    fn already_stopped_error_is_benign() {
        assert!(is_benign_stop_error(
            true,
            SCStreamErrorCode::AttemptToStopStreamState.0
        ));
    }

    #[test]
    fn other_stop_errors_are_not_benign() {
        // Same domain, different code — a real stop failure.
        assert!(!is_benign_stop_error(
            true,
            SCStreamErrorCode::InternalError.0
        ));
        // Right code, wrong domain — not SCK's already-stopped signal.
        assert!(!is_benign_stop_error(
            false,
            SCStreamErrorCode::AttemptToStopStreamState.0
        ));
    }

    #[test]
    fn engine_state_variants_compile_and_compare() {
        assert_eq!(EngineState::Running, EngineState::Running);
        assert_ne!(EngineState::Running, EngineState::Idle);
        assert_ne!(EngineState::Stopping, EngineState::Poisoned);
    }

    use crate::handler::queue_frame;

    struct NoWindows;

    impl crate::exclusion::SystemWindows for NoWindows {
        fn on_screen_owners(&self) -> Option<Vec<i32>> {
            Some(Vec::new())
        }
        fn process_identity(&self, _pid: i32) -> Option<crate::exclusion::ProcessId> {
            None
        }
        fn executable_path(&self, _pid: i32) -> Option<String> {
            None
        }
        fn is_bundle(&self, dir: &str) -> Option<bool> {
            Some(dir.ends_with(".app"))
        }

        fn bundle_id(&self, _app_path: &str) -> Option<String> {
            None
        }
    }

    #[test]
    fn the_gate_counts_into_the_engine_and_config_counters() {
        let config = crate::CaptureConfig::default();
        let (_tx, rx) = std::sync::mpsc::sync_channel::<GateItem<u8>>(1);
        let (out, _out_rx) = mpsc::channel(1);
        let captured = Arc::new(AtomicU64::new(0));
        let dropped = Arc::new(AtomicU64::new(0));
        let gate = GateThread::for_engine(&config, rx, out, &captured, &dropped).unwrap();
        let c = gate.counters.as_ref().unwrap();
        assert!(Arc::ptr_eq(&c.captured, &captured));
        assert!(Arc::ptr_eq(&c.dropped, &dropped));
        assert!(Arc::ptr_eq(&c.drops, &config.drop_counters));
    }

    /// One window on screen, owned by pid 10 in Foo.app.
    struct OneApp;

    impl crate::exclusion::SystemWindows for OneApp {
        fn on_screen_owners(&self) -> Option<Vec<i32>> {
            Some(vec![10])
        }
        fn process_identity(&self, pid: i32) -> Option<crate::exclusion::ProcessId> {
            Some(crate::exclusion::ProcessId { pid, started_us: 1 })
        }
        fn executable_path(&self, _pid: i32) -> Option<String> {
            Some("/Applications/Foo.app/Contents/MacOS/Foo".into())
        }
        fn is_bundle(&self, dir: &str) -> Option<bool> {
            Some(dir.ends_with(".app"))
        }

        fn bundle_id(&self, _app_path: &str) -> Option<String> {
            Some("com.example.foo".into())
        }
    }

    #[test]
    fn the_gate_thread_keeps_an_uncovered_excluded_window_out() {
        let state = Arc::new(ExclusionState::new(Arc::new(OneApp)));
        state.set_excluded(["com.example.foo".to_string()]);
        let mut run = crate::exclusion::StartRun::new(&state, 0);
        let live = run.register();
        assert!(run.record(&[(live, 1)], &std::collections::BTreeSet::new()));
        run.finish();
        let (tx, rx) = std::sync::mpsc::sync_channel(4);
        let a = GateSender::new(tx, live, 1);
        let (out, mut out_rx) = mpsc::channel(4);
        let drops = Arc::new(crate::CaptureDropCounters::default());
        let gate = GateThread::spawn(
            rx,
            Arc::clone(&state),
            out,
            Arc::new(AtomicU64::new(0)),
            Arc::new(AtomicU64::new(0)),
            Arc::clone(&drops),
        )
        .unwrap();
        queue_frame(
            &a,
            1u8,
            crate::exclusion::host_now(),
            crate::exclusion::FrameTime::now(),
            &AtomicU64::new(0),
            &drops,
        );
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while a.queued() > 0 && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        drop(gate);
        assert!(out_rx.try_recv().is_err());
        assert_eq!(drops.snapshot().excluded, 1);
        assert!(state.hold().is_some());
    }

    #[test]
    fn gate_queue_holds_at_most_two_frames_per_stream() {
        let (tx, _rx) = std::sync::mpsc::sync_channel(16);
        let a = GateSender::new(tx.clone(), 1, 1);
        let b = GateSender::new(tx, 2, 2);
        let drops = crate::CaptureDropCounters::default();
        let dropped = AtomicU64::new(0);
        assert!(queue_frame(
            &a,
            1u8,
            Some(1),
            crate::exclusion::FrameTime::now(),
            &dropped,
            &drops
        ));
        assert!(queue_frame(
            &a,
            2u8,
            Some(1),
            crate::exclusion::FrameTime::now(),
            &dropped,
            &drops
        ));
        assert!(!queue_frame(
            &a,
            3u8,
            Some(1),
            crate::exclusion::FrameTime::now(),
            &dropped,
            &drops
        ));
        assert!(queue_frame(
            &b,
            4u8,
            Some(1),
            crate::exclusion::FrameTime::now(),
            &dropped,
            &drops
        ));
        assert_eq!(drops.snapshot().gate_queue_full, 1);
    }

    #[test]
    fn a_full_gate_slot_drops_and_counts_the_frame() {
        let (tx, _rx) = std::sync::mpsc::sync_channel(1);
        let a = GateSender::new(tx.clone(), 1, 1);
        let b = GateSender::new(tx, 2, 2);
        let drops = crate::CaptureDropCounters::default();
        let dropped = AtomicU64::new(0);
        assert!(queue_frame(
            &a,
            1u8,
            Some(1),
            crate::exclusion::FrameTime::now(),
            &dropped,
            &drops
        ));
        assert!(!queue_frame(
            &b,
            2u8,
            Some(1),
            crate::exclusion::FrameTime::now(),
            &dropped,
            &drops
        ));
        assert_eq!(drops.snapshot().gate_queue_full, 1);
        assert_eq!(b.queued(), 0, "a refused frame gives its slot back");
    }

    #[test]
    fn a_stream_slot_is_freed_only_after_forward_or_drop() {
        let (tx, rx) = std::sync::mpsc::sync_channel(16);
        let a = GateSender::new(tx, 1, 1);
        let drops = crate::CaptureDropCounters::default();
        let dropped = AtomicU64::new(0);
        queue_frame(
            &a,
            1u8,
            Some(1),
            crate::exclusion::FrameTime::now(),
            &dropped,
            &drops,
        );
        queue_frame(
            &a,
            2u8,
            Some(1),
            crate::exclusion::FrameTime::now(),
            &dropped,
            &drops,
        );
        let item = rx.try_recv().unwrap();
        assert_eq!(a.queued(), 2, "a taken frame still holds its slot");
        let state = Arc::new(ExclusionState::new(Arc::new(NoWindows)));
        let (out, _out_rx) = mpsc::channel(4);
        let captured = AtomicU64::new(0);
        pass_gate(item, &state, &out, &captured, &dropped, &drops);
        assert_eq!(a.queued(), 1);
    }

    #[test]
    fn the_gate_thread_forwards_only_safe_frames_to_the_channel() {
        let state = Arc::new(ExclusionState::new(Arc::new(NoWindows)));
        state.set_excluded(["com.example.foo".to_string()]);
        let mut run = crate::exclusion::StartRun::new(&state, 0);
        let live = run.register();
        assert!(run.record(&[(live, 1)], &std::collections::BTreeSet::new()));
        run.finish();
        let (tx, rx) = std::sync::mpsc::sync_channel(16);
        let a = GateSender::new(tx.clone(), live, 1);
        let gone = GateSender::new(tx, live + 100, 2);
        let (out, mut out_rx) = mpsc::channel(8);
        let drops = Arc::new(crate::CaptureDropCounters::default());
        let gate = GateThread::spawn(
            rx,
            Arc::clone(&state),
            out,
            Arc::new(AtomicU64::new(0)),
            Arc::new(AtomicU64::new(0)),
            Arc::clone(&drops),
        )
        .unwrap();
        let dropped = AtomicU64::new(0);
        let now = crate::exclusion::host_now();
        queue_frame(
            &a,
            1u8,
            now,
            crate::exclusion::FrameTime::now(),
            &dropped,
            &drops,
        );
        queue_frame(
            &gone,
            2u8,
            now,
            crate::exclusion::FrameTime::now(),
            &dropped,
            &drops,
        );
        queue_frame(
            &a,
            3u8,
            now,
            crate::exclusion::FrameTime::now(),
            &dropped,
            &drops,
        );
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while (a.queued() > 0 || gone.queued() > 0) && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        drop(gate);
        let mut got = Vec::new();
        while let Ok(f) = out_rx.try_recv() {
            got.push(f);
        }
        assert_eq!(got, vec![1, 3]);
        assert_eq!(drops.snapshot().excluded, 1);
    }

    #[test]
    fn content_filter_excludes_ui_and_listed_apps() {
        let ui = ["ui"];
        let listed = ["finder", "foo", "ui", "bar"];
        assert_eq!(filter_apps(&ui, &listed, &[1, 3]), vec!["ui", "foo", "bar"]);
        assert_eq!(filter_apps(&ui, &listed, &[]), vec!["ui"]);
        assert_eq!(filter_apps::<&str>(&[], &listed, &[1]), vec!["foo"]);
    }

    fn entry(object: &'static str, pid: i32, sck_id: &str) -> AppEntry<&'static str> {
        AppEntry {
            object,
            pid,
            sck_id: sck_id.to_string(),
        }
    }

    fn plain(
        ui_apps: Vec<AppEntry<&'static str>>,
        apps: Vec<AppEntry<&'static str>>,
    ) -> Shareable<&'static str> {
        Shareable {
            displays: Vec::new(),
            ui_apps,
            apps,
            read_at: Instant::now(),
        }
    }

    fn listing(list: &[&str]) -> ExclusionState {
        let state = ExclusionState::new(Arc::new(crate::exclusion::tests::apps_sys()));
        state.set_excluded(list.iter().map(|s| s.to_string()));
        state
    }

    #[test]
    fn plan_filter_ui_known_needs_a_resolved_ui() {
        let state = listing(&[]);
        assert!(!plan_filter(&state, &plain(Vec::new(), Vec::new())).ui_known);
        let resolved = entry("ui", 20, UI_BUNDLE_ID);
        assert!(plan_filter(&state, &plain(vec![resolved.clone()], vec![resolved])).ui_known);
        let unresolved = entry("ui", 99, UI_BUNDLE_ID);
        assert!(!plan_filter(&state, &plain(vec![unresolved.clone()], vec![unresolved])).ui_known);
    }

    #[test]
    fn plan_filter_includes_an_app_matched_by_sck_id() {
        use crate::exclusion::tests::{apps_sys, ident};
        let sys = apps_sys();
        sys.starts.lock().unwrap().insert(30, [5].into());
        let state = ExclusionState::new(Arc::new(sys));
        state.set_excluded(["com.qt".to_string()]);
        // Apps out of pid order, with ChronicleUI not last, so a pid paired
        // with the wrong object would pick the wrong one.
        let ui = entry("ui", 20, UI_BUNDLE_ID);
        let ui_low = entry("ui-low", 15, UI_BUNDLE_ID);
        let sh = plain(
            vec![ui.clone(), ui_low],
            vec![
                entry("bar", 12, "com.bar"),
                ui,
                entry("qt", 30, "com.qt"),
                entry("foo", 10, "com.foo"),
            ],
        );
        let plan = plan_filter(&state, &sh);
        assert_eq!(plan.apps, vec!["ui", "ui-low", "qt"]);
        assert_eq!(plan.targets.listed, vec![2]);
        assert_eq!(plan.ui_pids, vec![15, 20]);
        assert_eq!(
            plan.targets.set,
            std::collections::BTreeSet::from([ident(20), ident(30)])
        );
    }

    #[test]
    fn plan_filter_puts_ui_then_listed_objects_in_the_filter() {
        use crate::exclusion::tests::ident;
        let state = listing(&["com.foo"]);
        let ui = entry("ui", 20, UI_BUNDLE_ID);
        let sh = plain(
            vec![ui.clone()],
            vec![entry("foo", 10, ""), entry("bar", 12, ""), ui],
        );
        let plan = plan_filter(&state, &sh);
        assert_eq!(plan.apps, vec!["ui", "foo"]);
        assert_eq!(plan.targets.listed, vec![0]);
        assert_eq!(plan.ui_pids, vec![20]);
        assert_eq!(
            plan.targets.set,
            std::collections::BTreeSet::from([ident(10), ident(20)])
        );
    }

    #[test]
    fn ui_app_indices_picks_every_chronicle_ui_bundle_id() {
        let ids = [
            "com.apple.finder",
            "dev.heuss.chronicle.ui",
            "dev.heuss.chronicle.daemon",
            "dev.heuss.chronicle.ui",
        ];
        assert_eq!(ui_app_indices(ids.iter().copied()), vec![1, 3]);
        assert!(ui_app_indices(["com.apple.finder"].iter().copied()).is_empty());
        assert!(ui_app_indices(["dev.heuss.chronicle.ui.helper"].iter().copied()).is_empty());
    }

    #[test]
    fn engine_deps_default_uses_real_implementations() {
        // Compile-time check: Default::default() builds.
        let _deps = crate::deps::EngineDeps::default();
    }

    #[test]
    fn start_with_deps_rejects_empty_display_list() {
        fn empty_displays() -> Result<Shareable> {
            Ok(Shareable {
                displays: Vec::new(),
                ui_apps: Vec::new(),
                apps: Vec::new(),
                read_at: Instant::now(),
            })
        }
        fn unreachable_start(_: &SCStream) -> std::result::Result<(), StartStreamError> {
            unreachable!("start should not be called when there are no displays")
        }
        fn unreachable_stop(_: &SCStream) -> std::result::Result<(), String> {
            unreachable!("stop should not be called when there are no displays")
        }

        let deps = crate::deps::EngineDeps {
            enumerate_shareable: empty_displays,
            refresh_shareable: empty_displays,
            start_stream: unreachable_start,
            stop_stream: unreachable_stop,
        };
        let result = CaptureEngine::start_with_deps(CaptureConfig::default(), deps);
        assert!(matches!(result, Err(CaptureError::NoDisplays)));
    }

    // Rollback tests run only on macOS where the SCK framework links.
    // The `EngineDeps` seam intercepts before any ObjC call reaches SCK;
    // the streams constructed inside the loop are never started because
    // fake `start_stream` fires first.
    #[cfg(target_os = "macos")]
    #[test]
    #[ignore] // Requires real SCDisplay enumeration, which needs Screen Recording TCC.
    fn rollback_reports_partial_teardown_when_stop_fails() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static START_CALLS: AtomicUsize = AtomicUsize::new(0);
        static STOP_CALLS: AtomicUsize = AtomicUsize::new(0);

        fn fail_on_third_start(_: &SCStream) -> std::result::Result<(), StartStreamError> {
            let n = START_CALLS.fetch_add(1, Ordering::SeqCst);
            if n == 2 {
                Err(StartStreamError::Failed(
                    "injected failure on 3rd stream".into(),
                ))
            } else {
                Ok(())
            }
        }
        fn fail_on_first_stop(_: &SCStream) -> std::result::Result<(), String> {
            let n = STOP_CALLS.fetch_add(1, Ordering::SeqCst);
            if n == 0 {
                Err("injected stop failure".into())
            } else {
                Ok(())
            }
        }

        let deps = crate::deps::EngineDeps {
            enumerate_shareable: crate::engine::enumerate_shareable,
            refresh_shareable: crate::engine::refresh_shareable,
            start_stream: fail_on_third_start,
            stop_stream: fail_on_first_stop,
        };
        let err = CaptureEngine::start_with_deps(CaptureConfig::default(), deps)
            .err()
            .expect("rollback should fail");
        match err {
            CaptureError::PartialTeardown {
                survivors,
                stop_errors,
                ..
            } => {
                assert_eq!(survivors.len(), 1, "expected one survivor");
                assert_eq!(stop_errors.len(), 1, "expected one stop error");
            }
            other => panic!("expected PartialTeardown, got {other:?}"),
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    #[ignore] // Requires real SCDisplay enumeration, which needs Screen Recording TCC.
    fn rollback_no_error_when_all_stops_succeed() {
        // When rollback's stop_stream calls all succeed, the caller should
        // see the original `ScreenCaptureKit` start error — not a
        // `PartialTeardown` — because no streams survived.
        use std::sync::atomic::{AtomicUsize, Ordering};
        static START_CALLS: AtomicUsize = AtomicUsize::new(0);

        fn fail_on_second_start(_: &SCStream) -> std::result::Result<(), StartStreamError> {
            let n = START_CALLS.fetch_add(1, Ordering::SeqCst);
            if n == 1 {
                Err(StartStreamError::Failed(
                    "injected failure on 2nd stream".into(),
                ))
            } else {
                Ok(())
            }
        }
        fn always_stop_ok(_: &SCStream) -> std::result::Result<(), String> {
            Ok(())
        }

        let deps = crate::deps::EngineDeps {
            enumerate_shareable: crate::engine::enumerate_shareable,
            refresh_shareable: crate::engine::refresh_shareable,
            start_stream: fail_on_second_start,
            stop_stream: always_stop_ok,
        };
        let err = CaptureEngine::start_with_deps(CaptureConfig::default(), deps)
            .err()
            .expect("rollback should surface the start error");
        assert!(
            matches!(err, CaptureError::ScreenCaptureKit(_)),
            "clean rollback should return ScreenCaptureKit, got {err:?}"
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    #[ignore] // Requires real SCDisplay enumeration, which needs Screen Recording TCC.
    fn every_stream_gets_a_delegate() {
        use objc2::DefinedClass;

        let (tx, _notices) = mpsc::channel(64);
        let config = CaptureConfig {
            run: 9,
            stop_notices: Some(tx),
            ..CaptureConfig::default()
        };
        let (mut engine, _rx) =
            CaptureEngine::start(config).expect("engine must start on macOS with TCC granted");
        assert!(!engine.streams.is_empty());
        assert_eq!(engine.delegates.len(), engine.streams.len());
        let ids: Vec<u32> = engine
            .delegates
            .iter()
            .map(|d| d.ivars().display_id)
            .collect();
        assert_eq!(ids, engine.display_ids);
        for d in &engine.delegates {
            assert!(Arc::ptr_eq(&engine.state_atom, &d.ivars().state));
            assert_eq!(d.ivars().run, 9);
        }
        // Drive the first delegate's callback body: the engine itself fails.
        let first = engine.delegates[0].ivars();
        let error = NSError::new(-3821, &objc2_foundation::NSString::from_str("test"));
        assert!(crate::delegate::on_stop(
            &first.state,
            &first.notices,
            first.run,
            first.display_id,
            error
        ));
        assert_eq!(engine.state(), EngineState::Failed);
        engine.stop().expect("stop must succeed");
        assert!(engine.delegates.is_empty());
    }

    #[cfg(target_os = "macos")]
    #[test]
    #[ignore] // Requires real SCDisplay enumeration, which needs Screen Recording TCC.
    fn every_display_counts_its_buffers() {
        let (mut engine, _rx) = CaptureEngine::start(CaptureConfig::default())
            .expect("engine must start on macOS with TCC granted");
        let ids: Vec<u32> = engine
            .display_buffers
            .iter()
            .map(|d| d.display_id)
            .collect();
        assert_eq!(ids, engine.display_ids);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while engine
            .display_buffers
            .iter()
            .any(|d| d.count.load(Ordering::Relaxed) == 0)
        {
            assert!(
                std::time::Instant::now() < deadline,
                "every display must deliver a buffer within 5 s"
            );
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
        engine.stop().expect("stop must succeed");
    }

    fn test_engine_with_state(state: EngineState) -> CaptureEngine<'static> {
        let (sender, _rx) = mpsc::channel(1);
        CaptureEngine {
            streams: Vec::new(),
            handlers: Vec::new(),
            delegates: Vec::new(),
            display_ids: vec![4, 9],
            display_buffers: Arc::from(
                [4u32, 9]
                    .map(|display_id| DisplayBuffers {
                        display_id,
                        count: Arc::new(AtomicU64::new(0)),
                    })
                    .to_vec(),
            ),
            _sender: sender,
            frames_captured: Arc::new(AtomicU64::new(0)),
            frames_dropped: Arc::new(AtomicU64::new(0)),
            state_atom: Arc::new(AtomicU8::new(state as u8)),
            active_displays_atom: Arc::new(AtomicUsize::new(0)),
            deps: EngineDeps::default(),
            excluded_pids: Some(vec![42]),
            ui_exclusion_known: Arc::new(AtomicBool::new(true)),
            exclusion: Arc::new(ExclusionState::new(Arc::new(crate::windows::MacWindows))),
            gate: GateThread::stopped(),
            _audio_token: None,
        }
    }

    fn no_ui_running() -> Result<Shareable> {
        Ok(Shareable {
            displays: Vec::new(),
            ui_apps: Vec::new(),
            apps: Vec::new(),
            read_at: Instant::now(),
        })
    }

    fn lookup_fails() -> Result<Shareable> {
        Err(CaptureError::ScreenCaptureKit("lookup failed".into()))
    }

    fn lookup_must_not_run() -> Result<Shareable> {
        panic!("a stopped engine must not look up shareable content")
    }

    fn engine_with_refresh_lookup(
        state: EngineState,
        lookup: fn() -> Result<Shareable>,
    ) -> CaptureEngine<'static> {
        let mut engine = test_engine_with_state(state);
        engine.deps.refresh_shareable = lookup;
        engine
    }

    const SETTLED: RefreshResult = RefreshResult { settled: true };

    #[test]
    fn refresh_exclusion_on_a_stopped_engine_does_nothing() {
        let mut engine = engine_with_refresh_lookup(EngineState::Idle, lookup_must_not_run);
        assert_eq!(engine.refresh_exclusion(), Ok(None));
        assert_eq!(engine.excluded_pids, Some(vec![42]));
    }

    #[test]
    fn refresh_exclusion_records_the_processes_it_now_excludes() {
        let mut engine = engine_with_refresh_lookup(EngineState::Running, no_ui_running);
        assert_eq!(engine.refresh_exclusion(), Ok(Some(SETTLED)));
        assert_eq!(engine.excluded_pids, Some(Vec::new()));
        assert!(!engine.status_probe().ui_exclusion_known());
    }

    #[test]
    fn a_failed_refresh_lookup_keeps_the_processes_but_not_the_known_flag() {
        let mut engine = engine_with_refresh_lookup(EngineState::Running, lookup_fails);
        assert_eq!(
            engine.refresh_exclusion(),
            Err("lookup failed: screen capture kit error: lookup failed".to_string())
        );
        assert_eq!(engine.excluded_pids, Some(vec![42]));
        assert!(!engine.status_probe().ui_exclusion_known());
    }

    #[test]
    fn an_unchanged_refresh_sets_the_known_flag_from_the_processes() {
        let mut engine = engine_with_refresh_lookup(EngineState::Running, no_ui_running);
        engine.excluded_pids = Some(Vec::new());
        let result = engine.refresh_exclusion().unwrap().unwrap();
        assert_eq!(result.settled, engine.exclusion.settled());
        assert_eq!(engine.excluded_pids, Some(Vec::new()));
        assert!(!engine.status_probe().ui_exclusion_known());
    }

    #[test]
    fn refresh_keeps_ui_exclusion_known_semantics() {
        let mut engine = engine_with_refresh_lookup(EngineState::Running, no_ui_running);
        engine.excluded_pids = None;
        assert_eq!(engine.refresh_exclusion(), Ok(Some(SETTLED)));
        assert_eq!(engine.excluded_pids, Some(Vec::new()));
        assert!(!engine.status_probe().ui_exclusion_known());
    }

    #[test]
    fn a_failed_update_clears_ui_exclusion_known() {
        let mut engine = engine_with_refresh_lookup(EngineState::Running, no_ui_running);
        engine.ui_exclusion_known.store(true, Ordering::Release);
        let mut run = crate::exclusion::StartRun::new(&engine.exclusion, 0);
        let s = run.register();
        let held = std::collections::BTreeSet::from([pid(20)]);
        assert!(run.record(&[(s, 4)], &held));
        run.finish();
        // The book's stream has no SCStream in this engine, so its update fails.
        assert_eq!(
            engine.refresh_exclusion(),
            Ok(Some(RefreshResult { settled: false }))
        );
        assert!(!engine.status_probe().ui_exclusion_known());
        assert_eq!(engine.excluded_pids, None);
    }

    fn pid(n: i32) -> crate::exclusion::ProcessId {
        crate::exclusion::ProcessId {
            pid: n,
            started_us: 1,
        }
    }

    type Done = Box<dyn FnOnce(Option<String>) + Send>;
    type PidSet = std::collections::BTreeSet<crate::exclusion::ProcessId>;

    #[derive(Clone, Copy)]
    enum Reply {
        Complete,
        Fail,
        Hang,
    }

    /// Records each update, and answers it as `reply` says.
    struct FakeUpdater {
        reply: Reply,
        calls: std::sync::Mutex<Vec<(StreamId, PidSet)>>,
        hung: std::sync::Mutex<Vec<Done>>,
    }

    impl FakeUpdater {
        fn new(reply: Reply) -> Self {
            Self {
                reply,
                calls: std::sync::Mutex::new(Vec::new()),
                hung: std::sync::Mutex::new(Vec::new()),
            }
        }

        fn streams(&self) -> Vec<StreamId> {
            self.calls.lock().unwrap().iter().map(|(s, _)| *s).collect()
        }
    }

    impl crate::exclusion::FilterUpdater for FakeUpdater {
        fn update(&self, stream: StreamId, set: &PidSet, done: Done) {
            self.calls.lock().unwrap().extend([(stream, set.clone())]);
            match self.reply {
                Reply::Complete => done(None),
                Reply::Fail => done(Some("refused".into())),
                Reply::Hang => self.hung.lock().unwrap().extend([done]),
            }
        }
    }

    /// A state with one stream per entry, each started with its own set.
    fn book_state(sets: &[&[i32]]) -> (Arc<ExclusionState>, Vec<StreamId>) {
        let state = Arc::new(ExclusionState::new(Arc::new(NoWindows)));
        let mut run = crate::exclusion::StartRun::new(&state, 0);
        let mut ids = Vec::new();
        for (i, one) in sets.iter().enumerate() {
            let s = run.register();
            assert!(run.record(&[(s, i as u32 + 1)], &set(one)));
            ids.extend([s]);
        }
        run.finish();
        (state, ids)
    }

    fn set(ids: &[i32]) -> PidSet {
        ids.iter().map(|&n| pid(n)).collect()
    }

    const WAIT: Duration = Duration::from_millis(30);

    #[test]
    fn refresh_submits_only_changed_streams() {
        let (state, ids) = book_state(&[&[10], &[]]);
        let fake = FakeUpdater::new(Reply::Complete);
        assert!(run_refresh(&state, &set(&[10]), &fake, WAIT));
        assert_eq!(fake.streams(), vec![ids[1]]);
    }

    #[test]
    fn refresh_skips_a_stream_with_a_pending_update() {
        let (state, _ids) = book_state(&[&[]]);
        let hang = FakeUpdater::new(Reply::Hang);
        assert!(!run_refresh(&state, &set(&[10]), &hang, WAIT));
        let fake = FakeUpdater::new(Reply::Complete);
        assert!(!run_refresh(&state, &set(&[10, 12]), &fake, WAIT));
        assert!(fake.streams().is_empty());
        assert!(state.pending_since().is_some());
    }

    #[test]
    fn a_failed_update_clears_coverage() {
        let (state, ids) = book_state(&[&[10]]);
        let fake = FakeUpdater::new(Reply::Fail);
        assert!(!run_refresh(&state, &set(&[10, 12]), &fake, WAIT));
        assert_eq!(state.covered_from(ids[0], pid(10)), None);
        assert_eq!(state.pending_since(), None);
    }

    #[test]
    fn a_timed_out_update_stays_pending() {
        let (state, ids) = book_state(&[&[10]]);
        let hang = FakeUpdater::new(Reply::Hang);
        let began = std::time::Instant::now();
        assert!(!run_refresh(&state, &set(&[10, 12]), &hang, WAIT));
        assert!(began.elapsed() >= WAIT);
        assert_eq!(state.covered_from(ids[0], pid(10)), None);
        assert!(state.pending_since().is_some());
        // A late completion still lands.
        let done = hang.hung.lock().unwrap().pop().unwrap();
        done(None);
        assert!(state.covered_from(ids[0], pid(12)).is_some());
        assert!(state.settled());
    }

    #[test]
    fn refresh_updates_when_only_the_ui_pids_change() {
        let (state, ids) = book_state(&[&[20]]);
        let fake = FakeUpdater::new(Reply::Complete);
        assert!(run_refresh(&state, &set(&[21]), &fake, WAIT));
        assert_eq!(
            fake.calls.lock().unwrap().clone(),
            vec![(ids[0], set(&[21]))]
        );
    }

    #[test]
    fn an_unresolved_ui_process_keeps_the_refresh_unsettled() {
        let mut targets = crate::exclusion::Targets::default();
        assert!(refresh_settled(true, &targets));
        targets.ui_unresolved = true;
        assert!(!refresh_settled(true, &targets));
        assert!(!refresh_settled(false, &targets));
    }

    #[test]
    fn settle_refresh_is_unsettled_for_an_unresolved_ui() {
        let (state, _ids) = book_state(&[&[20]]);
        let fake = FakeUpdater::new(Reply::Complete);
        let resolved = crate::exclusion::Targets {
            set: set(&[20]),
            ..Default::default()
        };
        assert!(settle_refresh(&state, &resolved, &fake, WAIT));
        assert!(state.settled());
        // Pid 99 has no identity, so its ChronicleUI entry is unresolved.
        let unresolved = state.target_for(&[99], &[], Instant::now());
        assert!(unresolved.ui_unresolved);
        assert!(!settle_refresh(&state, &unresolved, &fake, WAIT));
    }

    #[test]
    fn finish_refresh_clears_the_record_for_an_unresolved_ui() {
        let (state, _ids) = book_state(&[&[20]]);
        let fake = FakeUpdater::new(Reply::Complete);
        let known = AtomicBool::new(true);
        let mut excluded = Some(vec![42]);
        let unresolved = crate::exclusion::Targets {
            set: set(&[20]),
            ui_unresolved: true,
            ..Default::default()
        };
        assert!(!finish_refresh(
            &state,
            &known,
            &mut excluded,
            &unresolved,
            vec![20],
            &fake
        ));
        assert!(!known.load(Ordering::Acquire));
        assert_eq!(excluded, None);
        let resolved = crate::exclusion::Targets {
            set: set(&[20]),
            ..Default::default()
        };
        assert!(finish_refresh(
            &state,
            &known,
            &mut excluded,
            &resolved,
            vec![20],
            &fake
        ));
        assert!(known.load(Ordering::Acquire));
        assert_eq!(excluded, Some(vec![20]));
    }

    #[test]
    fn an_unlisted_lasting_failure_still_settles() {
        let sys = crate::exclusion::tests::apps_sys();
        sys.starts.lock().unwrap().insert(30, [5].into());
        let state = Arc::new(ExclusionState::new(Arc::new(sys)));
        state.set_excluded(["com.foo".to_string()]);
        let mut run = crate::exclusion::StartRun::new(&state, 0);
        let s = run.register();
        assert!(run.record(&[(s, 1)], &PidSet::new()));
        run.finish();
        let sh = plain(Vec::new(), vec![entry("other", 30, "com.other")]);
        let fake = FakeUpdater::new(Reply::Complete);
        for _ in 0..2 {
            let plan = plan_filter(&state, &sh);
            assert!(settle_refresh(&state, &plan.targets, &fake, WAIT));
        }
        assert!(fake.streams().is_empty());
    }

    #[test]
    fn refresh_skips_when_ui_pids_unchanged() {
        let (state, _ids) = book_state(&[&[20]]);
        let fake = FakeUpdater::new(Reply::Complete);
        assert!(run_refresh(&state, &set(&[20]), &fake, WAIT));
        assert!(fake.streams().is_empty());
    }

    #[test]
    fn status_probe_hands_out_the_engine_display_buffers() {
        let engine = test_engine_with_state(EngineState::Running);
        let probe = engine.status_probe();
        assert!(Arc::ptr_eq(&engine.display_buffers, &probe.display_buffers));
        let ids: Vec<u32> = probe.display_buffers.iter().map(|d| d.display_id).collect();
        assert_eq!(
            ids, engine.display_ids,
            "one counter per display, in display order"
        );
    }

    #[test]
    fn only_a_running_engine_fails_on_fail_if_running() {
        for start in [
            EngineState::Running,
            EngineState::Stopping,
            EngineState::Idle,
            EngineState::Poisoned,
            EngineState::Failed,
        ] {
            let probe = test_engine_with_state(start).status_probe();
            let won = probe.fail_if_running();
            assert_eq!(won, start == EngineState::Running, "{start:?}");
            let after = EngineState::from_u8(probe.state.load(Ordering::Acquire));
            let expected = if won { EngineState::Failed } else { start };
            assert_eq!(after, expected, "{start:?}");
        }
    }

    #[test]
    fn engine_state_from_u8_maps_every_value() {
        for state in [
            EngineState::Running,
            EngineState::Stopping,
            EngineState::Idle,
            EngineState::Poisoned,
            EngineState::Failed,
        ] {
            assert_eq!(EngineState::from_u8(state as u8), state);
        }
        assert_eq!(EngineState::from_u8(5), EngineState::Poisoned);
    }

    #[test]
    fn stop_on_failed_transitions_to_idle() {
        let mut engine = test_engine_with_state(EngineState::Failed);
        engine.stop().expect("stop on Failed must succeed");
        assert_eq!(engine.state(), EngineState::Idle);
    }

    #[test]
    fn stop_reads_the_state_atom() {
        // Another thread can move the shared atom, so stop() must read it.
        let mut engine = test_engine_with_state(EngineState::Running);
        engine
            .state_atom
            .store(EngineState::Failed as u8, Ordering::Release);
        assert_eq!(engine.state(), EngineState::Failed);
        engine.stop().expect("stop after a failure must succeed");
        assert_eq!(engine.state(), EngineState::Idle);
    }

    #[test]
    fn stop_on_idle_is_idempotent() {
        let mut engine = test_engine_with_state(EngineState::Idle);
        engine.stop().expect("stop on Idle must be idempotent");
        assert_eq!(engine.state(), EngineState::Idle);
    }

    #[test]
    fn stop_on_poisoned_returns_poisoned_err() {
        let mut engine = test_engine_with_state(EngineState::Poisoned);
        let err = engine.stop().expect_err("stop on Poisoned must error");
        assert!(matches!(err, CaptureError::Poisoned));
        assert_eq!(engine.state(), EngineState::Poisoned);
    }

    #[test]
    fn stop_success_transitions_to_idle() {
        // Empty streams vec → no deps.stop_stream calls → clean transition.
        let mut engine = test_engine_with_state(EngineState::Running);
        engine
            .stop()
            .expect("stop on Running with no streams must succeed");
        assert_eq!(engine.state(), EngineState::Idle);
    }

    #[cfg(target_os = "macos")]
    #[test]
    #[ignore] // Requires real SCStream (TCC) to populate the streams vec.
    fn stop_failure_transitions_to_poisoned() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static STOP_CALLS: AtomicUsize = AtomicUsize::new(0);
        fn always_fails(_: &SCStream) -> std::result::Result<(), String> {
            STOP_CALLS.fetch_add(1, Ordering::SeqCst);
            Err("injected stop failure".into())
        }

        // Use the real start path to get a populated engine, then swap deps
        // so the next stop() call fails deterministically.
        let (mut engine, _rx) = CaptureEngine::start(CaptureConfig::default())
            .expect("engine must start on macOS with TCC granted");
        engine.deps = EngineDeps {
            stop_stream: always_fails,
            ..EngineDeps::default()
        };

        let err = engine
            .stop()
            .expect_err("stop must fail when deps.stop_stream fails");
        assert!(matches!(err, CaptureError::PartialTeardown { .. }));
        assert_eq!(engine.state(), EngineState::Poisoned);
    }

    #[test]
    fn status_probe_reads_live_state_and_counters() {
        use crate::{EngineState, EngineStatusProbe};
        use std::sync::Arc;
        use std::sync::atomic::{AtomicU8, AtomicU64, AtomicUsize, Ordering};

        let captured = Arc::new(AtomicU64::new(42));
        let dropped = Arc::new(AtomicU64::new(3));
        let state = Arc::new(AtomicU8::new(EngineState::Running as u8));
        let active = Arc::new(AtomicUsize::new(2));
        let probe = EngineStatusProbe {
            frames_captured: Arc::clone(&captured),
            frames_dropped: Arc::clone(&dropped),
            state: Arc::clone(&state),
            active_displays: Arc::clone(&active),
            display_buffers: Arc::from(Vec::<crate::DisplayBuffers>::new()),
            ui_exclusion_known: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        };
        let snap = probe.snapshot();
        assert_eq!(snap.frames_captured, 42);
        assert_eq!(snap.frames_dropped, 3);
        assert_eq!(snap.state, EngineState::Running);
        assert_eq!(snap.active_displays, 2);

        // Simulate a transition to `Idle`; probe must observe it.
        state.store(EngineState::Idle as u8, Ordering::Release);
        active.store(0, Ordering::Release);
        let snap2 = probe.snapshot();
        assert_eq!(snap2.state, EngineState::Idle);
        assert_eq!(snap2.active_displays, 0);
    }

    #[test]
    fn rollback_started_returns_original_when_all_stops_succeed() {
        let stopped = std::cell::RefCell::new(Vec::new());
        let err = rollback_started(
            &[10u32, 20],
            &[1, 2],
            |s: &u32| {
                stopped.borrow_mut().push(*s);
                Ok(())
            },
            CaptureError::ScreenCaptureKit("boom".into()),
        );
        assert_eq!(
            *stopped.borrow(),
            vec![10, 20],
            "each started stream stops once"
        );
        assert!(
            matches!(err, CaptureError::ScreenCaptureKit(ref m) if m == "boom"),
            "all stops succeeded, so the original error is returned, got {err:?}"
        );
    }

    #[test]
    fn rollback_started_reports_survivors_when_a_stop_fails() {
        let stopped = std::cell::RefCell::new(Vec::new());
        let err = rollback_started(
            &[10u32, 20, 30],
            &[1, 2, 3],
            |s: &u32| {
                stopped.borrow_mut().push(*s);
                if *s == 20 { Err("hung".into()) } else { Ok(()) }
            },
            CaptureError::ScreenCaptureKit("boom".into()),
        );
        assert_eq!(
            *stopped.borrow(),
            vec![10, 20, 30],
            "a failed stop must not end the rollback"
        );
        match err {
            CaptureError::PartialTeardown {
                survivors,
                stop_errors,
                original,
            } => {
                assert_eq!(survivors, vec![2]);
                assert_eq!(stop_errors, vec![(2, "hung".to_string())]);
                assert!(matches!(*original, CaptureError::ScreenCaptureKit(ref m) if m == "boom"));
            }
            other => panic!("expected PartialTeardown, got {other:?}"),
        }
    }

    #[test]
    fn repeated_poisoned_rollbacks_leave_simulated_survivors() {
        // Simulated handles. This shows the hung streams pile up across rounds,
        // not that a real SCStream survives.
        let live = std::cell::RefCell::new(std::collections::BTreeSet::new());
        for round in 1..=3usize {
            let (hung, healthy) = (round * 10, round * 10 + 1);
            live.borrow_mut().extend([hung, healthy]);
            let err = rollback_started(
                &[hung, healthy],
                &[1, 2],
                |s: &usize| {
                    if s.is_multiple_of(10) {
                        Err("hung".into())
                    } else {
                        live.borrow_mut().remove(s);
                        Ok(())
                    }
                },
                CaptureError::ScreenCaptureKit("display 3 failed".into()),
            );
            match err {
                CaptureError::PartialTeardown { survivors, .. } => {
                    assert_eq!(survivors, vec![1], "round {round}");
                }
                other => panic!("round {round}: expected PartialTeardown, got {other:?}"),
            }
            assert_eq!(live.borrow().len(), round, "round {round}");
        }
    }

    #[test]
    fn unconfirmed_start_poisons_a_clean_rollback() {
        let err = mark_unconfirmed(
            CaptureError::ScreenCaptureKit("boom".into()),
            7,
            "start capture timed out".into(),
        );
        match err {
            CaptureError::PartialTeardown {
                survivors,
                stop_errors,
                original,
            } => {
                assert_eq!(survivors, vec![7]);
                assert_eq!(
                    stop_errors,
                    vec![(7, "start capture timed out".to_string())]
                );
                assert!(matches!(*original, CaptureError::ScreenCaptureKit(ref m) if m == "boom"));
            }
            other => panic!("expected PartialTeardown, got {other:?}"),
        }
    }

    #[test]
    fn unconfirmed_start_joins_existing_survivors() {
        let existing = CaptureError::PartialTeardown {
            survivors: vec![2],
            stop_errors: vec![(2, "hung".into())],
            original: Box::new(CaptureError::ScreenCaptureKit("boom".into())),
        };
        let err = mark_unconfirmed(existing, 7, "start capture timed out".into());
        match err {
            CaptureError::PartialTeardown {
                survivors,
                stop_errors,
                ..
            } => {
                assert_eq!(survivors, vec![2, 7]);
                assert_eq!(
                    stop_errors,
                    vec![
                        (2, "hung".to_string()),
                        (7, "start capture timed out".to_string())
                    ]
                );
            }
            other => panic!("expected PartialTeardown, got {other:?}"),
        }
    }
}
