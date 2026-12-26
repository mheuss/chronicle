//! Segment accumulator — buffers PCM samples and triggers encoding at segment boundaries.

use std::path::Path;
use std::sync::mpsc;

use crate::encoder::OggOpusEncoder;
use crate::{AudioSource, CompletedSegment, Result, segment_path};

/// A forward wall-clock jump larger than this between consecutive pushes means
/// capture was interrupted (sleep, display nap, restart). Comfortably above
/// normal inter-buffer jitter (tens of ms), below the shortest sleep we care
/// about. Backward jumps (clock skew, NTP correction) are ignored — the current
/// segment continues, which preserves audio rather than discarding it.
const GAP_THRESHOLD_MS: i64 = 2000;

/// Buffers incoming PCM samples for a single audio source and encodes them
/// to Opus/Ogg files when a segment boundary is reached.
pub struct SegmentAccumulator {
    source: AudioSource,
    buffer: Vec<f32>,
    samples_per_segment: usize,
    sample_rate: u32,
    encoder: OggOpusEncoder,
    output_dir: Box<Path>,
    segment_start_ms: Option<i64>,
    sender: mpsc::Sender<CompletedSegment>,
    /// The closed-channel line was logged. A closed channel never reopens.
    orphan_logged: bool,
}

impl SegmentAccumulator {
    /// Create a new accumulator for the given source.
    ///
    /// `segment_duration_secs` controls how many seconds of audio accumulate
    /// before a segment is flushed to disk and sent over the channel.
    pub fn new(
        source: AudioSource,
        sample_rate: u32,
        segment_duration_secs: u32,
        bitrate: u32,
        application: opus::Application,
        output_dir: &Path,
        sender: mpsc::Sender<CompletedSegment>,
    ) -> Self {
        let samples_per_segment = sample_rate as usize * segment_duration_secs as usize;
        let encoder = OggOpusEncoder::new(1, bitrate, application);
        Self {
            source,
            buffer: Vec::new(),
            samples_per_segment,
            sample_rate,
            encoder,
            output_dir: output_dir.into(),
            segment_start_ms: None,
            sender,
            orphan_logged: false,
        }
    }

    /// Push new PCM samples into the buffer.
    ///
    /// `timestamp_ms` is the wall-clock timestamp of the first sample in this
    /// push. On the first push of a segment it becomes the segment start time.
    ///
    /// When enough samples have accumulated, the segment is encoded and sent.
    /// If a single push contains more than one segment worth of data, multiple
    /// segments are flushed. Returns how many segments it encoded.
    pub fn push(&mut self, samples: &[f32], timestamp_ms: i64) -> Result<usize> {
        let mut sent = 0;
        // Sleep-gap detection: a forward wall-clock jump past the threshold
        // means capture was interrupted. Close the current partial and start
        // fresh so no segment spans the gap.
        if let Some(start) = self.segment_start_ms {
            let buffered_ms = self.samples_to_ms(self.buffer.len());
            let expected_ms = start + buffered_ms;
            if timestamp_ms > expected_ms + GAP_THRESHOLD_MS {
                // flush() resets segment_start_ms in both branches (empty or
                // not), so the block below starts the post-gap segment fresh.
                sent += self.flush()?;
            }
        }

        if self.segment_start_ms.is_none() {
            self.segment_start_ms = Some(timestamp_ms);
        }

        self.buffer.extend_from_slice(samples);

        while self.buffer.len() >= self.samples_per_segment {
            let segment_samples: Vec<f32> = self.buffer.drain(..self.samples_per_segment).collect();
            self.flush_segment(&segment_samples)?;
            sent += 1;
            // Next segment starts right after the previous one ended.
            let duration_ms = self.samples_to_ms(self.samples_per_segment);
            self.segment_start_ms = Some(self.segment_start_ms.unwrap() + duration_ms);
        }

        Ok(sent)
    }

    /// Flush remaining buffered samples as a partial segment.
    ///
    /// Call this when audio capture stops. Emits nothing when the buffer is
    /// empty, but ALWAYS resets the segment start: a stale start surviving a
    /// stop-flush would stamp the next segment with a time earlier than its
    /// first sample (a sub-threshold pause/resume right after a segment
    /// boundary is the concrete case — gap detection can't catch it).
    /// Returns how many segments it encoded: 0 or 1.
    pub fn flush(&mut self) -> Result<usize> {
        if self.buffer.is_empty() {
            self.segment_start_ms = None;
            return Ok(0);
        }

        let samples = std::mem::take(&mut self.buffer);
        self.flush_segment(&samples)?;
        self.segment_start_ms = None;
        Ok(1)
    }

    /// Convert a sample count into a millisecond duration at the accumulator's
    /// sample rate. Single source of truth for buffer-length → wall-clock math.
    fn samples_to_ms(&self, n: usize) -> i64 {
        (n as f64 / self.sample_rate as f64 * 1000.0) as i64
    }

    /// Encode samples to a file and send a CompletedSegment over the channel.
    fn flush_segment(&mut self, samples: &[f32]) -> Result<()> {
        let start_ms = self.segment_start_ms.unwrap_or(0);
        let duration_ms = self.samples_to_ms(samples.len());
        let end_ms = start_ms + duration_ms;

        let path = segment_path(&self.output_dir, start_ms, self.source);
        self.encoder.encode_to_file(samples, &path)?;

        let segment = CompletedSegment {
            source: self.source,
            path: path.clone(),
            start_timestamp: start_ms,
            end_timestamp: end_ms,
        };

        // Best-effort send. Log once if the receiver dropped — the file is now orphaned.
        if self.sender.send(segment).is_err() {
            note_orphan(&mut self.orphan_logged, self.source);
        }

        Ok(())
    }
}

/// Logs that the segment channel closed, once per accumulator. A closed
/// channel never takes a send again, so there is no recovery to log. Returns
/// whether it logged.
fn note_orphan(logged: &mut bool, source: AudioSource) -> bool {
    let first = !std::mem::replace(logged, true);
    if first {
        log::warn!(
            "segment channel closed; {} segment files stay in staging, and later ones aren't logged",
            source.as_str()
        );
    }
    first
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;

    const SAMPLE_RATE: u32 = 48_000;
    const SEGMENT_SECS: u32 = 1;
    const BITRATE: u32 = 64_000;
    const SAMPLES_PER_SEGMENT: usize = SAMPLE_RATE as usize * SEGMENT_SECS as usize;

    fn make_accumulator(dir: &Path, sender: mpsc::Sender<CompletedSegment>) -> SegmentAccumulator {
        SegmentAccumulator::new(
            AudioSource::Microphone,
            SAMPLE_RATE,
            SEGMENT_SECS,
            BITRATE,
            opus::Application::Voip,
            dir,
            sender,
        )
    }

    #[test]
    fn a_closed_channel_is_logged_once() {
        let mut logged = false;
        assert!(note_orphan(&mut logged, AudioSource::Microphone));
        assert!(!note_orphan(&mut logged, AudioSource::Microphone));
    }

    #[test]
    fn push_and_flush_return_the_segments_they_encoded() {
        let dir = tempfile::tempdir().unwrap();
        let (tx, _rx) = mpsc::channel();
        let mut acc = make_accumulator(dir.path(), tx);
        let t = 1_700_000_000_000_i64;
        assert_eq!(acc.push(&make_silence(100), t).unwrap(), 0);
        assert_eq!(acc.push(&make_silence(SAMPLES_PER_SEGMENT), t).unwrap(), 1);
        assert_eq!(acc.push(&make_silence(100), t + 1_000).unwrap(), 0);
        assert_eq!(acc.flush().unwrap(), 1);
        assert_eq!(acc.flush().unwrap(), 0);
    }

    #[test]
    fn a_push_after_a_gap_counts_the_flushed_partial() {
        let dir = tempfile::tempdir().unwrap();
        let (tx, _rx) = mpsc::channel();
        let mut acc = make_accumulator(dir.path(), tx);
        let t = 1_700_000_000_000_i64;
        assert_eq!(acc.push(&make_silence(100), t).unwrap(), 0);
        assert_eq!(
            acc.push(&make_silence(100), t + 60_000).unwrap(),
            1,
            "the partial before the gap"
        );
    }

    fn make_silence(num_samples: usize) -> Vec<f32> {
        vec![0.0_f32; num_samples]
    }

    #[test]
    fn accumulator_flushes_at_boundary() {
        let dir = tempfile::tempdir().unwrap();
        let (tx, rx) = mpsc::channel();
        let mut acc = make_accumulator(dir.path(), tx);

        let timestamp_ms = 1_700_000_000_000_i64;
        let samples = make_silence(SAMPLES_PER_SEGMENT); // exactly 1 second

        acc.push(&samples, timestamp_ms).unwrap();

        let segment = rx.try_recv().expect("should have received one segment");
        assert_eq!(segment.source, AudioSource::Microphone);
        assert_eq!(segment.start_timestamp, timestamp_ms);
        let expected_end = timestamp_ms + 1000; // 1 second = 1000ms
        assert_eq!(segment.end_timestamp, expected_end);
        assert!(segment.path.exists(), "encoded file should exist on disk");

        // No more segments.
        assert!(rx.try_recv().is_err(), "should have no more segments");
    }

    #[test]
    fn accumulator_partial_flush_on_stop() {
        let dir = tempfile::tempdir().unwrap();
        let (tx, rx) = mpsc::channel();
        let mut acc = make_accumulator(dir.path(), tx);

        let timestamp_ms = 1_700_000_000_000_i64;
        let samples = make_silence(SAMPLES_PER_SEGMENT / 2); // 0.5 seconds

        acc.push(&samples, timestamp_ms).unwrap();

        // No segment yet — we're below the boundary.
        assert!(
            rx.try_recv().is_err(),
            "should not produce a segment before boundary"
        );

        // Flush remaining on stop.
        acc.flush().unwrap();

        let segment = rx
            .try_recv()
            .expect("flush should produce a partial segment");
        assert_eq!(segment.source, AudioSource::Microphone);
        assert_eq!(segment.start_timestamp, timestamp_ms);
        let expected_end = timestamp_ms + 500; // 0.5 seconds = 500ms
        assert_eq!(segment.end_timestamp, expected_end);
        assert!(segment.path.exists(), "encoded file should exist on disk");
    }

    #[test]
    fn gap_in_timestamps_starts_a_new_segment() {
        let dir = tempfile::tempdir().unwrap();
        let (tx, rx) = mpsc::channel();
        let mut acc = make_accumulator(dir.path(), tx);

        let t = 1_700_000_000_000_i64;
        let half_segment = make_silence(SAMPLES_PER_SEGMENT / 2); // 0.5 s

        // First push at T.
        acc.push(&half_segment, t).unwrap();

        // Second push 10 s later — a forward jump far beyond the threshold.
        acc.push(&half_segment, t + 10_000).unwrap();

        // Flush whatever remains in the post-gap segment.
        acc.flush().unwrap();

        let seg1 = rx.try_recv().expect("first segment should be auto-flushed");
        assert_eq!(seg1.start_timestamp, t);
        assert_eq!(seg1.end_timestamp, t + 500);

        let seg2 = rx
            .try_recv()
            .expect("second segment should be flushed after gap");
        assert_eq!(seg2.start_timestamp, t + 10_000);

        assert!(
            rx.try_recv().is_err(),
            "no further segments expected after the gap"
        );
    }

    #[test]
    fn small_timestamp_advance_does_not_split() {
        let dir = tempfile::tempdir().unwrap();
        let (tx, rx) = mpsc::channel();
        let mut acc = make_accumulator(dir.path(), tx);

        let t = 1_700_000_000_000_i64;
        let half_segment = make_silence(SAMPLES_PER_SEGMENT / 2); // 0.5 s
        let quarter_segment = make_silence(SAMPLES_PER_SEGMENT / 4); // 0.25 s

        // First push at T.
        acc.push(&half_segment, t).unwrap();

        // Second push 1 s later — below the 2 s gap threshold.
        acc.push(&quarter_segment, t + 1_000).unwrap();

        // Flush should produce a single partial segment that started at T.
        acc.flush().unwrap();

        let seg = rx
            .try_recv()
            .expect("flush should produce one merged partial segment");
        assert_eq!(seg.start_timestamp, t);

        assert!(
            rx.try_recv().is_err(),
            "small advance must not split into two segments"
        );
    }

    #[test]
    fn gapped_segment_end_timestamp_reflects_buffered_duration() {
        let dir = tempfile::tempdir().unwrap();
        let (tx, rx) = mpsc::channel();
        let mut acc = make_accumulator(dir.path(), tx);

        let t = 1_700_000_000_000_i64;
        let half_segment = make_silence(SAMPLES_PER_SEGMENT / 2); // 0.5 s

        // First push at T.
        acc.push(&half_segment, t).unwrap();

        // 60 s jump — must auto-flush the first partial.
        acc.push(&half_segment, t + 60_000).unwrap();

        let seg1 = rx
            .try_recv()
            .expect("first partial should be auto-flushed on gap");
        assert_eq!(seg1.start_timestamp, t);
        // End timestamp must come from the buffered duration (0.5 s), not
        // anything derived from the post-gap push timestamp.
        assert_eq!(seg1.end_timestamp, t + 500);
    }

    #[test]
    fn explicit_flush_on_empty_buffer_clears_segment_start() {
        let dir = tempfile::tempdir().unwrap();
        let (tx, rx) = mpsc::channel();
        let mut acc = make_accumulator(dir.path(), tx);

        let t = 1_700_000_000_000_i64;

        // Exactly one full segment: the boundary auto-flush empties the buffer
        // but leaves segment_start_ms pointing at T+1000.
        acc.push(&make_silence(SAMPLES_PER_SEGMENT), t).unwrap();
        let seg1 = rx.try_recv().expect("boundary segment");
        assert_eq!(seg1.end_timestamp, t + 1000);

        // Explicit stop-flush on the now-empty buffer — no segment, but the
        // stale start must not survive.
        acc.flush().unwrap();
        assert!(rx.try_recv().is_err(), "empty flush must emit nothing");

        // Resume 1.5 s after the boundary — inside the 2 s gap threshold, so
        // gap detection cannot save us. Without the flush-side reset this
        // segment would inherit start T+1000, predating its first sample.
        acc.push(&make_silence(SAMPLES_PER_SEGMENT / 4), t + 2_500)
            .unwrap();
        acc.flush().unwrap();

        let seg2 = rx.try_recv().expect("post-resume partial");
        assert_eq!(
            seg2.start_timestamp,
            t + 2_500,
            "segment start must match its first sample, not a stale pre-flush start"
        );
        // A stale start would also skew the end timestamp and the on-disk
        // filename (segment_path derives from start_ms) — pin the full shape.
        assert_eq!(seg2.end_timestamp, t + 2_750, "0.25 s after the true start");
        assert!(rx.try_recv().is_err(), "no further segments expected");
    }

    #[test]
    fn accumulator_handles_multiple_segments() {
        let dir = tempfile::tempdir().unwrap();
        let (tx, rx) = mpsc::channel();
        let mut acc = make_accumulator(dir.path(), tx);

        let timestamp_ms = 1_700_000_000_000_i64;
        // 2.5 seconds = 2 full segments + 0.5 partial
        let samples = make_silence(SAMPLES_PER_SEGMENT * 2 + SAMPLES_PER_SEGMENT / 2);

        acc.push(&samples, timestamp_ms).unwrap();

        // Should have produced 2 full segments.
        let seg1 = rx.try_recv().expect("should have first segment");
        assert_eq!(seg1.start_timestamp, timestamp_ms);
        assert_eq!(seg1.end_timestamp, timestamp_ms + 1000);
        assert!(seg1.path.exists());

        let seg2 = rx.try_recv().expect("should have second segment");
        assert_eq!(seg2.start_timestamp, timestamp_ms + 1000);
        assert_eq!(seg2.end_timestamp, timestamp_ms + 2000);
        assert!(seg2.path.exists());

        // No third segment yet.
        assert!(rx.try_recv().is_err(), "no third segment before flush");

        // Flush remaining 0.5s.
        acc.flush().unwrap();

        let seg3 = rx
            .try_recv()
            .expect("flush should produce third partial segment");
        assert_eq!(seg3.start_timestamp, timestamp_ms + 2000);
        assert_eq!(seg3.end_timestamp, timestamp_ms + 2500);
        assert!(seg3.path.exists());
    }
}
