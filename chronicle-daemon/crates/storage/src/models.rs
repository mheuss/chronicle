use std::path::{Path, PathBuf};

// --- Configuration ---

pub use chronicle_ipc::{APP_GROUP_ID, DataRootError, data_root};

/// Configuration for opening a [`Storage`](crate::Storage) instance.
#[derive(Debug)]
pub struct StorageConfig {
    /// Root directory for the database file and media subdirectories.
    pub base_dir: PathBuf,
    /// Number of SQLite connections in the r2d2 pool.
    pub pool_size: usize,
}

impl StorageConfig {
    /// Resolves `base_dir` with [`data_root`] from `HOME` and `CHRONICLE_DATA_DIR`.
    pub fn from_env() -> Result<Self, DataRootError> {
        // HOME instead of a `dirs` dependency: Chronicle is macOS-only. An unset
        // HOME reads as empty, which `data_root` rejects unless the override is set.
        let home = std::env::var_os("HOME").unwrap_or_default();
        let base_dir = data_root(
            Path::new(&home),
            std::env::var_os("CHRONICLE_DATA_DIR").as_deref(),
        )?;
        Ok(Self {
            base_dir,
            pool_size: 4,
        })
    }
}

// --- Screenshot types ---

/// Screenshot metadata provided at insert time.
#[derive(Debug)]
pub struct ScreenshotMetadata {
    /// Unix timestamp in milliseconds.
    pub timestamp: i64,
    /// Display identifier from macOS.
    pub display_id: String,
    /// Foreground application name, if known.
    pub app_name: Option<String>,
    /// Bundle identifier of the foreground app.
    pub app_bundle_id: Option<String>,
    /// Title of the frontmost window.
    pub window_title: Option<String>,
    /// The still's HEIF file, or the video file when `media_offset_ms` is set.
    pub image_path: String,
    /// OCR-extracted text from the screenshot.
    pub ocr_text: Option<String>,
    /// Perceptual hash for near-duplicate detection.
    pub phash: Option<Vec<u8>>,
    /// Display resolution as a string, e.g. "2560x1440".
    pub resolution: Option<String>,
    /// The picture's place in its video, in ms. `None` for a still row.
    pub media_offset_ms: Option<i64>,
    /// A temporary HEIF still that OCR reads instead of `image_path`. `None`
    /// for a still row.
    pub ocr_still_path: Option<String>,
    /// True for a row that gets no OCR on purpose. Its insert also sets the
    /// OCR completion time, so no OCR query or count sees it as waiting.
    pub ocr_skipped: bool,
}

/// A screenshot record as stored in the database.
#[derive(Debug)]
pub struct Screenshot {
    /// Database row ID.
    pub id: i64,
    /// Unix timestamp in milliseconds.
    pub timestamp: i64,
    /// Display identifier from macOS.
    pub display_id: String,
    /// Foreground application name, if known.
    pub app_name: Option<String>,
    /// Bundle identifier of the foreground app.
    pub app_bundle_id: Option<String>,
    /// Title of the frontmost window.
    pub window_title: Option<String>,
    /// The still's HEIF file, or the video file of a video row.
    pub image_path: String,
    /// OCR-extracted text from the screenshot.
    pub ocr_text: Option<String>,
    /// Perceptual hash for near-duplicate detection.
    pub phash: Option<Vec<u8>>,
    /// Display resolution as a string, e.g. "2560x1440".
    pub resolution: Option<String>,
    /// Unix timestamp when the row was created.
    pub created_at: i64,
}

// --- Audio types ---

/// Audio segment metadata provided at insert time.
#[derive(Debug)]
pub struct AudioSegmentMetadata {
    /// Unix timestamp in milliseconds for the segment start.
    pub start_timestamp: i64,
    /// Unix timestamp in milliseconds for the segment end.
    pub end_timestamp: i64,
    /// Audio source identifier (e.g. "mic", "system").
    pub source: String,
    /// Path to the Opus audio file on disk.
    pub audio_path: String,
    /// Whisper-generated transcript text.
    pub transcript: Option<String>,
    /// Whisper model used for transcription.
    pub whisper_model: Option<String>,
    /// Detected language of the audio.
    pub language: Option<String>,
}

/// An audio segment record as stored in the database.
#[derive(Debug)]
pub struct AudioSegment {
    /// Database row ID.
    pub id: i64,
    /// Unix timestamp in milliseconds for the segment start.
    pub start_timestamp: i64,
    /// Unix timestamp in milliseconds for the segment end.
    pub end_timestamp: i64,
    /// Audio source identifier (e.g. "mic", "system").
    pub source: String,
    /// Path to the Opus audio file on disk.
    pub audio_path: String,
    /// Whisper-generated transcript text.
    pub transcript: Option<String>,
    /// Whisper model used for transcription.
    pub whisper_model: Option<String>,
    /// Detected language of the audio.
    pub language: Option<String>,
    /// Unix timestamp when the row was created.
    pub created_at: i64,
}

/// An audio row the pipeline still owes a transcription attempt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingTranscription {
    /// Database row ID.
    pub id: i64,
    /// Path to the Opus audio file on disk.
    pub audio_path: PathBuf,
}

/// The audio still owed a transcription attempt, by the rule
/// `pending_transcriptions` uses.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PendingAudio {
    pub segments: u64,
    /// Their total length in ms. A row that ends before it starts counts as 0.
    pub audio_ms: u64,
}

/// A screenshot row that still needs OCR.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingOcr {
    /// Database row ID.
    pub id: i64,
    /// The file OCR reads: the row's temporary still, or its image when it has
    /// none. Exactly as stored.
    pub ocr_path: PathBuf,
}

/// What a write of an OCR result or a give-up changed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OcrWrite {
    /// The row is gone, reads another file, or keeps the result it has.
    Unchanged,
    /// The row changed. `cleared_still` is the temporary still the write took
    /// off it, for the caller to delete once the write has committed.
    Changed { cleared_still: Option<PathBuf> },
}

impl OcrWrite {
    pub fn changed(&self) -> bool {
        matches!(self, Self::Changed { .. })
    }

    pub fn into_cleared_still(self) -> Option<PathBuf> {
        match self {
            Self::Unchanged => None,
            Self::Changed { cleared_still } => cleared_still,
        }
    }
}

/// What one failed OCR attempt changed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FailedOcr {
    /// The row is gone, reads another file, or already has a result.
    Unchanged,
    /// The attempt was counted, and the row still waits for OCR.
    Counted,
    /// The count reached [`MAX_OCR_ATTEMPTS`](crate::MAX_OCR_ATTEMPTS), so the
    /// row is given up. `cleared_still` is the temporary still the write took
    /// off it, for the caller to delete once the write has committed.
    GaveUp { cleared_still: Option<PathBuf> },
}

impl FailedOcr {
    pub fn changed(&self) -> bool {
        !matches!(self, Self::Unchanged)
    }

    pub fn into_cleared_still(self) -> Option<PathBuf> {
        match self {
            Self::GaveUp { cleared_still } => cleared_still,
            Self::Unchanged | Self::Counted => None,
        }
    }
}

// --- Search types ---

pub use chronicle_ipc::SearchFilter;

/// The backing record for a search hit.
#[derive(Debug)]
pub enum SearchSource {
    /// Hit came from a screenshot's OCR text.
    Screen(Screenshot),
    /// Hit came from an audio segment's transcript.
    Audio(AudioSegment),
}

/// A single full-text search result with its ranking score.
#[derive(Debug)]
pub struct SearchResult {
    /// The screenshot or audio segment that matched.
    pub source: SearchSource,
    /// Matched text excerpt from the FTS index.
    pub snippet: String,
    /// FTS5 score for the query that found this hit (lower is better). Results
    /// are not sorted by it.
    pub rank: f64,
    /// Whether the typed words are side by side in this hit. `None` when the
    /// list has no sections.
    pub words_together: Option<bool>,
}

// --- Operational types ---

/// What [`Storage::set_retention`](crate::Storage::set_retention) did with a
/// valid period.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RetentionChange {
    Stored(chronicle_ipc::Retention),
    /// The period is shorter than the stored one and was not confirmed.
    /// Nothing was stored.
    NeedsConfirmation {
        /// The setting that is still in place.
        stored: chronicle_ipc::Retention,
        /// Screenshots older than `cutoff_ms`.
        screenshots: u64,
        /// Audio segments that started before `cutoff_ms`.
        audio_segments: u64,
        /// Unix millis. Under the new period, cleanup would delete everything
        /// before this.
        cutoff_ms: i64,
    },
}

/// How a cleanup run ended.
///
/// `Completed` is the `Default`, and that attribute is load-bearing. Two paths
/// build their stats with `..CleanupStats::default()` and never assign
/// `outcome`: `Storage::sweep_orphans`, and — the one that matters —
/// `retention::run_cleanup_interruptible`'s success path. Move `#[default]` to
/// `Disabled` and every ordinary cleanup run reports `Disabled`, so the
/// scheduled task stops writing checkpoints and each restart re-runs cleanup
/// immediately instead of honouring the period.
/// `an_ordinary_run_reports_completed` in `retention.rs` pins this end to end.
///
/// The scheduled cleanup task (`chronicle-daemon/src/retention_task.rs`) reads
/// this and persists a checkpoint only on `Completed`. A `Disabled` run
/// examined nothing, and a `StopObserved` run may have stopped before
/// exhausting its work; a checkpoint from either would delay the next real
/// cleanup by up to a period. That is the reason this enum exists rather than a bare
/// success/failure.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum CleanupOutcome {
    /// Ran until each table gave a short or empty batch, or until the setting
    /// became "keep forever" or invalid. Rows past a period that was shortened
    /// during the run wait for the next one.
    #[default]
    Completed,
    /// `retention_days` was zero or less, so nothing was examined. Through the
    /// public boundary only zero reaches here; a negative is refused earlier as
    /// [`CleanupOutcome::ConfigInvalid`].
    Disabled,
    /// The stored `retention_days` was refused by `Retention::classify` — not a
    /// number, negative, or above `MAX_RETENTION_DAYS`.
    ///
    /// Nothing was examined and nothing was deleted, and like the other
    /// non-`Completed` variants it records no checkpoint, so the next run
    /// retries.
    ConfigInvalid,
    /// A stop predicate ended the run at a batch boundary. The checkpoint is a
    /// schedule timestamp, not a resume position — every run re-selects from
    /// the oldest expired row.
    ///
    /// Does not guarantee expired rows remain — a stop can land before a
    /// table's first `SELECT`, or after a final batch that emptied it. The
    /// over-report costs one redundant cleanup on the next run.
    StopObserved,
}

/// Summary of what a cleanup or orphan-sweep operation removed.
#[derive(Debug, Default)]
pub struct CleanupStats {
    /// Number of screenshot records deleted.
    pub screenshots_deleted: usize,
    /// Number of audio segment records deleted.
    pub audio_segments_deleted: usize,
    /// Number of capture spans deleted.
    pub capture_spans_deleted: usize,
    /// Total bytes freed from disk.
    pub bytes_freed: u64,
    /// Expired files that could not be deleted. Their rows are deleted anyway.
    pub files_not_deleted: usize,
    /// The present the run trusted, or `None` when it did not reach the clock
    /// check.
    pub trusted_now_ms: Option<i64>,
    /// How the run ended.
    pub outcome: CleanupOutcome,
}

/// Aggregate statistics about the storage database and media files.
#[derive(Debug)]
pub struct StorageStatus {
    /// Size of the SQLite database file (including WAL and SHM).
    pub db_size_bytes: u64,
    /// Total number of screenshot records.
    pub screenshot_count: u64,
    /// Total number of audio segment records.
    pub audio_segment_count: u64,
    /// Combined size of the database and all media files.
    pub total_disk_usage_bytes: u64,
    /// Timestamp of the oldest record, or `None` if the database is empty.
    pub oldest_entry: Option<i64>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cleanup_stats_default_is_zero() {
        let stats = CleanupStats::default();
        assert_eq!(stats.screenshots_deleted, 0);
        assert_eq!(stats.audio_segments_deleted, 0);
        assert_eq!(stats.capture_spans_deleted, 0);
        assert_eq!(stats.bytes_freed, 0);
        assert_eq!(stats.files_not_deleted, 0);
    }
}
