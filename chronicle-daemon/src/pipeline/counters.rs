//! Atomic counters for the screenshot and audio pipelines.
//!
//! Values are exported via the Status IPC. All fields use `AtomicU64` and
//! `Ordering::Relaxed` — these counters are eventually-consistent
//! observability, never used for synchronization.

#![allow(dead_code)]

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

/// Live pipeline counters. Cheap to clone via `Arc`.
#[derive(Default)]
pub struct PipelineCounters {
    pub frames_processed: AtomicU64,
    pub frames_failed: AtomicU64,
    pub ocr_enqueued: AtomicU64,
    pub ocr_dropped: AtomicU64,
    pub audio_segments_persisted: AtomicU64,
    pub transcription_enqueued: AtomicU64,
    pub transcription_dropped: AtomicU64,
    /// Media rows handed out over IPC with a path. The denominator for
    /// `media_absent`; the two are incremented separately and `Relaxed` gives
    /// no ordering between them, so a snapshot can briefly show absent > served.
    pub media_served: AtomicU64,
    /// Of those, how many had no file. A non-zero value is not by itself an
    /// alarm — `cleanup_media` deletes files before rows, so a search served
    /// during a cleanup sees rows whose files are already gone. This counter
    /// only increments and resets at process start, so it cannot tell that
    /// apart from a real fault within one lifetime; compare across restarts.
    /// It counts serve events, not distinct rows. See CHR-34.
    pub media_absent: AtomicU64,
    /// Limiters for the capture path's log lines.
    pub logs: crate::pipeline::PipelineLogs,
}

impl PipelineCounters {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    pub fn snapshot(&self) -> CountersSnapshot {
        CountersSnapshot {
            frames_processed: self.frames_processed.load(Ordering::Relaxed),
            frames_failed: self.frames_failed.load(Ordering::Relaxed),
            ocr_enqueued: self.ocr_enqueued.load(Ordering::Relaxed),
            ocr_dropped: self.ocr_dropped.load(Ordering::Relaxed),
            audio_segments_persisted: self.audio_segments_persisted.load(Ordering::Relaxed),
            transcription_enqueued: self.transcription_enqueued.load(Ordering::Relaxed),
            transcription_dropped: self.transcription_dropped.load(Ordering::Relaxed),
            media_served: self.media_served.load(Ordering::Relaxed),
            media_absent: self.media_absent.load(Ordering::Relaxed),
        }
    }
}

/// Point-in-time snapshot of all counters.
#[derive(Debug, Clone, Copy, Default)]
pub struct CountersSnapshot {
    pub frames_processed: u64,
    pub frames_failed: u64,
    pub ocr_enqueued: u64,
    pub ocr_dropped: u64,
    pub audio_segments_persisted: u64,
    pub transcription_enqueued: u64,
    pub transcription_dropped: u64,
    pub media_served: u64,
    pub media_absent: u64,
}
