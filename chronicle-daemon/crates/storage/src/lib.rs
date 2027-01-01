//! Storage engine for Chronicle.
//!
//! SQLite database with FTS5 full-text search indexes for OCR text and
//! audio transcripts. Manages on-disk media files (screenshots, audio).

#![allow(
    clippy::disallowed_macros,
    reason = "the guard covers the daemon only; a library crate limits its own per-item lines (ADR-029)"
)]

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use r2d2::Pool;
use r2d2_sqlite::SqliteConnectionManager;

use crate::media::{MediaManager, MediaTotal, StaleOnDrop};

pub(crate) mod assist_reader;
pub mod assistants;
pub(crate) mod audio;
pub(crate) mod capture_spans;
/// Error types for storage operations.
pub mod error;
pub(crate) mod files;
pub mod line_repeats;
pub mod media;
/// Data models, configuration, and query types.
pub mod models;
pub(crate) mod playback_cache;
pub mod playback_timeline;
pub(crate) mod read_text;
pub(crate) mod retention;
pub(crate) mod schema;
pub(crate) mod screen_rows;
pub mod screen_timeline;
pub(crate) mod screenshots;
pub(crate) mod search;
pub mod trusted_clock;

pub use assist_reader::{
    AssistError, AssistItem, AssistOutput, AssistReader, AssistScope, AssistSearch, AssistSource,
    AssistText, NotReady, Rest,
};
pub use assistants::{
    AssistPruneStats, AssistantRow, CommitOutcome, NewReadLogEntry, ReadLogEntry,
};
pub use audio::MAX_TRANSCRIBE_ATTEMPTS;
pub use capture_spans::SpanWrite;
pub use error::{Result, StorageError};
pub use models::{
    APP_GROUP_ID, AudioSegment, AudioSegmentMetadata, CleanupOutcome, CleanupStats, DataRootError,
    FailedOcr, OcrWrite, PendingAudio, PendingOcr, PendingTranscription, RetentionChange,
    Screenshot, ScreenshotMetadata, SearchFilter, SearchResult, SearchSource, StorageConfig,
    StorageStatus, data_root,
};
pub use playback_cache::{PreparedPlayback, PreparedRange, RangeFile};
/// Largest accepted `retention_days`. Exposed so a caller can validate or
/// render the limit without hardcoding the number or scraping an error string —
/// `set_config` rejects anything above it.
///
/// In-crate code keeps spelling this `retention::MAX_RETENTION_DAYS`, which is
/// the more precise path and says where the bound is enforced. This re-export
/// exists for callers outside the crate, which cannot see that module.
pub use retention::MAX_RETENTION_DAYS;
pub use screen_rows::{DisplayTimeline, Frame, Frames, ScreenTimeline};
pub use screenshots::MAX_OCR_ATTEMPTS;
pub use trusted_clock::{ClockReading, ReadClock};

/// A predicate that cleanup and the orphan sweep call to ask whether to stop.
///
/// `Arc<dyn Fn>` rather than a borrow because the value crosses the
/// `spawn_blocking` boundary and needs `'static + Send + Sync`.
pub type StopSignal = Arc<dyn Fn() -> bool + Send + Sync>;

/// Config key holding the size of the media folders at the last walk, in bytes.
const MEDIA_BYTES_KEY: &str = "media_bytes";

/// SQLite-backed storage engine for screenshots, audio, and full-text search.
pub struct Storage {
    /// Before the pool, so that it closes first. SQLite clears the write log
    /// only when the last connection to close can write.
    assist: AssistReader,
    pub(crate) pool: Pool<SqliteConnectionManager>,
    pub(crate) base_dir: PathBuf,
    media_mgr: MediaManager,
    media_total: Arc<MediaTotal>,
    playback: Arc<playback_cache::PlaybackCache>,
    /// Rows of `capture_spans` this process has open. A row a crash left open
    /// is not one of them.
    open_spans: Arc<Mutex<HashSet<i64>>>,
    /// A db, WAL or SHM metadata failure was logged, and no `status` call has
    /// read all three since.
    metadata_failure_logged: Arc<std::sync::atomic::AtomicBool>,
    /// The first usable startup seed's assessment, taken before capture.
    /// Cleanup and the orphan sweep measure from it when no usable state is saved.
    startup_clock: std::sync::OnceLock<trusted_clock::ClockState>,
}

/// The database file's size and its WAL and SHM sidecars' sizes, with the
/// first failed read and the file it names. A missing sidecar is normal.
fn db_file_sizes(
    db_path: &std::path::Path,
) -> (u64, u64, u64, Option<(&'static str, std::io::Error)>) {
    let mut failure: Option<(&'static str, std::io::Error)> = None;
    let db_size_bytes = match std::fs::metadata(db_path) {
        Ok(m) => m.len(),
        Err(e) => {
            failure.get_or_insert(("database", e));
            0
        }
    };
    let wal_size = match std::fs::metadata(db_path.with_extension("db-wal")) {
        Ok(m) => m.len(),
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
            failure.get_or_insert(("WAL", e));
            0
        }
        Err(_) => 0,
    };
    let shm_size = match std::fs::metadata(db_path.with_extension("db-shm")) {
        Ok(m) => m.len(),
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
            failure.get_or_insert(("SHM", e));
            0
        }
        Err(_) => 0,
    };
    (db_size_bytes, wal_size, shm_size, failure)
}

/// Logs a metadata failure unless one is logged already, and the recovery once
/// every read works. Returns whether it logged.
fn note_metadata(
    logged: &std::sync::atomic::AtomicBool,
    failure: Option<(&str, &std::io::Error)>,
) -> bool {
    use std::sync::atomic::Ordering;
    match failure {
        Some((file, e)) => {
            let first = !logged.swap(true, Ordering::Relaxed);
            if first {
                log::warn!(
                    "failed to read {file} file metadata: {e}; later failures aren't logged \
                     until every read works"
                );
            }
            first
        }
        None => {
            let was = logged.swap(false, Ordering::Relaxed);
            if was {
                log::info!("database, WAL and SHM metadata reads again");
            }
            was
        }
    }
}

impl Storage {
    /// Open or create a storage database at the configured path.
    ///
    /// Creates the base directory, builds the connection pool, and runs
    /// pending schema migrations.
    pub async fn open(config: StorageConfig) -> Result<Self> {
        let base_dir = config.base_dir.clone();
        let pool_size = u32::try_from(config.pool_size)
            .map_err(|_| StorageError::Other("pool_size too large".into()))?;

        let db_path = base_dir.join("chronicle.db");
        let manager = SqliteConnectionManager::file(&db_path);

        let pool = tokio::task::spawn_blocking(move || {
            std::fs::create_dir_all(&base_dir)?;

            // Harden base directory permissions.
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&base_dir, std::fs::Permissions::from_mode(0o700))?;

            // Establish WAL on a single connection so the pool's parallel init doesn't race on it.
            {
                let bootstrap = rusqlite::Connection::open(&db_path)?;
                schema::setup_connection(&bootstrap)?;
            }

            let pool = Pool::builder()
                .max_size(pool_size)
                .connection_customizer(Box::new(ConnectionCustomizer))
                .build(manager)?;

            let conn = pool.get()?;
            schema::migrate(&conn)?;

            // Harden DB file permissions.
            let db_file = base_dir.join("chronicle.db");
            if db_file.exists() {
                std::fs::set_permissions(&db_file, std::fs::Permissions::from_mode(0o600))?;
            }

            Ok::<_, StorageError>(pool)
        })
        .await??;

        let base_dir = config.base_dir;
        let media_mgr = MediaManager::new(base_dir.clone())?;
        let playback = Arc::new(playback_cache::PlaybackCache::new(media_mgr.clone()));
        let open_spans = Arc::default();
        let assist = AssistReader::new(base_dir.join("chronicle.db"), Arc::clone(&open_spans));
        Ok(Self {
            pool,
            base_dir,
            media_mgr,
            media_total: Arc::default(),
            playback,
            open_spans,
            assist,
            metadata_failure_logged: Arc::default(),
            startup_clock: std::sync::OnceLock::new(),
        })
    }

    /// The root directory for the database file and media subdirectories.
    pub fn base_dir(&self) -> &Path {
        &self.base_dir
    }

    /// The media file manager for this storage instance.
    pub fn media_manager(&self) -> &MediaManager {
        &self.media_mgr
    }

    // --- Screenshot operations ---

    /// Reserve a unique file path for a new screenshot image. The file exists,
    /// empty, until the caller writes over it.
    pub async fn allocate_screenshot_path(
        &self,
        timestamp: i64,
        display_id: &str,
    ) -> Result<PathBuf> {
        let media_mgr = self.media_mgr.clone();
        let display_id = display_id.to_string();
        tokio::task::spawn_blocking(move || {
            media_mgr.allocate_path("screenshots", timestamp, &display_id, "heif")
        })
        .await?
    }

    /// Insert a screenshot record and return the assigned row ID. A still row
    /// adds its file to the disk use, and a temporary still adds its own. A
    /// video counts through [`Storage::add_media_bytes`] instead.
    pub async fn insert_screenshot(&self, meta: ScreenshotMetadata) -> Result<i64> {
        let pool = self.pool.clone();
        let media_total = Arc::clone(&self.media_total);
        tokio::task::spawn_blocking(move || {
            let id = screenshots::insert(&*pool.get()?, &meta)?;
            if meta.media_offset_ms.is_none() {
                media_total.add_file(Path::new(&meta.image_path));
            }
            if let Some(still) = &meta.ocr_still_path {
                media_total.add_file(Path::new(still));
            }
            Ok(id)
        })
        .await?
    }

    /// Add `len` bytes that a video grew by to the disk use. Many rows name one
    /// video, so its rows add nothing. It has no production caller yet.
    pub fn add_media_bytes(&self, len: u64) {
        self.media_total.add(len);
    }

    /// Return screenshots within a time range, optionally filtered by display.
    pub async fn get_timeline(
        &self,
        start: i64,
        end: i64,
        display_id: Option<String>,
    ) -> Result<Vec<Screenshot>> {
        let pool = self.pool.clone();
        tokio::task::spawn_blocking(move || {
            let conn = pool.get()?;
            screenshots::get_timeline(&conn, start, end, display_id.as_deref())
        })
        .await?
    }

    /// Record that OCR finished for the row at `id` that reads `ocr_path`.
    /// Blank text means OCR found none. [`OcrWrite::Unchanged`] when the row is
    /// gone, reads another file, or already has a result that stays.
    pub async fn complete_ocr(&self, id: i64, ocr_path: &Path, text: String) -> Result<OcrWrite> {
        let pool = self.pool.clone();
        let ocr_path = ocr_path.to_path_buf();
        tokio::task::spawn_blocking(move || {
            let conn = pool.get()?;
            screenshots::complete_ocr(&conn, id, &ocr_path, &text)
        })
        .await?
    }

    /// Count one failed OCR attempt against the row at `id` that reads
    /// `ocr_path`. The last attempt gives the row up and clears its still.
    pub async fn record_failed_ocr(&self, id: i64, ocr_path: &Path) -> Result<FailedOcr> {
        let pool = self.pool.clone();
        let ocr_path = ocr_path.to_path_buf();
        tokio::task::spawn_blocking(move || {
            let conn = pool.get()?;
            screenshots::record_failed_ocr(&conn, id, &ocr_path)
        })
        .await?
    }

    /// Stop trying OCR on the row at `id` that reads `ocr_path`, and clear its
    /// still. [`OcrWrite::Unchanged`] when the row is gone, reads another file,
    /// or already has a result.
    pub async fn give_up_ocr(&self, id: i64, ocr_path: &Path) -> Result<OcrWrite> {
        let pool = self.pool.clone();
        let ocr_path = ocr_path.to_path_buf();
        tokio::task::spawn_blocking(move || {
            let conn = pool.get()?;
            screenshots::give_up_ocr(&conn, id, &ocr_path)
        })
        .await?
    }

    /// Up to `limit` rows that need OCR and have exactly `attempts` failed
    /// attempts, below `below_id`, newest id first. A row at
    /// [`MAX_OCR_ATTEMPTS`] is given up, so ask for fewer.
    pub async fn pending_ocr(
        &self,
        attempts: u32,
        below_id: i64,
        limit: u32,
    ) -> Result<Vec<PendingOcr>> {
        let pool = self.pool.clone();
        tokio::task::spawn_blocking(move || {
            let conn = pool.get()?;
            screenshots::pending_ocr(&conn, attempts, below_id, limit)
        })
        .await?
    }

    /// Whether `pending_ocr` would still return the row at `id` for `attempts`,
    /// with the same `ocr_path`.
    pub async fn needs_ocr(&self, id: i64, ocr_path: &Path, attempts: u32) -> Result<bool> {
        let pool = self.pool.clone();
        let ocr_path = ocr_path.to_path_buf();
        tokio::task::spawn_blocking(move || {
            let conn = pool.get()?;
            screenshots::needs_ocr(&conn, id, &ocr_path, attempts)
        })
        .await?
    }

    /// Delete the temporary still at `path` and subtract its size from the disk
    /// use. Keeps the file if any row names it as an image or a temporary still.
    /// Call it after the OCR write that cleared it has committed. Returns the
    /// bytes freed: 0 when a row names the file or it is gone.
    pub async fn delete_ocr_still(&self, path: &Path) -> Result<u64> {
        let pool = self.pool.clone();
        let media_mgr = self.media_mgr.clone();
        let media_total = Arc::clone(&self.media_total);
        let path = path.to_path_buf();
        tokio::task::spawn_blocking(move || {
            if screenshots::names_file(&*pool.get()?, &path)? {
                return Ok(0);
            }
            media_total.delete_counted(&media_mgr, &path)
        })
        .await?
    }

    // --- Screen timeline operations ---

    /// Store capture spans in one transaction and return their row ids, in
    /// order. A span with no reason counts as open until it gets one.
    pub async fn write_capture_spans(&self, spans: Vec<SpanWrite>) -> Result<Vec<i64>> {
        let pool = self.pool.clone();
        let open = Arc::clone(&self.open_spans);
        tokio::task::spawn_blocking(move || {
            let written = pool
                .get()
                .map_err(StorageError::from)
                .and_then(|conn| capture_spans::write(&conn, &spans));
            let mut open = open.lock().unwrap_or_else(|e| e.into_inner());
            match &written {
                Ok(ids) => capture_spans::note_open(&mut open, &spans, ids),
                Err(_) => capture_spans::note_failed(&mut open, &spans),
            }
            written
        })
        .await?
    }

    /// What was recorded on every display in `[from, to)` (ADR-027).
    /// `capture_interval_ms` is the time between two pictures today.
    pub async fn screen_timeline(
        &self,
        from: i64,
        to: i64,
        capture_interval_ms: i64,
    ) -> Result<ScreenTimeline> {
        self.read_screen(capture_interval_ms, move |conn, now| {
            screen_rows::timeline(conn, from, to, now)
        })
        .await
    }

    /// The pictures of one display in `[from, to)`. A step of 0 gives every one.
    /// A larger step gives one for each recorded stretch in each `step_ms` of the
    /// clock, if a picture stands there. The list stops at `MAX_FRAMES`, and
    /// `complete_to` says where.
    pub async fn screen_frames(
        &self,
        display_id: String,
        from: i64,
        to: i64,
        step_ms: i64,
        capture_interval_ms: i64,
    ) -> Result<Frames> {
        self.read_screen(capture_interval_ms, move |conn, now| {
            screen_rows::frames_in(conn, &display_id, from, to, step_ms, now)
        })
        .await
    }

    async fn read_screen<T: Send + 'static>(
        &self,
        capture_interval_ms: i64,
        read: impl FnOnce(&rusqlite::Connection, &screen_rows::Now<'_>) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        let pool = self.pool.clone();
        let open = Arc::clone(&self.open_spans);
        tokio::task::spawn_blocking(move || {
            let conn = pool.get()?;
            // A span that opens around this copy can look like one that a crash
            // left, for this one reply.
            let open = open.lock().unwrap_or_else(|e| e.into_inner()).clone();
            let now = screen_rows::Now {
                at: chrono::Utc::now().timestamp_millis(),
                capture_interval_ms,
                open: &open,
            };
            read(&conn, &now)
        })
        .await?
    }

    // --- Audio operations ---

    /// Reserve a unique file path for a new audio segment. The file exists,
    /// empty, until the caller writes over it.
    pub async fn allocate_audio_path(&self, timestamp: i64, source: &str) -> Result<PathBuf> {
        let media_mgr = self.media_mgr.clone();
        let source = source.to_string();
        tokio::task::spawn_blocking(move || {
            media_mgr.allocate_path("audio", timestamp, &source, "opus")
        })
        .await?
    }

    /// Insert an audio segment record and return the assigned row ID.
    ///
    /// Returns [`StorageError::TranscriptWithoutModel`] and writes nothing when
    /// `meta.transcript` is `Some` but `meta.whisper_model` is `None`. That row
    /// would read as both "has speech" and "needs transcription".
    pub async fn insert_audio_segment(&self, meta: AudioSegmentMetadata) -> Result<i64> {
        if meta.transcript.is_some() && meta.whisper_model.is_none() {
            return Err(StorageError::TranscriptWithoutModel);
        }
        let pool = self.pool.clone();
        let media_total = Arc::clone(&self.media_total);
        tokio::task::spawn_blocking(move || {
            let id = audio::insert(&*pool.get()?, &meta)?;
            media_total.add_file(Path::new(&meta.audio_path));
            Ok(id)
        })
        .await?
    }

    /// Fetch a single audio segment by row ID.
    pub async fn get_audio_segment(&self, id: i64) -> Result<AudioSegment> {
        let pool = self.pool.clone();
        tokio::task::spawn_blocking(move || {
            let conn = pool.get()?;
            audio::get(&conn, id)
        })
        .await?
    }

    /// Fetch one audio segment by row id. Returns `None` when the row does
    /// not exist. Lets callers map not-found without matching `rusqlite`
    /// errors.
    pub async fn get_audio_segment_opt(&self, id: i64) -> Result<Option<AudioSegment>> {
        let pool = self.pool.clone();
        tokio::task::spawn_blocking(move || {
            let conn = pool.get()?;
            match audio::get(&conn, id) {
                Ok(s) => Ok(Some(s)),
                Err(StorageError::Database(rusqlite::Error::QueryReturnedNoRows)) => Ok(None),
                Err(e) => Err(e),
            }
        })
        .await?
    }

    /// Attach transcript + model variant + detected language in one update.
    /// Reuses the `audio_fts` reindex trigger that fires on any audio_segments
    /// update, so writing the transcript indexes it for search.
    ///
    /// `transcript: None` records that transcription ran and found no speech.
    /// That is a different state from an untranscribed row, which has no
    /// `whisper_model` — see CHR-38. Passing `None` also clears any previous
    /// transcript from `audio_fts` via the same trigger.
    ///
    /// Transcript text is trimmed, and an all-whitespace `Some` normalizes to
    /// `None`, so the row-state contract cannot be broken from here:
    /// `Some("")` would otherwise persist a blank shape that is neither NULL
    /// nor speech and that nothing queries for. Callers need not trim first —
    /// padding is stripped rather than stored, so a sloppy `Some("  hi  ")`
    /// cannot land a padded row in `audio_fts` either (BR-4).
    ///
    /// **`language` is cleared with it.** A `transcript NULL` row that still
    /// carries a language is precisely the shape migration 003 exists to remove:
    /// whisper reports a detection even for silence, derived from noise, and
    /// `search.rs` hands that column back to callers. `pipeline::transcribe_loop`
    /// already pairs them; this makes the pairing hold for every caller of *this
    /// function*.
    ///
    /// It is **not** a storage-wide invariant, and do not read it as one.
    /// [`Storage::insert_audio_segment`] takes `transcript` and `language` as
    /// independent fields of [`AudioSegmentMetadata`]. It refuses text without
    /// a model, but it does not pair `language` with `transcript`, so that path
    /// can still create the shape this one prevents. No caller does today —
    /// every production insert passes both as `None` — but an insert path that
    /// starts recording transcripts would need the pairing applied there too.
    ///
    /// # Backfill guidance
    ///
    /// Routine work selects with [`Storage::pending_transcriptions`]:
    /// `whisper_model IS NULL AND transcript IS NULL`, under an attempt cap.
    /// `transcript IS NULL` alone is the wrong predicate — it re-queues every
    /// silent segment forever. But note what the routine predicate costs: before
    /// CHR-38 a segment that produced no text stayed NULL and was retried on the
    /// next pass, so an engine-side regression healed itself. Now such a row is
    /// stamped with `whisper_model` and routine backfill will never revisit it.
    /// That is not hypothetical — `set_detect_language(true)` once returned empty
    /// text for every segment of real speech — it is detect-only, and transcribing
    /// needs `set_language(None)` (CHR-74).
    ///
    /// Recovering from that class of bug needs something wider than the routine
    /// predicate — but not necessarily a destructive one. `transcript IS NULL AND
    /// whisper_model IS NOT NULL` selects exactly the affected rows read-only, at
    /// the cost of re-transcribing genuinely silent segments; re-NULLing
    /// `whisper_model` first is the alternative, and it mutates. Reach for the
    /// widened `SELECT` before the `UPDATE`.
    ///
    /// Separately, because `whisper_model` records the *variant*, the column
    /// makes a variant-targeted re-run expressible without mutating anything
    /// first (`whisper_model != 'large-v3'`). That is a property of the column,
    /// not of the `whisper_model IS NULL` predicate, which by construction skips
    /// every already-stamped row.
    ///
    /// Rows that hit the attempt cap during an engine outage are recovered by
    /// resetting the counter:
    /// `UPDATE audio_segments SET transcribe_attempts = 0 WHERE whisper_model IS NULL`.
    pub async fn update_transcript_full(
        &self,
        id: i64,
        audio_path: &Path,
        transcript: Option<String>,
        whisper_model: String,
        language: Option<String>,
    ) -> Result<()> {
        // Collapse the blank shape at the boundary — see the note above. Trim
        // rather than merely test, and clear `language` alongside, so no caller
        // can write a row shape the migration would have to clean up later.
        let (transcript, language) = match transcript
            .map(|t| t.trim().to_string())
            .filter(|t| !t.is_empty())
        {
            text @ Some(_) => (text, language),
            None => (None, None),
        };
        let audio_path = audio_path.to_path_buf();
        let pool = self.pool.clone();
        tokio::task::spawn_blocking(move || {
            let conn = pool.get()?;
            audio::update_transcript_full(
                &conn,
                id,
                &audio_path,
                transcript.as_deref(),
                &whisper_model,
                language.as_deref(),
            )
        })
        .await?
    }

    /// Count one transcription attempt against the row at `id`
    /// holding `audio_path`. A row that no longer exists, or now holds a
    /// different recording, is not an error and is left alone.
    pub async fn record_transcription_attempt(&self, id: i64, audio_path: &Path) -> Result<()> {
        let pool = self.pool.clone();
        let audio_path = audio_path.to_path_buf();
        tokio::task::spawn_blocking(move || {
            let conn = pool.get()?;
            audio::record_transcription_attempt(&conn, id, &audio_path)
        })
        .await?
    }

    /// Up to `limit` rows still owed a transcription attempt, in id order,
    /// after `after_id`. A row is pending while `whisper_model` and
    /// `transcript` are NULL and it has fewer than `max_attempts` attempts.
    pub async fn pending_transcriptions(
        &self,
        after_id: i64,
        max_attempts: u32,
        limit: u32,
    ) -> Result<Vec<PendingTranscription>> {
        let pool = self.pool.clone();
        tokio::task::spawn_blocking(move || {
            let conn = pool.get()?;
            audio::pending_transcriptions(&conn, after_id, max_attempts, limit)
        })
        .await?
    }

    /// Whether the row at `id` still holds `audio_path` and is pending by the
    /// same rule as [`Storage::pending_transcriptions`]. A row that no longer
    /// exists, or now holds a different recording, is not.
    pub async fn needs_transcription(
        &self,
        id: i64,
        audio_path: &Path,
        max_attempts: u32,
    ) -> Result<bool> {
        let pool = self.pool.clone();
        let audio_path = audio_path.to_path_buf();
        tokio::task::spawn_blocking(move || {
            let conn = pool.get()?;
            audio::needs_transcription(&conn, id, &audio_path, max_attempts)
        })
        .await?
    }

    /// The audio still owed a transcription attempt, under
    /// [`MAX_TRANSCRIBE_ATTEMPTS`]. `status` does not include it.
    pub async fn transcription_backlog(&self) -> Result<PendingAudio> {
        let pool = self.pool.clone();
        tokio::task::spawn_blocking(move || {
            let conn = pool.get()?;
            audio::pending_backlog(&conn, MAX_TRANSCRIBE_ATTEMPTS)
        })
        .await?
    }

    // --- Config operations ---

    /// Read a configuration value by key. Returns `None` if the key doesn't exist.
    pub async fn get_config(&self, key: &str) -> Result<Option<String>> {
        let pool = self.pool.clone();
        let key = key.to_string();
        tokio::task::spawn_blocking(move || {
            let conn = pool.get()?;
            match conn.query_row(
                "SELECT value FROM config WHERE key = ?1",
                rusqlite::params![key],
                |row| row.get::<_, String>(0),
            ) {
                Ok(value) => Ok(Some(value)),
                Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
                Err(e) => Err(e.into()),
            }
        })
        .await?
    }

    // --- Search operations ---

    /// Run a full-text search across screenshots and audio transcripts.
    pub async fn search(
        &self,
        query: &str,
        filter: SearchFilter,
        limit: usize,
        offset: usize,
    ) -> Result<Vec<SearchResult>> {
        let pool = self.pool.clone();
        let query = query.to_string();
        tokio::task::spawn_blocking(move || {
            let conn = pool.get()?;
            search::search(&conn, &query, &filter, limit, offset)
        })
        .await?
    }

    /// Reads for assistants. They use none of the pool's connections.
    pub fn assist_reader(&self) -> &AssistReader {
        &self.assist
    }

    // --- Playback operations ---

    /// Decode the audio segment `id` to a cached WAV, or reuse the cached one.
    /// `Ok(None)` when no row has this id and start.
    pub async fn prepare_playback<D>(
        &self,
        id: i64,
        start_ts: i64,
        decode: D,
    ) -> Result<Option<PreparedPlayback>>
    where
        D: FnOnce(&Path) -> std::result::Result<Vec<f32>, String> + Send + 'static,
    {
        let pool = self.pool.clone();
        let cache = Arc::clone(&self.playback);
        tokio::task::spawn_blocking(move || cache.prepare(&pool, id, start_ts, decode)).await?
    }

    /// Mix the stored audio from `from_ms` into a cached WAV of up to 60 s, or
    /// reuse the cached one. Also returns the run around it and where playback
    /// stops (ADR-026).
    pub async fn prepare_playback_range<D>(&self, from_ms: i64, decode: D) -> Result<PreparedRange>
    where
        D: Fn(&Path) -> std::result::Result<Vec<f32>, String> + Send + 'static,
    {
        let pool = self.pool.clone();
        let cache = Arc::clone(&self.playback);
        tokio::task::spawn_blocking(move || cache.prepare_range(&pool, from_ms, decode)).await?
    }

    /// Delete every regular file in the playback cache folder, creating the
    /// folder if missing.
    /// The daemon calls this once at startup.
    pub async fn wipe_playback_cache(&self) -> Result<()> {
        let cache = Arc::clone(&self.playback);
        tokio::task::spawn_blocking(move || cache.wipe()).await?
    }

    // --- Assistant operations ---

    /// Store a new assistant and return its id. A token hash that is already
    /// stored is refused.
    #[allow(clippy::too_many_arguments)]
    pub async fn insert_assistant(
        &self,
        name: &str,
        token_hash: [u8; 32],
        added_at_ms: i64,
        max_age_days: Option<u32>,
        screen: bool,
        audio: bool,
        allow_locked: bool,
    ) -> Result<i64> {
        let pool = self.pool.clone();
        let name = name.to_string();
        tokio::task::spawn_blocking(move || {
            let conn = pool.get()?;
            assistants::insert(
                &conn,
                &name,
                &token_hash,
                added_at_ms,
                max_age_days,
                screen,
                audio,
                allow_locked,
            )
        })
        .await?
    }

    /// Store new limits for an assistant. False when no assistant on the list
    /// has this id.
    pub async fn set_assistant_limits(
        &self,
        id: i64,
        max_age_days: Option<u32>,
        screen: bool,
        audio: bool,
        allow_locked: bool,
    ) -> Result<bool> {
        let pool = self.pool.clone();
        tokio::task::spawn_blocking(move || {
            let conn = pool.get()?;
            assistants::set_limits(&conn, id, max_age_days, screen, audio, allow_locked)
        })
        .await?
    }

    /// Store `at_ms` as an assistant's renewal time. False when no assistant on
    /// the list has this id.
    pub async fn renew_assistant(&self, id: i64, at_ms: i64) -> Result<bool> {
        let pool = self.pool.clone();
        tokio::task::spawn_blocking(move || {
            let conn = pool.get()?;
            assistants::renew(&conn, id, at_ms)
        })
        .await?
    }

    /// Mark an assistant removed at `at_ms`. False when no assistant on the
    /// list has this id.
    pub async fn remove_assistant(&self, id: i64, at_ms: i64) -> Result<bool> {
        let pool = self.pool.clone();
        tokio::task::spawn_blocking(move || {
            let conn = pool.get()?;
            assistants::remove(&conn, id, at_ms)
        })
        .await?
    }

    /// Every stored assistant, removed ones included, in id order.
    pub async fn load_assistants(&self) -> Result<Vec<AssistantRow>> {
        let pool = self.pool.clone();
        tokio::task::spawn_blocking(move || {
            let conn = pool.get()?;
            assistants::load(&conn)
        })
        .await?
    }

    /// Log a read and store its time as the assistant's last use, in one
    /// transaction. [`CommitOutcome::Gone`] when no assistant on the list has
    /// the entry's id, and then nothing is written.
    pub async fn commit_read(&self, entry: NewReadLogEntry) -> Result<CommitOutcome> {
        let pool = self.pool.clone();
        tokio::task::spawn_blocking(move || {
            let conn = pool.get()?;
            assistants::commit_read(&conn, &entry)
        })
        .await?
    }

    /// The tokens of an assistant's logged reads at or after `since_ms`.
    pub async fn read_tokens_since(&self, assistant_id: i64, since_ms: i64) -> Result<u64> {
        let pool = self.pool.clone();
        tokio::task::spawn_blocking(move || {
            let conn = pool.get()?;
            assistants::read_tokens_since(&conn, assistant_id, since_ms)
        })
        .await?
    }

    /// Up to `limit` read-log entries, newest first, and never more than 200.
    /// `assistant_id` keeps one assistant's entries. `before` is the
    /// `(at_ms, id)` of the last entry on the previous page.
    pub async fn read_log_page(
        &self,
        assistant_id: Option<i64>,
        before: Option<(i64, i64)>,
        limit: u32,
    ) -> Result<Vec<ReadLogEntry>> {
        let pool = self.pool.clone();
        tokio::task::spawn_blocking(move || {
            let conn = pool.get()?;
            assistants::read_log_page(&conn, assistant_id, before, limit)
        })
        .await?
    }

    // --- Retention operations ---

    /// The configured retention, parsed. `Storage::run_cleanup_interruptible`
    /// does not use this — it needs the raw string, not just the verdict — but
    /// both go through `Retention::from_stored`.
    ///
    /// An `Err` here is a database fault, not an invalid setting; do not map it
    /// to [`chronicle_ipc::Retention::Invalid`].
    pub async fn retention(&self) -> Result<chronicle_ipc::Retention> {
        Ok(chronicle_ipc::Retention::from_stored(
            self.get_config("retention_days").await?.as_deref(),
        ))
    }

    /// Store a new retention period, where 0 keeps data forever. A period
    /// shorter than the stored one is stored only when `confirmed`. Otherwise
    /// the reply counts the pictures and sound that cleanup would delete.
    ///
    /// An invalid period is an error, and the stored value stays.
    pub async fn set_retention(&self, days: i64, confirmed: bool) -> Result<RetentionChange> {
        let value = days.to_string();
        let wanted = check_retention(&value)?;
        let pool = self.pool.clone();
        tokio::task::spawn_blocking(move || {
            let mut conn = pool.get()?;
            // Immediate, so no other writer can change the setting between the
            // compare and the write.
            let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
            let stored =
                chronicle_ipc::Retention::from_stored(retention::stored_setting(&tx)?.as_deref());
            if confirmed || !retention::is_shorter(wanted, stored) {
                write_config(&tx, "retention_days", &value)?;
                tx.commit()?;
                return Ok(RetentionChange::Stored(wanted));
            }
            tx.rollback()?;
            let cutoff_ms = retention::compute_cutoff(chrono::Utc::now().timestamp_millis(), days)?;
            let (screenshots, audio_segments) = retention::count_expired(&conn, cutoff_ms)?;
            Ok(RetentionChange::NeedsConfirmation {
                stored,
                screenshots,
                audio_segments,
                cutoff_ms,
            })
        })
        .await?
    }

    /// Delete records and media files older than the configured retention period,
    /// measured from the present that `reading` lets cleanup trust (ADR-032).
    /// The run reads the clock under its write lock.
    ///
    /// Only a settings change can end it early. Use
    /// [`Storage::run_cleanup_interruptible`] to let a caller end a run at a
    /// batch boundary.
    pub async fn run_cleanup(&self, reading: impl ReadClock) -> Result<CleanupStats> {
        self.run_cleanup_interruptible(Arc::new(|| false), reading)
            .await
    }

    /// As [`Storage::run_cleanup`], but the batches end at a batch boundary once
    /// `stop` returns true. The run then reconciles the playback cache. See
    /// docs/development/tokio-shutdown.md for why the daemon signals early and
    /// joins late.
    pub async fn run_cleanup_interruptible(
        &self,
        stop: StopSignal,
        reading: impl ReadClock,
    ) -> Result<CleanupStats> {
        let pool = self.pool.clone();
        let media_mgr = self.media_mgr.clone();
        let cache = Arc::clone(&self.playback);
        let startup = self.startup_clock.get().cloned();
        // On every outcome, because a run that failed may have deleted files.
        let stale = StaleOnDrop(Arc::clone(&self.media_total));
        let media_total = Arc::clone(&self.media_total);
        let walks = media_total.walk_mark();
        tokio::task::spawn_blocking(move || {
            let _stale = stale;
            // The block drops `conn` before the reconcile, which takes the
            // cache lock and then a pooled connection.
            let (result, cutoff) = {
                let conn = pool.get()?;
                let stored = retention::stored_setting(&conn)?;

                match chronicle_ipc::Retention::from_stored(stored.as_deref()) {
                    chronicle_ipc::Retention::Days { value } => {
                        match retention::begin_run(&conn, reading, startup.as_ref()) {
                            Err(e) => (Err(e), None),
                            // The setting changed to keep everything after the read
                            // above. Nothing was saved or deleted, so it reports like
                            // the arms below.
                            Ok(retention::RunStart::Ended(setting)) => (
                                Ok(CleanupStats {
                                    outcome: match setting {
                                        chronicle_ipc::Retention::Invalid => {
                                            CleanupOutcome::ConfigInvalid
                                        }
                                        _ => CleanupOutcome::Disabled,
                                    },
                                    ..CleanupStats::default()
                                }),
                                None,
                            ),
                            Ok(retention::RunStart::Ready(clock)) => {
                                let mut window = retention::RunWindow::at(
                                    i64::from(value),
                                    clock.trusted_ms,
                                    clock.doubt_ms,
                                )?;
                                let result = retention::run_cleanup_interruptible(
                                    &conn,
                                    &media_mgr,
                                    &mut window,
                                    &stop,
                                )
                                .map(|stats| CleanupStats {
                                    trusted_now_ms: Some(clock.trusted_ms),
                                    ..stats
                                });
                                // The run's own window, so the reconcile never drops
                                // more than the run could. With no cutoff it still
                                // deletes files whose rows are gone.
                                (result, window.next_cutoff(&conn).ok().flatten())
                            }
                        }
                    }
                    chronicle_ipc::Retention::Disabled => (
                        Ok(CleanupStats {
                            outcome: CleanupOutcome::Disabled,
                            ..CleanupStats::default()
                        }),
                        None,
                    ),
                    chronicle_ipc::Retention::Invalid => {
                        // `from_stored(None)` is the default, never `Invalid`, so
                        // this arm is only reached with a row present.
                        let raw = stored.as_deref().unwrap_or_default();
                        // Bounded because a hand-written row can hold a string of
                        // any length and the log applies no limit — the same hazard
                        // that keeps the value off the wire. 64 chars, not bytes;
                        // `{:?}` escaping can expand what is emitted further.
                        let mut shown: String = raw.chars().take(64).collect();
                        if raw.chars().count() > 64 {
                            shown.push('…');
                        }
                        log::warn!(
                            "retention_days is not a usable value ({shown:?}); cleanup skipped"
                        );
                        (
                            Ok(CleanupStats {
                                outcome: CleanupOutcome::ConfigInvalid,
                                ..CleanupStats::default()
                            }),
                            None,
                        )
                    }
                }
            };
            if let Err(e) = cache.reconcile(&pool, cutoff) {
                log::warn!("playback cache reconcile failed: {}", e.for_log());
            }
            if let Ok(stats) = &result {
                media_total.remove(stats.bytes_freed, walks);
            }
            result
        })
        .await?
    }

    /// Remove media files on disk that have no matching database record. Keeps
    /// every file in a folder this process has captured into.
    ///
    /// Safe beside capture and cleanup. Ends early once `stop` returns true.
    /// Deletes only files modified before the present that `reading` lets
    /// cleanup trust.
    pub async fn sweep_orphans(
        &self,
        stop: StopSignal,
        reading: ClockReading,
    ) -> Result<CleanupStats> {
        let pool = self.pool.clone();
        let media_mgr = self.media_mgr.clone();
        let media_total = Arc::clone(&self.media_total);
        let startup = self.startup_clock.get().cloned();
        tokio::task::spawn_blocking(move || {
            let conn = pool.get()?;
            let trusted_ms =
                retention::assess_read_only(&conn, &reading, startup.as_ref())?.trusted_ms;
            let bytes_freed = retention::sweep_orphans(&conn, &media_mgr, &stop, trusted_ms)?;
            if bytes_freed > 0 {
                media_total.mark_stale();
            }
            Ok(CleanupStats {
                bytes_freed,
                ..CleanupStats::default()
            })
        })
        .await?
    }

    /// Takes a first clock assessment at `reading` from the newest stored stamp.
    /// Under any setting, it keeps the first one whose clock read succeeded. Saves
    /// it when a retention period is set and no usable state is saved. Call it
    /// before capture starts. Deletes nothing. Returns whether it wrote.
    pub async fn seed_clock_state(&self, reading: ClockReading) -> Result<bool> {
        let pool = self.pool.clone();
        let seed = tokio::task::spawn_blocking(move || {
            let conn = pool.get()?;
            retention::seed_clock_state(&conn, &reading)
        })
        .await??;
        if let Some(state) = seed.startup {
            // A later seed would see rows this start captured, so the first usable one stays.
            let _ = self.startup_clock.set(state);
        }
        Ok(seed.wrote)
    }

    /// Moves the clock checkpoint to `reading` when it is in the same boot and
    /// the clock agrees with the monotonic clock, and adds that time to a hold's
    /// confirmation. Returns whether it wrote. It never changes the doubt.
    pub async fn refresh_clock_checkpoint(&self, reading: ClockReading) -> Result<bool> {
        let pool = self.pool.clone();
        tokio::task::spawn_blocking(move || {
            let conn = pool.get()?;
            retention::refresh_checkpoint(&conn, &reading)
        })
        .await?
    }

    /// Prune read-log entries older than the retention cutoff, but none at or
    /// after `day_start_ms`. Then delete the removed assistants that have no
    /// entries left, and return their ids. Keeping everything, or an invalid
    /// setting, prunes nothing. The retention cutoff is measured from the
    /// smaller of `now_ms` and `trusted_ms`.
    pub async fn prune_assist(
        &self,
        now_ms: i64,
        day_start_ms: i64,
        trusted_ms: i64,
    ) -> Result<AssistPruneStats> {
        let pool = self.pool.clone();
        tokio::task::spawn_blocking(move || {
            let conn = pool.get()?;
            retention::prune_assist(&conn, now_ms.min(trusted_ms), day_start_ms)
        })
        .await?
    }

    // --- Status operations ---

    /// Walk the media folders and correct the disk use that
    /// [`Storage::status`] reports, if something made it stale. The daemon
    /// starts with it stale, and every cleanup run marks it again. So does an
    /// orphan sweep that deleted something.
    pub async fn refresh_media_total(&self) {
        let media_mgr = self.media_mgr.clone();
        let media_total = Arc::clone(&self.media_total);
        let bytes = match tokio::task::spawn_blocking(move || media_total.refresh(&media_mgr)).await
        {
            Ok(Some(bytes)) => bytes,
            Ok(None) => return,
            Err(e) => {
                self.media_total.walk_failed(&e.to_string());
                return;
            }
        };
        if let Err(e) = self.set_config(MEDIA_BYTES_KEY, &bytes.to_string()).await {
            log::warn!("the measured disk use was not saved for the next start: {e}");
        }
    }

    /// The size of the media folders. Walks them only when this process has no
    /// total yet and no saved one above 0 can be read.
    async fn media_bytes(&self) -> Result<u64> {
        if let Some(bytes) = self.media_total.bytes() {
            return Ok(bytes);
        }
        // A saved 0 is from an empty store, which the inserts since then may
        // have filled. Walking a store that new is quick.
        let saved = self
            .get_config(MEDIA_BYTES_KEY)
            .await?
            .and_then(|v| v.parse().ok())
            .filter(|&bytes: &u64| bytes > 0);
        if let Some(bytes) = saved {
            return Ok(self.media_total.start_from(bytes));
        }
        let started = std::time::Instant::now();
        self.refresh_media_total().await;
        log::info!(
            "No usable disk use was saved, so the media folders were walked first: {:.1} s",
            started.elapsed().as_secs_f64()
        );
        Ok(self.media_total.bytes().unwrap_or(0))
    }

    /// Gather aggregate statistics about the database and on-disk storage.
    ///
    /// The media size is a running total. [`Storage::refresh_media_total`]
    /// corrects it.
    pub async fn status(&self) -> Result<StorageStatus> {
        let media_bytes = self.media_bytes().await?;
        let pool = self.pool.clone();
        let media_mgr = self.media_mgr.clone();
        let metadata_failure_logged = Arc::clone(&self.metadata_failure_logged);
        tokio::task::spawn_blocking(move || {
            let conn = pool.get()?;

            let screenshot_count: u64 =
                conn.query_row("SELECT COUNT(*) FROM screenshots", [], |row| {
                    row.get::<_, i64>(0).map(|v| v as u64)
                })?;

            let audio_segment_count: u64 =
                conn.query_row("SELECT COUNT(*) FROM audio_segments", [], |row| {
                    row.get::<_, i64>(0).map(|v| v as u64)
                })?;

            // Find oldest entry across both tables
            let oldest_screenshot: Option<i64> =
                conn.query_row("SELECT MIN(timestamp) FROM screenshots", [], |row| {
                    row.get(0)
                })?;

            let oldest_audio: Option<i64> = conn.query_row(
                "SELECT MIN(start_timestamp) FROM audio_segments",
                [],
                |row| row.get(0),
            )?;

            let oldest_entry = match (oldest_screenshot, oldest_audio) {
                (Some(s), Some(a)) => Some(s.min(a)),
                (Some(s), None) => Some(s),
                (None, Some(a)) => Some(a),
                (None, None) => None,
            };

            // DB file size (include WAL and SHM sidecars)
            let db_path = media_mgr.base_dir().join("chronicle.db");
            let (db_size_bytes, wal_size, shm_size, failure) = db_file_sizes(&db_path);
            note_metadata(
                &metadata_failure_logged,
                failure.as_ref().map(|(file, e)| (*file, e)),
            );
            let db_size_bytes = db_size_bytes + wal_size + shm_size;

            let total_disk_usage_bytes = db_size_bytes.saturating_add(media_bytes);

            Ok(StorageStatus {
                db_size_bytes,
                screenshot_count,
                audio_segment_count,
                total_disk_usage_bytes,
                oldest_entry,
            })
        })
        .await?
    }

    /// Write a configuration value, creating or replacing the key.
    ///
    /// `retention_days` goes through `check_retention`, so an out-of-range value
    /// cannot reach the table and break the scheduled cleanup silently. Every
    /// other key keeps the untyped passthrough. This stores a shorter period
    /// without asking. [`Storage::set_retention`] is the one that asks.
    ///
    /// The read-time check is not redundant with this one: a database written
    /// by an earlier build, or by hand, can hold a value this guard never saw.
    ///
    /// Delete this guard and `set_config_rejects_an_out_of_range_retention`
    /// fails.
    pub async fn set_config(&self, key: &str, value: &str) -> Result<()> {
        if key == "retention_days" {
            check_retention(value)?;
        }
        // Store `retention_days` trimmed. `classify` trims to decide, so a
        // padded value is accepted at write time. Every reader goes through
        // `classify` today and would handle the padding anyway; normalising
        // here is what makes it harmless for a reader added later that parses
        // the string itself. The daemon had exactly such a reader when this
        // guard started calling `classify`, and a padded row read back as 30.
        let pool = self.pool.clone();
        let key = key.to_string();
        let value = if key == "retention_days" {
            value.trim().to_string()
        } else {
            value.to_string()
        };
        tokio::task::spawn_blocking(move || {
            let conn = pool.get()?;
            write_config(&conn, &key, &value)
        })
        .await?
    }
}

/// Parse a period on its way into the table. `Retention::classify` owns the
/// rules. The messages keep the substrings that
/// `set_config_rejects_an_out_of_range_retention` pins.
fn check_retention(value: &str) -> Result<chronicle_ipc::Retention> {
    chronicle_ipc::Retention::classify(value).map_err(|reason| {
        StorageError::Other(match reason {
            chronicle_ipc::Rejected::NotANumber => {
                format!("invalid retention_days value: {value:?}")
            }
            chronicle_ipc::Rejected::Negative => "retention_days must be non-negative".into(),
            chronicle_ipc::Rejected::AboveMax => format!(
                "retention_days {value:?} exceeds maximum {}",
                retention::MAX_RETENTION_DAYS
            ),
        })
    })
}

fn write_config(conn: &rusqlite::Connection, key: &str, value: &str) -> Result<()> {
    conn.execute(
        "INSERT INTO config (key, value) VALUES (?1, ?2)
         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
        rusqlite::params![key, value],
    )?;
    Ok(())
}

#[derive(Debug)]
struct ConnectionCustomizer;

impl r2d2::CustomizeConnection<rusqlite::Connection, rusqlite::Error> for ConnectionCustomizer {
    // `on_acquire` runs once per connection creation (not per checkout from the
    // pool). This is fine because SQLite PRAGMAs like journal_mode, synchronous,
    // foreign_keys, and busy_timeout are connection-persistent — they stick for
    // the lifetime of the connection and don't need to be re-applied on each
    // checkout.
    fn on_acquire(
        &self,
        conn: &mut rusqlite::Connection,
    ) -> std::result::Result<(), rusqlite::Error> {
        schema::setup_connection(conn).map_err(|e| match e {
            StorageError::Database(e) => e,
            other => rusqlite::Error::ModuleError(other.to_string()),
        })
    }
}

/// Helpers for tests in this crate and in the daemon.
#[cfg(any(test, feature = "test-support"))]
pub mod test_support {
    use crate::Storage;
    use crate::trusted_clock::{ClockReading, ClockState, STATE_KEY};

    /// A reading from a healthy clock. It saves a checkpoint at the present and
    /// returns a reading that agrees with it, so cleanup takes the wall clock as
    /// the present.
    ///
    /// A test of a clock jump builds its own state and readings.
    pub async fn trusted_reading(storage: &Storage) -> ClockReading {
        let reading = ClockReading {
            wall_ms: chrono::Utc::now().timestamp_millis(),
            mono_ms: Some(0),
            boot: Some("test-boot".into()),
        };
        let state = ClockState::checkpoint(&reading)
            .to_json()
            .expect("a clock state encodes");
        storage
            .set_config(STATE_KEY, &state)
            .await
            .expect("the clock state saves");
        reading
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::screen_timeline::EndReason;
    use tempfile::tempdir;

    #[test]
    fn a_missing_database_file_names_the_database() {
        let dir = tempdir().unwrap();
        let (db_size, _, _, failure) = db_file_sizes(&dir.path().join("chronicle.db"));
        assert_eq!(db_size, 0);
        assert_eq!(failure.map(|(file, _)| file), Some("database"));
    }

    #[test]
    fn a_failed_sidecar_read_names_its_file() {
        for (ext, label) in [("db-wal", "WAL"), ("db-shm", "SHM")] {
            let dir = tempdir().unwrap();
            let db = dir.path().join("chronicle.db");
            std::fs::write(&db, b"x").unwrap();
            // A link to itself fails to read with a loop error, not NotFound.
            let side = db.with_extension(ext);
            std::os::unix::fs::symlink(&side, &side).unwrap();
            let (db_size, _, _, failure) = db_file_sizes(&db);
            assert_eq!(db_size, 1);
            assert_eq!(failure.map(|(file, _)| file), Some(label));
        }
    }

    #[test]
    fn metadata_failures_log_once_until_a_read_works() {
        let logged = std::sync::atomic::AtomicBool::new(false);
        let e = || std::io::Error::from(std::io::ErrorKind::PermissionDenied);
        assert!(note_metadata(&logged, Some(("WAL", &e()))));
        assert!(!note_metadata(&logged, Some(("WAL", &e()))));
        assert!(note_metadata(&logged, None));
        assert!(!note_metadata(&logged, None));
        assert!(note_metadata(&logged, Some(("WAL", &e()))));
    }

    fn span_write(id: Option<i64>, end: i64, reason: Option<EndReason>) -> SpanWrite {
        SpanWrite {
            id,
            display_id: "1".into(),
            start: 1_000,
            end,
            reason,
        }
    }

    #[tokio::test]
    async fn only_a_span_this_process_has_open_ends_now() {
        let dir = tempdir().unwrap();
        let config = || StorageConfig {
            base_dir: dir.path().to_path_buf(),
            pool_size: 2,
        };
        let storage = Storage::open(config()).await.unwrap();
        storage
            .insert_screenshot(ScreenshotMetadata {
                timestamp: 1_000,
                display_id: "1".into(),
                app_name: None,
                app_bundle_id: None,
                window_title: None,
                image_path: "/a".into(),
                ocr_text: None,
                phash: None,
                resolution: None,
                media_offset_ms: None,
                ocr_still_path: None,
                ocr_skipped: false,
            })
            .await
            .unwrap();
        async fn end(s: &Storage) -> i64 {
            // The span started in 1970, so an open one reaches any later range.
            let t = s.screen_timeline(1_500, 86_401_500, 2_000).await.unwrap();
            t.displays[0].recorded.last().map_or(0, |r| r.1)
        }

        let id = storage
            .write_capture_spans(vec![span_write(None, 5_000, None)])
            .await
            .unwrap()[0];
        assert_eq!(end(&storage).await, 86_401_500);

        let db = rusqlite::Connection::open(dir.path().join("chronicle.db")).unwrap();
        db.execute_batch(
            "CREATE TRIGGER disk_full BEFORE UPDATE ON capture_spans
             BEGIN SELECT RAISE(ABORT, 'full'); END;",
        )
        .unwrap();
        let more = vec![span_write(Some(id), 5_500, None)];
        assert!(storage.write_capture_spans(more).await.is_err());
        assert_eq!(end(&storage).await, 86_401_500, "it is still open");
        let close = vec![span_write(Some(id), 6_000, Some(EndReason::Paused))];
        assert!(storage.write_capture_spans(close).await.is_err());
        assert_eq!(
            end(&storage).await,
            5_000,
            "a close that failed still counts"
        );
        db.execute_batch("DROP TRIGGER disk_full").unwrap();

        let reopened = Storage::open(config()).await.unwrap();
        assert_eq!(end(&reopened).await, 5_000, "a crash left this one open");

        let paused = span_write(Some(id), 6_000, Some(EndReason::Paused));
        let ids = storage.write_capture_spans(vec![paused]).await.unwrap();
        assert_eq!(ids, [id]);
        assert_eq!(end(&storage).await, 6_000);
    }

    /// The row-state contract must not be breakable through
    /// `update_transcript_full`. `Some("")` and `Some("   ")` would each persist
    /// a blank shape — neither NULL nor speech, and queried by nothing — so
    /// they collapse to NULL here, taking `language` with them.
    ///
    /// Today's only `update_transcript_full` caller trims first, which is exactly
    /// why this needs its own test: the guard is unreachable from production and
    /// would rot unnoticed.
    #[tokio::test]
    async fn update_transcript_full_normalizes_blank_transcript_to_null() {
        let dir = tempdir().unwrap();
        let storage = Storage::open(StorageConfig {
            base_dir: dir.path().to_path_buf(),
            pool_size: 2,
        })
        .await
        .unwrap();

        for blank in ["", "   ", "\n\t"] {
            let id = storage
                .insert_audio_segment(crate::models::AudioSegmentMetadata {
                    start_timestamp: 1_700_000_000_000,
                    end_timestamp: 1_700_000_030_000,
                    source: "mic".into(),
                    audio_path: "/data/audio/seg.opus".into(),
                    transcript: Some("prior text".into()),
                    whisper_model: Some("base".into()),
                    language: None,
                })
                .await
                .unwrap();

            storage
                .update_transcript_full(
                    id,
                    Path::new("/data/audio/seg.opus"),
                    Some(blank.into()),
                    "base".into(),
                    Some("en".into()),
                )
                .await
                .unwrap();

            let seg = storage.get_audio_segment(id).await.unwrap();
            assert!(
                seg.transcript.is_none(),
                "a blank transcript ({blank:?}) must collapse to NULL, not persist a blank shape"
            );
            assert!(
                seg.language.is_none(),
                "language is cleared with the transcript ({blank:?}) — a NULL-transcript row \
                 carrying a language is the shape migration 003 exists to remove"
            );
            assert_eq!(
                seg.whisper_model.as_deref(),
                Some("base"),
                "the attempt is still recorded"
            );
        }
    }

    #[tokio::test]
    async fn insert_audio_segment_rejects_transcript_without_model() {
        let dir = tempdir().unwrap();
        let storage = Storage::open(StorageConfig {
            base_dir: dir.path().to_path_buf(),
            pool_size: 2,
        })
        .await
        .unwrap();

        let result = storage
            .insert_audio_segment(crate::models::AudioSegmentMetadata {
                start_timestamp: 1_700_000_000_000,
                end_timestamp: 1_700_000_030_000,
                source: "mic".into(),
                audio_path: "/data/audio/seg.opus".into(),
                transcript: Some("hello".into()),
                whisper_model: None,
                language: None,
            })
            .await;

        assert!(matches!(result, Err(StorageError::TranscriptWithoutModel)));
        let rows: i64 = storage
            .pool
            .get()
            .unwrap()
            .query_row("SELECT count(*) FROM audio_segments", [], |r| r.get(0))
            .unwrap();
        assert_eq!(rows, 0);
    }

    /// The trim is real, not just a test: padding is stripped rather than
    /// stored, so a caller that skips its own trim cannot land a padded row in
    /// `audio_fts` (BR-4). `language` survives here — the pairing only fires
    /// when the transcript collapses to nothing.
    #[tokio::test]
    async fn update_transcript_full_trims_stored_transcript() {
        let dir = tempdir().unwrap();
        let storage = Storage::open(StorageConfig {
            base_dir: dir.path().to_path_buf(),
            pool_size: 2,
        })
        .await
        .unwrap();

        let id = storage
            .insert_audio_segment(crate::models::AudioSegmentMetadata {
                start_timestamp: 1_700_000_000_000,
                end_timestamp: 1_700_000_030_000,
                source: "mic".into(),
                audio_path: "/data/audio/seg.opus".into(),
                transcript: None,
                whisper_model: None,
                language: None,
            })
            .await
            .unwrap();

        storage
            .update_transcript_full(
                id,
                Path::new("/data/audio/seg.opus"),
                Some("  hi  ".into()),
                "base".into(),
                Some("en".into()),
            )
            .await
            .unwrap();

        let seg = storage.get_audio_segment(id).await.unwrap();
        assert_eq!(seg.transcript.as_deref(), Some("hi"), "padding is stripped");
        assert_eq!(
            seg.language.as_deref(),
            Some("en"),
            "language survives when there IS speech"
        );
    }

    #[tokio::test]
    async fn open_creates_database_file() {
        let dir = tempdir().unwrap();
        let config = StorageConfig {
            base_dir: dir.path().to_path_buf(),
            pool_size: 2,
        };
        let _storage = Storage::open(config).await.unwrap();
        assert!(dir.path().join("chronicle.db").exists());
    }

    #[tokio::test]
    async fn open_runs_migrations() {
        let dir = tempdir().unwrap();
        let config = StorageConfig {
            base_dir: dir.path().to_path_buf(),
            pool_size: 2,
        };
        let storage = Storage::open(config).await.unwrap();

        let pool = &storage.pool;
        let conn = pool.get().unwrap();
        let count: i64 = conn
            .query_row("SELECT COUNT(*) FROM config", [], |row| row.get(0))
            .unwrap();
        assert!(count > 0, "config table should have default rows");
    }

    #[tokio::test]
    async fn open_enables_wal_mode() {
        let dir = tempdir().unwrap();
        let config = StorageConfig {
            base_dir: dir.path().to_path_buf(),
            pool_size: 2,
        };
        let storage = Storage::open(config).await.unwrap();

        let conn = storage.pool.get().unwrap();
        let mode: String = conn
            .pragma_query_value(None, "journal_mode", |row| row.get(0))
            .unwrap();
        assert_eq!(mode.to_lowercase(), "wal");
    }

    #[tokio::test]
    async fn get_config_returns_default_value() {
        let dir = tempdir().unwrap();
        let config = StorageConfig {
            base_dir: dir.path().to_path_buf(),
            pool_size: 2,
        };
        let storage = Storage::open(config).await.unwrap();

        let value = storage.get_config("retention_days").await.unwrap();
        assert_eq!(value, Some("30".to_string()));
    }

    #[tokio::test]
    async fn the_retention_accessor_returns_the_parsed_value() {
        let dir = tempdir().unwrap();
        let config = StorageConfig {
            base_dir: dir.path().to_path_buf(),
            pool_size: 2,
        };
        let storage = Storage::open(config).await.unwrap();

        // A `Days` case, or the accessor could return a fixed variant and both
        // of the cases below would still pass.
        storage.set_config("retention_days", "7").await.unwrap();
        assert_eq!(
            storage.retention().await.unwrap(),
            chronicle_ipc::Retention::Days { value: 7 }
        );

        storage.set_config("retention_days", "0").await.unwrap();
        assert_eq!(
            storage.retention().await.unwrap(),
            chronicle_ipc::Retention::Disabled
        );

        seed_config(&storage, "retention_days", "soon");
        assert_eq!(
            storage.retention().await.unwrap(),
            chronicle_ipc::Retention::Invalid
        );

        // An absent row is the default, not a refusal. Without this a body that
        // maps `None` to `Invalid` passes — which is the accessor's own doc
        // being violated, since that would report a broken setting where there
        // is none.
        {
            let conn = storage.pool.get().unwrap();
            conn.execute("DELETE FROM config WHERE key = 'retention_days'", [])
                .unwrap();
        }
        assert_eq!(
            storage.retention().await.unwrap(),
            chronicle_ipc::Retention::default()
        );
    }

    /// The guard must not bless a value its readers refuse.
    /// `Retention::classify` trims and the guard stores the trimmed form, so a
    /// padded `" 30 "` cannot reach a reader that does not.
    ///
    /// Asserted on `outcome`, not `is_ok`: a refused value is now
    /// `Ok(CleanupOutcome::ConfigInvalid)`, so `is_ok` would not catch it.
    #[tokio::test]
    async fn the_write_guard_accepts_what_the_read_path_accepts() {
        let dir = tempdir().unwrap();
        let config = StorageConfig {
            base_dir: dir.path().to_path_buf(),
            pool_size: 2,
        };
        let storage = Storage::open(config).await.unwrap();

        storage.set_config("retention_days", " 30 ").await.unwrap();
        assert_eq!(
            storage.get_config("retention_days").await.unwrap(),
            Some("30".to_string()),
            "the guard must store the trimmed form, or every reader must trim"
        );
        let stats = storage
            .run_cleanup(crate::test_support::trusted_reading(&storage).await)
            .await
            .unwrap();
        assert_eq!(
            stats.outcome,
            CleanupOutcome::Completed,
            "the reader must accept what the guard wrote"
        );
    }

    /// The seeded row and `DEFAULT_RETENTION_DAYS` are two spellings of one
    /// policy, each pinned separately elsewhere. What neither catches is a
    /// coordinated change that updates the constant but leaves
    /// `001_initial_schema.sql` behind. Also the only assertion that runs the
    /// seeded row through `from_stored` rather than comparing strings.
    #[tokio::test]
    async fn the_seeded_retention_matches_the_default() {
        let dir = tempdir().unwrap();
        let config = StorageConfig {
            base_dir: dir.path().to_path_buf(),
            pool_size: 2,
        };
        let storage = Storage::open(config).await.unwrap();

        let seeded = storage.get_config("retention_days").await.unwrap();
        // Without this, dropping the seed entirely would pass: `from_stored`
        // maps `None` to the default.
        assert!(seeded.is_some(), "migration 001 must seed retention_days");
        assert_eq!(
            chronicle_ipc::Retention::from_stored(seeded.as_deref()),
            chronicle_ipc::Retention::default()
        );
    }

    fn has_screenshot(storage: &Storage, id: i64) -> bool {
        match screenshots::get(&storage.pool.get().unwrap(), id) {
            Ok(_) => true,
            Err(StorageError::Database(rusqlite::Error::QueryReturnedNoRows)) => false,
            Err(e) => panic!("reading screenshot {id} failed: {e}"),
        }
    }

    /// Write a config value straight through the pool, bypassing
    /// `set_config`'s validation.
    ///
    /// Needed because the write guard now rejects the very values these tests
    /// have to get into the table — they cover what happens when a database
    /// *already* holds one, which a hand edit or an older build can produce.
    fn seed_config(storage: &Storage, key: &str, value: &str) {
        let conn = storage.pool.get().unwrap();
        conn.execute(
            "INSERT INTO config (key, value) VALUES (?1, ?2)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            rusqlite::params![key, value],
        )
        .unwrap();
    }

    /// Insert one screenshot and one audio segment, both older than the 30-day
    /// default, and materialise their files. Returns the two row ids.
    ///
    /// A `*_deleted == 0` assertion against an empty table also holds for an
    /// implementation that deletes everything, so the rows are what give the
    /// zero counts meaning. Both tables are seeded because `cleanup_screenshots`
    /// and `cleanup_media` run separately over the two tables — a screenshot-only
    /// fixture cannot catch an audio-only regression.
    async fn seed_one_expired_row_per_table(
        storage: &Storage,
        dir: &std::path::Path,
    ) -> (i64, i64) {
        let aged = chrono::Utc::now().timestamp_millis() - 400 * 86_400 * 1000;

        let image_path = dir.join("expired_for_refusal_test.heif");
        std::fs::write(&image_path, b"x").unwrap();
        let shot_id = storage
            .insert_screenshot(ScreenshotMetadata {
                timestamp: aged,
                display_id: "display1".into(),
                app_name: None,
                app_bundle_id: None,
                window_title: None,
                image_path: image_path.to_string_lossy().into_owned(),
                ocr_text: None,
                phash: None,
                resolution: None,
                media_offset_ms: None,
                ocr_still_path: None,
                ocr_skipped: false,
            })
            .await
            .unwrap();

        let audio_path = dir.join("expired_for_refusal_test.opus");
        std::fs::write(&audio_path, b"x").unwrap();
        let audio_id = storage
            .insert_audio_segment(AudioSegmentMetadata {
                start_timestamp: aged,
                end_timestamp: aged + 30_000,
                source: "mic".into(),
                audio_path: audio_path.to_string_lossy().into_owned(),
                transcript: None,
                whisper_model: None,
                language: None,
            })
            .await
            .unwrap();

        (shot_id, audio_id)
    }

    /// Every way `Retention::classify` can refuse a stored value, and what
    /// cleanup does with each.
    ///
    /// Seeded past `set_config` to cover a database that already holds a bad
    /// value — a hand edit, or a build older than the guard. Do not simplify
    /// them back to `set_config`; that drops the only coverage of the read path.
    ///
    /// Replaces `run_cleanup_rejects_a_retention_beyond_the_bound` and
    /// `run_cleanup_errors_on_a_negative_stored_retention`. Each refusal reason
    /// stays distinguishable: delete `classify`'s `Negative` arm and `-1`
    /// classifies as `Days { value: 4_294_967_295 }`, which panics here rather
    /// than passing silently.
    async fn assert_refused_value_deletes_nothing(stored: &str) {
        let dir = tempdir().unwrap();
        let config = StorageConfig {
            base_dir: dir.path().to_path_buf(),
            pool_size: 2,
        };
        let storage = Storage::open(config).await.unwrap();
        let (shot_id, audio_id) = seed_one_expired_row_per_table(&storage, dir.path()).await;

        seed_config(&storage, "retention_days", stored);

        let stats = storage
            .run_cleanup(crate::test_support::trusted_reading(&storage).await)
            .await
            .unwrap();
        assert_eq!(
            stats.outcome,
            CleanupOutcome::ConfigInvalid,
            "stored={stored:?}"
        );
        assert_eq!(stats.screenshots_deleted, 0, "stored={stored:?}");
        assert_eq!(stats.audio_segments_deleted, 0, "stored={stored:?}");
        assert!(
            has_screenshot(&storage, shot_id),
            "an expired screenshot must survive a refused retention; stored={stored:?}"
        );
        assert!(
            storage.get_audio_segment(audio_id).await.is_ok(),
            "an expired audio segment must survive a refused retention; stored={stored:?}"
        );
    }

    #[tokio::test]
    async fn a_retention_beyond_the_bound_deletes_nothing() {
        assert_refused_value_deletes_nothing(&(retention::MAX_RETENTION_DAYS + 1).to_string())
            .await;
    }

    #[tokio::test]
    async fn a_negative_stored_retention_deletes_nothing() {
        assert_refused_value_deletes_nothing("-1").await;
    }

    #[tokio::test]
    async fn an_unparseable_stored_retention_deletes_nothing() {
        assert_refused_value_deletes_nothing("soon").await;
    }

    #[tokio::test]
    async fn an_absent_retention_row_cleans_at_the_default() {
        // `from_stored(None)` is the 30-day default, not a refusal. Nothing
        // tested this before CHR-33, which is how the daemon's old
        // `parse_retention_days` came to carry a doc asserting that default
        // configs have no `retention_days` key — the opposite of what migration
        // 001 does. That function is gone; this is what replaced its untested
        // assumption.
        let dir = tempdir().unwrap();
        let config = StorageConfig {
            base_dir: dir.path().to_path_buf(),
            pool_size: 2,
        };
        let storage = Storage::open(config).await.unwrap();
        let (shot_id, _audio_id) = seed_one_expired_row_per_table(&storage, dir.path()).await;

        {
            let conn = storage.pool.get().unwrap();
            conn.execute("DELETE FROM config WHERE key = 'retention_days'", [])
                .unwrap();
        }

        let stats = storage
            .run_cleanup(crate::test_support::trusted_reading(&storage).await)
            .await
            .unwrap();
        assert_eq!(stats.outcome, CleanupOutcome::Completed);
        assert_eq!(stats.screenshots_deleted, 1);
        assert!(
            !has_screenshot(&storage, shot_id),
            "an absent row means the default retention, so an expired row goes"
        );
    }

    #[tokio::test]
    async fn a_zero_retention_deletes_nothing_at_the_boundary() {
        // `Storage::run_cleanup_interruptible` short-circuits `Disabled` rather
        // than calling the inner function, so the inner test at
        // `retention.rs:a_disabled_retention_reports_disabled` no longer covers
        // this path. Change the arm to `Completed` and, without this, the suite
        // stays green while the scheduler starts checkpointing a disabled
        // policy.
        let dir = tempdir().unwrap();
        let config = StorageConfig {
            base_dir: dir.path().to_path_buf(),
            pool_size: 2,
        };
        let storage = Storage::open(config).await.unwrap();
        let (shot_id, _audio_id) = seed_one_expired_row_per_table(&storage, dir.path()).await;

        storage.set_config("retention_days", "0").await.unwrap();

        let stats = storage
            .run_cleanup(crate::test_support::trusted_reading(&storage).await)
            .await
            .unwrap();
        assert_eq!(stats.outcome, CleanupOutcome::Disabled);
        assert_eq!(stats.screenshots_deleted, 0);
        assert!(has_screenshot(&storage, shot_id), "zero means keep forever");
    }

    /// Inserts `n` screenshots of the same age, each with a file. Returns the
    /// file paths, oldest first.
    fn seed_aged_shots(storage: &Storage, days: i64, n: usize) -> Vec<PathBuf> {
        let dir = storage.base_dir().join("screenshots");
        std::fs::create_dir_all(&dir).unwrap();
        let start = chrono::Utc::now().timestamp_millis() - days * 86_400_000;
        let mut conn = storage.pool.get().unwrap();
        let tx = conn.transaction().unwrap();
        let paths = (0..n)
            .map(|i| {
                let path = dir.join(format!("{days}d-{i}.heif"));
                std::fs::write(&path, b"x").unwrap();
                tx.execute(
                    "INSERT INTO screenshots (timestamp, display_id, image_path)
                     VALUES (?1, 'd1', ?2)",
                    rusqlite::params![start + i as i64, path.to_string_lossy()],
                )
                .unwrap();
                path
            })
            .collect();
        tx.commit().unwrap();
        paths
    }

    fn row_count(storage: &Storage, table: &str) -> i64 {
        let conn = storage.pool.get().unwrap();
        conn.query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |r| r.get(0))
            .unwrap()
    }

    /// Runs each statement on the database at the given stop check of a cleanup
    /// run. A run checks before every batch, and again after a full batch
    /// commits. Check 1 comes before the first batch.
    async fn clean_up_and_run(
        storage: &Storage,
        changes: &[(usize, &str)],
    ) -> Result<CleanupStats> {
        let db = storage.base_dir().join("chronicle.db");
        let changes: Vec<(usize, String)> = changes
            .iter()
            .map(|(n, sql)| (*n, sql.to_string()))
            .collect();
        let calls = std::sync::atomic::AtomicUsize::new(0);
        let stop: StopSignal = Arc::new(move || {
            let check = calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
            for (_, sql) in changes.iter().filter(|(n, _)| *n == check) {
                let conn = rusqlite::Connection::open(&db).unwrap();
                conn.execute_batch(sql).unwrap();
            }
            false
        });
        storage
            .run_cleanup_interruptible(stop, crate::test_support::trusted_reading(storage).await)
            .await
    }

    fn set_to(value: &str) -> String {
        format!("UPDATE config SET value = '{value}' WHERE key = 'retention_days'")
    }

    async fn open_storage(dir: &Path) -> Storage {
        Storage::open(StorageConfig {
            base_dir: dir.to_path_buf(),
            pool_size: 2,
        })
        .await
        .unwrap()
    }

    /// A longer period, forever or an invalid value, set after the first batch
    /// commits. The second batch had expired under the old period, so only the
    /// new value can keep it.
    #[tokio::test]
    async fn a_longer_period_set_during_a_run_spares_the_next_batch() {
        const BATCH: usize = retention::CLEANUP_BATCH_SIZE;
        for value in ["365", "0", "soon"] {
            let dir = tempdir().unwrap();
            let storage = open_storage(dir.path()).await;
            let paths = seed_aged_shots(&storage, 100, 2 * BATCH);

            let stats = clean_up_and_run(&storage, &[(2, &set_to(value))])
                .await
                .unwrap();

            assert_eq!(stats.screenshots_deleted, BATCH, "value={value}");
            assert_eq!(stats.outcome, CleanupOutcome::Completed, "value={value}");
            assert_eq!(row_count(&storage, "screenshots"), BATCH as i64);
            assert!(paths[..BATCH].iter().all(|p| !p.exists()), "value={value}");
            assert!(paths[BATCH..].iter().all(|p| p.exists()), "value={value}");
        }
    }

    /// The control for the test above: with no change, or the same period
    /// written again, both batches go.
    #[tokio::test]
    async fn the_same_period_set_during_a_run_changes_nothing() {
        const BATCH: usize = retention::CLEANUP_BATCH_SIZE;
        let dir = tempdir().unwrap();
        let storage = open_storage(dir.path()).await;
        seed_aged_shots(&storage, 100, 2 * BATCH);

        let stats = clean_up_and_run(&storage, &[(2, &set_to("30"))])
            .await
            .unwrap();

        assert_eq!(stats.screenshots_deleted, 2 * BATCH);
        assert_eq!(row_count(&storage, "screenshots"), 0);
    }

    #[tokio::test]
    async fn a_shorter_period_set_during_a_run_waits_for_the_next_run() {
        const BATCH: usize = retention::CLEANUP_BATCH_SIZE;
        let dir = tempdir().unwrap();
        let storage = open_storage(dir.path()).await;
        seed_aged_shots(&storage, 100, 2 * BATCH);
        let recent = seed_aged_shots(&storage, 10, 1);

        let stats = clean_up_and_run(&storage, &[(2, &set_to("7"))])
            .await
            .unwrap();
        assert_eq!(stats.screenshots_deleted, 2 * BATCH);
        assert!(
            recent[0].exists(),
            "a run never deletes past its own cutoff"
        );

        let stats = storage
            .run_cleanup(crate::test_support::trusted_reading(&storage).await)
            .await
            .unwrap();
        assert_eq!(stats.screenshots_deleted, 1);
        assert!(!recent[0].exists());
    }

    /// Check 2 is the audio table's first, because one screenshot is a short
    /// batch and ends its table with no second check.
    #[tokio::test]
    async fn forever_set_between_the_tables_spares_the_audio() {
        let dir = tempdir().unwrap();
        let storage = open_storage(dir.path()).await;
        let (_shot, audio_id) = seed_one_expired_row_per_table(&storage, dir.path()).await;

        let stats = clean_up_and_run(&storage, &[(2, &set_to("0"))])
            .await
            .unwrap();

        assert_eq!(stats.screenshots_deleted, 1);
        assert_eq!(stats.audio_segments_deleted, 0);
        assert!(storage.get_audio_segment(audio_id).await.is_ok());
    }

    /// The screenshot table reads "forever" at check 3. Check 4 is the audio
    /// table's first, so the audio would go if only the first table had ended.
    #[tokio::test]
    async fn forever_ends_the_run_even_when_a_shorter_period_follows_during_a_run() {
        const BATCH: usize = retention::CLEANUP_BATCH_SIZE;
        let dir = tempdir().unwrap();
        let storage = open_storage(dir.path()).await;
        seed_aged_shots(&storage, 100, 2 * BATCH);
        let (_shot, audio_id) = seed_one_expired_row_per_table(&storage, dir.path()).await;

        let stats = clean_up_and_run(&storage, &[(2, &set_to("0")), (4, &set_to("7"))])
            .await
            .unwrap();

        assert_eq!(stats.screenshots_deleted, BATCH);
        assert_eq!(stats.audio_segments_deleted, 0);
        assert_eq!(stats.outcome, CleanupOutcome::Completed);
        assert!(storage.get_audio_segment(audio_id).await.is_ok());
    }

    #[tokio::test]
    async fn an_unreadable_setting_ends_the_run_with_an_error() {
        const BATCH: usize = retention::CLEANUP_BATCH_SIZE;
        let dir = tempdir().unwrap();
        let storage = open_storage(dir.path()).await;
        seed_aged_shots(&storage, 100, 2 * BATCH);

        let result = clean_up_and_run(&storage, &[(2, "DROP TABLE config")]).await;

        assert!(matches!(result, Err(StorageError::Database(_))));
        assert_eq!(row_count(&storage, "screenshots"), BATCH as i64);
    }

    #[tokio::test]
    async fn run_cleanup_accepts_the_bound_itself() {
        // The invariant: a row aged half the bound survives a retention of the
        // full bound.
        //
        // The aged row is load-bearing. Remove it and the test passes for any
        // substituted retention value that is merely *valid* — verified by
        // stubbing the config read to 10 — because with no rows in the table
        // `screenshots_deleted == 0` holds trivially. The row is what ties the
        // assertion to which cutoff actually ran.
        let dir = tempdir().unwrap();
        let config = StorageConfig {
            base_dir: dir.path().to_path_buf(),
            pool_size: 2,
        };
        let storage = Storage::open(config).await.unwrap();

        let aged_days = retention::MAX_RETENTION_DAYS / 2;
        let aged_id = storage
            .insert_screenshot(ScreenshotMetadata {
                timestamp: chrono::Utc::now().timestamp_millis() - aged_days * 86_400 * 1000,
                display_id: "display1".into(),
                app_name: None,
                app_bundle_id: None,
                window_title: None,
                image_path: dir
                    .path()
                    .join("bound_test_aged.heif")
                    .to_string_lossy()
                    .into_owned(),
                ocr_text: None,
                phash: None,
                resolution: None,
                media_offset_ms: None,
                ocr_still_path: None,
                ocr_skipped: false,
            })
            .await
            .unwrap();

        storage
            .set_config("retention_days", &retention::MAX_RETENTION_DAYS.to_string())
            .await
            .unwrap();

        let stats = storage
            .run_cleanup(crate::test_support::trusted_reading(&storage).await)
            .await
            .unwrap();
        assert_eq!(
            stats.screenshots_deleted, 0,
            "a row aged half the bound must survive a retention of the full bound"
        );
        // The count alone would pass if cleanup deleted the row and miscounted,
        // so check the row itself — same standard as `retention.rs`'s tests,
        // which assert on surviving rows rather than on `CleanupStats`.
        assert!(
            has_screenshot(&storage, aged_id),
            "the aged row must still be in the table after cleanup"
        );
    }

    #[tokio::test]
    async fn run_cleanup_deletes_through_the_never_stop_predicate() {
        // Pins the one line the interruptible split rests on:
        // `run_cleanup` delegating with `Arc::new(|| false)`. Flip that to
        // `|| true` and production retention stops deleting anything, while
        // every test in `retention.rs` stays green — they build their own
        // never-stop predicate and never reach this one.
        let dir = tempdir().unwrap();
        let config = StorageConfig {
            base_dir: dir.path().to_path_buf(),
            pool_size: 2,
        };
        let storage = Storage::open(config).await.unwrap();

        let aged_id = storage
            .insert_screenshot(ScreenshotMetadata {
                timestamp: chrono::Utc::now().timestamp_millis() - 100 * 86_400 * 1000,
                display_id: "display1".into(),
                app_name: None,
                app_bundle_id: None,
                window_title: None,
                image_path: dir
                    .path()
                    .join("never_stop_aged.heif")
                    .to_string_lossy()
                    .into_owned(),
                ocr_text: None,
                phash: None,
                resolution: None,
                media_offset_ms: None,
                ocr_still_path: None,
                ocr_skipped: false,
            })
            .await
            .unwrap();

        let stats = storage
            .run_cleanup(crate::test_support::trusted_reading(&storage).await)
            .await
            .unwrap();

        assert_eq!(stats.screenshots_deleted, 1);
        assert_eq!(
            stats.outcome,
            CleanupOutcome::Completed,
            "the delegating predicate must never report a stop"
        );
        assert!(
            !has_screenshot(&storage, aged_id),
            "the expired row must be gone from the table, not merely counted"
        );
    }

    #[tokio::test]
    async fn set_config_rejects_an_out_of_range_retention() {
        let dir = tempdir().unwrap();
        let config = StorageConfig {
            base_dir: dir.path().to_path_buf(),
            pool_size: 2,
        };
        let storage = Storage::open(config).await.unwrap();

        // `retention_days` is SEEDED at 30 by migration 001, so the key always
        // exists after `open`. A rejected write must leave that prior value
        // intact — asserting `None` here would be wrong, and would pass only if
        // the guard had also wiped the row.
        assert_eq!(
            storage.get_config("retention_days").await.unwrap(),
            Some("30".to_string()),
            "sanity: the seeded default is what a rejected write must preserve"
        );

        // Above the bound: rejected, and — the half that matters — not stored.
        // A guard that returned Err after writing would pass an error-only
        // assertion while leaving the bad value in the table.
        // Assert on the message, not just `is_err`: three structurally different
        // rejections would otherwise all be satisfied by a single overly-broad
        // guard that refused every `retention_days` write.
        let too_big = (retention::MAX_RETENTION_DAYS + 1).to_string();
        let err = storage
            .set_config("retention_days", &too_big)
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("exceeds maximum"), "wrong clause fired: {err}");
        assert_eq!(
            storage.get_config("retention_days").await.unwrap(),
            Some("30".to_string()),
            "a rejected value must not overwrite the stored one"
        );

        // Negative is a separate clause from the upper bound — relax one and
        // only its own case fails.
        let err = storage
            .set_config("retention_days", "-1")
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("non-negative"), "wrong clause fired: {err}");

        // Unparseable, rather than stored as a string every later read must cope
        // with.
        let err = storage
            .set_config("retention_days", "soon")
            .await
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("invalid retention_days value"),
            "wrong clause fired: {err}"
        );

        // The bound itself is valid, and 0 stays valid — it means "keep
        // forever", a legitimate setting rather than an error.
        assert!(
            storage
                .set_config("retention_days", &retention::MAX_RETENTION_DAYS.to_string())
                .await
                .is_ok()
        );
        assert!(storage.set_config("retention_days", "0").await.is_ok());
        assert_eq!(
            storage.get_config("retention_days").await.unwrap(),
            Some("0".to_string()),
            "an accepted value must actually be stored"
        );
    }

    fn days(value: u32) -> chronicle_ipc::Retention {
        chronicle_ipc::Retention::Days { value }
    }

    #[tokio::test]
    async fn a_longer_or_equal_period_is_stored_without_asking() {
        use chronicle_ipc::Retention::Disabled;
        for (stored, wanted, expect) in [
            ("30", 90, days(90)),
            ("30", 30, days(30)),
            ("30", 0, Disabled),
            ("0", 0, Disabled),
            // Nothing is deleted under a refused value either.
            ("soon", 0, Disabled),
        ] {
            let dir = tempdir().unwrap();
            let storage = open_storage(dir.path()).await;
            seed_config(&storage, "retention_days", stored);

            let change = storage.set_retention(wanted, false).await.unwrap();

            assert_eq!(change, RetentionChange::Stored(expect), "{stored}");
            assert_eq!(
                storage.get_config("retention_days").await.unwrap(),
                Some(wanted.to_string())
            );
        }
    }

    #[tokio::test]
    async fn a_shorter_period_is_stored_only_once_confirmed() {
        for (stored, current) in [
            ("30", days(30)),
            ("0", chronicle_ipc::Retention::Disabled),
            ("soon", chronicle_ipc::Retention::Invalid),
        ] {
            let dir = tempdir().unwrap();
            let storage = open_storage(dir.path()).await;
            seed_config(&storage, "retention_days", stored);
            seed_one_expired_row_per_table(&storage, dir.path()).await;
            seed_aged_shots(&storage, 10, 2);
            seed_aged_shots(&storage, 1, 4);

            let before = chrono::Utc::now().timestamp_millis();
            let change = storage.set_retention(7, false).await.unwrap();

            let RetentionChange::NeedsConfirmation {
                stored: kept,
                screenshots,
                audio_segments,
                cutoff_ms,
            } = change
            else {
                panic!("{stored}: expected a question, got {change:?}");
            };
            assert_eq!(kept, current);
            assert_eq!((screenshots, audio_segments), (3, 1), "{stored}");
            assert!(cutoff_ms >= before - 7 * 86_400_000, "{stored}");
            assert!(cutoff_ms <= chrono::Utc::now().timestamp_millis() - 7 * 86_400_000);
            assert_eq!(
                storage.get_config("retention_days").await.unwrap(),
                Some(stored.to_string()),
                "asking stores nothing"
            );

            let change = storage.set_retention(7, true).await.unwrap();
            assert_eq!(change, RetentionChange::Stored(days(7)));
            assert_eq!(storage.retention().await.unwrap(), days(7));
            let stats = storage
                .run_cleanup(crate::test_support::trusted_reading(&storage).await)
                .await
                .unwrap();
            assert_eq!(
                (stats.screenshots_deleted, stats.audio_segments_deleted),
                (3, 1),
                "cleanup deletes what the question counted"
            );
        }
    }

    /// Another writer holds an uncommitted change to forever. Comparing with
    /// the 7 days that a plain read still shows would store 30 unasked.
    #[tokio::test]
    async fn a_change_in_progress_is_compared_against_not_overwritten() {
        let dir = tempdir().unwrap();
        let storage = open_storage(dir.path()).await;
        seed_config(&storage, "retention_days", "7");
        let other = rusqlite::Connection::open(dir.path().join("chronicle.db")).unwrap();
        other
            .execute_batch(&format!("BEGIN IMMEDIATE; {}", set_to("0")))
            .unwrap();
        let commit = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(400));
            other.execute_batch("COMMIT").unwrap();
        });

        let change = storage.set_retention(30, false).await.unwrap();
        commit.join().unwrap();

        assert!(
            matches!(
                change,
                RetentionChange::NeedsConfirmation {
                    stored: chronicle_ipc::Retention::Disabled,
                    ..
                }
            ),
            "{change:?}"
        );
        assert_eq!(
            storage.get_config("retention_days").await.unwrap(),
            Some("0".to_string())
        );
    }

    #[tokio::test]
    async fn an_absent_period_counts_as_the_default() {
        let dir = tempdir().unwrap();
        let storage = open_storage(dir.path()).await;
        storage
            .pool
            .get()
            .unwrap()
            .execute("DELETE FROM config WHERE key = 'retention_days'", [])
            .unwrap();

        let change = storage.set_retention(29, false).await.unwrap();
        assert!(matches!(change, RetentionChange::NeedsConfirmation { .. }));
        let change = storage.set_retention(30, false).await.unwrap();
        assert_eq!(change, RetentionChange::Stored(days(30)));
    }

    #[tokio::test]
    async fn an_invalid_period_is_refused_even_when_confirmed() {
        let dir = tempdir().unwrap();
        let storage = open_storage(dir.path()).await;

        for bad in [-1, retention::MAX_RETENTION_DAYS + 1, i64::MAX, i64::MIN] {
            assert!(storage.set_retention(bad, true).await.is_err(), "{bad}");
            assert_eq!(storage.retention().await.unwrap(), days(30), "{bad}");
        }
        let max = retention::MAX_RETENTION_DAYS;
        assert!(storage.set_retention(max, false).await.is_ok());
    }

    #[tokio::test]
    async fn set_config_does_not_validate_other_keys() {
        // The guard keys off the name. Every other key keeps the untyped
        // passthrough behaviour, so this must not become a general validator.
        let dir = tempdir().unwrap();
        let config = StorageConfig {
            base_dir: dir.path().to_path_buf(),
            pool_size: 2,
        };
        let storage = Storage::open(config).await.unwrap();

        storage
            .set_config("some_other_key", "-99999")
            .await
            .unwrap();
        assert_eq!(
            storage.get_config("some_other_key").await.unwrap(),
            Some("-99999".to_string())
        );
    }

    #[tokio::test]
    async fn set_config_updates_value() {
        let dir = tempdir().unwrap();
        let config = StorageConfig {
            base_dir: dir.path().to_path_buf(),
            pool_size: 2,
        };
        let storage = Storage::open(config).await.unwrap();

        storage.set_config("retention_days", "60").await.unwrap();
        let value = storage.get_config("retention_days").await.unwrap();
        assert_eq!(value, Some("60".to_string()));
    }

    #[tokio::test]
    async fn get_config_returns_none_for_missing_key() {
        let dir = tempdir().unwrap();
        let config = StorageConfig {
            base_dir: dir.path().to_path_buf(),
            pool_size: 2,
        };
        let storage = Storage::open(config).await.unwrap();

        let value = storage.get_config("nonexistent_key").await.unwrap();
        assert_eq!(value, None);
    }

    #[tokio::test]
    async fn transcription_backlog_counts_an_untranscribed_segment() {
        let dir = tempdir().unwrap();
        let config = StorageConfig {
            base_dir: dir.path().to_path_buf(),
            pool_size: 2,
        };
        let storage = Storage::open(config).await.unwrap();
        assert_eq!(
            storage.transcription_backlog().await.unwrap(),
            PendingAudio::default()
        );
        storage
            .insert_audio_segment(AudioSegmentMetadata {
                start_timestamp: 1_000,
                end_timestamp: 31_000,
                source: "mic".into(),
                audio_path: "/data/audio.opus".into(),
                transcript: None,
                whisper_model: None,
                language: None,
            })
            .await
            .unwrap();
        assert_eq!(
            storage.transcription_backlog().await.unwrap(),
            PendingAudio {
                segments: 1,
                audio_ms: 30_000
            }
        );
    }

    #[tokio::test]
    async fn status_returns_correct_counts() {
        let dir = tempdir().unwrap();
        let config = StorageConfig {
            base_dir: dir.path().to_path_buf(),
            pool_size: 2,
        };
        let storage = Storage::open(config).await.unwrap();

        let screenshot_meta = ScreenshotMetadata {
            timestamp: 1_700_000_000_000,
            display_id: "display1".into(),
            app_name: None,
            app_bundle_id: None,
            window_title: None,
            image_path: "/data/shot.heif".into(),
            ocr_text: None,
            phash: None,
            resolution: None,
            media_offset_ms: None,
            ocr_still_path: None,
            ocr_skipped: false,
        };
        storage.insert_screenshot(screenshot_meta).await.unwrap();

        let audio_meta = AudioSegmentMetadata {
            start_timestamp: 1_700_000_010_000,
            end_timestamp: 1_700_000_040_000,
            source: "mic".into(),
            audio_path: "/data/audio.opus".into(),
            transcript: None,
            whisper_model: None,
            language: None,
        };
        storage.insert_audio_segment(audio_meta).await.unwrap();

        let status = storage.status().await.unwrap();
        assert_eq!(status.screenshot_count, 1);
        assert_eq!(status.audio_segment_count, 1);
        assert!(status.db_size_bytes > 0);
        // oldest_entry should be the screenshot's timestamp (earlier)
        assert_eq!(status.oldest_entry, Some(1_700_000_000_000));
    }

    #[tokio::test]
    async fn base_dir_returns_configured_path() {
        let dir = tempdir().unwrap();
        let config = StorageConfig {
            base_dir: dir.path().to_path_buf(),
            pool_size: 2,
        };
        let storage = Storage::open(config).await.unwrap();
        assert_eq!(storage.base_dir(), dir.path());
    }

    #[tokio::test]
    async fn media_manager_returns_base_dir() {
        let dir = tempdir().unwrap();
        let config = StorageConfig {
            base_dir: dir.path().to_path_buf(),
            pool_size: 2,
        };
        let storage = Storage::open(config).await.unwrap();
        assert_eq!(storage.media_manager().base_dir(), dir.path());
    }

    #[tokio::test]
    async fn status_on_empty_db() {
        let dir = tempdir().unwrap();
        let config = StorageConfig {
            base_dir: dir.path().to_path_buf(),
            pool_size: 2,
        };
        let storage = Storage::open(config).await.unwrap();

        let status = storage.status().await.unwrap();
        assert_eq!(status.screenshot_count, 0);
        assert_eq!(status.audio_segment_count, 0);
        assert_eq!(status.oldest_entry, None);
    }

    #[tokio::test]
    async fn sweep_orphans_removes_untracked_files_on_startup() {
        let dir = tempdir().unwrap();
        let config = StorageConfig {
            base_dir: dir.path().to_path_buf(),
            pool_size: 2,
        };
        let storage = Storage::open(config).await.unwrap();

        // Stored the way capture does it, so the folder rule and the rows both
        // protect them.
        let mut tracked_paths = Vec::new();
        for i in 0..3 {
            let timestamp = 1_700_000_000_000 + i;
            let tracked_path = storage
                .allocate_screenshot_path(timestamp, "display1")
                .await
                .unwrap();
            std::fs::write(&tracked_path, b"tracked data").unwrap();
            storage
                .insert_screenshot(ScreenshotMetadata {
                    timestamp,
                    display_id: "display1".into(),
                    app_name: None,
                    app_bundle_id: None,
                    window_title: None,
                    image_path: tracked_path.to_string_lossy().into_owned(),
                    ocr_text: None,
                    phash: None,
                    resolution: None,
                    media_offset_ms: None,
                    ocr_still_path: None,
                    ocr_skipped: false,
                })
                .await
                .unwrap();
            tracked_paths.push(tracked_path);
        }

        // Simulate a crash: create an orphan file in the screenshots directory
        let orphan_dir = dir.path().join("screenshots/2026/03/21");
        std::fs::create_dir_all(&orphan_dir).unwrap();
        let orphan_file = orphan_dir.join("999_orphan.heif");
        std::fs::write(&orphan_file, b"orphan data").unwrap();
        backdate(&orphan_file);
        assert!(orphan_file.exists());

        // Run sweep (what startup would do)
        let stats = storage
            .sweep_orphans(
                never(),
                crate::test_support::trusted_reading(&storage).await,
            )
            .await
            .unwrap();
        assert!(stats.bytes_freed > 0, "should have freed orphan bytes");
        assert!(!orphan_file.exists(), "orphan file should be deleted");
        for tracked_path in &tracked_paths {
            assert!(
                tracked_path.exists(),
                "a screenshot with a DB row must survive the sweep: {}",
                tracked_path.display()
            );
        }
        assert_eq!(
            stats.bytes_freed,
            b"orphan data".len() as u64,
            "only the orphan's bytes should be freed, not the tracked file's"
        );
    }

    /// Capture writes a file before its row, and ImageIO writes a hidden file
    /// before that one.
    #[tokio::test]
    async fn a_sweep_keeps_what_capture_is_writing() {
        let dir = tempdir().unwrap();
        let storage = open_in(&dir).await;
        let picture = storage.allocate_screenshot_path(1_000, "1").await.unwrap();
        let sound = storage.allocate_audio_path(1_000, "mic").await.unwrap();
        let hidden = picture.with_file_name(".1000_1.heif-q6CHDq");
        for path in [&picture, &sound, &hidden] {
            std::fs::write(path, b"new").unwrap();
            let file = std::fs::File::options().write(true).open(path).unwrap();
            file.set_modified(std::time::UNIX_EPOCH).unwrap();
        }

        storage
            .sweep_orphans(
                never(),
                crate::test_support::trusted_reading(&storage).await,
            )
            .await
            .unwrap();
        for path in [&picture, &sound, &hidden] {
            assert!(path.exists(), "{}", path.display());
        }
    }

    /// Sets a file's modification time an hour back, as an orphan left by an
    /// earlier run would be. The sweep keeps files newer than the trusted present.
    fn backdate(path: &std::path::Path) {
        std::fs::File::options()
            .write(true)
            .open(path)
            .unwrap()
            .set_modified(std::time::SystemTime::now() - std::time::Duration::from_secs(3600))
            .unwrap();
    }

    #[tokio::test]
    async fn a_sweep_that_deletes_leads_to_a_new_walk() {
        let dir = tempdir().unwrap();
        let storage = open_in(&dir).await;
        let folder = dir.path().join("audio/2020/01/01");
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::write(folder.join("1_mic.opus"), [0u8; 50]).unwrap();
        backdate(&folder.join("1_mic.opus"));
        assert_eq!(media_bytes(&storage).await, 50);

        storage
            .sweep_orphans(
                never(),
                crate::test_support::trusted_reading(&storage).await,
            )
            .await
            .unwrap();
        storage.refresh_media_total().await;
        assert_eq!(media_bytes(&storage).await, 0);
    }

    #[tokio::test]
    async fn get_audio_segment_opt_returns_the_row_or_none() {
        let dir = tempdir().unwrap();
        let storage = Storage::open(StorageConfig {
            base_dir: dir.path().to_path_buf(),
            pool_size: 1,
        })
        .await
        .unwrap();
        let id = storage
            .insert_audio_segment(crate::models::AudioSegmentMetadata {
                start_timestamp: 1_700_000_000_000,
                end_timestamp: 1_700_000_030_000,
                source: "system".into(),
                audio_path: "/data/audio/seg.opus".into(),
                transcript: Some("hello".into()),
                whisper_model: Some("base".into()),
                language: Some("en".into()),
            })
            .await
            .unwrap();

        let seg = storage
            .get_audio_segment_opt(id)
            .await
            .unwrap()
            .expect("the inserted row");
        assert_eq!(seg.id, id);
        assert_eq!(seg.start_timestamp, 1_700_000_000_000);
        assert_eq!(seg.transcript.as_deref(), Some("hello"));
        assert!(
            storage
                .get_audio_segment_opt(id + 1)
                .await
                .unwrap()
                .is_none()
        );
    }

    async fn open_in(dir: &tempfile::TempDir) -> Storage {
        Storage::open(StorageConfig {
            base_dir: dir.path().to_path_buf(),
            pool_size: 2,
        })
        .await
        .unwrap()
    }

    fn never() -> StopSignal {
        Arc::new(|| false)
    }

    async fn media_bytes(storage: &Storage) -> u64 {
        let status = storage.status().await.unwrap();
        status.total_disk_usage_bytes - status.db_size_bytes
    }

    /// Write a picture of `len` bytes, with no row for it.
    async fn write_picture(storage: &Storage, timestamp: i64, len: usize) -> PathBuf {
        let path = storage
            .allocate_screenshot_path(timestamp, "1")
            .await
            .unwrap();
        std::fs::write(&path, vec![0u8; len]).unwrap();
        path
    }

    #[tokio::test]
    async fn a_second_status_does_not_walk_the_media_folders() {
        let dir = tempdir().unwrap();
        let storage = open_in(&dir).await;
        write_picture(&storage, 1_000, 100).await;
        assert_eq!(media_bytes(&storage).await, 100);

        // No insert reports this file, so only a walk could find it.
        write_picture(&storage, 2_000, 50).await;
        assert_eq!(media_bytes(&storage).await, 100);
    }

    async fn insert_picture(storage: &Storage, timestamp: i64, path: &Path) {
        storage
            .insert_screenshot(ScreenshotMetadata {
                timestamp,
                display_id: "1".into(),
                app_name: None,
                app_bundle_id: None,
                window_title: None,
                image_path: path.to_string_lossy().into_owned(),
                ocr_text: None,
                phash: None,
                resolution: None,
                media_offset_ms: None,
                ocr_still_path: None,
                ocr_skipped: false,
            })
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn an_insert_adds_its_file_to_the_disk_use() {
        let dir = tempdir().unwrap();
        let storage = open_in(&dir).await;
        assert_eq!(media_bytes(&storage).await, 0);

        let picture = write_picture(&storage, 1_000, 100).await;
        insert_picture(&storage, 1_000, &picture).await;
        assert_eq!(media_bytes(&storage).await, 100);

        let sound = storage.allocate_audio_path(2_000, "mic").await.unwrap();
        std::fs::write(&sound, [0u8; 30]).unwrap();
        storage
            .insert_audio_segment(AudioSegmentMetadata {
                start_timestamp: 2_000,
                end_timestamp: 3_000,
                source: "mic".into(),
                audio_path: sound.to_string_lossy().into_owned(),
                transcript: None,
                whisper_model: None,
                language: None,
            })
            .await
            .unwrap();
        assert_eq!(media_bytes(&storage).await, 130);

        insert_picture(&storage, 4_000, Path::new("/no/such/file")).await;
        assert_eq!(media_bytes(&storage).await, 130);
    }

    /// A video row naming `video`, with `still` as its temporary still.
    async fn insert_video_row(
        storage: &Storage,
        timestamp: i64,
        video: &Path,
        still: Option<&Path>,
    ) -> i64 {
        storage
            .insert_screenshot(ScreenshotMetadata {
                timestamp,
                display_id: "1".into(),
                app_name: None,
                app_bundle_id: None,
                window_title: None,
                image_path: video.to_string_lossy().into_owned(),
                ocr_text: None,
                phash: None,
                resolution: None,
                media_offset_ms: Some(timestamp),
                ocr_still_path: still.map(|s| s.to_string_lossy().into_owned()),
                ocr_skipped: still.is_none(),
            })
            .await
            .unwrap()
    }

    /// Design section 1.8: a growing video counts once.
    #[tokio::test]
    async fn a_growing_video_counts_its_growth_once() {
        let dir = tempdir().unwrap();
        let storage = open_in(&dir).await;
        assert_eq!(media_bytes(&storage).await, 0);
        let video = storage
            .media_manager()
            .allocate_path("screenshots", 1_000, "1", "mov")
            .unwrap();
        std::fs::write(&video, [0u8; 100]).unwrap();
        storage.add_media_bytes(100);
        for at in [0, 500, 1_000] {
            insert_video_row(&storage, at, &video, None).await;
        }
        assert_eq!(media_bytes(&storage).await, 100);

        std::fs::write(&video, [0u8; 250]).unwrap();
        storage.add_media_bytes(150);
        insert_video_row(&storage, 1_500, &video, None).await;
        assert_eq!(media_bytes(&storage).await, 250);
    }

    #[tokio::test]
    async fn a_temporary_still_counts_when_its_row_is_inserted() {
        let dir = tempdir().unwrap();
        let storage = open_in(&dir).await;
        assert_eq!(media_bytes(&storage).await, 0);
        let video = storage
            .media_manager()
            .allocate_path("screenshots", 1_000, "1", "mov")
            .unwrap();
        std::fs::write(&video, [0u8; 100]).unwrap();
        let still = write_picture(&storage, 1_000, 40).await;
        insert_video_row(&storage, 1_000, &video, Some(&still)).await;
        assert_eq!(
            media_bytes(&storage).await,
            40,
            "the video counts by its growth"
        );
    }

    #[tokio::test]
    async fn a_cleanup_takes_what_it_freed_off_the_total_at_once() {
        let dir = tempdir().unwrap();
        let storage = open_in(&dir).await;
        let now = chrono::Utc::now().timestamp_millis();
        for (timestamp, len) in [(1_000, 100), (now, 7)] {
            let path = write_picture(&storage, timestamp, len).await;
            insert_picture(&storage, timestamp, &path).await;
        }
        assert_eq!(media_bytes(&storage).await, 107);
        storage
            .run_cleanup(crate::test_support::trusted_reading(&storage).await)
            .await
            .unwrap();
        assert_eq!(media_bytes(&storage).await, 7, "before any walk");
    }

    #[tokio::test]
    async fn a_still_goes_only_once_no_row_names_it() {
        let dir = tempdir().unwrap();
        let storage = open_in(&dir).await;
        assert_eq!(media_bytes(&storage).await, 0);
        let video = storage
            .media_manager()
            .allocate_path("screenshots", 1_000, "1", "mov")
            .unwrap();
        std::fs::write(&video, [0u8; 100]).unwrap();
        let still = write_picture(&storage, 1_000, 40).await;
        let row = insert_video_row(&storage, 1_000, &video, Some(&still)).await;
        let picture = write_picture(&storage, 2_000, 60).await;
        insert_picture(&storage, 2_000, &picture).await;
        assert_eq!(media_bytes(&storage).await, 100);

        assert_eq!(storage.delete_ocr_still(&still).await.unwrap(), 0);
        assert_eq!(storage.delete_ocr_still(&picture).await.unwrap(), 0);
        assert!(still.exists() && picture.exists());

        let write = storage
            .complete_ocr(row, &still, "kettle".into())
            .await
            .unwrap();
        let cleared = write.into_cleared_still().unwrap();
        assert_eq!(storage.delete_ocr_still(&cleared).await.unwrap(), 40);
        assert!(!still.exists());
        assert!(video.exists());
        assert_eq!(
            media_bytes(&storage).await,
            60,
            "after OCR deleted the still"
        );
    }

    #[tokio::test]
    async fn the_disk_use_drops_at_the_first_refresh_after_a_cleanup() {
        let dir = tempdir().unwrap();
        let storage = open_in(&dir).await;
        let now = chrono::Utc::now().timestamp_millis();
        for (timestamp, len) in [(1_000, 100), (now, 7)] {
            let path = write_picture(&storage, timestamp, len).await;
            insert_picture(&storage, timestamp, &path).await;
        }
        assert_eq!(media_bytes(&storage).await, 107);

        storage.refresh_media_total().await;
        write_picture(&storage, now + 1, 50).await;
        storage.refresh_media_total().await;
        assert_eq!(media_bytes(&storage).await, 107, "nothing was stale");

        storage
            .run_cleanup(crate::test_support::trusted_reading(&storage).await)
            .await
            .unwrap();
        storage.refresh_media_total().await;
        assert_eq!(media_bytes(&storage).await, 57);
    }

    #[tokio::test]
    async fn a_cleanup_whose_caller_gave_up_leads_to_a_new_walk() {
        let dir = tempdir().unwrap();
        let storage = Arc::new(open_in(&dir).await);
        assert_eq!(media_bytes(&storage).await, 0);
        let (started_tx, started) = std::sync::mpsc::channel();
        let (finish, finish_rx) = std::sync::mpsc::channel::<()>();
        let finish_rx = Mutex::new(finish_rx);
        let stop: StopSignal = Arc::new(move || {
            started_tx.send(()).ok();
            finish_rx.lock().unwrap().recv().ok();
            true
        });
        let run = tokio::spawn({
            let storage = Arc::clone(&storage);
            async move {
                storage
                    .run_cleanup_interruptible(
                        stop,
                        crate::test_support::trusted_reading(&storage).await,
                    )
                    .await
            }
        });
        tokio::task::spawn_blocking(move || started.recv().unwrap())
            .await
            .unwrap();
        run.abort();
        assert!(run.await.unwrap_err().is_cancelled());
        // Uses up a mark made when the caller gave up, which is too early.
        storage.refresh_media_total().await;
        write_picture(&storage, 1_000, 50).await;
        drop(finish);

        for _ in 0..500 {
            storage.refresh_media_total().await;
            if media_bytes(&storage).await == 50 {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        panic!("the total was never marked stale");
    }

    #[tokio::test]
    async fn a_failed_cleanup_also_leads_to_a_new_walk() {
        let dir = tempdir().unwrap();
        let storage = open_in(&dir).await;
        assert_eq!(media_bytes(&storage).await, 0);
        write_picture(&storage, 1_000, 50).await;
        let reading = crate::test_support::trusted_reading(&storage).await;
        storage
            .pool
            .get()
            .unwrap()
            .execute_batch("ALTER TABLE config RENAME TO config_away")
            .unwrap();
        assert!(storage.run_cleanup(reading).await.is_err());

        storage.refresh_media_total().await;
        assert_eq!(media_bytes(&storage).await, 50);
    }

    #[tokio::test]
    async fn a_restart_reports_the_saved_disk_use_until_it_walks() {
        let dir = tempdir().unwrap();
        let storage = open_in(&dir).await;
        write_picture(&storage, 1_000, 100).await;
        assert_eq!(media_bytes(&storage).await, 100);
        write_picture(&storage, 2_000, 50).await;
        drop(storage);

        let storage = open_in(&dir).await;
        assert_eq!(media_bytes(&storage).await, 100, "the saved total");
        storage.refresh_media_total().await;
        assert_eq!(media_bytes(&storage).await, 150);
    }

    #[tokio::test]
    async fn a_saved_total_that_is_zero_or_unreadable_is_measured_again() {
        for saved in ["0", "-1", "lots"] {
            let dir = tempdir().unwrap();
            let storage = open_in(&dir).await;
            storage.set_config(MEDIA_BYTES_KEY, saved).await.unwrap();
            write_picture(&storage, 1_000, 100).await;
            assert_eq!(media_bytes(&storage).await, 100, "{saved}");
        }
    }

    #[tokio::test]
    async fn status_handles_metadata_errors_gracefully() {
        let dir = tempdir().unwrap();
        let config = StorageConfig {
            base_dir: dir.path().to_path_buf(),
            pool_size: 2,
        };
        let storage = Storage::open(config).await.unwrap();

        // Delete the database file and its sidecars to simulate metadata read failure
        let db_path = dir.path().join("chronicle.db");
        std::fs::remove_file(&db_path).unwrap();
        let _ = std::fs::remove_file(db_path.with_extension("db-wal"));
        let _ = std::fs::remove_file(db_path.with_extension("db-shm"));

        // status() should still succeed (returning 0 for unreadable fields)
        let status = storage.status().await.unwrap();
        assert_eq!(
            status.db_size_bytes, 0,
            "should report 0 for missing db file"
        );
    }

    use crate::trusted_clock::{ClockReading, ClockState, STATE_KEY};

    const DAY_MS: i64 = 86_400_000;

    fn wall_now() -> i64 {
        chrono::Utc::now().timestamp_millis()
    }

    fn at(wall_ms: i64, mono_ms: i64, boot: &str) -> ClockReading {
        ClockReading {
            wall_ms,
            mono_ms: Some(mono_ms),
            boot: Some(boot.into()),
        }
    }

    fn save_state(storage: &Storage, state: &ClockState) {
        seed_config(storage, STATE_KEY, &state.to_json().unwrap());
    }

    fn state_row(storage: &Storage) -> Option<String> {
        let conn = storage.pool.get().unwrap();
        conn.query_row(
            "SELECT value FROM config WHERE key = ?1",
            [STATE_KEY],
            |r| r.get(0),
        )
        .ok()
    }

    /// One screenshot row with a file, at `ts`.
    fn shot_at(storage: &Storage, ts: i64) -> i64 {
        let dir = storage.base_dir().join("screenshots");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(format!("at-{ts}.heif"));
        std::fs::write(&path, b"x").unwrap();
        let conn = storage.pool.get().unwrap();
        conn.execute(
            "INSERT INTO screenshots (timestamp, display_id, image_path) VALUES (?1, 'd1', ?2)",
            rusqlite::params![ts, path.to_string_lossy()],
        )
        .unwrap();
        conn.last_insert_rowid()
    }

    /// The clock was right at `checkpoint` and then jumped to the present.
    fn jumped_from(storage: &Storage, checkpoint: i64) {
        save_state(
            storage,
            &ClockState::checkpoint(&at(checkpoint, 1_000, "a")),
        );
    }

    #[tokio::test]
    async fn a_jump_past_the_period_deletes_only_what_is_due_by_trusted_now() {
        let dir = tempdir().unwrap();
        let storage = open_in(&dir).await;
        let now = wall_now();
        let checkpoint = now - 60 * DAY_MS;
        jumped_from(&storage, checkpoint);
        let due = shot_at(&storage, checkpoint - 40 * DAY_MS);
        let not_due = shot_at(&storage, checkpoint - DAY_MS);

        let stats = storage.run_cleanup(at(now, 50, "b")).await.unwrap();

        assert_eq!(stats.trusted_now_ms, Some(now - 59 * DAY_MS));
        assert!(!has_screenshot(&storage, due));
        assert!(
            has_screenshot(&storage, not_due),
            "due only by the jumped clock"
        );
    }

    #[tokio::test]
    async fn a_new_boot_with_a_row_captured_under_the_jumped_clock_holds() {
        let dir = tempdir().unwrap();
        let storage = open_in(&dir).await;
        let now = wall_now();
        let checkpoint = now - 60 * DAY_MS;
        jumped_from(&storage, checkpoint);
        let not_due = shot_at(&storage, checkpoint - DAY_MS);
        let fresh = shot_at(&storage, now - 60_000);

        let stats = storage.run_cleanup(at(now, 50, "b")).await.unwrap();

        assert_eq!(stats.trusted_now_ms, Some(now - 59 * DAY_MS));
        assert!(has_screenshot(&storage, not_due));
        assert!(has_screenshot(&storage, fresh));
    }

    #[tokio::test]
    async fn a_hold_survives_a_restart() {
        let dir = tempdir().unwrap();
        let storage = open_in(&dir).await;
        let now = wall_now();
        let checkpoint = now - 60 * DAY_MS;
        jumped_from(&storage, checkpoint);
        let not_due = shot_at(&storage, checkpoint - DAY_MS);
        storage.run_cleanup(at(now, 50, "b")).await.unwrap();

        let later = wall_now();
        let stats = storage
            .run_cleanup(at(later, 50 + (later - now), "b"))
            .await
            .unwrap();

        assert_eq!(stats.trusted_now_ms, Some(later - 59 * DAY_MS));
        assert!(has_screenshot(&storage, not_due));
        let saved = crate::trusted_clock::parse_state(state_row(&storage).as_deref());
        assert!(
            matches!(saved, crate::trusted_clock::Stored::Valid(s) if s.doubt_ms == 59 * DAY_MS)
        );
    }

    /// An upgrade start with the clock 60 days ahead. `fresh` stands for a captured row.
    async fn upgrade_start_with_a_jumped_clock(corrupt: bool) {
        let dir = tempdir().unwrap();
        let storage = open_in(&dir).await;
        if corrupt {
            seed_config(&storage, STATE_KEY, "not json");
        }
        let now = wall_now();
        let real = now - 60 * DAY_MS;
        let due = shot_at(&storage, real - 40 * DAY_MS);
        let not_due = shot_at(&storage, real - DAY_MS);

        assert!(storage.seed_clock_state(at(now, 50, "b")).await.unwrap());
        let fresh = shot_at(&storage, now - 1_000);
        let stats = storage
            .run_cleanup(at(now + 1_000, 1_050, "b"))
            .await
            .unwrap();

        assert_eq!(stats.trusted_now_ms, Some(now + 1_000 - 60 * DAY_MS));
        assert!(!has_screenshot(&storage, due));
        assert!(
            has_screenshot(&storage, not_due),
            "one day old in real time"
        );
        assert!(has_screenshot(&storage, fresh));
    }

    #[tokio::test]
    async fn a_seed_before_capture_holds_a_missing_state_upgrade() {
        upgrade_start_with_a_jumped_clock(false).await;
    }

    #[tokio::test]
    async fn a_seed_before_capture_holds_a_corrupt_state_upgrade() {
        upgrade_start_with_a_jumped_clock(true).await;
    }

    #[tokio::test]
    async fn a_seeded_first_run_matches_an_unseeded_one() {
        let now = wall_now();
        let reading = at(now, 50, "b");
        let mut results = Vec::new();
        for seed in [true, false] {
            let dir = tempdir().unwrap();
            let storage = open_in(&dir).await;
            shot_at(&storage, now - 61 * DAY_MS);
            if seed {
                storage.seed_clock_state(reading.clone()).await.unwrap();
            }
            let stats = storage.run_cleanup(reading.clone()).await.unwrap();
            results.push((stats.trusted_now_ms, state_row(&storage)));
        }
        assert_eq!(results[0], results[1]);
        assert_eq!(results[0].0, Some(now - 60 * DAY_MS));
    }

    #[tokio::test]
    async fn a_seed_leaves_a_valid_state_alone() {
        let dir = tempdir().unwrap();
        let storage = open_in(&dir).await;
        let now = wall_now();
        jumped_from(&storage, now - 60 * DAY_MS);
        let before = state_row(&storage);

        assert!(!storage.seed_clock_state(at(now, 50, "b")).await.unwrap());
        assert_eq!(state_row(&storage), before);
    }

    #[tokio::test]
    async fn a_seed_writes_nothing_without_a_period() {
        for setting in ["0", "abc"] {
            let dir = tempdir().unwrap();
            let storage = open_in(&dir).await;
            seed_config(&storage, "retention_days", setting);

            let wrote = storage.seed_clock_state(at(wall_now(), 50, "b")).await;
            assert!(!wrote.unwrap(), "{setting}");
            assert_eq!(state_row(&storage), None, "{setting}");
        }
    }

    #[tokio::test]
    async fn a_period_set_after_a_keep_forever_start_holds_from_the_seed() {
        let dir = tempdir().unwrap();
        let storage = open_in(&dir).await;
        seed_config(&storage, "retention_days", "0");
        let now = wall_now();
        let old_newest = now - 61 * DAY_MS;
        let not_due = shot_at(&storage, old_newest);

        assert!(!storage.seed_clock_state(at(now, 50, "b")).await.unwrap());
        assert_eq!(state_row(&storage), None, "Keep Forever writes nothing");
        let fresh = shot_at(&storage, now - 1_000);
        seed_config(&storage, "retention_days", "30");
        let stats = storage.run_cleanup(at(now, 50, "b")).await.unwrap();

        assert_eq!(stats.trusted_now_ms, Some(old_newest + DAY_MS));
        assert!(
            has_screenshot(&storage, not_due),
            "one day old in real time"
        );
        assert!(has_screenshot(&storage, fresh));
    }

    #[tokio::test]
    async fn a_long_keep_forever_uptime_reads_no_doubt_in_the_sweep() {
        let dir = tempdir().unwrap();
        let storage = open_in(&dir).await;
        seed_config(&storage, "retention_days", "0");
        let now = wall_now();
        let start = now - 3 * DAY_MS;
        shot_at(&storage, start - 1_000);
        storage.seed_clock_state(at(start, 50, "b")).await.unwrap();
        let shots = storage.base_dir().join("screenshots");
        std::fs::create_dir_all(&shots).unwrap();
        let orphan = shots.join("after-the-start.heif");
        std::fs::write(&orphan, b"x").unwrap();
        backdate(&orphan);

        storage
            .sweep_orphans(Arc::new(|| false), at(now, 50 + 3 * DAY_MS, "b"))
            .await
            .unwrap();

        assert!(
            !orphan.exists(),
            "three days of agreeing uptime add no doubt"
        );
    }

    /// An orphan an hour old in the screenshots folder.
    fn hour_old_orphan(storage: &Storage) -> std::path::PathBuf {
        let shots = storage.base_dir().join("screenshots");
        std::fs::create_dir_all(&shots).unwrap();
        let orphan = shots.join("orphan.heif");
        std::fs::write(&orphan, b"x").unwrap();
        backdate(&orphan);
        orphan
    }

    #[tokio::test]
    async fn a_seed_from_a_failed_clock_read_is_not_kept() {
        let dir = tempdir().unwrap();
        let storage = open_in(&dir).await;
        seed_config(&storage, "retention_days", "0");
        let now = wall_now();
        let start = now - 3 * DAY_MS;
        shot_at(&storage, start - 1_000);
        let failed = ClockReading {
            wall_ms: start,
            mono_ms: None,
            boot: None,
        };
        storage.seed_clock_state(failed).await.unwrap();
        shot_at(&storage, now - 1_000);
        let orphan = hour_old_orphan(&storage);

        storage
            .sweep_orphans(Arc::new(|| false), at(now, 50 + 3 * DAY_MS, "b"))
            .await
            .unwrap();

        assert!(!orphan.exists(), "uptime is not read as doubt");
    }

    #[tokio::test]
    async fn the_seed_restores_a_hold_when_the_row_goes_corrupt() {
        let dir = tempdir().unwrap();
        let storage = open_in(&dir).await;
        let now = wall_now();
        let not_due = shot_at(&storage, now - 61 * DAY_MS);
        assert!(storage.seed_clock_state(at(now, 50, "b")).await.unwrap());
        seed_config(&storage, STATE_KEY, "not json");
        let fresh = shot_at(&storage, now - 1_000);

        let stats = storage
            .run_cleanup(at(now + 1_000, 1_050, "b"))
            .await
            .unwrap();

        assert_eq!(stats.trusted_now_ms, Some(now + 1_000 - 60 * DAY_MS));
        assert!(has_screenshot(&storage, not_due));
        assert!(has_screenshot(&storage, fresh));
    }

    #[tokio::test]
    async fn a_keep_forever_sweep_measures_from_the_seed_not_a_frozen_state() {
        let dir = tempdir().unwrap();
        let storage = open_in(&dir).await;
        seed_config(&storage, "retention_days", "0");
        let now = wall_now();
        let start = now - 3 * DAY_MS;
        jumped_from(&storage, start - 10 * DAY_MS);
        shot_at(&storage, start - 1_000);
        storage.seed_clock_state(at(start, 50, "b")).await.unwrap();
        let orphan = hour_old_orphan(&storage);

        storage
            .sweep_orphans(Arc::new(|| false), at(now, 50 + 3 * DAY_MS, "b"))
            .await
            .unwrap();

        assert!(!orphan.exists(), "measured from the seed in this boot");
    }

    #[tokio::test]
    async fn the_first_seed_of_a_start_is_the_one_kept() {
        let dir = tempdir().unwrap();
        let storage = open_in(&dir).await;
        seed_config(&storage, "retention_days", "0");
        let now = wall_now();
        let not_due = shot_at(&storage, now - 61 * DAY_MS);
        storage.seed_clock_state(at(now, 50, "b")).await.unwrap();
        shot_at(&storage, now - 1_000);
        storage
            .seed_clock_state(at(now + 1_000, 1_050, "b"))
            .await
            .unwrap();
        seed_config(&storage, "retention_days", "30");

        let stats = storage
            .run_cleanup(at(now + 1_000, 1_050, "b"))
            .await
            .unwrap();

        assert_eq!(stats.trusted_now_ms, Some(now + 1_000 - 60 * DAY_MS));
        assert!(has_screenshot(&storage, not_due));
    }

    #[tokio::test]
    async fn cleanup_reads_the_clock_under_its_write_lock() {
        let dir = tempdir().unwrap();
        let storage = open_in(&dir).await;
        let now = wall_now();
        save_state(
            &storage,
            &ClockState {
                doubt_ms: DAY_MS,
                ..ClockState::checkpoint(&at(now, 1_000, "a"))
            },
        );
        assert!(
            storage
                .refresh_clock_checkpoint(at(now + 5_000, 6_000, "a"))
                .await
                .unwrap()
        );
        let db = dir.path().join("chronicle.db");
        let locked = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let seen = Arc::clone(&locked);
        let reader = move || {
            let other = rusqlite::Connection::open(&db).unwrap();
            other.busy_timeout(std::time::Duration::ZERO).unwrap();
            let busy = other.execute_batch("BEGIN IMMEDIATE").is_err();
            seen.store(busy, std::sync::atomic::Ordering::SeqCst);
            at(now + 7_000, 8_000, "a")
        };

        storage.run_cleanup(reader).await.unwrap();

        assert!(locked.load(std::sync::atomic::Ordering::SeqCst));
        let crate::trusted_clock::Stored::Valid(saved) =
            crate::trusted_clock::parse_state(state_row(&storage).as_deref())
        else {
            panic!("no valid state saved");
        };
        assert_eq!(saved.mono_ms, Some(8_000));
        assert_eq!(saved.confirmed_ms, 7_000);
    }

    #[tokio::test]
    async fn the_accepting_run_deletes_by_the_wall_clock() {
        let dir = tempdir().unwrap();
        let storage = open_in(&dir).await;
        let now = wall_now();
        save_state(
            &storage,
            &ClockState {
                doubt_ms: 59 * DAY_MS,
                confirmed_ms: crate::trusted_clock::CONFIRM_MS - 1_000,
                ..ClockState::checkpoint(&at(now - 1_000, 1_000, "a"))
            },
        );
        let due = shot_at(&storage, now - 31 * DAY_MS);
        let not_due = shot_at(&storage, now - 29 * DAY_MS);

        let stats = storage.run_cleanup(at(now, 2_000, "a")).await.unwrap();

        assert_eq!(stats.trusted_now_ms, Some(now));
        assert!(!has_screenshot(&storage, due));
        assert!(has_screenshot(&storage, not_due));
        let saved = crate::trusted_clock::parse_state(state_row(&storage).as_deref());
        assert!(matches!(saved, crate::trusted_clock::Stored::Valid(s) if s.doubt_ms == 0));
    }

    #[tokio::test]
    async fn keep_forever_with_a_live_hold_deletes_nothing_and_leaves_state() {
        for (stored, outcome) in [
            ("0", CleanupOutcome::Disabled),
            ("abc", CleanupOutcome::ConfigInvalid),
        ] {
            let dir = tempdir().unwrap();
            let storage = open_in(&dir).await;
            let now = wall_now();
            save_state(
                &storage,
                &ClockState {
                    doubt_ms: 5 * DAY_MS,
                    ..ClockState::checkpoint(&at(now, 1_000, "a"))
                },
            );
            let before = state_row(&storage);
            seed_config(&storage, "retention_days", stored);
            let old = shot_at(&storage, now - 400 * DAY_MS);

            let stats = storage
                .run_cleanup(at(now + 60_000, 61_000, "a"))
                .await
                .unwrap();

            assert_eq!(stats.outcome, outcome, "{stored}");
            assert_eq!(stats.trusted_now_ms, None, "{stored}");
            assert!(has_screenshot(&storage, old), "{stored}");
            assert_eq!(state_row(&storage), before, "{stored}");
        }
    }

    #[tokio::test]
    async fn a_state_write_failure_deletes_nothing_and_leaves_state() {
        let dir = tempdir().unwrap();
        let storage = open_in(&dir).await;
        let now = wall_now();
        save_state(&storage, &ClockState::checkpoint(&at(now, 1_000, "a")));
        let before = state_row(&storage);
        let due = shot_at(&storage, now - 40 * DAY_MS);
        storage
            .pool
            .get()
            .unwrap()
            .execute_batch(
                "CREATE TRIGGER refuse_clock_state BEFORE UPDATE ON config
                 WHEN NEW.key = 'trusted_clock'
                 BEGIN SELECT RAISE(ABORT, 'injected'); END;",
            )
            .unwrap();

        assert!(
            storage
                .run_cleanup(at(now + 60_000, 61_000, "a"))
                .await
                .is_err()
        );

        assert!(has_screenshot(&storage, due));
        assert_eq!(state_row(&storage), before);
    }

    #[tokio::test]
    async fn a_corrupt_state_takes_the_new_boot_rule() {
        let dir = tempdir().unwrap();
        let storage = open_in(&dir).await;
        let now = wall_now();
        let bad = ClockState {
            doubt_ms: -5,
            ..ClockState::checkpoint(&at(now, 1_000, "a"))
        };
        seed_config(&storage, STATE_KEY, &bad.to_json().unwrap());
        let newest = shot_at(&storage, now - 60 * DAY_MS);

        let stats = storage.run_cleanup(at(now, 50, "b")).await.unwrap();

        assert_eq!(stats.trusted_now_ms, Some(now - 59 * DAY_MS));
        assert!(has_screenshot(&storage, newest));
    }

    #[tokio::test]
    async fn hourly_refreshes_then_a_20h_reboot_gap_does_not_hold() {
        const HOUR: i64 = 3_600_000;
        let now = wall_now();
        let start = now - 25 * HOUR;
        for refreshed in [true, false] {
            let dir = tempdir().unwrap();
            let storage = open_in(&dir).await;
            save_state(&storage, &ClockState::checkpoint(&at(start, 1_000, "a")));
            if refreshed {
                for h in 1..=5 {
                    let r = at(start + h * HOUR, 1_000 + h * HOUR, "a");
                    assert!(storage.refresh_clock_checkpoint(r).await.unwrap());
                }
            }
            let stats = storage.run_cleanup(at(now, 50, "b")).await.unwrap();
            let expected = if refreshed { now } else { now - HOUR };
            assert_eq!(
                stats.trusted_now_ms,
                Some(expected),
                "refreshed: {refreshed}"
            );
        }
    }

    #[tokio::test]
    async fn a_step_between_refreshes_is_still_caught() {
        const HOUR: i64 = 3_600_000;
        let dir = tempdir().unwrap();
        let storage = open_in(&dir).await;
        let now = wall_now();
        let start = now - 10 * DAY_MS - 3 * HOUR;
        save_state(&storage, &ClockState::checkpoint(&at(start, 1_000, "a")));
        assert!(
            storage
                .refresh_clock_checkpoint(at(start + HOUR, 1_000 + HOUR, "a"))
                .await
                .unwrap()
        );
        let before_step = state_row(&storage);
        assert!(
            !storage
                .refresh_clock_checkpoint(at(now - HOUR, 1_000 + 2 * HOUR, "a"))
                .await
                .unwrap()
        );
        assert_eq!(
            state_row(&storage),
            before_step,
            "a refresh that sees a step writes nothing"
        );

        let stats = storage
            .run_cleanup(at(now, 1_000 + 3 * HOUR, "a"))
            .await
            .unwrap();

        assert_eq!(stats.trusted_now_ms, Some(now - 10 * DAY_MS));
    }

    #[tokio::test]
    async fn a_refresh_under_keep_forever_or_an_invalid_setting_writes_nothing() {
        const HOUR: i64 = 3_600_000;
        for stored in ["0", "abc"] {
            let dir = tempdir().unwrap();
            let storage = open_in(&dir).await;
            let now = wall_now();
            save_state(
                &storage,
                &ClockState {
                    doubt_ms: 5 * DAY_MS,
                    ..ClockState::checkpoint(&at(now - HOUR, 1_000, "a"))
                },
            );
            let before = state_row(&storage);
            seed_config(&storage, "retention_days", stored);

            let wrote = storage
                .refresh_clock_checkpoint(at(now, 1_000 + HOUR, "a"))
                .await
                .unwrap();

            assert!(!wrote, "{stored}");
            assert_eq!(state_row(&storage), before, "{stored}");
        }
    }

    #[tokio::test]
    async fn a_refresh_with_no_state_writes_nothing() {
        let dir = tempdir().unwrap();
        let storage = open_in(&dir).await;
        assert!(
            !storage
                .refresh_clock_checkpoint(at(wall_now(), 1_000, "a"))
                .await
                .unwrap()
        );
        assert_eq!(state_row(&storage), None);
    }

    #[tokio::test]
    async fn an_accepted_refresh_keeps_the_doubt_and_confirms_the_hour() {
        const HOUR: i64 = 3_600_000;
        let dir = tempdir().unwrap();
        let storage = open_in(&dir).await;
        let now = wall_now();
        let held = ClockState {
            doubt_ms: 5 * DAY_MS,
            confirmed_ms: 2 * HOUR,
            ..ClockState::checkpoint(&at(now - HOUR, 1_000, "a"))
        };
        save_state(&storage, &held);

        assert!(
            storage
                .refresh_clock_checkpoint(at(now, 1_000 + HOUR, "a"))
                .await
                .unwrap()
        );

        let crate::trusted_clock::Stored::Valid(saved) =
            crate::trusted_clock::parse_state(state_row(&storage).as_deref())
        else {
            panic!("the refreshed state must parse")
        };
        assert_eq!(
            (saved.wall_ms, saved.mono_ms),
            (now, Some(1_000 + HOUR)),
            "the checkpoint moved"
        );
        assert_eq!(
            (
                saved.doubt_ms,
                saved.confirmed_ms,
                saved.assess_boot.clone(),
                saved.assess_mono_ms
            ),
            (
                held.doubt_ms,
                held.confirmed_ms + HOUR,
                Some("a".to_owned()),
                Some(1_000 + HOUR)
            ),
            "the doubt stays, and the agreeing hour counts toward confirmation"
        );
        let stats = storage
            .run_cleanup(at(now + 1_000, 2_000 + HOUR, "a"))
            .await
            .unwrap();
        assert_eq!(stats.trusted_now_ms, Some(now + 1_000 - 5 * DAY_MS));
    }

    #[tokio::test]
    async fn a_refresh_leaves_a_corrupt_row_for_the_cleanup_run() {
        let dir = tempdir().unwrap();
        let storage = open_in(&dir).await;
        seed_config(&storage, STATE_KEY, "not json");
        assert!(
            !storage
                .refresh_clock_checkpoint(at(wall_now(), 1_000, "a"))
                .await
                .unwrap()
        );
        assert_eq!(state_row(&storage).as_deref(), Some("not json"));
    }

    #[tokio::test]
    async fn an_upgrade_start_sweeps_exactly_what_it_does_today() {
        let dir = tempdir().unwrap();
        let storage = open_in(&dir).await;
        let now = wall_now();
        shot_at(&storage, now - 1_000);
        let shots = storage.base_dir().join("screenshots");
        let orphan = shots.join("orphan.heif");
        std::fs::write(&orphan, b"x").unwrap();
        std::fs::File::options()
            .write(true)
            .open(&orphan)
            .unwrap()
            .set_modified(std::time::SystemTime::now() - std::time::Duration::from_secs(3600))
            .unwrap();

        let stats = storage
            .sweep_orphans(Arc::new(|| false), at(now, 1_000, "a"))
            .await
            .unwrap();

        assert!(stats.bytes_freed > 0);
        assert!(!orphan.exists());
        assert_eq!(state_row(&storage), None, "the sweep saves no clock state");
    }

    #[tokio::test]
    async fn the_storage_sweep_keeps_an_orphan_newer_than_a_held_present() {
        let dir = tempdir().unwrap();
        let storage = open_in(&dir).await;
        let now = wall_now();
        jumped_from(&storage, now - 10 * DAY_MS);
        let before = state_row(&storage);
        let shots = storage.base_dir().join("screenshots");
        std::fs::create_dir_all(&shots).unwrap();
        let orphan = shots.join("held.heif");
        std::fs::write(&orphan, b"x").unwrap();
        std::fs::File::options()
            .write(true)
            .open(&orphan)
            .unwrap()
            .set_modified(std::time::SystemTime::now() - std::time::Duration::from_secs(2 * 86_400))
            .unwrap();

        storage
            .sweep_orphans(Arc::new(|| false), at(now, 50, "b"))
            .await
            .unwrap();

        assert!(orphan.exists(), "newer than the held present");
        assert_eq!(
            state_row(&storage),
            before,
            "the sweep saves no clock state"
        );
    }

    #[tokio::test]
    async fn the_sweep_leaves_a_corrupt_row_for_the_cleanup_run() {
        let dir = tempdir().unwrap();
        let storage = open_in(&dir).await;
        seed_config(&storage, STATE_KEY, "not json");

        storage
            .sweep_orphans(Arc::new(|| false), at(wall_now(), 1_000, "a"))
            .await
            .unwrap();

        assert_eq!(state_row(&storage).as_deref(), Some("not json"));
    }

    #[tokio::test]
    async fn the_sweep_ignores_a_frozen_state_without_a_retention_period() {
        for (stored, swept) in [("0", true), ("abc", true), ("30", false)] {
            let dir = tempdir().unwrap();
            let storage = open_in(&dir).await;
            seed_config(&storage, "retention_days", stored);
            let now = wall_now();
            jumped_from(&storage, now - 10 * DAY_MS);
            let shots = storage.base_dir().join("screenshots");
            std::fs::create_dir_all(&shots).unwrap();
            let orphan = shots.join("after-the-checkpoint.heif");
            std::fs::write(&orphan, b"x").unwrap();
            backdate(&orphan);

            storage
                .sweep_orphans(Arc::new(|| false), at(now, 50, "b"))
                .await
                .unwrap();

            assert_eq!(!orphan.exists(), swept, "retention_days {stored}");
        }
    }
}
