use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering};
use std::sync::mpsc::RecvTimeoutError;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use arc_swap::ArcSwap;
use chronicle_capture::{EngineState, EngineStatusProbe};
use chronicle_ipc::{
    AssistantLimitsWire, AssistantName, AssistantToken, AudioStats, CaptureStats, ErrorCode,
    MicState, OcrStats, Request, RequestHandler, Response, StatusData, StorageStats,
};
use chronicle_storage::assistants::AssistantRow;

use crate::assist::layer::Layer;
use crate::assist::registry::{Entry, Limits, Registry};
use crate::assist::socket::AssistSocket;
use crate::assist::token::{Name, Token};
use tokio::sync::mpsc;

use crate::capture_supervisor::CapturePhase;
use crate::pipeline::counters::PipelineCounters;
use crate::provisioning::TranscriptionStatusCell;

/// How long a playback prepare or an opening player waits for a requested
/// exclusion refresh.
const UI_REFRESH_WAIT: Duration = Duration::from_millis(500);
/// Clock times a range request may start at: from 1970 to the year 10000.
const CLOCK_MS: std::ops::Range<i64> = 0..253_402_300_800_000;

/// Counts exclusion refreshes asked for and finished. The main loop runs
/// them; a playback prepare or an opening player waits for the ones asked for
/// before it.
pub(crate) struct ExclusionRefresh {
    requested: AtomicU64,
    completed: tokio::sync::watch::Sender<u64>,
    wake: tokio::sync::Notify,
}

impl ExclusionRefresh {
    pub(crate) fn new() -> Arc<Self> {
        Arc::new(Self {
            requested: AtomicU64::new(0),
            completed: tokio::sync::watch::Sender::new(0),
            wake: tokio::sync::Notify::new(),
        })
    }

    /// Asks for a refresh. Returns the count a waiter needs.
    pub(crate) fn request(&self) -> u64 {
        let target = self.requested.fetch_add(1, Ordering::SeqCst) + 1;
        self.wake.notify_one();
        target
    }

    pub(crate) fn target(&self) -> u64 {
        self.requested.load(Ordering::SeqCst)
    }

    pub(crate) async fn requested(&self) {
        self.wake.notified().await;
    }

    fn complete_through(&self, n: u64) {
        self.completed.send_if_modified(|c| {
            let newer = n > *c;
            if newer {
                *c = n;
            }
            newer
        });
    }

    async fn wait_for(&self, target: u64) {
        let mut rx = self.completed.subscribe();
        let _ = rx.wait_for(|&c| c >= target).await;
    }
}

/// Runs one refresh and marks every request made before it as done.
pub(crate) async fn run_exclusion_refresh<F, Fut>(ui: &ExclusionRefresh, refresh: F)
where
    F: FnOnce() -> Fut,
    Fut: std::future::Future<Output = ()>,
{
    let through = ui.target();
    refresh().await;
    ui.complete_through(through);
}

/// Sample rate for the INFO search-latency log: 1 in N successful searches.
/// DEBUG carries every search but is off by default; this sampled INFO line
/// keeps NFR-1 (search p95 < 200ms) observable in production without flooding
/// the logs. See CHR-62.
const SEARCH_SAMPLE_RATE: u64 = 20;

/// Monotonic counter of successful searches, used only to sample the INFO log.
static SEARCH_LOG_COUNT: AtomicU64 = AtomicU64::new(0);

/// Whether the `n`th (0-based) successful search should emit the sampled INFO
/// latency line. Factored out so the cadence is unit-testable.
fn should_sample_search(n: u64) -> bool {
    n.is_multiple_of(SEARCH_SAMPLE_RATE)
}

/// In-process control message: a mic toggle request plus its reply channel.
pub(crate) struct MicCommand {
    pub enabled: bool,
    pub reply: std::sync::mpsc::SyncSender<chronicle_ipc::MicState>,
}

/// In-process control message: a capture pause/resume request plus its
/// reply channel. The reply carries the resulting `paused` flag.
/// Fields are read by the T12 main-loop drain.
pub(crate) struct CaptureCommand {
    pub action: CaptureAction,
    pub reply: std::sync::mpsc::SyncSender<bool>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CaptureAction {
    Pause,
    Resume,
}

/// In-process control message: a model-switch request plus its reply channel.
/// The reply is the event loop's accept/reject decision, not the outcome of
/// the provision — that lands asynchronously in the status cell (AD-9).
///
/// `variant` is a `ModelVariant`, not a `String`: the allow-list check happens
/// in the handler, so nothing downstream can be reached with an unvalidated
/// name (docs/use-cases/transcription.md "Allow-Listed Model Variant").
pub(crate) struct ModelCommand {
    pub variant: chronicle_transcription::ModelVariant,
    pub reply: std::sync::mpsc::SyncSender<bool>,
    /// Cleared by the handler when it stops waiting for the reply.
    ///
    /// A `SyncSender` cannot be probed for a live receiver without consuming
    /// a send, and the verdict is not known until `try_begin` has already
    /// committed state — so liveness needs its own channel. The event loop
    /// reads this **before** committing anything.
    pub still_waiting: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

/// In-process control message: a new excluded list, already validated, plus
/// its reply channel. The reply is whether the list was stored, and the list
/// in effect after the decision.
pub(crate) struct ExclusionCommand {
    pub ids: Vec<String>,
    pub reply: std::sync::mpsc::SyncSender<(bool, Vec<String>)>,
    /// Cleared by the handler when it stops waiting, as for `ModelCommand`.
    pub still_waiting: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

/// Cached storage status snapshot. Written every 30s by the storage
/// refresher task in `run()`, and by `change_retention` when the period
/// changes. Read by `RequestHandler::handle` on every
/// `Status` request — no per-request directory walk.
#[derive(Debug, Clone, Default)]
pub struct StorageStatusSnapshot {
    pub db_size_bytes: u64,
    pub total_disk_usage_bytes: u64,
    pub screenshot_count: u64,
    pub audio_segment_count: u64,
    pub oldest_entry_ms: Option<i64>,
    pub retention: Option<chronicle_ipc::Retention>,
    /// The transcription backlog, read on its own every refresh (CHR-73).
    /// `None` when the last read failed, or before the first refresh.
    pub transcription_backlog: Option<chronicle_storage::PendingAudio>,
}

/// Limiters for the requests a player sends many of (ADR-029). An invalid
/// request counts as a failure of its kind.
struct RequestLogs {
    playback: crate::limited_log::LimitedLog,
    playback_range: crate::limited_log::LimitedLog,
    timeline: crate::limited_log::LimitedLog,
    frames: crate::limited_log::LimitedLog,
    exclusion_wait: crate::limited_log::LimitedLog,
}

impl Default for RequestLogs {
    fn default() -> Self {
        let limit = || crate::limited_log::LimitedLog::new(module_path!());
        Self {
            playback: limit(),
            playback_range: limit(),
            timeline: limit(),
            frames: limit(),
            exclusion_wait: limit(),
        }
    }
}

const MAX_ASSISTANTS: usize = 16;
/// How many days back an assistant with an age limit may read.
const MAX_AGE_DAYS: std::ops::RangeInclusive<u32> = 1..=3_650;

/// The parts the assistant requests use.
pub(crate) struct Assistants {
    registry: Arc<Registry>,
    socket: Arc<tokio::sync::Mutex<AssistSocket>>,
    layer: Arc<Layer>,
    /// One limiter for each failure that the app's list and read-log requests
    /// can repeat without a user action (ADR-029).
    reopen_log: crate::limited_log::LimitedLog,
    load_log: crate::limited_log::LimitedLog,
    read_log_log: crate::limited_log::LimitedLog,
}

/// Runs one async request to its end from the sync `handle`.
fn block_on(work: impl std::future::Future<Output = Response>) -> Response {
    tokio::task::block_in_place(|| tokio::runtime::Handle::current().block_on(work))
}

/// An error reply with a fixed message. No message names an assistant.
fn assistant_error(code: ErrorCode) -> Response {
    let message = match code {
        ErrorCode::NoSource => "an assistant needs screen text, transcripts or both",
        ErrorCode::BadLimits => "max_age_days must be from 1 to 3650, or null",
        ErrorCode::BadName => {
            "a name needs 1 to 64 characters and no control, format, line or paragraph separator characters"
        }
        ErrorCode::NameTaken => "an assistant on the list already has this name",
        ErrorCode::TooManyAssistants => "the list already holds 16 assistants",
        ErrorCode::UnknownAssistant => "no assistant on the list has this id",
        ErrorCode::AssistSocketFailed => {
            "assist.sock did not open, or the daemon is stopping, so nothing was added"
        }
        ErrorCode::AssistantsUnavailable => "the assistant list did not load",
        _ => "the assistant request failed",
    };
    Response::Error {
        ok: false,
        code,
        message: message.to_string(),
    }
}

/// The limits an add or a change sends, checked.
fn checked_limits(wire: AssistantLimitsWire) -> Result<Limits, ErrorCode> {
    if let Some(days) = wire.max_age_days
        && !MAX_AGE_DAYS.contains(&days)
    {
        return Err(ErrorCode::BadLimits);
    }
    if !wire.screen && !wire.audio {
        return Err(ErrorCode::NoSource);
    }
    Ok(Limits {
        max_age_days: wire.max_age_days,
        screen: wire.screen,
        audio: wire.audio,
        allow_locked: wire.allow_locked,
    })
}

/// Lower-cased, upper-cased, then lower-cased again, so "Straße", "STRASSE"
/// and "STRAẞE" match. It is not Unicode normalization.
fn fold_case(name: &str) -> String {
    name.to_lowercase().to_uppercase().to_lowercase()
}

fn wire_limits(limits: Limits) -> AssistantLimitsWire {
    AssistantLimitsWire {
        max_age_days: limits.max_age_days,
        screen: limits.screen,
        audio: limits.audio,
        allow_locked: limits.allow_locked,
    }
}

/// The reply for a save that didn't happen, or `None` when it did.
#[allow(
    clippy::disallowed_macros,
    reason = "one line per failed save of a user assistant command"
)]
fn unsaved(saved: chronicle_storage::Result<bool>, id: i64, what: &str) -> Option<Response> {
    match saved {
        Ok(true) => None,
        Ok(false) => Some(assistant_error(ErrorCode::UnknownAssistant)),
        Err(e) => {
            let why = e.for_log();
            log::warn!("assistant {id} was not {what}: {why}");
            Some(assistant_error(ErrorCode::InvalidRequest))
        }
    }
}

/// Changes the map row of assistant `id`. Call it after the save.
fn publish_row(
    registry: &Registry,
    held: &tokio::sync::MutexGuard<'_, ()>,
    id: i64,
    change: impl FnOnce(&mut AssistantRow),
) {
    registry.publish(held, |map| {
        if let Some(entry) = map.values_mut().find(|e| e.row.id == id) {
            change(&mut entry.row);
        }
    });
}

/// Log the recovery line a failed reopen owes, once the socket is open.
fn note_open(a: &Assistants, socket: &AssistSocket) {
    if socket.is_open() {
        a.reopen_log
            .recovered(format_args!("assist.sock opened on a later try"));
    }
}

/// Whether `assist.sock` is open, after one more try to open it when the list
/// isn't empty and the socket isn't open. It holds the write lock for the try.
async fn reopen_socket(a: &Assistants) -> bool {
    let held = a.registry.write().await;
    let mut socket = a.socket.lock().await;
    if a.registry.list_len() > 0
        && !socket.is_open()
        && let Err(e) = socket.sync().await
    {
        let (step, why) = crate::assist::socket::failed_step(&e);
        a.reopen_log.failed(
            log::Level::Warn,
            format_args!("assist.sock did not open on a later try ({step} failed): {why}"),
        );
    }
    note_open(a, &socket);
    let open = socket.is_open();
    drop(socket);
    drop(held);
    open
}

fn read_entry(e: chronicle_storage::assistants::ReadLogEntry) -> chronicle_ipc::AssistantReadEntry {
    chronicle_ipc::AssistantReadEntry {
        id: e.id,
        assistant_id: e.assistant_id,
        at_ms: e.at_ms,
        tool: e.tool,
        query: e.query.map(chronicle_ipc::ReadQuery::new),
        result_count: e.result_count,
        from_ms: e.from_ms,
        to_ms: e.to_ms,
        tokens: e.tokens,
    }
}

/// Daemon-side request handler.
pub struct DaemonHandler {
    started_at: Instant,
    counters: Arc<PipelineCounters>,
    /// The capture engine's status probe, or `None` while no capture runtime
    /// exists. `CaptureSupervisor` installs and clears it.
    capture_probe: Arc<Mutex<Option<EngineStatusProbe>>>,
    /// Cached storage status, refreshed every 30s. Read on every `Status`
    /// request — no per-IPC directory walk.
    storage_status: Arc<ArcSwap<StorageStatusSnapshot>>,
    /// Concrete storage handle for direct calls, such as search.
    storage: Arc<chronicle_storage::Storage>,
    /// Control channel to the `run()` event loop for mic toggles.
    mic_tx: mpsc::Sender<MicCommand>,
    /// Latest microphone state, published by the event loop, read by `Status`.
    mic_state: Arc<AtomicU8>,
    /// Set true once the event loop is draining `mic_tx`. Until then a mic
    /// toggle has no consumer, so the handler rejects it instead of blocking
    /// the caller for the full reply timeout.
    mic_ready: Arc<AtomicBool>,
    /// A toggle can wait behind a slow pause or resume, so a timeout replies
    /// `pending` rather than a failure.
    mic_reply_timeout: Duration,
    /// Control channel to the `run()` event loop for capture pause/resume.
    capture_tx: mpsc::Sender<CaptureCommand>,
    /// Latest capture-paused state. The pause and resume fallback replies read
    /// it, and `Status` reads it only when no phase mirror is wired.
    capture_paused: Arc<AtomicBool>,
    /// The permission reads `Status` reports (design §3 Step 3).
    permissions: Arc<ArcSwap<chronicle_ipc::PermissionsStats>>,
    capture_phase: Arc<AtomicU8>,
    /// The backfill loop's phase, for `Status` (CHR-73).
    backfill_status: Arc<crate::pipeline::backfill::BackfillStatus>,
    /// Gate that opens once the main loop starts draining `capture_tx` — and
    /// `model_tx`, which deliberately shares this flag rather than carrying a
    /// third always-equal one. The event loop opens every gate at the same
    /// point, so a separate `model_ready` could only ever disagree by
    /// accident. See the gate-opening block at the start of the event loop in
    /// `main.rs`.
    capture_ready: Arc<AtomicBool>,
    capture_reply_timeout: Duration,
    /// Transcription status cell (CHR-71): boot/provisioner write it, the
    /// `Status` arm reads it.
    transcription_status: Arc<TranscriptionStatusCell>,
    /// Control channel to the `run()` event loop for model switches.
    model_tx: mpsc::Sender<ModelCommand>,
    /// Backstop for a wedged daemon — `try_begin` is a CAS plus one ArcSwap
    /// store, so a real accept/reject replies in microseconds.
    model_reply_timeout: Duration,
    /// Exclusion refreshes, requested on every accepted IPC connection, and by
    /// a search, screen timeline request or playback prepare while ChronicleUI
    /// is not known to be excluded.
    exclusion_refresh: Arc<ExclusionRefresh>,
    /// The capture exclusion state, read for the list and the hold.
    exclusion: Arc<chronicle_capture::exclusion::ExclusionState>,
    /// The event loop's channel for list changes. `None` until
    /// `with_exclusion` runs, and every change is refused.
    exclusion_tx: Option<mpsc::Sender<ExclusionCommand>>,
    request_logs: RequestLogs,
    /// Held while the retention setting changes and `storage_status` follows.
    retention_lock: Arc<tokio::sync::Mutex<()>>,
    /// `None` until `with_assistants` runs.
    assistants: Option<Assistants>,
}

fn decode_for_playback(path: &std::path::Path) -> Result<Vec<f32>, String> {
    chronicle_transcription::decode_opus_mono(path, 48_000).map_err(|e| e.to_string())
}

/// The one reply for any failed playback prepare. It names no path; the cause
/// goes to the log.
fn playback_failed() -> Response {
    Response::Error {
        ok: false,
        code: chronicle_ipc::ErrorCode::InvalidRequest,
        message: "audio could not be prepared".into(),
    }
}

/// Storage's range result as a wire reply (ADR-018: no third shared type).
fn range_reply(p: chronicle_storage::PreparedRange) -> Response {
    use chronicle_storage::playback_timeline::StopKind;
    Response::PreparePlaybackRange {
        ok: true,
        range: p.range.map(|r| chronicle_ipc::PlaybackRange {
            path: r.path.to_string_lossy().into_owned(),
            from_ms: r.from_ms,
            to_ms: r.to_ms,
            segments: r
                .segments
                .iter()
                .map(|s| chronicle_ipc::PlaybackSegment {
                    id: s.id,
                    start_ms: s.start,
                    end_ms: s.end,
                    source: s.source.as_column().into(),
                })
                .collect(),
        }),
        run: p.run.map(|r| chronicle_ipc::PlaybackRun {
            start_ms: r.start,
            end_ms: r.end,
        }),
        stop: p.stop.map(|s| chronicle_ipc::PlaybackStop {
            kind: match s.kind {
                StopKind::Gap => chronicle_ipc::PlaybackStopKind::Gap,
                StopKind::Silence => chronicle_ipc::PlaybackStopKind::Silence,
                StopKind::End => chronicle_ipc::PlaybackStopKind::End,
            },
            resume_at_ms: s.resume_at,
            resume_found: s.resume_found,
        }),
    }
}

/// The time between two pictures, which decides how long a crash's last one
/// stands.
pub(crate) const CAPTURE_INTERVAL_MS: i64 =
    (chronicle_capture::DEFAULT_FRAME_INTERVAL_SECS * 1_000.0) as i64;

/// Longest reply to a screen request, in bytes of JSON. ChronicleUI ends the
/// connection on a line longer than its `maxResponseSize`, so that has to
/// stay larger than this.
const MAX_SCREEN_REPLY: usize = 512 * 1024;
/// Room for a frames reply around its list.
const FRAMES_ENVELOPE: usize = 128;
/// Longest app name or window title in a frame. The stored ones have no limit,
/// and one frame must always fit.
const MAX_TITLE_CHARS: usize = 1_000;

fn json_len(json: serde_json::Result<Vec<u8>>) -> usize {
    json.map_or(usize::MAX, |bytes| bytes.len())
}

fn screen_range_ok(from_ms: i64, to_ms: i64) -> bool {
    CLOCK_MS.contains(&from_ms)
        && CLOCK_MS.contains(&to_ms)
        && from_ms < to_ms
        && to_ms - from_ms <= chronicle_storage::screen_timeline::MAX_RANGE_MS
}

/// The one reply for any failed screen request. The cause goes to the log.
fn screen_failed() -> Response {
    Response::Error {
        ok: false,
        code: chronicle_ipc::ErrorCode::InvalidRequest,
        message: "the screen timeline could not be read".into(),
    }
}

fn wire_reason(
    reason: chronicle_storage::screen_timeline::BreakReason,
) -> chronicle_ipc::BreakReason {
    use chronicle_ipc::BreakReason as W;
    use chronicle_storage::screen_timeline::{BreakReason, EndReason};
    match reason {
        BreakReason::NotRecorded => W::DisplayNotRecorded,
        BreakReason::Ended(end) => match end {
            EndReason::Paused => W::Paused,
            EndReason::Asleep => W::Asleep,
            EndReason::Locked => W::Locked,
            EndReason::Permission => W::Permission,
            EndReason::Fault => W::Fault,
            EndReason::Quit => W::Quit,
            EndReason::ClockChanged => W::ClockChanged,
            EndReason::ExcludedApp => W::ExcludedApp,
        },
    }
}

/// Storage's timeline as a wire reply (ADR-018: no third shared type).
fn timeline_reply(t: chronicle_storage::ScreenTimeline, more: bool) -> Response {
    let ranges = |v: Vec<(i64, i64)>| {
        v.into_iter()
            .map(|(from_ms, to_ms)| chronicle_ipc::TimeRange { from_ms, to_ms })
            .collect()
    };
    Response::GetScreenTimeline {
        ok: true,
        timeline: chronicle_ipc::ScreenTimeline {
            complete_to_ms: t.complete_to,
            more,
            displays: t
                .displays
                .into_iter()
                .map(|d| chronicle_ipc::DisplayTimeline {
                    display_id: d.display_id,
                    recorded: ranges(d.recorded),
                    breaks: d
                        .breaks
                        .into_iter()
                        .map(|b| chronicle_ipc::RecordingBreak {
                            start_ms: b.start,
                            end_ms: b.end,
                            reasons: b
                                .parts
                                .into_iter()
                                .map(|p| chronicle_ipc::BreakPart {
                                    from_ms: p.from,
                                    to_ms: p.to,
                                    reason: p.reason.map(wire_reason),
                                })
                                .collect(),
                        })
                        .collect(),
                    newest_picture_ms: d.newest_picture,
                })
                .collect(),
            runs: ranges(t.runs.runs),
            previous_run_end_ms: t.runs.previous_end,
            next_run_start_ms: t.runs.next_start,
            oldest_ms: t.oldest,
            newest_ms: t.newest,
        },
    }
}

/// Storage's frames as a wire reply, cut where the next one would pass
/// `MAX_SCREEN_REPLY`.
fn frames_reply(found: chronicle_storage::Frames) -> Response {
    let short = |s: Option<String>| s.map(|s| s.chars().take(MAX_TITLE_CHARS).collect());
    let mut frames: Vec<chronicle_ipc::Frame> = Vec::with_capacity(found.frames.len());
    let mut complete_to_ms = found.complete_to;
    let mut more = found.more;
    let mut size = FRAMES_ENVELOPE;
    for f in found.frames {
        let frame = chronicle_ipc::Frame {
            path: f.path,
            media_offset_ms: 0,
            shown_from_ms: f.shown_from,
            shown_to_ms: f.shown_to,
            captured_at_ms: f.captured_at,
            screenshot_id: f.screenshot_id,
            app_name: short(f.app_name),
            window_title: short(f.window_title),
        };
        // One more for the comma.
        size += json_len(serde_json::to_vec(&frame)) + 1;
        if size > MAX_SCREEN_REPLY
            && let Some(last) = frames.last()
        {
            complete_to_ms = last.shown_to_ms;
            more = true;
            break;
        }
        frames.push(frame);
    }
    Response::GetFrames {
        ok: true,
        frames,
        complete_to_ms,
        more,
    }
}

impl DaemonHandler {
    /// Asks for an exclusion refresh if capture is up and its filters are not
    /// known to exclude ChronicleUI. Returns the count a waiter needs.
    fn request_refresh_unless_excluded(&self) -> u64 {
        let look_again = self
            .capture_probe
            .lock()
            .unwrap()
            .as_ref()
            .is_some_and(|probe| !probe.ui_exclusion_known());
        if look_again {
            self.exclusion_refresh.request()
        } else {
            self.exclusion_refresh.target()
        }
    }

    /// Waits up to `UI_REFRESH_WAIT` for any requested ChronicleUI exclusion
    /// refresh, so the player stays out of captured pictures and audio. A Play
    /// press or an opening player means the UI is up, so it asks for a refresh
    /// unless the filters already exclude it.
    fn wait_for_ui_exclusion(&self) {
        let target = self.request_refresh_unless_excluded();
        let started = Instant::now();
        let waited = tokio::task::block_in_place(|| {
            tokio::runtime::Handle::current().block_on(tokio::time::timeout(
                UI_REFRESH_WAIT,
                self.exclusion_refresh.wait_for(target),
            ))
        });
        log::debug!(
            "exclusion refresh wait {} ms",
            started.elapsed().as_millis()
        );
        let limit = &self.request_logs.exclusion_wait;
        if waited.is_err() {
            limit.failed(
                log::Level::Warn,
                format_args!("exclusion refresh took over 500 ms; going on anyway"),
            );
        } else {
            limit.recovered(format_args!("exclusion refreshes finish in time again"));
        }
    }

    /// The timeline from `from_ms`, as a reply no longer than
    /// `MAX_SCREEN_REPLY`. Halves the range until it fits. The answer for a
    /// moment doesn't depend on the range, so the parts join up.
    fn fitting_timeline(&self, from_ms: i64, to_ms: i64) -> chronicle_storage::Result<Response> {
        let mut end = to_ms;
        loop {
            let found = tokio::task::block_in_place(|| {
                tokio::runtime::Handle::current().block_on(self.storage.screen_timeline(
                    from_ms,
                    end,
                    CAPTURE_INTERVAL_MS,
                ))
            })?;
            let complete_to = found.complete_to;
            let reply = timeline_reply(found, end < to_ms);
            if end - from_ms <= 1 || json_len(serde_json::to_vec(&reply)) <= MAX_SCREEN_REPLY {
                return Ok(reply);
            }
            // Half of the part that holds data. Half of the asked range could
            // still hold all of it.
            end = from_ms + ((complete_to - from_ms) / 2).max(1);
        }
    }

    /// Test accessor: returns the storage handle so tests can seed data and
    /// then exercise the handler against it.
    #[cfg(test)]
    pub(crate) fn storage_for_test(&self) -> Arc<chronicle_storage::Storage> {
        Arc::clone(&self.storage)
    }

    #[allow(
        clippy::disallowed_macros,
        reason = "at most two lines per user pause or resume"
    )]
    fn send_capture_command(&self, action: CaptureAction) -> Response {
        // Explicit readiness gate — mirrors the mic_ready check in SetMicEnabled.
        if !self.capture_ready.load(Ordering::Acquire) {
            let paused = self.capture_paused.load(Ordering::Acquire);
            return match action {
                CaptureAction::Pause => Response::PauseCapture {
                    ok: false,
                    paused,
                    pending: false,
                },
                CaptureAction::Resume => Response::ResumeCapture {
                    ok: false,
                    paused,
                    pending: false,
                },
            };
        }
        let (reply_tx, reply_rx) = std::sync::mpsc::sync_channel::<bool>(1);
        if self
            .capture_tx
            .try_send(CaptureCommand {
                action,
                reply: reply_tx,
            })
            .is_err()
        {
            let paused = self.capture_paused.load(Ordering::Acquire);
            return match action {
                CaptureAction::Pause => Response::PauseCapture {
                    ok: false,
                    paused,
                    pending: false,
                },
                CaptureAction::Resume => Response::ResumeCapture {
                    ok: false,
                    paused,
                    pending: false,
                },
            };
        }
        // Match recv_timeout explicitly so a timeout or sender-drop produces
        // ok:false (with the last known paused state) rather than misleading
        // the UI with ok:true. Only a timeout is pending: the loop has the
        // command, queued or already running.
        let (ok, paused, pending) =
            match tokio::task::block_in_place(|| reply_rx.recv_timeout(self.capture_reply_timeout))
            {
                Ok(p) => (true, p, false),
                Err(RecvTimeoutError::Timeout) => {
                    log::warn!("capture {action:?} reply timed out; outcome unconfirmed");
                    (false, self.capture_paused.load(Ordering::Acquire), true)
                }
                Err(e @ RecvTimeoutError::Disconnected) => {
                    log::warn!("capture command reply failed: {e}");
                    (false, self.capture_paused.load(Ordering::Acquire), false)
                }
            };
        log::info!("capture {action:?} -> ok={ok} paused={paused} pending={pending}");
        match action {
            CaptureAction::Pause => Response::PauseCapture {
                ok,
                paused,
                pending,
            },
            CaptureAction::Resume => Response::ResumeCapture {
                ok,
                paused,
                pending,
            },
        }
    }

    /// Accept or reject a model switch. Never waits for the download or the
    /// load (AD-9) — the reply says only whether the provisioner took the
    /// job, and progress is observed through `Status`.
    ///
    /// `status` is re-read from the cell AFTER the reply arrives, never
    /// echoed from the request: the event loop commits the entering state
    /// inside `try_begin` before it answers, so this read cannot return the
    /// stale pre-request state (design §2.2).
    ///
    /// It is NOT a promise of `Downloading`/`Loading` specifically. On the
    /// accept path the spawned provision is already running and may have
    /// reached `Verifying`, `Ready` or `Error` before this read — a disk
    /// precheck failure gets there almost immediately. The wire contract is
    /// the honest one: whatever the state is after the decision.
    #[allow(
        clippy::disallowed_macros,
        reason = "at most two lines per user model command"
    )]
    fn set_whisper_model(&self, variant: &str) -> Response {
        let stats = || self.transcription_status.stats(self.storage.base_dir());

        // The allow-list is the path-traversal guard, and this is the only
        // place the wire string can cross it.
        let Some(variant) = chronicle_transcription::parse_variant(variant) else {
            log::warn!("rejected SetWhisperModel: unknown variant");
            return Response::SetWhisperModel {
                ok: false,
                status: stats(),
            };
        };
        // Same reasoning as the mic gate: before the event loop starts there
        // is no consumer, so reject now rather than blocking the caller for
        // the full reply timeout.
        if !self.capture_ready.load(Ordering::Acquire) {
            return Response::SetWhisperModel {
                ok: false,
                status: stats(),
            };
        }
        let (reply_tx, reply_rx) = std::sync::mpsc::sync_channel::<bool>(1);
        let still_waiting = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true));
        if self
            .model_tx
            .try_send(ModelCommand {
                variant,
                reply: reply_tx,
                still_waiting: std::sync::Arc::clone(&still_waiting),
            })
            .is_err()
        {
            return Response::SetWhisperModel {
                ok: false,
                status: stats(),
            };
        }
        // handle() is sync but runs inside the async IPC server;
        // block_in_place keeps the runtime healthy. The 20s timeout is a
        // wedged-daemon backstop — try_begin is a CAS plus one ArcSwap store,
        // so a real accept/reject replies in microseconds.
        let ok =
            match tokio::task::block_in_place(|| reply_rx.recv_timeout(self.model_reply_timeout)) {
                Ok(accepted) => accepted,
                Err(e) => {
                    // Withdraw the request before answering. The command is
                    // still sitting in the channel, and without this the loop
                    // would pick it up whenever it frees up and start a
                    // download the reply below is about to call rejected.
                    still_waiting.store(false, std::sync::atomic::Ordering::Release);
                    log::warn!("model command reply failed: {e} — request withdrawn");
                    false
                }
            };
        log::info!("set whisper model {variant} -> ok={ok}");
        Response::SetWhisperModel {
            ok,
            status: stats(),
        }
    }

    /// The exclusion hold for Status. Left out while capture is held, since
    /// that hold is the one in effect.
    fn exclusion_hold(&self, phase: CapturePhase) -> Option<chronicle_ipc::ExclusionHold> {
        use chronicle_capture::exclusion::HoldKind as K;
        use chronicle_ipc::ExclusionHoldKind as W;
        if phase == CapturePhase::Held {
            return None;
        }
        let hold = self.exclusion.hold()?;
        Some(chronicle_ipc::ExclusionHold {
            kind: match hold.kind {
                K::Launching => W::Launching,
                K::NotListed => W::NotListed,
                K::FilterFailed => W::FilterFailed,
                K::CheckSlow => W::CheckSlow,
                K::LookupFailed => W::LookupFailed,
                K::SettingsUnreadable => W::SettingsUnreadable,
            },
            bundle_id: hold.bundle_id,
            since_ms: hold.since_ms,
        })
    }

    /// Validate the whole list, then hand it to the event loop, which writes
    /// it, swaps it in and refreshes the filters. Any invalid id, ChronicleUI's
    /// id, or more than `MAX_EXCLUDED_APPS` ids refuses the request before
    /// anything is sent.
    fn set_excluded_apps(&self, bundle_ids: Vec<String>) -> Response {
        let refuse = |message: &str| Response::Error {
            ok: false,
            code: ErrorCode::InvalidRequest,
            message: message.to_string(),
        };
        if bundle_ids.len() > crate::settings::MAX_EXCLUDED_APPS {
            return refuse("too many excluded apps");
        }
        if !bundle_ids
            .iter()
            .all(|id| crate::settings::validate_bundle_id(id))
        {
            return refuse("an excluded app id is not valid");
        }
        let current = || Response::SetExcludedApps {
            ok: false,
            bundle_ids: self.exclusion.excluded(),
        };
        let Some(tx) = self.exclusion_tx.as_ref() else {
            return current();
        };
        if !self.capture_ready.load(Ordering::Acquire) {
            return current();
        }
        let (reply_tx, reply_rx) = std::sync::mpsc::sync_channel(1);
        let still_waiting = Arc::new(AtomicBool::new(true));
        if tx
            .try_send(ExclusionCommand {
                ids: bundle_ids,
                reply: reply_tx,
                still_waiting: Arc::clone(&still_waiting),
            })
            .is_err()
        {
            return current();
        }
        match tokio::task::block_in_place(|| reply_rx.recv_timeout(self.model_reply_timeout)) {
            Ok((ok, bundle_ids)) => Response::SetExcludedApps { ok, bundle_ids },
            Err(_) => {
                still_waiting.store(false, Ordering::Release);
                current()
            }
        }
    }

    /// Show `retention` in Status. Call it with `retention_lock` held, or a
    /// refresh could store an older period after it.
    fn publish_retention(&self, retention: chronicle_ipc::Retention) {
        let mut snapshot = (**self.storage_status.load()).clone();
        snapshot.retention = Some(retention);
        self.storage_status.store(Arc::new(snapshot));
    }

    /// Store a retention period, or ask first when it is shorter. The lock
    /// covers only database work and the snapshot.
    #[allow(
        clippy::disallowed_macros,
        reason = "one line per user retention command"
    )]
    async fn change_retention(&self, days: i64, confirmed: bool) -> Response {
        use chronicle_storage::RetentionChange;

        let _held = self.retention_lock.lock().await;
        match self.storage.set_retention(days, confirmed).await {
            Ok(RetentionChange::Stored(retention)) => {
                self.publish_retention(retention);
                log::info!("retention set to {retention:?}");
                Response::SetRetention {
                    ok: true,
                    retention: Some(retention),
                    needs_confirmation: None,
                }
            }
            Ok(RetentionChange::NeedsConfirmation {
                stored,
                screenshots,
                audio_segments,
                cutoff_ms,
            }) => {
                self.publish_retention(stored);
                log::info!(
                    "retention of {days} days needs confirmation: {screenshots} screenshots \
                     and {audio_segments} audio segments are older"
                );
                Response::SetRetention {
                    ok: false,
                    retention: Some(stored),
                    needs_confirmation: Some(chronicle_ipc::RetentionLoss {
                        screenshots,
                        audio_segments,
                        cutoff_ms,
                    }),
                }
            }
            Err(e) => {
                log::warn!("retention of {days} days was not stored: {e}");
                let retention = self.storage.retention().await.ok();
                if let Some(retention) = retention {
                    self.publish_retention(retention);
                }
                Response::SetRetention {
                    ok: false,
                    retention,
                    needs_confirmation: None,
                }
            }
        }
    }

    /// The assistant parts, while the list is loaded. Per design section 1.3,
    /// every assistant request gets an error while it isn't.
    fn loaded_assistants(&self) -> Result<&Assistants, ErrorCode> {
        let Some(a) = self.assistants.as_ref() else {
            return Err(ErrorCode::InvalidRequest);
        };
        // `loaded` only turns true, and only under the write lock, so a
        // request that passes here finds the list loaded once it takes the lock.
        if !a.registry.is_loaded() {
            return Err(ErrorCode::AssistantsUnavailable);
        }
        Ok(a)
    }

    /// Per design section 2.2: save, publish, release, answer. The first add
    /// opens the socket before it saves. So a socket that can't open leaves
    /// nothing stored, and no stored assistant is left without its token.
    #[allow(
        clippy::disallowed_macros,
        reason = "at most two lines per user assistant add"
    )]
    async fn add_assistant(&self, name: AssistantName, limits: AssistantLimitsWire) -> Response {
        let a = match self.loaded_assistants() {
            Ok(a) => a,
            Err(code) => return assistant_error(code),
        };
        let Ok(name) = Name::parse(name.as_str()) else {
            return assistant_error(ErrorCode::BadName);
        };
        let limits = match checked_limits(limits) {
            Ok(limits) => limits,
            Err(code) => return assistant_error(code),
        };
        let held = a.registry.write().await;
        let folded = fold_case(name.as_str());
        if a.registry
            .listed()
            .iter()
            .any(|e| fold_case(&e.row.name) == folded)
        {
            return assistant_error(ErrorCode::NameTaken);
        }
        let on_list = a.registry.list_len();
        if on_list >= MAX_ASSISTANTS {
            return assistant_error(ErrorCode::TooManyAssistants);
        }
        let first = on_list == 0;
        {
            let mut socket = a.socket.lock().await;
            // A cancel that lands after this check can still let the add be
            // saved and answered ok. The user can remove it later.
            if socket.stopping() {
                log::info!("the daemon is stopping, so no assistant is added");
                return assistant_error(ErrorCode::AssistSocketFailed);
            }
            if first && let Err(e) = socket.open().await {
                let (step, why) = crate::assist::socket::failed_step(&e);
                log::warn!(
                    "assist.sock did not open ({step} failed), so no assistant is added: {why}"
                );
                return assistant_error(ErrorCode::AssistSocketFailed);
            }
        }
        let token = Token::generate();
        let hash = token.hash();
        let now = a.registry.clock().now_ms();
        let storage = a.registry.storage();
        let id = match storage
            .insert_assistant(
                name.as_str(),
                hash.0,
                now,
                limits.max_age_days,
                limits.screen,
                limits.audio,
                limits.allow_locked,
            )
            .await
        {
            Ok(id) => id,
            Err(e) => {
                let why = e.for_log();
                log::warn!("an assistant was not added: {why}");
                if first {
                    a.socket.lock().await.shutdown().await;
                }
                return assistant_error(ErrorCode::InvalidRequest);
            }
        };
        let row = AssistantRow {
            id,
            name: name.as_str().to_owned(),
            token_hash: hash.0,
            added_at_ms: now,
            renewed_at_ms: None,
            last_used_at_ms: None,
            removed_at_ms: None,
            max_age_days: limits.max_age_days,
            screen: limits.screen,
            audio: limits.audio,
            allow_locked: limits.allow_locked,
        };
        let day_start_ms = a.registry.clock().day_start_ms(now);
        a.registry.publish(&held, |map| {
            map.insert(
                hash,
                Entry {
                    row,
                    day_start_ms,
                    tokens_today: 0,
                },
            );
        });
        let mut socket = a.socket.lock().await;
        if !first && let Err(e) = socket.sync().await {
            a.reopen_log.count();
            let (step, why) = crate::assist::socket::failed_step(&e);
            log::warn!(
                "assist.sock did not open after assistant {id} was added ({step} failed): {why}"
            );
        }
        note_open(a, &socket);
        let socket_path_too_long = socket.path_too_long();
        drop(socket);
        drop(held);
        log::info!("assistant {id} added");
        Response::AssistantAdded {
            ok: true,
            id,
            token: AssistantToken::new(token.as_str()),
            socket_path_too_long,
        }
    }

    /// Per design section 2.4, a change never renews.
    #[allow(
        clippy::disallowed_macros,
        reason = "one line per user assistant change"
    )]
    async fn change_assistant(&self, id: i64, limits: AssistantLimitsWire) -> Response {
        let a = match self.loaded_assistants() {
            Ok(a) => a,
            Err(code) => return assistant_error(code),
        };
        let limits = match checked_limits(limits) {
            Ok(limits) => limits,
            Err(code) => return assistant_error(code),
        };
        let held = a.registry.write().await;
        if !a.registry.by_id(id).is_some_and(|e| e.on_list()) {
            return assistant_error(ErrorCode::UnknownAssistant);
        }
        let Limits {
            max_age_days,
            screen,
            audio,
            allow_locked,
        } = limits;
        let storage = a.registry.storage();
        let saved = storage
            .set_assistant_limits(id, max_age_days, screen, audio, allow_locked)
            .await;
        if let Some(reply) = unsaved(saved, id, "changed") {
            return reply;
        }
        publish_row(&a.registry, &held, id, |row| {
            row.max_age_days = max_age_days;
            row.screen = screen;
            row.audio = audio;
            row.allow_locked = allow_locked;
        });
        drop(held);
        log::info!("assistant {id} limits changed");
        Response::AssistantLimitsStored {
            ok: true,
            limits: wire_limits(limits),
        }
    }

    #[allow(
        clippy::disallowed_macros,
        reason = "one line per user assistant renewal"
    )]
    async fn renew_assistant(&self, id: i64) -> Response {
        let a = match self.loaded_assistants() {
            Ok(a) => a,
            Err(code) => return assistant_error(code),
        };
        let held = a.registry.write().await;
        if !a.registry.by_id(id).is_some_and(|e| e.on_list()) {
            return assistant_error(ErrorCode::UnknownAssistant);
        }
        let now = a.registry.clock().now_ms();
        let saved = a.registry.storage().renew_assistant(id, now).await;
        if let Some(reply) = unsaved(saved, id, "renewed") {
            return reply;
        }
        publish_row(&a.registry, &held, id, |row| row.renewed_at_ms = Some(now));
        let expires_at_ms = a.registry.by_id(id).map(|e| e.expires_at_ms());
        drop(held);
        let Some(expires_at_ms) = expires_at_ms else {
            return assistant_error(ErrorCode::UnknownAssistant);
        };
        log::info!("assistant {id} renewed");
        Response::AssistantRenewed {
            ok: true,
            expires_at_ms,
        }
    }

    /// The map keeps a removed assistant, so its token gets `removed`.
    #[allow(
        clippy::disallowed_macros,
        reason = "at most two lines per user assistant removal"
    )]
    async fn remove_assistant(&self, id: i64) -> Response {
        let a = match self.loaded_assistants() {
            Ok(a) => a,
            Err(code) => return assistant_error(code),
        };
        let held = a.registry.write().await;
        if !a.registry.by_id(id).is_some_and(|e| e.on_list()) {
            return assistant_error(ErrorCode::UnknownAssistant);
        }
        let now = a.registry.clock().now_ms();
        let saved = a.registry.storage().remove_assistant(id, now).await;
        if let Some(reply) = unsaved(saved, id, "removed") {
            return reply;
        }
        publish_row(&a.registry, &held, id, |row| row.removed_at_ms = Some(now));
        let mut socket = a.socket.lock().await;
        socket.close_assistant(id);
        let synced = socket.sync().await;
        note_open(a, &socket);
        drop(socket);
        if let Err(e) = synced {
            a.reopen_log.count();
            let (step, why) = crate::assist::socket::failed_step(&e);
            log::warn!(
                "assist.sock did not open after assistant {id} was removed ({step} failed): {why}"
            );
        }
        drop(held);
        log::info!("assistant {id} removed");
        Response::AssistantRemoved { ok: true }
    }

    /// Every assistant on the list, expired ones included. No token. Per
    /// design section 1.3, it first loads a list that failed to load, then
    /// tries to open a socket that should be open.
    async fn list_assistants(&self) -> Response {
        let Some(a) = self.assistants.as_ref() else {
            return assistant_error(ErrorCode::InvalidRequest);
        };
        let held = a.registry.write().await;
        if let Err(e) = a.registry.load_again(&held).await {
            let why = e.for_log();
            a.load_log.failed(
                log::Level::Warn,
                format_args!("the assistant list did not load on a later try: {why}"),
            );
            return assistant_error(ErrorCode::AssistantsUnavailable);
        }
        a.load_log
            .recovered(format_args!("the assistant list loaded on a later try"));
        drop(held);
        let socket_open = reopen_socket(a).await;
        let socket_path_too_long = a.socket.lock().await.path_too_long();
        let now = a.registry.clock().now_ms();
        let assistants = a
            .registry
            .listed()
            .into_iter()
            .map(|e| {
                let expires_at_ms = e.expires_at_ms();
                let expired = e.is_expired(now);
                chronicle_ipc::AssistantInfo {
                    id: e.row.id,
                    limits: wire_limits(Limits::of(&e.row)),
                    name: AssistantName::new(e.row.name),
                    added_at_ms: e.row.added_at_ms,
                    last_used_at_ms: e.row.last_used_at_ms,
                    expires_at_ms,
                    expired,
                }
            })
            .collect();
        Response::AssistantList {
            ok: true,
            assistants,
            socket_open: Some(socket_open),
            socket_path_too_long,
        }
    }

    /// Storage clamps the page to 200 entries.
    async fn read_log(
        &self,
        id: Option<i64>,
        before: Option<chronicle_ipc::ReadCursor>,
        limit: u32,
    ) -> Response {
        let a = match self.loaded_assistants() {
            Ok(a) => a,
            Err(code) => return assistant_error(code),
        };
        let before = before.map(|c| (c.at_ms, c.id));
        match a.registry.storage().read_log_page(id, before, limit).await {
            Ok(entries) => {
                a.read_log_log
                    .recovered(format_args!("the read log was read again"));
                Response::AssistantReads {
                    ok: true,
                    entries: entries.into_iter().map(read_entry).collect(),
                }
            }
            Err(e) => {
                let why = e.for_log();
                a.read_log_log.failed(
                    log::Level::Warn,
                    format_args!("the read log was not read: {why}"),
                );
                assistant_error(ErrorCode::InvalidRequest)
            }
        }
    }

    /// The layer's last reader, named from the map as it is now. None until a
    /// read takes the slot, and again once that assistant is pruned.
    fn assistant_reading(&self) -> Option<chronicle_ipc::AssistantReading> {
        let a = self.assistants.as_ref()?;
        let reader = a.layer.last_reader()?;
        let entry = a.registry.by_id(reader.id)?;
        Some(chronicle_ipc::AssistantReading {
            id: reader.id,
            name: AssistantName::new(entry.row.name),
            last_read_at_ms: reader.ended_at_ms,
            reading: reader.reading,
        })
    }

    #[allow(clippy::too_many_arguments)]
    pub fn new(
        counters: Arc<PipelineCounters>,
        capture_probe: Arc<Mutex<Option<EngineStatusProbe>>>,
        storage_status: Arc<ArcSwap<StorageStatusSnapshot>>,
        storage: Arc<chronicle_storage::Storage>,
        mic_tx: mpsc::Sender<MicCommand>,
        mic_state: Arc<AtomicU8>,
        mic_ready: Arc<AtomicBool>,
        capture_tx: mpsc::Sender<CaptureCommand>,
        capture_paused: Arc<AtomicBool>,
        capture_ready: Arc<AtomicBool>,
        transcription_status: Arc<TranscriptionStatusCell>,
        model_tx: mpsc::Sender<ModelCommand>,
    ) -> Self {
        Self {
            started_at: Instant::now(),
            counters,
            capture_probe,
            storage_status,
            storage,
            mic_tx,
            mic_state,
            mic_ready,
            mic_reply_timeout: Duration::from_secs(20),
            capture_tx,
            capture_paused,
            permissions: Arc::new(ArcSwap::from_pointee(
                chronicle_ipc::PermissionsStats::default(),
            )),
            capture_phase: Arc::new(AtomicU8::new(CapturePhase::Unset as u8)),
            backfill_status: Arc::default(),
            capture_ready,
            capture_reply_timeout: Duration::from_secs(20),
            transcription_status,
            model_tx,
            model_reply_timeout: Duration::from_secs(20),
            exclusion_refresh: ExclusionRefresh::new(),
            exclusion: Arc::new(chronicle_capture::exclusion::ExclusionState::new(Arc::new(
                chronicle_capture::windows::MacWindows,
            ))),
            exclusion_tx: None,
            request_logs: RequestLogs::default(),
            retention_lock: Arc::new(tokio::sync::Mutex::new(())),
            assistants: None,
        }
    }

    /// Share the storage refresher's lock instead of the handler's own.
    pub(crate) fn with_retention_lock(mut self, lock: Arc<tokio::sync::Mutex<()>>) -> Self {
        self.retention_lock = lock;
        self
    }

    /// Share the main loop's exclusion refresh counter instead of the
    /// handler's own.
    pub(crate) fn with_exclusion_refresh(
        mut self,
        exclusion_refresh: Arc<ExclusionRefresh>,
    ) -> Self {
        self.exclusion_refresh = exclusion_refresh;
        self
    }

    /// Share capture's exclusion state, and send list changes to the event
    /// loop on `tx`.
    pub(crate) fn with_exclusion(
        mut self,
        exclusion: Arc<chronicle_capture::exclusion::ExclusionState>,
        tx: mpsc::Sender<ExclusionCommand>,
    ) -> Self {
        self.exclusion = exclusion;
        self.exclusion_tx = Some(tx);
        self
    }

    /// Read `Status` permissions from a shared snapshot instead of the
    /// handler's own default.
    pub fn with_permissions(
        mut self,
        permissions: Arc<ArcSwap<chronicle_ipc::PermissionsStats>>,
    ) -> Self {
        self.permissions = permissions;
        self
    }

    pub fn with_capture_phase(mut self, phase: Arc<AtomicU8>) -> Self {
        self.capture_phase = phase;
        self
    }

    /// Read the backfill's phase from the loop's shared status instead of the
    /// handler's own.
    pub fn with_backfill_status(
        mut self,
        status: Arc<crate::pipeline::backfill::BackfillStatus>,
    ) -> Self {
        self.backfill_status = status;
        self
    }

    /// Serve the assistant requests from these parts.
    pub(crate) fn with_assistants(
        mut self,
        registry: Arc<Registry>,
        socket: Arc<tokio::sync::Mutex<AssistSocket>>,
        layer: Arc<Layer>,
    ) -> Self {
        let limit = || crate::limited_log::LimitedLog::new(module_path!());
        self.assistants = Some(Assistants {
            registry,
            socket,
            layer,
            reopen_log: limit(),
            load_log: limit(),
            read_log_log: limit(),
        });
        self
    }
}

/// The supervisor's phase wins. `Live`, and `Unset` before the first publish,
/// read the engine.
fn engine_state_str(phase: CapturePhase, state: Option<EngineState>) -> &'static str {
    match phase {
        CapturePhase::Paused => "paused",
        CapturePhase::PermissionDenied => "permission_denied",
        CapturePhase::Held => "held",
        CapturePhase::Suspended => "suspended",
        CapturePhase::Recovering => "recovering",
        CapturePhase::Live | CapturePhase::Unset => match state {
            Some(EngineState::Running) => "running",
            Some(EngineState::Stopping) => "stopping",
            Some(EngineState::Idle) => "idle",
            Some(EngineState::Poisoned) => "poisoned",
            Some(EngineState::Failed) => "failed",
            None => "unknown",
        },
    }
}

/// The one mapping from CHR-95's read to the wire type (design AD9).
pub(crate) fn wire_permission(
    read: crate::permissions::PermissionRead,
) -> chronicle_ipc::PermissionState {
    use crate::permissions::PermissionRead as R;
    use chronicle_ipc::PermissionState as S;
    match read {
        R::Authorized => S::Authorized,
        R::Denied => S::Denied,
        R::NotDetermined => S::NotDetermined,
        R::Restricted => S::Restricted,
        R::Unavailable => S::Unavailable,
    }
}

impl RequestHandler for DaemonHandler {
    fn on_connect(&self) {
        self.exclusion_refresh.request();
    }

    fn handle(&self, req: Request) -> Response {
        match req {
            Request::Status => {
                let raw_phase = self.capture_phase.load(Ordering::Acquire);
                let phase = CapturePhase::from_u8(raw_phase);
                let c = self.counters.snapshot();
                let engine = self
                    .capture_probe
                    .lock()
                    .unwrap()
                    .as_ref()
                    .map(|probe| probe.snapshot());
                let storage = self.storage_status.load();
                // `paused` comes from the phase load. The supervisor stores the
                // pause flag and the phase one after the other, and two loads
                // could straddle them. `Unset` means no phase mirror is wired.
                let paused = match phase {
                    CapturePhase::Paused => true,
                    CapturePhase::Unset => self.capture_paused.load(Ordering::Acquire),
                    _ => false,
                };
                Response::Status {
                    ok: true,
                    data: StatusData {
                        uptime_secs: self.started_at.elapsed().as_secs(),
                        version: env!("CARGO_PKG_VERSION").to_string(),
                        capture: CaptureStats {
                            state: engine_state_str(phase, engine.map(|e| e.state)).to_string(),
                            active_displays: engine.map_or(0, |e| e.active_displays),
                            frames_captured: engine.map_or(0, |e| e.frames_captured),
                            frames_dropped: engine.map_or(0, |e| e.frames_dropped),
                            frames_processed: c.frames_processed,
                            frames_failed: c.frames_failed,
                            paused,
                            held_reason: crate::capture_supervisor::held_reason(raw_phase)
                                .map(|r| r.wire().to_owned()),
                        },
                        ocr: OcrStats {
                            enqueued: c.ocr_enqueued,
                            dropped: c.ocr_dropped,
                        },
                        audio: AudioStats {
                            segments_persisted: c.audio_segments_persisted,
                            transcription_enqueued: c.transcription_enqueued,
                            transcription_dropped: c.transcription_dropped,
                            mic_state: MicState::from_u8(self.mic_state.load(Ordering::Acquire)),
                        },
                        storage: StorageStats {
                            db_size_bytes: storage.db_size_bytes,
                            total_disk_usage_bytes: storage.total_disk_usage_bytes,
                            screenshot_count: storage.screenshot_count,
                            audio_segment_count: storage.audio_segment_count,
                            oldest_entry_ms: storage.oldest_entry_ms,
                            retention: storage.retention,
                            media_served: c.media_served,
                            media_absent: c.media_absent,
                        },
                        transcription: chronicle_ipc::TranscriptionStats {
                            backlog: Some(chronicle_ipc::TranscriptionBacklog {
                                segments: storage.transcription_backlog.map(|b| b.segments),
                                audio_ms: storage.transcription_backlog.map(|b| b.audio_ms),
                                backfill: self.backfill_status.get(),
                            }),
                            speed: Some(self.counters.transcribe_speed.snapshot()),
                            ..self.transcription_status.stats(self.storage.base_dir())
                        },
                        permissions: (**self.permissions.load()).clone(),
                        assistant_reading: self.assistant_reading(),
                        exclusion_hold: self.exclusion_hold(phase),
                    },
                }
            }
            Request::Search {
                query,
                limit,
                offset,
                filter,
            } => {
                let trimmed = query.trim();
                if trimmed.is_empty() {
                    return Response::Search {
                        ok: true,
                        hits: vec![],
                    };
                }
                // A backup for a lookup that missed ChronicleUI, which macOS
                // lists only once it has a window. A search means the popover
                // is open.
                self.request_refresh_unless_excluded();
                // Server-side clamp prevents a buggy or malicious caller from
                // requesting huge result sets.
                let limit = (limit.min(200)) as usize;
                let offset = offset as usize;
                let query = trimmed.to_string();
                // A UI that predates `filter` cannot open an audio hit.
                let filter = filter.unwrap_or(chronicle_ipc::SearchFilter::ScreenOnly);
                let storage = Arc::clone(&self.storage);
                // NFR-5: capture the start time BEFORE the blocking call so the
                // elapsed time we log covers everything the caller waits for.
                //
                // That window widened in CHR-34: it now spans the query, the
                // row->hit mapping, and one `stat` per returned screen hit (up to the
                // 200 clamped above). Measured on a warm local SSD: a full
                // 200-hit page costs 0.2-0.65 ms of stats, against NFR-1's
                // 200 ms p95 budget — well under 1%. A cold cache is slower;
                // 13k paths across many directories measured 268 ms, so treat
                // this as an order of magnitude, not a guarantee. The
                // sampled INFO line below therefore reports end-to-end search
                // latency, which is what a user actually experiences, not the
                // storage query alone.
                let started = Instant::now();
                let counters = Arc::clone(&self.counters);
                let result = tokio::task::block_in_place(|| {
                    tokio::runtime::Handle::current()
                        .block_on(async { storage.search(&query, filter, limit, offset).await })
                        .map(|rows| {
                            let hits: Vec<chronicle_ipc::SearchHit> =
                                rows.into_iter().map(search_hit_from_storage).collect();
                            for h in &hits {
                                if let Some(path) = &h.image_path {
                                    count_media_presence(&counters, path);
                                }
                            }
                            hits
                        })
                });
                match result {
                    Ok(hits) => {
                        let elapsed = started.elapsed();
                        let hit_count = hits.len();
                        // [Security] Log the query LENGTH, not the query content.
                        // The query is whatever the user typed and may contain PII
                        // or other sensitive context they were searching for. The
                        // length is computed inside the log calls (not hoisted) so the
                        // O(n) char count is skipped on the common path — DEBUG off and
                        // no sample this round.
                        log::debug!(
                            "search q_len={} filter={filter:?} limit={limit} offset={offset} -> {hit_count} hits in {elapsed:?}",
                            query.chars().count()
                        );
                        // CHR-62: DEBUG is off by default, so NFR-1 (search p95 <
                        // 200ms) isn't observable in production. Emit a sampled INFO
                        // line (1 in SEARCH_SAMPLE_RATE) — light enough for INFO,
                        // dense enough to compute p95 offline. Same PII-safe fields,
                        // plus an integer `latency_us` (microseconds, not Duration's
                        // unit-variable `{:?}`) so the percentile is trivial to compute
                        // offline; µs avoids truncating sub-millisecond searches to 0.
                        // The counter sits in this Ok arm by design: failed searches
                        // (rare, not meaningfully timeable) are intentionally excluded
                        // from the sample population. `Relaxed` is sufficient — the
                        // counter is a standalone tally with no happens-before tie to
                        // other state, and `fetch_add` is atomic so no count is lost.
                        let n = SEARCH_LOG_COUNT.fetch_add(1, Ordering::Relaxed);
                        if should_sample_search(n) {
                            let latency_us = elapsed.as_micros();
                            #[expect(
                                clippy::disallowed_macros,
                                reason = "sampled, 1 in 20 successful searches"
                            )]
                            {
                                log::info!(
                                    "search latency sample: q_len={} filter={filter:?} hits={hit_count} latency_us={latency_us}",
                                    query.chars().count()
                                );
                            }
                        }
                        Response::Search { ok: true, hits }
                    }
                    Err(e) => Response::Error {
                        ok: false,
                        code: chronicle_ipc::ErrorCode::InvalidRequest,
                        // [Security] Use Display, not Debug, so we don't leak the
                        // wrapping enum variant name or any internal file paths.
                        message: format!("search failed: {e}"),
                    },
                }
            }
            Request::GetAudioSegment { id } => {
                let storage = Arc::clone(&self.storage);
                let result = tokio::task::block_in_place(|| {
                    tokio::runtime::Handle::current()
                        .block_on(async { storage.get_audio_segment_opt(id).await })
                });
                match result {
                    Ok(segment) => Response::GetAudioSegment {
                        ok: true,
                        segment: segment.map(|s| chronicle_ipc::AudioSegmentDetail {
                            id: s.id,
                            start_timestamp_ms: s.start_timestamp,
                            end_timestamp_ms: s.end_timestamp,
                            transcribed: s.whisper_model.is_some() || s.transcript.is_some(),
                            source: s.source,
                            transcript: s.transcript,
                        }),
                    },
                    Err(e) => Response::Error {
                        ok: false,
                        code: chronicle_ipc::ErrorCode::InvalidRequest,
                        // [Security] Use Display, not Debug, so we don't leak
                        // internal enum variant names or file paths.
                        message: format!("get_audio_segment failed: {e}"),
                    },
                }
            }
            Request::PreparePlayback {
                id,
                start_timestamp_ms,
            } => {
                self.wait_for_ui_exclusion();
                let storage = Arc::clone(&self.storage);
                let result = tokio::task::block_in_place(|| {
                    tokio::runtime::Handle::current().block_on(async {
                        storage
                            .prepare_playback(id, start_timestamp_ms, decode_for_playback)
                            .await
                    })
                });
                match result {
                    Ok(playback) => {
                        self.request_logs
                            .playback
                            .recovered(format_args!("prepare_playback works again"));
                        Response::PreparePlayback {
                            ok: true,
                            playback: playback.map(|p| chronicle_ipc::Playback {
                                path: p.path.to_string_lossy().into_owned(),
                                start_offset_ms: 0,
                                duration_ms: p.duration_ms,
                            }),
                        }
                    }
                    Err(e) => {
                        let why = e.for_log();
                        self.request_logs.playback.failed(
                            log::Level::Warn,
                            format_args!(
                                "prepare_playback {id} at {start_timestamp_ms} failed: {why}"
                            ),
                        );
                        playback_failed()
                    }
                }
            }
            Request::PreparePlaybackRange { from_ms } => {
                if !CLOCK_MS.contains(&from_ms) {
                    self.request_logs.playback_range.failed(
                        log::Level::Warn,
                        format_args!("prepare_playback_range {from_ms} is outside the clock"),
                    );
                    return playback_failed();
                }
                self.wait_for_ui_exclusion();
                let storage = Arc::clone(&self.storage);
                let result = tokio::task::block_in_place(|| {
                    tokio::runtime::Handle::current().block_on(async {
                        storage
                            .prepare_playback_range(from_ms, decode_for_playback)
                            .await
                    })
                });
                match result {
                    Ok(p) => {
                        self.request_logs
                            .playback_range
                            .recovered(format_args!("prepare_playback_range works again"));
                        range_reply(p)
                    }
                    Err(e) => {
                        let why = e.for_log();
                        self.request_logs.playback_range.failed(
                            log::Level::Warn,
                            format_args!("prepare_playback_range {from_ms} failed: {why}"),
                        );
                        playback_failed()
                    }
                }
            }
            Request::GetScreenTimeline {
                from_ms,
                to_ms,
                opening,
            } => {
                if !screen_range_ok(from_ms, to_ms) {
                    self.request_logs.timeline.failed(
                        log::Level::Warn,
                        format_args!("get_screen_timeline {from_ms}..{to_ms} is not a valid range"),
                    );
                    return screen_failed();
                }
                if opening {
                    self.wait_for_ui_exclusion();
                } else {
                    self.request_refresh_unless_excluded();
                }
                match self.fitting_timeline(from_ms, to_ms) {
                    Ok(reply) => {
                        self.request_logs
                            .timeline
                            .recovered(format_args!("get_screen_timeline works again"));
                        reply
                    }
                    Err(e) => {
                        let why = e.for_log();
                        self.request_logs.timeline.failed(
                            log::Level::Warn,
                            format_args!("get_screen_timeline {from_ms}..{to_ms} failed: {why}"),
                        );
                        screen_failed()
                    }
                }
            }
            // No exclusion refresh. A scrub sends many of these, and each would
            // ask the main loop for another lookup.
            Request::GetFrames {
                display_id,
                from_ms,
                to_ms,
                step_ms,
            } => {
                let step_ok =
                    (0..=chronicle_storage::screen_timeline::MAX_RANGE_MS).contains(&step_ms);
                if !screen_range_ok(from_ms, to_ms) || !step_ok {
                    self.request_logs.frames.failed(
                        log::Level::Warn,
                        format_args!("get_frames {from_ms}..{to_ms} step {step_ms} is not valid"),
                    );
                    return screen_failed();
                }
                let storage = Arc::clone(&self.storage);
                let result = tokio::task::block_in_place(|| {
                    tokio::runtime::Handle::current().block_on(async {
                        storage
                            .screen_frames(display_id, from_ms, to_ms, step_ms, CAPTURE_INTERVAL_MS)
                            .await
                    })
                });
                match result {
                    Ok(f) => {
                        self.request_logs
                            .frames
                            .recovered(format_args!("get_frames works again"));
                        frames_reply(f)
                    }
                    Err(e) => {
                        let why = e.for_log();
                        self.request_logs.frames.failed(
                            log::Level::Warn,
                            format_args!("get_frames {from_ms}..{to_ms} failed: {why}"),
                        );
                        screen_failed()
                    }
                }
            }
            Request::PauseCapture => self.send_capture_command(CaptureAction::Pause),
            Request::ResumeCapture => self.send_capture_command(CaptureAction::Resume),
            Request::SetMicEnabled { enabled } => {
                // The event loop is the only consumer of `mic_tx`, and it does
                // not start until daemon startup finishes. A toggle arriving in
                // that window has no consumer, so reject it now rather than
                // blocking the caller for the full reply timeout.
                if !self.mic_ready.load(Ordering::Acquire) {
                    return Response::SetMicEnabled {
                        ok: false,
                        state: MicState::Error,
                        pending: false,
                    };
                }
                let (reply_tx, reply_rx) = std::sync::mpsc::sync_channel::<MicState>(1);
                if self
                    .mic_tx
                    .try_send(MicCommand {
                        enabled,
                        reply: reply_tx,
                    })
                    .is_err()
                {
                    return Response::SetMicEnabled {
                        ok: false,
                        state: MicState::Error,
                        pending: false,
                    };
                }
                // handle() is sync but runs inside the async IPC server;
                // block_in_place keeps the runtime healthy.
                match tokio::task::block_in_place(|| reply_rx.recv_timeout(self.mic_reply_timeout))
                {
                    Ok(state) => Response::SetMicEnabled {
                        ok: matches!(state, MicState::On | MicState::Off),
                        state,
                        pending: false,
                    },
                    Err(RecvTimeoutError::Timeout) => {
                        #[expect(clippy::disallowed_macros, reason = "one per user toggle")]
                        {
                            log::warn!(
                                "mic toggle enabled={enabled} reply timed out; outcome unconfirmed"
                            );
                        }
                        Response::SetMicEnabled {
                            ok: false,
                            state: MicState::from_u8(self.mic_state.load(Ordering::Acquire)),
                            pending: true,
                        }
                    }
                    Err(e @ RecvTimeoutError::Disconnected) => {
                        #[expect(clippy::disallowed_macros, reason = "one per user toggle")]
                        {
                            log::warn!("mic toggle reply failed: {e}");
                        }
                        Response::SetMicEnabled {
                            ok: false,
                            state: MicState::Error,
                            pending: false,
                        }
                    }
                }
            }
            Request::SetWhisperModel { variant } => self.set_whisper_model(&variant),
            // The socket opens before the boot load. An empty list read then
            // would let an edit replace the stored one.
            Request::GetExcludedApps if !self.capture_ready.load(Ordering::Acquire) => {
                Response::Error {
                    ok: false,
                    code: ErrorCode::InvalidRequest,
                    message: "excluded app list not loaded yet".to_string(),
                }
            }
            // While the settings file can't be read, the list in memory isn't
            // the stored one, and a client editing it would replace the stored
            // list once the file is fixed.
            Request::GetExcludedApps if self.exclusion.settings_unreadable() => {
                Response::GetExcludedApps {
                    ok: false,
                    bundle_ids: Vec::new(),
                }
            }
            Request::GetExcludedApps => Response::GetExcludedApps {
                ok: true,
                bundle_ids: self.exclusion.excluded(),
            },
            Request::SetExcludedApps { bundle_ids } => self.set_excluded_apps(bundle_ids),
            Request::SetRetention { days, confirmed } => {
                block_on(self.change_retention(days, confirmed))
            }
            Request::AssistantAdd { name, limits } => block_on(self.add_assistant(name, limits)),
            Request::AssistantChange { id, limits } => block_on(self.change_assistant(id, limits)),
            Request::AssistantRenew { id } => block_on(self.renew_assistant(id)),
            Request::AssistantRemove { id } => block_on(self.remove_assistant(id)),
            Request::AssistantList => block_on(self.list_assistants()),
            Request::AssistantReads { id, before, limit } => {
                block_on(self.read_log(id, before, limit))
            }
        }
    }
}

/// Record one served media path and whether its file was absent.
///
/// Call only from inside a `block_in_place` closure — this does blocking
/// filesystem I/O, and `handler.handle` runs synchronously on a tokio worker
/// (see `AppProtocol::reply` in `crates/ipc/src/server.rs`), so a stat placed
/// after a closure returns would block the runtime thread.
///
/// \[Security\] Counts only. The path is never logged: it embeds capture
/// timestamps and app identifiers, the same reason the search handler logs
/// query length rather than content.
fn count_media_presence(counters: &PipelineCounters, path: &str) {
    counters.media_served.fetch_add(1, Ordering::Relaxed);
    if crate::media_presence::media_is_absent(std::path::Path::new(path)) {
        counters.media_absent.fetch_add(1, Ordering::Relaxed);
    }
}

fn search_hit_from_storage(r: chronicle_storage::SearchResult) -> chronicle_ipc::SearchHit {
    match r.source {
        chronicle_storage::SearchSource::Screen(s) => chronicle_ipc::SearchHit {
            id: s.id,
            source: chronicle_ipc::SearchHitSource::Screen,
            timestamp_ms: s.timestamp,
            app_name: s.app_name,
            app_bundle_id: s.app_bundle_id,
            window_title: s.window_title,
            image_path: Some(s.image_path),
            display_id: Some(s.display_id),
            end_timestamp_ms: None,
            audio_source: None,
            snippet: r.snippet,
            rank: r.rank,
            words_together: r.words_together,
        },
        chronicle_storage::SearchSource::Audio(a) => chronicle_ipc::SearchHit {
            id: a.id,
            source: chronicle_ipc::SearchHitSource::Audio,
            timestamp_ms: a.start_timestamp,
            app_name: None,
            app_bundle_id: None,
            window_title: None,
            image_path: None,
            display_id: None,
            end_timestamp_ms: Some(a.end_timestamp),
            audio_source: Some(a.source),
            snippet: r.snippet,
            rank: r.rank,
            words_together: r.words_together,
        },
    }
}

/// Map a microphone-toggle outcome to the wire-level mic state. A failure is
/// `error` whatever the permission: `permission_denied` comes only from the
/// mic gate's refusal (design §1.2).
#[allow(
    clippy::disallowed_macros,
    reason = "one per mic toggle or gate change: a drop empties the mic slot, a failed start stores Error or NoDevice, and a no-device toggle clears the setting, so a tick retries it at most once"
)]
pub(crate) fn map_outcome(outcome: chronicle_audio::MicToggleOutcome) -> chronicle_ipc::MicState {
    use chronicle_audio::MicToggleOutcome;
    use chronicle_ipc::MicState;
    match outcome {
        MicToggleOutcome::Enabled => MicState::On,
        MicToggleOutcome::Disabled => MicState::Off,
        MicToggleOutcome::NoDevice => {
            log::info!("microphone not started: no input device is connected");
            MicState::NoDevice
        }
        MicToggleOutcome::Failed { reason } => {
            // CHR-103: log the reason daemon-side; the IPC response carries
            // only MicState, never internal error detail.
            log::warn!("microphone toggle failed: {reason}");
            MicState::Error
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chronicle_audio::MicToggleOutcome;
    use chronicle_ipc::{MicState, Request, RequestHandler, Response};
    use std::sync::atomic::AtomicUsize;

    #[test]
    fn engine_state_str_follows_the_phase() {
        use CapturePhase as P;
        use chronicle_capture::EngineState as E;
        for (phase, expected) in [
            (P::Paused, "paused"),
            (P::PermissionDenied, "permission_denied"),
            (P::Held, "held"),
            (P::Suspended, "suspended"),
            (P::Recovering, "recovering"),
        ] {
            assert_eq!(
                engine_state_str(phase, Some(E::Running)),
                expected,
                "{phase:?}"
            );
            assert_eq!(engine_state_str(phase, None), expected, "{phase:?}");
        }
        for phase in [P::Live, P::Unset] {
            assert_eq!(engine_state_str(phase, Some(E::Running)), "running");
            assert_eq!(engine_state_str(phase, Some(E::Stopping)), "stopping");
            assert_eq!(engine_state_str(phase, Some(E::Idle)), "idle");
            assert_eq!(engine_state_str(phase, Some(E::Poisoned)), "poisoned");
            assert_eq!(engine_state_str(phase, Some(E::Failed)), "failed");
            assert_eq!(engine_state_str(phase, None), "unknown");
        }
    }

    #[test]
    fn wire_permission_covers_every_read() {
        use crate::permissions::PermissionRead as R;
        use chronicle_ipc::PermissionState as S;
        assert_eq!(wire_permission(R::Authorized), S::Authorized);
        assert_eq!(wire_permission(R::Denied), S::Denied);
        assert_eq!(wire_permission(R::NotDetermined), S::NotDetermined);
        assert_eq!(wire_permission(R::Restricted), S::Restricted);
        assert_eq!(wire_permission(R::Unavailable), S::Unavailable);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn status_carries_permissions_and_the_denied_state() {
        let (handler, _mic_rx, _atom, _capture_rx, _capture_paused, _ss, _tcell, _dir) =
            handler_with_full_channels(8, true).await;
        let snapshot = Arc::new(ArcSwap::from_pointee(chronicle_ipc::PermissionsStats {
            screen_recording: chronicle_ipc::PermissionState::Denied,
            screen_recording_checked_at_ms: Some(9),
            microphone: chronicle_ipc::PermissionState::Authorized,
            microphone_checked_at_ms: Some(10),
        }));
        let phase = Arc::new(AtomicU8::new(CapturePhase::PermissionDenied as u8));
        let handler = handler
            .with_permissions(Arc::clone(&snapshot))
            .with_capture_phase(Arc::clone(&phase));

        let Response::Status { data, .. } = handler.handle(Request::Status) else {
            panic!("expected Status");
        };
        assert_eq!(data.capture.state, "permission_denied");
        assert_eq!(data.permissions, **snapshot.load());

        snapshot.store(Arc::new(chronicle_ipc::PermissionsStats {
            screen_recording: chronicle_ipc::PermissionState::Authorized,
            ..**snapshot.load()
        }));
        phase.store(CapturePhase::Recovering as u8, Ordering::Release);
        let Response::Status { data, .. } = handler.handle(Request::Status) else {
            panic!("expected Status");
        };
        assert_ne!(
            data.capture.state, "permission_denied",
            "reads the shared phase"
        );
        assert_eq!(
            data.permissions.screen_recording,
            chronicle_ipc::PermissionState::Authorized,
            "reads the shared snapshot"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn status_reports_the_supervisor_phase() {
        let (handler, _mic_rx, _mic_atom, _cap_rx, _cap_paused, _ss, _tcell, _dir) =
            handler_with_full_channels(8, true).await;
        let phase = Arc::new(AtomicU8::new(CapturePhase::Held as u8));
        let handler = handler.with_capture_phase(Arc::clone(&phase));

        for (p, expected) in [
            (CapturePhase::Held, "held"),
            (CapturePhase::Recovering, "recovering"),
            (CapturePhase::Suspended, "suspended"),
            (CapturePhase::Paused, "paused"),
            (CapturePhase::Unset, "unknown"),
        ] {
            phase.store(p as u8, Ordering::Release);
            assert_eq!(capture_stats(&handler).state, expected, "{p:?}");
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn status_held_reason_comes_from_the_same_phase_load() {
        use crate::capture_supervisor::{HoldReason, phase_mirror_value};
        let (handler, _mic_rx, _mic_atom, _cap_rx, _cap_paused, _ss, _tcell, _dir) =
            handler_with_full_channels(8, true).await;
        let phase = Arc::new(AtomicU8::new(CapturePhase::Unset as u8));
        let handler = handler.with_capture_phase(Arc::clone(&phase));

        for (p, r, expected) in [
            (
                CapturePhase::Held,
                Some(HoldReason::PoisonExits),
                Some("poison_exits"),
            ),
            (
                CapturePhase::Held,
                Some(HoldReason::StreamDeaths),
                Some("stream_deaths"),
            ),
            (CapturePhase::Held, None, None),
            (CapturePhase::Paused, Some(HoldReason::PoisonExits), None),
        ] {
            phase.store(phase_mirror_value(p, r), Ordering::Release);
            let stats = capture_stats(&handler);
            assert_eq!(stats.held_reason.as_deref(), expected, "{p:?} {r:?}");
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn status_paused_follows_the_phase_it_reports() {
        let (handler, _mic_rx, _mic_atom, _cap_rx, cap_paused, _ss, _tcell, _dir) =
            handler_with_full_channels(8, true).await;
        let phase = Arc::new(AtomicU8::new(CapturePhase::Unset as u8));
        let handler = handler.with_capture_phase(Arc::clone(&phase));

        for (p, flag, expected) in [
            (CapturePhase::Paused, false, true),
            (CapturePhase::Recovering, true, false),
            (CapturePhase::Held, true, false),
            (CapturePhase::Unset, true, true),
            (CapturePhase::Unset, false, false),
        ] {
            phase.store(p as u8, Ordering::Release);
            cap_paused.store(flag, Ordering::Release);
            let stats = capture_stats(&handler);
            assert_eq!(stats.paused, expected, "{p:?} with capture_paused={flag}");
        }
    }

    #[test]
    fn helper_words_and_wire_words_match() {
        use crate::permissions::PermissionRead as R;
        for read in [
            R::Authorized,
            R::Denied,
            R::NotDetermined,
            R::Restricted,
            R::Unavailable,
        ] {
            assert_eq!(
                serde_json::to_value(wire_permission(read)).unwrap(),
                read.as_word(),
                "{read:?}"
            );
        }
    }

    #[test]
    fn search_sampling_fires_every_nth_from_first() {
        // 1-in-SEARCH_SAMPLE_RATE, with the very first search (n=0) sampled.
        assert!(should_sample_search(0));
        assert!(should_sample_search(SEARCH_SAMPLE_RATE));
        assert!(should_sample_search(SEARCH_SAMPLE_RATE * 3));
        assert!(!should_sample_search(1));
        assert!(!should_sample_search(SEARCH_SAMPLE_RATE - 1));
        assert!(!should_sample_search(SEARCH_SAMPLE_RATE + 1));
    }

    #[test]
    fn storage_status_snapshot_default_is_zeroes_and_the_default_retention() {
        let snap = StorageStatusSnapshot::default();
        assert_eq!(snap.db_size_bytes, 0);
        assert_eq!(snap.total_disk_usage_bytes, 0);
        assert_eq!(snap.screenshot_count, 0);
        assert_eq!(snap.audio_segment_count, 0);
        assert_eq!(snap.oldest_entry_ms, None);
        // The literal, not `Retention::default()` — that would assert X == X
        // now that the impl is derived, and nothing else in the tree pins what
        // a defaulted snapshot claims about retention.
        // `None`, not a day count: a snapshot the daemon has not populated is
        // not a claim that retention is 30 days.
        assert_eq!(snap.retention, None);
    }

    #[test]
    fn map_outcome_enabled_returns_on() {
        assert_eq!(map_outcome(MicToggleOutcome::Enabled), MicState::On);
    }

    #[test]
    fn map_outcome_disabled_returns_off() {
        assert_eq!(map_outcome(MicToggleOutcome::Disabled), MicState::Off);
    }

    #[test]
    fn map_outcome_no_device_returns_no_device() {
        assert_eq!(map_outcome(MicToggleOutcome::NoDevice), MicState::NoDevice);
    }

    #[test]
    fn map_outcome_failed_returns_error() {
        assert_eq!(
            map_outcome(MicToggleOutcome::Failed {
                reason: "x".to_string()
            }),
            MicState::Error
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn status_returns_version_and_uptime_and_nested_stats() {
        let (handler, _mic_rx, _atom, _dir) = handler_with_mic_channel(8, true).await;
        std::thread::sleep(std::time::Duration::from_millis(10));

        let resp = handler.handle(Request::Status);
        match resp {
            Response::Status { ok, data } => {
                assert!(ok);
                assert_eq!(data.version, env!("CARGO_PKG_VERSION"));
                assert!(data.uptime_secs < 5, "uptime should be near zero in test");
                assert_eq!(data.capture.frames_captured, 0);
                assert_eq!(data.ocr.enqueued, 0);
                assert_eq!(data.audio.segments_persisted, 0);
                assert_eq!(data.storage.db_size_bytes, 0);
                assert!(!data.capture.paused);
                assert_eq!(data.capture.state, "unknown");
            }
            other => panic!("expected Status response, got: {other:?}"),
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn status_includes_transcription_block() {
        let (handler, _mic_rx, _mic_atom, _cap_rx, _cap_paused, _ss, cell, _dir) =
            handler_with_full_channels(8, true).await;
        // Cell starts Missing unconditionally; the fresh temp base_dir means
        // no variant reports downloaded.
        match handler.handle(Request::Status) {
            Response::Status { data, .. } => {
                assert_eq!(
                    data.transcription.state,
                    chronicle_ipc::TranscriptionState::Missing
                );
                assert_eq!(data.transcription.variant, "base");
                assert_eq!(data.transcription.models.len(), 3);
            }
            other => panic!("expected Status response, got: {other:?}"),
        }
        // The handler must read the SHARED cell, not a private copy — a
        // regression to an inline cell would pin Status on Missing forever.
        cell.set_ready(chronicle_transcription::parse_variant("base").unwrap());
        match handler.handle(Request::Status) {
            Response::Status { data, .. } => {
                assert_eq!(
                    data.transcription.state,
                    chronicle_ipc::TranscriptionState::Ready
                );
                assert_eq!(data.transcription.loaded_variant.as_deref(), Some("base"));
            }
            other => panic!("expected Status response, got: {other:?}"),
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn integration_status_round_trip_through_server() {
        use chronicle_ipc::{CancellationToken, IpcServer};
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        use tokio::net::UnixStream;

        let dir = tempfile::tempdir().unwrap();
        let sock = dir.path().join("test.sock");
        let cancel = CancellationToken::new();

        let (handler, _mic_rx, _atom, _dir) = handler_with_mic_channel(8, true).await;
        let authenticator = std::sync::Arc::new(
            crate::peer_auth::ContainerSecretAuthenticator::new(dir.path().join("ipc.secret")),
        );
        let _server = IpcServer::start(&sock, handler, authenticator, cancel.clone())
            .await
            .unwrap();

        let stream = UnixStream::connect(&sock).await.unwrap();
        let (reader, mut writer) = tokio::io::split(stream);
        let mut buf_reader = BufReader::new(reader);

        // Present the handshake secret the server wrote next to the socket.
        let secret = std::fs::read_to_string(dir.path().join("ipc.secret")).unwrap();
        writer
            .write_all(
                format!("{{\"type\":\"hello\",\"secret\":\"{}\"}}\n", secret.trim()).as_bytes(),
            )
            .await
            .unwrap();
        let mut ack = String::new();
        buf_reader.read_line(&mut ack).await.unwrap();
        assert!(ack.contains("\"ok\":true"));

        writer.write_all(b"{\"type\":\"status\"}\n").await.unwrap();

        let mut line = String::new();
        buf_reader.read_line(&mut line).await.unwrap();

        let value: serde_json::Value = serde_json::from_str(&line).unwrap();
        assert_eq!(value["type"], "status");
        assert_eq!(value["ok"], true);
        assert_eq!(value["data"]["version"], env!("CARGO_PKG_VERSION"));
        assert!(value["data"]["uptime_secs"].as_u64().unwrap() < 5);
        assert!(value["data"]["capture"].is_object());
        assert!(value["data"]["ocr"].is_object());
        assert!(value["data"]["audio"].is_object());
        assert!(value["data"]["storage"].is_object());
        assert!(value["data"]["transcription"].is_object());

        cancel.cancel();
    }

    /// Build a `DaemonHandler` with a control channel of the given capacity.
    /// `ready` sets the readiness gate; pass `true` to exercise post-startup
    /// behavior. Returns the handler and the receiver so a test can play the
    /// daemon loop's role (consume `MicCommand`, reply on `cmd.reply`).
    ///
    /// Delegates to `handler_with_full_channels` and drops the capture-side
    /// return values; tests that don't care about pause/resume use this
    /// thinner shape. `async` because the inner helper opens a real
    /// `Storage` — callers must use `#[tokio::test]`.
    async fn handler_with_mic_channel(
        capacity: usize,
        ready: bool,
    ) -> (
        DaemonHandler,
        tokio::sync::mpsc::Receiver<MicCommand>,
        Arc<std::sync::atomic::AtomicU8>,
        tempfile::TempDir,
    ) {
        let (
            handler,
            mic_rx,
            mic_state,
            _capture_rx,
            _capture_paused,
            _storage_status,
            _transcription_status,
            dir,
        ) = handler_with_full_channels(capacity, ready).await;
        (handler, mic_rx, mic_state, dir)
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn set_mic_enabled_success() {
        let (handler, mut mic_rx, _atom, _dir) = handler_with_mic_channel(8, true).await;

        // Play the daemon loop: receive the command, reply with On.
        tokio::spawn(async move {
            let cmd = mic_rx.recv().await.expect("command should arrive");
            assert!(cmd.enabled);
            let _ = cmd.reply.send(MicState::On);
        });

        let resp = handler.handle(Request::SetMicEnabled { enabled: true });
        match resp {
            // A successful toggle reports ok: true alongside the On state.
            Response::SetMicEnabled { ok, state, pending } => {
                assert!(!pending);
                assert!(ok);
                assert_eq!(state, MicState::On);
            }
            other => panic!("expected SetMicEnabled response, got: {other:?}"),
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn set_mic_enabled_with_no_device_is_not_ok() {
        let (handler, mut mic_rx, _atom, _dir) = handler_with_mic_channel(8, true).await;

        tokio::spawn(async move {
            let cmd = mic_rx.recv().await.expect("command should arrive");
            let _ = cmd.reply.send(MicState::NoDevice);
        });

        let resp = handler.handle(Request::SetMicEnabled { enabled: true });
        match resp {
            Response::SetMicEnabled { ok, state, pending } => {
                assert!(!pending);
                assert!(!ok);
                assert_eq!(state, MicState::NoDevice);
            }
            other => panic!("expected SetMicEnabled response, got: {other:?}"),
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn set_mic_enabled_not_ready_returns_error() {
        // mic_ready = false: the event loop is not yet draining the channel.
        // The handler rejects the toggle immediately — no try_send, no block.
        // Helper opens a real Storage asynchronously, so this runs under tokio
        // even though the handler arm returns early.
        let (handler, _mic_rx, _atom, _dir) = handler_with_mic_channel(8, false).await;

        let resp = handler.handle(Request::SetMicEnabled { enabled: true });
        match resp {
            Response::SetMicEnabled { ok, state, pending } => {
                assert!(!pending);
                assert!(!ok, "ok must be false when the toggle was rejected");
                assert_eq!(state, MicState::Error);
            }
            other => panic!("expected SetMicEnabled response, got: {other:?}"),
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn set_mic_enabled_channel_closed() {
        let (handler, mic_rx, _atom, _dir) = handler_with_mic_channel(8, true).await;
        // Drop the receiver: try_send fails, handle early-returns Error.
        drop(mic_rx);

        let resp = handler.handle(Request::SetMicEnabled { enabled: true });
        match resp {
            // A failed try_send reports ok: false alongside the Error state.
            Response::SetMicEnabled { ok, state, pending } => {
                assert!(!pending);
                assert!(!ok);
                assert_eq!(state, MicState::Error);
            }
            other => panic!("expected SetMicEnabled response, got: {other:?}"),
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn set_mic_enabled_channel_full() {
        let (handler, _mic_rx, _atom, _dir) = handler_with_mic_channel(1, true).await;
        // Pre-fill the capacity-1 channel with one unconsumed command so the
        // handler's try_send fails.
        let (pre_reply, _pre_rx) = std::sync::mpsc::sync_channel(1);
        handler
            .mic_tx
            .try_send(MicCommand {
                enabled: true,
                reply: pre_reply,
            })
            .expect("first send fills the channel");

        let resp = handler.handle(Request::SetMicEnabled { enabled: true });
        match resp {
            Response::SetMicEnabled { ok, state, pending } => {
                assert!(!ok);
                assert_eq!(state, MicState::Error);
                assert!(!pending, "a dropped or rejected command is not pending");
            }
            other => panic!("expected SetMicEnabled response, got: {other:?}"),
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn set_mic_enabled_reply_timeout() {
        let (mut handler, mut mic_rx, mic_atom, _dir) = handler_with_mic_channel(8, true).await;
        handler.mic_reply_timeout = std::time::Duration::from_millis(50);
        mic_atom.store(MicState::On as u8, std::sync::atomic::Ordering::Release);

        // Receive the command but never reply — keep it alive so the reply
        // sender is not dropped; the handler must hit the timeout.
        tokio::spawn(async move {
            let cmd = mic_rx.recv().await.expect("command should arrive");
            tokio::time::sleep(std::time::Duration::from_secs(5)).await;
            drop(cmd);
        });

        let resp = handler.handle(Request::SetMicEnabled { enabled: false });
        match resp {
            Response::SetMicEnabled { ok, state, pending } => {
                assert!(!ok, "ok must be false on reply timeout");
                assert_eq!(state, MicState::On, "state must be the last known value");
                assert!(pending, "a timed-out reply must say pending");
            }
            other => panic!("expected SetMicEnabled response, got: {other:?}"),
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn set_mic_enabled_reply_sender_dropped() {
        let (handler, mut mic_rx, _atom, _dir) = handler_with_mic_channel(8, true).await;

        // Receive the command and drop the reply sender without sending —
        // recv_timeout sees a disconnected channel and the handler maps it
        // to Error.
        tokio::spawn(async move {
            let cmd = mic_rx.recv().await.expect("command should arrive");
            drop(cmd.reply);
        });

        let resp = handler.handle(Request::SetMicEnabled { enabled: true });
        match resp {
            Response::SetMicEnabled { ok, state, pending } => {
                assert!(!ok);
                assert_eq!(state, MicState::Error);
                assert!(!pending, "a dropped or rejected command is not pending");
            }
            other => panic!("expected SetMicEnabled response, got: {other:?}"),
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn status_includes_mic_state() {
        let (handler, _mic_rx, atom, _dir) = handler_with_mic_channel(8, true).await;
        atom.store(MicState::On as u8, Ordering::Release);

        let resp = handler.handle(Request::Status);
        match resp {
            Response::Status { data, .. } => assert_eq!(data.audio.mic_state, MicState::On),
            other => panic!("expected Status response, got: {other:?}"),
        }
    }

    /// A probe like the one `CaptureRuntime::status_probe` hands out, built
    /// from its public fields so no capture runtime is needed.
    fn probe_in(state: EngineState) -> EngineStatusProbe {
        EngineStatusProbe {
            frames_captured: Arc::new(AtomicU64::new(40)),
            frames_dropped: Arc::new(AtomicU64::new(3)),
            state: Arc::new(AtomicU8::new(state as u8)),
            active_displays: Arc::new(AtomicUsize::new(2)),
            display_buffers: Arc::from(Vec::<chronicle_capture::DisplayBuffers>::new()),
            ui_exclusion_known: Arc::new(AtomicBool::new(false)),
        }
    }

    fn capture_stats(handler: &DaemonHandler) -> CaptureStats {
        match handler.handle(Request::Status) {
            Response::Status { data, .. } => data.capture,
            other => panic!("expected Status response, got {other:?}"),
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn status_probe_installed_reads_immediately() {
        let (handler, _mic_rx, _mic_atom, _cap_rx, _cap_paused, _ss, _tcell, _dir) =
            handler_with_full_channels(8, true).await;
        handler
            .counters
            .frames_processed
            .store(7, Ordering::Relaxed);
        handler.counters.frames_failed.store(1, Ordering::Relaxed);
        *handler.capture_probe.lock().unwrap() = Some(probe_in(EngineState::Running));

        let cap = capture_stats(&handler);
        assert_eq!(cap.state, "running");
        assert_eq!(cap.active_displays, 2);
        assert_eq!(cap.frames_captured, 40);
        assert_eq!(cap.frames_dropped, 3);
        assert_eq!(cap.frames_processed, 7);
        assert_eq!(cap.frames_failed, 1);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn status_probe_absent_zeroes_engine_fields_only() {
        let (handler, _mic_rx, _mic_atom, _cap_rx, _cap_paused, _ss, _tcell, _dir) =
            handler_with_full_channels(8, true).await;
        handler
            .counters
            .frames_processed
            .store(7, Ordering::Relaxed);
        handler.counters.frames_failed.store(1, Ordering::Relaxed);

        for (phase, expected) in [
            (CapturePhase::Unset, "unknown"),
            (CapturePhase::Paused, "paused"),
        ] {
            handler.capture_phase.store(phase as u8, Ordering::Release);
            let cap = capture_stats(&handler);
            assert_eq!(cap.state, expected);
            assert_eq!(cap.active_displays, 0);
            assert_eq!(cap.frames_captured, 0);
            assert_eq!(cap.frames_dropped, 0);
            assert_eq!(cap.frames_processed, 7);
            assert_eq!(cap.frames_failed, 1);
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn status_probe_change_shows_on_next_request() {
        let (handler, _mic_rx, _mic_atom, _cap_rx, _cap_paused, _ss, _tcell, _dir) =
            handler_with_full_channels(8, true).await;
        let probe = probe_in(EngineState::Running);
        *handler.capture_probe.lock().unwrap() = Some(probe.clone());
        assert_eq!(capture_stats(&handler).state, "running");

        probe
            .state
            .store(EngineState::Stopping as u8, Ordering::Release);
        assert_eq!(capture_stats(&handler).state, "stopping");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn status_probe_removal_shows_on_next_request() {
        let (handler, _mic_rx, _mic_atom, _cap_rx, _cap_paused, _ss, _tcell, _dir) =
            handler_with_full_channels(8, true).await;
        *handler.capture_probe.lock().unwrap() = Some(probe_in(EngineState::Running));
        assert_eq!(capture_stats(&handler).state, "running");

        *handler.capture_probe.lock().unwrap() = None;
        let cap = capture_stats(&handler);
        assert_eq!(cap.state, "unknown");
        assert_eq!(cap.active_displays, 0);
        assert_eq!(cap.frames_captured, 0);
        assert_eq!(cap.frames_dropped, 0);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn status_probe_user_pause_outranks_running() {
        let (handler, _mic_rx, _mic_atom, _cap_rx, _cap_paused, _ss, _tcell, _dir) =
            handler_with_full_channels(8, true).await;
        *handler.capture_probe.lock().unwrap() = Some(probe_in(EngineState::Running));
        handler
            .capture_phase
            .store(CapturePhase::Paused as u8, Ordering::Release);

        assert_eq!(capture_stats(&handler).state, "paused");
    }

    /// Build a `DaemonHandler` with the full constructor signature. Returns the
    /// receivers and the shared atoms so a test can play the daemon loop's role
    /// (consume `MicCommand` / `CaptureCommand`, flip `capture_paused`) and
    /// inspect the storage status snapshot. `capture_ready` defaults to `true`.
    ///
    /// `async` because opening a real `Storage` requires the tokio runtime —
    /// callers must use `#[tokio::test]` (sync `#[test]` cannot reach it).
    async fn handler_with_full_channels(
        capacity: usize,
        mic_ready: bool,
    ) -> (
        DaemonHandler,
        tokio::sync::mpsc::Receiver<MicCommand>,
        Arc<std::sync::atomic::AtomicU8>,
        tokio::sync::mpsc::Receiver<CaptureCommand>,
        Arc<AtomicBool>,
        Arc<ArcSwap<StorageStatusSnapshot>>,
        Arc<TranscriptionStatusCell>,
        tempfile::TempDir,
    ) {
        // Drops the model receiver, the same way `handler_with_mic_channel`
        // drops the capture side — the twelve callers of this helper predate
        // the model channel and none of them care about it. Keeping the
        // widening confined to the inner helper avoids rewriting a
        // twelve-way positional destructure at every one of those sites.
        let (handler, mic_rx, mic_state, cap_rx, cap_paused, ss, tcell, _model_rx, dir) =
            handler_with_full_channels_and_capture_ready(capacity, mic_ready, true).await;
        // Stands in for the main loop with no running stream: every requested
        // exclusion refresh finishes at once.
        let ui = Arc::clone(&handler.exclusion_refresh);
        tokio::spawn(async move {
            loop {
                ui.requested().await;
                run_exclusion_refresh(&ui, || async {}).await;
            }
        });
        (
            handler, mic_rx, mic_state, cap_rx, cap_paused, ss, tcell, dir,
        )
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn set_whisper_model_accepted_reports_entered_state() {
        let (handler, mut model_rx, cell, _dir) = handler_with_model_channel(8, true).await;
        tokio::spawn(async move {
            let cmd = model_rx.recv().await.expect("command should arrive");
            assert_eq!(cmd.variant.as_str(), "small");
            cell.set_downloading(cmd.variant);
            let _ = cmd.reply.send(true);
        });
        let resp = handler.handle(Request::SetWhisperModel {
            variant: "small".into(),
        });
        match resp {
            Response::SetWhisperModel { ok, status } => {
                assert!(ok);
                assert_eq!(
                    status.state,
                    chronicle_ipc::TranscriptionState::Downloading,
                    "reply carries the state just entered, not the stale one"
                );
                assert_eq!(status.variant, "small", "status read from cell, not echo");
            }
            other => panic!("expected SetWhisperModel response, got: {other:?}"),
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn set_whisper_model_rejects_unknown_variant() {
        // The allow-list is the path-traversal guard, so this must be
        // rejected without ever reaching the event loop.
        let (handler, mut model_rx, _cell, _dir) = handler_with_model_channel(8, true).await;
        let resp = handler.handle(Request::SetWhisperModel {
            variant: "tiny".into(),
        });
        match resp {
            Response::SetWhisperModel { ok, .. } => assert!(!ok),
            other => panic!("expected SetWhisperModel response, got: {other:?}"),
        }
        assert!(
            model_rx.try_recv().is_err(),
            "an unknown variant must never reach the provisioner"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn set_whisper_model_rejects_traversal_attempt() {
        // Same guard, stated in the shape that makes it a security control
        // rather than a typo check.
        let (handler, mut model_rx, _cell, _dir) = handler_with_model_channel(8, true).await;
        let resp = handler.handle(Request::SetWhisperModel {
            variant: "../../etc/passwd".into(),
        });
        match resp {
            Response::SetWhisperModel { ok, .. } => assert!(!ok),
            other => panic!("expected SetWhisperModel response, got: {other:?}"),
        }
        assert!(
            model_rx.try_recv().is_err(),
            "never reaches a filesystem path"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn set_whisper_model_not_ready_rejects() {
        let (handler, _model_rx, _cell, _dir) = handler_with_model_channel(8, false).await;
        let resp = handler.handle(Request::SetWhisperModel {
            variant: "base".into(),
        });
        match resp {
            Response::SetWhisperModel { ok, .. } => assert!(!ok),
            other => panic!("expected SetWhisperModel response, got: {other:?}"),
        }
    }

    // The producer half of the abandoned-command guard. `begin_model_switch`
    // is tested for "given a cleared flag, start nothing"; this pins that the
    // handler actually clears it, so a refactor cannot silently drop the
    // withdrawal and leave every test green while a timed-out request starts
    // a multi-gigabyte download.
    //
    // Driven by dropping the reply sender rather than waiting out the 20s
    // timeout: `recv_timeout` returns `Err(Disconnected)` immediately, and
    // both errors run the same withdrawal line.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_handler_that_gives_up_withdraws_the_request() {
        let (handler, mut model_rx, _cell, _dir) = handler_with_model_channel(8, true).await;
        let (flag_tx, flag_rx) = std::sync::mpsc::channel();
        tokio::spawn(async move {
            while let Some(cmd) = model_rx.recv().await {
                // Keep the flag, discard the reply channel — the loop is
                // "still busy" and the handler will stop waiting.
                let _ = flag_tx.send(std::sync::Arc::clone(&cmd.still_waiting));
                drop(cmd.reply);
            }
        });

        let resp = handler.handle(Request::SetWhisperModel {
            variant: "base".into(),
        });
        assert!(
            matches!(resp, Response::SetWhisperModel { ok: false, .. }),
            "a request nobody answered is a rejection"
        );

        let flag = flag_rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("the loop received the command");
        assert!(
            !flag.load(std::sync::atomic::Ordering::Acquire),
            "the handler must withdraw the request it just called rejected"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn set_whisper_model_reply_does_not_wait_on_the_loop() {
        // Named for what it measures: handler-to-loop round-trip latency.
        // It does NOT pin AD-9's no-wait-on-provisioning property — the fake
        // loop below never provisions, so the bound would pass against a
        // handler that waited out a real download. That property is
        // structural in `begin_model_switch`'s signature — a sync `fn`
        // returning a `JoinHandle` — and no test pins it. The previous name
        // ("...before_any_provisioning_completes") was a false signpost
        // pointing here.
        let (handler, mut model_rx, cell, _dir) = handler_with_model_channel(8, true).await;
        tokio::spawn(async move {
            while let Some(cmd) = model_rx.recv().await {
                cell.set_downloading(cmd.variant);
                let _ = cmd.reply.send(true);
            }
        });
        let started = std::time::Instant::now();
        let resp = handler.handle(Request::SetWhisperModel {
            variant: "base".into(),
        });
        assert!(matches!(resp, Response::SetWhisperModel { ok: true, .. }));
        assert!(
            started.elapsed() < std::time::Duration::from_secs(2),
            "accept/reject reply must be immediate"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn set_whisper_model_rejected_still_reports_current_status() {
        // A rejection is not an error response: the UI needs the current
        // transcription block to re-render from, whatever the answer was.
        let (handler, mut model_rx, cell, _dir) = handler_with_model_channel(8, true).await;
        cell.set_ready(chronicle_transcription::parse_variant("base").unwrap());
        tokio::spawn(async move {
            let cmd = model_rx.recv().await.expect("command should arrive");
            let _ = cmd.reply.send(false); // slot busy
        });
        let resp = handler.handle(Request::SetWhisperModel {
            variant: "small".into(),
        });
        match resp {
            Response::SetWhisperModel { ok, status } => {
                assert!(!ok);
                assert_eq!(status.state, chronicle_ipc::TranscriptionState::Ready);
                assert_eq!(
                    status.loaded_variant.as_deref(),
                    Some("base"),
                    "a rejected switch still reports the engine that is serving"
                );
            }
            other => panic!("expected SetWhisperModel response, got: {other:?}"),
        }
    }

    /// Handler plus the model channel and the status cell, so a test can play
    /// the event loop's real role: commit the entering state (which production
    /// does inside `try_begin`, §2.2) BEFORE replying.
    async fn handler_with_model_channel(
        capacity: usize,
        ready: bool,
    ) -> (
        DaemonHandler,
        tokio::sync::mpsc::Receiver<ModelCommand>,
        Arc<TranscriptionStatusCell>,
        tempfile::TempDir,
    ) {
        let (handler, _mic_rx, _mic_state, _cap_rx, _cap_paused, _ss, tcell, model_rx, dir) =
            handler_with_full_channels_and_capture_ready(capacity, true, ready).await;
        (handler, model_rx, tcell, dir)
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn search_empty_query_returns_empty_hits_not_error() {
        let (handler, _mic_rx, _mic_atom, _cap_rx, _cap_paused, _ss, _tcell, _dir) =
            handler_with_full_channels(8, true).await;
        let resp = handler.handle(Request::Search {
            query: "   ".into(),
            limit: 10,
            offset: 0,
            filter: None,
        });
        match resp {
            Response::Search { ok, hits } => {
                assert!(ok);
                assert!(hits.is_empty());
            }
            other => panic!("expected Search response, got {other:?}"),
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn search_with_no_data_returns_empty_hits() {
        let (handler, _mic_rx, _mic_atom, _cap_rx, _cap_paused, _ss, _tcell, _dir) =
            handler_with_full_channels(8, true).await;
        let resp = handler.handle(Request::Search {
            query: "nothing".into(),
            limit: 10,
            offset: 0,
            filter: None,
        });
        match resp {
            Response::Search { ok, hits } => {
                assert!(ok);
                assert!(hits.is_empty());
            }
            other => panic!("expected Search response, got {other:?}"),
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn search_limit_is_clamped_to_max() {
        let (handler, _mic_rx, _mic_atom, _cap_rx, _cap_paused, _ss, _tcell, _dir) =
            handler_with_full_channels(8, true).await;
        let resp = handler.handle(Request::Search {
            query: "any".into(),
            limit: 1_000_000,
            offset: 0,
            filter: None,
        });
        assert!(matches!(resp, Response::Search { ok: true, .. }));
    }

    /// Insert one screenshot row with a chosen path. Returns its id.
    async fn insert_screenshot_at(handler: &DaemonHandler, image_path: &str) -> i64 {
        handler
            .storage_for_test()
            .insert_screenshot(chronicle_storage::ScreenshotMetadata {
                timestamp: 1_700_000_000_000,
                display_id: "display1".into(),
                app_name: None,
                app_bundle_id: None,
                // A unique title keeps search from grouping these screenshots.
                window_title: Some(image_path.into()),
                image_path: image_path.into(),
                ocr_text: Some("findable marker text".into()),
                phash: None,
                resolution: None,
                media_offset_ms: None,
                ocr_still_path: None,
                ocr_skipped: false,
            })
            .await
            .unwrap()
    }

    async fn insert_audio_with_transcript(
        handler: &DaemonHandler,
        source: &str,
        transcript: &str,
    ) -> i64 {
        handler
            .storage_for_test()
            .insert_audio_segment(chronicle_storage::AudioSegmentMetadata {
                start_timestamp: 1_700_000_000_000,
                end_timestamp: 1_700_000_030_000,
                source: source.into(),
                audio_path: "/tmp/segment.opus".into(),
                transcript: Some(transcript.into()),
                whisper_model: Some("base".into()),
                language: Some("en".into()),
            })
            .await
            .unwrap()
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn search_counts_every_hit_it_returns() {
        let (handler, _mic_rx, _mic_atom, _cap_rx, _cap_paused, _ss, _tcell, _dir) =
            handler_with_full_channels(8, true).await;
        let media = tempfile::tempdir().unwrap();
        let present = media.path().join("here.heif");
        std::fs::write(&present, b"x").unwrap();
        insert_screenshot_at(&handler, present.to_str().unwrap()).await;
        insert_screenshot_at(&handler, media.path().join("gone.heif").to_str().unwrap()).await;

        let resp = handler.handle(Request::Search {
            query: "findable".into(),
            limit: 50,
            offset: 0,
            filter: None,
        });
        let hits = match resp {
            Response::Search { hits, .. } => hits.len(),
            other => panic!("expected Search response, got {other:?}"),
        };
        assert_eq!(
            hits, 2,
            "fixture must match, or the counts below prove nothing"
        );

        let c = handler.counters.snapshot();
        assert_eq!(c.media_served, 2);
        assert_eq!(c.media_absent, 1);

        // The counters -> StatusData hop. Nothing else covers it: Task 2 tested
        // the counters, Task 3 the struct's serde, Task 4 the Swift decoder —
        // the assignment between them was the one link with no test, and
        // hardcoding both fields to 0 left the whole suite green. The values
        // here are deliberately distinguishable (2 vs 1), so a swapped
        // assignment fails rather than passing on matching zeros.
        match handler.handle(Request::Status) {
            Response::Status { data, .. } => {
                assert_eq!(data.storage.media_served, 2, "served must reach the wire");
                assert_eq!(data.storage.media_absent, 1, "absent must reach the wire");
            }
            other => panic!("expected Status response, got {other:?}"),
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn search_maps_an_audio_hit_without_panicking() {
        let (handler, _mic_rx, _mic_atom, _cap_rx, _cap_paused, _ss, _tcell, _dir) =
            handler_with_full_channels(8, true).await;
        let id = insert_audio_with_transcript(&handler, "system", "the findable budget call").await;
        let resp = handler.handle(Request::Search {
            query: "budget".into(),
            limit: 10,
            offset: 0,
            filter: Some(chronicle_ipc::SearchFilter::AudioOnly),
        });
        let hits = match resp {
            Response::Search { ok: true, hits } => hits,
            other => panic!("expected Search response, got {other:?}"),
        };
        assert_eq!(hits.len(), 1);
        let h = &hits[0];
        assert_eq!(h.id, id);
        assert_eq!(h.source, chronicle_ipc::SearchHitSource::Audio);
        assert_eq!(h.timestamp_ms, 1_700_000_000_000);
        assert_eq!(h.end_timestamp_ms, Some(1_700_000_030_000));
        assert_eq!(h.audio_source.as_deref(), Some("system"));
        assert_eq!((&h.image_path, &h.display_id), (&None, &None));
        assert!(
            h.snippet.contains("<b>budget</b>"),
            "snippet: {}",
            h.snippet
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn search_sends_the_section_of_each_hit() {
        let (handler, _mic_rx, _mic_atom, _cap_rx, _cap_paused, _ss, _tcell, _dir) =
            handler_with_full_channels(8, true).await;
        insert_screenshot_at(&handler, "/tmp/findable.heif").await;
        insert_audio_with_transcript(&handler, "mic", "a marker that is findable").await;
        let sections = |query: &str| match handler.handle(Request::Search {
            query: query.into(),
            limit: 10,
            offset: 0,
            filter: Some(chronicle_ipc::SearchFilter::All),
        }) {
            Response::Search { ok: true, hits } => {
                hits.iter().map(|h| h.words_together).collect::<Vec<_>>()
            }
            other => panic!("expected Search response, got {other:?}"),
        };
        assert_eq!(sections("findable marker"), [Some(true), Some(false)]);
        assert_eq!(sections("findable"), [None, None]);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn search_without_filter_returns_screen_hits_only() {
        let (handler, _mic_rx, _mic_atom, _cap_rx, _cap_paused, _ss, _tcell, _dir) =
            handler_with_full_channels(8, true).await;
        insert_screenshot_at(&handler, "/tmp/findable.heif").await;
        insert_audio_with_transcript(&handler, "mic", "a findable spoken line").await;

        let search = |filter| match handler.handle(Request::Search {
            query: "findable".into(),
            limit: 10,
            offset: 0,
            filter,
        }) {
            Response::Search { ok: true, hits } => hits,
            other => panic!("expected Search response, got {other:?}"),
        };

        let all = search(Some(chronicle_ipc::SearchFilter::All));
        assert_eq!(all.len(), 2, "fixture premise: both rows match");

        let hits = search(None);
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].source, chronicle_ipc::SearchHitSource::Screen);

        let screen = search(Some(chronicle_ipc::SearchFilter::ScreenOnly));
        assert_eq!(screen.len(), 1);
        assert_eq!(screen[0].source, chronicle_ipc::SearchHitSource::Screen);

        let audio = search(Some(chronicle_ipc::SearchFilter::AudioOnly));
        assert_eq!(audio.len(), 1);
        assert_eq!(audio[0].source, chronicle_ipc::SearchHitSource::Audio);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn audio_hits_do_not_touch_media_counters() {
        let (handler, _mic_rx, _mic_atom, _cap_rx, _cap_paused, _ss, _tcell, _dir) =
            handler_with_full_channels(8, true).await;
        insert_audio_with_transcript(&handler, "mic", "findable spoken words").await;
        let resp = handler.handle(Request::Search {
            query: "findable".into(),
            limit: 10,
            offset: 0,
            filter: Some(chronicle_ipc::SearchFilter::AudioOnly),
        });
        let hits = match resp {
            Response::Search { hits, .. } => hits.len(),
            other => panic!("expected Search response, got {other:?}"),
        };
        assert_eq!(
            hits, 1,
            "fixture must match, or the counts below prove nothing"
        );
        let c = handler.counters.snapshot();
        assert_eq!(c.media_served, 0);
        assert_eq!(c.media_absent, 0);
    }

    /// Insert one audio row in the given transcription state. Returns its id.
    async fn insert_audio_at(
        handler: &DaemonHandler,
        start_timestamp: i64,
        transcript: Option<&str>,
        whisper_model: Option<&str>,
    ) -> i64 {
        handler
            .storage_for_test()
            .insert_audio_segment(chronicle_storage::AudioSegmentMetadata {
                start_timestamp,
                end_timestamp: start_timestamp + 30_000,
                source: "system".into(),
                audio_path: "/tmp/chr166.opus".into(),
                transcript: transcript.map(Into::into),
                whisper_model: whisper_model.map(Into::into),
                language: None,
            })
            .await
            .unwrap()
    }

    fn write_opus(dir: &std::path::Path, name: &str, seconds: usize) -> String {
        let path = dir.join("audio").join(name);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let samples = vec![0.05f32; 48_000 * seconds];
        chronicle_audio::OggOpusEncoder::new(64_000, opus::Application::Voip)
            .encode_to_file(&samples, &path)
            .unwrap();
        path.to_string_lossy().into_owned()
    }

    async fn insert_audio_file(handler: &DaemonHandler, start: i64, path: &str) -> i64 {
        handler
            .storage_for_test()
            .insert_audio_segment(chronicle_storage::AudioSegmentMetadata {
                start_timestamp: start,
                end_timestamp: start + 30_000,
                source: "system".into(),
                audio_path: path.into(),
                transcript: None,
                whisper_model: None,
                language: None,
            })
            .await
            .unwrap()
    }

    fn prepare(handler: &DaemonHandler, id: i64, start: i64) -> Response {
        handler.handle(Request::PreparePlayback {
            id,
            start_timestamp_ms: start,
        })
    }

    fn prepared_playback(resp: Response) -> Option<chronicle_ipc::Playback> {
        match resp {
            Response::PreparePlayback { ok, playback } => {
                assert!(ok);
                playback
            }
            other => panic!("expected PreparePlayback response, got {other:?}"),
        }
    }

    fn prepare_error(resp: Response) -> String {
        match resp {
            Response::Error { ok, code, message } => {
                assert!(!ok);
                assert_eq!(code, chronicle_ipc::ErrorCode::InvalidRequest);
                message
            }
            other => panic!("expected an error response, got {other:?}"),
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn prepare_playback_returns_an_existing_path_with_zero_offset() {
        let (handler, _mic_rx, _mic_atom, _cap_rx, _cap_paused, _ss, _tcell, dir) =
            handler_with_full_channels(8, true).await;
        let start = 1_700_000_000_000;
        let path = write_opus(dir.path(), "one.opus", 1);
        let id = insert_audio_file(&handler, start, &path).await;
        let p = prepared_playback(prepare(&handler, id, start)).expect("a playback");
        assert!(std::path::Path::new(&p.path).exists());
        assert!(
            p.path
                .ends_with(&format!("/playback-cache/{id}-{start}.wav"))
        );
        assert_eq!(p.start_offset_ms, 0);
        assert!((980..=1_020).contains(&p.duration_ms), "{}", p.duration_ms);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn prepare_playback_returns_none_for_a_different_start() {
        let (handler, _mic_rx, _mic_atom, _cap_rx, _cap_paused, _ss, _tcell, dir) =
            handler_with_full_channels(8, true).await;
        let start = 1_700_000_000_000;
        let path = write_opus(dir.path(), "one.opus", 1);
        let id = insert_audio_file(&handler, start, &path).await;
        assert_eq!(prepared_playback(prepare(&handler, id, start + 1)), None);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn prepare_playback_returns_none_for_a_reused_id_and_the_old_start() {
        let (handler, _mic_rx, _mic_atom, _cap_rx, _cap_paused, _ss, _tcell, _dir) =
            handler_with_full_channels(8, true).await;
        let storage = handler.storage_for_test();
        let id = insert_audio_at(&handler, 1_700_000_000_000, Some("old"), Some("base")).await;
        storage.set_config("retention_days", "1").await.unwrap();
        assert_eq!(
            storage
                .run_cleanup(chronicle_storage::test_support::trusted_reading(&storage).await)
                .await
                .unwrap()
                .audio_segments_deleted,
            1
        );
        let reused = insert_audio_at(&handler, 1_800_000_000_000, Some("new"), Some("base")).await;
        assert_eq!(reused, id, "fixture must reuse the id");
        assert_eq!(
            prepared_playback(prepare(&handler, id, 1_700_000_000_000)),
            None
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn prepare_playback_with_a_missing_opus_file_is_a_fixed_error() {
        let (handler, _mic_rx, _mic_atom, _cap_rx, _cap_paused, _ss, _tcell, dir) =
            handler_with_full_channels(8, true).await;
        let start = 1_700_000_000_000;
        let missing = dir.path().join("audio").join("gone.opus");
        let id = insert_audio_file(&handler, start, missing.to_str().unwrap()).await;
        assert_eq!(
            prepare_error(prepare(&handler, id, start)),
            "audio could not be prepared"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn prepare_playback_with_a_corrupt_opus_file_is_a_fixed_error() {
        let (handler, _mic_rx, _mic_atom, _cap_rx, _cap_paused, _ss, _tcell, dir) =
            handler_with_full_channels(8, true).await;
        let start = 1_700_000_000_000;
        let path = dir.path().join("audio").join("bad.opus");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, b"not opus").unwrap();
        let id = insert_audio_file(&handler, start, path.to_str().unwrap()).await;
        assert_eq!(
            prepare_error(prepare(&handler, id, start)),
            "audio could not be prepared"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_second_prepare_playback_returns_the_same_reply() {
        let (handler, _mic_rx, _mic_atom, _cap_rx, _cap_paused, _ss, _tcell, dir) =
            handler_with_full_channels(8, true).await;
        let start = 1_700_000_000_000;
        let path = write_opus(dir.path(), "one.opus", 1);
        let id = insert_audio_file(&handler, start, &path).await;
        assert_eq!(prepare(&handler, id, start), prepare(&handler, id, start));
    }

    /// The Opus path is in the stored row, and must not reach the reply.
    #[tokio::test(flavor = "multi_thread")]
    async fn prepare_playback_error_does_not_name_the_opus_path() {
        let (handler, _mic_rx, _mic_atom, _cap_rx, _cap_paused, _ss, _tcell, dir) =
            handler_with_full_channels(8, true).await;
        let start = 1_700_000_000_000;
        let missing = dir.path().join("audio").join("gone.opus");
        let p = missing.to_str().unwrap();
        let id = insert_audio_file(&handler, start, p).await;
        let message = prepare_error(prepare(&handler, id, start));
        assert!(!message.contains(p), "{message}");
    }

    /// A 440 Hz tone at 0.2, `seconds` long, continuing the phase from `skip`
    /// samples, written as Opus. The 1 rad offset keeps a whole-second start
    /// from landing on a zero crossing.
    fn write_tone(dir: &std::path::Path, name: &str, seconds: usize, skip: usize) -> String {
        let path = dir.join("audio").join(name);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let samples: Vec<f32> = (skip..skip + 48_000 * seconds)
            .map(|i| (i as f32 * 440.0 * std::f32::consts::TAU / 48_000.0 + 1.0).sin() * 0.2)
            .collect();
        chronicle_audio::OggOpusEncoder::new(64_000, opus::Application::Voip)
            .encode_to_file(&samples, &path)
            .unwrap();
        path.to_string_lossy().into_owned()
    }

    fn write_samples(dir: &std::path::Path, name: &str, samples: &[f32]) -> String {
        let path = dir.join("audio").join(name);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        chronicle_audio::OggOpusEncoder::new(64_000, opus::Application::Voip)
            .encode_to_file(samples, &path)
            .unwrap();
        path.to_string_lossy().into_owned()
    }

    fn prepare_range(handler: &DaemonHandler, from_ms: i64) -> Response {
        handler.handle(Request::PreparePlaybackRange { from_ms })
    }

    fn wav_samples(path: &str) -> Vec<f32> {
        std::fs::read(path).unwrap()[44..]
            .chunks(2)
            .map(|c| f32::from(i16::from_le_bytes([c[0], c[1]])) / 32_767.0)
            .collect()
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn prepare_playback_range_joins_real_segments_without_a_click() {
        let (handler, _mic_rx, _mic_atom, _cap_rx, _cap_paused, _ss, _tcell, dir) =
            handler_with_full_channels(8, true).await;
        let start = 1_700_000_000_000;
        let a = write_tone(dir.path(), "a.opus", 30, 0);
        let b = write_tone(dir.path(), "b.opus", 30, 48_000 * 30);
        insert_audio_file(&handler, start, &a).await;
        insert_audio_file(&handler, start + 30_000, &b).await;
        let Response::PreparePlaybackRange {
            ok: true,
            range: Some(r),
            ..
        } = prepare_range(&handler, start)
        else {
            panic!("expected a range");
        };
        assert_eq!(r.to_ms, start + 60_000);
        let x = wav_samples(&r.path);
        let edge = 30_000 * 48;
        let max_step = x[edge - 4_800..edge + 4_800]
            .windows(2)
            .map(|w| (w[1] - w[0]).abs())
            .fold(0.0f32, f32::max);
        assert!(max_step < 0.05, "step {max_step} at the boundary");
        for block in x[edge - 480..edge + 480].chunks(48) {
            assert!(rms(block) > 0.07, "a quiet 1 ms block at the join");
        }
        assert!(rms(&x[edge - 4_800..edge - 480]) > 0.1, "the tone plays");
    }

    fn rms(x: &[f32]) -> f32 {
        (x.iter().map(|v| v * v).sum::<f32>() / x.len() as f32).sqrt()
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn ranges_prepared_apart_join_with_no_gap_at_the_handoff() {
        let (handler, _mic_rx, _mic_atom, _cap_rx, _cap_paused, _ss, _tcell, dir) =
            handler_with_full_channels(8, true).await;
        let start = 1_700_000_000_000;
        for k in 0..3 {
            let p = write_tone(dir.path(), &format!("t{k}.opus"), 30, 48_000 * 30 * k);
            insert_audio_file(&handler, start + 30_000 * k as i64, &p).await;
        }
        let Response::PreparePlaybackRange {
            range: Some(r1), ..
        } = prepare_range(&handler, start)
        else {
            panic!("expected range 1");
        };
        let Response::PreparePlaybackRange {
            range: Some(r2), ..
        } = prepare_range(&handler, start + 60_000)
        else {
            panic!("expected range 2");
        };
        assert_eq!(r1.to_ms, start + 60_000);
        let (x1, x2) = (wav_samples(&r1.path), wav_samples(&r2.path));
        let mut joined = x1[x1.len() - 4_800..].to_vec();
        joined.extend_from_slice(&x2[..4_800]);
        let max_step = joined
            .windows(2)
            .map(|w| (w[1] - w[0]).abs())
            .fold(0.0f32, f32::max);
        assert!(max_step < 0.05, "step {max_step} at the handoff");
        for block in joined.chunks(48) {
            assert!(rms(block) > 0.07, "a quiet 1 ms block at the handoff");
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn prepare_playback_range_soft_speech_through_opus_does_not_stop() {
        let (handler, _mic_rx, _mic_atom, _cap_rx, _cap_paused, _ss, _tcell, dir) =
            handler_with_full_channels(8, true).await;
        let start = 1_700_000_000_000;
        let speech = chronicle_storage::playback_timeline::synth::soft_speech(120, -62.0, -45.0, 7);
        for (i, chunk) in speech.chunks(48_000 * 30).enumerate() {
            let p = write_samples(dir.path(), &format!("s{i}.opus"), chunk);
            insert_audio_file(&handler, start + i as i64 * 30_000, &p).await;
        }
        let Response::PreparePlaybackRange {
            range: Some(r),
            stop,
            ..
        } = prepare_range(&handler, start)
        else {
            panic!("expected a range");
        };
        assert_eq!(r.to_ms, start + 60_000);
        assert_eq!(stop, None);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn prepare_playback_range_with_no_audio_is_an_end_stop() {
        let (handler, _mic_rx, _mic_atom, _cap_rx, _cap_paused, _ss, _tcell, _dir) =
            handler_with_full_channels(8, true).await;
        let Response::PreparePlaybackRange {
            ok: true,
            range: None,
            run: None,
            stop: Some(stop),
        } = prepare_range(&handler, 1_700_000_000_000)
        else {
            panic!("expected an end stop");
        };
        assert_eq!(stop.kind, chronicle_ipc::PlaybackStopKind::End);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn prepare_playback_range_before_a_later_run_is_a_gap_stop_with_no_range() {
        let (handler, _mic_rx, _mic_atom, _cap_rx, _cap_paused, _ss, _tcell, dir) =
            handler_with_full_channels(8, true).await;
        let start = 1_700_000_000_000;
        let a = write_tone(dir.path(), "a.opus", 30, 0);
        insert_audio_file(&handler, start + 600_000, &a).await;
        let Response::PreparePlaybackRange {
            ok: true,
            range: None,
            run: None,
            stop: Some(stop),
        } = prepare_range(&handler, start)
        else {
            panic!("expected a gap stop with no range");
        };
        assert_eq!(stop.kind, chronicle_ipc::PlaybackStopKind::Gap);
        assert_eq!(stop.resume_at_ms, Some(start + 600_000));
        assert!(stop.resume_found);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_second_prepare_playback_range_returns_the_same_reply() {
        let (handler, _mic_rx, _mic_atom, _cap_rx, _cap_paused, _ss, _tcell, dir) =
            handler_with_full_channels(8, true).await;
        let start = 1_700_000_000_000;
        let a = write_tone(dir.path(), "a.opus", 30, 0);
        insert_audio_file(&handler, start, &a).await;
        let first = prepare_range(&handler, start);
        assert!(matches!(
            first,
            Response::PreparePlaybackRange {
                ok: true,
                range: Some(_),
                ..
            }
        ));
        assert_eq!(first, prepare_range(&handler, start));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn prepare_playback_range_error_is_fixed_and_names_no_path() {
        let (handler, _mic_rx, _mic_atom, _cap_rx, _cap_paused, _ss, _tcell, dir) =
            handler_with_full_channels(8, true).await;
        let start = 1_700_000_000_000;
        let bad = dir.path().join("audio").join("bad.opus");
        std::fs::create_dir_all(bad.parent().unwrap()).unwrap();
        std::fs::write(&bad, b"not opus").unwrap();
        insert_audio_file(&handler, start, bad.to_str().unwrap()).await;
        let message = prepare_error(prepare_range(&handler, start));
        assert_eq!(message, "audio could not be prepared");
        assert!(!message.contains(bad.to_str().unwrap()));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn prepare_playback_range_waits_for_a_requested_refresh() {
        let (handler, _id, start, _dir) = handler_with_a_row_and_no_refresh_runner().await;
        prepare_range(&handler, start);
        handler.on_connect();
        let target = handler.exclusion_refresh.target();
        let ui = Arc::clone(&handler.exclusion_refresh);
        let started = Instant::now();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(100)).await;
            ui.complete_through(target);
        });
        let resp = prepare_range(&handler, start);
        let elapsed = started.elapsed();
        assert!(matches!(
            resp,
            Response::PreparePlaybackRange { ok: true, .. }
        ));
        assert!(
            (Duration::from_millis(100)..UI_REFRESH_WAIT).contains(&elapsed),
            "{elapsed:?}"
        );
    }

    #[test]
    fn range_reply_carries_every_field_and_stop_kind() {
        use chronicle_ipc::{
            PlaybackRange, PlaybackRun, PlaybackSegment, PlaybackStop, PlaybackStopKind as W,
        };
        use chronicle_storage::playback_timeline::{Row, Run, Source, Stop, StopKind as K};
        for (kind, wire) in [(K::Gap, W::Gap), (K::Silence, W::Silence), (K::End, W::End)] {
            let reply = range_reply(chronicle_storage::PreparedRange {
                range: Some(chronicle_storage::RangeFile {
                    path: "/c/r.wav".into(),
                    from_ms: 10,
                    to_ms: 20,
                    segments: vec![Row {
                        id: 3,
                        start: 8,
                        end: 22,
                        source: Source::System,
                    }],
                }),
                run: Some(Run {
                    start: 5,
                    end: 30,
                    start_capped: false,
                    end_capped: true,
                }),
                stop: Some(Stop {
                    kind,
                    resume_at: Some(40),
                    resume_found: false,
                }),
            });
            assert_eq!(
                reply,
                Response::PreparePlaybackRange {
                    ok: true,
                    range: Some(PlaybackRange {
                        path: "/c/r.wav".into(),
                        from_ms: 10,
                        to_ms: 20,
                        segments: vec![PlaybackSegment {
                            id: 3,
                            start_ms: 8,
                            end_ms: 22,
                            source: "system".into(),
                        }],
                    }),
                    run: Some(PlaybackRun {
                        start_ms: 5,
                        end_ms: 30,
                    }),
                    stop: Some(PlaybackStop {
                        kind: wire,
                        resume_at_ms: Some(40),
                        resume_found: false,
                    }),
                }
            );
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "release-build timing; run by hand"]
    async fn range_miss_time_on_a_long_history() {
        let (handler, _mic_rx, _mic_atom, _cap_rx, _cap_paused, _ss, _tcell, dir) =
            handler_with_full_channels(8, true).await;
        let tone = write_tone(dir.path(), "tone.opus", 30, 0);
        let room = chronicle_storage::playback_timeline::synth::room;
        let quiet = write_samples(dir.path(), "quiet.opus", &room(30, -62.0, 1));
        let quiet_mic = write_samples(dir.path(), "quiet-mic.opus", &room(30, -62.0, 2));
        let day = 86_400_000i64;
        let t = 1_700_000_000_000i64;
        let db = handler.storage_for_test().base_dir().join("chronicle.db");
        let mut conn = rusqlite::Connection::open(db).unwrap();
        let tx = conn.transaction().unwrap();
        for i in 0..(30 * day / 30_000) {
            let start = t + i * 30_000;
            let quiet_stretch = (20 * day..20 * day + 900_000).contains(&(start - t));
            let path = if quiet_stretch { &quiet } else { &tone };
            tx.execute(
                "INSERT INTO audio_segments (start_timestamp, end_timestamp, source, audio_path) VALUES (?1, ?2, 'system', ?3)",
                rusqlite::params![start, start + 30_000, path],
            )
            .unwrap();
            let mic_day = (15 * day..16 * day).contains(&(start - t))
                || (19 * day..21 * day).contains(&(start - t));
            if mic_day {
                let mic_path = if quiet_stretch { &quiet_mic } else { &tone };
                tx.execute(
                    "INSERT INTO audio_segments (start_timestamp, end_timestamp, source, audio_path) VALUES (?1, ?2, 'mic', ?3)",
                    rusqlite::params![start + 7_000, start + 37_000, mic_path],
                )
                .unwrap();
            }
        }
        tx.commit().unwrap();
        for k in 0..3 {
            let from = t + 15 * day + 3_600_000 * (k + 1);
            let started = Instant::now();
            assert!(matches!(
                prepare_range(&handler, from),
                Response::PreparePlaybackRange { range: Some(_), .. }
            ));
            println!("range miss {k}: {} ms", started.elapsed().as_millis());
        }
        let started = Instant::now();
        let resp = prepare_range(&handler, t + 20 * day - 20_500);
        println!(
            "silence stop with resume scan: {} ms",
            started.elapsed().as_millis()
        );
        let Response::PreparePlaybackRange {
            range: Some(range),
            stop: Some(stop),
            ..
        } = resp
        else {
            panic!("expected a range and a stop");
        };
        assert_eq!(stop.kind, chronicle_ipc::PlaybackStopKind::Silence);
        assert!(!stop.resume_found);
        assert_eq!(
            stop.resume_at_ms,
            Some(range.to_ms + 600_000),
            "a full scan"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn prepare_playback_range_outside_the_clock_is_the_fixed_error() {
        let (handler, _mic_rx, _mic_atom, _cap_rx, _cap_paused, _ss, _tcell, _dir) =
            handler_with_full_channels(8, true).await;
        for from_ms in [-1, CLOCK_MS.end, i64::MIN, i64::MAX] {
            assert_eq!(
                prepare_error(prepare_range(&handler, from_ms)),
                "audio could not be prepared"
            );
        }
        assert!(matches!(
            prepare_range(&handler, CLOCK_MS.end - 1),
            Response::PreparePlaybackRange { ok: true, .. }
        ));
    }

    #[tokio::test]
    async fn on_connect_requests_an_exclusion_refresh() {
        let (handler, _mic_rx, _mic_atom, _cap_rx, _cap_paused, _ss, _tcell, _model_rx, _dir) =
            handler_with_full_channels_and_capture_ready(8, true, true).await;
        handler.on_connect();
        assert_eq!(handler.exclusion_refresh.target(), 1);
    }

    #[tokio::test]
    async fn run_exclusion_refresh_completes_everything_requested_before_it_ran() {
        let ui = ExclusionRefresh::new();
        ui.request();
        ui.request();
        run_exclusion_refresh(&ui, || async {}).await;
        assert_eq!(*ui.completed.borrow(), 2);
    }

    /// A handler with no refresh runner and a prepared 1 s row.
    async fn handler_with_a_row_and_no_refresh_runner()
    -> (DaemonHandler, i64, i64, tempfile::TempDir) {
        let (handler, _mic_rx, _mic_atom, _cap_rx, _cap_paused, _ss, _tcell, _model_rx, dir) =
            handler_with_full_channels_and_capture_ready(8, true, true).await;
        let start = 1_700_000_000_000;
        let path = write_opus(dir.path(), "one.opus", 1);
        let id = insert_audio_file(&handler, start, &path).await;
        (handler, id, start, dir)
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn prepare_playback_waits_for_a_requested_refresh() {
        let (handler, id, start, _dir) = handler_with_a_row_and_no_refresh_runner().await;
        prepare(&handler, id, start);
        handler.on_connect();
        let target = handler.exclusion_refresh.target();
        let ui = Arc::clone(&handler.exclusion_refresh);
        let started = Instant::now();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(100)).await;
            ui.complete_through(target);
        });
        let resp = prepare(&handler, id, start);
        let elapsed = started.elapsed();
        assert!(
            (Duration::from_millis(100)..UI_REFRESH_WAIT).contains(&elapsed),
            "{elapsed:?}"
        );
        assert!(prepared_playback(resp).is_some());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn prepare_playback_replies_after_a_refresh_timeout() {
        let (handler, id, start, _dir) = handler_with_a_row_and_no_refresh_runner().await;
        prepare(&handler, id, start);
        handler.on_connect();
        let started = Instant::now();
        let resp = prepare(&handler, id, start);
        let elapsed = started.elapsed();
        assert!(
            (Duration::from_millis(500)..=Duration::from_millis(1_500)).contains(&elapsed),
            "{elapsed:?}"
        );
        assert!(prepared_playback(resp).is_some());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn prepare_playback_does_not_wait_while_capture_is_off() {
        let (handler, _mic_rx, _mic_atom, _cap_rx, _cap_paused, _ss, _tcell, dir) =
            handler_with_full_channels(8, true).await;
        let start = 1_700_000_000_000;
        let path = write_opus(dir.path(), "one.opus", 1);
        let id = insert_audio_file(&handler, start, &path).await;
        prepare(&handler, id, start);
        handler.on_connect();
        let started = Instant::now();
        let resp = prepare(&handler, id, start);
        assert!(started.elapsed() < Duration::from_millis(100));
        assert!(prepared_playback(resp).is_some());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn prepare_playback_requests_a_refresh_while_no_ui_is_excluded() {
        let (handler, id, start, _dir) = handler_with_a_row_and_no_refresh_runner().await;
        prepare(&handler, id, start);
        *handler.capture_probe.lock().unwrap() = Some(probe_in(EngineState::Running));
        let started = Instant::now();
        let resp = prepare(&handler, id, start);
        assert!(started.elapsed() >= UI_REFRESH_WAIT);
        assert_eq!(handler.exclusion_refresh.target(), 1);
        assert!(prepared_playback(resp).is_some());
    }

    /// Clearing the flag on the installed probe stands in for a failed filter
    /// update, which the engine reports the same way as finding no UI.
    #[tokio::test(flavor = "multi_thread")]
    async fn prepare_playback_requests_a_refresh_after_a_failed_refresh() {
        let (handler, id, start, _dir) = handler_with_a_row_and_no_refresh_runner().await;
        prepare(&handler, id, start);
        let probe = probe_in(EngineState::Running);
        probe.ui_exclusion_known.store(true, Ordering::SeqCst);
        *handler.capture_probe.lock().unwrap() = Some(probe.clone());
        probe.ui_exclusion_known.store(false, Ordering::SeqCst);
        prepare(&handler, id, start);
        assert_eq!(handler.exclusion_refresh.target(), 1);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn prepare_playback_does_not_request_a_refresh_while_the_ui_is_excluded() {
        let (handler, id, start, _dir) = handler_with_a_row_and_no_refresh_runner().await;
        prepare(&handler, id, start);
        let probe = probe_in(EngineState::Running);
        probe.ui_exclusion_known.store(true, Ordering::SeqCst);
        *handler.capture_probe.lock().unwrap() = Some(probe);
        let started = Instant::now();
        let resp = prepare(&handler, id, start);
        assert!(started.elapsed() < Duration::from_millis(100));
        assert_eq!(handler.exclusion_refresh.target(), 0);
        assert!(prepared_playback(resp).is_some());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn prepare_playback_does_not_wait_without_a_requested_refresh() {
        let (handler, id, start, _dir) = handler_with_a_row_and_no_refresh_runner().await;
        prepare(&handler, id, start);
        let started = Instant::now();
        let resp = prepare(&handler, id, start);
        assert!(started.elapsed() < Duration::from_millis(100));
        assert!(prepared_playback(resp).is_some());
    }

    fn search_for(handler: &DaemonHandler, query: &str) {
        let resp = handler.handle(Request::Search {
            query: query.into(),
            limit: 50,
            offset: 0,
            filter: None,
        });
        assert!(matches!(resp, Response::Search { ok: true, .. }));
    }

    const PICTURE_AT: i64 = 1_700_000_000_000;

    fn one_line(lines: &[crate::test_log::Line], level: log::Level, needle: &str, text: &str) {
        let hits = crate::test_log::matching(lines, level, needle);
        assert_eq!(hits.len(), 1, "{lines:#?}");
        assert_eq!(hits[0].text, text);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn invalid_frame_requests_log_once_then_the_recovery() {
        let (handler, _dir) = handler_with_a_picture().await;
        let log = crate::test_log::start();
        for _ in 0..200 {
            handler.handle(frames_request(PICTURE_AT, PICTURE_AT + 1, -1));
        }
        handler.handle(frames_request(PICTURE_AT, PICTURE_AT + 1, 0));
        let lines = log.take();
        one_line(
            &lines,
            log::Level::Warn,
            "get_frames",
            &format!(
                "get_frames {PICTURE_AT}..{} step -1 is not valid",
                PICTURE_AT + 1
            ),
        );
        one_line(
            &lines,
            log::Level::Info,
            "get_frames works again",
            "get_frames works again after 200 failures",
        );
        crate::test_log::assert_no_path(&lines);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_lasting_timeline_failure_logs_once_then_its_recovery() {
        let (handler, dir) = handler_with_a_picture().await;
        let db = rusqlite::Connection::open(dir.path().join("chronicle.db")).unwrap();
        db.execute_batch("ALTER TABLE capture_spans RENAME TO hidden_spans")
            .unwrap();
        let log = crate::test_log::start();
        for _ in 0..200 {
            handler.handle(timeline_request(PICTURE_AT, PICTURE_AT + 1, false));
        }
        db.execute_batch("ALTER TABLE hidden_spans RENAME TO capture_spans")
            .unwrap();
        handler.handle(timeline_request(PICTURE_AT, PICTURE_AT + 1, false));
        let lines = log.take();
        one_line(
            &lines,
            log::Level::Warn,
            "get_screen_timeline",
            &format!(
                "get_screen_timeline {PICTURE_AT}..{} failed: Unknown",
                PICTURE_AT + 1
            ),
        );
        one_line(
            &lines,
            log::Level::Info,
            "get_screen_timeline works again",
            "get_screen_timeline works again after 200 failures",
        );
        crate::test_log::assert_no_path(&lines);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn invalid_timeline_requests_log_once() {
        let (handler, _dir) = handler_with_a_picture().await;
        let log = crate::test_log::start();
        for _ in 0..200 {
            handler.handle(timeline_request(PICTURE_AT + 1, PICTURE_AT, false));
        }
        handler.handle(timeline_request(PICTURE_AT, PICTURE_AT + 1, false));
        let lines = log.take();
        one_line(
            &lines,
            log::Level::Warn,
            "is not a valid range",
            &format!(
                "get_screen_timeline {}..{PICTURE_AT} is not a valid range",
                PICTURE_AT + 1
            ),
        );
        one_line(
            &lines,
            log::Level::Info,
            "get_screen_timeline works again",
            "get_screen_timeline works again after 200 failures",
        );
        crate::test_log::assert_no_path(&lines);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_lasting_playback_failure_logs_once_then_its_recovery() {
        let (handler, id, at, dir) = handler_with_a_row_and_no_refresh_runner().await;
        let request = || Request::PreparePlayback {
            id,
            start_timestamp_ms: at,
        };
        let db = rusqlite::Connection::open(dir.path().join("chronicle.db")).unwrap();
        db.execute_batch("ALTER TABLE audio_segments RENAME TO hidden_segments")
            .unwrap();
        let log = crate::test_log::start();
        for _ in 0..200 {
            handler.handle(request());
        }
        db.execute_batch("ALTER TABLE hidden_segments RENAME TO audio_segments")
            .unwrap();
        handler.handle(request());
        let lines = log.take();
        one_line(
            &lines,
            log::Level::Warn,
            "prepare_playback",
            &format!("prepare_playback {id} at {at} failed: Unknown"),
        );
        one_line(
            &lines,
            log::Level::Info,
            "prepare_playback works again",
            "prepare_playback works again after 200 failures",
        );
        crate::test_log::assert_no_path(&lines);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn playback_ranges_outside_the_clock_log_once_then_the_recovery() {
        let (handler, _dir) = handler_with_a_picture().await;
        let log = crate::test_log::start();
        for _ in 0..200 {
            handler.handle(Request::PreparePlaybackRange { from_ms: i64::MIN });
        }
        handler.handle(Request::PreparePlaybackRange {
            from_ms: PICTURE_AT,
        });
        let lines = log.take();
        one_line(
            &lines,
            log::Level::Warn,
            "prepare_playback_range",
            &format!("prepare_playback_range {} is outside the clock", i64::MIN),
        );
        one_line(
            &lines,
            log::Level::Info,
            "prepare_playback_range works again",
            "prepare_playback_range works again after 200 failures",
        );
        crate::test_log::assert_no_path(&lines);
    }

    /// One recovery line counts the invalid request with the storage failures,
    /// so both arms share a limiter.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_lasting_playback_range_failure_shares_a_limiter_with_invalid_ranges() {
        let (handler, dir) = handler_with_a_picture().await;
        let db = rusqlite::Connection::open(dir.path().join("chronicle.db")).unwrap();
        db.execute_batch("ALTER TABLE audio_segments RENAME TO hidden_segments")
            .unwrap();
        let log = crate::test_log::start();
        for _ in 0..200 {
            handler.handle(Request::PreparePlaybackRange {
                from_ms: PICTURE_AT,
            });
        }
        handler.handle(Request::PreparePlaybackRange { from_ms: i64::MIN });
        db.execute_batch("ALTER TABLE hidden_segments RENAME TO audio_segments")
            .unwrap();
        handler.handle(Request::PreparePlaybackRange {
            from_ms: PICTURE_AT,
        });
        let lines = log.take();
        one_line(
            &lines,
            log::Level::Warn,
            "prepare_playback_range",
            &format!("prepare_playback_range {PICTURE_AT} failed: Unknown"),
        );
        one_line(
            &lines,
            log::Level::Info,
            "prepare_playback_range works again",
            "prepare_playback_range works again after 201 failures",
        );
        crate::test_log::assert_no_path(&lines);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_lasting_frames_failure_shares_a_limiter_with_invalid_frames() {
        let (handler, dir) = handler_with_a_picture().await;
        let db = rusqlite::Connection::open(dir.path().join("chronicle.db")).unwrap();
        db.execute_batch("ALTER TABLE screenshots RENAME TO hidden_shots")
            .unwrap();
        let log = crate::test_log::start();
        for _ in 0..200 {
            handler.handle(frames_request(PICTURE_AT, PICTURE_AT + 1, 0));
        }
        handler.handle(frames_request(PICTURE_AT, PICTURE_AT + 1, -1));
        db.execute_batch("ALTER TABLE hidden_shots RENAME TO screenshots")
            .unwrap();
        handler.handle(frames_request(PICTURE_AT, PICTURE_AT + 1, 0));
        let lines = log.take();
        one_line(
            &lines,
            log::Level::Warn,
            "get_frames",
            &format!(
                "get_frames {PICTURE_AT}..{} failed: Unknown",
                PICTURE_AT + 1
            ),
        );
        one_line(
            &lines,
            log::Level::Info,
            "get_frames works again",
            "get_frames works again after 201 failures",
        );
        crate::test_log::assert_no_path(&lines);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn slow_exclusion_refreshes_log_once_then_the_recovery() {
        let (handler, _id, _start, _dir) = handler_with_a_row_and_no_refresh_runner().await;
        *handler.capture_probe.lock().unwrap() = Some(probe_in(EngineState::Running));
        let log = crate::test_log::start();
        for _ in 0..3 {
            handler.wait_for_ui_exclusion();
        }
        *handler.capture_probe.lock().unwrap() = None;
        handler
            .exclusion_refresh
            .complete_through(handler.exclusion_refresh.target());
        handler.wait_for_ui_exclusion();
        let lines = log.take();
        one_line(
            &lines,
            log::Level::Warn,
            "exclusion refresh took over 500 ms",
            "exclusion refresh took over 500 ms; going on anyway",
        );
        one_line(
            &lines,
            log::Level::Info,
            "exclusion refreshes finish in time again",
            "exclusion refreshes finish in time again after 3 failures",
        );
        crate::test_log::assert_no_path(&lines);
    }

    /// A store with one stored picture on display "7" and one paused span.
    async fn handler_with_a_picture() -> (DaemonHandler, tempfile::TempDir) {
        let (handler, _id, _start, dir) = handler_with_a_row_and_no_refresh_runner().await;
        let storage = handler.storage_for_test();
        storage
            .insert_screenshot(chronicle_storage::ScreenshotMetadata {
                timestamp: PICTURE_AT,
                display_id: "7".into(),
                app_name: Some("App".into()),
                app_bundle_id: None,
                window_title: Some("Window".into()),
                image_path: "/nowhere/a.heif".into(),
                ocr_text: Some("kettle".into()),
                phash: None,
                resolution: None,
                media_offset_ms: None,
                ocr_still_path: None,
                ocr_skipped: false,
            })
            .await
            .unwrap();
        storage
            .write_capture_spans(vec![chronicle_storage::SpanWrite {
                id: None,
                display_id: "7".into(),
                start: PICTURE_AT,
                end: PICTURE_AT + 60_000,
                reason: Some(chronicle_storage::screen_timeline::EndReason::Paused),
            }])
            .await
            .unwrap();
        (handler, dir)
    }

    fn timeline_request(from_ms: i64, to_ms: i64, opening: bool) -> Request {
        Request::GetScreenTimeline {
            from_ms,
            to_ms,
            opening,
        }
    }

    fn frames_request(from_ms: i64, to_ms: i64, step_ms: i64) -> Request {
        Request::GetFrames {
            display_id: "7".into(),
            from_ms,
            to_ms,
            step_ms,
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn get_screen_timeline_sends_a_breaks_true_start_and_its_reason() {
        let (handler, _dir) = handler_with_a_picture().await;
        let (from, to) = (PICTURE_AT + 100_000, PICTURE_AT + 200_000);
        let resp = handler.handle(timeline_request(from, to, false));
        let Response::GetScreenTimeline { ok: true, timeline } = resp else {
            panic!("expected a timeline, got {resp:?}");
        };
        let display = &timeline.displays[0];
        assert_eq!(display.display_id, "7");
        assert_eq!(display.newest_picture_ms, Some(PICTURE_AT));
        assert!(display.recorded.is_empty());
        assert_eq!(
            display.breaks,
            [chronicle_ipc::RecordingBreak {
                start_ms: Some(PICTURE_AT + 60_000),
                end_ms: None,
                reasons: vec![chronicle_ipc::BreakPart {
                    from_ms: from,
                    to_ms: to,
                    reason: Some(chronicle_ipc::BreakReason::Paused),
                }],
            }]
        );
        assert_eq!(timeline.previous_run_end_ms, Some(PICTURE_AT + 60_000));
        assert_eq!(timeline.oldest_ms, Some(PICTURE_AT));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn get_frames_sends_the_file_and_the_time_it_stands_for() {
        let (handler, _dir) = handler_with_a_picture().await;
        for (step, shown_to) in [(0, 60_000), (20_000, 20_000)] {
            let resp = handler.handle(frames_request(PICTURE_AT, PICTURE_AT + 10_000, step));
            let Response::GetFrames {
                ok: true,
                frames,
                complete_to_ms,
                more: false,
            } = resp
            else {
                panic!("expected frames, got {resp:?}");
            };
            assert_eq!(complete_to_ms, PICTURE_AT + 10_000);
            assert_eq!(frames.len(), 1);
            let f = &frames[0];
            assert_eq!((f.path.as_str(), f.media_offset_ms), ("/nowhere/a.heif", 0));
            assert_eq!(f.captured_at_ms, PICTURE_AT);
            assert_eq!(
                (f.shown_from_ms, f.shown_to_ms),
                (PICTURE_AT, PICTURE_AT + shown_to)
            );
            assert_eq!(f.app_name.as_deref(), Some("App"));
        }
        assert_eq!(handler.counters.snapshot().media_served, 0);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn an_empty_store_has_a_timeline_with_nothing_in_it() {
        let (handler, _mic_rx, _mic_atom, _cap_rx, _cap_paused, _ss, _tcell, _dir) =
            handler_with_full_channels(8, true).await;
        let resp = handler.handle(timeline_request(PICTURE_AT, PICTURE_AT + 1_000, false));
        let expected = chronicle_ipc::ScreenTimeline {
            complete_to_ms: PICTURE_AT + 1_000,
            more: false,
            displays: vec![],
            runs: vec![],
            previous_run_end_ms: None,
            next_run_start_ms: None,
            oldest_ms: None,
            newest_ms: None,
        };
        assert_eq!(
            resp,
            Response::GetScreenTimeline {
                ok: true,
                timeline: expected
            }
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_range_past_now_is_short_but_not_cut() {
        let (handler, _dir) = handler_with_a_picture().await;
        let now = chrono::Utc::now().timestamp_millis();
        let end = now + 3_600_000;
        for step in [0, 60_000] {
            let resp = handler.handle(frames_request(now - 1_000, end, step));
            let Response::GetFrames {
                complete_to_ms,
                more,
                ..
            } = resp
            else {
                panic!("expected frames");
            };
            assert!((now..end).contains(&complete_to_ms) && !more, "step {step}");
        }
        let resp = handler.handle(timeline_request(now - 1_000, end, false));
        let Response::GetScreenTimeline { timeline: t, .. } = resp else {
            panic!("expected a timeline");
        };
        assert!((now..end).contains(&t.complete_to_ms) && !t.more);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn get_frames_for_an_unknown_display_is_empty() {
        let (handler, _dir) = handler_with_a_picture().await;
        let resp = handler.handle(Request::GetFrames {
            display_id: "8".into(),
            from_ms: PICTURE_AT,
            to_ms: PICTURE_AT + 1,
            step_ms: 0,
        });
        assert!(
            matches!(&resp, Response::GetFrames { ok: true, frames, .. } if frames.is_empty()),
            "{resp:?}"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn screen_requests_accept_24_hours_and_no_more() {
        const DAY: i64 = 86_400_000;
        let (handler, _dir) = handler_with_a_picture().await;
        let t = PICTURE_AT;
        let last = CLOCK_MS.end - 1;
        for (from, to, valid) in [
            (t, t + DAY, true),
            (t, t + DAY + 1, false),
            (t, t, false),
            (t, t - 1, false),
            (0, 1, true),
            (-1, 1, false),
            (last - 1, last, true),
            (last, last + 1, false),
            (i64::MIN, i64::MAX, false),
        ] {
            for request in [
                timeline_request(from, to, false),
                frames_request(from, to, 0),
            ] {
                let resp = handler.handle(request);
                assert_eq!(resp != screen_failed(), valid, "{from}..{to}: {resp:?}");
            }
        }
        for (step, valid) in [(-1, false), (DAY, true), (DAY + 1, false)] {
            let resp = handler.handle(frames_request(t, t + 1, step));
            assert_eq!(resp != screen_failed(), valid, "step {step}: {resp:?}");
        }
    }

    /// Adds rows straight to the store, many at a time.
    fn seed(dir: &tempfile::TempDir, sql: &str) {
        let db = rusqlite::Connection::open(dir.path().join("chronicle.db")).unwrap();
        db.execute_batch(sql).unwrap();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn frames_with_the_longest_names_come_in_parts_that_fit() {
        let (handler, dir) = handler_with_a_picture().await;
        // Every character of a name takes six bytes of JSON, the most there is.
        seed(
            &dir,
            &format!(
                "WITH RECURSIVE n(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM n WHERE n < 300)
                 INSERT INTO screenshots
                     (timestamp, display_id, app_name, window_title, image_path)
                 SELECT {PICTURE_AT} + n * 100, '7', replace(hex(zeroblob(1000)), '0', char(1)),
                        replace(hex(zeroblob(1000)), '0', char(1)), '/b'
                 FROM n;"
            ),
        );
        let end = PICTURE_AT + 60_000;
        let (mut from, mut ids, mut parts) = (PICTURE_AT, Vec::new(), 0);
        while from < end {
            let resp = handler.handle(frames_request(from, end, 0));
            assert!(json_len(serde_json::to_vec(&resp)) <= MAX_SCREEN_REPLY);
            let Response::GetFrames {
                frames,
                complete_to_ms,
                more,
                ..
            } = resp
            else {
                panic!("expected frames");
            };
            assert_eq!(more, complete_to_ms < end);
            assert_eq!(frames.last().unwrap().shown_to_ms, complete_to_ms);
            assert!(complete_to_ms > from, "every part moves on");
            assert!(frames.iter().all(|f| f.shown_from_ms >= from), "no repeats");
            for f in frames.iter().filter(|f| f.path == "/b") {
                for name in [&f.app_name, &f.window_title] {
                    let length = name.as_ref().map(|n| n.chars().count());
                    assert_eq!(length, Some(MAX_TITLE_CHARS));
                }
            }
            ids.extend(frames.iter().map(|f| f.screenshot_id));
            from = complete_to_ms;
            parts += 1;
        }
        assert_eq!(ids.len(), 301);
        assert!(ids.is_sorted());
        assert!(
            parts > 1,
            "the titles were meant to fill more than one reply"
        );
    }

    #[test]
    fn one_frame_goes_out_even_past_the_limit() {
        let frame = |id| chronicle_storage::Frame {
            screenshot_id: id,
            path: "x".repeat(MAX_SCREEN_REPLY),
            shown_from: id,
            shown_to: id + 1,
            captured_at: id,
            app_name: None,
            window_title: Some("é".repeat(5_000)),
        };
        let resp = frames_reply(chronicle_storage::Frames {
            frames: vec![frame(1), frame(2)],
            complete_to: 9,
            more: false,
        });
        let Response::GetFrames {
            frames,
            complete_to_ms,
            more,
            ..
        } = resp
        else {
            panic!("expected frames");
        };
        assert_eq!((frames.len(), complete_to_ms, more), (1, 2, true));
        let title = frames[0].window_title.as_ref().unwrap();
        assert_eq!(title.chars().count(), MAX_TITLE_CHARS);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_day_of_short_spans_comes_in_parts_that_fit() {
        const DAY: i64 = 86_400_000;
        let (handler, dir) = handler_with_a_picture().await;
        // Two displays, stopped for 6 s in every 15 s, at different times. The
        // breaks of display 8 have no reason, so they follow display 7.
        seed(
            &dir,
            &format!(
                "DELETE FROM capture_spans;
                 WITH RECURSIVE n(n) AS (SELECT 0 UNION ALL SELECT n + 1 FROM n WHERE n < 5759)
                 INSERT INTO capture_spans (display_id, start_timestamp, end_timestamp, end_reason)
                 SELECT '7', {PICTURE_AT} + n * 15000, {PICTURE_AT} + n * 15000 + 9000, 'clock_changed'
                 FROM n
                 UNION ALL
                 SELECT '8', {PICTURE_AT} + n * 15000 + 3000, {PICTURE_AT} + n * 15000 + 12000, NULL
                 FROM n;"
            ),
        );
        let whole = handler
            .storage_for_test()
            .screen_timeline(PICTURE_AT, PICTURE_AT + DAY, CAPTURE_INTERVAL_MS)
            .await
            .unwrap();
        let end = PICTURE_AT + DAY;
        let (mut from, mut parts) = (PICTURE_AT, 0);
        let mut recorded = [Vec::new(), Vec::new()];
        let mut reasons = [Vec::new(), Vec::new()];
        while from < end {
            let resp = handler.handle(timeline_request(from, end, false));
            assert!(json_len(serde_json::to_vec(&resp)) <= MAX_SCREEN_REPLY);
            let Response::GetScreenTimeline { timeline: t, .. } = resp else {
                panic!("expected a timeline");
            };
            assert!(t.complete_to_ms > from, "every part moves on");
            assert_eq!(t.more, t.complete_to_ms < end);
            for (i, d) in t.displays.into_iter().enumerate() {
                recorded[i].extend(d.recorded.iter().map(|r| (r.from_ms, r.to_ms)));
                for b in d.breaks {
                    reasons[i].extend(b.reasons.iter().map(|p| (p.from_ms, p.to_ms, p.reason)));
                }
            }
            from = t.complete_to_ms;
            parts += 1;
        }
        assert!(
            parts > 1,
            "the spans were meant to fill more than one reply"
        );
        for (i, d) in whole.displays.iter().enumerate() {
            let time = |v: &[(i64, i64)]| v.iter().map(|(a, b)| b - a).sum::<i64>();
            assert_eq!(time(&recorded[i]), time(&d.recorded), "display {i}");
            let held: Vec<(i64, i64)> = reasons[i].iter().map(|&(a, b, _)| (a, b)).collect();
            assert_eq!(time(&held) + time(&recorded[i]), DAY, "display {i}");
            let parts: Vec<_> = d.breaks.iter().flat_map(|b| &b.parts).collect();
            for (from, to, reason) in &reasons[i] {
                let p = parts[parts.partition_point(|p| p.to <= *from)];
                assert!(p.from <= *from && *to <= p.to, "display {i}: {from}..{to}");
                assert_eq!(p.reason.map(wire_reason), *reason, "display {i}: {from}");
            }
        }
    }

    /// NFR 2. Not a check. It prints the time of whole requests and their JSON.
    /// The store was just written, so its pages are likely in memory. It needs
    /// about 5 GB of temp space. Run it alone:
    ///   cargo test --release -p chronicle-daemon --bin chronicle-daemon -- \
    ///     --ignored --exact ipc_handler::tests::measure_screen_requests --nocapture
    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "measurement, not a check"]
    async fn measure_screen_requests() {
        const DAY: i64 = 86_400_000;
        const DAYS: i64 = 35;
        const PER_DAY: i64 = 21_429;
        let (handler, dir) = handler_with_a_picture().await;
        // The first half of the days has no spans.
        let first = PICTURE_AT + DAY;
        let since = first + DAYS / 2 * DAY;
        seed(
            &dir,
            &format!(
                "DROP TRIGGER screenshots_ai;
                 UPDATE config SET value = '{since}' WHERE key = 'spans_since';
                 BEGIN;
                 WITH RECURSIVE d(d) AS (SELECT 0 UNION ALL SELECT d + 1 FROM d WHERE d < {DAYS} - 1),
                      n(n) AS (SELECT 0 UNION ALL SELECT n + 1 FROM n WHERE n < {PER_DAY} - 1)
                 INSERT INTO screenshots
                     (timestamp, display_id, app_name, window_title, image_path, ocr_text)
                 SELECT {first} + d * {DAY} + n * 2000, x.id, 'Application', 'A window title',
                        '/Users/someone/Library/Group Containers/x/screenshots/2026/12/24/' || d || n,
                        printf('%01000d', n)
                 FROM d, n, (SELECT '1' AS id UNION SELECT '2') x;
                 WITH RECURSIVE n(n) AS (SELECT 0 UNION ALL SELECT n + 1 FROM n WHERE n < 4999)
                 INSERT INTO capture_spans (display_id, start_timestamp, end_timestamp, end_reason)
                 SELECT x.id, {since} + n * 302400, {since} + n * 302400 + 250000, 'paused'
                 FROM n, (SELECT '1' AS id UNION SELECT '2') x;
                 WITH RECURSIVE n(n) AS (SELECT 0 UNION ALL SELECT n + 1 FROM n WHERE n < 99999)
                 INSERT INTO audio_segments (start_timestamp, end_timestamp, source, audio_path)
                 SELECT {first} + n * 30000, {first} + n * 30000 + 30000, 'system', '/a' FROM n;
                 COMMIT;"
            ),
        );
        let time = |what: &str, length: i64, request: &dyn Fn(i64, i64) -> Request| {
            const RUNS: i64 = 200;
            let mut ms: Vec<f64> = (0..RUNS)
                .map(|i| {
                    // Pictures fill the first 11.9 hours of a day.
                    let from = if length < DAY {
                        first + i % DAYS * DAY + i * (11 * 3_600_000 / RUNS)
                    } else {
                        first + i * ((DAYS * DAY - length) / RUNS)
                    };
                    let start = std::time::Instant::now();
                    let resp = handler.handle(request(from, from + length));
                    let json = serde_json::to_vec(&resp).unwrap();
                    let took = start.elapsed().as_secs_f64() * 1_000.0;
                    assert!(json.starts_with(br#"{"type":"get_"#));
                    took
                })
                .collect();
            ms.sort_by(f64::total_cmp);
            println!("{what}: median {:.1} ms, p95 {:.1} ms", ms[100], ms[190]);
        };
        let frames = |step_ms: i64| {
            move |from_ms, to_ms| Request::GetFrames {
                display_id: "1".into(),
                from_ms,
                to_ms,
                step_ms,
            }
        };
        let resp = handler.handle(frames(0)(first, first + 1_200_000));
        assert!(
            matches!(&resp, Response::GetFrames { frames, .. } if frames.len() == 600),
            "20 minutes were meant to hold 600 pictures"
        );
        time("timeline, 24 h", DAY, &|a, b| timeline_request(a, b, false));
        time("frames, 1 min, every picture", 60_000, &frames(0));
        time("frames, 20 min, every picture", 1_200_000, &frames(0));
        time("frames, 24 h, 150 s steps", DAY, &frames(150_000));
        // Every day gets enough breaks that a day no longer fits one reply.
        seed(
            &dir,
            &format!(
                "WITH RECURSIVE n(n) AS (SELECT 0 UNION ALL SELECT n + 1 FROM n WHERE n < 151199)
                 INSERT INTO capture_spans (display_id, start_timestamp, end_timestamp, end_reason)
                 SELECT '3', {first} + n * 20000, {first} + n * 20000 + 10000, 'locked' FROM n;"
            ),
        );
        let resp = handler.handle(timeline_request(first, first + DAY, false));
        assert!(
            matches!(&resp, Response::GetScreenTimeline { timeline, .. } if timeline.more),
            "a day was meant to be cut"
        );
        time("timeline, 24 h, cut to fit", DAY, &|a, b| {
            timeline_request(a, b, false)
        });
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_failed_screen_request_sends_the_fixed_message() {
        let (handler, dir) = handler_with_a_picture().await;
        let db = rusqlite::Connection::open(dir.path().join("chronicle.db")).unwrap();
        db.execute_batch("DROP TABLE capture_spans").unwrap();
        for request in [
            timeline_request(PICTURE_AT, PICTURE_AT + 1, false),
            frames_request(PICTURE_AT, PICTURE_AT + 1, 0),
        ] {
            assert_eq!(handler.handle(request), screen_failed());
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn only_an_opening_player_waits_for_the_exclusion() {
        let (handler, _dir) = handler_with_a_picture().await;
        *handler.capture_probe.lock().unwrap() = Some(probe_in(EngineState::Running));
        let timed = |request: Request| {
            let started = Instant::now();
            assert_ne!(handler.handle(request), screen_failed());
            (started.elapsed(), handler.exclusion_refresh.target())
        };
        let (t, end) = (PICTURE_AT, PICTURE_AT + 1);
        let (took, asked) = timed(frames_request(t, end, 0));
        assert!(took < UI_REFRESH_WAIT);
        assert_eq!(asked, 0, "frames ask for no lookup");
        let (took, asked) = timed(timeline_request(t, end, false));
        assert!(took < UI_REFRESH_WAIT);
        assert_eq!(asked, 1, "a timeline asks and does not wait");
        // Nothing runs the lookup, so the wait goes to its limit.
        let (took, asked) = timed(timeline_request(t, end, true));
        assert!(took >= UI_REFRESH_WAIT);
        assert_eq!(asked, 2);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_screen_hit_names_its_display() {
        let (handler, _dir) = handler_with_a_picture().await;
        let resp = handler.handle(Request::Search {
            query: "kettle".into(),
            limit: 10,
            offset: 0,
            filter: None,
        });
        let Response::Search { hits, .. } = resp else {
            panic!("expected Search response, got {resp:?}");
        };
        assert_eq!(hits[0].display_id.as_deref(), Some("7"));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn search_requests_a_refresh_and_does_not_wait_while_no_ui_is_excluded() {
        let (handler, _id, _start, _dir) = handler_with_a_row_and_no_refresh_runner().await;
        *handler.capture_probe.lock().unwrap() = Some(probe_in(EngineState::Running));
        search_for(&handler, "  ");
        assert_eq!(handler.exclusion_refresh.target(), 0);
        let started = Instant::now();
        search_for(&handler, "kettle");
        assert!(started.elapsed() < UI_REFRESH_WAIT);
        assert_eq!(handler.exclusion_refresh.target(), 1);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn search_does_not_request_a_refresh_while_the_ui_is_excluded() {
        let (handler, _id, _start, _dir) = handler_with_a_row_and_no_refresh_runner().await;
        let probe = probe_in(EngineState::Running);
        probe.ui_exclusion_known.store(true, Ordering::SeqCst);
        *handler.capture_probe.lock().unwrap() = Some(probe);
        search_for(&handler, "kettle");
        assert_eq!(handler.exclusion_refresh.target(), 0);
    }

    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "timing; run in release by hand"]
    async fn prepare_playback_miss_time_for_a_30_second_segment() {
        let (handler, _mic_rx, _mic_atom, _cap_rx, _cap_paused, _ss, _tcell, dir) =
            handler_with_full_channels(8, true).await;
        let path = write_opus(dir.path(), "thirty.opus", 30);
        let id = insert_audio_file(&handler, 1_700_000_000_000, &path).await;
        let started = std::time::Instant::now();
        let resp = prepare(&handler, id, 1_700_000_000_000);
        let elapsed = started.elapsed();
        assert!(matches!(
            resp,
            Response::PreparePlayback {
                playback: Some(_),
                ..
            }
        ));
        println!("prepare_playback miss for 30 s: {elapsed:?}");
        assert!(elapsed < std::time::Duration::from_millis(250));
    }

    fn fetch_audio(handler: &DaemonHandler, id: i64) -> Option<chronicle_ipc::AudioSegmentDetail> {
        match handler.handle(Request::GetAudioSegment { id }) {
            Response::GetAudioSegment { ok, segment } => {
                assert!(ok);
                segment
            }
            other => panic!("expected GetAudioSegment response, got {other:?}"),
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn get_audio_segment_transcribed_row_copies_every_field() {
        let (handler, _mic_rx, _mic_atom, _cap_rx, _cap_paused, _ss, _tcell, _dir) =
            handler_with_full_channels(8, true).await;
        let id = insert_audio_at(
            &handler,
            1_700_000_000_000,
            Some("hello world"),
            Some("base"),
        )
        .await;

        let seg = fetch_audio(&handler, id).expect("the inserted row");
        assert_eq!(seg.id, id);
        assert_eq!(seg.start_timestamp_ms, 1_700_000_000_000);
        assert_eq!(seg.end_timestamp_ms, 1_700_000_030_000);
        assert_eq!(seg.source, "system");
        assert_eq!(seg.transcript.as_deref(), Some("hello world"));
        assert!(seg.transcribed);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn get_audio_segment_pending_row_is_not_transcribed() {
        let (handler, _mic_rx, _mic_atom, _cap_rx, _cap_paused, _ss, _tcell, _dir) =
            handler_with_full_channels(8, true).await;
        let id = insert_audio_at(&handler, 1_700_000_000_000, None, None).await;

        let seg = fetch_audio(&handler, id).expect("the inserted row");
        assert!(seg.transcript.is_none());
        assert!(!seg.transcribed);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn get_audio_segment_no_speech_row_is_transcribed_without_text() {
        let (handler, _mic_rx, _mic_atom, _cap_rx, _cap_paused, _ss, _tcell, _dir) =
            handler_with_full_channels(8, true).await;
        let id = insert_audio_at(&handler, 1_700_000_000_000, None, Some("base")).await;

        let seg = fetch_audio(&handler, id).expect("the inserted row");
        assert!(seg.transcript.is_none());
        assert!(seg.transcribed);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn get_audio_segment_text_without_model_is_transcribed() {
        let (handler, _mic_rx, _mic_atom, _cap_rx, _cap_paused, _ss, _tcell, dir) =
            handler_with_full_channels(8, true).await;
        let conn = rusqlite::Connection::open(dir.path().join("chronicle.db")).unwrap();
        conn.execute(
            "INSERT INTO audio_segments (start_timestamp, end_timestamp, source, audio_path, transcript) \
             VALUES (1700000000000, 1700000030000, 'system', '/tmp/chr166.opus', 'hello')",
            [],
        )
        .unwrap();
        let id = conn.last_insert_rowid();

        let seg = fetch_audio(&handler, id).expect("the inserted row");
        assert_eq!(seg.transcript.as_deref(), Some("hello"));
        assert!(seg.transcribed);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn get_audio_segment_storage_error_returns_invalid_request() {
        let (handler, _mic_rx, _mic_atom, _cap_rx, _cap_paused, _ss, _tcell, dir) =
            handler_with_full_channels(8, true).await;
        let conn = rusqlite::Connection::open(dir.path().join("chronicle.db")).unwrap();
        conn.execute("DROP TABLE audio_segments", []).unwrap();

        match handler.handle(Request::GetAudioSegment { id: 1 }) {
            Response::Error { ok, code, message } => {
                assert!(!ok);
                assert_eq!(code, chronicle_ipc::ErrorCode::InvalidRequest);
                assert!(
                    message.starts_with("get_audio_segment failed: database error: "),
                    "{message}"
                );
            }
            other => panic!("expected Error response, got {other:?}"),
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn get_audio_segment_unknown_id_returns_none() {
        let (handler, _mic_rx, _mic_atom, _cap_rx, _cap_paused, _ss, _tcell, _dir) =
            handler_with_full_channels(8, true).await;
        assert!(fetch_audio(&handler, 999_999).is_none());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn get_audio_segment_returns_none_after_retention_deletes_the_row() {
        let (handler, _mic_rx, _mic_atom, _cap_rx, _cap_paused, _ss, _tcell, _dir) =
            handler_with_full_channels(8, true).await;
        let storage = handler.storage_for_test();
        let id = insert_audio_at(&handler, 1_700_000_000_000, Some("old"), Some("base")).await;
        storage.set_config("retention_days", "1").await.unwrap();
        assert_eq!(
            storage
                .run_cleanup(chronicle_storage::test_support::trusted_reading(&storage).await)
                .await
                .unwrap()
                .audio_segments_deleted,
            1
        );

        assert!(fetch_audio(&handler, id).is_none());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn get_audio_segment_reused_id_returns_the_new_recording() {
        let (handler, _mic_rx, _mic_atom, _cap_rx, _cap_paused, _ss, _tcell, _dir) =
            handler_with_full_channels(8, true).await;
        let storage = handler.storage_for_test();
        let id = insert_audio_at(&handler, 1_700_000_000_000, Some("old"), Some("base")).await;
        storage.set_config("retention_days", "1").await.unwrap();
        assert_eq!(
            storage
                .run_cleanup(chronicle_storage::test_support::trusted_reading(&storage).await)
                .await
                .unwrap()
                .audio_segments_deleted,
            1
        );
        let reused = insert_audio_at(&handler, 1_800_000_000_000, Some("new"), Some("base")).await;
        assert_eq!(reused, id, "fixture must reuse the id");

        let seg = fetch_audio(&handler, id).expect("the new row");
        assert_eq!(seg.start_timestamp_ms, 1_800_000_000_000);
        assert_eq!(seg.transcript.as_deref(), Some("new"));
    }

    /// Like [`handler_with_full_channels`] but also accepts a `capture_ready`
    /// flag so tests can simulate the pre-startup state where the main loop has
    /// not yet begun draining `capture_tx`.
    ///
    /// Returns the backing `TempDir` so the caller can hold it for the test's
    /// scope. Dropping it cleans up the storage directory; previously the
    /// helper called `dir.keep()` and leaked one tempdir per test run.
    async fn handler_with_full_channels_and_capture_ready(
        capacity: usize,
        mic_ready: bool,
        capture_ready: bool,
    ) -> (
        DaemonHandler,
        tokio::sync::mpsc::Receiver<MicCommand>,
        Arc<std::sync::atomic::AtomicU8>,
        tokio::sync::mpsc::Receiver<CaptureCommand>,
        Arc<AtomicBool>,
        Arc<ArcSwap<StorageStatusSnapshot>>,
        Arc<TranscriptionStatusCell>,
        tokio::sync::mpsc::Receiver<ModelCommand>,
        tempfile::TempDir,
    ) {
        let counters = crate::pipeline::counters::PipelineCounters::new();
        let capture_probe = Arc::new(Mutex::new(None));
        let storage_status = Arc::new(ArcSwap::from_pointee(StorageStatusSnapshot::default()));
        let dir = tempfile::tempdir().unwrap();
        let storage = Arc::new(
            chronicle_storage::Storage::open(chronicle_storage::StorageConfig {
                base_dir: dir.path().to_path_buf(),
                pool_size: 1,
            })
            .await
            .unwrap(),
        );
        let (mic_tx, mic_rx) = tokio::sync::mpsc::channel(capacity);
        let mic_state = Arc::new(std::sync::atomic::AtomicU8::new(0));
        let mic_ready_atom = Arc::new(AtomicBool::new(mic_ready));
        let (capture_tx, capture_rx) = tokio::sync::mpsc::channel(capacity);
        let capture_paused = Arc::new(AtomicBool::new(false));
        let capture_ready_atom = Arc::new(AtomicBool::new(capture_ready));
        let transcription_status =
            TranscriptionStatusCell::new(chronicle_transcription::DEFAULT_VARIANT);
        let (model_tx, model_rx) = tokio::sync::mpsc::channel(capacity);
        let handler = DaemonHandler::new(
            counters,
            capture_probe,
            Arc::clone(&storage_status),
            storage,
            mic_tx,
            Arc::clone(&mic_state),
            mic_ready_atom,
            capture_tx,
            Arc::clone(&capture_paused),
            capture_ready_atom,
            Arc::clone(&transcription_status),
            model_tx,
        );
        (
            handler,
            mic_rx,
            mic_state,
            capture_rx,
            capture_paused,
            storage_status,
            transcription_status,
            model_rx,
            dir,
        )
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn pause_capture_not_ready_returns_error_immediately() {
        // capture_ready = false: main loop hasn't started draining yet.
        let (handler, _mic_rx, _mic_atom, _cap_rx, _cap_paused, _ss, _tcell, _model_rx, _dir) =
            handler_with_full_channels_and_capture_ready(8, true, false).await;
        let resp = handler.handle(Request::PauseCapture);
        match resp {
            Response::PauseCapture {
                ok,
                paused,
                pending,
            } => {
                assert!(!pending);
                assert!(!ok, "ok must be false when capture_ready is false");
                assert!(!paused, "paused should reflect current (false) state");
            }
            other => panic!("expected PauseCapture, got {other:?}"),
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn pause_capture_round_trip_through_channel() {
        let (mut handler, _mic_rx, _mic_atom, mut capture_rx, _capture_paused, _ss, _tcell, _dir) =
            handler_with_full_channels(8, true).await;
        handler.capture_reply_timeout = std::time::Duration::from_millis(500);

        tokio::spawn(async move {
            let cmd = capture_rx.recv().await.expect("command should arrive");
            assert!(matches!(cmd.action, CaptureAction::Pause));
            let _ = cmd.reply.send(true);
        });

        let resp = handler.handle(Request::PauseCapture);
        match resp {
            Response::PauseCapture {
                ok,
                paused,
                pending,
            } => {
                assert!(!pending);
                assert!(ok);
                assert!(paused);
            }
            other => panic!("expected PauseCapture, got {other:?}"),
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn resume_capture_round_trip_through_channel() {
        let (mut handler, _mic_rx, _mic_atom, mut capture_rx, _cap_paused, _ss, _tcell, _dir) =
            handler_with_full_channels(8, true).await;
        handler.capture_reply_timeout = std::time::Duration::from_millis(500);

        tokio::spawn(async move {
            let cmd = capture_rx.recv().await.expect("command should arrive");
            assert!(matches!(cmd.action, CaptureAction::Resume));
            let _ = cmd.reply.send(false);
        });

        let resp = handler.handle(Request::ResumeCapture);
        assert!(matches!(
            resp,
            Response::ResumeCapture {
                ok: true,
                paused: false,
                pending: false
            }
        ));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn pause_capture_reply_timeout_returns_error_with_cached_paused() {
        // Override capture_reply_timeout to a short value so the test runs fast.
        // The spawned task receives the CaptureCommand but never replies, forcing
        // recv_timeout into the Timeout arm. The handler should return ok:false,
        // pending:true, and the cached capture_paused value.
        let (mut handler, _mic_rx, _mic_atom, mut capture_rx, capture_paused, _ss, _tcell, _dir) =
            handler_with_full_channels(8, true).await;
        handler.capture_reply_timeout = std::time::Duration::from_millis(50);

        // Seed the opposite of the requested pause, so echoing the request fails.
        capture_paused.store(false, std::sync::atomic::Ordering::Release);

        // Receive but never reply — keep the command alive so the reply sender
        // is not dropped; the handler must hit the timeout, not the disconnected
        // path.
        tokio::spawn(async move {
            let cmd = capture_rx.recv().await.expect("command should arrive");
            tokio::time::sleep(std::time::Duration::from_secs(5)).await;
            drop(cmd);
        });

        let resp = handler.handle(Request::PauseCapture);
        match resp {
            Response::PauseCapture {
                ok,
                paused,
                pending,
            } => {
                assert!(pending, "a timed-out reply must say pending");
                assert!(!ok, "ok must be false on reply timeout");
                assert!(!paused, "paused should reflect cached value (false)");
            }
            other => panic!("expected PauseCapture, got {other:?}"),
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn resume_capture_reply_timeout_returns_pending_with_cached_paused() {
        let (mut handler, _mic_rx, _mic_atom, mut capture_rx, capture_paused, _ss, _tcell, _dir) =
            handler_with_full_channels(8, true).await;
        handler.capture_reply_timeout = std::time::Duration::from_millis(50);
        capture_paused.store(true, std::sync::atomic::Ordering::Release);

        tokio::spawn(async move {
            let cmd = capture_rx.recv().await.expect("command should arrive");
            tokio::time::sleep(std::time::Duration::from_secs(5)).await;
            drop(cmd);
        });

        let resp = handler.handle(Request::ResumeCapture);
        match resp {
            Response::ResumeCapture {
                ok,
                paused,
                pending,
            } => {
                assert!(!ok, "ok must be false on reply timeout");
                assert!(paused, "paused should reflect cached value (true)");
                assert!(pending, "a timed-out reply must say pending");
            }
            other => panic!("expected ResumeCapture, got {other:?}"),
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn pause_capture_reply_sender_dropped_is_not_pending() {
        let (mut handler, _mic_rx, _mic_atom, mut capture_rx, capture_paused, _ss, _tcell, _dir) =
            handler_with_full_channels(8, true).await;
        handler.capture_reply_timeout = std::time::Duration::from_millis(500);
        capture_paused.store(false, std::sync::atomic::Ordering::Release);

        tokio::spawn(async move {
            let cmd = capture_rx.recv().await.expect("command should arrive");
            drop(cmd.reply);
        });

        let resp = handler.handle(Request::PauseCapture);
        match resp {
            Response::PauseCapture {
                ok,
                paused,
                pending,
            } => {
                assert!(!ok, "ok must be false when the reply sender is dropped");
                assert!(!paused, "paused should reflect cached value (false)");
                assert!(!pending, "a dropped command is not pending");
            }
            other => panic!("expected PauseCapture, got {other:?}"),
        }
    }

    /// Sends one `SetRetention` and returns `(ok, retention, needs_confirmation)`.
    fn set_retention(
        handler: &DaemonHandler,
        days: i64,
        confirmed: bool,
    ) -> (
        bool,
        Option<chronicle_ipc::Retention>,
        Option<chronicle_ipc::RetentionLoss>,
    ) {
        match handler.handle(Request::SetRetention { days, confirmed }) {
            Response::SetRetention {
                ok,
                retention,
                needs_confirmation,
            } => (ok, retention, needs_confirmation),
            other => panic!("expected SetRetention, got {other:?}"),
        }
    }

    fn status_retention(handler: &DaemonHandler) -> Option<chronicle_ipc::Retention> {
        match handler.handle(Request::Status) {
            Response::Status { data, .. } => data.storage.retention,
            other => panic!("expected Status, got {other:?}"),
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn set_retention_stores_a_longer_period_and_status_shows_it_at_once() {
        let (handler, _mic, _atom, _cap, _paused, ss, _tcell, _dir) =
            handler_with_full_channels(8, true).await;
        ss.store(Arc::new(StorageStatusSnapshot {
            screenshot_count: 50,
            retention: Some(chronicle_ipc::Retention::Days { value: 30 }),
            ..StorageStatusSnapshot::default()
        }));

        let stored = Some(chronicle_ipc::Retention::Days { value: 90 });
        assert_eq!(set_retention(&handler, 90, false), (true, stored, None));
        assert_eq!(status_retention(&handler), stored);
        assert_eq!(ss.load().screenshot_count, 50, "the rest is left alone");

        let forever = Some(chronicle_ipc::Retention::Disabled);
        assert_eq!(set_retention(&handler, 0, false), (true, forever, None));
        assert_eq!(status_retention(&handler), forever);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn status_reports_the_backlog_and_speed() {
        let (handler, _mic, _atom, _cap, _paused, ss, _tcell, _dir) =
            handler_with_full_channels(8, true).await;
        let backfill = Arc::new(crate::pipeline::backfill::BackfillStatus::default());
        let handler = handler.with_backfill_status(Arc::clone(&backfill));
        backfill.set(chronicle_ipc::BackfillState::WaitingForPower);
        ss.store(Arc::new(StorageStatusSnapshot {
            transcription_backlog: Some(chronicle_storage::PendingAudio {
                segments: 2,
                audio_ms: 60_000,
            }),
            ..StorageStatusSnapshot::default()
        }));
        handler
            .counters
            .transcribe_speed
            .record(std::time::Duration::from_millis(1_500), 30_000);

        let Response::Status { data, .. } = handler.handle(Request::Status) else {
            panic!("expected Status");
        };
        assert_eq!(
            data.transcription.backlog,
            Some(chronicle_ipc::TranscriptionBacklog {
                segments: Some(2),
                audio_ms: Some(60_000),
                backfill: chronicle_ipc::BackfillState::WaitingForPower,
            })
        );
        let speed = data
            .transcription
            .speed
            .expect("speed is always filled in Status");
        assert_eq!(speed.segments_timed, 1);
        assert_eq!(speed.percent_of_audio, Some(5));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn status_leaves_the_counts_out_after_a_failed_backlog_read() {
        let (handler, _mic, _atom, _cap, _paused, ss, _tcell, _dir) =
            handler_with_full_channels(8, true).await;
        ss.store(Arc::new(StorageStatusSnapshot::default()));
        let Response::Status { data, .. } = handler.handle(Request::Status) else {
            panic!("expected Status");
        };
        let backlog = data
            .transcription
            .backlog
            .expect("backlog is always filled in Status");
        assert_eq!((backlog.segments, backlog.audio_ms), (None, None));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn set_whisper_model_leaves_backlog_and_speed_out() {
        let (handler, _mic, _atom, _cap, _paused, _ss, _tcell, _dir) =
            handler_with_full_channels(8, true).await;
        let Response::SetWhisperModel { status, .. } = handler.handle(Request::SetWhisperModel {
            variant: "not-a-model".into(),
        }) else {
            panic!("expected SetWhisperModel");
        };
        assert_eq!((status.backlog, status.speed), (None, None));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn publishing_a_retention_change_keeps_the_backlog() {
        let (handler, _mic, _atom, _cap, _paused, ss, _tcell, _dir) =
            handler_with_full_channels(8, true).await;
        let backlog = Some(chronicle_storage::PendingAudio {
            segments: 3,
            audio_ms: 90_000,
        });
        ss.store(Arc::new(StorageStatusSnapshot {
            transcription_backlog: backlog,
            retention: Some(chronicle_ipc::Retention::Days { value: 30 }),
            ..StorageStatusSnapshot::default()
        }));
        set_retention(&handler, 90, false);
        assert_eq!(ss.load().transcription_backlog, backlog);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn set_retention_asks_before_a_shorter_period() {
        let (handler, _mic, _atom, _cap, _paused, ss, _tcell, _dir) =
            handler_with_full_channels(8, true).await;
        ss.store(Arc::new(StorageStatusSnapshot {
            retention: Some(chronicle_ipc::Retention::Days { value: 30 }),
            ..StorageStatusSnapshot::default()
        }));
        handler
            .storage_for_test()
            .insert_audio_segment(chronicle_storage::AudioSegmentMetadata {
                start_timestamp: 1_700_000_000_000,
                end_timestamp: 1_700_000_030_000,
                source: "mic".into(),
                audio_path: "/x/a.opus".into(),
                transcript: None,
                whisper_model: None,
                language: None,
            })
            .await
            .unwrap();

        let (ok, retention, loss) = set_retention(&handler, 7, false);
        assert!(!ok);
        assert_eq!(
            retention,
            Some(chronicle_ipc::Retention::Days { value: 30 })
        );
        assert_eq!(
            status_retention(&handler),
            retention,
            "asking changes nothing"
        );
        let loss = loss.expect("a shorter period asks first");
        assert_eq!((loss.screenshots, loss.audio_segments), (0, 1));

        let stored = Some(chronicle_ipc::Retention::Days { value: 7 });
        assert_eq!(set_retention(&handler, 7, true), (true, stored, None));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn set_retention_refuses_an_invalid_period_and_keeps_the_old_one() {
        let (handler, _mic, _atom, _cap, _paused, ss, _tcell, _dir) =
            handler_with_full_channels(8, true).await;
        ss.store(Arc::new(StorageStatusSnapshot {
            retention: Some(chronicle_ipc::Retention::Days { value: 30 }),
            ..StorageStatusSnapshot::default()
        }));
        let kept = Some(chronicle_ipc::Retention::Days { value: 30 });
        for bad in [-1, 36_501] {
            assert_eq!(set_retention(&handler, bad, true), (false, kept, None));
            assert_eq!(status_retention(&handler), kept);
            assert_eq!(
                handler.storage_for_test().retention().await.unwrap(),
                chronicle_ipc::Retention::Days { value: 30 }
            );
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_failed_retention_write_is_reported_and_frees_the_lock() {
        let (handler, _mic, _atom, _cap, _paused, _ss, _tcell, dir) =
            handler_with_full_channels(8, true).await;
        let db = rusqlite::Connection::open(dir.path().join("chronicle.db")).unwrap();
        db.execute_batch(
            "CREATE TRIGGER fail_config BEFORE INSERT ON config
             BEGIN SELECT RAISE(ABORT, 'forced write failure'); END;",
        )
        .unwrap();
        let kept = Some(chronicle_ipc::Retention::Days { value: 30 });
        assert_eq!(set_retention(&handler, 90, false), (false, kept, None));

        db.execute_batch("DROP TRIGGER fail_config").unwrap();
        let stored = Some(chronicle_ipc::Retention::Days { value: 90 });
        assert_eq!(set_retention(&handler, 90, false), (true, stored, None));
    }

    /// The database can hold a period that Status hasn't picked up yet.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_question_or_a_refusal_also_updates_status() {
        for (days, asks) in [(60, true), (-1, false)] {
            let (handler, _mic, _atom, _cap, _paused, ss, _tcell, dir) =
                handler_with_full_channels(8, true).await;
            ss.store(Arc::new(StorageStatusSnapshot {
                retention: Some(chronicle_ipc::Retention::Days { value: 30 }),
                ..StorageStatusSnapshot::default()
            }));
            rusqlite::Connection::open(dir.path().join("chronicle.db"))
                .unwrap()
                .execute(
                    "UPDATE config SET value = '90' WHERE key = 'retention_days'",
                    [],
                )
                .unwrap();

            let (ok, retention, loss) = set_retention(&handler, days, false);
            assert!(!ok);
            assert_eq!(loss.is_some(), asks);
            assert_eq!(
                retention,
                Some(chronicle_ipc::Retention::Days { value: 90 })
            );
            assert_eq!(status_retention(&handler), retention, "days={days}");
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_period_that_cannot_be_read_back_is_unknown() {
        let (handler, _mic, _atom, _cap, _paused, _ss, _tcell, dir) =
            handler_with_full_channels(8, true).await;
        rusqlite::Connection::open(dir.path().join("chronicle.db"))
            .unwrap()
            .execute_batch("DROP TABLE config")
            .unwrap();
        assert_eq!(set_retention(&handler, 90, false), (false, None, None));
    }

    /// Two changes, or a change and a refresh, must not interleave.
    #[tokio::test(flavor = "multi_thread")]
    async fn set_retention_waits_for_the_retention_lock() {
        let (handler, _mic, _atom, _cap, _paused, _ss, _tcell, _dir) =
            handler_with_full_channels(8, true).await;
        let lock = Arc::new(tokio::sync::Mutex::new(()));
        let handler = Arc::new(handler.with_retention_lock(Arc::clone(&lock)));
        let storage = handler.storage_for_test();

        let held = lock.lock().await;
        let change = tokio::spawn({
            let handler = Arc::clone(&handler);
            async move { set_retention(&handler, 90, false).0 }
        });
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(
            storage.retention().await.unwrap(),
            chronicle_ipc::Retention::Days { value: 30 },
            "nothing is stored while another holder has the lock"
        );
        drop(held);
        assert!(change.await.unwrap());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn status_includes_paused_field_and_storage_snapshot_fields() {
        let (handler, _mic_rx, _atom, _capture_rx, capture_paused, storage_status, _tcell, _dir) =
            handler_with_full_channels(8, true).await;

        storage_status.store(Arc::new(StorageStatusSnapshot {
            db_size_bytes: 1024,
            total_disk_usage_bytes: 8192,
            screenshot_count: 50,
            audio_segment_count: 5,
            oldest_entry_ms: Some(1_700_000_000_000),
            retention: Some(chronicle_ipc::Retention::Days { value: 14 }),
            transcription_backlog: None,
        }));
        capture_paused.store(true, std::sync::atomic::Ordering::Release);
        handler.capture_phase.store(
            CapturePhase::Paused as u8,
            std::sync::atomic::Ordering::Release,
        );

        let resp = handler.handle(Request::Status);
        let data = match resp {
            Response::Status { data, .. } => data,
            other => panic!("expected Status response, got: {other:?}"),
        };
        assert!(data.capture.paused, "paused should be true");
        assert_eq!(
            data.capture.state, "paused",
            "state string should be 'paused' when paused"
        );
        assert_eq!(data.storage.db_size_bytes, 1024);
        assert_eq!(data.storage.total_disk_usage_bytes, 8192);
        assert_eq!(data.storage.screenshot_count, 50);
        assert_eq!(data.storage.audio_segment_count, 5);
        assert_eq!(data.storage.oldest_entry_ms, Some(1_700_000_000_000));
        assert_eq!(
            data.storage.retention,
            Some(chronicle_ipc::Retention::Days { value: 14 })
        );
    }

    /// 2026-01-01 00:00 UTC.
    const T0: i64 = 1_767_225_600_000;
    const DAY_MS: i64 = 24 * 60 * 60 * 1000;

    enum SocketPlace {
        InTheDataRoot,
        InAMissingFolder,
        TooLongForASocket,
    }

    /// A handler whose assistant requests use a registry over its own storage,
    /// on a test clock at `T0`. The list starts empty, and `startup` has run.
    async fn handler_with_assistants(
        place: SocketPlace,
    ) -> (
        DaemonHandler,
        Arc<Registry>,
        Arc<crate::assist::clock::TestClock>,
        Arc<crate::assist::layer::Layer>,
        tempfile::TempDir,
    ) {
        let (handler, _mic, _atom, _cap, _paused, _ss, _tcell, dir) =
            handler_with_full_channels(8, true).await;
        let clock = Arc::new(crate::assist::clock::TestClock::new(T0, 0));
        let registry = Registry::load(
            handler.storage_for_test(),
            Arc::clone(&clock) as Arc<dyn crate::assist::clock::Clock>,
        )
        .await
        .unwrap();
        let lock: crate::assist::protocol::LockProbe =
            Arc::new(|| crate::session_lock::LockReading::Unlocked);
        let layer = Arc::new(crate::assist::layer::Layer::new(
            Arc::clone(&registry),
            Arc::clone(&lock),
        ));
        let protocol = Arc::new(crate::assist::protocol::AssistProtocol::new(
            Arc::clone(&registry),
            lock,
            Arc::clone(&layer),
        ));
        let path = match place {
            SocketPlace::InTheDataRoot => dir.path().join("assist.sock"),
            SocketPlace::InAMissingFolder => dir.path().join("missing").join("assist.sock"),
            SocketPlace::TooLongForASocket => dir
                .path()
                .join("p".repeat(crate::MAX_SOCKET_PATH_BYTES))
                .join("assist.sock"),
        };
        let socket = Arc::new(tokio::sync::Mutex::new(AssistSocket::new(
            path,
            Arc::clone(&registry),
            protocol,
            chronicle_ipc::CancellationToken::new(),
        )));
        socket.lock().await.startup().await.unwrap();
        let handler = handler.with_assistants(Arc::clone(&registry), socket, Arc::clone(&layer));
        (handler, registry, clock, layer, dir)
    }

    fn limits(screen: bool, audio: bool) -> AssistantLimitsWire {
        AssistantLimitsWire {
            max_age_days: Some(30),
            screen,
            audio,
            allow_locked: false,
        }
    }

    fn add(handler: &DaemonHandler, name: &str) -> Response {
        handler.handle(Request::AssistantAdd {
            name: AssistantName::new(name),
            limits: limits(true, true),
        })
    }

    fn added(reply: Response) -> (i64, String) {
        match reply {
            Response::AssistantAdded {
                ok: true,
                id,
                token,
                ..
            } => (id, token.as_str().to_owned()),
            other => panic!("expected an add, got {other:?}"),
        }
    }

    fn refused(reply: Response) -> ErrorCode {
        match reply {
            Response::Error {
                ok: false, code, ..
            } => code,
            other => panic!("expected an error, got {other:?}"),
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn assistants_add_returns_the_token_and_stores_only_its_hash() {
        let (handler, registry, _clock, _layer, dir) =
            handler_with_assistants(SocketPlace::InTheDataRoot).await;
        let (id, token) = added(add(&handler, "  Helper  "));
        assert!(token.starts_with("chra_"), "token form");
        assert_eq!(token.len(), 48, "chra_ and 43 base64url characters");
        let entry = registry.by_id(id).expect("published to the map");
        assert_eq!(entry.row.name, "Helper", "stored trimmed");
        assert_eq!(entry.row.added_at_ms, T0);
        assert_eq!(
            entry.row.token_hash,
            crate::assist::token::hash_presented(&token).0
        );

        let rows = handler.storage_for_test().load_assistants().await.unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].token_hash, entry.row.token_hash);
        let mut bytes = std::fs::read(dir.path().join("chronicle.db")).unwrap();
        if let Ok(wal) = std::fs::read(dir.path().join("chronicle.db-wal")) {
            bytes.extend(wal);
        }
        let holds = |needle: &[u8]| bytes.windows(needle.len()).any(|w| w == needle);
        assert!(holds(&entry.row.token_hash), "the hash is on disk");
        assert!(!holds(token.as_bytes()), "the token is not");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn assistants_socket_opens_with_the_first_and_closes_with_the_last() {
        let (handler, _registry, _clock, _layer, dir) =
            handler_with_assistants(SocketPlace::InTheDataRoot).await;
        let sock = dir.path().join("assist.sock");
        assert!(!sock.exists(), "no socket while the list is empty");
        let (first, _) = added(add(&handler, "First"));
        assert!(sock.exists(), "the first add opens it");
        let (second, _) = added(add(&handler, "Second"));
        let removed = |id| {
            matches!(
                handler.handle(Request::AssistantRemove { id }),
                Response::AssistantRemoved { ok: true }
            )
        };
        assert!(removed(first));
        assert!(sock.exists(), "one assistant is still on the list");
        assert!(removed(second));
        assert!(!sock.exists(), "removing the last one closes it");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn assistants_first_add_whose_socket_fails_writes_nothing() {
        let (handler, registry, _clock, _layer, dir) =
            handler_with_assistants(SocketPlace::InAMissingFolder).await;
        let folder = dir.path().join("missing");
        let log = crate::test_log::start();
        assert_eq!(
            refused(add(&handler, "Helper")),
            ErrorCode::AssistSocketFailed
        );
        let lines = log.take();
        crate::test_log::assert_no_path(&lines);
        assert_eq!(
            crate::test_log::matching(
                &lines,
                log::Level::Warn,
                "assist.sock did not open (bind failed)"
            )
            .len(),
            1,
            "{lines:?}"
        );
        assert_eq!(registry.list_len(), 0, "no map entry");
        assert!(registry.listed().is_empty());
        assert!(
            handler
                .storage_for_test()
                .load_assistants()
                .await
                .unwrap()
                .is_empty(),
            "no row"
        );
        assert!(!folder.join("assist.sock").exists(), "the socket is closed");

        std::fs::create_dir(&folder).unwrap();
        let (id, _) = added(add(&handler, "Helper"));
        assert_eq!(
            id, 1,
            "the failed add never inserted a row, so it used no id"
        );
        assert!(folder.join("assist.sock").exists());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn assistants_first_add_whose_save_fails_closes_the_socket_again() {
        let (handler, registry, _clock, _layer, dir) =
            handler_with_assistants(SocketPlace::InTheDataRoot).await;
        let sock = dir.path().join("assist.sock");
        let db = rusqlite::Connection::open(dir.path().join("chronicle.db")).unwrap();
        db.execute_batch(
            "CREATE TRIGGER fail_add BEFORE INSERT ON assistants
             BEGIN SELECT RAISE(ABORT, 'forced write failure'); END;",
        )
        .unwrap();

        assert_eq!(refused(add(&handler, "Helper")), ErrorCode::InvalidRequest);

        assert!(!sock.exists(), "the socket the add opened is closed again");
        assert!(
            tokio::net::UnixStream::connect(&sock).await.is_err(),
            "nothing listens"
        );
        assert_eq!(registry.list_len(), 0, "no map entry");
        assert!(registry.listed().is_empty());
        db.execute_batch("DROP TRIGGER fail_add").unwrap();
        added(add(&handler, "Helper"));
        assert!(sock.exists(), "the next first add opens it again");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn assistants_failed_save_changes_nothing_and_frees_the_lock() {
        let (handler, registry, _clock, _layer, dir) =
            handler_with_assistants(SocketPlace::InTheDataRoot).await;
        let db = rusqlite::Connection::open(dir.path().join("chronicle.db")).unwrap();
        db.execute_batch(
            "CREATE TRIGGER fail_add BEFORE INSERT ON assistants
             BEGIN SELECT RAISE(ABORT, 'forced write failure'); END;",
        )
        .unwrap();
        assert_eq!(refused(add(&handler, "Helper")), ErrorCode::InvalidRequest);
        assert_eq!(registry.list_len(), 0, "the map is unchanged");
        assert!(!dir.path().join("assist.sock").exists());

        db.execute_batch("DROP TRIGGER fail_add").unwrap();
        let (id, _) = added(add(&handler, "Helper"));
        db.execute_batch(
            "CREATE TRIGGER fail_remove BEFORE UPDATE ON assistants
             BEGIN SELECT RAISE(ABORT, 'forced write failure'); END;",
        )
        .unwrap();
        assert_eq!(
            refused(handler.handle(Request::AssistantRemove { id })),
            ErrorCode::InvalidRequest
        );
        assert!(
            registry.by_id(id).is_some_and(|e| e.on_list()),
            "still on the list"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn assistants_names_follow_the_rules_and_are_unique_without_case() {
        let (handler, registry, _clock, _layer, _dir) =
            handler_with_assistants(SocketPlace::InTheDataRoot).await;
        let long = "x".repeat(65);
        for bad in [
            "",
            "   ",
            "Tab\tName",
            "Bell\u{7}",
            "Flip\u{202E}",
            "Line\u{2028}Break",
            "Pa\u{2029}ra",
            long.as_str(),
        ] {
            assert_eq!(refused(add(&handler, bad)), ErrorCode::BadName, "{bad:?}");
        }
        assert!(registry.listed().is_empty());

        added(add(&handler, &"y".repeat(64)));
        added(add(&handler, &"é".repeat(64)));
        let (helper, _) = added(add(&handler, "Helper"));
        for taken in ["HELPER", " helper "] {
            assert_eq!(
                refused(add(&handler, taken)),
                ErrorCode::NameTaken,
                "{taken:?}"
            );
        }
        assert!(matches!(
            handler.handle(Request::AssistantRemove { id: helper }),
            Response::AssistantRemoved { ok: true }
        ));
        added(add(&handler, "helper"));

        for (stored, other) in [("Straße", "STRASSE"), ("ΣΑΣ", "σασ")] {
            added(add(&handler, stored));
            assert_eq!(
                refused(add(&handler, other)),
                ErrorCode::NameTaken,
                "{other:?} against {stored:?}"
            );
        }
        assert_eq!(
            refused(add(&handler, "STRAẞE")),
            ErrorCode::NameTaken,
            "capital sharp s against Straße"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn assistants_list_holds_at_most_16() {
        let (handler, registry, _clock, _layer, _dir) =
            handler_with_assistants(SocketPlace::InTheDataRoot).await;
        let ids: Vec<i64> = (0..16)
            .map(|i| added(add(&handler, &format!("Helper {i}"))).0)
            .collect();
        assert_eq!(
            refused(add(&handler, "One more")),
            ErrorCode::TooManyAssistants
        );
        assert_eq!(registry.list_len(), 16);
        assert!(matches!(
            handler.handle(Request::AssistantRemove { id: ids[0] }),
            Response::AssistantRemoved { ok: true }
        ));
        added(add(&handler, "One more"));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn assistants_need_a_source_and_an_age_in_range() {
        let (handler, registry, _clock, _layer, _dir) =
            handler_with_assistants(SocketPlace::InTheDataRoot).await;
        let with = |max_age_days, screen, audio| AssistantLimitsWire {
            max_age_days,
            screen,
            audio,
            allow_locked: false,
        };
        let add_with = |name: &str, limits| {
            handler.handle(Request::AssistantAdd {
                name: AssistantName::new(name),
                limits,
            })
        };
        assert_eq!(
            refused(add_with("A", with(None, false, false))),
            ErrorCode::NoSource
        );
        assert_eq!(
            refused(add_with("B", with(Some(0), true, true))),
            ErrorCode::BadLimits
        );
        assert_eq!(
            refused(add_with("C", with(Some(3_651), true, true))),
            ErrorCode::BadLimits
        );
        assert_eq!(
            refused(add_with("G", with(Some(0), false, false))),
            ErrorCode::BadLimits,
            "a bad age is named before a missing source"
        );
        assert!(registry.listed().is_empty(), "a refused add stores nothing");

        added(add_with("D", with(Some(1), true, false)));
        added(add_with("E", with(Some(3_650), false, true)));
        let (id, _) = added(add_with("F", with(None, true, true)));

        let change = |limits| handler.handle(Request::AssistantChange { id, limits });
        assert_eq!(
            refused(change(with(None, false, false))),
            ErrorCode::NoSource
        );
        assert_eq!(
            refused(change(with(Some(0), true, true))),
            ErrorCode::BadLimits
        );
        assert_eq!(
            registry.by_id(id).unwrap().row.max_age_days,
            None,
            "a refused change keeps the old limits"
        );
        let stored = AssistantLimitsWire {
            max_age_days: Some(7),
            screen: false,
            audio: true,
            allow_locked: true,
        };
        assert!(matches!(
            change(stored),
            Response::AssistantLimitsStored { ok: true, limits } if limits == stored
        ));
        let in_map = Limits::of(&registry.by_id(id).unwrap().row);
        assert_eq!(
            (
                in_map.max_age_days,
                in_map.screen,
                in_map.audio,
                in_map.allow_locked
            ),
            (Some(7), false, true, true)
        );
        let rows = handler.storage_for_test().load_assistants().await.unwrap();
        let saved = Limits::of(rows.iter().find(|r| r.id == id).unwrap());
        assert_eq!(saved, in_map, "saved, then published");
    }

    /// `(max_age_days, screen, audio, allow_locked)` of assistant `id`, in the
    /// map and then in the database.
    async fn limits_of(
        handler: &DaemonHandler,
        registry: &Registry,
        id: i64,
    ) -> [(Option<u32>, bool, bool, bool); 2] {
        let flags =
            |row: &AssistantRow| (row.max_age_days, row.screen, row.audio, row.allow_locked);
        let in_map = flags(&registry.by_id(id).unwrap().row);
        let rows = handler.storage_for_test().load_assistants().await.unwrap();
        [in_map, flags(rows.iter().find(|r| r.id == id).unwrap())]
    }

    /// A and B differ in every pair of flags, so any two swapped flags read
    /// back wrong.
    #[tokio::test(flavor = "multi_thread")]
    async fn assistants_each_limit_reaches_its_own_field() {
        let (handler, registry, _clock, _layer, _dir) =
            handler_with_assistants(SocketPlace::InTheDataRoot).await;
        let wire = |max_age_days, screen, audio, allow_locked| AssistantLimitsWire {
            max_age_days,
            screen,
            audio,
            allow_locked,
        };
        let add_with = |name: &str, limits| {
            let reply = handler.handle(Request::AssistantAdd {
                name: AssistantName::new(name),
                limits,
            });
            added(reply).0
        };
        let a = add_with("A", wire(Some(30), true, false, true));
        let b = add_with("B", wire(None, true, true, false));
        let a_added = (Some(30), true, false, true);
        let b_added = (None, true, true, false);
        assert_eq!(
            limits_of(&handler, &registry, a).await,
            [a_added; 2],
            "a, added"
        );
        assert_eq!(
            limits_of(&handler, &registry, b).await,
            [b_added; 2],
            "b, added"
        );

        let stored = |id, limits| {
            let reply = handler.handle(Request::AssistantChange { id, limits });
            matches!(reply, Response::AssistantLimitsStored { ok: true, .. })
        };
        assert!(stored(a, wire(Some(2), false, true, false)));
        assert!(stored(b, wire(Some(5), true, false, false)));
        let a_changed = (Some(2), false, true, false);
        let b_changed = (Some(5), true, false, false);
        assert_eq!(
            limits_of(&handler, &registry, a).await,
            [a_changed; 2],
            "a, changed"
        );
        assert_eq!(
            limits_of(&handler, &registry, b).await,
            [b_changed; 2],
            "b, changed"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn assistants_unknown_or_removed_ids_are_refused() {
        let (handler, _registry, _clock, _layer, _dir) =
            handler_with_assistants(SocketPlace::InTheDataRoot).await;
        let (id, _) = added(add(&handler, "Helper"));
        assert!(matches!(
            handler.handle(Request::AssistantRemove { id }),
            Response::AssistantRemoved { ok: true }
        ));
        for gone in [id, 999] {
            for request in [
                Request::AssistantChange {
                    id: gone,
                    limits: limits(true, true),
                },
                Request::AssistantRenew { id: gone },
                Request::AssistantRemove { id: gone },
            ] {
                assert_eq!(
                    refused(handler.handle(request)),
                    ErrorCode::UnknownAssistant,
                    "id {gone}"
                );
            }
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn assistants_renew_restarts_the_30_days_and_change_does_not() {
        let (handler, registry, clock, _layer, _dir) =
            handler_with_assistants(SocketPlace::InTheDataRoot).await;
        let (id, _) = added(add(&handler, "Helper"));
        let expires = || registry.by_id(id).unwrap().expires_at_ms();
        assert_eq!(expires(), T0 + 30 * DAY_MS);

        clock.set_now_ms(T0 + 29 * DAY_MS);
        assert!(matches!(
            handler.handle(Request::AssistantChange {
                id,
                limits: limits(true, false)
            }),
            Response::AssistantLimitsStored { ok: true, .. }
        ));
        assert_eq!(expires(), T0 + 30 * DAY_MS, "a change doesn't renew");

        clock.set_now_ms(T0 + 31 * DAY_MS);
        assert!(registry.by_id(id).unwrap().is_expired(T0 + 31 * DAY_MS));
        let Response::AssistantRenewed {
            ok: true,
            expires_at_ms,
        } = handler.handle(Request::AssistantRenew { id })
        else {
            panic!("expected a renewal");
        };
        assert_eq!(expires_at_ms, T0 + 61 * DAY_MS);
        assert_eq!(expires(), expires_at_ms, "published to the map");
        assert!(!registry.by_id(id).unwrap().is_expired(T0 + 31 * DAY_MS));
        let rows = handler.storage_for_test().load_assistants().await.unwrap();
        assert_eq!(rows[0].renewed_at_ms, Some(T0 + 31 * DAY_MS), "saved too");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn assistants_add_with_a_socket_path_too_long_succeeds_and_says_so() {
        let (handler, registry, _clock, _layer, dir) =
            handler_with_assistants(SocketPlace::TooLongForASocket).await;
        let Response::AssistantAdded {
            ok: true,
            id,
            socket_path_too_long,
            ..
        } = add(&handler, "Helper")
        else {
            panic!("expected an add");
        };
        assert!(socket_path_too_long, "the reply says the socket can't open");
        assert!(
            registry.by_id(id).is_some_and(|e| e.on_list()),
            "saved and listed"
        );
        let folder = dir.path().join("p".repeat(crate::MAX_SOCKET_PATH_BYTES));
        assert!(!folder.exists(), "nothing was bound under the long path");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn assistants_add_with_a_short_socket_path_leaves_the_flag_out() {
        let (handler, _registry, _clock, _layer, _dir) =
            handler_with_assistants(SocketPlace::InTheDataRoot).await;
        let reply = add(&handler, "Helper");
        let wire = serde_json::to_value(&reply).unwrap();
        assert!(wire.get("socket_path_too_long").is_none(), "{wire}");
        assert!(matches!(
            reply,
            Response::AssistantAdded {
                ok: true,
                socket_path_too_long: false,
                ..
            }
        ));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn assistants_remove_closes_the_assistants_open_connections() {
        use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt};

        let (handler, _registry, _clock, _layer, dir) =
            handler_with_assistants(SocketPlace::InTheDataRoot).await;
        let (id, token) = added(add(&handler, "Helper"));
        added(add(&handler, "Other"));
        let sock = dir.path().join("assist.sock");
        let mut conn =
            tokio::io::BufReader::new(tokio::net::UnixStream::connect(&sock).await.unwrap());
        let hello = format!("{{\"type\":\"hello\",\"token\":\"{token}\"}}\n");
        conn.get_mut().write_all(hello.as_bytes()).await.unwrap();
        let mut ack = String::new();
        conn.read_line(&mut ack).await.unwrap();
        assert!(ack.contains("\"ok\":true"), "{ack}");

        assert!(matches!(
            handler.handle(Request::AssistantRemove { id }),
            Response::AssistantRemoved { ok: true }
        ));
        let mut rest = Vec::new();
        let closed = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            conn.read_to_end(&mut rest),
        )
        .await;
        assert!(closed.is_ok(), "the remove closes the connection");
        assert!(
            sock.exists(),
            "the socket stays open for the other assistant"
        );
    }

    use crate::assist::layer::{AssistRead, NotReady, ReadError, ReadOutput, Rest, ScopedStore};

    /// A read that finds nothing, served through the real layer.
    struct EmptyRead;

    impl AssistRead for EmptyRead {
        fn tool(&self) -> &'static str {
            "empty"
        }

        fn query_for_log(&self) -> Option<&str> {
            None
        }

        fn wanted(&self) -> chronicle_ipc::SearchFilter {
            chronicle_ipc::SearchFilter::All
        }

        fn run(&self, store: &ScopedStore) -> Result<ReadOutput, ReadError> {
            let from = store.earliest_ms().unwrap_or(0);
            Ok(ReadOutput {
                items: Vec::new(),
                covered: (from, from),
                rest: Rest::Search { next_offset: None },
                not_ready: NotReady {
                    pictures: 0,
                    sound: 0,
                },
                sources: store.sources(),
            })
        }
    }

    /// A read that waits for the test before it finishes.
    struct HeldRead {
        started: Mutex<std::sync::mpsc::Sender<()>>,
        finish: Mutex<std::sync::mpsc::Receiver<()>>,
    }

    impl AssistRead for HeldRead {
        fn tool(&self) -> &'static str {
            "held"
        }

        fn query_for_log(&self) -> Option<&str> {
            None
        }

        fn wanted(&self) -> chronicle_ipc::SearchFilter {
            chronicle_ipc::SearchFilter::All
        }

        fn run(&self, store: &ScopedStore) -> Result<ReadOutput, ReadError> {
            let _ = self.started.lock().unwrap().send(());
            let _ = self.finish.lock().unwrap().recv();
            EmptyRead.run(store)
        }
    }

    fn status_block(handler: &DaemonHandler) -> Option<chronicle_ipc::AssistantReading> {
        match handler.handle(Request::Status) {
            Response::Status { data, .. } => data.assistant_reading,
            other => panic!("expected Status, got {other:?}"),
        }
    }

    fn log_entry(assistant_id: i64, at_ms: i64) -> chronicle_storage::assistants::NewReadLogEntry {
        chronicle_storage::assistants::NewReadLogEntry {
            assistant_id,
            at_ms,
            tool: "stub".to_string(),
            query: Some("budget".to_string()),
            result_count: 3,
            from_ms: Some(T0 - 10),
            to_ms: Some(T0),
            tokens: 25,
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn assistants_list_shows_limits_and_expiry_and_leaves_out_removed() {
        let (handler, _registry, clock, _layer, _dir) =
            handler_with_assistants(SocketPlace::InTheDataRoot).await;
        let (first, _) = added(add(&handler, "First"));
        clock.set_now_ms(T0 + DAY_MS);
        let loose = AssistantLimitsWire {
            max_age_days: None,
            screen: false,
            audio: true,
            allow_locked: true,
        };
        let (second, _) = added(handler.handle(Request::AssistantAdd {
            name: AssistantName::new("Second"),
            limits: loose,
        }));
        let (third, _) = added(add(&handler, "Third"));
        assert!(matches!(
            handler.handle(Request::AssistantRemove { id: third }),
            Response::AssistantRemoved { ok: true }
        ));
        clock.set_now_ms(T0 + 30 * DAY_MS + 1);

        let Response::AssistantList {
            ok: true,
            assistants,
            socket_open,
            ..
        } = handler.handle(Request::AssistantList)
        else {
            panic!("expected a list");
        };
        assert_eq!(socket_open, Some(true));
        let ids: Vec<i64> = assistants.iter().map(|i| i.id).collect();
        assert_eq!(ids, [first, second], "a removed assistant is left out");
        let (one, two) = (&assistants[0], &assistants[1]);
        assert_eq!(one.name.as_str(), "First");
        assert_eq!(one.limits, limits(true, true));
        assert_eq!((one.added_at_ms, one.last_used_at_ms), (T0, None));
        assert_eq!(one.expires_at_ms, T0 + 30 * DAY_MS);
        assert!(one.expired, "an expired assistant stays on the list");
        assert_eq!(two.limits, loose);
        assert_eq!(two.expires_at_ms, T0 + 31 * DAY_MS);
        assert!(!two.expired);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn assistants_read_log_pages_newest_first_at_most_200() {
        let (handler, _registry, _clock, _layer, _dir) =
            handler_with_assistants(SocketPlace::InTheDataRoot).await;
        let (a, _) = added(add(&handler, "First"));
        let (b, _) = added(add(&handler, "Second"));
        let storage = handler.storage_for_test();
        for at in T0..T0 + 205 {
            let done = storage.commit_read(log_entry(a, at)).await.unwrap();
            assert_eq!(
                done,
                chronicle_storage::assistants::CommitOutcome::Committed
            );
        }
        for _ in 0..2 {
            storage.commit_read(log_entry(b, T0 + 300)).await.unwrap();
        }
        let page =
            |id: Option<i64>, before: Option<chronicle_ipc::ReadCursor>, limit: u32| match handler
                .handle(Request::AssistantReads { id, before, limit })
            {
                Response::AssistantReads { ok: true, entries } => entries,
                other => panic!("expected reads, got {other:?}"),
            };
        let cursor = |e: &chronicle_ipc::AssistantReadEntry| chronicle_ipc::ReadCursor {
            at_ms: e.at_ms,
            id: e.id,
        };

        let newest = page(None, None, 500);
        assert_eq!(newest.len(), 200, "at most 200");
        assert!(
            newest
                .windows(2)
                .all(|w| (w[0].at_ms, w[0].id) > (w[1].at_ms, w[1].id)),
            "newest first"
        );
        assert_eq!((newest[0].assistant_id, newest[1].assistant_id), (b, b));
        assert_eq!(newest[0].at_ms, newest[1].at_ms);

        let next = page(None, Some(cursor(&newest[0])), 1);
        assert_eq!(next[0].id, newest[1].id, "the cursor splits a tie on at");

        let mut seen = 0;
        let mut before = None;
        loop {
            let part = page(None, before, 200);
            let Some(last) = part.last() else { break };
            before = Some(cursor(last));
            seen += part.len();
        }
        assert_eq!(seen, 207, "every entry, once");

        let only_b = page(Some(b), None, 200);
        assert_eq!(only_b.len(), 2);
        assert!(only_b.iter().all(|e| e.assistant_id == b));

        let e = &page(Some(a), None, 1)[0];
        assert_eq!(
            (
                e.at_ms,
                e.tool.as_str(),
                e.result_count,
                e.from_ms,
                e.to_ms,
                e.tokens
            ),
            (T0 + 204, "stub", 3, Some(T0 - 10), Some(T0), 25)
        );
        assert_eq!(e.query.as_ref().map(|q| q.as_str()), Some("budget"));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn assistants_status_names_the_assistant_that_read_last() {
        let (handler, registry, clock, layer, _dir) =
            handler_with_assistants(SocketPlace::InTheDataRoot).await;
        assert_eq!(status_block(&handler), None, "no read yet");
        let (id, _) = added(add(&handler, "Helper"));
        clock.set_now_ms(T0 + 5_000);

        let reply = String::from_utf8(layer.serve(id, Arc::new(EmptyRead)).await).unwrap();
        assert!(
            !reply.contains(r#""type":"error""#),
            "the read is served: {reply}"
        );
        assert_eq!(
            status_block(&handler),
            Some(chronicle_ipc::AssistantReading {
                id,
                name: AssistantName::new("Helper"),
                last_read_at_ms: Some(T0 + 5_000),
                reading: false,
            })
        );
        let wire = serde_json::to_value(handler.handle(Request::Status)).unwrap();
        assert_eq!(wire["data"]["assistant_reading"]["name"], "Helper");

        let held = registry.write().await;
        registry.publish(&held, |map| {
            for entry in map.values_mut() {
                entry.row.name = "Renamed".to_string();
            }
        });
        drop(held);
        assert_eq!(
            status_block(&handler).map(|b| b.name),
            Some(AssistantName::new("Renamed")),
            "the name comes from the map when Status is built"
        );

        let Response::AssistantList { assistants, .. } = handler.handle(Request::AssistantList)
        else {
            panic!("expected a list");
        };
        assert_eq!(
            assistants[0].last_used_at_ms,
            Some(T0 + 5_000),
            "a served read counts as use"
        );
    }

    /// Starts a `HeldRead` for `id` and waits until it runs. A send on the
    /// returned sender lets it finish.
    async fn start_held_read(
        layer: &Arc<crate::assist::layer::Layer>,
        id: i64,
    ) -> (
        tokio::task::JoinHandle<Vec<u8>>,
        std::sync::mpsc::Sender<()>,
    ) {
        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let (finish_tx, finish_rx) = std::sync::mpsc::channel();
        let read = Arc::new(HeldRead {
            started: Mutex::new(started_tx),
            finish: Mutex::new(finish_rx),
        });
        let serving = tokio::spawn({
            let layer = Arc::clone(layer);
            async move { layer.serve(id, read).await }
        });
        tokio::task::spawn_blocking(move || started_rx.recv_timeout(Duration::from_secs(10)))
            .await
            .unwrap()
            .expect("the held read starts");
        (serving, finish_tx)
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn assistants_status_shows_a_read_while_it_runs() {
        let (handler, _registry, clock, layer, _dir) =
            handler_with_assistants(SocketPlace::InTheDataRoot).await;
        let (id, _) = added(add(&handler, "Helper"));
        clock.set_now_ms(T0 + 5_000);

        let (serving, finish) = start_held_read(&layer, id).await;
        assert_eq!(
            status_block(&handler),
            Some(chronicle_ipc::AssistantReading {
                id,
                name: AssistantName::new("Helper"),
                last_read_at_ms: None,
                reading: true,
            }),
            "a first read shows its reader and no end time"
        );
        let wire = serde_json::to_value(handler.handle(Request::Status)).unwrap();
        let block = &wire["data"]["assistant_reading"];
        assert!(block.get("last_read_at_ms").is_none(), "{block}");
        finish.send(()).unwrap();
        serving.await.unwrap();
        let after = status_block(&handler).expect("the first read ended");
        assert!(!after.reading);
        assert_eq!(after.last_read_at_ms, Some(T0 + 5_000));

        clock.set_now_ms(T0 + 9_000);
        let (serving, finish) = start_held_read(&layer, id).await;
        let during = status_block(&handler).expect("a read runs");
        assert!(during.reading, "a read holds the slot");
        assert_eq!(
            during.last_read_at_ms,
            Some(T0 + 5_000),
            "the end of the last read"
        );
        finish.send(()).unwrap();
        serving.await.unwrap();
        let after = status_block(&handler).expect("the second read ended");
        assert!(!after.reading);
        assert_eq!(after.last_read_at_ms, Some(T0 + 9_000));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn assistants_status_names_the_next_reader_while_its_day_is_summed() {
        let (handler, registry, clock, layer, _dir) =
            handler_with_assistants(SocketPlace::InTheDataRoot).await;
        let (first, _) = added(add(&handler, "First"));
        let (second, _) = added(add(&handler, "Second"));
        clock.set_now_ms(T0 + 5_000);
        let reply = String::from_utf8(layer.serve(first, Arc::new(EmptyRead)).await).unwrap();
        assert!(
            !reply.contains(r#""type":"error""#),
            "the first read is served: {reply}"
        );

        // On a new day, the check inside the slot sums the day again under the
        // write lock. Holding the lock holds the second read there.
        clock.set_now_ms(T0 + DAY_MS);
        let held = registry.write().await;
        let serving = tokio::spawn({
            let layer = Arc::clone(&layer);
            async move { layer.serve(second, Arc::new(EmptyRead)).await }
        });
        let took = tokio::time::timeout(Duration::from_secs(10), async {
            while !layer.reading_now() {
                tokio::task::yield_now().await;
            }
        });
        took.await.expect("the second read takes the slot");
        assert_eq!(
            status_block(&handler),
            Some(chronicle_ipc::AssistantReading {
                id: second,
                name: AssistantName::new("Second"),
                last_read_at_ms: Some(T0 + 5_000),
                reading: true,
            }),
            "the holder of the slot, with the end of the last read"
        );
        drop(held);
        serving.await.unwrap();
        let after = status_block(&handler).expect("the second read ended");
        assert_eq!(
            (after.id, after.reading, after.last_read_at_ms),
            (second, false, Some(T0 + DAY_MS))
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn assistants_list_opens_a_socket_that_failed_at_startup() {
        let (handler, _mic, _atom, _cap, _paused, _ss, _tcell, dir) =
            handler_with_full_channels(8, true).await;
        let storage = handler.storage_for_test();
        storage
            .insert_assistant("Helper", [7; 32], T0, None, true, true, false)
            .await
            .unwrap();
        let clock: Arc<dyn crate::assist::clock::Clock> =
            Arc::new(crate::assist::clock::TestClock::new(T0, 0));
        let registry = Registry::load(storage, clock).await.unwrap();
        let lock: crate::assist::protocol::LockProbe =
            Arc::new(|| crate::session_lock::LockReading::Unlocked);
        let layer = Arc::new(crate::assist::layer::Layer::new(
            Arc::clone(&registry),
            Arc::clone(&lock),
        ));
        let protocol = Arc::new(crate::assist::protocol::AssistProtocol::new(
            Arc::clone(&registry),
            lock,
            Arc::clone(&layer),
        ));
        let folder = dir.path().join("later");
        let sock = folder.join("assist.sock");
        let socket = Arc::new(tokio::sync::Mutex::new(AssistSocket::new(
            sock.clone(),
            Arc::clone(&registry),
            protocol,
            chronicle_ipc::CancellationToken::new(),
        )));
        assert!(
            socket.lock().await.startup().await.is_err(),
            "the socket's folder doesn't exist yet"
        );
        let handler = handler.with_assistants(Arc::clone(&registry), socket, layer);
        assert!(
            matches!(
                handler.handle(Request::Status),
                Response::Status { ok: true, .. }
            ),
            "the handler answers without the socket"
        );
        let socket_open = || match handler.handle(Request::AssistantList) {
            Response::AssistantList {
                ok: true,
                socket_open,
                ..
            } => socket_open,
            other => panic!("expected a list, got {other:?}"),
        };

        assert_eq!(socket_open(), Some(false), "the folder is still missing");
        std::fs::create_dir(&folder).unwrap();
        assert_eq!(socket_open(), Some(true), "assistant_list opened it");
        assert!(sock.exists());
    }

    /// Renaming the table makes every read of it fail, as a damaged database
    /// would.
    #[tokio::test(flavor = "multi_thread")]
    async fn assistants_list_loads_a_list_that_failed_to_load_at_startup() {
        use crate::retention_task::{CleanupOps, StorageCleanupOps};

        let (handler, _mic, _atom, _cap, _paused, _ss, _tcell, dir) =
            handler_with_full_channels(8, true).await;
        let storage = handler.storage_for_test();
        storage.set_config("retention_days", "1").await.unwrap();
        let added_at = T0 - 10 * DAY_MS;
        let helper = storage
            .insert_assistant("Helper", [7; 32], added_at, None, true, true, false)
            .await
            .unwrap();
        let gone = storage
            .insert_assistant("Gone", [8; 32], added_at, None, true, true, false)
            .await
            .unwrap();
        storage
            .commit_read(log_entry(gone, T0 - 3 * DAY_MS))
            .await
            .unwrap();
        assert!(
            storage
                .remove_assistant(gone, T0 - 2 * DAY_MS)
                .await
                .unwrap()
        );
        let db = rusqlite::Connection::open(dir.path().join("chronicle.db")).unwrap();
        db.execute_batch("ALTER TABLE assistants RENAME TO assistants_hidden")
            .unwrap();

        let clock: Arc<dyn crate::assist::clock::Clock> =
            Arc::new(crate::assist::clock::TestClock::new(T0, 0));
        let registry = Registry::open(Arc::clone(&storage), clock).await;
        assert!(!registry.is_loaded());
        let lock: crate::assist::protocol::LockProbe =
            Arc::new(|| crate::session_lock::LockReading::Unlocked);
        let layer = Arc::new(crate::assist::layer::Layer::new(
            Arc::clone(&registry),
            Arc::clone(&lock),
        ));
        let protocol = Arc::new(crate::assist::protocol::AssistProtocol::new(
            Arc::clone(&registry),
            lock,
            Arc::clone(&layer),
        ));
        let sock = dir.path().join("assist.sock");
        let socket = Arc::new(tokio::sync::Mutex::new(AssistSocket::new(
            sock.clone(),
            Arc::clone(&registry),
            protocol,
            chronicle_ipc::CancellationToken::new(),
        )));
        socket.lock().await.startup().await.unwrap();
        assert!(!sock.exists(), "assist.sock stays closed");
        let handler = handler.with_assistants(Arc::clone(&registry), socket, layer);
        assert!(
            matches!(
                handler.handle(Request::Status),
                Response::Status { ok: true, .. }
            ),
            "the capture side answers"
        );
        assert_eq!(
            refused(handler.handle(Request::AssistantList)),
            ErrorCode::AssistantsUnavailable,
            "the table is still unreadable"
        );

        db.execute_batch("ALTER TABLE assistants_hidden RENAME TO assistants")
            .unwrap();
        let unavailable = [
            add(&handler, "Another"),
            handler.handle(Request::AssistantChange {
                id: helper,
                limits: limits(true, false),
            }),
            handler.handle(Request::AssistantRenew { id: helper }),
            handler.handle(Request::AssistantRemove { id: helper }),
            handler.handle(Request::AssistantReads {
                id: None,
                before: None,
                limit: 200,
            }),
        ];
        for reply in unavailable {
            assert_eq!(refused(reply), ErrorCode::AssistantsUnavailable);
        }
        let rows = storage.load_assistants().await.unwrap();
        assert_eq!(rows.len(), 2, "no add while the list isn't loaded");
        let ops = StorageCleanupOps::new(Arc::clone(&storage), Arc::new(|| false))
            .with_assist(Arc::clone(&registry));
        let pruned = ops.prune_assist(i64::MAX).await.unwrap();
        assert_eq!(
            pruned, None,
            "nothing is pruned while the list isn't loaded"
        );

        let Response::AssistantList {
            ok: true,
            assistants,
            socket_open,
            ..
        } = handler.handle(Request::AssistantList)
        else {
            panic!("expected a list once the table reads again");
        };
        assert!(registry.is_loaded());
        let ids: Vec<i64> = assistants.iter().map(|i| i.id).collect();
        assert_eq!(ids, [helper]);
        assert_eq!(socket_open, Some(true), "the load opened assist.sock");
        assert!(sock.exists());
        added(add(&handler, "Another"));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn assistants_token_appears_only_in_the_add_reply() {
        let (handler, _registry, _clock, layer, _dir) =
            handler_with_assistants(SocketPlace::InTheDataRoot).await;
        let reply = add(&handler, "Helper");
        let Response::AssistantAdded {
            ok: true,
            id,
            token,
            ..
        } = &reply
        else {
            panic!("expected an add, got {reply:?}");
        };
        let (id, token) = (*id, token.as_str().to_owned());
        assert!(
            serde_json::to_string(&reply).unwrap().contains(&token),
            "the add reply carries it"
        );
        assert!(
            !format!("{reply:?}").contains(&token),
            "its Debug output doesn't"
        );
        layer.serve(id, Arc::new(EmptyRead)).await;

        let later = [
            handler.handle(Request::AssistantList),
            handler.handle(Request::AssistantChange {
                id,
                limits: limits(true, false),
            }),
            handler.handle(Request::AssistantRenew { id }),
            handler.handle(Request::AssistantReads {
                id: None,
                before: None,
                limit: 200,
            }),
            add(&handler, "Helper"),
            handler.handle(Request::Status),
            handler.handle(Request::AssistantRemove { id }),
        ];
        for reply in &later {
            let json = serde_json::to_string(reply).unwrap();
            assert!(!json.contains(&token), "a later reply holds the token");
            assert!(
                !format!("{reply:?}").contains(&token),
                "a Debug output holds it"
            );
        }
    }

    /// Today's whole cap, logged for `id` at `at_ms`, so a read on that day is
    /// refused inside the slot once the day is summed.
    async fn spend_the_day(handler: &DaemonHandler, id: i64, at_ms: i64) {
        let entry = chronicle_storage::assistants::NewReadLogEntry {
            tokens: 500_000,
            ..log_entry(id, at_ms)
        };
        handler.storage_for_test().commit_read(entry).await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn assistants_status_keeps_a_first_read_refused_inside_the_slot() {
        let (handler, _registry, clock, layer, _dir) =
            handler_with_assistants(SocketPlace::InTheDataRoot).await;
        let (id, _) = added(add(&handler, "Helper"));
        clock.set_now_ms(T0 + DAY_MS);
        spend_the_day(&handler, id, T0 + DAY_MS).await;

        let reply = String::from_utf8(layer.serve(id, Arc::new(EmptyRead)).await).unwrap();
        assert!(
            reply.contains("daily_cap_reached"),
            "refused inside the slot: {reply}"
        );
        assert_eq!(
            status_block(&handler),
            Some(chronicle_ipc::AssistantReading {
                id,
                name: AssistantName::new("Helper"),
                last_read_at_ms: None,
                reading: false,
            }),
            "a read took the slot, so the block stays"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn assistants_status_keeps_the_read_that_ran_over_a_later_refusal() {
        let (handler, _registry, clock, layer, _dir) =
            handler_with_assistants(SocketPlace::InTheDataRoot).await;
        let (first, _) = added(add(&handler, "First"));
        let (second, _) = added(add(&handler, "Second"));
        clock.set_now_ms(T0 + 5_000);
        let reply = String::from_utf8(layer.serve(first, Arc::new(EmptyRead)).await).unwrap();
        assert!(
            !reply.contains(r#""type":"error""#),
            "the first read is served: {reply}"
        );

        clock.set_now_ms(T0 + DAY_MS);
        spend_the_day(&handler, second, T0 + DAY_MS).await;
        let reply = String::from_utf8(layer.serve(second, Arc::new(EmptyRead)).await).unwrap();
        assert!(
            reply.contains("daily_cap_reached"),
            "refused inside the slot: {reply}"
        );
        assert_eq!(
            status_block(&handler),
            Some(chronicle_ipc::AssistantReading {
                id: first,
                name: AssistantName::new("First"),
                last_read_at_ms: Some(T0 + 5_000),
                reading: false,
            }),
            "the read that ran, with its end time"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn assistants_list_logs_a_failed_socket_open_once_and_then_its_recovery() {
        let (handler, _mic, _atom, _cap, _paused, _ss, _tcell, dir) =
            handler_with_full_channels(8, true).await;
        let storage = handler.storage_for_test();
        storage
            .insert_assistant("Helper", [7; 32], T0, None, true, true, false)
            .await
            .unwrap();
        let clock: Arc<dyn crate::assist::clock::Clock> =
            Arc::new(crate::assist::clock::TestClock::new(T0, 0));
        let registry = Registry::load(storage, clock).await.unwrap();
        let lock: crate::assist::protocol::LockProbe =
            Arc::new(|| crate::session_lock::LockReading::Unlocked);
        let layer = Arc::new(crate::assist::layer::Layer::new(
            Arc::clone(&registry),
            Arc::clone(&lock),
        ));
        let protocol = Arc::new(crate::assist::protocol::AssistProtocol::new(
            Arc::clone(&registry),
            lock,
            Arc::clone(&layer),
        ));
        let folder = dir.path().join("later");
        let socket = Arc::new(tokio::sync::Mutex::new(AssistSocket::new(
            folder.join("assist.sock"),
            Arc::clone(&registry),
            protocol,
            chronicle_ipc::CancellationToken::new(),
        )));
        let handler = handler.with_assistants(Arc::clone(&registry), socket, layer);

        let log = crate::test_log::start();
        for _ in 0..3 {
            handler.handle(Request::AssistantList);
        }
        std::fs::create_dir(&folder).unwrap();
        handler.handle(Request::AssistantList);
        let lines = log.take();
        crate::test_log::assert_no_path(&lines);
        let warned =
            crate::test_log::matching(&lines, log::Level::Warn, "did not open on a later try");
        assert_eq!(warned.len(), 1, "one warning for three failures: {lines:?}");
        let recovered = crate::test_log::matching(
            &lines,
            log::Level::Info,
            "assist.sock opened on a later try after 3 failures",
        );
        assert_eq!(recovered.len(), 1, "{lines:?}");
    }

    /// A handler over a socket at `<dir>/<folder>/assist.sock` that `cancel`
    /// stops. The socket's startup hasn't run.
    async fn handler_over_socket_in(
        folder: &str,
        cancel: chronicle_ipc::CancellationToken,
        one_listed: bool,
    ) -> (
        DaemonHandler,
        Arc<Registry>,
        std::path::PathBuf,
        tempfile::TempDir,
    ) {
        let (handler, _mic, _atom, _cap, _paused, _ss, _tcell, dir) =
            handler_with_full_channels(8, true).await;
        let storage = handler.storage_for_test();
        if one_listed {
            storage
                .insert_assistant("Helper", [7; 32], T0, None, true, true, false)
                .await
                .unwrap();
        }
        let clock: Arc<dyn crate::assist::clock::Clock> =
            Arc::new(crate::assist::clock::TestClock::new(T0, 0));
        let registry = Registry::load(storage, clock).await.unwrap();
        let lock: crate::assist::protocol::LockProbe =
            Arc::new(|| crate::session_lock::LockReading::Unlocked);
        let layer = Arc::new(crate::assist::layer::Layer::new(
            Arc::clone(&registry),
            Arc::clone(&lock),
        ));
        let protocol = Arc::new(crate::assist::protocol::AssistProtocol::new(
            Arc::clone(&registry),
            lock,
            Arc::clone(&layer),
        ));
        let folder = dir.path().join(folder);
        let socket = Arc::new(tokio::sync::Mutex::new(AssistSocket::new(
            folder.join("assist.sock"),
            Arc::clone(&registry),
            protocol,
            cancel,
        )));
        let handler = handler.with_assistants(Arc::clone(&registry), socket, layer);
        (handler, registry, folder, dir)
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn assistants_first_add_after_shutdown_starts_saves_nothing() {
        let cancel = chronicle_ipc::CancellationToken::new();
        let (handler, registry, folder, _dir) =
            handler_over_socket_in(".", cancel.clone(), false).await;
        cancel.cancel();

        assert_eq!(
            refused(add(&handler, "Helper")),
            ErrorCode::AssistSocketFailed
        );
        assert_eq!(registry.list_len(), 0, "no map entry");
        assert!(registry.listed().is_empty());
        assert!(
            handler
                .storage_for_test()
                .load_assistants()
                .await
                .unwrap()
                .is_empty(),
            "no row"
        );
        assert!(
            !folder.join("assist.sock").exists(),
            "the socket stays closed"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn assistants_later_add_after_shutdown_starts_saves_nothing() {
        let cancel = chronicle_ipc::CancellationToken::new();
        let (handler, registry, folder, _dir) =
            handler_over_socket_in(".", cancel.clone(), true).await;
        assert!(
            matches!(
                handler.handle(Request::AssistantList),
                Response::AssistantList {
                    ok: true,
                    socket_open: Some(true),
                    ..
                }
            ),
            "the list opens the socket before the cancel"
        );
        assert!(folder.join("assist.sock").exists());
        cancel.cancel();

        assert_eq!(
            refused(add(&handler, "Second")),
            ErrorCode::AssistSocketFailed
        );
        assert_eq!(registry.list_len(), 1, "no new map entry");
        assert_eq!(
            handler
                .storage_for_test()
                .load_assistants()
                .await
                .unwrap()
                .len(),
            1,
            "no new row"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn assistants_add_with_a_long_path_after_shutdown_starts_saves_nothing() {
        let cancel = chronicle_ipc::CancellationToken::new();
        let long = "p".repeat(crate::MAX_SOCKET_PATH_BYTES);
        let (handler, registry, _folder, _dir) =
            handler_over_socket_in(&long, cancel.clone(), false).await;
        cancel.cancel();

        assert_eq!(
            refused(add(&handler, "Helper")),
            ErrorCode::AssistSocketFailed
        );
        assert_eq!(registry.list_len(), 0, "no map entry");
        assert!(
            handler
                .storage_for_test()
                .load_assistants()
                .await
                .unwrap()
                .is_empty(),
            "no row"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn assistants_remove_that_opens_the_socket_logs_the_owed_recovery() {
        let (handler, _registry, folder, _dir) =
            handler_over_socket_in("later", chronicle_ipc::CancellationToken::new(), true).await;
        let log = crate::test_log::start();
        let (second, _) = added(add(&handler, "Second"));
        let (third, _) = added(add(&handler, "Third"));
        assert!(matches!(
            handler.handle(Request::AssistantRemove { id: third }),
            Response::AssistantRemoved { ok: true }
        ));
        for _ in 0..3 {
            handler.handle(Request::AssistantList);
        }
        std::fs::create_dir(&folder).unwrap();
        assert!(matches!(
            handler.handle(Request::AssistantRemove { id: second }),
            Response::AssistantRemoved { ok: true }
        ));
        let lines = log.take();
        assert!(folder.join("assist.sock").exists(), "the remove opened it");
        let recovered = crate::test_log::matching(
            &lines,
            log::Level::Info,
            "assist.sock opened on a later try after 6 failures",
        );
        assert_eq!(recovered.len(), 1, "{lines:?}");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn assistants_add_that_opens_the_socket_logs_the_owed_recovery() {
        let (handler, _registry, folder, _dir) =
            handler_over_socket_in("later", chronicle_ipc::CancellationToken::new(), true).await;

        let log = crate::test_log::start();
        for _ in 0..3 {
            handler.handle(Request::AssistantList);
        }
        std::fs::create_dir(&folder).unwrap();
        added(add(&handler, "Second"));
        let lines = log.take();
        assert!(folder.join("assist.sock").exists(), "the add opened it");
        let recovered = crate::test_log::matching(
            &lines,
            log::Level::Info,
            "assist.sock opened on a later try after 3 failures",
        );
        assert_eq!(recovered.len(), 1, "{lines:?}");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn assistants_list_logs_a_failed_load_once_and_then_its_recovery() {
        let (handler, _mic, _atom, _cap, _paused, _ss, _tcell, dir) =
            handler_with_full_channels(8, true).await;
        let storage = handler.storage_for_test();
        let db = rusqlite::Connection::open(dir.path().join("chronicle.db")).unwrap();
        db.execute_batch("ALTER TABLE assistants RENAME TO assistants_hidden")
            .unwrap();
        let clock: Arc<dyn crate::assist::clock::Clock> =
            Arc::new(crate::assist::clock::TestClock::new(T0, 0));
        let registry = Registry::open(Arc::clone(&storage), clock).await;
        let lock: crate::assist::protocol::LockProbe =
            Arc::new(|| crate::session_lock::LockReading::Unlocked);
        let layer = Arc::new(crate::assist::layer::Layer::new(
            Arc::clone(&registry),
            Arc::clone(&lock),
        ));
        let protocol = Arc::new(crate::assist::protocol::AssistProtocol::new(
            Arc::clone(&registry),
            lock,
            Arc::clone(&layer),
        ));
        let socket = Arc::new(tokio::sync::Mutex::new(AssistSocket::new(
            dir.path().join("assist.sock"),
            Arc::clone(&registry),
            protocol,
            chronicle_ipc::CancellationToken::new(),
        )));
        let handler = handler.with_assistants(Arc::clone(&registry), socket, layer);

        let log = crate::test_log::start();
        for _ in 0..2 {
            assert_eq!(
                refused(handler.handle(Request::AssistantList)),
                ErrorCode::AssistantsUnavailable
            );
        }
        db.execute_batch("ALTER TABLE assistants_hidden RENAME TO assistants")
            .unwrap();
        assert!(matches!(
            handler.handle(Request::AssistantList),
            Response::AssistantList { ok: true, .. }
        ));
        let lines = log.take();
        crate::test_log::assert_no_path(&lines);
        let warned = crate::test_log::matching(
            &lines,
            log::Level::Warn,
            "the assistant list did not load on a later try",
        );
        assert_eq!(warned.len(), 1, "one warning for two failures: {lines:?}");
        let recovered = crate::test_log::matching(
            &lines,
            log::Level::Info,
            "the assistant list loaded on a later try after 2 failures",
        );
        assert_eq!(recovered.len(), 1, "{lines:?}");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn assistants_read_log_failure_is_logged_once_and_then_its_recovery() {
        let (handler, _registry, _clock, _layer, dir) =
            handler_with_assistants(SocketPlace::InTheDataRoot).await;
        added(add(&handler, "Helper"));
        let db = rusqlite::Connection::open(dir.path().join("chronicle.db")).unwrap();
        db.execute_batch("ALTER TABLE assist_reads RENAME TO assist_reads_hidden")
            .unwrap();
        let page = || {
            handler.handle(Request::AssistantReads {
                id: None,
                before: None,
                limit: 10,
            })
        };

        let log = crate::test_log::start();
        for _ in 0..2 {
            assert_eq!(refused(page()), ErrorCode::InvalidRequest);
        }
        db.execute_batch("ALTER TABLE assist_reads_hidden RENAME TO assist_reads")
            .unwrap();
        assert!(matches!(page(), Response::AssistantReads { ok: true, .. }));
        let lines = log.take();
        crate::test_log::assert_no_path(&lines);
        let warned =
            crate::test_log::matching(&lines, log::Level::Warn, "the read log was not read");
        assert_eq!(warned.len(), 1, "one warning for two failures: {lines:?}");
        let recovered = crate::test_log::matching(
            &lines,
            log::Level::Info,
            "the read log was read again after 2 failures",
        );
        assert_eq!(recovered.len(), 1, "{lines:?}");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn assistants_status_keeps_a_removed_reader_until_it_is_pruned() {
        use crate::retention_task::{CleanupOps, StorageCleanupOps};

        let (handler, registry, clock, layer, _dir) =
            handler_with_assistants(SocketPlace::InTheDataRoot).await;
        let storage = handler.storage_for_test();
        storage.set_config("retention_days", "1").await.unwrap();
        let (id, _) = added(add(&handler, "Helper"));
        clock.set_now_ms(T0 + 5_000);
        let reply = String::from_utf8(layer.serve(id, Arc::new(EmptyRead)).await).unwrap();
        assert!(
            !reply.contains(r#""type":"error""#),
            "the read is served: {reply}"
        );
        assert_eq!(
            storage
                .read_log_page(Some(id), None, 10)
                .await
                .unwrap()
                .len(),
            1,
            "the served read wrote its log row"
        );
        assert!(matches!(
            handler.handle(Request::AssistantRemove { id }),
            Response::AssistantRemoved { ok: true }
        ));
        assert_eq!(
            status_block(&handler).map(|b| (b.id, b.name)),
            Some((id, AssistantName::new("Helper"))),
            "a removed assistant that isn't pruned still names the block"
        );

        clock.set_now_ms(T0 + 10 * DAY_MS);
        let ops = StorageCleanupOps::new(Arc::clone(&storage), Arc::new(|| false))
            .with_assist(Arc::clone(&registry));
        let pruned = ops
            .prune_assist(i64::MAX)
            .await
            .unwrap()
            .expect("the list is loaded");
        assert!(pruned.assistant_ids.contains(&id), "{pruned:?}");
        assert_eq!(
            status_block(&handler),
            None,
            "a pruned reader leaves the block out"
        );
    }

    #[test]
    fn excluded_app_end_reason_maps_to_the_wire() {
        use chronicle_storage::screen_timeline::{BreakReason, EndReason};
        assert_eq!(
            wire_reason(BreakReason::Ended(EndReason::ExcludedApp)),
            chronicle_ipc::BreakReason::ExcludedApp
        );
    }

    fn exclusion_with(ids: &[&str]) -> Arc<chronicle_capture::exclusion::ExclusionState> {
        let state = chronicle_capture::exclusion::ExclusionState::new(Arc::new(
            chronicle_capture::windows::MacWindows,
        ));
        state.set_excluded(ids.iter().map(|s| s.to_string()));
        Arc::new(state)
    }

    /// A handler wired to `state`, with the loop's end of the list channel.
    async fn excluding_handler(
        state: Arc<chronicle_capture::exclusion::ExclusionState>,
    ) -> (
        DaemonHandler,
        tokio::sync::mpsc::Receiver<ExclusionCommand>,
        tempfile::TempDir,
    ) {
        let (handler, _model_rx, _tcell, dir) = handler_with_model_channel(8, true).await;
        let (tx, rx) = tokio::sync::mpsc::channel(8);
        (handler.with_exclusion(state, tx), rx, dir)
    }

    fn set(ids: &[&str]) -> Request {
        Request::SetExcludedApps {
            bundle_ids: ids.iter().map(|s| s.to_string()).collect(),
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn get_excluded_apps_is_refused_before_the_boot_load() {
        let (handler, _model_rx, _tcell, _dir) = handler_with_model_channel(8, false).await;
        let (tx, _rx) = tokio::sync::mpsc::channel(8);
        let handler = handler.with_exclusion(exclusion_with(&[]), tx);
        assert_eq!(
            refused(handler.handle(Request::GetExcludedApps)),
            ErrorCode::InvalidRequest
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn get_excluded_apps_returns_the_in_memory_list() {
        let (handler, _rx, _dir) =
            excluding_handler(exclusion_with(&["com.example.b", "com.example.a"])).await;
        assert_eq!(
            handler.handle(Request::GetExcludedApps),
            Response::GetExcludedApps {
                ok: true,
                bundle_ids: vec!["com.example.a".into(), "com.example.b".into()],
            }
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn set_excluded_apps_with_one_bad_id_changes_nothing() {
        let state = exclusion_with(&["com.example.a"]);
        let (handler, mut rx, dir) = excluding_handler(Arc::clone(&state)).await;
        let resp = handler.handle(set(&["com.example.b", "not a bundle id"]));
        assert!(matches!(
            resp,
            Response::Error {
                code: ErrorCode::InvalidRequest,
                ..
            }
        ));
        assert!(rx.try_recv().is_err(), "nothing reached the loop");
        assert_eq!(state.excluded(), ["com.example.a"]);
        assert!(matches!(
            crate::settings::read_excluded_apps(dir.path()).unwrap(),
            crate::settings::ExcludedRead::FirstRun
        ));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn set_excluded_apps_refuses_chronicle_ui() {
        let (handler, mut rx, _dir) = excluding_handler(exclusion_with(&[])).await;
        let resp = handler.handle(set(&[chronicle_capture::engine::UI_BUNDLE_ID]));
        assert!(matches!(resp, Response::Error { .. }));
        assert!(rx.try_recv().is_err());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn set_excluded_apps_over_64_is_refused() {
        let (handler, mut rx, _dir) = excluding_handler(exclusion_with(&[])).await;
        let ids: Vec<String> = (0..65).map(|i| format!("com.example.app{i}")).collect();
        let resp = handler.handle(Request::SetExcludedApps { bundle_ids: ids });
        assert!(matches!(resp, Response::Error { .. }));
        assert!(rx.try_recv().is_err());
    }

    /// Answers the next list change with `reply`, as the event loop would.
    fn answer(mut rx: tokio::sync::mpsc::Receiver<ExclusionCommand>, reply: (bool, Vec<String>)) {
        std::thread::spawn(move || {
            let cmd = rx.blocking_recv().unwrap();
            cmd.reply.send(reply).unwrap();
        });
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn set_excluded_apps_write_failure_keeps_the_old_list() {
        let (handler, rx, _dir) = excluding_handler(exclusion_with(&["com.example.a"])).await;
        answer(rx, (false, vec!["com.example.a".into()]));
        assert_eq!(
            handler.handle(set(&["com.example.b"])),
            Response::SetExcludedApps {
                ok: false,
                bundle_ids: vec!["com.example.a".into()],
            }
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn set_excluded_apps_replies_with_the_stored_list() {
        let (handler, rx, _dir) = excluding_handler(exclusion_with(&[])).await;
        answer(
            rx,
            (true, vec!["com.example.a".into(), "com.example.b".into()]),
        );
        assert_eq!(
            handler.handle(set(&["com.example.b", "com.example.a", "com.example.a"])),
            Response::SetExcludedApps {
                ok: true,
                bundle_ids: vec!["com.example.a".into(), "com.example.b".into()],
            }
        );
    }

    fn status_hold(resp: Response) -> Option<chronicle_ipc::ExclusionHold> {
        match resp {
            Response::Status { data, .. } => data.exclusion_hold,
            other => panic!("expected Status, got {other:?}"),
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn status_reports_the_current_hold() {
        let state = exclusion_with(&["com.example.a"]);
        let (handler, _rx, _dir) = excluding_handler(Arc::clone(&state)).await;
        assert_eq!(status_hold(handler.handle(Request::Status)), None);
        state.set_settings_unreadable(true);
        let hold = status_hold(handler.handle(Request::Status)).unwrap();
        assert_eq!(
            hold.kind,
            chronicle_ipc::ExclusionHoldKind::SettingsUnreadable
        );
        assert_eq!(hold.bundle_id, None);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn status_omits_settings_unreadable_while_the_budget_holds_capture() {
        let state = exclusion_with(&["com.example.a"]);
        state.set_settings_unreadable(true);
        let (handler, _rx, _dir) = excluding_handler(state).await;
        let phase = Arc::new(AtomicU8::new(CapturePhase::Held as u8));
        let handler = handler.with_capture_phase(phase);
        assert_eq!(status_hold(handler.handle(Request::Status)), None);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn get_excluded_apps_fails_while_settings_are_unreadable() {
        let state = exclusion_with(&["com.example.a"]);
        state.set_settings_unreadable(true);
        let (handler, _rx, _dir) = excluding_handler(Arc::clone(&state)).await;
        assert_eq!(
            handler.handle(Request::GetExcludedApps),
            Response::GetExcludedApps {
                ok: false,
                bundle_ids: vec![],
            }
        );
        state.set_settings_unreadable(false);
        assert!(matches!(
            handler.handle(Request::GetExcludedApps),
            Response::GetExcludedApps { ok: true, .. }
        ));
    }
}
