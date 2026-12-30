//! Atomic counters for the screenshot and audio pipelines.
//!
//! Values are exported via the Status IPC. Counter fields use `AtomicU64` and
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
    /// Decode plus whisper time over transcribed segments: totals and the
    /// longest one (CHR-73).
    pub transcribe_speed: Arc<TranscribeSpeed>,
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

/// Decode plus whisper time since the daemon started: totals and the longest
/// job.
#[derive(Default)]
pub struct TranscribeSpeed {
    segments_timed: AtomicU64,
    decode_whisper_ms_total: AtomicU64,
    decode_whisper_ms_max: AtomicU64,
    audio_ms_total: AtomicU64,
}

impl TranscribeSpeed {
    /// Count one job that returned a transcript.
    pub fn record(&self, took: std::time::Duration, audio_ms: u64) {
        let ms = u64::try_from(took.as_millis()).unwrap_or(u64::MAX);
        self.segments_timed.fetch_add(1, Ordering::Relaxed);
        self.decode_whisper_ms_total
            .fetch_add(ms, Ordering::Relaxed);
        self.decode_whisper_ms_max.fetch_max(ms, Ordering::Relaxed);
        self.audio_ms_total.fetch_add(audio_ms, Ordering::Relaxed);
    }

    pub fn snapshot(&self) -> chronicle_ipc::TranscriptionSpeed {
        let total = self.decode_whisper_ms_total.load(Ordering::Relaxed);
        let audio = self.audio_ms_total.load(Ordering::Relaxed);
        chronicle_ipc::TranscriptionSpeed {
            segments_timed: self.segments_timed.load(Ordering::Relaxed),
            decode_whisper_ms_total: total,
            decode_whisper_ms_max: self.decode_whisper_ms_max.load(Ordering::Relaxed),
            audio_ms_total: audio,
            percent_of_audio: percent_of_audio(total, audio),
        }
    }
}

/// `work_ms` as a percentage of `audio_ms`, rounded up. `None` without audio.
fn percent_of_audio(work_ms: u64, audio_ms: u64) -> Option<u32> {
    (audio_ms > 0)
        .then(|| u32::try_from(work_ms.saturating_mul(100).div_ceil(audio_ms)).unwrap_or(u32::MAX))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn percent_of_audio_rounds_up_and_is_absent_without_audio() {
        assert_eq!(percent_of_audio(1_500, 30_000), Some(5));
        assert_eq!(percent_of_audio(1, 30_000), Some(1));
        assert_eq!(percent_of_audio(36_000, 30_000), Some(120));
        assert_eq!(percent_of_audio(0, 0), None);
        assert_eq!(percent_of_audio(5, 0), None);
        assert_eq!(percent_of_audio(u64::MAX, 1), Some(u32::MAX));
    }

    #[test]
    fn transcribe_speed_sums_and_keeps_the_longest() {
        let speed = TranscribeSpeed::default();
        assert_eq!(
            speed.snapshot(),
            chronicle_ipc::TranscriptionSpeed::default()
        );
        speed.record(Duration::from_millis(2_000), 30_000);
        speed.record(Duration::from_millis(1_000), 30_000);
        assert_eq!(
            speed.snapshot(),
            chronicle_ipc::TranscriptionSpeed {
                segments_timed: 2,
                decode_whisper_ms_total: 3_000,
                decode_whisper_ms_max: 2_000,
                audio_ms_total: 60_000,
                percent_of_audio: Some(5),
            }
        );
    }

    #[test]
    fn pipeline_counters_share_one_speed_record() {
        let counters = PipelineCounters::new();
        let held = Arc::clone(&counters.transcribe_speed);
        held.record(Duration::from_millis(10), 1_000);
        assert_eq!(counters.transcribe_speed.snapshot().segments_timed, 1);
    }
}
