//! Transcription pipeline for Chronicle.
//!
//! This crate turns a persisted Ogg/Opus audio segment into text. It owns:
//!
//! - [`Transcriber`] — the trait the daemon depends on, so the pipeline can be
//!   tested against a fake without a model on disk.
//! - [`TranscriptionEngine`] — the whisper.cpp implementation (Metal by default;
//!   build with `--no-default-features --features cpu` for CPU-only — the daemon
//!   forwards this as its `transcription-cpu` feature). Loads a ggml model once
//!   and shares it.
//! - [`decode_opus_mono`] — Opus → mono f32 at a chosen rate. [`decode_opus_16k_mono`]
//!   is its 16 kHz form, the format whisper wants.
//! - The model-path convention and the [`ModelVariant`] allow-list, so the daemon's
//!   startup presence check and the loader agree on what is valid and where to look.
//!
//! The daemon drives all of this from `pipeline::transcribe_loop`; nothing here
//! spawns tasks or touches the database.

#![allow(
    clippy::disallowed_macros,
    reason = "the guard covers the daemon only; a library crate limits its own per-item lines (ADR-029)"
)]

#[cfg(test)]
mod test_log;
mod whisper_log;
pub use whisper_log::{
    TARGET as WHISPER_TARGET, WhisperLine, WhisperLines, install_log_hook, log_attached,
};

use std::fmt;
use std::path::{Path, PathBuf};

use ogg::reading::PacketReader;
use opus::{Channels, Decoder};
use whisper_rs::{
    FullParams, SamplingStrategy, WhisperContext, WhisperContextParameters, WhisperState,
};

/// Subdirectory under the Chronicle base dir where ggml model files live.
pub const MODELS_SUBDIR: &str = "models";

/// Allow-list of whisper.cpp model variants the daemon understands.
pub const SUPPORTED_VARIANTS: &[&str] = &["base", "small", "medium"];

/// An allow-listed whisper.cpp model variant.
///
/// The field is private and [`parse_variant`] is the only public constructor,
/// so a `ModelVariant` can never hold anything outside [`SUPPORTED_VARIANTS`].
/// That is what makes [`model_path`] safe against path traversal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ModelVariant(&'static str);

impl ModelVariant {
    /// The variant's allow-listed name (`base`, `small`, or `medium`).
    pub fn as_str(&self) -> &'static str {
        self.0
    }
}

impl fmt::Display for ModelVariant {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.0)
    }
}

/// Default variant used when settings is missing, empty, or invalid.
pub const DEFAULT_VARIANT: ModelVariant = ModelVariant("base");

/// Pinned download source for one model variant. SHA1s are upstream's
/// published digests. `size_bytes` is the advertised size, used for the disk
/// precheck before a file exists locally.
/// Keep in lockstep with scripts/fetch-whisper-model.sh.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ModelInfo {
    pub variant: ModelVariant,
    pub url: &'static str,
    pub sha1: &'static str,
    pub size_bytes: u64,
}

static MANIFEST: [ModelInfo; 3] = [
    ModelInfo {
        variant: ModelVariant("base"),
        url: "https://huggingface.co/ggerganov/whisper.cpp/resolve/main/ggml-base.bin",
        sha1: "465707469ff3a37a2b9b8d8f89f2f99de7299dac",
        size_bytes: 148_000_000,
    },
    ModelInfo {
        variant: ModelVariant("small"),
        url: "https://huggingface.co/ggerganov/whisper.cpp/resolve/main/ggml-small.bin",
        sha1: "55356645c2b361a969dfd0ef2c5a50d530afd8d5",
        // Content-Length 487,601,967, rounded UP: the disk precheck reads
        // this, and rounding down would let a download ENOSPC.
        size_bytes: 488_000_000,
    },
    ModelInfo {
        variant: ModelVariant("medium"),
        url: "https://huggingface.co/ggerganov/whisper.cpp/resolve/main/ggml-medium.bin",
        sha1: "fd9727b6e1217c2f614f9b698455c4ffd82463b4",
        // Upstream Content-Length 1,533,763,059, rounded UP (see small).
        size_bytes: 1_534_000_000,
    },
];

/// Pinned manifest entry for a variant. Total; a test pins manifest coverage.
pub fn model_info(variant: ModelVariant) -> &'static ModelInfo {
    MANIFEST
        .iter()
        .find(|m| m.variant == variant)
        .expect("manifest covers every allow-listed variant")
}

/// Parse a raw string into one of the supported variants. Exact match only;
/// this is the sole public constructor of [`ModelVariant`].
pub fn parse_variant(s: &str) -> Option<ModelVariant> {
    SUPPORTED_VARIANTS
        .iter()
        .copied()
        .find(|v| *v == s)
        .map(ModelVariant)
}

/// Path to the ggml model file for a given variant. Existence is not checked;
/// see [`model_present`].
pub fn model_path(base_dir: &Path, variant: ModelVariant) -> PathBuf {
    base_dir
        .join(MODELS_SUBDIR)
        .join(format!("ggml-{variant}.bin"))
}

/// Quick existence check used by daemon startup to decide whether to log
/// a "model missing, transcription idle" warning.
pub fn model_present(base_dir: &Path, variant: ModelVariant) -> bool {
    model_path(base_dir, variant).is_file()
}

/// Stream-SHA1 a file and compare against `expected`, ignoring hex case.
/// Returns `Err` only for I/O failures; a mismatch is `Ok(false)`.
///
/// **Blocking and CPU-bound. Call it under `tokio::task::spawn_blocking`.**
/// The `sha1` crate has no aarch64 hardware backend, so this is seconds of
/// un-yielding work on the 1.5 GB `medium` model. Called from an async path it
/// starves the 1 Hz IPC status poll that renders the `Verifying` state.
pub fn verify_sha1(path: &Path, expected: &str) -> std::io::Result<bool> {
    use sha1::{Digest, Sha1};
    let mut file = std::fs::File::open(path)?;
    let mut hasher = Sha1::new();
    std::io::copy(&mut file, &mut hasher)?;
    let actual = format!("{:x}", hasher.finalize());
    Ok(actual.eq_ignore_ascii_case(expected))
}

/// Shortest PCM whisper will decode. Below this, `full()` fails before it
/// touches the state — an empty slice returns early, and 1..=40 samples fails
/// language auto-detect. Measured against a real `base` model: 40 errors, 41
/// succeeds.
const MIN_DECODABLE_SAMPLES: usize = 41;

/// The answer for PCM too short to hold speech, or `None` when whisper should
/// run. A function of length alone so it can be unit-tested without a model.
fn short_pcm_transcript(len: usize) -> Option<Transcript> {
    if len < MIN_DECODABLE_SAMPLES {
        Some(Transcript {
            text: String::new(),
            language: None,
        })
    } else {
        None
    }
}

/// A finished transcription.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Transcript {
    pub text: String,
    pub language: Option<String>,
}

/// Errors from model loading, Opus decoding, or the whisper call.
///
/// `Display` never prints the attached whisper lines. The app shows a model
/// load error's `Display` text. `Debug` does print them, and a load's lines
/// can name the model path.
#[derive(Debug, thiserror::Error)]
pub enum TranscriptionError {
    #[error("model load failed: {message}")]
    ModelLoad {
        message: String,
        whisper: WhisperLines,
    },
    #[error("opus decode failed: {0}")]
    Decode(String),
    #[error("whisper failed: {message}")]
    Whisper {
        message: String,
        whisper: WhisperLines,
    },
}

static NO_LINES: WhisperLines = WhisperLines {
    lines: Vec::new(),
    more: 0,
};

impl TranscriptionError {
    pub fn model_load(message: impl Into<String>) -> Self {
        Self::ModelLoad {
            message: message.into(),
            whisper: WhisperLines::default(),
        }
    }

    pub fn whisper(message: impl Into<String>) -> Self {
        Self::Whisper {
            message: message.into(),
            whisper: WhisperLines::default(),
        }
    }

    /// whisper.cpp's lines from the failed call, for log sites only.
    pub fn whisper_lines(&self) -> &WhisperLines {
        match self {
            Self::ModelLoad { whisper, .. } | Self::Whisper { whisper, .. } => whisper,
            Self::Decode(_) => &NO_LINES,
        }
    }

    /// A `Decode` error has no field for the lines, so it drops them.
    pub fn with_whisper_lines(mut self, lines: WhisperLines) -> Self {
        if let Self::ModelLoad { whisper, .. } | Self::Whisper { whisper, .. } = &mut self {
            *whisper = lines;
        }
        self
    }
}

/// True when the trimmed `s` is made only of bracket groups, with optional
/// whitespace between them: `[BLANK_AUDIO]`, `[ Inaudible ]`, `[報告 ]`,
/// `[silence] [silence]`. whisper.cpp emits these markers as ordinary segment
/// text. Without this check they land in `audio_fts` as searchable words.
///
/// A bracket group is `[`, then inner text with no `[` or `]` that is not
/// blank after trimming, then `]`. Any other text keeps the segment. So
/// `the [sic] answer` survives. So does live row 1501's shape, which is
/// markers wrapped around ordinary conversation. CHR-35 brought in this rule.
/// The rule before it checked only the outer brackets, and it required ASCII
/// inner text with no whitespace. It missed markers with spaces or non-ASCII
/// text, such as `[ Inaudible ]` and `[silence] [silence]`.
///
/// This is a heuristic, not a definition of a marker. It is structural rather
/// than an allow-list because the marker vocabulary is not stable across
/// models. It knowingly drops real speech in two shapes. CHR-35 accepted this
/// trade:
///
/// - Bracketed text alone in its segment, in any script: `[hello world]`,
///   `[这是一个完整的句子]`. Pinned by
///   `concat_segment_text_trade_drops_multiword_bracketed_text`,
///   `concat_segment_text_trade_drops_bracketed_text_in_spaceless_scripts` and
///   `concat_segment_text_trade_drops_bracketed_phrase_between_speech`.
/// - A bracketed token like `[sic]` that whisper splits into its own segment.
///   Pinned by `concat_segment_text_drops_bracketed_token_split_into_own_segment`.
///
/// `suppress_nst` would stop markers at decode time, but it is rejected. It
/// bans `[`, `]`, `(`, `)`, `"`, `:`, `#`, `>>` and `♪` tokens. That strips
/// quotes, times like `3:30` and `>>` speaker marks from real speech. It may
/// also push whisper to write words on silence.
fn is_whisper_marker(s: &str) -> bool {
    let mut rest = s.trim();
    loop {
        let Some(after_open) = rest.strip_prefix('[') else {
            return false;
        };
        let Some(close) = after_open.find(['[', ']']) else {
            return false;
        };
        let (inner, tail) = after_open.split_at(close);
        let Some(after_close) = tail.strip_prefix(']') else {
            return false;
        };
        if inner.trim().is_empty() {
            return false;
        }
        rest = after_close.trim_start();
        if rest.is_empty() {
            return true;
        }
    }
}

/// Concatenate whisper sub-segment texts and trim, dropping whisper's own
/// markers, so a segment whisper filled with `[BLANK_AUDIO]` reads as empty.
/// An empty result means "no usable speech".
///
/// This filter is not the only guard against music and noise. whisper.cpp
/// already skips a decode window's segments when `no_speech_prob` is above
/// `no_speech_thold` (default 0.6) and `avg_logprob` is below `logprob_thold`
/// (default -1.0). The engine keeps both defaults, so the skip is on.
/// `suppress_blank` is set too, but it only stops a window from opening with
/// end-of-text or a space. It is not a noise filter. whisper-rs 0.14.4 does
/// not expose the per-segment `no_speech_prob` for a state made by
/// `create_state`, so nothing here can filter on it (CHR-74).
pub fn concat_segment_text<'a>(segments: impl IntoIterator<Item = &'a str>) -> String {
    let mut out = String::new();
    for text in segments {
        if is_whisper_marker(text) {
            continue;
        }
        out.push_str(text);
    }
    out.trim().to_string()
}

const DECODE_RATE: usize = 16_000;
/// The rate `chronicle-audio` encodes at. `encode_rate_matches_the_audio_crate` pins it.
const ENCODE_RATE: usize = 48_000;
/// Rates libopus decodes to.
const SUPPORTED_RATES: [u32; 5] = [8_000, 12_000, 16_000, 24_000, 48_000];

/// Decode an Ogg/Opus segment to 16 kHz mono f32 PCM, the format whisper wants.
pub fn decode_opus_16k_mono(path: &Path) -> Result<Vec<f32>, TranscriptionError> {
    decode_opus_mono(path, DECODE_RATE as u32)
}

/// Decode an Ogg/Opus segment to mono f32 PCM at `rate`.
///
/// libopus resamples and downmixes to the output format itself. There is no
/// separate resampler, and the OpusHead channel count is not checked. Pre-skip
/// is dropped per the OpusHead. The final granule position clamps the tail.
pub fn decode_opus_mono(path: &Path, rate: u32) -> Result<Vec<f32>, TranscriptionError> {
    if !SUPPORTED_RATES.contains(&rate) {
        return Err(TranscriptionError::Decode("unsupported rate".into()));
    }
    let rate = rate as usize;
    // 120 ms, the longest packet libopus returns.
    let max_samples_per_packet = rate * 120 / 1_000;
    // No path in the error. Callers log it with the segment's id.
    let file = std::fs::File::open(path)
        .map_err(|e| TranscriptionError::Decode(format!("open audio file: {e}")))?;
    let mut reader = PacketReader::new(std::io::BufReader::new(file));

    // Packet 1: OpusHead. pre_skip is a u16 LE at byte offset 10 (48 kHz domain).
    let head = reader
        .read_packet()
        .map_err(|e| TranscriptionError::Decode(format!("read OpusHead: {e}")))?
        .ok_or_else(|| TranscriptionError::Decode("empty stream".into()))?;
    if head.data.len() < 12 || &head.data[0..8] != b"OpusHead" {
        return Err(TranscriptionError::Decode("missing OpusHead".into()));
    }
    let pre_skip = u16::from_le_bytes([head.data[10], head.data[11]]) as usize;

    // Packet 2: OpusTags — skip.
    reader
        .read_packet()
        .map_err(|e| TranscriptionError::Decode(format!("read OpusTags: {e}")))?
        .ok_or_else(|| TranscriptionError::Decode("missing OpusTags".into()))?;

    let mut decoder = Decoder::new(rate as u32, Channels::Mono)
        .map_err(|e| TranscriptionError::Decode(format!("decoder create: {e}")))?;

    let mut pcm: Vec<f32> = Vec::new();
    let mut buf = vec![0f32; max_samples_per_packet];
    let mut last_granule: u64 = 0;
    while let Some(packet) = reader
        .read_packet()
        .map_err(|e| TranscriptionError::Decode(format!("read packet: {e}")))?
    {
        let n = decoder
            .decode_float(&packet.data, &mut buf, false)
            .map_err(|e| TranscriptionError::Decode(format!("decode: {e}")))?;
        // The opus 0.3.1 binding casts libopus's return straight to usize, so a
        // negative error code (e.g. OPUS_INVALID_PACKET on a corrupt packet)
        // becomes a huge value rather than an Err. Reject anything past the
        // buffer instead of panicking on the out-of-bounds slice below.
        if n > buf.len() {
            return Err(TranscriptionError::Decode(format!(
                "decode returned {n} samples (buffer holds {})",
                buf.len()
            )));
        }
        pcm.extend_from_slice(&buf[..n]);
        last_granule = packet.absgp_page();
    }

    // Drop encoder pre-skip (scale 48 kHz → `rate`).
    let skip = pre_skip * rate / ENCODE_RATE;
    if skip >= pcm.len() {
        pcm.clear();
    } else {
        pcm.drain(..skip);
    }

    // Clamp to the granule-reported length to trim the encoder's zero padding.
    // Pre-CHR-229 files keep theirs, as do segments shorter than one output
    // sample, such as 1 or 2 samples at 16 kHz.
    // Divide, never multiply: `last_granule` is a raw u64 off the Ogg page and
    // a page on which no packet completes carries `u64::MAX`, so multiplying
    // first would overflow.
    let total =
        (last_granule.saturating_sub(pre_skip as u64) / (ENCODE_RATE / rate) as u64) as usize;
    if total > 0 && pcm.len() > total {
        pcm.truncate(total);
    }

    Ok(pcm)
}

/// A type that can turn 16 kHz mono PCM into a [`Transcript`]. The trait makes
/// the transcribe loop testable with a fake.
///
/// # Contract
///
/// Implementations return **speech text only**, with engine-specific markers
/// already removed. The rule for what counts as a marker is engine-specific, so
/// the filtering cannot live in the caller.
///
/// An empty or whitespace-only result means **no usable speech was found**.
/// That is an answer, not a failure: `pipeline::transcribe_loop` records it as
/// an attempt with a NULL transcript (CHR-38). Return `Err` only when
/// transcription could not be performed.
///
/// Input too short to hold speech is an empty answer too, not an `Err`.
///
/// `language` on an empty result need not be `None`. whisper reports a
/// detection even for silence, and `Storage::update_transcript_full` clears
/// `language` whenever the transcript collapses to nothing.
pub trait Transcriber: Send + Sync {
    fn transcribe(&self, pcm_16k_mono: &[f32]) -> Result<Transcript, TranscriptionError>;
    /// The resolved model variant, written to the transcript row.
    fn variant(&self) -> &str;
}

/// Holds one long-lived `T` behind a `Mutex`, created on first use.
///
/// Generic so lazy creation, invalidation and poison recovery are testable
/// with a fake `T` and no whisper model. Those paths are otherwise reachable
/// only from an ignored real-model test.
struct StateSlot<T> {
    slot: std::sync::Mutex<Option<T>>,
    /// How many values this slot has built. Stays at 1 for an engine's life
    /// unless a state is discarded and rebuilt.
    creations: std::sync::atomic::AtomicUsize,
}

impl<T> StateSlot<T> {
    fn new() -> Self {
        Self {
            slot: std::sync::Mutex::new(None),
            creations: std::sync::atomic::AtomicUsize::new(0),
        }
    }

    fn creation_count(&self) -> usize {
        self.creations.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Run `use_state` against the held value, creating it first if absent.
    fn with<R, E>(
        &self,
        make: impl FnOnce() -> Result<T, E>,
        use_state: impl FnOnce(&mut T) -> Result<R, E>,
    ) -> Result<R, E> {
        let mut slot = match self.slot.lock() {
            Ok(slot) => slot,
            Err(poisoned) => {
                let mut slot = poisoned.into_inner();
                // LOAD-BEARING: empty the slot before the `is_none` check
                // below. A panic leaves the poisoned mutex holding the
                // corrupted state. Keep it and `make()` never runs, so
                // `use_state` gets the corrupted state on this very call.
                *slot = None;
                self.slot.clear_poison();
                log::debug!("discarding transcription state after a panic");
                slot
            }
        };

        if slot.is_none() {
            // Not logged here: the caller reports this failure with its cause,
            // so a second detail-free line would precede every one that
            // matters.
            *slot = Some(make()?);
            self.creations
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
        let state = slot.as_mut().expect("populated above");

        let result = use_state(state);
        if result.is_err() {
            // A state that errored is never reused. Upstream documents no
            // reuse guarantee after an error, so do not invent one.
            //
            // Emptied before the log so a panicking logger cannot poison the
            // mutex with the errored state still in it.
            *slot = None;
            // Whisper-specific wording on purpose: this string is the anchor
            // CHR-18's live verification greps for. The count is the check.
            // One build per engine, plus one per discard that a later call
            // rebuilds. It logs at debug, so a live check reads debug lines.
            // The daemon's limited transcription line carries the error.
            log::debug!(
                "discarding transcription state after an error (built {} so far)",
                self.creation_count()
            );
        }
        result
    }
}

/// whisper.cpp engine. The `WhisperContext` (the loaded model) is created once
/// and shared via `Arc`. One `WhisperState` is created on first use and reused
/// for the life of the engine. Creating one allocates the whole GGML compute
/// backend, so doing it per call rebuilt Metal on every segment (CHR-18).
///
/// The slot holds its mutex across the whole decode, so concurrent
/// `transcribe` calls serialize. That costs nothing today: `transcribe_loop`
/// awaits each job before pulling the next. Per-worker states would bring
/// back the per-state backend allocation this exists to remove.
///
/// The trade is memory. The backend, KV caches and mel buffer stay resident
/// between segments and while the daemon is idle.
pub struct TranscriptionEngine {
    // Declared before `ctx` so it drops first, which is correct regardless of
    // how `WhisperState` holds its context. Do not reorder.
    state: StateSlot<WhisperState>,
    ctx: WhisperContext,
    variant: String,
}

impl TranscriptionEngine {
    /// Load the ggml model for `variant`, on Metal when that feature is on.
    /// On `Err` the caller logs and stays idle.
    pub fn load(base_dir: &Path, variant: ModelVariant) -> Result<Self, TranscriptionError> {
        let path = model_path(base_dir, variant);
        let path_str = path
            .to_str()
            .ok_or_else(|| TranscriptionError::model_load("model path is not UTF-8"))?;

        let mut params = WhisperContextParameters::default();
        params.use_gpu(cfg!(feature = "metal"));

        let capture = whisper_log::open();
        let ctx = match WhisperContext::new_with_params(path_str, params) {
            Ok(ctx) => ctx,
            Err(e) => {
                return Err(TranscriptionError::model_load(e.to_string())
                    .with_whisper_lines(capture.into_attached()));
            }
        };
        drop(capture);

        Ok(Self {
            state: StateSlot::new(),
            ctx,
            variant: variant.as_str().to_string(),
        })
    }
}

impl Transcriber for TranscriptionEngine {
    fn transcribe(&self, pcm_16k_mono: &[f32]) -> Result<Transcript, TranscriptionError> {
        // Guard before the slot, not inside it. Whisper rejects a too-short
        // buffer before it does any GPU work. Inside `StateSlot::with` that
        // rejection is an `Err`, which discards a state that never ran, and the
        // next segment would pay a full backend rebuild for nothing.
        //
        // A stop-flush of 3 to 122 samples at 48 kHz lands in that band, since
        // the decoder trims it to its real length.
        if let Some(empty) = short_pcm_transcript(pcm_16k_mono.len()) {
            return Ok(empty);
        }

        let capture = whisper_log::open();
        let result = self.state.with(
            || {
                self.ctx
                    .create_state()
                    .map_err(|e| TranscriptionError::whisper(e.to_string()))
            },
            |state| {
                let mut params = FullParams::new(SamplingStrategy::Greedy { best_of: 1 });
                params.set_translate(false);
                // language = None means "auto-detect AND transcribe". (set_detect_language(true)
                // is detect-ONLY — it returns 0 segments and no text. CHR-74 T11.)
                params.set_language(None);
                params.set_suppress_blank(true);
                // One. Any more threads would run at normal QoS, and spin
                // while this one waits for a CPU at utility (CHR-212).
                params.set_n_threads(1);
                // Pinned, not inherited: the state is shared across segments,
                // so this stops one segment's prompt history priming the next.
                // It is already the whisper.cpp default, but whisper-rs
                // documents it as `false` (whisper_params.rs:119-121). That
                // doc is wrong.
                //
                // Segments are still not fully independent. The state's
                // decoder RNG is seeded once and never reset, so temperature
                // fallback in one segment can shift later ones. Accepted:
                // whisper.cpp exposes no reseed. Mechanism and line cites are
                // on CHR-18.
                params.set_no_context(true);

                state
                    .full(params, pcm_16k_mono)
                    .map_err(|e| TranscriptionError::whisper(e.to_string()))?;

                let n = state
                    .full_n_segments()
                    .map_err(|e| TranscriptionError::whisper(e.to_string()))?;
                let mut texts: Vec<String> = Vec::with_capacity(n as usize);
                for i in 0..n {
                    // Lossy decode: a multibyte codepoint split across a segment boundary
                    // degrades to U+FFFD rather than failing the whole transcript (this
                    // feature auto-detects language, so non-Latin scripts are expected).
                    texts.push(
                        state
                            .full_get_segment_text_lossy(i)
                            .map_err(|e| TranscriptionError::whisper(e.to_string()))?,
                    );
                }

                let text = concat_segment_text(texts.iter().map(String::as_str));
                let language = state
                    .full_lang_id_from_state()
                    .ok()
                    .and_then(whisper_rs::get_lang_str)
                    .map(|s| s.to_string());

                Ok(Transcript { text, language })
            },
        );
        match result {
            Ok(transcript) => Ok(transcript),
            Err(e) => Err(e.with_whisper_lines(capture.into_attached())),
        }
    }

    fn variant(&self) -> &str {
        &self.variant
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;
    use tempfile::tempdir;

    #[test]
    fn display_ignores_attached_whisper_lines() {
        let plain = TranscriptionError::whisper("Failed to encode.");
        let lines = WhisperLines {
            lines: vec![WhisperLine {
                level: log::Level::Error,
                text: "failed to encode".into(),
            }],
            more: 2,
        };
        let attached =
            TranscriptionError::whisper("Failed to encode.").with_whisper_lines(lines.clone());
        assert_eq!(plain.to_string(), attached.to_string());
        assert_eq!(attached.to_string(), "whisper failed: Failed to encode.");
        assert_eq!(attached.whisper_lines(), &lines);
        let load = TranscriptionError::model_load("x").with_whisper_lines(lines);
        assert_eq!(load.to_string(), "model load failed: x");
        assert!(
            TranscriptionError::Decode("d".into())
                .whisper_lines()
                .lines
                .is_empty()
        );
    }

    /// Construct a `ModelVariant` for tests via the real allow-list parser.
    fn variant(name: &str) -> ModelVariant {
        parse_variant(name).expect("test variant must be allow-listed")
    }

    #[test]
    fn whisper_runs_on_one_thread() {
        let calls: Vec<_> = include_str!("lib.rs")
            .lines()
            .map(str::trim)
            .filter(|line| line.starts_with("params.set_n_threads("))
            .collect();
        assert_eq!(calls, ["params.set_n_threads(1);"]);
    }

    #[test]
    fn short_pcm_is_an_empty_answer() {
        for len in [0, 1, 40] {
            assert_eq!(
                short_pcm_transcript(len),
                Some(Transcript {
                    text: String::new(),
                    language: None,
                }),
                "{len} samples is too short to hold speech"
            );
        }
        assert_eq!(short_pcm_transcript(41), None);
    }

    #[test]
    fn state_slot_creates_once_and_reuses() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let creations = AtomicUsize::new(0);
        let slot: StateSlot<u32> = StateSlot::new();

        for _ in 0..5 {
            let out: Result<u32, ()> = slot.with(
                || {
                    creations.fetch_add(1, Ordering::Relaxed);
                    Ok(7)
                },
                |state| Ok(*state),
            );
            assert_eq!(out, Ok(7));
        }

        assert_eq!(
            creations.load(Ordering::Relaxed),
            1,
            "five calls must share one state"
        );
        assert_eq!(
            slot.creation_count(),
            1,
            "the slot's own counter must agree"
        );
    }

    #[test]
    fn state_slot_discards_a_state_that_errored() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let creations = AtomicUsize::new(0);
        let slot: StateSlot<u32> = StateSlot::new();
        let make = || {
            creations.fetch_add(1, Ordering::Relaxed);
            Ok(7)
        };

        let first: Result<u32, &str> = slot.with(make, |_| Err("boom"));
        assert_eq!(first, Err("boom"));

        let second: Result<u32, &str> = slot.with(make, |state| Ok(*state));
        assert_eq!(second, Ok(7));

        assert_eq!(
            creations.load(Ordering::Relaxed),
            2,
            "the errored state must be dropped, forcing a rebuild"
        );
        assert_eq!(
            slot.creation_count(),
            2,
            "the slot's own counter must agree"
        );
    }

    #[test]
    fn state_slot_recovers_from_a_poisoned_lock() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let creations = AtomicUsize::new(0);
        let slot: StateSlot<u32> = StateSlot::new();
        let make = || {
            creations.fetch_add(1, Ordering::Relaxed);
            Ok(7)
        };

        let poisoned = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _: Result<u32, ()> = slot.with(make, |_| panic!("decoder exploded"));
        }));
        assert!(poisoned.is_err(), "the closure must have panicked");

        let after: Result<u32, ()> = slot.with(make, |state| Ok(*state));
        assert_eq!(after, Ok(7), "a panic must not disable later calls");
        assert_eq!(creations.load(Ordering::Relaxed), 2);
        assert_eq!(
            slot.creation_count(),
            2,
            "the slot's own counter must agree"
        );
    }

    #[test]
    fn a_failed_rebuild_leaves_the_slot_empty() {
        let slot: StateSlot<u32> = StateSlot::new();

        let poisoned = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _: Result<u32, &str> = slot.with(|| Ok(7), |_| panic!("decoder exploded"));
        }));
        assert!(poisoned.is_err());

        // Rebuild fails. The suspect state must NOT survive into the next call.
        let failed: Result<u32, &str> = slot.with(|| Err("no gpu"), |state| Ok(*state));
        assert_eq!(failed, Err("no gpu"));

        // Next call gets a fresh state, never the one the panic left behind.
        let recovered: Result<u32, &str> = slot.with(|| Ok(99), |state| Ok(*state));
        assert_eq!(
            recovered,
            Ok(99),
            "a failed rebuild must leave the slot empty, not the old state"
        );
    }

    #[test]
    fn verify_sha1_accepts_matching_digest() {
        let dir = tempdir().unwrap();
        let p = dir.path().join("f");
        std::fs::write(&p, b"hello world").unwrap();
        // Known vector: sha1("hello world")
        assert!(verify_sha1(&p, "2aae6c35c94fcfb415dbe95f408b9ce91ee846ed").unwrap());
    }

    #[test]
    fn verify_sha1_rejects_mismatch() {
        let dir = tempdir().unwrap();
        let p = dir.path().join("f");
        std::fs::write(&p, b"hello world").unwrap();
        assert!(!verify_sha1(&p, "0000000000000000000000000000000000000000").unwrap());
    }

    #[test]
    fn verify_sha1_errors_on_missing_file() {
        assert!(verify_sha1(std::path::Path::new("/no/such/file"), "00").is_err());
    }

    #[test]
    fn verify_sha1_hashes_beyond_one_read_buffer() {
        // `io::copy` reads in 8 KiB chunks. 100 KB forces a second iteration,
        // which the 11-byte fixtures above never do.
        let dir = tempdir().unwrap();
        let p = dir.path().join("big");
        std::fs::write(&p, "a".repeat(100_000).as_bytes()).unwrap();
        assert!(verify_sha1(&p, "c4d4b30851182fc4eb8675494d42fd7f17e29c93").unwrap());
    }

    #[test]
    fn verify_sha1_compare_ignores_digest_case() {
        let dir = tempdir().unwrap();
        let p = dir.path().join("f");
        std::fs::write(&p, b"hello world").unwrap();
        assert!(verify_sha1(&p, "2AAE6C35C94FCFB415DBE95F408B9CE91EE846ED").unwrap());
    }

    #[test]
    fn supported_variants_constants() {
        assert_eq!(SUPPORTED_VARIANTS, &["base", "small", "medium"]);
        assert_eq!(DEFAULT_VARIANT.as_str(), "base");
        assert_eq!(MODELS_SUBDIR, "models");
    }

    #[test]
    fn parse_variant_accepts_allow_list() {
        assert_eq!(parse_variant("base").unwrap().as_str(), "base");
        assert_eq!(parse_variant("small").unwrap().as_str(), "small");
        assert_eq!(parse_variant("medium").unwrap().as_str(), "medium");
    }

    #[test]
    fn parse_variant_rejects_empty_and_unknown() {
        assert_eq!(parse_variant(""), None);
        assert_eq!(parse_variant("BASE"), None, "case-sensitive");
        assert_eq!(parse_variant("tiny"), None);
        assert_eq!(parse_variant("base "), None, "trailing space");
    }

    #[test]
    fn parse_variant_rejects_path_traversal_inputs() {
        assert_eq!(parse_variant("../base"), None);
        assert_eq!(parse_variant("base/"), None);
        assert_eq!(parse_variant("/base"), None);
        assert_eq!(parse_variant("../../etc/passwd"), None);
    }

    #[test]
    fn model_path_joins_base_models_filename() {
        let base = Path::new("/tmp/chronicle");
        assert_eq!(
            model_path(base, variant("base")),
            Path::new("/tmp/chronicle/models/ggml-base.bin"),
        );
        assert_eq!(
            model_path(base, variant("medium")),
            Path::new("/tmp/chronicle/models/ggml-medium.bin"),
        );
    }

    #[test]
    fn model_present_false_when_file_missing() {
        let dir = tempdir().unwrap();
        assert!(!model_present(dir.path(), variant("base")));
    }

    #[test]
    fn model_present_true_when_file_exists() {
        let dir = tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(MODELS_SUBDIR)).unwrap();
        std::fs::write(
            dir.path().join(MODELS_SUBDIR).join("ggml-base.bin"),
            b"fake model bytes",
        )
        .unwrap();
        assert!(model_present(dir.path(), variant("base")));
        // Different variant at the same location is still missing.
        assert!(!model_present(dir.path(), variant("small")));
    }

    #[test]
    fn concat_segment_text_joins_and_trims() {
        let segs = ["  hello ", "world  "];
        assert_eq!(concat_segment_text(segs.iter().copied()), "hello world");
    }

    #[test]
    fn concat_segment_text_empty_for_no_segments() {
        let segs: [&str; 0] = [];
        assert_eq!(concat_segment_text(segs.iter().copied()), "");
    }

    #[test]
    fn concat_segment_text_empty_for_whitespace_only() {
        let segs = ["   ", "\n\t"];
        assert_eq!(concat_segment_text(segs.iter().copied()), "");
    }

    #[test]
    fn concat_segment_text_drops_blank_audio_marker() {
        let segs = ["[BLANK_AUDIO]"];
        assert_eq!(concat_segment_text(segs.iter().copied()), "");
    }

    #[test]
    fn concat_segment_text_drops_marker_but_keeps_speech() {
        let segs = ["hello ", "[BLANK_AUDIO]", " world"];
        assert_eq!(concat_segment_text(segs.iter().copied()), "hello  world");
    }

    #[test]
    fn concat_segment_text_drops_other_bracketed_markers() {
        // Both seen in live rows. The rule is structural, not an allow-list.
        let segs = ["[Motor]", "[_BEG_]"];
        assert_eq!(concat_segment_text(segs.iter().copied()), "");
    }

    #[test]
    fn concat_segment_text_keeps_brackets_inside_prose() {
        // Single segment: that is what makes this pass. The split-segment
        // test below is the case where it does not.
        let segs = ["the [sic] answer"];
        assert_eq!(
            concat_segment_text(segs.iter().copied()),
            "the [sic] answer"
        );
    }

    /// Pins a KNOWN LOSS, not a guarantee. If this ever returns
    /// `"the [sic] answer"`, that is an improvement: update the test and the
    /// `is_whisper_marker` doc comment. CHR-35 accepted the loss. The
    /// expected value has a DOUBLE space, so a change to how the join handles
    /// whitespace also fails this test. Check which moved.
    #[test]
    fn concat_segment_text_drops_bracketed_token_split_into_own_segment() {
        let segs = ["the ", "[sic]", " answer"];
        assert_eq!(
            concat_segment_text(segs.iter().copied()),
            "the  answer",
            "a bracketed token in its own segment is dropped — known limitation, CHR-35"
        );
    }

    /// The other side of the same mechanism: a marker whisper splits out is
    /// removed while the speech beside it survives. Shape taken from live rows.
    #[test]
    fn concat_segment_text_drops_split_marker_but_keeps_neighbouring_speech() {
        let segs = ["[BLANK_AUDIO]", " >> and the second thing we tried."];
        assert_eq!(
            concat_segment_text(segs.iter().copied()),
            ">> and the second thing we tried."
        );
    }

    /// Pins the trade CHR-35 accepted: bracketed text alone in its segment is
    /// dropped, even when it was speech.
    #[test]
    fn concat_segment_text_trade_drops_multiword_bracketed_text() {
        let segs = ["[hello world]"];
        assert_eq!(concat_segment_text(segs.iter().copied()), "");
    }

    /// The same trade in scripts with no spaces between words.
    #[test]
    fn concat_segment_text_trade_drops_bracketed_text_in_spaceless_scripts() {
        for s in ["[这是一个完整的句子]", "[こんにちは世界]", "[สวัสดีชาวโลก]"]
        {
            let segs = [s];
            assert_eq!(
                concat_segment_text(segs.iter().copied()),
                "",
                "bracketed text alone in its segment is dropped in any script"
            );
        }
    }

    #[test]
    fn concat_segment_text_keeps_unclosed_bracket() {
        // Pins the closing-bracket condition. Two other tests also fail
        // without it.
        let segs = ["[unclosed"];
        assert_eq!(concat_segment_text(segs.iter().copied()), "[unclosed");
    }

    #[test]
    fn concat_segment_text_keeps_empty_brackets() {
        // Pins the non-empty condition. `[]` carries no marker name, so it is
        // punctuation, not a whisper emission.
        let segs = ["[]"];
        assert_eq!(concat_segment_text(segs.iter().copied()), "[]");
    }

    #[test]
    fn concat_segment_text_keeps_trailing_bracket_alone() {
        // Pins the opening-bracket condition. Letting a group start without `[`
        // also fails `concat_segment_text_keeps_a_closing_bracket_after_a_group`,
        // and no other test.
        let segs = ["sic]"];
        assert_eq!(concat_segment_text(segs.iter().copied()), "sic]");
    }

    #[test]
    fn concat_segment_text_drops_a_marker_carrying_a_leading_space() {
        // Pins the `trim()` inside `is_whisper_marker`. whisper emits a leading
        // space per segment, so the marker arrives as `" [BLANK_AUDIO]"`.
        // Delete that trim and only this test and
        // `concat_segment_text_drops_markers_with_outer_unicode_or_trailing_whitespace`
        // fail.
        let segs = ["hello", " [BLANK_AUDIO]", " world"];
        assert_eq!(concat_segment_text(segs.iter().copied()), "hello world");
    }

    #[test]
    fn concat_segment_text_keeps_blank_brackets() {
        let segs = ["[ ]"];
        assert_eq!(concat_segment_text(segs.iter().copied()), "[ ]");
    }

    #[test]
    fn concat_segment_text_keeps_text_after_a_marker() {
        let segs = ["[a]b"];
        assert_eq!(concat_segment_text(segs.iter().copied()), "[a]b");
    }

    #[test]
    fn concat_segment_text_keeps_marker_followed_by_unclosed_bracket() {
        let segs = ["[a][unclosed"];
        assert_eq!(concat_segment_text(segs.iter().copied()), "[a][unclosed");
    }

    #[test]
    fn concat_segment_text_keeps_speech_wrapped_in_markers() {
        // The shape of live row 1501, markers around real conversation, here
        // as one segment. The text between the groups is what keeps it.
        let s = "[ Background noise ] words [ Background noise ]";
        let segs = [s];
        assert_eq!(concat_segment_text(segs.iter().copied()), s);
    }

    #[test]
    fn concat_segment_text_keeps_whitespace_only_segment_between_speech() {
        // A segment of only whitespace holds no bracket group, so it is not a
        // marker. It is kept, and its spaces stay in the join.
        let segs = ["hello", "   ", "world"];
        assert_eq!(concat_segment_text(segs.iter().copied()), "hello   world");
    }

    #[test]
    fn concat_segment_text_keeps_a_marker_split_across_segments() {
        // Neither fragment is a marker alone, so both are kept and the join
        // rebuilds the marker. Migration 003's header relies on this.
        let segs = [" [Motor", "]"];
        assert_eq!(concat_segment_text(segs.iter().copied()), "[Motor]");
    }

    #[test]
    fn concat_segment_text_drops_two_adjacent_markers() {
        let segs = ["[a][b]"];
        assert_eq!(concat_segment_text(segs.iter().copied()), "");
    }

    #[test]
    fn concat_segment_text_drops_markers_with_inner_spaces() {
        for s in ["[ Inaudible ]", "[sad music]", "[Distant by the wind]"] {
            let segs = [s];
            assert_eq!(concat_segment_text(segs.iter().copied()), "", "{s}");
        }
    }

    #[test]
    fn concat_segment_text_drops_non_ascii_marker() {
        let segs = ["[報告 ]"];
        assert_eq!(concat_segment_text(segs.iter().copied()), "");
    }

    #[test]
    fn concat_segment_text_drops_several_markers_in_one_segment() {
        for s in ["[silence] [silence]", "[Music] [Music] [Music]"] {
            let segs = [s];
            assert_eq!(concat_segment_text(segs.iter().copied()), "", "{s}");
        }
    }

    #[test]
    fn concat_segment_text_keeps_nested_brackets() {
        let segs = ["[[x]]"];
        assert_eq!(concat_segment_text(segs.iter().copied()), "[[x]]");
    }

    #[test]
    fn concat_segment_text_keeps_bracket_opened_inside_a_group() {
        // Isolates the rule that inner text holds no `[`. `[[x]]` above is
        // also spared by its trailing `]`, which opens no group.
        let segs = ["[[x]"];
        assert_eq!(concat_segment_text(segs.iter().copied()), "[[x]");
    }

    #[test]
    fn concat_segment_text_keeps_marker_followed_by_empty_brackets() {
        let segs = ["[a][]"];
        assert_eq!(concat_segment_text(segs.iter().copied()), "[a][]");
    }

    #[test]
    fn concat_segment_text_keeps_text_between_markers() {
        let segs = ["[a]words[b]"];
        assert_eq!(concat_segment_text(segs.iter().copied()), "[a]words[b]");
    }

    #[test]
    fn concat_segment_text_keeps_a_closing_bracket_after_a_group() {
        // Isolates the rule that inner text holds no `]`: the first `]` closes
        // the group. It also needs the rule that only another group may follow
        // a group: dropping that check fails it too.
        let segs = ["[a]b]"];
        assert_eq!(concat_segment_text(segs.iter().copied()), "[a]b]");
    }

    #[test]
    fn concat_segment_text_drops_markers_with_outer_unicode_or_trailing_whitespace() {
        for s in ["\u{3000}[BLANK_AUDIO]", "[BLANK_AUDIO] "] {
            let segs = [s];
            assert_eq!(concat_segment_text(segs.iter().copied()), "", "{s:?}");
        }
    }

    #[test]
    fn concat_segment_text_treats_unicode_whitespace_as_whitespace() {
        // `trim` and `trim_start` use `char::is_whitespace`, so no-break and
        // ideographic spaces count as whitespace. An ASCII-only inner trim or
        // `trim_start` would fail this test.
        for s in ["[\u{00A0}]", "[\u{3000}]"] {
            let segs = [s];
            assert_eq!(
                concat_segment_text(segs.iter().copied()),
                s,
                "a group of only Unicode whitespace is blank"
            );
        }
        let segs = ["[a]\u{00A0}[b]"];
        assert_eq!(concat_segment_text(segs.iter().copied()), "");
    }

    /// Pins the trade inside speech. A bracketed phrase that whisper puts alone
    /// between two speech segments is lost. The join leaves a double space.
    #[test]
    fn concat_segment_text_trade_drops_bracketed_phrase_between_speech() {
        let segs = ["we said ", "[hello world]", " today"];
        assert_eq!(concat_segment_text(segs.iter().copied()), "we said  today");
    }

    #[test]
    fn decode_round_trips_to_48k_mono() {
        use chronicle_audio::OggOpusEncoder;
        let dir = tempdir().unwrap();
        let path = dir.path().join("seg.opus");
        let samples: Vec<f32> = (0..48_000)
            .map(|i| (i as f32 * 220.0 * std::f32::consts::TAU / 48_000.0).sin() * 0.2)
            .collect();
        OggOpusEncoder::new(24_000, opus::Application::Voip)
            .encode_to_file(&samples, &path)
            .unwrap();

        let pcm = decode_opus_mono(&path, 48_000).unwrap();
        // Exact lengths: the encoder flushes its tail and trims the padding.
        assert_eq!(pcm.len(), 48_000);
        let pcm16 = decode_opus_16k_mono(&path).unwrap();
        assert_eq!(pcm16.len(), 16_000);
    }

    #[test]
    fn a_missing_file_is_not_named_in_the_error() {
        let path = Path::new("/no-such-folder/kettle.opus");
        let e = decode_opus_mono(path, 48_000).unwrap_err().to_string();
        assert!(e.contains("open audio file"), "{e}");
        assert!(!e.contains("kettle") && !e.contains('/'), "{e}");
    }

    #[test]
    fn decode_rejects_an_unsupported_rate() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("any.opus");
        std::fs::write(&path, b"unused").unwrap();
        assert!(matches!(
            decode_opus_mono(&path, 44_100),
            Err(TranscriptionError::Decode(m)) if m == "unsupported rate"
        ));
    }

    #[test]
    fn decode_corrupt_page_errors_at_16k_and_48k() {
        use chronicle_audio::OggOpusEncoder;
        let dir = tempdir().unwrap();
        let path = dir.path().join("seg.opus");
        let samples = vec![0.1f32; 48_000];
        OggOpusEncoder::new(24_000, opus::Application::Voip)
            .encode_to_file(&samples, &path)
            .unwrap();
        let mut bytes = std::fs::read(&path).unwrap();
        let last = bytes.len() - 10;
        bytes[last] ^= 0xFF; // breaks the final page's CRC
        std::fs::write(&path, &bytes).unwrap();

        for rate in [16_000, 48_000] {
            assert!(
                matches!(
                    decode_opus_mono(&path, rate),
                    Err(TranscriptionError::Decode(_))
                ),
                "rate {rate} must report a decode error"
            );
        }
    }

    #[test]
    fn decode_round_trips_to_16k_mono() {
        use chronicle_audio::OggOpusEncoder;
        let dir = tempdir().unwrap();
        let path = dir.path().join("seg.opus");

        // 1 second of 48 kHz mono (a quiet 220 Hz tone).
        let samples: Vec<f32> = (0..48_000)
            .map(|i| (i as f32 * 220.0 * std::f32::consts::TAU / 48_000.0).sin() * 0.2)
            .collect();
        OggOpusEncoder::new(24_000, opus::Application::Voip)
            .encode_to_file(&samples, &path)
            .unwrap();

        let pcm = decode_opus_16k_mono(&path).unwrap();
        assert_eq!(pcm.len(), 16_000);
    }

    #[test]
    fn decode_rejects_non_opus_file() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("garbage.opus");
        std::fs::write(&path, b"not an ogg opus file at all").unwrap();
        assert!(matches!(
            decode_opus_16k_mono(&path),
            Err(TranscriptionError::Decode(_))
        ));
    }

    #[test]
    fn decode_empty_audio_returns_empty_pcm() {
        use chronicle_audio::OggOpusEncoder;
        let dir = tempdir().unwrap();
        let path = dir.path().join("empty.opus");
        // Zero samples → a headers-only stream (OpusHead + OpusTags, no audio).
        OggOpusEncoder::new(24_000, opus::Application::Voip)
            .encode_to_file(&[], &path)
            .unwrap();
        let pcm = decode_opus_16k_mono(&path).unwrap();
        assert!(
            pcm.is_empty(),
            "expected empty PCM, got {} samples",
            pcm.len()
        );
    }

    #[test]
    fn engine_load_fails_on_garbage_model() {
        let dir = tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(MODELS_SUBDIR)).unwrap();
        std::fs::write(
            dir.path().join(MODELS_SUBDIR).join("ggml-base.bin"),
            b"not a real ggml model",
        )
        .unwrap();
        let v = parse_variant("base").unwrap();
        assert!(matches!(
            TranscriptionEngine::load(dir.path(), v),
            Err(TranscriptionError::ModelLoad { .. })
        ));
    }

    /// `say` the phrase, encode with the production encoder, decode back to
    /// 16 kHz mono PCM — the same path the pipeline takes. Test-only.
    #[track_caller]
    #[allow(clippy::disallowed_methods, reason = "launches from a test process")]
    fn synthesize_test_phrase(phrase: &str) -> Vec<f32> {
        use chronicle_audio::OggOpusEncoder;

        // Generate speech with macOS `say` as 48 kHz mono f32 WAV.
        let dir = tempdir().unwrap();
        let wav = dir.path().join("tts.wav");
        let ok = std::process::Command::new("say")
            .args([
                "-o",
                wav.to_str().unwrap(),
                "--data-format=LEF32@48000",
                phrase,
            ])
            .status()
            .expect("failed to spawn `say` — is it on PATH?")
            .success();
        assert!(ok, "say failed");

        // Read the WAV's f32 samples (find the `data` chunk; rest is f32le).
        let bytes = std::fs::read(&wav).expect("failed to read `say` output");
        let data_pos = bytes
            .windows(4)
            .position(|w| w == b"data")
            .expect("no `data` chunk in `say` output")
            + 8; // skip the "data" tag + size
        let samples: Vec<f32> = bytes[data_pos..]
            .as_chunks::<4>()
            .0
            .iter()
            .map(|c| f32::from_le_bytes(*c))
            .collect();

        // Encode to Ogg/Opus with the production encoder at the production
        // bitrate (AudioConfig::default().bitrate), then decode like the
        // pipeline does.
        let opus = dir.path().join("tts.opus");
        OggOpusEncoder::new(64_000, opus::Application::Voip)
            .encode_to_file(&samples, &opus)
            .unwrap();
        let pcm = decode_opus_16k_mono(&opus).unwrap();

        // If `say` or the WAV parse yielded no audio, an empty transcript would
        // be blamed on the detect_language bug instead of the fixture.
        assert!(
            pcm.len() > DECODE_RATE,
            "TTS produced under 1s of audio ({} samples) — fix the fixture, not the engine",
            pcm.len()
        );
        pcm
    }

    /// Chronicle *base* dir — the one holding `models/` — resolved the way the
    /// daemon resolves it. Shared by the tests that need a real model, so they
    /// cannot drift apart on where they look.
    #[track_caller]
    fn test_base_dir(variant: ModelVariant) -> PathBuf {
        let home = std::env::var_os("HOME").expect("HOME environment variable must be set");
        let base = match chronicle_storage::data_root(
            std::path::Path::new(&home),
            std::env::var_os("CHRONICLE_DATA_DIR").as_deref(),
        ) {
            Ok(base) => base,
            Err(e) => panic!("{e}"),
        };
        // A missing model is a failure, not a skip. Reporting `ok` without
        // running whisper is how the detect_language bug went unnoticed.
        assert!(
            model_present(&base, variant),
            "no `{variant}` model at {} — provision one or set CHRONICLE_DATA_DIR",
            base.display()
        );
        base
    }

    /// What one state's create+free cycle costs: the work CHR-18 stops doing
    /// per call. The pre-fix path built and freed a state per `transcribe`, so
    /// the cycle is exactly the removed work. Do not quote it as a creation
    /// cost or as a transcription latency delta.
    #[test]
    #[ignore = "timing measurement for CHR-18; needs a provisioned model; run manually"]
    fn measure_state_create_free_cost() {
        // The figure is per-variant, and CHR-18's baseline run used `small`
        // while the code default is `base`.
        let variant = std::env::var("CHRONICLE_TEST_VARIANT")
            .ok()
            .map(|v| {
                parse_variant(&v).unwrap_or_else(|| {
                    panic!(
                        "CHRONICLE_TEST_VARIANT must be one of {SUPPORTED_VARIANTS:?}, got {v:?}"
                    )
                })
            })
            .unwrap_or(DEFAULT_VARIANT);
        let base = test_base_dir(variant);
        let engine = TranscriptionEngine::load(&base, variant).expect("model must be present");

        // Timed separately. This figure swings roughly 6x across runs with how
        // warm Metal is in the session, so it is not a stable number.
        let first_start = std::time::Instant::now();
        let first = engine.ctx.create_state().expect("first state");
        let first_elapsed = first_start.elapsed();
        drop(first);

        // Min is the most robust single figure; a scheduler hiccup skews a mean.
        let runs = 10;
        let mut samples: Vec<std::time::Duration> = Vec::with_capacity(runs);
        for _ in 0..runs {
            let iter_start = std::time::Instant::now();
            let state = engine.ctx.create_state().expect("state");
            drop(state);
            samples.push(iter_start.elapsed());
        }
        let elapsed: std::time::Duration = samples.iter().sum();
        samples.sort();
        let min = samples[0];
        // True median for an even `runs`: the mean of the two middles.
        let median = (samples[runs / 2 - 1] + samples[runs / 2]) / 2;

        // `whisper-rs-sys` builds whisper.cpp with a hardcoded CMake `Release`,
        // so a debug run measures the same native code. The label says so.
        println!(
            "state create+free ({}, rustc {}, whisper.cpp Release always): \
             first-after-load {:?} (NOT reproducible -- Metal warmth), \
             then {} runs: min {:?}, median {:?}, mean {:?}, total {:?}",
            variant.as_str(),
            if cfg!(debug_assertions) {
                "debug"
            } else {
                "release"
            },
            first_elapsed,
            runs,
            min,
            median,
            elapsed / runs as u32,
            elapsed
        );
    }

    #[test]
    #[ignore = "needs a provisioned whisper model + macOS `say`; run manually"]
    fn engine_transcribes_real_speech() {
        let base = test_base_dir(DEFAULT_VARIANT);

        let pcm = synthesize_test_phrase("the quick brown fox jumps over the lazy dog");
        let engine = TranscriptionEngine::load(&base, DEFAULT_VARIANT).unwrap();

        // 1) Cold: the short-PCM guard must answer before the slot is ever
        // populated, or a too-short first segment pays a full backend build.
        assert_eq!(
            engine.transcribe(&[0.0; 1]).unwrap(),
            Transcript {
                text: String::new(),
                language: None,
            },
            "a too-short buffer is an empty answer"
        );
        assert_eq!(
            engine.state.creation_count(),
            0,
            "a too-short buffer must not have built a state"
        );

        // 2) Transcribe with the real engine and assert it produced text.
        let t = engine.transcribe(&pcm).unwrap();
        assert!(
            !t.text.is_empty(),
            "expected non-empty transcript, got empty (the detect_language bug)"
        );
        let lower = t.text.to_lowercase();
        assert!(
            lower.contains("fox") || lower.contains("quick") || lower.contains("brown"),
            "transcript should contain a spoken word, got: {:?}",
            t.text
        );
        // `set_language(None)` must auto-detect as well as transcribe.
        assert_eq!(
            t.language.as_deref(),
            Some("en"),
            "expected auto-detected language `en`"
        );

        // 3) Second call on the SAME engine — this is the CHR-18 guarantee.
        // No words in common with phrase 1, so a stale first result cannot pass.
        let second_pcm = synthesize_test_phrase("pack my box with five dozen liquor jugs");
        let second = engine.transcribe(&second_pcm).expect("second transcribe");
        let lower = second.text.to_lowercase();
        assert!(
            lower.contains("box") || lower.contains("dozen") || lower.contains("jugs"),
            "second transcription on a reused state returned: {:?}",
            second.text
        );

        // The point of CHR-18: two transcriptions, ONE state.
        assert_eq!(
            engine.state.creation_count(),
            1,
            "two transcriptions must share one whisper state"
        );

        // 4) Warm: the same guard with the slot populated. Without it the `Err`
        // from `full()` reaches `StateSlot::with` and discards a healthy state.
        assert_eq!(
            engine.transcribe(&[]).unwrap(),
            Transcript {
                text: String::new(),
                language: None,
            },
            "empty PCM is an empty answer"
        );

        // The rebuild moves the counter, not the discard, so the warm empty
        // call must be followed by a real one or the guard is invisible.
        let third = engine
            .transcribe(&second_pcm)
            .expect("third transcribe after an empty buffer");
        let lower = third.text.to_lowercase();
        assert!(
            lower.contains("box") || lower.contains("dozen") || lower.contains("jugs"),
            "third transcription after an empty buffer returned: {:?}",
            third.text
        );
        assert_eq!(
            engine.state.creation_count(),
            1,
            "an empty buffer must not have discarded the state"
        );
    }

    #[test]
    fn decode_handles_partial_final_frame() {
        use chronicle_audio::OggOpusEncoder;
        let dir = tempdir().unwrap();
        let path = dir.path().join("partial.opus");
        // Not a whole-frame multiple → exercises the padded final frame + granule trim.
        let samples: Vec<f32> = (0..24_137)
            .map(|i| (i as f32 * 200.0 * std::f32::consts::TAU / 48_000.0).sin() * 0.2)
            .collect();
        OggOpusEncoder::new(24_000, opus::Application::Voip)
            .encode_to_file(&samples, &path)
            .unwrap();
        let pcm = decode_opus_16k_mono(&path).unwrap();
        assert_eq!(pcm.len(), 24_137 / 3);
    }

    fn tone_440(range: std::ops::Range<usize>) -> Vec<f32> {
        range
            .map(|i| (i as f32 * 440.0 * std::f32::consts::TAU / 48_000.0 + 1.0).sin() * 0.2)
            .collect()
    }

    fn encode_64k(samples: &[f32], app: opus::Application, path: &Path) {
        chronicle_audio::OggOpusEncoder::new(64_000, app)
            .encode_to_file(samples, path)
            .unwrap();
    }

    /// Every packet of an Ogg/Opus file, headers included.
    fn read_packets(path: &Path) -> Vec<ogg::Packet> {
        let file = std::fs::File::open(path).unwrap();
        let mut reader = PacketReader::new(std::io::BufReader::new(file));
        let mut packets = Vec::new();
        while let Some(p) = reader.read_packet().unwrap() {
            packets.push(p);
        }
        packets
    }

    fn pre_skip_of(packets: &[ogg::Packet]) -> u64 {
        assert!(packets[0].data.starts_with(b"OpusHead"), "not an OpusHead");
        u64::from(u16::from_le_bytes([
            packets[0].data[10],
            packets[0].data[11],
        ]))
    }

    /// Rewrites `src` to `dst` with pre-CHR-229 granules, which count the last
    /// frame whole. Returns the number of audio packets.
    fn remux_with_whole_frame_granules(src: &Path, dst: &Path) -> usize {
        use ogg::writing::{PacketWriteEndInfo, PacketWriter};
        let packets = read_packets(src);
        let pre_skip = pre_skip_of(&packets);
        let file = std::fs::File::create(dst).unwrap();
        let mut writer = PacketWriter::new(std::io::BufWriter::new(file));
        for header in &packets[..2] {
            writer
                .write_packet(header.data.clone(), 1, PacketWriteEndInfo::EndPage, 0)
                .unwrap();
        }
        let audio = &packets[2..];
        for (k, p) in audio.iter().enumerate() {
            let info = if k + 1 == audio.len() {
                PacketWriteEndInfo::EndStream
            } else {
                PacketWriteEndInfo::NormalPacket
            };
            let granule = pre_skip + 960 * (k as u64 + 1);
            writer
                .write_packet(p.data.clone(), 1, info, granule)
                .unwrap();
        }
        use std::io::Write;
        writer.into_inner().flush().unwrap();
        audio.len()
    }

    #[test]
    fn an_old_layout_file_decodes_every_frame_less_pre_skip() {
        let dir = tempdir().unwrap();
        let src = dir.path().join("src.opus");
        let old = dir.path().join("old.opus");
        encode_64k(&tone_440(0..24_137), opus::Application::Voip, &src);
        let frames = remux_with_whole_frame_granules(&src, &old);
        let pre_skip = pre_skip_of(&read_packets(&old)) as usize;
        assert_eq!(
            decode_opus_mono(&old, 48_000).unwrap().len(),
            frames * 960 - pre_skip
        );
        assert_eq!(
            decode_opus_16k_mono(&old).unwrap().len(),
            frames * 320 - pre_skip / 3
        );
    }

    fn rms(x: &[f32]) -> f32 {
        (x.iter().map(|v| v * v).sum::<f32>() / x.len() as f32).sqrt()
    }

    #[test]
    fn segments_decode_to_their_encoded_length() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("seg.opus");
        for app in [opus::Application::Voip, opus::Application::Audio] {
            encode_64k(&tone_440(0..48_000), app, &path);
            assert_eq!(
                decode_opus_mono(&path, 48_000).unwrap().len(),
                48_000,
                "{app:?}"
            );
            assert_eq!(
                decode_opus_16k_mono(&path).unwrap().len(),
                16_000,
                "{app:?}"
            );
        }
    }

    #[test]
    fn adjacent_segments_join_with_no_gap() {
        const N: usize = 48_000;
        let dir = tempdir().unwrap();
        let tone = tone_440(0..2 * N);
        // Measured 14.39 dB (Voip) and 33.82 dB (Audio) when CHR-229 was planned.
        for (app, min_snr_db) in [
            (opus::Application::Voip, 10.0),
            (opus::Application::Audio, 25.0),
        ] {
            let (pa, pb) = (dir.path().join("a.opus"), dir.path().join("b.opus"));
            encode_64k(&tone[..N], app, &pa);
            encode_64k(&tone[N..], app, &pb);
            // Placed by offset, as `place_track` does. Concatenating would hide a
            // hole as a time shift.
            let mut placed = vec![0.0f32; 2 * N];
            for (offset, path) in [(0, &pa), (N, &pb)] {
                let pcm = decode_opus_mono(path, 48_000).unwrap();
                let n = pcm.len().min(N);
                placed[offset..offset + n].copy_from_slice(&pcm[..n]);
            }
            let window = N - 480..N + 480;
            let floor = 0.5 * rms(&tone[window.clone()]);
            for block in placed[window.clone()].chunks(48) {
                assert!(
                    rms(block) >= floor,
                    "{app:?}: a quiet 1 ms block at the join"
                );
            }
            let signal: f32 = tone[window.clone()].iter().map(|x| x * x).sum();
            let noise: f32 = window.clone().map(|i| (placed[i] - tone[i]).powi(2)).sum();
            let snr_db = 10.0 * (signal / noise).log10();
            assert!(
                snr_db >= min_snr_db,
                "{app:?}: SNR {snr_db:.2} dB at the join"
            );
        }
    }

    /// Keep N = 254 * 960 + 649 and + 959. Of these lengths only they give 256
    /// frames, which puts a full 255-packet page before the last packet.
    #[test]
    fn new_files_number_pages_by_decoded_samples() {
        let dir = tempdir().unwrap();
        for base in [0, 960, 254 * 960] {
            for r in [0, 1, 648, 649, 959] {
                let n = base + r;
                let path = dir.path().join(format!("{n}.opus"));
                encode_64k(&vec![0.0; n], opus::Application::Voip, &path);
                let packets = read_packets(&path);
                assert_eq!(packets[0].data[9], 1, "N={n}: OpusHead channel count");
                let audio = &packets[2..];
                if n == 0 {
                    assert!(audio.is_empty(), "N=0 writes headers only");
                    continue;
                }
                assert!(
                    audio.last().unwrap().last_in_stream(),
                    "N={n}: end of stream"
                );
                let pre_skip = pre_skip_of(&packets);
                // Silence keeps each packet in one lacing value. A page
                // therefore holds 255 packets.
                assert!(audio.iter().all(|p| p.data.len() < 255), "N={n}");
                // Each audio page's granule position and its packet count.
                let mut pages: Vec<(u64, u64)> = Vec::new();
                let mut on_page = 0;
                for p in audio {
                    on_page += 1;
                    if p.last_in_page() {
                        pages.push((p.absgp_page(), on_page));
                        on_page = 0;
                    }
                }
                if n == 244_489 || n == 244_799 {
                    let counts: Vec<u64> = pages.iter().map(|&(_, count)| count).collect();
                    assert_eq!(counts, [255, 1], "N={n}: page boundary");
                }
                let (last, earlier) = pages.split_last().unwrap();
                let mut completed = 0;
                for &(granule, count) in earlier {
                    completed += count;
                    assert_eq!(granule, 960 * completed, "N={n}: a page before the last");
                }
                assert_eq!(last.0, pre_skip + n as u64, "N={n}: final granule");
                if let Some(&(before, _)) = earlier.last() {
                    assert!(last.0 > before, "N={n}: the final granule went backward");
                    // RFC 7845 sections 4.4 and 4.5: a player takes the first
                    // page's start offset and the pre-skip off the final granule.
                    let (first, first_count) = pages[0];
                    let start = first - 960 * first_count;
                    assert_eq!(
                        last.0 - start - pre_skip,
                        n as u64,
                        "N={n}: a player's count"
                    );
                }
                assert_eq!(decode_opus_mono(&path, 48_000).unwrap().len(), n, "N={n}");
            }
        }
    }

    #[test]
    fn manifest_covers_every_supported_variant() {
        for v in SUPPORTED_VARIANTS {
            let variant = parse_variant(v).unwrap();
            let info = model_info(variant);
            assert_eq!(info.variant, variant);
            assert!(info.url.starts_with("https://huggingface.co/"));
            assert!(
                info.url.ends_with(&format!("ggml-{v}.bin")),
                "{v}: url must point at its own variant's file"
            );
            assert_eq!(info.sha1.len(), 40, "sha1 must be 40 hex chars");
            assert!(info.sha1.chars().all(|c| c.is_ascii_hexdigit()));
            assert!(info.size_bytes > 100_000_000, "all variants exceed 100 MB");
        }
    }

    #[test]
    fn encode_rate_matches_the_audio_crate() {
        assert_eq!(ENCODE_RATE as u32, chronicle_audio::SAMPLE_RATE);
    }

    #[test]
    fn manifest_pins_match_fetch_script_values() {
        // Sizes have no in-repo counterpart, so exact pins catch edits.
        let script = std::fs::read_to_string(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../../scripts/fetch-whisper-model.sh"),
        )
        .expect("fetch script readable");
        for v in SUPPORTED_VARIANTS {
            let info = model_info(parse_variant(v).unwrap());
            // Anchor to the variant's own case branch, not the whole file —
            // an unanchored contains() passes when two branches swap values.
            let label = format!("{v})");
            let start = script
                .find(&label)
                .unwrap_or_else(|| panic!("{v}: case branch missing from fetch script"));
            let end = script[start..]
                .find(";;")
                .map_or(script.len(), |e| start + e);
            let branch = &script[start..end];
            assert!(
                branch.contains(info.sha1),
                "{v}: sha1 drifted from its fetch-script branch"
            );
            assert!(
                branch.contains(info.url),
                "{v}: url drifted from its fetch-script branch"
            );
        }
        assert_eq!(
            model_info(parse_variant("base").unwrap()).size_bytes,
            148_000_000
        );
        assert_eq!(
            model_info(parse_variant("small").unwrap()).size_bytes,
            488_000_000
        );
        assert_eq!(
            model_info(parse_variant("medium").unwrap()).size_bytes,
            1_534_000_000
        );
    }
}
