//! IPC server for Chronicle.
//!
//! Listens on a Unix domain socket and handles JSON request/response
//! communication with the Chronicle UI.

#![allow(
    clippy::disallowed_macros,
    reason = "the guard covers the daemon only; a library crate limits its own per-item lines (ADR-029)"
)]

use serde::{Deserialize, Serialize};

mod retention;
pub use retention::{DEFAULT_RETENTION_DAYS, MAX_RETENTION_DAYS, Rejected, Retention};
mod data_root;
pub use data_root::{APP_GROUP_ID, DataRootError, data_root};
pub mod assist;

// ---------------------------------------------------------------------------
// Protocol messages
// ---------------------------------------------------------------------------

/// A request from the UI to the daemon.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Request {
    Status,
    /// Turn microphone capture on or off at runtime.
    SetMicEnabled {
        enabled: bool,
    },
    /// Search screenshots, audio transcripts, or both. A request without
    /// `filter` searches screenshots only.
    Search {
        query: String,
        limit: u32,
        offset: u32,
        #[serde(default)]
        filter: Option<SearchFilter>,
    },
    /// Fetch one audio segment by row id.
    GetAudioSegment {
        id: i64,
    },
    /// Decode one audio segment for playback. `start_timestamp_ms` must match
    /// the row, because SQLite reuses row ids after retention deletes rows.
    PreparePlayback {
        id: i64,
        start_timestamp_ms: i64,
    },
    /// Mix up to 60 s of stored audio from `from_ms` into one WAV.
    PreparePlaybackRange {
        from_ms: i64,
    },
    /// What was recorded on every display in `[from_ms, to_ms)`, at most 24 h.
    /// A reply that would be too long covers less, and says so with `more`.
    GetScreenTimeline {
        from_ms: i64,
        to_ms: i64,
        /// Set by a player that opens, and again after it reconnects. The reply
        /// then waits up to 500 ms for the daemon to leave ChronicleUI out of
        /// its captures.
        #[serde(default)]
        opening: bool,
    },
    /// The pictures of one display in `[from_ms, to_ms)`, at most 24 h.
    GetFrames {
        display_id: String,
        from_ms: i64,
        to_ms: i64,
        /// 0 asks for every picture. A larger step asks for one picture for each
        /// recorded stretch in each step of the clock.
        #[serde(default)]
        step_ms: i64,
    },
    /// Pause screen + audio capture. Persists across daemon restarts via
    /// the settings file. Mic toggle (CHR-103) remains a separate granular
    /// control; pause is the master switch.
    PauseCapture,
    /// Resume capture. Mic is restored to its persisted `mic_enabled`
    /// preference.
    ResumeCapture,
    /// Switch the active whisper model, downloading it first if needed.
    ///
    /// Replies as soon as the operation is accepted or rejected; it never
    /// waits for the download or the load (AD-9). Progress is observed via
    /// `Status`. `variant` is validated against the allow-list daemon-side —
    /// an unknown value is a rejection, not an error response.
    SetWhisperModel {
        variant: String,
    },
    /// Change how long data is kept. `days` of 0 keeps it forever. It is signed,
    /// so a negative value gets this request's refusal, not a parse error.
    ///
    /// A period shorter than the stored one is stored only when `confirmed`.
    SetRetention {
        days: i64,
        confirmed: bool,
    },
    /// The bundle ids whose windows capture leaves out.
    GetExcludedApps,
    /// Replace the excluded list. One invalid id, ChronicleUI's id, or more
    /// than 64 ids refuses the whole request with `Error`, and nothing changes.
    SetExcludedApps {
        bundle_ids: Vec<String>,
    },
    /// Add an assistant. Only this request's reply carries the token. The
    /// daemon alone decides whether a name is allowed and whether it is
    /// taken. The app needs no name rule of its own. It should send the name
    /// as typed and show `bad_name` or `name_taken` when the daemon refuses it.
    AssistantAdd {
        name: AssistantName,
        limits: AssistantLimitsWire,
    },
    /// Every assistant on the list, expired ones included.
    AssistantList,
    /// Replace an assistant's limits. It doesn't renew the assistant.
    AssistantChange {
        id: i64,
        limits: AssistantLimitsWire,
    },
    /// Restart an assistant's 30 days.
    AssistantRenew {
        id: i64,
    },
    AssistantRemove {
        id: i64,
    },
    /// Read-log entries, newest first, at most 200. `before` is the last
    /// entry of the previous page. `id` keeps one assistant's entries.
    AssistantReads {
        #[serde(default)]
        id: Option<i64>,
        #[serde(default)]
        before: Option<ReadCursor>,
        limit: u32,
    },
}

/// The first message on every connection. Carries the shared secret.
#[derive(Clone, Serialize, Deserialize)]
pub struct Hello {
    #[serde(rename = "type")]
    pub kind: HelloTag,
    pub secret: String,
}

/// The `type` tag of a hello message. A one-variant enum, so a line with any
/// other `type` fails to parse as a `Hello` or a `HelloAck`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum HelloTag {
    #[serde(rename = "hello")]
    Hello,
}

impl std::fmt::Debug for Hello {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Hello")
            .field("secret", &"<redacted>")
            .finish()
    }
}

/// The daemon's reply to a hello whose secret matched.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HelloAck {
    #[serde(rename = "type")]
    pub kind: HelloTag,
    pub ok: bool,
}

/// Stable, machine-readable error code on an error response.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorCode {
    /// Request line exceeded the maximum length.
    RequestTooLarge,
    /// Request bytes were not valid UTF-8.
    InvalidUtf8,
    /// Request was valid UTF-8 but not a valid `Request` JSON value —
    /// malformed JSON, unknown `type`, or schema mismatch. Also sent when a
    /// valid request could not be carried out, such as `get_audio_segment` or
    /// `prepare_playback` failing in storage. Most messages name the request.
    /// `prepare_playback`, `prepare_playback_range`, `get_screen_timeline` and
    /// `get_frames` send a fixed message and log the cause.
    InvalidRequest,
    /// An assistant add or change switched off both screen text and transcripts.
    NoSource,
    /// `max_age_days` is outside 1 to 3,650.
    BadLimits,
    /// The name is empty, longer than 64 characters, or holds a refused
    /// character. The daemon counts Unicode code points.
    BadName,
    /// An assistant on the list has a name that matches this one once each is
    /// lower-cased, upper-cased, then lower-cased again.
    NameTaken,
    /// The list already holds 16 assistants.
    TooManyAssistants,
    /// No assistant on the list has this id.
    UnknownAssistant,
    /// `assist.sock` didn't open, or the daemon is stopping. Nothing was added.
    AssistSocketFailed,
    /// The assistant list didn't load from the database.
    AssistantsUnavailable,
}

/// Current microphone capture state, reported to the UI.
///
/// `#[repr(u8)]` so the daemon can publish it through an `AtomicU8` for the
/// `Status` read path (mirrors `chronicle_capture::EngineState`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[repr(u8)]
pub enum MicState {
    /// Microphone capture is off.
    #[default]
    Off = 0,
    /// Microphone capture is on.
    On = 1,
    /// A toggle failed because microphone permission is not granted.
    PermissionDenied = 2,
    /// A toggle failed for another reason (see daemon logs).
    Error = 3,
    /// The microphone could not start because no input device is connected.
    NoDevice = 4,
}

impl MicState {
    /// Reconstruct from the `u8` published in an `AtomicU8`. Any unknown
    /// value maps to `Off` — the safe default.
    pub fn from_u8(value: u8) -> Self {
        match value {
            1 => MicState::On,
            2 => MicState::PermissionDenied,
            3 => MicState::Error,
            4 => MicState::NoDevice,
            _ => MicState::Off,
        }
    }
}

/// A response from the daemon to the UI.
///
/// The `Error.code` field is required (no `#[serde(default)]`), because only a
/// same-version client decodes `Error`. Cross-version decoding in general is out
/// of scope until protocol version negotiation (CHR-77). An additive field such
/// as `pending` still carries `#[serde(default)]`, so a reply from an older
/// daemon decodes.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
// `Response::Status` is inherently the fat variant: it carries the whole
// StatusData block while most variants carry an ok flag. Boxing it would add a
// heap allocation per response and churn every construction and match site, for
// a warning with no runtime consequence on a type that is built once per
// request and immediately serialized. CHR-34's two counters pushed the gap
// from 200 to 216 bytes and tripped the default threshold.
#[allow(clippy::large_enum_variant)]
pub enum Response {
    Status {
        ok: bool,
        data: StatusData,
    },
    /// Result of a `SetMicEnabled` request. `ok` is true only when `state` is
    /// `On` or `Off`.
    SetMicEnabled {
        ok: bool,
        state: MicState,
        /// `true` means the daemon accepted the command, but no completion
        /// reply arrived before the wait expired, so `ok` is false. The command
        /// is processed unless the daemon shuts down first, and `state` is only
        /// a snapshot.
        #[serde(default)]
        pending: bool,
    },
    /// Result of a `Search` request.
    Search {
        ok: bool,
        hits: Vec<SearchHit>,
    },
    /// Result of a `GetAudioSegment` request. `segment: None` when the id is
    /// not in the database, such as after retention cleanup.
    GetAudioSegment {
        ok: bool,
        segment: Option<AudioSegmentDetail>,
    },
    /// Result of a `PreparePlayback` request. `playback: None` when no row has
    /// this id and start, such as after retention cleanup.
    PreparePlayback {
        ok: bool,
        playback: Option<Playback>,
    },
    /// Result of a `PreparePlaybackRange` request. `range` is `None` when
    /// nothing plays from `from_ms`, and then `stop` says why.
    PreparePlaybackRange {
        ok: bool,
        range: Option<PlaybackRange>,
        run: Option<PlaybackRun>,
        stop: Option<PlaybackStop>,
    },
    /// Result of a `GetScreenTimeline` request.
    GetScreenTimeline {
        ok: bool,
        timeline: ScreenTimeline,
    },
    /// Result of a `GetFrames` request, in time order. The list stops at 600
    /// frames or at the size limit of a screen reply, whichever comes first.
    /// When any picture stands in the range, it holds at least one.
    GetFrames {
        ok: bool,
        frames: Vec<Frame>,
        /// Every frame stored so far, up to this time, is in the list. It is
        /// before `to_ms` only when the list was cut or `to_ms` is still to come.
        /// A picture can be stored a moment late, so to follow the present, ask
        /// again from the last frame's `shown_from_ms`.
        complete_to_ms: i64,
        /// True when the list was cut. Ask again from `complete_to_ms` for the rest.
        more: bool,
    },
    /// Result of a `PauseCapture` request. `paused` is the state after the
    /// command, or the last known state when `ok` is false. `ok: false` when
    /// the daemon isn't ready, the command queue is full or closed, or no
    /// reply arrived.
    PauseCapture {
        ok: bool,
        paused: bool,
        /// Same meaning as `SetMicEnabled::pending`, with `paused` as the
        /// snapshot.
        #[serde(default)]
        pending: bool,
    },
    /// Result of a `ResumeCapture` request. Same `ok` and `paused` meaning as
    /// `PauseCapture`.
    ResumeCapture {
        ok: bool,
        paused: bool,
        /// Same meaning as `SetMicEnabled::pending`, with `paused` as the
        /// snapshot.
        #[serde(default)]
        pending: bool,
    },
    /// Result of `SetWhisperModel`. `ok: false` = unknown variant, an
    /// operation already in flight, or the daemon isn't ready. `status` is
    /// the transcription state after the accept/reject decision.
    SetWhisperModel {
        ok: bool,
        status: TranscriptionStats,
    },
    /// Result of `SetRetention`. `ok` means the period is stored. `ok: false`
    /// with no `needs_confirmation` means it was invalid or the database
    /// failed. The daemon never answers a well-formed one with `Error`, so a
    /// client can read an `Error` as a daemon too old to know it.
    SetRetention {
        ok: bool,
        /// The setting in place after the decision, or `None` when it could not
        /// be read.
        retention: Option<Retention>,
        /// Set when the period is shorter and was not confirmed.
        needs_confirmation: Option<RetentionLoss>,
    },
    /// The excluded list in effect. `ok: false` with an empty list while the
    /// settings file is flagged unreadable, including when its default seed
    /// couldn't be saved, since the list in memory isn't the stored one then.
    GetExcludedApps {
        ok: bool,
        bundle_ids: Vec<String>,
    },
    /// Result of `SetExcludedApps`. `ok: false` means the list was not stored,
    /// or the daemon took too long to say. `bundle_ids` is the list in effect
    /// when it replied.
    SetExcludedApps {
        ok: bool,
        bundle_ids: Vec<String>,
    },
    /// The new assistant's id and token. No other reply carries a token.
    #[serde(rename = "assistant_add")]
    AssistantAdded {
        ok: bool,
        id: i64,
        token: AssistantToken,
        /// The data folder's path is too long for `assist.sock`, so the socket
        /// stays closed. Additive, and left out when false.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        socket_path_too_long: bool,
    },
    AssistantList {
        ok: bool,
        assistants: Vec<AssistantInfo>,
        /// Whether `assist.sock` is open. Additive.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        socket_open: Option<bool>,
        /// The data folder's path is too long for `assist.sock`, so the socket
        /// stays closed. Additive, and left out when false.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        socket_path_too_long: bool,
    },
    #[serde(rename = "assistant_change")]
    AssistantLimitsStored {
        ok: bool,
        limits: AssistantLimitsWire,
    },
    #[serde(rename = "assistant_renew")]
    AssistantRenewed {
        ok: bool,
        expires_at_ms: i64,
    },
    #[serde(rename = "assistant_remove")]
    AssistantRemoved {
        ok: bool,
    },
    AssistantReads {
        ok: bool,
        entries: Vec<AssistantReadEntry>,
    },
    Error {
        ok: bool,
        code: ErrorCode,
        message: String,
    },
}

/// The pictures and sound a shorter period would delete if cleanup ran now.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct RetentionLoss {
    pub screenshots: u64,
    pub audio_segments: u64,
    /// Unix millis. Everything before this is past the period.
    pub cutoff_ms: i64,
}

/// Payload for a successful status response.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StatusData {
    pub uptime_secs: u64,
    pub version: String,
    pub capture: CaptureStats,
    pub ocr: OcrStats,
    pub audio: AudioStats,
    pub storage: StorageStats,
    pub transcription: TranscriptionStats,
    /// Additive (CHR-97). A daemon built before it omits the key. Rust
    /// decodes that to all-`Unavailable`. The Swift UI decodes it to nil.
    #[serde(default)]
    pub permissions: PermissionsStats,
    /// Additive. Left out until an assistant read has taken the read slot.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub assistant_reading: Option<AssistantReading>,
    /// Additive. Capture is held for app exclusion: an excluded app may be on
    /// screen, a check is slow or failed, or the settings can't be read.
    /// Left out when there is no hold, and while the stream-failure budget
    /// holds capture.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exclusion_hold: Option<ExclusionHold>,
}

/// Why capture is held for app exclusion.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExclusionHoldKind {
    Launching,
    NotListed,
    FilterFailed,
    CheckSlow,
    LookupFailed,
    SettingsUnreadable,
}

/// An exclusion hold. `bundle_id` names the app for `launching`, `not_listed`
/// and `filter_failed`, and is left out otherwise.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExclusionHold {
    pub kind: ExclusionHoldKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bundle_id: Option<String>,
    pub since_ms: i64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CaptureStats {
    /// Capture state: "running" | "stopping" | "idle" | "poisoned" | "failed" |
    /// "paused" | "permission_denied" | "held" | "suspended" | "recovering" |
    /// "unknown". Precedence: "paused", "permission_denied", "held",
    /// "suspended", "recovering", then the engine's state, then "unknown".
    /// A client shows any value it doesn't know as not capturing.
    pub state: String,
    pub active_displays: usize,
    /// Frames that passed the exclusion gate and reached the frame channel.
    /// It stays flat while an exclusion hold drops every frame.
    pub frames_captured: u64,
    /// Frames dropped at the capture boundary.
    pub frames_dropped: u64,
    /// Frames fully processed by the pipeline.
    pub frames_processed: u64,
    /// Frames that failed post-capture processing.
    pub frames_failed: u64,
    /// True when capture has been paused via PauseCapture (persists across
    /// daemon restarts via the settings file).
    pub paused: bool,
    /// Why capture is held, while `state` is "held": "stream_deaths" or
    /// "poison_exits". Absent otherwise. A client shows a value it doesn't
    /// know as a plain hold.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub held_reason: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct OcrStats {
    pub enqueued: u64,
    /// Aggregate: channel full + channel closed.
    pub dropped: u64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AudioStats {
    pub segments_persisted: u64,
    pub transcription_enqueued: u64,
    /// Aggregate: channel full (backpressure — the worker is behind) plus channel
    /// closed (the worker died). Treat it as a capacity signal only while the
    /// worker is alive; the two causes are not distinguishable here.
    pub transcription_dropped: u64,
    /// Current microphone capture state.
    pub mic_state: MicState,
}

/// Provisioning lifecycle for the whisper model (CHR-71, design §2.1).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TranscriptionState {
    /// No model file for the configured variant; transcription idle.
    #[default]
    Missing,
    Downloading,
    /// Checksum verification of a finished download (design §2.1) — a
    /// distinct UI-visible step, not part of `Downloading`.
    Verifying,
    /// ggml load into whisper — heavy blocking work, seconds for `medium`.
    Loading,
    Ready,
    Error,
}

/// One allow-listed variant's on-disk situation. `size_bytes` is the actual
/// file size when `downloaded`, the manifest's advertised size otherwise —
/// the UI never hardcodes model sizes.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelEntry {
    pub variant: String,
    pub downloaded: bool,
    pub size_bytes: u64,
}

/// Transcription block of `StatusData`. `variant` is the variant the
/// daemon is acting on; `loaded_variant` is the engine actually serving, if
/// any — they differ after a failed switch ("small failed, still on base").
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TranscriptionStats {
    pub state: TranscriptionState,
    /// The variant the daemon is acting on: the settings value at boot, or
    /// the requested variant during/after a switch attempt. After a failed
    /// switch this differs from persisted settings until restart (persist
    /// happens on success only, AD-10).
    pub variant: String,
    /// The engine actually serving, if any. In `Error` state the UI
    /// branches its copy on this (design §2.2): `None` = initial
    /// provisioning failed, transcription is off; `Some` = a switch
    /// failed and this engine is still serving.
    pub loaded_variant: Option<String>,
    /// Set when and only when `state == Error`.
    pub error: Option<String>,
    /// Download progress; set only while `state == Downloading`.
    pub download_bytes: Option<u64>,
    /// Total from Content-Length; set only while `state == Downloading`
    /// AND once actually known — never `Some(0)`. `None` while downloading
    /// means the total is unknown (indeterminate progress bar).
    pub download_total_bytes: Option<u64>,
    pub models: Vec<ModelEntry>,
    /// Additive (CHR-73). Left out of the JSON when `None`, and decoded to
    /// `None` from an older daemon. Filled only in a `Status` reply.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub backlog: Option<TranscriptionBacklog>,
    /// Additive (CHR-73). Filled only in a `Status` reply.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub speed: Option<TranscriptionSpeed>,
}

/// Audio still waiting for a transcript, and what the backfill is doing.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TranscriptionBacklog {
    /// Segments the backfill would still take. Refreshed every 30 s. Left
    /// out after a failed read, and at startup until the first refresh, so it
    /// never reads as 0.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub segments: Option<u64>,
    /// Their total audio length in ms. Left out with `segments`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub audio_ms: Option<u64>,
    /// A reply without this key decodes as `Unknown`, since its state isn't known.
    #[serde(default = "BackfillState::unknown")]
    pub backfill: BackfillState,
}

/// The backfill loop's current phase. It names where the loop is, not a live
/// reading of power or of live OCR.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BackfillState {
    /// Between passes, not started yet, or stopped. With no backlog it is
    /// caught up. With a backlog, the next pass starts within 600 s while the
    /// loop runs.
    #[default]
    Idle,
    /// A row was sent to the worker. It may still wait behind live jobs.
    Working,
    /// Waiting for external power before the next row.
    WaitingForPower,
    /// Waiting for live OCR to go idle before the next row.
    WaitingForLiveOcr,
    /// No transcription model is loaded.
    NoModel,
    /// A state this build doesn't know (newer daemon), or a reply that left
    /// the state out.
    #[serde(other)]
    Unknown,
}

impl BackfillState {
    fn unknown() -> Self {
        Self::Unknown
    }
}

/// Opus decode plus whisper time since the daemon started: totals, the
/// longest job and the audio length.
/// The time is wall clock at utility QoS. It includes time spent waiting
/// for a CPU.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TranscriptionSpeed {
    /// Jobs that returned a transcript, empty ones included.
    pub segments_timed: u64,
    pub decode_whisper_ms_total: u64,
    pub decode_whisper_ms_max: u64,
    /// Audio length of those jobs, in ms.
    pub audio_ms_total: u64,
    /// `decode_whisper_ms_total` as a percentage of `audio_ms_total`, rounded
    /// up. Mic and system audio share one worker. With both recording, live
    /// work keeps up only under 50. With one source it must be under 100. This
    /// is a lifetime average and can hide a recent slowdown. Left out while
    /// `audio_ms_total` is 0.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub percent_of_audio: Option<u32>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct StorageStats {
    pub db_size_bytes: u64,
    /// Total bytes used by chronicle.db + screenshots/ + audio/ subdirectories.
    pub total_disk_usage_bytes: u64,
    pub screenshot_count: u64,
    pub audio_segment_count: u64,
    /// Unix millis of the oldest record, or None if the database is empty.
    pub oldest_entry_ms: Option<i64>,
    /// What the configured retention means, parsed by `Retention::classify`.
    ///
    /// Replaced a bare day count, which could not say "off" or "unusable".
    /// `None` is a third thing it could not say: the daemon failed to read the
    /// setting and is not claiming a policy. The UI renders that as
    /// "Unavailable" rather than a number. See CHR-33 and ADR-015.
    pub retention: Option<Retention>,
    /// Screenshot rows served to `search` this process lifetime. Audio hits
    /// carry no file path, and `get_frames` sends too many rows to check, so
    /// neither is counted. The denominator for
    /// `media_absent` — a bare absent count cannot be interpreted without it.
    ///
    /// The pair is sampled, not read atomically: `snapshot()` loads the two
    /// counters independently with `Ordering::Relaxed`, so a concurrent serve
    /// can land between them. Treat a ratio above 1.0 as sampling skew, not as
    /// data. (`PipelineCounters::snapshot` lives in chronicle-daemon, not this
    /// crate.)
    pub media_served: u64,
    /// Of those, how many had no file on disk.
    ///
    /// A non-zero value is not by itself an alarm. Cleanup deletes files
    /// before rows within each batch, so a search served during a
    /// cleanup legitimately sees rows whose files are already gone.
    ///
    /// This counter cannot distinguish that from a real problem: it only ever
    /// increments and resets at process start, so one benign hit reads the same
    /// as a persistent fault for the rest of the process lifetime. Compare
    /// across restarts, not within one.
    ///
    /// It also counts *serve events*, not distinct rows — the same missing file
    /// served a hundred times counts a hundred times. Read a large value
    /// against `media_served` before concluding anything from CHR-34's
    /// interpretation table.
    pub media_absent: u64,
}

/// One TCC permission as the daemon last read it through the helper
/// (ADR-022). `Unavailable` means the read failed or has not run yet.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PermissionState {
    Authorized,
    Denied,
    NotDetermined,
    Restricted,
    #[default]
    Unavailable,
}

/// The `permissions` block of `StatusData` (CHR-97).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PermissionsStats {
    pub screen_recording: PermissionState,
    /// Unix millis of the last Screen Recording read, or None before the first one.
    pub screen_recording_checked_at_ms: Option<i64>,
    pub microphone: PermissionState,
    /// Unix millis of the last microphone read, or None before the first one.
    pub microphone_checked_at_ms: Option<i64>,
}

/// One search result row. Mirrors the storage-layer `SearchResult` shape,
/// flattened for wire transport. `id` is a row id in `screenshots` or in
/// `audio_segments`, depending on `source`, so two hits can share one.
///
/// `Eq` is intentionally not derived: `rank: f64` can be NaN and `Eq`'s
/// reflexivity would be violated. Tests use `assert_eq!` which only needs
/// `PartialEq`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SearchHit {
    pub id: i64,
    pub source: SearchHitSource,
    /// Capture time for a screen hit; segment start for an audio hit.
    pub timestamp_ms: i64,
    pub app_name: Option<String>,
    pub app_bundle_id: Option<String>,
    pub window_title: Option<String>,
    /// `None` for an audio hit.
    pub image_path: Option<String>,
    /// The display a screen hit came from. `None` for an audio hit.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_id: Option<String>,
    /// Segment end. `None` for a screen hit.
    pub end_timestamp_ms: Option<i64>,
    /// `"mic"` or `"system"`, as stored. `None` for a screen hit.
    pub audio_source: Option<String>,
    /// FTS5 snippet with `<b>...</b>` markup around matched substrings.
    pub snippet: String,
    /// FTS5 rank within this hit's own source (lower is better). Not
    /// comparable across sources or sections.
    pub rank: f64,
    /// Whether the typed words are side by side in this hit. Search lists the
    /// `true` hits first. Left out when the list has no sections.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub words_together: Option<bool>,
}

/// One audio segment row, as sent over IPC.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AudioSegmentDetail {
    pub id: i64,
    pub start_timestamp_ms: i64,
    pub end_timestamp_ms: i64,
    /// `"mic"` or `"system"`, as stored.
    pub source: String,
    /// `None` when no result is recorded or when no speech was found.
    pub transcript: Option<String>,
    /// `true` when a completed transcription result is recorded.
    pub transcribed: bool,
}

/// A playable file for one audio segment, as sent over IPC.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Playback {
    pub path: String,
    /// Where the segment starts inside `path`. Always 0 while each segment has
    /// its own file.
    pub start_offset_ms: i64,
    pub duration_ms: i64,
}

/// A mixed WAV covering `[from_ms, to_ms)` on the clock, as sent over IPC.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlaybackRange {
    pub path: String,
    pub from_ms: i64,
    pub to_ms: i64,
    /// The stored segments that overlap the range, oldest first.
    #[serde(default)]
    pub segments: Vec<PlaybackSegment>,
}

/// One stored audio segment inside a range.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlaybackSegment {
    pub id: i64,
    pub start_ms: i64,
    pub end_ms: i64,
    /// `"mic"` or `"system"`, as stored.
    pub source: String,
}

/// A stretch of clock time, without its end.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct TimeRange {
    pub from_ms: i64,
    pub to_ms: i64,
}

/// Why a display was not recorded. A client shows a value it doesn't know as
/// unknown.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BreakReason {
    Paused,
    Asleep,
    Locked,
    Permission,
    Fault,
    Quit,
    ClockChanged,
    /// Another display was recorded during the break, and this one was not.
    DisplayNotRecorded,
    /// An exclusion hold paused capture on this display. Any hold kind
    /// counts, so no excluded app need have been on screen.
    ExcludedApp,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct BreakPart {
    pub from_ms: i64,
    pub to_ms: i64,
    /// `None` when no reason is known.
    pub reason: Option<BreakReason>,
}

/// Time with nothing recorded on one display.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecordingBreak {
    /// The break's true start, even before the range. `None` when the display
    /// was never recorded before it.
    pub start_ms: Option<i64>,
    /// The break's true end, even after the range. `None` when the display was
    /// not recorded again.
    pub end_ms: Option<i64>,
    /// The reasons for the break between `from_ms` and `complete_to_ms`, with
    /// no gap between them. Time before `oldest_ms` has none. Ask again for
    /// any other time.
    pub reasons: Vec<BreakPart>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DisplayTimeline {
    pub display_id: String,
    /// Recorded time, cut to the range.
    pub recorded: Vec<TimeRange>,
    pub breaks: Vec<RecordingBreak>,
    /// The newest picture stored for this display, at any time.
    pub newest_picture_ms: Option<i64>,
}

/// What was recorded in a range (ADR-027). It covers `from_ms` up to
/// `complete_to_ms`, and "the range" below means that part.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScreenTimeline {
    /// Before `to_ms` only when the reply was cut to fit or `to_ms` is still to
    /// come.
    pub complete_to_ms: i64,
    /// True when the reply was cut. Ask again from `complete_to_ms` for the rest.
    pub more: bool,
    /// Every display with a stored picture or span, in id order. Empty when no
    /// picture and no sound is stored.
    pub displays: Vec<DisplayTimeline>,
    /// Time when a display or a sound source was recorded, with breaks of 10 s
    /// or less joined. Cut to the range.
    pub runs: Vec<TimeRange>,
    /// The end of the last run before the range. `None` when a run holds
    /// `from_ms`, or none came before.
    pub previous_run_end_ms: Option<i64>,
    /// The start of the first run after the range. `None` when a run goes on
    /// past `complete_to_ms`, or none comes after.
    pub next_run_start_ms: Option<i64>,
    /// The first and last recorded moments stored. `None` with nothing stored.
    pub oldest_ms: Option<i64>,
    pub newest_ms: Option<i64>,
}

/// One picture, as a place in a media file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Frame {
    pub path: String,
    /// Where the picture is in the file. 0 for a still.
    pub media_offset_ms: i64,
    /// The time this picture stands for. It can reach outside the asked range.
    pub shown_from_ms: i64,
    pub shown_to_ms: i64,
    pub captured_at_ms: i64,
    pub screenshot_id: i64,
    /// At most 1,000 characters, like the title.
    pub app_name: Option<String>,
    pub window_title: Option<String>,
}

/// The stretch of stored audio around a range, for the scrubber.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlaybackRun {
    pub start_ms: i64,
    pub end_ms: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PlaybackStopKind {
    Gap,
    Silence,
    End,
}

/// Where playback stops. `resume_found` is false on an `end` stop, and on a
/// `silence` stop whose resume scan found nothing audible, where `resume_at_ms`
/// is the scan's end.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlaybackStop {
    pub kind: PlaybackStopKind,
    pub resume_at_ms: Option<i64>,
    pub resume_found: bool,
}

/// Backing source of a search hit.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SearchHitSource {
    Screen,
    Audio,
}

/// Which sources a search covers. Shared with `chronicle-storage` (ADR-015).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum SearchFilter {
    /// Search both screenshots and audio segments.
    #[serde(rename = "all")]
    All,
    /// Search screenshots only.
    #[serde(rename = "screen")]
    ScreenOnly,
    /// Search audio segments only.
    #[serde(rename = "audio")]
    AudioOnly,
}

/// An assistant's name on the wire. `Debug` leaves the text out.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct AssistantName(String);

impl AssistantName {
    pub fn new(name: impl Into<String>) -> Self {
        Self(name.into())
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Debug for AssistantName {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("AssistantName(…)")
    }
}

/// An assistant's token, sent once in the add reply. `Debug` prints `chra_…`.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct AssistantToken(String);

impl AssistantToken {
    pub fn new(token: impl Into<String>) -> Self {
        Self(token.into())
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Debug for AssistantToken {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("chra_…")
    }
}

/// A query on the wire, in a search request or a read-log row. `Debug` leaves
/// the text out.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct ReadQuery(String);

impl ReadQuery {
    pub fn new(query: impl Into<String>) -> Self {
        Self(query.into())
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Debug for ReadQuery {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ReadQuery(…)")
    }
}

/// What an assistant may read.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct AssistantLimitsWire {
    /// `None` reads everything Chronicle keeps.
    pub max_age_days: Option<u32>,
    pub screen: bool,
    pub audio: bool,
    pub allow_locked: bool,
}

/// The `(at, id)` of the last entry on a read-log page.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReadCursor {
    pub at_ms: i64,
    pub id: i64,
}

/// One assistant on the list. It never carries the token.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AssistantInfo {
    pub id: i64,
    pub name: AssistantName,
    pub limits: AssistantLimitsWire,
    pub added_at_ms: i64,
    pub last_used_at_ms: Option<i64>,
    pub expires_at_ms: i64,
    pub expired: bool,
}

/// One read-log entry. It holds no captured text.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AssistantReadEntry {
    pub id: i64,
    pub assistant_id: i64,
    pub at_ms: i64,
    pub tool: String,
    pub query: Option<ReadQuery>,
    pub result_count: u32,
    pub from_ms: Option<i64>,
    pub to_ms: Option<i64>,
    pub tokens: u32,
}

/// The assistant that holds the read slot now, or whose read ran last, or
/// else that took the slot last. `reading` is true while a read holds the
/// slot.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AssistantReading {
    pub id: i64,
    pub name: AssistantName,
    /// When the last read ended. Left out until one has.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_read_at_ms: Option<i64>,
    pub reading: bool,
}

// ---------------------------------------------------------------------------
// Handler trait
// ---------------------------------------------------------------------------

/// Maps incoming requests to responses.
///
/// Implemented by the daemon to provide business logic. The IPC server
/// calls this for each parsed request.
pub trait RequestHandler: Send + Sync + 'static {
    fn handle(&self, req: Request) -> Response;

    /// Runs once for each accepted connection, before its first request. It
    /// runs on the accept loop, so it must return quickly.
    fn on_connect(&self) {}
}

mod server;

pub use server::{
    HelloVerdict, IpcServer, LineProtocol, LogLimiter, PeerAuthenticator, ServerError,
    ServerLimits, StreamServer,
};
pub use tokio_util::sync::CancellationToken;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn break_reason_excluded_app_serializes_snake_case() {
        assert_eq!(
            serde_json::to_value(BreakReason::ExcludedApp).unwrap(),
            "excluded_app"
        );
    }

    #[test]
    fn hello_round_trips_through_json() {
        let json = r#"{"type":"hello","secret":"abc123"}"#;
        let hello: Hello = serde_json::from_str(json).unwrap();
        assert_eq!(hello.secret, "abc123");
        assert_eq!(serde_json::to_string(&hello).unwrap(), json);
    }

    #[test]
    fn hello_ack_serializes_with_ok() {
        let ack = HelloAck {
            kind: HelloTag::Hello,
            ok: true,
        };
        assert_eq!(
            serde_json::to_string(&ack).unwrap(),
            r#"{"type":"hello","ok":true}"#
        );
    }

    #[test]
    fn hello_debug_redacts_the_secret() {
        let hello = Hello {
            kind: HelloTag::Hello,
            secret: "topsecretvalue".to_string(),
        };
        let shown = format!("{hello:?}");
        assert!(!shown.contains("topsecretvalue"), "secret leaked: {shown}");
        assert!(
            shown.contains("Hello"),
            "type name should still show: {shown}"
        );
    }

    #[test]
    fn status_data_round_trips_permissions() {
        let p = PermissionsStats {
            screen_recording: PermissionState::Denied,
            screen_recording_checked_at_ms: Some(1_700_000_000_000),
            microphone: PermissionState::NotDetermined,
            microphone_checked_at_ms: Some(1_700_000_000_500),
        };
        let json = serde_json::to_value(&p).unwrap();
        assert_eq!(json["screen_recording"], "denied");
        assert_eq!(
            json["screen_recording_checked_at_ms"],
            1_700_000_000_000_i64
        );
        assert_eq!(json["microphone"], "not_determined");
        assert_eq!(json["microphone_checked_at_ms"], 1_700_000_000_500_i64);
        let back: PermissionsStats = serde_json::from_value(json).unwrap();
        assert_eq!(back, p);
    }

    #[test]
    fn permission_state_wire_names() {
        for (state, word) in [
            (PermissionState::Authorized, "authorized"),
            (PermissionState::Denied, "denied"),
            (PermissionState::NotDetermined, "not_determined"),
            (PermissionState::Restricted, "restricted"),
            (PermissionState::Unavailable, "unavailable"),
        ] {
            assert_eq!(serde_json::to_value(state).unwrap(), word);
            let back: PermissionState = serde_json::from_value(word.into()).unwrap();
            assert_eq!(back, state, "{word} decodes");
        }
    }

    #[test]
    fn response_status_round_trips_with_permissions() {
        let resp = Response::Status {
            ok: true,
            data: StatusData {
                uptime_secs: 1,
                version: "v".to_string(),
                capture: CaptureStats::default(),
                ocr: OcrStats::default(),
                audio: AudioStats::default(),
                storage: StorageStats::default(),
                transcription: TranscriptionStats::default(),
                permissions: PermissionsStats {
                    screen_recording: PermissionState::Authorized,
                    screen_recording_checked_at_ms: Some(5),
                    microphone: PermissionState::Denied,
                    microphone_checked_at_ms: Some(6),
                },
                assistant_reading: None,
                exclusion_hold: None,
            },
        };
        let json = serde_json::to_string(&resp).unwrap();
        let value: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(
            value["data"]["permissions"]["screen_recording"], "authorized",
            "the UI reads the block under this key"
        );
        let back: Response = serde_json::from_str(&json).unwrap();
        assert_eq!(back, resp);
    }

    #[test]
    fn status_without_permissions_block_decodes_to_unavailable() {
        let json = r#"{"uptime_secs":1,"version":"v","capture":{"state":"running","active_displays":1,"frames_captured":0,"frames_dropped":0,"frames_processed":0,"frames_failed":0,"paused":false},"ocr":{"enqueued":0,"dropped":0},"audio":{"segments_persisted":0,"transcription_enqueued":0,"transcription_dropped":0,"mic_state":"off"},"storage":{"db_size_bytes":0,"total_disk_usage_bytes":0,"screenshot_count":0,"audio_segment_count":0,"oldest_entry_ms":null,"retention":null,"media_served":0,"media_absent":0},"transcription":{"state":"missing","variant":"base","loaded_variant":null,"error":null,"download_bytes":null,"download_total_bytes":null,"models":[]}}"#;
        let data: StatusData = serde_json::from_str(json).unwrap();
        assert_eq!(data.permissions, PermissionsStats::default());
        assert_eq!(
            data.permissions.screen_recording,
            PermissionState::Unavailable
        );
    }

    #[test]
    fn request_status_serializes_to_tagged_json() {
        let json = serde_json::to_string(&Request::Status).unwrap();
        assert_eq!(json, r#"{"type":"status"}"#);
    }

    #[test]
    fn request_status_deserializes_from_tagged_json() {
        let req: Request = serde_json::from_str(r#"{"type":"status"}"#).unwrap();
        assert!(matches!(req, Request::Status));
    }

    #[test]
    fn response_status_serializes_correctly() {
        let resp = Response::Status {
            ok: true,
            data: StatusData {
                uptime_secs: 3412,
                version: "0.1.0".to_string(),
                capture: CaptureStats::default(),
                ocr: OcrStats::default(),
                audio: AudioStats::default(),
                storage: StorageStats::default(),
                transcription: TranscriptionStats::default(),
                permissions: PermissionsStats::default(),
                assistant_reading: None,
                exclusion_hold: None,
            },
        };
        let json = serde_json::to_string(&resp).unwrap();
        let value: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(value["type"], "status");
        assert_eq!(value["ok"], true);
        assert_eq!(value["data"]["uptime_secs"], 3412);
        assert_eq!(value["data"]["version"], "0.1.0");
        assert!(value["data"]["capture"].is_object());
        assert!(value["data"]["ocr"].is_object());
        assert!(value["data"]["audio"].is_object());
        assert!(value["data"]["storage"].is_object());
    }

    #[test]
    fn capture_stats_round_trip() {
        let stats = CaptureStats {
            state: "running".into(),
            active_displays: 2,
            frames_captured: 100,
            frames_dropped: 3,
            frames_processed: 97,
            frames_failed: 0,
            paused: false,
            held_reason: None,
        };
        let json = serde_json::to_string(&stats).unwrap();
        let parsed: CaptureStats = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed, stats);
    }

    #[test]
    fn response_error_serializes_correctly() {
        let resp = Response::Error {
            ok: false,
            code: ErrorCode::InvalidRequest,
            message: "unknown request type: foo".to_string(),
        };
        let json = serde_json::to_string(&resp).unwrap();
        let value: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(value["type"], "error");
        assert_eq!(value["ok"], false);
        assert_eq!(value["code"], "invalid_request");
        assert_eq!(value["message"], "unknown request type: foo");
    }

    #[test]
    fn request_round_trips_through_json() {
        let original = Request::Status;
        let json = serde_json::to_string(&original).unwrap();
        let decoded: Request = serde_json::from_str(&json).unwrap();
        assert_eq!(original, decoded);
    }

    #[test]
    fn mic_state_permission_denied_serializes_correctly() {
        let json = serde_json::to_string(&MicState::PermissionDenied).unwrap();
        assert_eq!(json, r#""permission_denied""#);
    }

    #[test]
    fn mic_state_no_device_serializes_correctly() {
        let json = serde_json::to_string(&MicState::NoDevice).unwrap();
        assert_eq!(json, r#""no_device""#);
    }

    #[test]
    fn mic_state_on_serializes_correctly() {
        let json = serde_json::to_string(&MicState::On).unwrap();
        assert_eq!(json, r#""on""#);
    }

    #[test]
    fn mic_state_all_variants_round_trip() {
        let variants = [
            MicState::Off,
            MicState::On,
            MicState::PermissionDenied,
            MicState::Error,
            MicState::NoDevice,
        ];
        for variant in variants {
            let json = serde_json::to_string(&variant).unwrap();
            let decoded: MicState = serde_json::from_str(&json).unwrap();
            assert_eq!(decoded, variant);
        }
    }

    #[test]
    fn mic_state_default_is_off() {
        assert_eq!(MicState::default(), MicState::Off);
    }

    #[test]
    fn mic_state_from_u8_on() {
        assert_eq!(MicState::from_u8(1), MicState::On);
    }

    #[test]
    fn mic_state_from_u8_unknown_maps_to_off() {
        assert_eq!(MicState::from_u8(99), MicState::Off);
    }

    #[test]
    fn mic_state_atom_round_trip_holds_for_every_variant() {
        // The daemon publishes MicState through an AtomicU8 (store `as u8`,
        // read via from_u8). Lock the discriminant↔variant contract so a
        // reordered enum cannot silently corrupt the Status read path.
        for variant in [
            MicState::Off,
            MicState::On,
            MicState::PermissionDenied,
            MicState::Error,
            MicState::NoDevice,
        ] {
            assert_eq!(MicState::from_u8(variant as u8), variant);
        }
    }

    #[test]
    fn request_set_mic_enabled_serializes_to_tagged_json() {
        let json = serde_json::to_string(&Request::SetMicEnabled { enabled: true }).unwrap();
        assert_eq!(json, r#"{"type":"set_mic_enabled","enabled":true}"#);
    }

    #[test]
    fn request_set_mic_enabled_round_trips_through_json() {
        let original = Request::SetMicEnabled { enabled: true };
        let json = serde_json::to_string(&original).unwrap();
        let decoded: Request = serde_json::from_str(&json).unwrap();
        assert_eq!(original, decoded);
    }

    #[test]
    fn response_set_mic_enabled_serializes_correctly() {
        let resp = Response::SetMicEnabled {
            ok: true,
            state: MicState::On,
            pending: false,
        };
        let json = serde_json::to_string(&resp).unwrap();
        let value: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(value["type"], "set_mic_enabled");
        assert_eq!(value["ok"], true);
        assert_eq!(value["state"], "on");
        assert_eq!(value["pending"], false);
    }

    #[test]
    fn response_set_mic_enabled_serializes_pending_true() {
        let resp = Response::SetMicEnabled {
            ok: false,
            state: MicState::Off,
            pending: true,
        };
        let json = serde_json::to_string(&resp).unwrap();
        let value: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(value["ok"], false);
        assert_eq!(value["state"], "off");
        assert_eq!(value["pending"], true);
    }

    #[test]
    fn response_set_mic_enabled_decodes_without_pending() {
        let resp: Response =
            serde_json::from_str(r#"{"type":"set_mic_enabled","ok":true,"state":"on"}"#).unwrap();
        assert_eq!(
            resp,
            Response::SetMicEnabled {
                ok: true,
                state: MicState::On,
                pending: false,
            }
        );
    }

    #[test]
    fn request_search_serializes_to_tagged_json() {
        let req = Request::Search {
            query: "kubectl".into(),
            limit: 50,
            offset: 0,
            filter: Some(SearchFilter::AudioOnly),
        };
        let json = serde_json::to_string(&req).unwrap();
        let v: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(v["type"], "search");
        assert_eq!(v["query"], "kubectl");
        assert_eq!(v["limit"], 50);
        assert_eq!(v["offset"], 0);
        assert_eq!(v["filter"], "audio");
    }

    #[test]
    fn request_search_round_trips_through_json() {
        let original = Request::Search {
            query: "deploy".into(),
            limit: 25,
            offset: 10,
            filter: Some(SearchFilter::All),
        };
        let json = serde_json::to_string(&original).unwrap();
        let decoded: Request = serde_json::from_str(&json).unwrap();
        assert_eq!(original, decoded);
    }

    #[test]
    fn search_filter_serializes_as_wire_names() {
        assert_eq!(
            serde_json::to_string(&SearchFilter::All).unwrap(),
            r#""all""#
        );
        assert_eq!(
            serde_json::to_string(&SearchFilter::ScreenOnly).unwrap(),
            r#""screen""#
        );
        assert_eq!(
            serde_json::to_string(&SearchFilter::AudioOnly).unwrap(),
            r#""audio""#
        );
        for f in [
            SearchFilter::All,
            SearchFilter::ScreenOnly,
            SearchFilter::AudioOnly,
        ] {
            let json = serde_json::to_string(&f).unwrap();
            assert_eq!(serde_json::from_str::<SearchFilter>(&json).unwrap(), f);
        }
    }

    #[test]
    fn request_search_without_filter_deserializes_to_none() {
        let req: Request =
            serde_json::from_str(r#"{"type":"search","query":"q","limit":5,"offset":0}"#).unwrap();
        assert_eq!(
            req,
            Request::Search {
                query: "q".into(),
                limit: 5,
                offset: 0,
                filter: None,
            }
        );
    }

    #[test]
    fn request_search_with_unknown_filter_is_rejected() {
        let err = serde_json::from_str::<Request>(
            r#"{"type":"search","query":"q","limit":5,"offset":0,"filter":"video"}"#,
        )
        .unwrap_err();
        assert!(err.to_string().contains("unknown variant `video`"), "{err}");
    }

    #[test]
    fn search_hit_serializes_with_audio_source() {
        let hit = SearchHit {
            id: 9,
            source: SearchHitSource::Audio,
            timestamp_ms: 1_700_000_000_000,
            app_name: None,
            app_bundle_id: None,
            window_title: None,
            image_path: None,
            display_id: None,
            end_timestamp_ms: Some(1_700_000_030_000),
            audio_source: Some("mic".into()),
            snippet: "the <b>budget</b> call".into(),
            rank: -2.0,
            words_together: None,
        };
        let v = serde_json::to_value(&hit).unwrap();
        assert_eq!(v["source"], "audio");
        assert!(v["image_path"].is_null());
        assert_eq!(v["end_timestamp_ms"], 1_700_000_030_000_i64);
        assert_eq!(v["audio_source"], "mic");
    }

    #[test]
    fn search_hit_serializes_with_screen_source() {
        let hit = SearchHit {
            id: 42,
            source: SearchHitSource::Screen,
            timestamp_ms: 1_700_000_000_000,
            app_name: Some("Terminal".into()),
            app_bundle_id: Some("com.apple.Terminal".into()),
            window_title: Some("zsh".into()),
            image_path: Some("/data/screenshots/shot.heif".into()),
            display_id: Some("7".into()),
            end_timestamp_ms: None,
            audio_source: None,
            snippet: "find this <b>text</b> here".into(),
            rank: -1.5,
            words_together: None,
        };
        let json = serde_json::to_string(&hit).unwrap();
        let v: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(v["id"], 42);
        assert_eq!(v["source"], "screen");
        assert_eq!(v["timestamp_ms"], 1_700_000_000_000_i64);
        assert_eq!(v["snippet"], "find this <b>text</b> here");
        assert_eq!(v["image_path"], "/data/screenshots/shot.heif");
        assert!(v["end_timestamp_ms"].is_null());
        assert!(v["audio_source"].is_null());
    }

    #[test]
    fn search_hit_carries_words_together_only_when_set() {
        let old = r#"{"id":1,"source":"screen","timestamp_ms":0,"app_name":null,
            "app_bundle_id":null,"window_title":null,"image_path":"/x.heif",
            "end_timestamp_ms":null,"audio_source":null,"snippet":"","rank":0.0}"#;
        let mut hit: SearchHit = serde_json::from_str(old).unwrap();
        assert_eq!(hit.words_together, None);
        let v = serde_json::to_value(&hit).unwrap();
        assert!(v.get("words_together").is_none(), "{v}");

        for value in [true, false] {
            hit.words_together = Some(value);
            let v = serde_json::to_value(&hit).unwrap();
            assert_eq!(v["words_together"], value);
            assert_eq!(serde_json::from_value::<SearchHit>(v).unwrap(), hit);
        }
    }

    #[test]
    fn search_hit_carries_a_display_only_when_set() {
        let old = r#"{"id":1,"source":"screen","timestamp_ms":0,"app_name":null,
            "app_bundle_id":null,"window_title":null,"image_path":"/x.heif",
            "end_timestamp_ms":null,"audio_source":null,"snippet":"","rank":0.0}"#;
        let mut hit: SearchHit = serde_json::from_str(old).unwrap();
        assert_eq!(hit.display_id, None);
        let v = serde_json::to_value(&hit).unwrap();
        assert!(v.get("display_id").is_none(), "{v}");
        hit.display_id = Some("7".into());
        assert_eq!(serde_json::to_value(&hit).unwrap()["display_id"], "7");
    }

    #[test]
    fn a_range_with_no_segment_list_still_decodes() {
        let old = r#"{"path":"/x.wav","from_ms":1,"to_ms":2}"#;
        let range: PlaybackRange = serde_json::from_str(old).unwrap();
        assert!(range.segments.is_empty());
    }

    #[test]
    fn screen_requests_decode_with_their_defaults() {
        let timeline = r#"{"type":"get_screen_timeline","from_ms":1,"to_ms":2}"#;
        assert_eq!(
            serde_json::from_str::<Request>(timeline).unwrap(),
            Request::GetScreenTimeline {
                from_ms: 1,
                to_ms: 2,
                opening: false,
            }
        );
        let frames = r#"{"type":"get_frames","display_id":"7","from_ms":1,"to_ms":2}"#;
        assert_eq!(
            serde_json::from_str::<Request>(frames).unwrap(),
            Request::GetFrames {
                display_id: "7".into(),
                from_ms: 1,
                to_ms: 2,
                step_ms: 0,
            }
        );
    }

    #[test]
    fn a_screen_timeline_reply_uses_the_wire_names() {
        let resp = Response::GetScreenTimeline {
            ok: true,
            timeline: ScreenTimeline {
                complete_to_ms: 5,
                more: false,
                displays: vec![DisplayTimeline {
                    display_id: "7".into(),
                    recorded: vec![TimeRange {
                        from_ms: 1,
                        to_ms: 2,
                    }],
                    breaks: vec![RecordingBreak {
                        start_ms: Some(2),
                        end_ms: None,
                        reasons: vec![
                            BreakPart {
                                from_ms: 2,
                                to_ms: 3,
                                reason: Some(BreakReason::ClockChanged),
                            },
                            BreakPart {
                                from_ms: 3,
                                to_ms: 4,
                                reason: Some(BreakReason::DisplayNotRecorded),
                            },
                            BreakPart {
                                from_ms: 4,
                                to_ms: 5,
                                reason: None,
                            },
                        ],
                    }],
                    newest_picture_ms: Some(1),
                }],
                runs: vec![],
                previous_run_end_ms: None,
                next_run_start_ms: Some(9),
                oldest_ms: Some(0),
                newest_ms: Some(10),
            },
        };
        let v = serde_json::to_value(&resp).unwrap();
        assert_eq!(v["type"], "get_screen_timeline");
        let gap = &v["timeline"]["displays"][0]["breaks"][0];
        assert!(gap["end_ms"].is_null());
        assert_eq!(gap["reasons"][0]["reason"], "clock_changed");
        assert_eq!(gap["reasons"][1]["reason"], "display_not_recorded");
        assert!(gap["reasons"][2]["reason"].is_null());
        assert_eq!(v["timeline"]["displays"][0]["newest_picture_ms"], 1);
        assert_eq!(v["timeline"]["next_run_start_ms"], 9);
        assert_eq!(v["timeline"]["complete_to_ms"], 5);
        assert_eq!(serde_json::from_value::<Response>(v).unwrap(), resp);
    }

    #[test]
    fn a_frames_reply_round_trips() {
        let resp = Response::GetFrames {
            ok: true,
            frames: vec![Frame {
                path: "/x.heif".into(),
                media_offset_ms: 0,
                shown_from_ms: 1,
                shown_to_ms: 3,
                captured_at_ms: 2,
                screenshot_id: 4,
                app_name: Some("App".into()),
                window_title: None,
            }],
            complete_to_ms: 5,
            more: true,
        };
        let v = serde_json::to_value(&resp).unwrap();
        assert_eq!(v["type"], "get_frames");
        assert_eq!(v["frames"][0]["media_offset_ms"], 0);
        assert_eq!(v["complete_to_ms"], 5);
        assert_eq!(v["more"], true);
        assert_eq!(serde_json::from_value::<Response>(v).unwrap(), resp);
    }

    #[test]
    fn response_search_serializes_with_hits_array() {
        let resp = Response::Search {
            ok: true,
            hits: vec![],
        };
        let json = serde_json::to_string(&resp).unwrap();
        let v: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(v["type"], "search");
        assert_eq!(v["ok"], true);
        assert!(v["hits"].is_array());
        assert_eq!(v["hits"].as_array().unwrap().len(), 0);
    }

    #[test]
    fn prepare_playback_request_round_trips() {
        let json = serde_json::to_string(&Request::PreparePlayback {
            id: 42,
            start_timestamp_ms: 1_700_000_000_000,
        })
        .unwrap();
        assert_eq!(
            json,
            r#"{"type":"prepare_playback","id":42,"start_timestamp_ms":1700000000000}"#
        );
        let back: Request = serde_json::from_str(&json).unwrap();
        assert_eq!(
            back,
            Request::PreparePlayback {
                id: 42,
                start_timestamp_ms: 1_700_000_000_000
            }
        );
    }

    #[test]
    fn prepare_playback_response_carries_path_offset_and_duration() {
        let resp = Response::PreparePlayback {
            ok: true,
            playback: Some(Playback {
                path: "/x/playback-cache/42-1.wav".into(),
                start_offset_ms: 0,
                duration_ms: 30_000,
            }),
        };
        let value: serde_json::Value = serde_json::to_value(&resp).unwrap();
        assert_eq!(value["type"], "prepare_playback");
        assert_eq!(value["playback"]["path"], "/x/playback-cache/42-1.wav");
        assert_eq!(value["playback"]["start_offset_ms"], 0);
        assert_eq!(value["playback"]["duration_ms"], 30_000);
    }

    #[test]
    fn prepare_playback_response_without_playback_is_null() {
        let resp = Response::PreparePlayback {
            ok: true,
            playback: None,
        };
        let value: serde_json::Value = serde_json::to_value(&resp).unwrap();
        assert!(value["playback"].is_null());
    }

    #[test]
    fn prepare_playback_range_request_round_trips() {
        let json = serde_json::to_string(&Request::PreparePlaybackRange {
            from_ms: 1_700_000_000_000,
        })
        .unwrap();
        assert_eq!(
            json,
            r#"{"type":"prepare_playback_range","from_ms":1700000000000}"#
        );
        assert_eq!(
            serde_json::from_str::<Request>(&json).unwrap(),
            Request::PreparePlaybackRange {
                from_ms: 1_700_000_000_000
            }
        );
    }

    #[test]
    fn prepare_playback_range_reply_carries_range_run_and_stop() {
        let resp = Response::PreparePlaybackRange {
            ok: true,
            range: Some(PlaybackRange {
                path: "/x/r.wav".into(),
                from_ms: 1,
                to_ms: 2,
                segments: vec![PlaybackSegment {
                    id: 5,
                    start_ms: 0,
                    end_ms: 3,
                    source: "mic".into(),
                }],
            }),
            run: Some(PlaybackRun {
                start_ms: 0,
                end_ms: 3,
            }),
            stop: Some(PlaybackStop {
                kind: PlaybackStopKind::Gap,
                resume_at_ms: Some(9),
                resume_found: true,
            }),
        };
        let v: serde_json::Value = serde_json::to_value(&resp).unwrap();
        assert_eq!(v["type"], "prepare_playback_range");
        assert_eq!(v["range"]["to_ms"], 2);
        assert_eq!(v["range"]["segments"][0]["source"], "mic");
        assert_eq!(v["run"]["end_ms"], 3);
        assert_eq!(v["stop"]["kind"], "gap");
        assert_eq!(v["stop"]["resume_at_ms"], 9);
        assert_eq!(v["stop"]["resume_found"], true);
        assert_eq!(serde_json::from_value::<Response>(v).unwrap(), resp);
    }

    #[test]
    fn a_reply_with_no_audio_has_null_range_and_run() {
        let resp = Response::PreparePlaybackRange {
            ok: true,
            range: None,
            run: None,
            stop: Some(PlaybackStop {
                kind: PlaybackStopKind::End,
                resume_at_ms: None,
                resume_found: false,
            }),
        };
        let v: serde_json::Value = serde_json::to_value(&resp).unwrap();
        assert!(v["range"].is_null() && v["run"].is_null());
        assert_eq!(v["stop"]["kind"], "end");
        assert!(v["stop"]["resume_at_ms"].is_null());
    }

    #[test]
    fn request_get_audio_segment_serializes_to_tagged_json() {
        let json = serde_json::to_string(&Request::GetAudioSegment { id: 42 }).unwrap();
        assert_eq!(json, r#"{"type":"get_audio_segment","id":42}"#);
    }

    #[test]
    fn response_get_audio_segment_serializes_none_as_null() {
        let resp = Response::GetAudioSegment {
            ok: true,
            segment: None,
        };
        let v = serde_json::to_value(&resp).unwrap();
        assert_eq!(v["type"], "get_audio_segment");
        assert_eq!(v["ok"], true);
        assert!(v["segment"].is_null());
        assert!(
            v.as_object().unwrap().contains_key("segment"),
            "null, not omitted"
        );
    }

    #[test]
    fn response_get_audio_segment_round_trips_a_segment() {
        let resp = Response::GetAudioSegment {
            ok: true,
            segment: Some(AudioSegmentDetail {
                id: 7,
                start_timestamp_ms: 1_700_000_000_000,
                end_timestamp_ms: 1_700_000_030_000,
                source: "system".into(),
                transcript: Some("hello".into()),
                transcribed: true,
            }),
        };
        let json = serde_json::to_string(&resp).unwrap();
        let v: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(v["segment"]["start_timestamp_ms"], 1_700_000_000_000_i64);
        assert_eq!(v["segment"]["end_timestamp_ms"], 1_700_000_030_000_i64);
        assert_eq!(v["segment"]["source"], "system");
        assert_eq!(v["segment"]["transcript"], "hello");
        assert_eq!(v["segment"]["transcribed"], true);
        let back: Response = serde_json::from_str(&json).unwrap();
        assert_eq!(back, resp);
    }

    #[test]
    fn request_pause_capture_serializes_to_tagged_json() {
        let json = serde_json::to_string(&Request::PauseCapture).unwrap();
        assert_eq!(json, r#"{"type":"pause_capture"}"#);
    }

    #[test]
    fn request_resume_capture_serializes_to_tagged_json() {
        let json = serde_json::to_string(&Request::ResumeCapture).unwrap();
        assert_eq!(json, r#"{"type":"resume_capture"}"#);
    }

    #[test]
    fn set_whisper_model_request_deserializes() {
        let req: Request =
            serde_json::from_str(r#"{"type":"set_whisper_model","variant":"small"}"#).unwrap();
        assert_eq!(
            req,
            Request::SetWhisperModel {
                variant: "small".into()
            }
        );
    }

    #[test]
    fn response_pause_capture_serializes_correctly() {
        let resp = Response::PauseCapture {
            ok: true,
            paused: true,
            pending: false,
        };
        let json = serde_json::to_string(&resp).unwrap();
        let v: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(v["type"], "pause_capture");
        assert_eq!(v["ok"], true);
        assert_eq!(v["paused"], true);
        assert_eq!(v["pending"], false);
    }

    #[test]
    fn response_pause_and_resume_decode_without_pending() {
        let pause: Response =
            serde_json::from_str(r#"{"type":"pause_capture","ok":true,"paused":true}"#).unwrap();
        assert_eq!(
            pause,
            Response::PauseCapture {
                ok: true,
                paused: true,
                pending: false,
            }
        );
        let resume: Response =
            serde_json::from_str(r#"{"type":"resume_capture","ok":true,"paused":false}"#).unwrap();
        assert_eq!(
            resume,
            Response::ResumeCapture {
                ok: true,
                paused: false,
                pending: false,
            }
        );
    }

    #[test]
    fn response_resume_capture_serializes_correctly() {
        let resp = Response::ResumeCapture {
            ok: true,
            paused: false,
            pending: false,
        };
        let json = serde_json::to_string(&resp).unwrap();
        let v: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(v["type"], "resume_capture");
        assert_eq!(v["paused"], false);
        assert_eq!(v["pending"], false);
    }

    #[test]
    fn held_reason_is_omitted_when_absent_and_round_trips_when_set() {
        let mut stats = CaptureStats {
            state: "held".into(),
            ..Default::default()
        };
        let v: serde_json::Value = serde_json::to_value(&stats).unwrap();
        assert!(v.get("held_reason").is_none());

        for reason in ["poison_exits", "stream_deaths"] {
            stats.held_reason = Some(reason.into());
            let json = serde_json::to_string(&stats).unwrap();
            assert!(
                json.contains(&format!(r#""held_reason":"{reason}""#)),
                "{json}"
            );
            assert_eq!(serde_json::from_str::<CaptureStats>(&json).unwrap(), stats);
        }
    }

    #[test]
    fn capture_stats_includes_paused_field() {
        let stats = CaptureStats {
            state: "running".into(),
            active_displays: 1,
            frames_captured: 0,
            frames_dropped: 0,
            frames_processed: 0,
            frames_failed: 0,
            paused: false,
            held_reason: None,
        };
        let json = serde_json::to_string(&stats).unwrap();
        let v: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(v["paused"], false);
    }

    #[test]
    fn storage_stats_includes_expanded_fields() {
        let stats = StorageStats {
            db_size_bytes: 1024,
            total_disk_usage_bytes: 2048,
            screenshot_count: 100,
            audio_segment_count: 10,
            oldest_entry_ms: Some(1_700_000_000_000),
            retention: Some(Retention::Days { value: 30 }),
            media_served: 900,
            media_absent: 3,
        };
        let json = serde_json::to_string(&stats).unwrap();
        let v: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(v["db_size_bytes"], 1024);
        assert_eq!(v["total_disk_usage_bytes"], 2048);
        assert_eq!(v["screenshot_count"], 100);
        assert_eq!(v["audio_segment_count"], 10);
        assert_eq!(v["oldest_entry_ms"], 1_700_000_000_000_i64);
        assert_eq!(v["retention"]["kind"], "days");
        assert_eq!(v["retention"]["value"], 30);
        // Both counters ship, and ship together: an absent count with no
        // denominator is uninterpretable. See CHR-34 BR-2.
        assert_eq!(v["media_served"], 900);
        assert_eq!(v["media_absent"], 3);
    }

    #[test]
    fn the_storage_block_carries_retention_not_a_day_count() {
        // The breaking half of CHR-33. `retention_days` is gone, so a UI built
        // before this cannot decode StorageStats at all — accepted per AD-2
        // because the .app ships both halves together.
        let disabled = StorageStats {
            retention: Some(Retention::Disabled),
            ..StorageStats::default()
        };
        let v: serde_json::Value =
            serde_json::from_str(&serde_json::to_string(&disabled).unwrap()).unwrap();
        assert_eq!(v["retention"]["kind"], "disabled");
        assert!(
            v.get("retention_days").is_none(),
            "the old field must not ship alongside the new one: {v}"
        );

        let days = StorageStats {
            retention: Some(Retention::Days { value: 7 }),
            ..StorageStats::default()
        };
        let v: serde_json::Value =
            serde_json::from_str(&serde_json::to_string(&days).unwrap()).unwrap();
        assert_eq!(v["retention"]["kind"], "days");
        assert_eq!(v["retention"]["value"], 7);
        assert!(v.get("retention_days").is_none(), "{v}");

        // Invalid must reach the wire too. A `skip_serializing_if` added later
        // to keep "bad data" from the UI would pass every other test in the
        // tree and silently turn the invalid copy into "Unavailable".
        let invalid = StorageStats {
            retention: Some(Retention::Invalid),
            ..StorageStats::default()
        };
        let v: serde_json::Value =
            serde_json::from_str(&serde_json::to_string(&invalid).unwrap()).unwrap();
        assert_eq!(v["retention"]["kind"], "invalid");
        assert!(v.get("retention_days").is_none(), "{v}");
    }

    #[test]
    fn set_retention_request_round_trips() {
        let json = r#"{"type":"set_retention","days":-1,"confirmed":false}"#;
        let req: Request = serde_json::from_str(json).unwrap();
        assert_eq!(
            req,
            Request::SetRetention {
                days: -1,
                confirmed: false
            }
        );
        assert_eq!(serde_json::to_string(&req).unwrap(), json);
    }

    #[test]
    fn set_retention_reply_names_the_stored_period_and_the_question() {
        let resp = Response::SetRetention {
            ok: false,
            retention: Some(Retention::Days { value: 30 }),
            needs_confirmation: Some(RetentionLoss {
                screenshots: 3,
                audio_segments: 1,
                cutoff_ms: 1_700_000_000_000,
            }),
        };
        let v = serde_json::to_value(&resp).unwrap();
        assert_eq!(
            v,
            serde_json::json!({
                "type": "set_retention",
                "ok": false,
                "retention": {"kind": "days", "value": 30},
                "needs_confirmation": {
                    "screenshots": 3,
                    "audio_segments": 1,
                    "cutoff_ms": 1_700_000_000_000_i64
                }
            })
        );
    }

    #[test]
    fn an_unread_retention_is_null_rather_than_a_day_count() {
        // The daemon failing to read the setting is not a policy. Collapsing
        // this to a default would put a number the daemon never read in front
        // of the user, which is the defect CHR-33 removes.
        let unread = StorageStats {
            retention: None,
            ..StorageStats::default()
        };
        let v: serde_json::Value =
            serde_json::from_str(&serde_json::to_string(&unread).unwrap()).unwrap();
        assert!(v["retention"].is_null(), "{v}");
    }

    #[test]
    fn storage_stats_with_no_oldest_entry_serializes_as_null() {
        let stats = StorageStats {
            db_size_bytes: 0,
            total_disk_usage_bytes: 0,
            screenshot_count: 0,
            audio_segment_count: 0,
            oldest_entry_ms: None,
            retention: Some(Retention::Days { value: 30 }),
            media_served: 0,
            media_absent: 0,
        };
        let json = serde_json::to_string(&stats).unwrap();
        let v: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert!(v["oldest_entry_ms"].is_null());
    }

    #[test]
    fn status_response_serializes_audio_with_mic_state() {
        let resp = Response::Status {
            ok: true,
            data: StatusData {
                uptime_secs: 1,
                version: "0.1.0".to_string(),
                capture: CaptureStats::default(),
                ocr: OcrStats::default(),
                audio: AudioStats {
                    segments_persisted: 7,
                    transcription_enqueued: 0,
                    transcription_dropped: 0,
                    mic_state: MicState::Off,
                },
                storage: StorageStats::default(),
                transcription: TranscriptionStats::default(),
                permissions: PermissionsStats::default(),
                assistant_reading: None,
                exclusion_hold: None,
            },
        };
        let json = serde_json::to_string(&resp).unwrap();
        let value: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(value["data"]["audio"]["segments_persisted"], 7);
        assert_eq!(value["data"]["audio"]["mic_state"], "off");
    }

    #[test]
    fn audio_stats_serializes_transcription_counters() {
        let a = AudioStats {
            segments_persisted: 3,
            transcription_enqueued: 2,
            transcription_dropped: 1,
            mic_state: MicState::default(),
        };
        let json = serde_json::to_string(&a).unwrap();
        assert!(json.contains("transcription_enqueued"));
        assert!(json.contains("transcription_dropped"));
    }

    #[test]
    fn transcription_state_serializes_snake_case() {
        for (state, wire) in [
            (TranscriptionState::Missing, "\"missing\""),
            (TranscriptionState::Downloading, "\"downloading\""),
            (TranscriptionState::Verifying, "\"verifying\""),
            (TranscriptionState::Loading, "\"loading\""),
            (TranscriptionState::Ready, "\"ready\""),
            (TranscriptionState::Error, "\"error\""),
        ] {
            assert_eq!(serde_json::to_string(&state).unwrap(), wire);
            let back: TranscriptionState = serde_json::from_str(wire).unwrap();
            assert_eq!(back, state);
        }
    }

    #[test]
    fn transcription_wire_keys_are_pinned() {
        // The UI decodes these exact keys (Task 5). A Rust field rename
        // changes serialize and deserialize symmetrically, so the round-trip
        // test still passes while the wire breaks — pin every key, matching
        // the audio_stats_serializes_transcription_counters convention.
        // The fixture is deliberately over-populated (Error + progress
        // fields together) to force every Option onto the wire; that combo
        // is NOT a reachable state — see the field invariants on the struct.
        let stats = TranscriptionStats {
            state: TranscriptionState::Error,
            variant: "small".into(),
            loaded_variant: Some("base".into()),
            error: Some("boom".into()),
            download_bytes: Some(1),
            download_total_bytes: Some(2),
            models: vec![ModelEntry {
                variant: "base".into(),
                downloaded: true,
                size_bytes: 148_000_000,
            }],
            backlog: None,
            speed: None,
        };
        let json = serde_json::to_string(&stats).unwrap();
        for key in [
            "\"state\"",
            "\"loaded_variant\"",
            "\"error\"",
            "\"download_bytes\"",
            "\"download_total_bytes\"",
            "\"models\"",
        ] {
            assert!(json.contains(key), "missing wire key {key} in {json}");
        }
        // `variant` appears in both structs — a substring check can't tell
        // which one got renamed. Index the parsed value to pin each one.
        let value: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(value["variant"], "small");
        assert_eq!(value["models"][0]["variant"], "base");
        assert_eq!(value["models"][0]["downloaded"], true);
        assert_eq!(value["models"][0]["size_bytes"], 148_000_000u64);
        // Absent Options serialize as explicit null, not omitted — a later
        // skip_serializing_if would change the wire shape silently.
        let defaulted = serde_json::to_string(&TranscriptionStats::default()).unwrap();
        assert!(defaulted.contains("\"loaded_variant\":null"));
        assert!(defaulted.contains("\"error\":null"));
        assert!(defaulted.contains("\"download_bytes\":null"));
        assert!(defaulted.contains("\"download_total_bytes\":null"));
    }

    #[test]
    fn transcription_stats_round_trip() {
        let stats = TranscriptionStats {
            state: TranscriptionState::Downloading,
            variant: "small".into(),
            loaded_variant: Some("base".into()),
            error: None,
            download_bytes: Some(1024),
            download_total_bytes: Some(466_000_000),
            models: vec![ModelEntry {
                variant: "base".into(),
                downloaded: true,
                size_bytes: 148_000_000,
            }],
            backlog: None,
            speed: None,
        };
        let json = serde_json::to_string(&stats).unwrap();
        let parsed: TranscriptionStats = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed, stats);
    }

    #[test]
    fn transcription_backlog_and_speed_wire_keys_are_pinned() {
        let stats = TranscriptionStats {
            backlog: Some(TranscriptionBacklog {
                segments: Some(12),
                audio_ms: Some(360_000),
                backfill: BackfillState::WaitingForPower,
            }),
            speed: Some(TranscriptionSpeed {
                segments_timed: 4,
                decode_whisper_ms_total: 6_000,
                decode_whisper_ms_max: 2_000,
                audio_ms_total: 120_000,
                percent_of_audio: Some(5),
            }),
            ..TranscriptionStats::default()
        };
        let value = serde_json::to_value(&stats).unwrap();
        assert_eq!(value["backlog"]["segments"], 12);
        assert_eq!(value["backlog"]["audio_ms"], 360_000);
        assert_eq!(value["backlog"]["backfill"], "waiting_for_power");
        assert_eq!(value["speed"]["segments_timed"], 4);
        assert_eq!(value["speed"]["decode_whisper_ms_total"], 6_000);
        assert_eq!(value["speed"]["decode_whisper_ms_max"], 2_000);
        assert_eq!(value["speed"]["audio_ms_total"], 120_000);
        assert_eq!(value["speed"]["percent_of_audio"], 5);
        let decoded: TranscriptionStats = serde_json::from_value(value).unwrap();
        assert_eq!(decoded, stats);
        for (state, wire) in [
            (BackfillState::Idle, "idle"),
            (BackfillState::Working, "working"),
            (BackfillState::WaitingForPower, "waiting_for_power"),
            (BackfillState::WaitingForLiveOcr, "waiting_for_live_ocr"),
            (BackfillState::NoModel, "no_model"),
        ] {
            assert_eq!(serde_json::to_value(state).unwrap(), wire);
        }
    }

    #[test]
    fn absent_backlog_and_speed_values_leave_their_keys_out() {
        let defaulted = serde_json::to_value(TranscriptionStats::default()).unwrap();
        assert!(defaulted.get("backlog").is_none(), "{defaulted}");
        assert!(defaulted.get("speed").is_none(), "{defaulted}");

        let stats = TranscriptionStats {
            backlog: Some(TranscriptionBacklog {
                segments: None,
                audio_ms: None,
                backfill: BackfillState::Idle,
            }),
            speed: Some(TranscriptionSpeed {
                percent_of_audio: None,
                ..TranscriptionSpeed::default()
            }),
            ..TranscriptionStats::default()
        };
        let value = serde_json::to_value(&stats).unwrap();
        assert!(value["backlog"].get("segments").is_none(), "{value}");
        assert!(value["backlog"].get("audio_ms").is_none(), "{value}");
        assert!(value["speed"].get("percent_of_audio").is_none(), "{value}");

        let zero = TranscriptionBacklog {
            segments: Some(0),
            audio_ms: Some(0),
            backfill: BackfillState::Idle,
        };
        let value = serde_json::to_value(&zero).unwrap();
        assert_eq!(value["segments"], 0, "an empty backlog is 0, not absent");
        assert_eq!(value["audio_ms"], 0);
    }

    #[test]
    fn transcription_stats_from_an_older_daemon_still_decode() {
        let json = r#"{"state":"ready","variant":"base","loaded_variant":"base",
            "error":null,"download_bytes":null,"download_total_bytes":null,"models":[]}"#;
        let stats: TranscriptionStats = serde_json::from_str(json).unwrap();
        assert_eq!(stats.backlog, None);
        assert_eq!(stats.speed, None);
    }

    #[test]
    fn a_backlog_without_a_backfill_state_decodes_as_unknown() {
        let backlog: TranscriptionBacklog =
            serde_json::from_str(r#"{"segments":3,"audio_ms":90000}"#).unwrap();
        assert_eq!(backlog.backfill, BackfillState::Unknown);
    }

    #[test]
    fn an_unknown_backfill_state_decodes_to_unknown() {
        let state: BackfillState = serde_json::from_str(r#""paused_for_lunch""#).unwrap();
        assert_eq!(state, BackfillState::Unknown);
    }

    #[test]
    fn status_data_includes_transcription_block() {
        let resp = Response::Status {
            ok: true,
            data: StatusData {
                uptime_secs: 1,
                version: "0.1.0".to_string(),
                capture: CaptureStats::default(),
                ocr: OcrStats::default(),
                audio: AudioStats::default(),
                storage: StorageStats::default(),
                transcription: TranscriptionStats::default(),
                permissions: PermissionsStats::default(),
                assistant_reading: None,
                exclusion_hold: None,
            },
        };
        let value: serde_json::Value =
            serde_json::from_str(&serde_json::to_string(&resp).unwrap()).unwrap();
        assert_eq!(value["data"]["transcription"]["state"], "missing");
        assert!(value["data"]["transcription"]["models"].is_array());
    }

    #[test]
    fn set_whisper_model_response_serializes() {
        let resp = Response::SetWhisperModel {
            ok: true,
            status: TranscriptionStats::default(),
        };
        let value: serde_json::Value =
            serde_json::from_str(&serde_json::to_string(&resp).unwrap()).unwrap();
        assert_eq!(value["type"], "set_whisper_model");
        assert_eq!(value["ok"], true);
        assert_eq!(value["status"]["state"], "missing");
    }

    fn some_limits() -> AssistantLimitsWire {
        AssistantLimitsWire {
            max_age_days: Some(7),
            screen: true,
            audio: false,
            allow_locked: false,
        }
    }

    fn bare_status() -> StatusData {
        StatusData {
            uptime_secs: 1,
            version: "v".to_string(),
            capture: CaptureStats::default(),
            ocr: OcrStats::default(),
            audio: AudioStats::default(),
            storage: StorageStats::default(),
            transcription: TranscriptionStats::default(),
            permissions: PermissionsStats::default(),
            assistant_reading: None,
            exclusion_hold: None,
        }
    }

    #[test]
    fn assistant_requests_use_their_wire_names() {
        let limits = r#"{"max_age_days":7,"screen":true,"audio":false,"allow_locked":false}"#;
        let cases = [
            (
                Request::AssistantAdd {
                    name: AssistantName::new("Helper"),
                    limits: some_limits(),
                },
                format!(r#"{{"type":"assistant_add","name":"Helper","limits":{limits}}}"#),
            ),
            (
                Request::AssistantList,
                r#"{"type":"assistant_list"}"#.to_string(),
            ),
            (
                Request::AssistantChange {
                    id: 3,
                    limits: some_limits(),
                },
                format!(r#"{{"type":"assistant_change","id":3,"limits":{limits}}}"#),
            ),
            (
                Request::AssistantRenew { id: 3 },
                r#"{"type":"assistant_renew","id":3}"#.to_string(),
            ),
            (
                Request::AssistantRemove { id: 3 },
                r#"{"type":"assistant_remove","id":3}"#.to_string(),
            ),
            (
                Request::AssistantReads {
                    id: Some(3),
                    before: Some(ReadCursor { at_ms: 9, id: 4 }),
                    limit: 50,
                },
                r#"{"type":"assistant_reads","id":3,"before":{"at_ms":9,"id":4},"limit":50}"#
                    .to_string(),
            ),
        ];
        for (req, json) in cases {
            assert_eq!(serde_json::to_string(&req).unwrap(), json);
            assert_eq!(serde_json::from_str::<Request>(&json).unwrap(), req);
        }
    }

    #[test]
    fn assistant_reads_decodes_without_an_id_or_a_cursor() {
        let req: Request =
            serde_json::from_str(r#"{"type":"assistant_reads","limit":200}"#).unwrap();
        assert_eq!(
            req,
            Request::AssistantReads {
                id: None,
                before: None,
                limit: 200
            }
        );
    }

    #[test]
    fn assistant_replies_use_their_wire_names() {
        let token = format!("chra_{}", "A".repeat(43));
        let limits = serde_json::json!(
            {"max_age_days": 7, "screen": true, "audio": false, "allow_locked": false}
        );
        let cases = [
            (
                Response::AssistantAdded {
                    ok: true,
                    id: 1,
                    token: AssistantToken::new(token.clone()),
                    socket_path_too_long: false,
                },
                serde_json::json!({"type": "assistant_add", "ok": true, "id": 1, "token": token}),
            ),
            (
                Response::AssistantAdded {
                    ok: true,
                    id: 2,
                    token: AssistantToken::new(token.clone()),
                    socket_path_too_long: true,
                },
                serde_json::json!({
                    "type": "assistant_add", "ok": true, "id": 2, "token": token,
                    "socket_path_too_long": true
                }),
            ),
            (
                Response::AssistantList {
                    ok: true,
                    assistants: vec![AssistantInfo {
                        id: 1,
                        name: AssistantName::new("Helper"),
                        limits: some_limits(),
                        added_at_ms: 10,
                        last_used_at_ms: None,
                        expires_at_ms: 20,
                        expired: false,
                    }],
                    socket_open: Some(true),
                    socket_path_too_long: false,
                },
                serde_json::json!({"type": "assistant_list", "ok": true, "assistants": [{
                    "id": 1, "name": "Helper", "limits": limits, "added_at_ms": 10,
                    "last_used_at_ms": null, "expires_at_ms": 20, "expired": false
                }], "socket_open": true}),
            ),
            (
                Response::AssistantLimitsStored {
                    ok: true,
                    limits: some_limits(),
                },
                serde_json::json!({"type": "assistant_change", "ok": true, "limits": limits}),
            ),
            (
                Response::AssistantRenewed {
                    ok: true,
                    expires_at_ms: 30,
                },
                serde_json::json!({"type": "assistant_renew", "ok": true, "expires_at_ms": 30}),
            ),
            (
                Response::AssistantRemoved { ok: true },
                serde_json::json!({"type": "assistant_remove", "ok": true}),
            ),
            (
                Response::AssistantReads {
                    ok: true,
                    entries: vec![AssistantReadEntry {
                        id: 5,
                        assistant_id: 1,
                        at_ms: 40,
                        tool: "search".into(),
                        query: Some(ReadQuery::new("budget")),
                        result_count: 2,
                        from_ms: Some(1),
                        to_ms: Some(2),
                        tokens: 12,
                    }],
                },
                serde_json::json!({"type": "assistant_reads", "ok": true, "entries": [{
                    "id": 5, "assistant_id": 1, "at_ms": 40, "tool": "search",
                    "query": "budget", "result_count": 2, "from_ms": 1, "to_ms": 2,
                    "tokens": 12
                }]}),
            ),
        ];
        for (resp, want) in cases {
            let got = serde_json::to_value(&resp).unwrap();
            assert_eq!(got, want);
            assert_eq!(serde_json::from_value::<Response>(got).unwrap(), resp);
        }
    }

    #[test]
    fn assistant_replies_without_the_path_flag_still_decode() {
        let token = format!("chra_{}", "B".repeat(43));
        let added: Response = serde_json::from_value(
            serde_json::json!({"type": "assistant_add", "ok": true, "id": 1, "token": token}),
        )
        .unwrap();
        assert!(matches!(
            added,
            Response::AssistantAdded {
                socket_path_too_long: false,
                ..
            }
        ));
        let list: Response = serde_json::from_value(
            serde_json::json!({"type": "assistant_list", "ok": true, "assistants": []}),
        )
        .unwrap();
        assert!(matches!(
            list,
            Response::AssistantList {
                socket_open: None,
                socket_path_too_long: false,
                ..
            }
        ));
    }

    #[test]
    fn assistant_error_codes_use_their_wire_names() {
        for (code, word) in [
            (ErrorCode::NoSource, "no_source"),
            (ErrorCode::BadLimits, "bad_limits"),
            (ErrorCode::BadName, "bad_name"),
            (ErrorCode::NameTaken, "name_taken"),
            (ErrorCode::TooManyAssistants, "too_many_assistants"),
            (ErrorCode::UnknownAssistant, "unknown_assistant"),
            (ErrorCode::AssistSocketFailed, "assist_socket_failed"),
            (ErrorCode::AssistantsUnavailable, "assistants_unavailable"),
        ] {
            assert_eq!(serde_json::to_value(code).unwrap(), word);
            assert_eq!(
                serde_json::from_value::<ErrorCode>(word.into()).unwrap(),
                code
            );
        }
    }

    #[test]
    fn assistant_debug_leaves_out_the_token_the_name_and_the_query() {
        let token = format!("chra_{}", "Q".repeat(43));
        let shown = format!(
            "{:?}",
            Response::AssistantAdded {
                ok: true,
                id: 1,
                token: AssistantToken::new(token.clone()),
                socket_path_too_long: false,
            }
        );
        assert!(!shown.contains(&token), "{shown}");
        assert!(shown.contains("chra_…"), "{shown}");

        let shown = format!(
            "{:?}",
            Request::AssistantAdd {
                name: AssistantName::new("Hidden Helper"),
                limits: some_limits(),
            }
        );
        assert!(!shown.contains("Hidden Helper"), "{shown}");

        let shown = format!(
            "{:?}",
            AssistantReading {
                id: 1,
                name: AssistantName::new("Hidden Helper"),
                last_read_at_ms: Some(5),
                reading: false,
            }
        );
        assert!(!shown.contains("Hidden Helper"), "{shown}");

        let shown = format!(
            "{:?}",
            AssistantReadEntry {
                id: 5,
                assistant_id: 1,
                at_ms: 40,
                tool: "search".into(),
                query: Some(ReadQuery::new("private words")),
                result_count: 0,
                from_ms: None,
                to_ms: None,
                tokens: 1,
            }
        );
        assert!(!shown.contains("private words"), "{shown}");
    }

    #[test]
    fn assistant_reading_block_is_sent_only_when_set() {
        let mut data = bare_status();
        let v = serde_json::to_value(&data).unwrap();
        assert!(v.get("assistant_reading").is_none(), "{v}");

        data.assistant_reading = Some(AssistantReading {
            id: 2,
            name: AssistantName::new("Helper"),
            last_read_at_ms: None,
            reading: true,
        });
        let v = serde_json::to_value(&data).unwrap();
        assert_eq!(
            v["assistant_reading"],
            serde_json::json!({"id": 2, "name": "Helper", "reading": true}),
            "a first read that still runs has no end time"
        );
        assert_eq!(serde_json::from_value::<StatusData>(v).unwrap(), data);

        data.assistant_reading = Some(AssistantReading {
            id: 2,
            name: AssistantName::new("Helper"),
            last_read_at_ms: Some(1_700_000_000_000),
            reading: false,
        });
        let v = serde_json::to_value(&data).unwrap();
        assert_eq!(
            v["assistant_reading"],
            serde_json::json!({
                "id": 2, "name": "Helper", "last_read_at_ms": 1_700_000_000_000_i64,
                "reading": false
            })
        );
        assert_eq!(serde_json::from_value::<StatusData>(v).unwrap(), data);
    }

    #[test]
    fn assistant_reading_block_absent_still_decodes() {
        let json = r#"{"uptime_secs":1,"version":"v","capture":{"state":"running","active_displays":1,"frames_captured":0,"frames_dropped":0,"frames_processed":0,"frames_failed":0,"paused":false},"ocr":{"enqueued":0,"dropped":0},"audio":{"segments_persisted":0,"transcription_enqueued":0,"transcription_dropped":0,"mic_state":"off"},"storage":{"db_size_bytes":0,"total_disk_usage_bytes":0,"screenshot_count":0,"audio_segment_count":0,"oldest_entry_ms":null,"retention":null,"media_served":0,"media_absent":0},"transcription":{"state":"missing","variant":"base","loaded_variant":null,"error":null,"download_bytes":null,"download_total_bytes":null,"models":[]}}"#;
        let data: StatusData = serde_json::from_str(json).unwrap();
        assert_eq!(data.assistant_reading, None);
    }

    #[test]
    fn get_and_set_excluded_apps_round_trip() {
        for (req, json) in [
            (Request::GetExcludedApps, r#"{"type":"get_excluded_apps"}"#),
            (
                Request::SetExcludedApps {
                    bundle_ids: vec!["com.example.notes".into()],
                },
                r#"{"type":"set_excluded_apps","bundle_ids":["com.example.notes"]}"#,
            ),
        ] {
            assert_eq!(serde_json::to_string(&req).unwrap(), json);
            assert_eq!(serde_json::from_str::<Request>(json).unwrap(), req);
        }
        for resp in [
            Response::GetExcludedApps {
                ok: true,
                bundle_ids: vec!["com.example.notes".into()],
            },
            Response::SetExcludedApps {
                ok: false,
                bundle_ids: vec![],
            },
        ] {
            let json = serde_json::to_string(&resp).unwrap();
            assert_eq!(serde_json::from_str::<Response>(&json).unwrap(), resp);
        }
    }

    #[test]
    fn status_without_exclusion_hold_omits_the_key() {
        let json = serde_json::to_value(bare_status()).unwrap();
        assert!(json.get("exclusion_hold").is_none());
        let back: StatusData = serde_json::from_value(json).unwrap();
        assert_eq!(back.exclusion_hold, None);
    }

    #[test]
    fn status_exclusion_hold_serializes_kind_snake_case() {
        let mut status = bare_status();
        status.exclusion_hold = Some(ExclusionHold {
            kind: ExclusionHoldKind::NotListed,
            bundle_id: Some("com.example.notes".into()),
            since_ms: 1_700_000_000_000,
        });
        let json = serde_json::to_value(&status).unwrap();
        assert_eq!(json["exclusion_hold"]["kind"], "not_listed");
        assert_eq!(json["exclusion_hold"]["bundle_id"], "com.example.notes");
        let back: StatusData = serde_json::from_value(json).unwrap();
        assert_eq!(back, status);
        let slow = ExclusionHold {
            kind: ExclusionHoldKind::CheckSlow,
            bundle_id: None,
            since_ms: 1,
        };
        let json = serde_json::to_value(&slow).unwrap();
        assert_eq!(json["kind"], "check_slow");
        assert!(json.get("bundle_id").is_none());
    }
}
