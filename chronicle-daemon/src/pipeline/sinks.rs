//! Trait abstractions over the screenshot pipeline's side effects.
//!
//! These traits let `insert_and_enqueue` be unit-tested without touching
//! SQLite or the OCR channel. Production code uses the concrete impls
//! (`ScreenshotSink` for `Storage`, and `TokioOcrSink`).

#![allow(dead_code)]

use std::path::{Path, PathBuf};
use std::sync::Arc;

use async_trait::async_trait;
use chronicle_capture::AppMetadata;
use chronicle_storage::{ScreenshotMetadata, Storage};
use tokio::sync::{mpsc, watch};

/// Persists screenshot metadata and cleans up staged files on failure.
#[async_trait]
pub trait ScreenshotSink: Send + Sync {
    async fn insert(&self, meta: ScreenshotMetadata) -> anyhow::Result<i64>;
    fn delete_file(&self, path: &Path) -> chronicle_storage::Result<()>;
}

/// Forwards OCR jobs downstream. Implementations must not block.
pub trait OcrSink: Send + Sync {
    fn try_enqueue(&self, job: OcrJob) -> OcrEnqueueResult;
}

/// A screenshot ready for OCR processing.
pub struct OcrJob {
    pub row_id: i64,
    pub image_path: PathBuf,
}

/// Result of attempting to enqueue an OCR job.
pub enum OcrEnqueueResult {
    Enqueued,
    ChannelFull,
    ChannelClosed,
}

/// Looks up the frontmost application. Implementations are expected to be
/// fast — the pipeline calls this on every frame.
pub trait AppMetadataProvider: Send + Sync {
    fn frontmost(&self) -> AppMetadata;
}

/// Unfinished live OCR jobs. Live OCR is idle at 0. Starts at 1, for an
/// `ocr_loop` that has not yet waited on its queue.
pub struct LiveOcr(watch::Sender<usize>);

impl LiveOcr {
    pub fn new() -> Self {
        Self(watch::Sender::new(1))
    }

    fn add(&self) {
        self.0.send_modify(|jobs| *jobs += 1);
    }

    /// `ocr_loop` calls this once before its first wait, and once after each
    /// job, whether or not a row changed.
    pub(super) fn finish(&self) {
        self.0.send_modify(|jobs| *jobs -= 1);
    }

    pub fn is_idle(&self) -> bool {
        *self.0.borrow() == 0
    }

    /// Whether a task waits in `idle`.
    #[cfg(test)]
    pub(crate) fn has_waiter(&self) -> bool {
        self.0.receiver_count() > 0
    }

    pub async fn idle(&self) {
        // Fails only when the sender is gone, and `self` holds it.
        let _ = self.0.subscribe().wait_for(|jobs| *jobs == 0).await;
    }
}

/// `tokio::mpsc`-backed `OcrSink`.
pub struct TokioOcrSink {
    tx: mpsc::Sender<(i64, PathBuf)>,
    live: Arc<LiveOcr>,
}

impl TokioOcrSink {
    pub fn new(tx: mpsc::Sender<(i64, PathBuf)>, live: Arc<LiveOcr>) -> Self {
        Self { tx, live }
    }
}

impl OcrSink for TokioOcrSink {
    fn try_enqueue(&self, job: OcrJob) -> OcrEnqueueResult {
        // Counted first, so the job is never in the queue uncounted.
        self.live.add();
        let refused = match self.tx.try_send((job.row_id, job.image_path)) {
            Ok(()) => return OcrEnqueueResult::Enqueued,
            Err(mpsc::error::TrySendError::Full(_)) => OcrEnqueueResult::ChannelFull,
            Err(mpsc::error::TrySendError::Closed(_)) => OcrEnqueueResult::ChannelClosed,
        };
        self.live.finish();
        refused
    }
}

/// Forwards transcription jobs downstream. Implementations must not block.
pub trait TranscriptionSink: Send + Sync {
    fn try_enqueue(&self, job: TranscriptionJob) -> TranscriptionEnqueueResult;
}

/// A persisted audio segment ready for transcription. Carries the **permanent**
/// path (post-move), never the staging path.
pub struct TranscriptionJob {
    pub row_id: i64,
    pub audio_path: PathBuf,
}

/// A pending row sent by the backfill task. The worker answers on `reply`.
pub struct BackfillJob {
    pub row_id: i64,
    pub audio_path: PathBuf,
    pub reply: tokio::sync::oneshot::Sender<BackfillOutcome>,
    /// The backfill task's token. The worker starts no job after it fires.
    pub cancel: chronicle_ipc::CancellationToken,
    /// Whether the backfill may start now (CHR-73). A job can wait behind live
    /// work after the gate passed, so the worker asks again before it starts.
    pub ready: Arc<dyn Fn() -> bool + Send + Sync>,
}

/// Result of attempting to enqueue a transcription job.
pub enum TranscriptionEnqueueResult {
    Enqueued,
    ChannelFull,
    ChannelClosed,
    /// No model loaded — transcription is idle; not a drop.
    Disabled,
}

/// What happened to one transcription job.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BackfillOutcome {
    Transcribed,
    NoSpeech,
    /// The audio file is missing or does not decode. Counted as an attempt.
    DecodeFailed,
    /// Whisper failed, the task panicked, or the result could not be written.
    EngineFailed,
    /// No result was written: no engine is loaded, the row is no longer pending
    /// or could not be checked, or the job's token fired first. The row may
    /// already hold this job's attempt.
    Skipped,
    /// `ready` said no when the worker reached the job, or again after its
    /// pending check. Nothing ran, no attempt was counted, and the backfill
    /// sends the row again once its gate opens.
    NotNow,
}

/// `tokio::mpsc`-backed `TranscriptionSink`, gated on the engine handle:
/// while no engine is loaded, enqueues report `Disabled` (idle, not a drop)
/// — bit-for-bit the old `NoopTranscriptionSink` counter semantics.
///
/// The gate is checked BEFORE `try_send`, so an engine-less sink reports
/// `Disabled` even when its channel is closed. That ordering is the
/// \[Catalog\] contract: a daemon booting without a model must not count
/// drops, and before this task it could not, because it held a sink with no
/// channel at all.
pub struct TokioTranscriptionSink {
    pub tx: mpsc::Sender<TranscriptionJob>,
    pub engine: std::sync::Arc<crate::provisioning::EngineHandle>,
}

impl TranscriptionSink for TokioTranscriptionSink {
    fn try_enqueue(&self, job: TranscriptionJob) -> TranscriptionEnqueueResult {
        if !self.engine.is_loaded() {
            return TranscriptionEnqueueResult::Disabled;
        }
        match self.tx.try_send(job) {
            Ok(()) => TranscriptionEnqueueResult::Enqueued,
            Err(mpsc::error::TrySendError::Full(_)) => TranscriptionEnqueueResult::ChannelFull,
            Err(mpsc::error::TrySendError::Closed(_)) => TranscriptionEnqueueResult::ChannelClosed,
        }
    }
}

#[async_trait]
impl ScreenshotSink for Storage {
    async fn insert(&self, meta: ScreenshotMetadata) -> anyhow::Result<i64> {
        Ok(self.insert_screenshot(meta).await?)
    }

    fn delete_file(&self, path: &Path) -> chronicle_storage::Result<()> {
        self.media_manager().delete_file(path).map(|_| ())
    }
}

#[cfg(test)]
mod transcription_sink_tests {
    use super::*;
    use std::path::PathBuf;

    /// Stand-in engine. Only its presence in the handle matters here — the
    /// sink gates on `is_loaded()` and never transcribes.
    struct StubEngine;

    impl chronicle_transcription::Transcriber for StubEngine {
        fn transcribe(
            &self,
            _pcm_16k_mono: &[f32],
        ) -> Result<chronicle_transcription::Transcript, chronicle_transcription::TranscriptionError>
        {
            unreachable!("never called in sink tests")
        }
        fn variant(&self) -> &str {
            "base"
        }
    }

    /// An `EngineHandle` with an engine already in it.
    fn loaded_handle() -> std::sync::Arc<crate::provisioning::EngineHandle> {
        let handle = std::sync::Arc::new(crate::provisioning::EngineHandle::new());
        handle.set(std::sync::Arc::new(StubEngine));
        handle
    }

    #[test]
    fn tokio_sink_reports_full_then_closed() {
        let (tx, rx) = tokio::sync::mpsc::channel(1);
        let sink = TokioTranscriptionSink {
            tx,
            engine: loaded_handle(),
        };
        let job = || TranscriptionJob {
            row_id: 1,
            audio_path: PathBuf::from("/tmp/a.opus"),
        };

        assert!(matches!(
            sink.try_enqueue(job()),
            TranscriptionEnqueueResult::Enqueued
        ));
        assert!(matches!(
            sink.try_enqueue(job()),
            TranscriptionEnqueueResult::ChannelFull
        ));
        drop(rx);
        assert!(matches!(
            sink.try_enqueue(job()),
            TranscriptionEnqueueResult::ChannelClosed
        ));
    }

    #[test]
    fn tokio_sink_disabled_while_handle_empty() {
        let handle = crate::provisioning::EngineHandle::new();
        let (tx, _rx) = tokio::sync::mpsc::channel(1);
        let sink = TokioTranscriptionSink {
            tx,
            engine: std::sync::Arc::new(handle),
        };
        let job = TranscriptionJob {
            row_id: 1,
            audio_path: PathBuf::from("/tmp/a.opus"),
        };
        assert!(matches!(
            sink.try_enqueue(job),
            TranscriptionEnqueueResult::Disabled
        ));
    }

    #[test]
    fn tokio_sink_enqueues_once_engine_set() {
        let (tx, _rx) = tokio::sync::mpsc::channel(1);
        let sink = TokioTranscriptionSink {
            tx,
            engine: loaded_handle(),
        };
        let job = TranscriptionJob {
            row_id: 1,
            audio_path: PathBuf::from("/tmp/a.opus"),
        };
        assert!(matches!(
            sink.try_enqueue(job),
            TranscriptionEnqueueResult::Enqueued
        ));
    }

    #[test]
    fn tokio_sink_disabled_takes_precedence_over_closed_channel() {
        // [Catalog] pipeline.md: "Disabled means no model is loaded, so it is
        // idle, not a drop, and is not counted." A closed channel on an
        // engine-less sink must still report Disabled, not ChannelClosed —
        // otherwise boot-without-a-model would start counting drops the old
        // NoopTranscriptionSink never counted.
        let (tx, rx) = tokio::sync::mpsc::channel(1);
        drop(rx);
        let sink = TokioTranscriptionSink {
            tx,
            engine: std::sync::Arc::new(crate::provisioning::EngineHandle::new()),
        };
        let job = TranscriptionJob {
            row_id: 1,
            audio_path: PathBuf::from("/tmp/a.opus"),
        };
        assert!(matches!(
            sink.try_enqueue(job),
            TranscriptionEnqueueResult::Disabled
        ));
    }
}
