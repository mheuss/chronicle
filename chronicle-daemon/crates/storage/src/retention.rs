use std::collections::HashSet;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use rusqlite::{Connection, Transaction, TransactionBehavior, params};

pub use chronicle_ipc::MAX_RETENTION_DAYS;
use chronicle_ipc::Retention;

use crate::StopSignal;
use crate::assistants::AssistPruneStats;
use crate::error::{Result, StorageError};
use crate::media::MediaManager;
use crate::models::{CleanupOutcome, CleanupStats};
use crate::trusted_clock::{self, Assessment, ClockReading, ClockState, ReadClock, Stored};

/// Rows picked per batch. A screenshot batch rounds up to whole files, so it
/// can delete more. Changing this invalidates `CLEANUP_GRACE` in
/// `chronicle-daemon/src/main.rs`, which is four times a measured batch at this
/// size, and the row counts quoted in the `measure_one_*` tests below. Nothing
/// gates that — re-run the measurements.
pub(crate) const CLEANUP_BATCH_SIZE: usize = 500;

/// The sleep between batches, so a waiting capture write or a change of period
/// gets the lock. SQLite's busy handler retries after at most 100 ms, and a
/// write that misses every gap for `busy_timeout` fails and loses its capture.
const BATCH_PAUSE: std::time::Duration = std::time::Duration::from_millis(170);
const _: () = assert!(BATCH_PAUSE.as_millis() > 100);

/// Descriptor for a media table's columns. Parameterizes generic cleanup/sweep.
struct MediaTable {
    table: &'static str,
    timestamp_col: &'static str,
    path_col: &'static str,
    subdir: &'static str,
}

const SCREENSHOT_TABLE: MediaTable = MediaTable {
    table: "screenshots",
    timestamp_col: "timestamp",
    path_col: "image_path",
    subdir: "screenshots",
};

const AUDIO_TABLE: MediaTable = MediaTable {
    table: "audio_segments",
    timestamp_col: "start_timestamp",
    path_col: "audio_path",
    subdir: "audio",
};

/// Timestamp before which records are expired, or an error if the window does
/// not fit in an `i64`.
///
/// Its error branch is unreachable in production, because every caller passes a
/// day count that `Retention::classify` or the `MAX_RETENTION_DAYS` check has
/// accepted. The arithmetic stays checked anyway, because a future caller
/// that skips the bound must not be able to turn a wrap into data loss. It is a
/// separate `fn` so that guard can be called — and therefore pinned — directly;
/// see
/// `compute_cutoff_rejects_a_window_that_overflows`.
pub(crate) fn compute_cutoff(now_millis: i64, retention_days: i64) -> Result<i64> {
    retention_days
        .checked_mul(86_400 * 1000)
        .and_then(|window| now_millis.checked_sub(window))
        .ok_or_else(|| {
            StorageError::Other(format!(
                "retention cutoff overflows i64: now_millis {now_millis}, \
                 retention_days {retention_days}"
            ))
        })
}

/// The stored `retention_days` value, exactly as written.
pub(crate) fn stored_setting(conn: &Connection) -> Result<Option<String>> {
    match conn.query_row(
        "SELECT value FROM config WHERE key = 'retention_days'",
        [],
        |row| row.get(0),
    ) {
        Ok(value) => Ok(Some(value)),
        Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
        Err(e) => Err(e.into()),
    }
}

/// True when `new` would let cleanup delete rows that `stored` keeps. Nothing
/// is deleted under `Invalid`, so it ranks with "keep forever".
pub(crate) fn is_shorter(new: Retention, stored: Retention) -> bool {
    fn kept_days(r: Retention) -> u64 {
        match r {
            Retention::Days { value } => u64::from(value),
            Retention::Disabled | Retention::Invalid => u64::MAX,
        }
    }
    kept_days(new) < kept_days(stored)
}

/// How many screenshots and audio segments are older than `cutoff`.
pub(crate) fn count_expired(conn: &Connection, cutoff: i64) -> Result<(u64, u64)> {
    let count = |sql: &str| conn.query_row(sql, [cutoff], |row| row.get::<_, i64>(0));
    let screenshots = count("SELECT COUNT(*) FROM screenshots WHERE timestamp < ?1")?;
    let audio = count("SELECT COUNT(*) FROM audio_segments WHERE start_timestamp < ?1")?;
    Ok((screenshots as u64, audio as u64))
}

/// The saved clock state as stored, with no log line.
fn stored_clock_state(conn: &Connection) -> Result<Stored> {
    let raw = match conn.query_row(
        "SELECT value FROM config WHERE key = ?1",
        [trusted_clock::STATE_KEY],
        |row| row.get::<_, String>(0),
    ) {
        Ok(value) => Some(value),
        Err(rusqlite::Error::QueryReturnedNoRows) => None,
        Err(e) => return Err(e.into()),
    };
    Ok(trusted_clock::parse_state(raw.as_deref()))
}

/// The newest timestamp in any table that cleanup deletes from.
fn newest_stamp(conn: &Connection) -> Result<Option<i64>> {
    Ok(conn.query_row(
        "SELECT MAX(t) FROM (
             SELECT MAX(timestamp) AS t FROM screenshots
             UNION ALL SELECT MAX(start_timestamp) FROM audio_segments
             UNION ALL SELECT MAX(end_timestamp) FROM capture_spans)",
        [],
        |row| row.get::<_, Option<i64>>(0),
    )?)
}

/// The trusted present for `reading`, saving and logging nothing. Without a retention period
/// it ignores the saved state, which would otherwise hold back newer orphans. With no usable
/// saved state it measures from `startup`, the seed's assessment.
pub(crate) fn assess_read_only(
    conn: &Connection,
    reading: &ClockReading,
    startup: Option<&ClockState>,
) -> Result<Assessment> {
    let has_period = matches!(
        Retention::from_stored(stored_setting(conn)?.as_deref()),
        Retention::Days { .. }
    );
    let prev = match stored_clock_state(conn)? {
        Stored::Valid(state) if has_period => Some(state),
        Stored::Valid(_) | Stored::Missing | Stored::Corrupt => startup.cloned(),
    };
    assess_from(conn, prev, reading)
}

fn assess_from(
    conn: &Connection,
    prev: Option<ClockState>,
    reading: &ClockReading,
) -> Result<Assessment> {
    let newest = if prev.is_none() {
        newest_stamp(conn)?
    } else {
        None
    };
    trusted_clock::assess(prev.as_ref(), reading, newest)
}

/// How a run's clock check ended.
pub(crate) enum RunStart {
    /// The state is saved, and the run may delete by this assessment.
    Ready(Assessment),
    /// The setting read under the lock keeps everything, so nothing was saved.
    Ended(Retention),
}

/// One write lock covers the clock reading, the setting read, the assessment
/// and the save. It commits before the first batch, so no delete can happen
/// without the hold saved. With no usable saved state it measures from `startup`.
pub(crate) fn begin_run(
    conn: &Connection,
    reading: impl ReadClock,
    startup: Option<&ClockState>,
) -> Result<RunStart> {
    let tx = Transaction::new_unchecked(conn, TransactionBehavior::Immediate)?;
    let reading = &reading.read_clock();
    let setting = Retention::from_stored(stored_setting(&tx)?.as_deref());
    if !matches!(setting, Retention::Days { .. }) {
        return Ok(RunStart::Ended(setting));
    }
    let stored = stored_clock_state(&tx)?;
    let corrupt = matches!(stored, Stored::Corrupt);
    let prev = match stored {
        Stored::Valid(state) => Some(state),
        Stored::Missing | Stored::Corrupt => startup.cloned(),
    };
    let assessment = assess_from(&tx, prev, reading)?;
    crate::write_config(&tx, trusted_clock::STATE_KEY, &assessment.state.to_json()?)?;
    tx.commit()?;
    // After the commit, so the line is true only once the reset is saved.
    if corrupt {
        log::warn!("{}", trusted_clock::CORRUPT_STATE_LOG);
    }
    log_assessment(&assessment);
    Ok(RunStart::Ready(assessment))
}

/// What the startup seed did.
pub(crate) struct Seed {
    /// It saved its assessment.
    pub wrote: bool,
    /// Its assessment from the newest stamp, under any setting. `None` when the
    /// clock read or its arithmetic failed. A seed without a boot or monotonic
    /// reading never counts as this boot, so later runs would read uptime as doubt.
    pub startup: Option<ClockState>,
}

/// Assesses from the newest stamp under any setting, and saves that when a
/// period is set and the saved state is missing or corrupt. Run before capture
/// starts, while the newest stamp predates this start.
pub(crate) fn seed_clock_state(conn: &Connection, reading: &ClockReading) -> Result<Seed> {
    let tx = Transaction::new_unchecked(conn, TransactionBehavior::Immediate)?;
    let assessment = trusted_clock::assess(None, reading, newest_stamp(&tx)?);
    let read_ok = reading.boot.is_some() && reading.mono_ms.is_some();
    let has_period = matches!(
        Retention::from_stored(stored_setting(&tx)?.as_deref()),
        Retention::Days { .. }
    );
    let corrupt = match stored_clock_state(&tx)? {
        Stored::Valid(_) => None,
        Stored::Missing => Some(false),
        Stored::Corrupt => Some(true),
    };
    let Some(corrupt) = corrupt.filter(|_| has_period) else {
        return Ok(Seed {
            wrote: false,
            startup: assessment.ok().map(|a| a.state).filter(|_| read_ok),
        });
    };
    let assessment = assessment?;
    crate::write_config(&tx, trusted_clock::STATE_KEY, &assessment.state.to_json()?)?;
    tx.commit()?;
    if corrupt {
        log::warn!("{}", trusted_clock::CORRUPT_STATE_LOG);
    }
    log_assessment(&assessment);
    Ok(Seed {
        wrote: true,
        startup: read_ok.then_some(assessment.state),
    })
}

/// Moves the saved checkpoint and assess point to `reading` when it is in the
/// same boot and the clock agrees, adding the time to a hold's confirmation.
/// Keep Forever and an invalid setting write nothing. Returns whether it wrote.
pub(crate) fn refresh_checkpoint(conn: &Connection, reading: &ClockReading) -> Result<bool> {
    let tx = Transaction::new_unchecked(conn, TransactionBehavior::Immediate)?;
    if !matches!(
        Retention::from_stored(stored_setting(&tx)?.as_deref()),
        Retention::Days { .. }
    ) {
        return Ok(false);
    }
    // A corrupt row is left to the next cleanup run, which resets it and logs that.
    let Stored::Valid(prev) = stored_clock_state(&tx)? else {
        return Ok(false);
    };
    let Some(next) = trusted_clock::refresh(&prev, reading) else {
        return Ok(false);
    };
    crate::write_config(&tx, trusted_clock::STATE_KEY, &next.to_json()?)?;
    tx.commit()?;
    Ok(true)
}

fn log_assessment(a: &Assessment) {
    if let Some(moved) = a.step_ms {
        if a.doubt_ms > 0 {
            log::info!(
                "cleanup: the clock moved {} against the monotonic clock; confirmation restarts",
                span(moved)
            );
        } else {
            log::info!(
                "cleanup: the clock moved {} against the monotonic clock",
                span(moved)
            );
        }
    }
    if a.accepted {
        log::info!("cleanup: the clock has agreed for 24 h; accepting the earlier hold");
    }
    if a.doubt_ms > 0 {
        log::info!(
            "cleanup: the clock is {} ahead of what can be confirmed; deleting only what is \
             due by {} until it has agreed for 24 h ({} to go)",
            span(a.doubt_ms),
            instant(a.trusted_ms),
            span(trusted_clock::CONFIRM_MS - a.state.confirmed_ms)
        );
    }
}

/// A duration for a log line: days and hours, hours and minutes, or seconds.
fn span(ms: i64) -> String {
    let sign = if ms < 0 { "-" } else { "" };
    let secs = ms.unsigned_abs() / 1000;
    let (days, hours, mins) = (secs / 86_400, secs % 86_400 / 3600, secs % 3600 / 60);
    if days > 0 {
        format!("{sign}{days} d {hours} h")
    } else if hours > 0 {
        format!("{sign}{hours} h {mins} min")
    } else {
        format!("{sign}{secs} s")
    }
}

fn instant(ms: i64) -> String {
    chrono::DateTime::from_timestamp_millis(ms).map_or_else(
        || ms.to_string(),
        |t| t.to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
    )
}

/// What one cleanup run may delete. A setting or a clock that changes during
/// the run can only make its later batches delete less.
pub(crate) struct RunWindow {
    /// The earliest cutoff so far, or `None` once the run has to end.
    cutoff: Option<i64>,
    /// Subtracted from the wall clock for each later batch.
    doubt_ms: i64,
}

impl RunWindow {
    /// `retention_days` of `0` or less is "keep forever" and gives a window that
    /// has already ended. Above [`MAX_RETENTION_DAYS`] is an error. The first
    /// cutoff is `trusted_ms` minus the period.
    ///
    /// Neither is reachable from production. `Storage::run_cleanup_interruptible`
    /// builds a window only from a parsed `Retention::Days`.
    pub(crate) fn at(retention_days: i64, trusted_ms: i64, doubt_ms: i64) -> Result<Self> {
        if retention_days <= 0 {
            return Ok(Self {
                cutoff: None,
                doubt_ms,
            });
        }
        if retention_days > MAX_RETENTION_DAYS {
            // Logged too, because a caller that swallows the `Err` would leave
            // cleanup silently never running while the disk fills.
            log::warn!(
                "retention_days {retention_days} exceeds maximum {MAX_RETENTION_DAYS}; \
                 skipping cleanup"
            );
            return Err(StorageError::Other(format!(
                "retention_days {retention_days} exceeds maximum {MAX_RETENTION_DAYS}"
            )));
        }
        Ok(Self {
            cutoff: Some(compute_cutoff(trusted_ms, retention_days)?),
            doubt_ms,
        })
    }

    /// The cutoff for a batch that starts now, or `None` when the run deletes
    /// nothing more.
    pub(crate) fn next_cutoff(&mut self, conn: &Connection) -> Result<Option<i64>> {
        self.next_cutoff_at(conn, chrono::Utc::now().timestamp_millis())
    }

    fn next_cutoff_at(&mut self, conn: &Connection, now_millis: i64) -> Result<Option<i64>> {
        let Some(earliest) = self.cutoff else {
            return Ok(None);
        };
        self.cutoff = match Retention::from_stored(stored_setting(conn)?.as_deref()) {
            Retention::Days { value } => {
                let trusted_now = now_millis.checked_sub(self.doubt_ms).ok_or_else(|| {
                    StorageError::Other(format!(
                        "trusted time underflows i64: now_millis {now_millis}, doubt {}",
                        self.doubt_ms
                    ))
                })?;
                let current = compute_cutoff(trusted_now, i64::from(value))?;
                Some(earliest.min(current))
            }
            Retention::Disabled => None,
            Retention::Invalid => {
                log::warn!("retention_days became unusable during a cleanup run; the run ended");
                None
            }
        };
        Ok(self.cutoff)
    }
}

/// Delete expired records and their media files in batches.
/// Order: delete files first, then DB rows. That is not atomic. What it buys is
/// that the common failure, one bad unlink, lands in the recoverable direction
/// rather than the permanent one — see `docs/guides/storage-engine.md`.
///
/// Ends at a batch boundary once `stop` returns true, reporting
/// [`CleanupOutcome::StopObserved`]. There is no never-stop wrapper outside
/// this file's test module: `Storage::run_cleanup` supplies one, so a second
/// would have no production caller.
///
/// Reads the stored setting before each batch, through `window`. A window that
/// has already ended deletes nothing and reports [`CleanupOutcome::Disabled`].
pub(crate) fn run_cleanup_interruptible(
    conn: &Connection,
    media_mgr: &MediaManager,
    window: &mut RunWindow,
    stop: &StopSignal,
) -> Result<CleanupStats> {
    run_cleanup_with_pause(conn, media_mgr, window, stop, &|| {
        std::thread::sleep(BATCH_PAUSE)
    })
}

/// [`run_cleanup_interruptible`] with the pause passed in, for tests.
fn run_cleanup_with_pause(
    conn: &Connection,
    media_mgr: &MediaManager,
    window: &mut RunWindow,
    stop: &StopSignal,
    pause: &dyn Fn(),
) -> Result<CleanupStats> {
    if window.cutoff.is_none() {
        return Ok(CleanupStats {
            outcome: CleanupOutcome::Disabled,
            ..CleanupStats::default()
        });
    }

    let mut stats = CleanupStats::default();
    let mut not_deleted = 0;

    // One rule for the whole run, whatever table a batch is in.
    let mut first = true;
    let mut before_batch = || {
        if !std::mem::replace(&mut first, false) {
            pause();
        }
    };

    let shots = cleanup_screenshots(
        conn,
        media_mgr,
        window,
        stop,
        &mut before_batch,
        &mut not_deleted,
    )?;
    stats.screenshots_deleted += shots.deleted;
    stats.bytes_freed += shots.freed;
    stats.files_not_deleted = not_deleted;
    if shots.stopped {
        stats.outcome = CleanupOutcome::StopObserved;
        return Ok(stats);
    }

    let audio = cleanup_media(
        conn,
        &AUDIO_TABLE,
        media_mgr,
        window,
        stop,
        &mut before_batch,
        &mut not_deleted,
    )?;
    stats.audio_segments_deleted += audio.deleted;
    stats.bytes_freed += audio.freed;
    stats.files_not_deleted = not_deleted;
    if audio.stopped {
        stats.outcome = CleanupOutcome::StopObserved;
        return Ok(stats);
    }

    let spans = cleanup_spans(conn, window, stop, &mut before_batch)?;
    stats.capture_spans_deleted += spans.deleted;
    if spans.stopped {
        stats.outcome = CleanupOutcome::StopObserved;
    }

    Ok(stats)
}

/// Counts a failed delete, and logs it if it is the run's first. Returns
/// whether it logged.
fn note_not_deleted(count: &mut usize, e: &StorageError) -> bool {
    *count += 1;
    let first = *count == 1;
    if first {
        log::warn!(
            "cleanup: an expired file could not be deleted ({}); later ones are counted, not logged, \
             and a run that finishes reports the count",
            e.for_log()
        );
    }
    first
}

#[derive(Debug)]
struct TableCleanup {
    deleted: usize,
    freed: u64,
    stopped: bool,
}

/// Up to a batch of expired rows, oldest first, from files whose rows have all
/// expired. `?1` is the cutoff and `?2` the batch size.
const EXPIRED_ROWS_SQL: &str = "SELECT s.id, s.image_path FROM screenshots s
     WHERE s.timestamp < ?1
       AND NOT EXISTS (SELECT 1 FROM screenshots k
                       WHERE k.image_path = s.image_path AND k.timestamp >= ?1)
     ORDER BY s.timestamp, s.id LIMIT ?2";

/// Cleanup for the screenshots table, by file. A file goes once its newest
/// row has expired. All its rows, their temporary stills and its `video_files`
/// entry go with it. A batch picks about [`CLEANUP_BATCH_SIZE`] rows and
/// rounds up to whole files. So a file's rows never split across two batches.
/// A still row is one file, so for stills this is the row-by-row cleanup of
/// [`cleanup_media`].
///
/// Files go first, then rows, as in [`cleanup_media`]. The batch rules are the
/// same too.
fn cleanup_screenshots(
    conn: &Connection,
    media_mgr: &MediaManager,
    window: &mut RunWindow,
    stop: &StopSignal,
    before_batch: &mut dyn FnMut(),
    not_deleted: &mut usize,
) -> Result<TableCleanup> {
    let mut deleted = 0usize;
    let mut freed = 0u64;

    loop {
        before_batch();
        if stop() {
            return Ok(TableCleanup {
                deleted,
                freed,
                stopped: true,
            });
        }
        let tx = Transaction::new_unchecked(conn, TransactionBehavior::Immediate)?;
        let Some(cutoff) = window.next_cutoff(&tx)? else {
            break;
        };

        let picked: Vec<String> = {
            let mut stmt = tx.prepare(EXPIRED_ROWS_SQL)?;
            let rows = stmt.query_map(params![cutoff, CLEANUP_BATCH_SIZE as i64], |row| {
                row.get::<_, String>(1)
            })?;
            rows.collect::<std::result::Result<Vec<_>, _>>()?
        };
        if picked.is_empty() {
            break;
        }
        let selected = picked.len();
        let mut seen = HashSet::new();
        let paths: Vec<String> = picked
            .into_iter()
            .filter(|p| seen.insert(p.clone()))
            .collect();

        // Each still is named by one row only, since allocate_path never gives
        // out a path while its file exists. So no other row names these.
        for path in &paths {
            let stills: Vec<String> = {
                let mut stmt = tx.prepare_cached(
                    "SELECT ocr_still_path FROM screenshots
                     WHERE image_path = ?1 AND ocr_still_path IS NOT NULL",
                )?;
                let rows = stmt.query_map([path], |row| row.get::<_, String>(0))?;
                rows.collect::<std::result::Result<Vec<_>, _>>()?
            };
            for file in std::iter::once(path).chain(&stills) {
                match media_mgr.delete_file(Path::new(file)) {
                    Ok(bytes) => freed += bytes,
                    Err(e) => {
                        note_not_deleted(not_deleted, &e);
                    }
                }
            }
        }

        let mut count = 0usize;
        for path in &paths {
            count += tx
                .prepare_cached("DELETE FROM screenshots WHERE image_path = ?1")?
                .execute([path])?;
            tx.prepare_cached("DELETE FROM video_files WHERE path = ?1")?
                .execute([path])?;
        }
        tx.commit()?;
        deleted += count;

        // Fewer picked than a batch means no expired file is left.
        if selected < CLEANUP_BATCH_SIZE {
            break;
        }
        if stop() {
            return Ok(TableCleanup {
                deleted,
                freed,
                stopped: true,
            });
        }
    }

    Ok(TableCleanup {
        deleted,
        freed,
        stopped: false,
    })
}

/// Cleanup for the audio table, row by row.
///
/// `Storage::run_cleanup_interruptible` reconciles the playback cache after
/// this runs. Any new path that deletes audio rows must do the same.
/// `audio_rows_are_deleted_only_by_cleanup_media` catches a literal one, but
/// not a table name built at runtime.
///
/// A batch holds the write lock from its setting read to its commit. No other
/// writer can store a new period or select the same rows in between.
fn cleanup_media(
    conn: &Connection,
    media: &MediaTable,
    media_mgr: &MediaManager,
    window: &mut RunWindow,
    stop: &StopSignal,
    before_batch: &mut dyn FnMut(),
    not_deleted: &mut usize,
) -> Result<TableCleanup> {
    let mut deleted = 0usize;
    let mut freed = 0u64;

    loop {
        // The connection stays checked out here but holds no lock.
        before_batch();

        // The free exit. Nothing is locked or deleted yet, so abandoning here
        // costs nothing.
        if stop() {
            return Ok(TableCleanup {
                deleted,
                freed,
                stopped: true,
            });
        }

        // Immediate, so the batch waits for the lock before it reads the setting
        // or deletes a file. A deferred one can fail at the `DELETE` without
        // waiting, with the files already gone.
        let tx = Transaction::new_unchecked(conn, TransactionBehavior::Immediate)?;

        let Some(cutoff) = window.next_cutoff(&tx)? else {
            break;
        };

        // 1. Select batch of expired rows
        // `ORDER BY` so an interrupted run removes the oldest data first; the
        // `id` tiebreak makes the order total, so rows sharing a timestamp
        // cannot alternate between batches. Every identifier here is a
        // compile-time constant from `MediaTable` — no user input reaches this.
        let select_sql = format!(
            "SELECT id, {} FROM {} WHERE {} < ?1 ORDER BY {}, id LIMIT ?2",
            media.path_col, media.table, media.timestamp_col, media.timestamp_col
        );
        let batch: Vec<(i64, String)> = {
            let mut stmt = tx.prepare(&select_sql)?;
            let rows = stmt.query_map(params![cutoff, CLEANUP_BATCH_SIZE as i64], |row| {
                Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
            })?;
            rows.collect::<std::result::Result<Vec<_>, _>>()?
        };

        if batch.is_empty() {
            break;
        }

        let count = batch.len();

        // 2. Delete files FIRST — ordering rationale is on the fn docblock.
        for (_, path) in &batch {
            match media_mgr.delete_file(Path::new(path)) {
                Ok(bytes) => freed += bytes,
                Err(e) => {
                    note_not_deleted(not_deleted, &e);
                }
            }
        }

        // 3. Delete DB rows
        let ids: Vec<i64> = batch.iter().map(|(id, _)| *id).collect();
        let placeholders = ids.iter().map(|_| "?").collect::<Vec<_>>().join(",");
        let delete_sql = format!("DELETE FROM {} WHERE id IN ({})", media.table, placeholders);
        let id_params: Vec<&dyn rusqlite::ToSql> =
            ids.iter().map(|id| id as &dyn rusqlite::ToSql).collect();
        tx.execute(&delete_sql, id_params.as_slice())?;
        tx.commit()?;

        deleted += count;

        // Exhaustion beats the stop: a short batch empties the table, so there
        // is nothing for the next run to pick up. An exact multiple of the
        // batch size over-reports `StopObserved`; detecting that costs an extra
        // SELECT per table, more than the early re-run it would save.
        if count < CLEANUP_BATCH_SIZE {
            break;
        }

        // Placement is load-bearing: after the commit, so a batch whose files
        // are already unlinked always has its rows removed before the run
        // returns. The early return saves only a pause, and only because the
        // daemon's predicate never flips back to false; one that did would get
        // a whole extra batch.
        if stop() {
            return Ok(TableCleanup {
                deleted,
                freed,
                stopped: true,
            });
        }
    }

    Ok(TableCleanup {
        deleted,
        freed,
        stopped: false,
    })
}

/// Delete the capture spans that ended before the cutoff, by the batch rules of
/// `cleanup_media`. Spans have no files. A span that crosses the cutoff stays.
/// The table is small, so `end_timestamp` has no index. Each extension of a span
/// would have to update it.
fn cleanup_spans(
    conn: &Connection,
    window: &mut RunWindow,
    stop: &StopSignal,
    before_batch: &mut dyn FnMut(),
) -> Result<TableCleanup> {
    let mut out = TableCleanup {
        deleted: 0,
        freed: 0,
        stopped: false,
    };
    loop {
        before_batch();
        if stop() {
            out.stopped = true;
            return Ok(out);
        }
        let tx = Transaction::new_unchecked(conn, TransactionBehavior::Immediate)?;
        let Some(cutoff) = window.next_cutoff(&tx)? else {
            return Ok(out);
        };
        let count = tx.execute(
            "DELETE FROM capture_spans WHERE id IN (
                 SELECT id FROM capture_spans WHERE end_timestamp < ?1
                 ORDER BY end_timestamp, id LIMIT ?2)",
            params![cutoff, CLEANUP_BATCH_SIZE as i64],
        )?;
        tx.commit()?;
        out.deleted += count;
        if count < CLEANUP_BATCH_SIZE {
            return Ok(out);
        }
        if stop() {
            out.stopped = true;
            return Ok(out);
        }
    }
}

/// Delete the assistant read-log entries older than both the retention cutoff
/// and `day_start_ms`, then the removed assistants with no entries left. Keeping
/// everything, or an invalid setting, deletes nothing.
pub(crate) fn prune_assist(
    conn: &Connection,
    now_ms: i64,
    day_start_ms: i64,
) -> Result<AssistPruneStats> {
    let tx = Transaction::new_unchecked(conn, TransactionBehavior::Immediate)?;
    let stats = match Retention::from_stored(stored_setting(&tx)?.as_deref()) {
        Retention::Days { value } => {
            let cutoff = compute_cutoff(now_ms, i64::from(value))?;
            crate::assistants::prune(&tx, cutoff.min(day_start_ms))?
        }
        Retention::Disabled | Retention::Invalid => AssistPruneStats::default(),
    };
    tx.commit()?;
    Ok(stats)
}

/// The most files that one sweep deletes. A crash leaves at most a file or two
/// per display and audio source. More than this is a power cut that lost rows, a
/// cleanup that couldn't delete its files, temporary stills that OCR couldn't
/// delete, or rows that are wrong, as after a
/// restored database. The sweep can't tell which. A fixed number and not a share
/// of the store, which new captures would dilute until the old files went after
/// all.
const MAX_ORPHANS: usize = 20;

/// Each query reads paths that rows name, and is paired with its table. The
/// sweep keeps every file at those paths.
const KNOWN_PATHS: [(&str, &str); 4] = [
    ("screenshots", "SELECT image_path FROM screenshots"),
    (
        "screenshots",
        "SELECT ocr_still_path FROM screenshots WHERE ocr_still_path IS NOT NULL",
    ),
    ("video_files", "SELECT path FROM video_files"),
    ("audio_segments", "SELECT audio_path FROM audio_segments"),
];

/// Walk media directories and delete files not tracked in the database and
/// modified before `trusted_ms`. Safe beside capture, because of
/// [`MediaManager::delete_orphan`].
///
/// Deletes nothing if a folder can't be listed in full, a file with no row can't
/// be read, or a known path can't be read or matched with a file. Nor does it if `stop`
/// turns true before the first delete. A listing that has begun runs to the end.
///
/// Safe beside a cleanup too. A cleanup only removes files and rows, and no
/// row is ever added for an old file, so an old file with no row never gets one.
pub(crate) fn sweep_orphans(
    conn: &Connection,
    media_mgr: &MediaManager,
    stop: &StopSignal,
    trusted_ms: i64,
) -> Result<u64> {
    if stop() {
        return Ok(0);
    }
    let sweep_start = std::time::SystemTime::now();

    // Walk before reading the rows. A file goes on disk before its row, so rows
    // read first would miss the row of a file that lands before the walk ends.
    let mut files = media_mgr.walk_files(SCREENSHOT_TABLE.subdir)?;
    files.extend(media_mgr.walk_files(AUDIO_TABLE.subdir)?);
    if files.is_empty() {
        return Ok(0);
    }

    // Every source together, so a row protects its file in either folder.
    let mut tracked = TrackedFiles::default();
    for (table, sql) in KNOWN_PATHS {
        if !tracked.add_rows(conn, table, sql, stop)? {
            return Ok(0);
        }
    }

    // Only files that would be deleted count toward the limit.
    let mut orphans: Vec<(PathBuf, std::time::SystemTime)> = Vec::new();
    for file in files {
        if stop() {
            return Ok(0);
        }
        if tracked.has_name(&file) {
            continue;
        }
        let Some(meta) = metadata_if_exists(&file)? else {
            // A cleanup deleted it after the walk.
            continue;
        };
        // The age check is a second guard, for a file that some other process
        // is writing.
        if tracked.ids.contains(&file_id(&meta))
            || modified_since(&meta, sweep_start).map_err(|e| cannot_read(&file, &e))?
            || media_mgr.may_be_writing(&file)
        {
            continue;
        }
        let modified = meta.modified().map_err(|e| cannot_read(&file, &e))?;
        orphans.push((file, modified));
    }
    if orphans.len() > MAX_ORPHANS {
        log::error!(
            "orphan sweep: {} media files have no database row. That is too many to be leftovers \
             from a crash, so none were deleted. The first is {}",
            orphans.len(),
            orphans[0].0.display()
        );
        return Ok(0);
    }

    let mut bytes_freed: u64 = 0;
    for (path, modified) in &orphans {
        if stop() {
            break;
        }
        // The cap above counts by the wall-clock rule, so this filter can only
        // keep files, never let a refused sweep delete (ADR-032).
        if !before_trusted(*modified, trusted_ms) {
            continue;
        }
        match media_mgr.delete_orphan(path) {
            Ok(freed) => bytes_freed += freed.unwrap_or(0),
            Err(e) => log::warn!("orphan sweep: failed to delete {}: {}", path.display(), e),
        }
    }
    Ok(bytes_freed)
}

/// The files that rows name.
#[derive(Default)]
struct TrackedFiles {
    names: HashSet<String>,
    /// Device and inode of the files that the rows' paths open.
    ids: HashSet<(u64, u64)>,
}

impl TrackedFiles {
    /// A row protects the stored files with its file name, and the file that its
    /// path opens. The name covers a path that opens nothing, as after the data
    /// folder moved. The file covers a path that goes through a link.
    ///
    /// False if `stop` ended it before the last row.
    fn add_rows(
        &mut self,
        conn: &Connection,
        table: &str,
        select_sql: &str,
        stop: &StopSignal,
    ) -> Result<bool> {
        let mut stmt = conn.prepare(select_sql)?;
        let mut rows = stmt.query([])?;
        while let Some(row) = rows.next()? {
            if stop() {
                return Ok(false);
            }
            let path: String = row.get(0)?;
            let name = match_name(Path::new(&path)).ok_or_else(|| {
                StorageError::Other(format!(
                    "a path in {} can't be matched with a file: {path:?}",
                    table
                ))
            })?;
            // `components` drops a trailing slash, which would fail on a file.
            let plain: PathBuf = Path::new(&path).components().collect();
            if let Some(meta) = metadata_if_exists(&plain)? {
                self.ids.insert(file_id(&meta));
            }
            self.names.insert(name);
        }
        Ok(true)
    }

    /// True too for a name that isn't plain ASCII, and for Finder's .DS_Store.
    fn has_name(&self, file: &Path) -> bool {
        match_name(file).is_none_or(|name| name == ".ds_store" || self.names.contains(&name))
    }
}

fn file_id(meta: &std::fs::Metadata) -> (u64, u64) {
    (meta.dev(), meta.ino())
}

fn cannot_read(path: &Path, e: &std::io::Error) -> StorageError {
    StorageError::Other(format!("can't read {path:?}: {e}"))
}

/// `None` only if there is no such file. Any other failure is an error, because
/// the file may be there.
fn metadata_if_exists(path: &Path) -> Result<Option<std::fs::Metadata>> {
    match std::fs::metadata(path) {
        Ok(meta) => Ok(Some(meta)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(cannot_read(path, &e)),
    }
}

/// The file name of `path` in lower case, for matching a file with its row.
/// `None` without a plain ASCII name. The daemon writes no other names, and
/// Unicode can spell one name in two ways.
fn match_name(path: &Path) -> Option<String> {
    let name = path.file_name()?.to_str()?;
    name.is_ascii().then(|| name.to_ascii_lowercase())
}

/// True on a tie, since the file may have been written just after `cutoff`.
fn modified_since(
    meta: &std::fs::Metadata,
    cutoff: std::time::SystemTime,
) -> std::io::Result<bool> {
    Ok(meta.modified()? >= cutoff)
}

/// True when `modified` is before `trusted_ms`, which may be before the epoch.
/// A trusted time past what a `SystemTime` can hold lets every file through,
/// and one before what it can hold keeps every file.
fn before_trusted(modified: std::time::SystemTime, trusted_ms: i64) -> bool {
    let span = std::time::Duration::from_millis(trusted_ms.unsigned_abs());
    let trusted = if trusted_ms >= 0 {
        std::time::UNIX_EPOCH.checked_add(span)
    } else {
        std::time::UNIX_EPOCH.checked_sub(span)
    };
    trusted.map_or(trusted_ms > 0, |trusted| modified < trusted)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::{AudioSegmentMetadata, ScreenshotMetadata};
    use crate::schema;
    use crate::{audio, screenshots};
    use rusqlite::trace::{TraceEvent, TraceEventCodes};
    use std::os::unix::fs::PermissionsExt;
    use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};
    use std::sync::{Arc, Mutex};

    /// Serializes every test that drives a `trace_v2` hook. The hooks below are
    /// bare `fn` pointers (rusqlite cannot take a closure), so they must reach
    /// their state through process-global statics. `trace_v2` binds
    /// per-connection, so the hooks themselves never collide — but the statics
    /// they read do, and two such tests running in parallel would both be flaky
    /// with no obvious cause. Take this lock for the whole hook lifetime.
    ///
    /// `std::sync::Mutex` is NOT reentrant, so taking it twice on one thread
    /// hangs with no timeout — far worse to diagnose than a failure. Helpers that
    /// need it therefore take `&HookGuard` rather than locking internally, which
    /// documents at the signature that the caller already holds it. That is a
    /// convention, not a capability token — nothing stops a test body, or a
    /// helper that takes `&HookGuard`, from calling `lock_hooks()` anyway.
    ///
    /// Poisoning is ignored: a panicking test has already failed, and letting it
    /// cascade into unrelated failures only obscures which test broke.
    static HOOK_LOCK: Mutex<()> = Mutex::new(());

    type HookGuard = std::sync::MutexGuard<'static, ()>;

    fn lock_hooks() -> HookGuard {
        HOOK_LOCK.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Every statement executed while `capture_stmt` is registered. Used by
    /// `the_batch_select_orders_oldest_first` to assert on the SQL that really
    /// ran rather than on a copy rebuilt in the test.
    static CAPTURED_SQL: Mutex<Vec<String>> = Mutex::new(Vec::new());

    fn capture_stmt(evt: TraceEvent<'_>) {
        if let TraceEvent::Stmt(_, sql) = evt {
            CAPTURED_SQL
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(sql.to_string());
        }
    }

    static SWEEP_QUERY_COUNT: AtomicUsize = AtomicUsize::new(0);

    fn count_stmt(evt: TraceEvent<'_>) {
        if matches!(evt, TraceEvent::Stmt(..)) {
            SWEEP_QUERY_COUNT.fetch_add(1, AtomicOrdering::Relaxed);
        }
    }

    /// Set while `create_file_on_stmt` is registered: the path it should create.
    static LATE_WRITE_TARGET: Mutex<Option<PathBuf>> = Mutex::new(None);

    /// How many times `create_file_on_stmt` actually created a file. The tests
    /// assert on this because the hook cannot fail loudly — it runs inside an
    /// `extern "C"` SQLite callback, where a panic aborts the process instead of
    /// failing the test, so every error inside it must be swallowed.
    static LATE_WRITE_FIRES: AtomicUsize = AtomicUsize::new(0);

    /// Stands in for a capture written concurrently with the sweep. Fires when a
    /// statement executes — i.e. when the sweep reads its tracked set — and drops
    /// a file on disk with no matching row, the transient state the pipeline
    /// produces between writing a file and inserting its row.
    fn create_file_on_stmt(evt: TraceEvent<'_>) {
        if matches!(evt, TraceEvent::Stmt(..))
            && let Some(path) = LATE_WRITE_TARGET
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .take()
        {
            // One-shot: `take()` clears the target so only the first statement
            // creates the file.
            let _ = std::fs::write(&path, b"late capture");
            // Backdate past the age guard. A file created here is newer than
            // `sweep_start` either way, so without this the guard spares it
            // regardless of ordering and `sweep_walks_before_reading_tracked_set`
            // stops discriminating — verified: with the guard and a live mtime,
            // the select-first mutant passes every test.
            if let Ok(f) = std::fs::File::options().write(true).open(&path) {
                let _ = f.set_modified(std::time::UNIX_EPOCH);
            }
            LATE_WRITE_FIRES.fetch_add(1, AtomicOrdering::Relaxed);
        }
    }

    /// Run a full `sweep_orphans` over a fixture of `shots` screenshot files and
    /// `audio_files` audio files, all orphans, and return the number of SQL
    /// statements it executed.
    ///
    /// Takes `&HookGuard` rather than locking: the caller already holds
    /// `HOOK_LOCK`, and re-taking a non-reentrant mutex would hang.
    ///
    /// Both counts must be above 0, so that both folders have files to match.
    fn sweep_query_count(_hooks: &HookGuard, shots: usize, audio_files: usize) -> usize {
        assert!(
            shots > 0 && audio_files > 0,
            "fixture must be non-empty in both media dirs, got {shots} and {audio_files}"
        );
        let mut conn = setup_db();
        let dir = tempfile::tempdir().unwrap();

        let screenshots_dir = dir.path().join("screenshots");
        std::fs::create_dir_all(&screenshots_dir).unwrap();
        for i in 0..shots {
            std::fs::write(screenshots_dir.join(format!("orphan{i}.heif")), b"x").unwrap();
        }
        let audio_dir = dir.path().join("audio");
        std::fs::create_dir_all(&audio_dir).unwrap();
        for i in 0..audio_files {
            std::fs::write(audio_dir.join(format!("orphan{i}.opus")), b"x").unwrap();
        }

        let media_mgr = crate::media::MediaManager::new(dir.path().to_path_buf()).unwrap();

        SWEEP_QUERY_COUNT.store(0, AtomicOrdering::Relaxed);
        conn.trace_v2(TraceEventCodes::SQLITE_TRACE_STMT, Some(count_stmt))
            .unwrap();
        let swept = sweep_orphans(&conn, &media_mgr, &never(), i64::MAX);
        conn.trace_v2(
            TraceEventCodes::SQLITE_TRACE_STMT,
            None::<fn(TraceEvent<'_>)>,
        )
        .unwrap();
        swept.unwrap();

        SWEEP_QUERY_COUNT.load(AtomicOrdering::Relaxed)
    }

    fn setup_db() -> Connection {
        let conn = Connection::open_in_memory().unwrap();
        schema::setup_connection(&conn).unwrap();
        schema::migrate(&conn).unwrap();
        conn
    }

    fn now_millis() -> i64 {
        chrono::Utc::now().timestamp_millis()
    }

    fn never() -> StopSignal {
        std::sync::Arc::new(|| false)
    }

    fn dummy_media_mgr() -> crate::media::MediaManager {
        let path = std::path::PathBuf::from("/tmp/chronicle-test-dummy");
        std::fs::create_dir_all(&path).unwrap();
        crate::media::MediaManager::new(path).unwrap()
    }

    #[test]
    fn cleanup_deletes_expired_screenshots() {
        let conn = setup_db();
        let now = now_millis();
        let old_ts = now - 31 * 86_400 * 1000; // 31 days ago
        let new_ts = now - 86_400 * 1000; // 1 day ago

        let old_meta = ScreenshotMetadata {
            timestamp: old_ts,
            display_id: "display1".into(),
            app_name: None,
            app_bundle_id: None,
            window_title: None,
            image_path: "/tmp/old_shot.heif".into(),
            ocr_text: None,
            phash: None,
            resolution: None,
            media_offset_ms: None,
            ocr_still_path: None,
            ocr_skipped: false,
        };
        let new_meta = ScreenshotMetadata {
            timestamp: new_ts,
            display_id: "display1".into(),
            app_name: None,
            app_bundle_id: None,
            window_title: None,
            image_path: "/tmp/new_shot.heif".into(),
            ocr_text: None,
            phash: None,
            resolution: None,
            media_offset_ms: None,
            ocr_still_path: None,
            ocr_skipped: false,
        };

        screenshots::insert(&conn, &old_meta).unwrap();
        let new_id = screenshots::insert(&conn, &new_meta).unwrap();

        let media_mgr = dummy_media_mgr();
        let stats = run_cleanup(&conn, &media_mgr, 30).unwrap();
        assert_eq!(stats.screenshots_deleted, 1);

        // New screenshot should still exist
        let remaining = screenshots::get(&conn, new_id).unwrap();
        assert_eq!(remaining.timestamp, new_ts);

        // Total should be 1
        let count: i64 = conn
            .query_row("SELECT COUNT(*) FROM screenshots", [], |row| row.get(0))
            .unwrap();
        assert_eq!(count, 1);
    }

    #[test]
    fn cleanup_deletes_expired_audio() {
        let conn = setup_db();
        let now = now_millis();
        let old_ts = now - 31 * 86_400 * 1000;
        let new_ts = now - 86_400 * 1000;

        let old_meta = AudioSegmentMetadata {
            start_timestamp: old_ts,
            end_timestamp: old_ts + 30_000,
            source: "mic".into(),
            audio_path: "/tmp/old_audio.opus".into(),
            transcript: None,
            whisper_model: None,
            language: None,
        };
        let new_meta = AudioSegmentMetadata {
            start_timestamp: new_ts,
            end_timestamp: new_ts + 30_000,
            source: "mic".into(),
            audio_path: "/tmp/new_audio.opus".into(),
            transcript: None,
            whisper_model: None,
            language: None,
        };

        audio::insert(&conn, &old_meta).unwrap();
        let new_id = audio::insert(&conn, &new_meta).unwrap();

        let media_mgr = dummy_media_mgr();
        let stats = run_cleanup(&conn, &media_mgr, 30).unwrap();
        assert_eq!(stats.audio_segments_deleted, 1);

        let remaining = audio::get(&conn, new_id).unwrap();
        assert_eq!(remaining.start_timestamp, new_ts);

        let count: i64 = conn
            .query_row("SELECT COUNT(*) FROM audio_segments", [], |row| row.get(0))
            .unwrap();
        assert_eq!(count, 1);
    }

    #[test]
    fn cleanup_deletes_associated_files() {
        let conn = setup_db();
        let now = now_millis();
        let old_ts = now - 31 * 86_400 * 1000;

        let dir = tempfile::tempdir().unwrap();
        let file_path = dir.path().join("old_shot.heif");
        std::fs::write(&file_path, b"fake image data").unwrap();
        assert!(file_path.exists());

        let meta = ScreenshotMetadata {
            timestamp: old_ts,
            display_id: "display1".into(),
            app_name: None,
            app_bundle_id: None,
            window_title: None,
            image_path: file_path.to_string_lossy().into_owned(),
            ocr_text: None,
            phash: None,
            resolution: None,
            media_offset_ms: None,
            ocr_still_path: None,
            ocr_skipped: false,
        };
        screenshots::insert(&conn, &meta).unwrap();

        let media_mgr = crate::media::MediaManager::new(dir.path().to_path_buf()).unwrap();
        let stats = run_cleanup(&conn, &media_mgr, 30).unwrap();
        assert_eq!(stats.screenshots_deleted, 1);
        assert!(stats.bytes_freed > 0);
        assert!(!file_path.exists());
    }

    #[test]
    fn cleanup_handles_missing_files_gracefully() {
        let conn = setup_db();
        let now = now_millis();
        let old_ts = now - 31 * 86_400 * 1000;

        let meta = ScreenshotMetadata {
            timestamp: old_ts,
            display_id: "display1".into(),
            app_name: None,
            app_bundle_id: None,
            window_title: None,
            image_path: "/tmp/nonexistent_file_12345.heif".into(),
            ocr_text: None,
            phash: None,
            resolution: None,
            media_offset_ms: None,
            ocr_still_path: None,
            ocr_skipped: false,
        };
        screenshots::insert(&conn, &meta).unwrap();

        // Should not error even though the file doesn't exist
        let media_mgr = dummy_media_mgr();
        let stats = run_cleanup(&conn, &media_mgr, 30).unwrap();
        assert_eq!(stats.screenshots_deleted, 1);
        assert_eq!(stats.bytes_freed, 0);
    }

    #[test]
    fn cleanup_deletes_file_before_db_row() {
        let conn = setup_db();
        let now = now_millis();
        let old_ts = now - 31 * 86_400 * 1000;

        let dir = tempfile::tempdir().unwrap();
        let file_path = dir.path().join("old_shot.heif");
        std::fs::write(&file_path, b"image data").unwrap();

        let meta = ScreenshotMetadata {
            timestamp: old_ts,
            display_id: "display1".into(),
            app_name: None,
            app_bundle_id: None,
            window_title: None,
            image_path: file_path.to_string_lossy().into_owned(),
            ocr_text: None,
            phash: None,
            resolution: None,
            media_offset_ms: None,
            ocr_still_path: None,
            ocr_skipped: false,
        };
        screenshots::insert(&conn, &meta).unwrap();

        let media_mgr = crate::media::MediaManager::new(dir.path().to_path_buf()).unwrap();
        let stats = run_cleanup(&conn, &media_mgr, 30).unwrap();

        assert_eq!(stats.screenshots_deleted, 1);
        assert!(!file_path.exists(), "file should be deleted");
        let count: i64 = conn
            .query_row("SELECT COUNT(*) FROM screenshots", [], |row| row.get(0))
            .unwrap();
        assert_eq!(count, 0, "DB row should be deleted");
    }

    #[test]
    fn sweep_orphans_deletes_untracked_files() {
        let conn = setup_db();
        let dir = tempfile::tempdir().unwrap();

        // Create a screenshots subdirectory with an orphan file
        let screenshots_dir = dir.path().join("screenshots");
        std::fs::create_dir_all(&screenshots_dir).unwrap();
        let orphan_file = screenshots_dir.join("orphan.heif");
        std::fs::write(&orphan_file, b"orphan data").unwrap();
        assert!(orphan_file.exists());

        let media_mgr = crate::media::MediaManager::new(dir.path().to_path_buf()).unwrap();
        let bytes_freed = sweep_orphans(&conn, &media_mgr, &never(), i64::MAX).unwrap();
        assert!(bytes_freed > 0);
        assert!(!orphan_file.exists());
    }

    /// Insert a screenshots row pointing at `path`'s canonical form, as
    /// `MediaManager::allocate_path` returns it.
    fn track_screenshot(conn: &Connection, path: &Path) {
        let canonical = std::fs::canonicalize(path).unwrap();
        screenshots::insert(
            conn,
            &ScreenshotMetadata {
                timestamp: now_millis(),
                display_id: "d1".into(),
                app_name: None,
                app_bundle_id: None,
                window_title: None,
                image_path: canonical.to_string_lossy().into_owned(),
                ocr_text: None,
                phash: None,
                resolution: None,
                media_offset_ms: None,
                ocr_still_path: None,
                ocr_skipped: false,
            },
        )
        .unwrap();
    }

    fn track_audio(conn: &Connection, path: &Path) {
        let canonical = std::fs::canonicalize(path).unwrap();
        audio::insert(
            conn,
            &AudioSegmentMetadata {
                start_timestamp: now_millis(),
                end_timestamp: now_millis() + 30_000,
                source: "mic".into(),
                audio_path: canonical.to_string_lossy().into_owned(),
                transcript: None,
                whisper_model: None,
                language: None,
            },
        )
        .unwrap();
    }

    #[test]
    fn sweep_orphans_keeps_tracked_files_and_deletes_orphans() {
        let conn = setup_db();
        let dir = tempfile::tempdir().unwrap();

        // Reach the storage root through a symlink, so the walked paths differ
        // from the resolved ones in the rows.
        let real_root = dir.path().join("real_root");
        std::fs::create_dir_all(&real_root).unwrap();
        let root = dir.path().join("link_root");
        std::os::unix::fs::symlink(&real_root, &root).unwrap();

        let screenshots_dir = root.join("screenshots");
        std::fs::create_dir_all(&screenshots_dir).unwrap();
        let audio_dir = root.join("audio");
        std::fs::create_dir_all(&audio_dir).unwrap();

        // More tracked rows than CLEANUP_BATCH_SIZE. A set-building SELECT that
        // borrowed `LIMIT CLEANUP_BATCH_SIZE` from the cleanup batches (a
        // natural pattern to mirror) would drop this fixture's
        // tail from the tracked set and delete real captures. A single tracked
        // row cannot see that class of bug at all.
        let tracked_shots: Vec<PathBuf> = (0..=CLEANUP_BATCH_SIZE)
            .map(|i| {
                let path = screenshots_dir.join(format!("tracked_{i:04}.heif"));
                std::fs::write(&path, b"s").unwrap();
                track_screenshot(&conn, &path);
                path
            })
            .collect();

        let tracked_audio = audio_dir.join("tracked.opus");
        std::fs::write(&tracked_audio, b"aa").unwrap();
        track_audio(&conn, &tracked_audio);

        // Orphan payloads are distinct powers of two, so a short total names
        // exactly which orphans were missed. This is a diagnostic aid, not a
        // classification check on its own — the fixture also holds 501 one-byte
        // tracked files, so other wrong classifications can still sum to 28.
        // The per-file existence assertions below are what catch those, and
        // they fire before the byte check.
        let orphan_shot_a = screenshots_dir.join("orphan_a.heif");
        std::fs::write(&orphan_shot_a, [b'x'; 4]).unwrap();
        let orphan_shot_b = screenshots_dir.join("orphan_b.heif");
        std::fs::write(&orphan_shot_b, [b'x'; 8]).unwrap();
        let orphan_audio = audio_dir.join("orphan.opus");
        std::fs::write(&orphan_audio, [b'x'; 16]).unwrap();

        // A file under audio/ whose row is in the screenshots table. A row
        // protects its file in either folder.
        let cross_table = audio_dir.join("cross_table.opus");
        std::fs::write(&cross_table, [b'x'; 32]).unwrap();
        track_screenshot(&conn, &cross_table);

        let media_mgr = crate::media::MediaManager::new(root.clone()).unwrap();
        let bytes_freed = sweep_orphans(&conn, &media_mgr, &never(), i64::MAX).unwrap();

        for path in &tracked_shots {
            assert!(
                path.exists(),
                "a screenshot with a matching DB row must survive the sweep: {}",
                path.display()
            );
        }
        assert!(
            tracked_audio.exists(),
            "an audio segment with a matching DB row must survive the sweep"
        );
        for orphan in [&orphan_shot_a, &orphan_shot_b] {
            assert!(
                !orphan.exists(),
                "a screenshot with no DB row must be deleted: {}",
                orphan.display()
            );
        }
        assert!(
            !orphan_audio.exists(),
            "an audio file with no DB row must be deleted"
        );
        assert!(cross_table.exists());
        assert_eq!(
            bytes_freed, 28,
            "only the orphans' bytes should be counted as freed (4 + 8 + 16)"
        );
    }

    /// A sweep over `dir` that trusts every file's age.
    fn sweep(conn: &Connection, dir: &tempfile::TempDir) -> u64 {
        let mgr = MediaManager::new(dir.path().to_path_buf()).unwrap();
        sweep_orphans(conn, &mgr, &never(), i64::MAX).unwrap()
    }

    fn file_in(dir: &tempfile::TempDir, name: &str) -> PathBuf {
        let folder = dir.path().join("screenshots");
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::write(folder.join(name), b"x").unwrap();
        std::fs::canonicalize(folder.join(name)).unwrap()
    }

    fn insert_row(conn: &Connection, image: &Path, still: Option<&Path>) -> i64 {
        insert_video_row(conn, image, 1, 0, still)
    }

    /// Business requirement B8 of CHR-309, for `ocr_still_path`.
    #[test]
    fn a_still_a_row_names_is_kept() {
        let conn = setup_db();
        let dir = tempfile::tempdir().unwrap();
        let video = file_in(&dir, "v.mov");
        let still = file_in(&dir, "s.heif");
        insert_row(&conn, &video, Some(&still));
        assert_eq!(sweep(&conn, &dir), 0);
        assert!(still.exists() && video.exists());
    }

    /// Business requirement B8 of CHR-309, for `video_files`.
    #[test]
    fn a_video_its_entry_names_is_kept() {
        let conn = setup_db();
        let dir = tempfile::tempdir().unwrap();
        let video = file_in(&dir, "v.mov");
        conn.execute(
            "INSERT INTO video_files (path, display_id, opened_at) VALUES (?1, 'd', 1)",
            [video.to_string_lossy()],
        )
        .unwrap();
        assert_eq!(sweep(&conn, &dir), 0);
        assert!(video.exists());
    }

    /// Business requirement B4 of CHR-309: a kill between the row's update and
    /// the still's delete leaves a still that no row names.
    #[test]
    fn a_still_left_by_a_kill_is_swept_and_the_text_stays() {
        let conn = setup_db();
        let dir = tempfile::tempdir().unwrap();
        let video = file_in(&dir, "v.mov");
        let still = file_in(&dir, "s.heif");
        let row = insert_row(&conn, &video, Some(&still));
        screenshots::complete_ocr(&conn, row, &still, "kettle").unwrap();

        assert!(sweep(&conn, &dir) > 0);
        assert!(!still.exists());
        assert!(video.exists());
        let text: Option<String> = conn
            .query_row(
                "SELECT ocr_text FROM screenshots WHERE id = ?1",
                [row],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(text.as_deref(), Some("kettle"));
    }

    /// Business requirement B12 of CHR-309: still rows and video rows side by
    /// side.
    #[test]
    fn a_sweep_over_still_and_video_rows_deletes_only_the_orphan() {
        let conn = setup_db();
        let dir = tempfile::tempdir().unwrap();
        let picture = file_in(&dir, "p.heif");
        track_screenshot(&conn, &picture);
        let video = file_in(&dir, "v.mov");
        let still = file_in(&dir, "s.heif");
        insert_row(&conn, &video, Some(&still));
        let open = file_in(&dir, "open.mov");
        conn.execute(
            "INSERT INTO video_files (path, display_id, opened_at) VALUES (?1, 'd', 1)",
            [open.to_string_lossy()],
        )
        .unwrap();
        let orphan = file_in(&dir, "orphan.heif");

        assert!(sweep(&conn, &dir) > 0);
        assert!(!orphan.exists());
        for kept in [&picture, &video, &still, &open] {
            assert!(kept.exists(), "{}", kept.display());
        }
    }

    /// A store with `rows` screenshots and their rows, in one folder.
    fn store_with_rows(rows: usize) -> (Connection, tempfile::TempDir, MediaManager, PathBuf) {
        let conn = setup_db();
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().join("screenshots/2020/01/01");
        std::fs::create_dir_all(&folder).unwrap();
        for i in 0..rows {
            let path = folder.join(format!("{i}_1.heif"));
            std::fs::write(&path, b"kept").unwrap();
            track_screenshot(&conn, &path);
        }
        let media_mgr = MediaManager::new(dir.path().to_path_buf()).unwrap();
        (conn, dir, media_mgr, folder)
    }

    fn add_orphans(folder: &Path, count: usize) {
        for i in 0..count {
            std::fs::write(folder.join(format!("orphan{i}_1.heif")), b"x").unwrap();
        }
    }

    fn file_count(folder: &Path) -> usize {
        std::fs::read_dir(folder).unwrap().count()
    }

    #[test]
    fn a_file_is_matched_with_a_row_that_spells_its_path_another_way() {
        let (conn, dir, media_mgr, folder) = store_with_rows(0);
        let real = folder.display();
        for (name, row) in [
            ("1_1.heif", format!("{real}/../01/1_1.heif")),
            (
                "2_1.heif",
                "/a/moved/root/screenshots/2020/01/01/2_1.heif".into(),
            ),
            ("3_ab.heif", format!("{real}/3_AB.heif")),
            ("4_1.heif", format!("{real}/4_1.heif/")),
            ("5_1.heif", format!("{real}/5_1.heif/.")),
        ] {
            std::fs::write(folder.join(name), b"kept").unwrap();
            add_row(&conn, &row);
        }
        add_row(
            &conn,
            &format!("{}/no/such/folder/6_1.heif", dir.path().display()),
        );
        std::fs::write(folder.join("7_e\u{301}.heif"), b"kept").unwrap();
        std::fs::write(folder.join(".DS_Store"), b"kept").unwrap();
        add_orphans(&folder, 1);

        sweep_orphans(&conn, &media_mgr, &never(), i64::MAX).unwrap();
        assert_eq!(file_count(&folder), 7, "only the orphan goes");
        assert!(!folder.join("orphan0_1.heif").exists());
    }

    fn add_row(conn: &Connection, image_path: &str) {
        conn.execute(
            "INSERT INTO screenshots (timestamp, display_id, image_path) VALUES (1, '1', ?1)",
            [image_path],
        )
        .unwrap();
    }

    /// U+212A is another spelling of K to the file system. `..` and an empty path
    /// have no file name. No path can hold a NUL.
    #[test]
    fn a_row_that_cannot_be_matched_stops_the_sweep() {
        for row in ["/x/1_\u{212a}.heif", "/x/..", "", "/x/1_K.heif\0"] {
            let (conn, _dir, media_mgr, folder) = store_with_rows(0);
            std::fs::write(folder.join("1_K.heif"), b"kept").unwrap();
            add_row(&conn, row);
            assert!(
                sweep_orphans(&conn, &media_mgr, &never(), i64::MAX).is_err(),
                "{row}"
            );
            assert_eq!(file_count(&folder), 1, "{row}");
        }
    }

    #[test]
    fn a_sweep_deletes_nothing_when_a_folder_cannot_be_listed_in_full() {
        let (conn, dir, media_mgr, folder) = store_with_rows(0);
        std::fs::write(folder.join("real.heif"), b"kept").unwrap();
        std::os::unix::fs::symlink(folder.join("real.heif"), folder.join("1_1.heif")).unwrap();
        add_row(&conn, &folder.join("1_1.heif").display().to_string());
        std::fs::create_dir(dir.path().join("audio")).unwrap();
        std::fs::write(dir.path().join("audio/1_mic.opus"), b"x").unwrap();

        assert!(sweep_orphans(&conn, &media_mgr, &never(), i64::MAX).is_err());
        assert_eq!(file_count(&folder), 2);
        assert!(dir.path().join("audio/1_mic.opus").exists());
    }

    #[test]
    fn a_sweep_that_cannot_read_every_row_deletes_nothing() {
        for insert in [
            "INSERT INTO screenshots (timestamp, display_id, image_path) VALUES (1, '1', x'ff')",
            "INSERT INTO audio_segments (start_timestamp, end_timestamp, source, audio_path)
             VALUES (1, 2, 'mic', x'ff')",
        ] {
            let (conn, _dir, media_mgr, folder) = store_with_rows(3);
            add_orphans(&folder, 1);
            conn.execute(insert, []).unwrap();

            assert!(sweep_orphans(&conn, &media_mgr, &never(), i64::MAX).is_err());
            assert_eq!(file_count(&folder), 4, "{insert}");
        }
    }

    #[test]
    fn a_sweep_deletes_nothing_when_too_many_files_have_no_row() {
        for (rows, orphans, deletes) in [
            (0, MAX_ORPHANS, true),
            (0, MAX_ORPHANS + 1, false),
            (300, MAX_ORPHANS + 1, false),
        ] {
            let (conn, _dir, media_mgr, folder) = store_with_rows(rows);
            add_orphans(&folder, orphans);
            sweep_orphans(&conn, &media_mgr, &never(), i64::MAX).unwrap();
            let left = if deletes { rows } else { rows + orphans };
            assert_eq!(file_count(&folder), left, "{orphans} orphans, {rows} rows");
        }
    }

    #[test]
    fn files_the_sweep_keeps_do_not_count_toward_the_limit() {
        let (conn, _dir, media_mgr, folder) = store_with_rows(0);
        let today = media_mgr
            .allocate_path("screenshots", now_millis(), "1", "heif")
            .unwrap();
        // Only the folder counts here, not the empty file the call creates.
        std::fs::remove_file(&today).unwrap();
        let today = today.parent().unwrap();
        add_orphans(today, MAX_ORPHANS);
        add_orphans(&folder, 1);
        let new = folder.parent().unwrap().join("02");
        std::fs::create_dir(&new).unwrap();
        for i in 0..MAX_ORPHANS {
            let file = std::fs::File::create(new.join(format!("new{i}_1.heif"))).unwrap();
            file.set_modified(std::time::SystemTime::now() + std::time::Duration::from_secs(60))
                .unwrap();
        }
        sweep_orphans(&conn, &media_mgr, &never(), i64::MAX).unwrap();
        assert_eq!(file_count(today), MAX_ORPHANS);
        assert_eq!(file_count(&new), MAX_ORPHANS);
        assert_eq!(file_count(&folder), 0);
    }

    /// The files in a folder with mode 600 can be listed but not read. They must
    /// not drop out of the count and let the rest be deleted.
    #[test]
    fn a_sweep_deletes_nothing_when_a_file_cannot_be_read() {
        let (conn, _dir, media_mgr, folder) = store_with_rows(0);
        add_orphans(&folder, 1);
        let locked = folder.parent().unwrap().join("02");
        std::fs::create_dir(&locked).unwrap();
        add_orphans(&locked, MAX_ORPHANS);
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o600)).unwrap();
        let swept = sweep_orphans(&conn, &media_mgr, &never(), i64::MAX);
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o700)).unwrap();
        assert!(swept.is_err());
        assert_eq!(file_count(&folder), 1);
    }

    #[test]
    fn a_row_protects_a_file_that_it_reaches_under_another_name() {
        let (conn, dir, media_mgr, folder) = store_with_rows(0);
        let [linked, hard, inode, same_name] =
            ["1_1.heif", "2_1.heif", "3_1.heif", "4_1.heif"].map(|n| folder.join(n));
        for file in [&linked, &hard, &inode, &same_name] {
            std::fs::write(file, b"kept").unwrap();
        }
        let alias = dir.path().join("alias.heif");
        std::os::unix::fs::symlink(&linked, &alias).unwrap();
        let hard_alias = dir.path().join("hard.heif");
        std::fs::hard_link(&hard, &hard_alias).unwrap();
        // Named like another stored file, which must not hide the one it opens.
        let same_name_alias = dir.path().join("1_1.heif");
        std::os::unix::fs::symlink(&same_name, &same_name_alias).unwrap();
        add_row(&conn, &same_name_alias.display().to_string());
        let (dev, ino) = file_id(&std::fs::metadata(&inode).unwrap());
        add_row(&conn, &alias.display().to_string());
        add_row(&conn, &hard_alias.display().to_string());
        add_row(&conn, &format!("/.vol/{dev}/{ino}"));
        add_orphans(&folder, 1);

        sweep_orphans(&conn, &media_mgr, &never(), i64::MAX).unwrap();
        assert!(linked.exists() && hard.exists() && inode.exists() && same_name.exists());
        assert_eq!(file_count(&folder), 4, "only the orphan goes");
    }

    #[test]
    fn the_orphan_limit_counts_pictures_and_sound_together() {
        let (conn, dir, media_mgr, folder) = store_with_rows(0);
        add_orphans(&folder, MAX_ORPHANS);
        std::fs::create_dir(dir.path().join("audio")).unwrap();
        std::fs::write(dir.path().join("audio/1_mic.opus"), b"x").unwrap();
        sweep_orphans(&conn, &media_mgr, &never(), i64::MAX).unwrap();
        assert_eq!(file_count(&folder), MAX_ORPHANS);
    }

    /// The signal is true for one check only, so a sweep that went on after it
    /// would delete files.
    #[test]
    fn a_sweep_stops_on_the_signal() {
        // One check at the start, one for each of the 3 rows and the 5 files,
        // then one per delete.
        let checks_before_deletes = 1 + 3 + 5;
        for at in 0..=checks_before_deletes + 1 {
            let (conn, _dir, media_mgr, folder) = store_with_rows(2);
            add_orphans(&folder, 3);
            conn.execute(
                "INSERT INTO audio_segments (start_timestamp, end_timestamp, source, audio_path)
                 VALUES (1, 2, 'mic', '/gone/1_mic.opus')",
                [],
            )
            .unwrap();
            let asked = AtomicUsize::new(0);
            let stop: StopSignal =
                Arc::new(move || asked.fetch_add(1, AtomicOrdering::Relaxed) == at);

            sweep_orphans(&conn, &media_mgr, &stop, i64::MAX).unwrap();
            let deleted = at.saturating_sub(checks_before_deletes);
            assert_eq!(file_count(&folder), 5 - deleted, "stopped at check {at}");
        }
    }

    /// The sweep must not scale its query count with the number of files on disk.
    /// Classification tests cannot catch a regression to the per-file `COUNT(*)`
    /// loop — that implementation passes all of them while taking minutes on a real
    /// database. This is the guard that actually fails.
    ///
    /// Drives the full `sweep_orphans` so every query in `KNOWN_PATHS` runs. A
    /// bad one would be invisible to a screenshots-only test.
    #[test]
    fn sweep_issues_one_query_per_known_path_source() {
        // Two fixtures an order of magnitude apart. Asserting a constant against
        // one fixture would not actually prove independence from file count —
        // this compares the two, which is the property that matters.
        let hooks = lock_hooks();
        let small = sweep_query_count(&hooks, 5, 3);
        let large = sweep_query_count(&hooks, 50, 30);

        assert_eq!(
            small,
            KNOWN_PATHS.len(),
            "sweep must issue exactly one SELECT per known-path source"
        );
        assert_eq!(
            large, small,
            "sweep query count must not scale with the number of files on disk: \
             8 files issued {small} queries, 80 files issued {large}"
        );
    }

    /// The walk must run before the `SELECT`. The trace hook creates a file with
    /// no row while the `SELECT` runs. Walk first, and the file never enters the
    /// list. Read the rows first, and it is deleted.
    ///
    /// The file is in a folder that `allocate_path` never returned, so the
    /// folder rule, which protects the daemon's own captures, can't spare it.
    #[test]
    fn sweep_walks_before_reading_tracked_set() {
        let mut conn = setup_db();
        let dir = tempfile::tempdir().unwrap();
        let screenshots_dir = dir.path().join("screenshots");
        std::fs::create_dir_all(&screenshots_dir).unwrap();

        // A tracked file, so the walk is non-empty and the SELECT actually runs.
        let tracked = screenshots_dir.join("tracked.heif");
        std::fs::write(&tracked, b"tracked").unwrap();
        track_screenshot(&conn, &tracked);

        let late_file = screenshots_dir.join("late_capture.heif");
        let media_mgr = crate::media::MediaManager::new(dir.path().to_path_buf()).unwrap();

        let _hooks = lock_hooks();
        LATE_WRITE_FIRES.store(0, AtomicOrdering::Relaxed);
        *LATE_WRITE_TARGET.lock().unwrap_or_else(|e| e.into_inner()) = Some(late_file.clone());
        conn.trace_v2(
            TraceEventCodes::SQLITE_TRACE_STMT,
            Some(create_file_on_stmt),
        )
        .unwrap();
        let swept = sweep_orphans(&conn, &media_mgr, &never(), i64::MAX);
        conn.trace_v2(
            TraceEventCodes::SQLITE_TRACE_STMT,
            None::<fn(TraceEvent<'_>)>,
        )
        .unwrap();
        *LATE_WRITE_TARGET.lock().unwrap_or_else(|e| e.into_inner()) = None;
        swept.unwrap();

        // Both preconditions, asserted rather than assumed. The hook cannot fail
        // loudly — it runs inside an extern "C" callback where a panic aborts —
        // so if either of these silently stopped holding, the assertion below
        // would pass for the wrong reason and this test would go vacuous.
        assert_eq!(
            LATE_WRITE_FIRES.load(AtomicOrdering::Relaxed),
            1,
            "the hook must create the file exactly once"
        );
        assert_eq!(
            std::fs::metadata(&late_file).unwrap().modified().unwrap(),
            std::time::UNIX_EPOCH,
            "the hook must have backdated the file, or the age guard spares it \
             regardless of ordering and this test proves nothing"
        );

        assert!(
            late_file.exists(),
            "a file created while the sweep was reading its tracked set must \
             survive — it postdates the walk, so the sweep never classified it. \
             Its deletion means the SELECT now runs before the walk."
        );
        assert!(tracked.exists(), "the tracked file must still survive");
    }

    #[test]
    fn modified_since_reports_age_against_the_cutoff() {
        let file = tempfile::NamedTempFile::new().unwrap();
        let meta = file.as_file().metadata().unwrap();
        let written = meta.modified().unwrap();
        let tick = std::time::Duration::from_secs(1);

        assert!(!modified_since(&meta, written + tick).unwrap());
        assert!(modified_since(&meta, written - tick).unwrap());
        assert!(modified_since(&meta, written).unwrap());
    }

    /// The age check spares a file with no row that is newer than the sweep. It
    /// is the second guard. The daemon's own captures are protected by the folder
    /// rule, which can't apply here, because `allocate_path` never returned this
    /// folder.
    ///
    /// The fixture stamps the file's mtime forward rather than racing the sweep.
    /// That is deliberate: the file has to be present when the walk enumerates it
    /// (or the ordering alone spares it and this proves nothing) while still
    /// being newer than `sweep_start`. A file created by the trace hook is
    /// created *after* the walk, so it exercises the ordering, not this guard.
    #[test]
    fn sweep_spares_untracked_files_newer_than_the_sweep() {
        let conn = setup_db();
        let dir = tempfile::tempdir().unwrap();
        let screenshots_dir = dir.path().join("screenshots");
        std::fs::create_dir_all(&screenshots_dir).unwrap();

        // A settled orphan: untracked and older than the sweep. Must still be
        // deleted, so the test cannot pass by the guard disabling the sweep.
        let stale_orphan = screenshots_dir.join("stale_orphan.heif");
        std::fs::write(&stale_orphan, b"stale").unwrap();

        // A capture caught mid-write: on disk before the walk, mtime after the
        // sweep starts, no row yet.
        let in_flight = screenshots_dir.join("in_flight.heif");
        std::fs::write(&in_flight, b"in flight").unwrap();
        std::fs::File::options()
            .write(true)
            .open(&in_flight)
            .unwrap()
            .set_modified(std::time::SystemTime::now() + std::time::Duration::from_secs(60))
            .unwrap();

        let media_mgr = crate::media::MediaManager::new(dir.path().to_path_buf()).unwrap();
        let bytes_freed = sweep_orphans(&conn, &media_mgr, &never(), i64::MAX).unwrap();

        assert!(
            in_flight.exists(),
            "an untracked file newer than the sweep must survive — it is a \
             capture in flight, not an orphan"
        );
        assert!(
            !stale_orphan.exists(),
            "an orphan older than the sweep must still be deleted, or the age \
             guard has disabled the sweep entirely"
        );
        assert_eq!(
            bytes_freed,
            b"stale".len() as u64,
            "only the settled orphan's bytes should be freed"
        );
    }

    #[test]
    fn cleanup_unified_handles_both_tables() {
        let conn = setup_db();
        let now = now_millis();
        let old_ts = now - 31 * 86_400 * 1000;

        let dir = tempfile::tempdir().unwrap();

        let shot_path = dir.path().join("old_shot.heif");
        std::fs::write(&shot_path, b"image").unwrap();
        let audio_path = dir.path().join("old_audio.opus");
        std::fs::write(&audio_path, b"audio").unwrap();

        screenshots::insert(
            &conn,
            &ScreenshotMetadata {
                timestamp: old_ts,
                display_id: "d1".into(),
                app_name: None,
                app_bundle_id: None,
                window_title: None,
                image_path: shot_path.to_string_lossy().into_owned(),
                ocr_text: None,
                phash: None,
                resolution: None,
                media_offset_ms: None,
                ocr_still_path: None,
                ocr_skipped: false,
            },
        )
        .unwrap();

        audio::insert(
            &conn,
            &AudioSegmentMetadata {
                start_timestamp: old_ts,
                end_timestamp: old_ts + 30_000,
                source: "mic".into(),
                audio_path: audio_path.to_string_lossy().into_owned(),
                transcript: None,
                whisper_model: None,
                language: None,
            },
        )
        .unwrap();

        let media_mgr = crate::media::MediaManager::new(dir.path().to_path_buf()).unwrap();
        let stats = run_cleanup(&conn, &media_mgr, 30).unwrap();

        assert_eq!(
            stats.screenshots_deleted, 1,
            "should delete expired screenshot"
        );
        assert_eq!(
            stats.audio_segments_deleted, 1,
            "should delete expired audio"
        );
        assert!(!shot_path.exists(), "screenshot file should be deleted");
        assert!(!audio_path.exists(), "audio file should be deleted");
    }

    /// A video row `age_days` old at `offset`, naming `video`, with `still` as
    /// its temporary still.
    fn insert_video_row(
        conn: &Connection,
        video: &Path,
        age_days: i64,
        offset: i64,
        still: Option<&Path>,
    ) -> i64 {
        let meta = ScreenshotMetadata {
            timestamp: now_millis() - age_days * 86_400 * 1000 + offset,
            display_id: "display1".into(),
            app_name: None,
            app_bundle_id: None,
            window_title: Some("teapot".into()),
            image_path: video.to_string_lossy().into_owned(),
            ocr_text: None,
            phash: None,
            resolution: None,
            media_offset_ms: Some(offset),
            ocr_still_path: still.map(|s| s.to_string_lossy().into_owned()),
            ocr_skipped: still.is_none(),
        };
        screenshots::insert(conn, &meta).unwrap()
    }

    fn write_media(mgr: &MediaManager, name: &str, len: usize) -> PathBuf {
        let path = mgr.base_dir().join("screenshots").join(name);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        mgr.write_file(&path, &vec![0u8; len]).unwrap();
        path
    }

    fn one_batch(conn: &Connection, mgr: &MediaManager) -> TableCleanup {
        cleanup_screenshots(conn, mgr, &mut month(), &stop_after(1), &mut || (), &mut 0).unwrap()
    }

    /// Business requirement B7 of CHR-309.
    #[test]
    fn a_video_goes_only_once_its_newest_row_has_expired() {
        let conn = setup_db();
        let (_dir, mgr) = temp_media_mgr();
        let video = write_media(&mgr, "v.mov", 30);
        let still = write_media(&mgr, "s.heif", 8);
        conn.execute(
            "INSERT INTO video_files (path, display_id, opened_at, closed_at)
             VALUES (?1, 'display1', 1, 2)",
            [video.to_string_lossy()],
        )
        .unwrap();
        insert_video_row(&conn, &video, 100, 0, Some(&still));
        insert_video_row(&conn, &video, 100, 500, None);
        let fresh = insert_video_row(&conn, &video, 1, 0, None);

        let out = one_batch(&conn, &mgr);
        assert_eq!((out.deleted, out.freed), (0, 0));
        assert!(video.exists() && still.exists());

        conn.execute(
            "UPDATE screenshots SET timestamp = timestamp - 99 * 86400000 WHERE id = ?1",
            [fresh],
        )
        .unwrap();
        let out = one_batch(&conn, &mgr);
        assert_eq!(
            (out.deleted, out.freed),
            (3, 38),
            "one batch, each file once"
        );
        assert!(!video.exists() && !still.exists());
        assert_eq!(surviving_shots(&conn), 0);
        let files: i64 = conn
            .query_row("SELECT count(*) FROM video_files", [], |r| r.get(0))
            .unwrap();
        assert_eq!(files, 0);
        let text: i64 = conn
            .query_row(
                "SELECT count(*) FROM screenshots_fts WHERE screenshots_fts MATCH 'teapot'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(text, 0);
    }

    /// A row at the cutoff has not expired, so it keeps its whole file, as a
    /// still row at the cutoff is kept.
    #[test]
    fn a_row_at_the_cutoff_keeps_its_file() {
        let conn = setup_db();
        let mgr = dummy_media_mgr();
        let cutoff = now_millis() - 100 * 86_400 * 1000;
        let rows = [
            ("/tmp/edge.mov", cutoff - 1),
            ("/tmp/edge.mov", cutoff),
            ("/tmp/old.mov", cutoff - 2),
            ("/tmp/old.mov", cutoff - 1),
        ];
        for (path, timestamp) in rows {
            let meta = ScreenshotMetadata {
                timestamp,
                display_id: "display1".into(),
                app_name: None,
                app_bundle_id: None,
                window_title: None,
                image_path: path.into(),
                ocr_text: None,
                phash: None,
                resolution: None,
                media_offset_ms: Some(timestamp - cutoff + 2),
                ocr_still_path: None,
                ocr_skipped: true,
            };
            screenshots::insert(&conn, &meta).unwrap();
        }
        let mut window = RunWindow {
            cutoff: Some(cutoff),
            doubt_ms: 0,
        };
        let out = cleanup_screenshots(&conn, &mgr, &mut window, &stop_after(1), &mut || (), &mut 0)
            .unwrap();
        assert_eq!(out.deleted, 2, "only the file whose rows all expired");
        assert_eq!(surviving_shots(&conn), 2);
    }

    /// Design section 1.5: a path's rows never split across two batches.
    #[test]
    fn a_batch_takes_whole_files() {
        let conn = setup_db();
        let mgr = dummy_media_mgr();
        for name in ["/tmp/a.mov", "/tmp/b.mov"] {
            for i in 0..300 {
                insert_video_row(&conn, Path::new(name), 100, i * 500, None);
            }
        }
        let out = one_batch(&conn, &mgr);
        assert_eq!(
            out.deleted, 600,
            "500 rows picked, rounded up to both files"
        );
        assert!(out.stopped);
    }

    /// Business requirement B12 of CHR-309.
    #[test]
    fn still_rows_and_a_video_expire_side_by_side() {
        let conn = setup_db();
        let (_dir, mgr) = temp_media_mgr();
        for i in 0..2 {
            insert_aged_shot_with_file(&conn, &mgr, i);
        }
        let video = write_media(&mgr, "v.mov", 30);
        for i in 0..3 {
            insert_video_row(&conn, &video, 100, i * 500, None);
        }
        let stats = run_cleanup(&conn, &mgr, 30).unwrap();
        assert_eq!(stats.screenshots_deleted, 5);
        assert_eq!(stats.bytes_freed, 2 * FIXTURE_BYTES.len() as u64 + 30);
        assert!(!video.exists());
    }

    /// Non-functional requirement N4 of CHR-309: the batch walks the time
    /// index. The probe for a newer row of the same file reads the
    /// path-and-time index.
    #[test]
    fn the_expired_rows_are_found_through_their_indexes() {
        let mut conn = setup_db();
        let mgr = dummy_media_mgr();
        insert_aged_shot(&conn, 100);
        let seen = schema::trace(&mut conn);
        one_batch(&conn, &mgr);
        let ran = seen.lock().unwrap().clone();
        let plans = schema::plans(&conn, &ran);
        assert!(
            plans
                .iter()
                .any(|p| p.starts_with("SEARCH s USING INDEX idx_screenshots_timestamp")),
            "{plans:#?}"
        );
        assert!(
            plans.iter().any(|p| p.contains(
                "SEARCH k USING COVERING INDEX idx_screenshots_path_time (image_path=? AND timestamp>?)"
            )),
            "{plans:#?}"
        );
        assert!(!plans.iter().any(|p| p.starts_with("SCAN")), "{plans:#?}");
        assert!(
            !plans.iter().any(|p| p.contains("TEMP B-TREE")),
            "{plans:#?}"
        );
    }

    // --- retention_days bounds (CHR-37) ---

    /// Insert one screenshot `age_days` old, with a path of its own.
    fn insert_aged_shot(conn: &Connection, age_days: i64) {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let n = NEXT.fetch_add(1, AtomicOrdering::Relaxed);
        let meta = ScreenshotMetadata {
            timestamp: now_millis() - age_days * 86_400 * 1000,
            display_id: "display1".into(),
            app_name: None,
            app_bundle_id: None,
            window_title: None,
            image_path: format!("/tmp/aged_{age_days}_{n}.heif"),
            ocr_text: None,
            phash: None,
            resolution: None,
            media_offset_ms: None,
            ocr_still_path: None,
            ocr_skipped: false,
        };
        screenshots::insert(conn, &meta).unwrap();
    }

    fn surviving_shots(conn: &Connection) -> i64 {
        conn.query_row("SELECT COUNT(*) FROM screenshots", [], |r| r.get(0))
            .unwrap()
    }

    /// Insert one audio segment `age_days` old. Mirrors `insert_aged_shot` for
    /// the second media table, whose timestamp column is `start_timestamp`.
    fn insert_aged_audio(conn: &Connection, age_days: i64) {
        let start = now_millis() - age_days * 86_400 * 1000;
        let meta = AudioSegmentMetadata {
            start_timestamp: start,
            end_timestamp: start + 30_000,
            source: "mic".into(),
            audio_path: format!("/tmp/aged_{age_days}.opus"),
            transcript: None,
            whisper_model: None,
            language: None,
        };
        audio::insert(conn, &meta).unwrap();
    }

    // --- cleanup outcome (CHR-31) ---

    #[test]
    fn a_disabled_retention_reports_disabled() {
        // `0` and negative are two separate conditions of the `<= 0` guard, and
        // both mean "keep forever". Neither examined anything, so neither may
        // report Completed — the scheduled task will checkpoint only on
        // Completed, and a checkpoint here would suppress the first real
        // cleanup for a whole period after retention is switched on.
        let conn = setup_db();
        let media_mgr = dummy_media_mgr();
        insert_aged_shot(&conn, 100);

        for days in [0, -1] {
            let stats = run_cleanup(&conn, &media_mgr, days).unwrap();
            assert_eq!(
                stats.outcome,
                CleanupOutcome::Disabled,
                "retention_days {days} is disabled, not completed"
            );
        }
        assert_eq!(surviving_shots(&conn), 1, "a disabled run deletes nothing");
    }

    #[test]
    fn an_ordinary_run_reports_completed() {
        let conn = setup_db();
        let media_mgr = dummy_media_mgr();
        insert_aged_shot(&conn, 100);

        let stats = run_cleanup(&conn, &media_mgr, 30).unwrap();

        assert_eq!(stats.outcome, CleanupOutcome::Completed);
        assert_eq!(stats.screenshots_deleted, 1);
    }

    // --- batch ordering (CHR-31) ---

    #[test]
    fn cleanup_keeps_only_rows_inside_the_window() {
        // Deliberately does NOT pin the ordering, despite sitting in the
        // batch-ordering section: 4 rows against a batch size of 500 all arrive in
        // one batch, so this passes with `ORDER BY` deleted, reversed, or
        // pointed at another column. `the_batch_select_orders_oldest_first` is
        // the only thing holding the ordering.
        let conn = setup_db();
        let media_mgr = dummy_media_mgr();
        for days in [100, 90, 80, 10] {
            insert_aged_shot(&conn, days);
        }

        let stats = run_cleanup(&conn, &media_mgr, 30).unwrap();

        assert_eq!(stats.screenshots_deleted, 3);
        assert_eq!(surviving_shots(&conn), 1);

        let oldest: i64 = conn
            .query_row("SELECT MIN(timestamp) FROM screenshots", [], |r| r.get(0))
            .unwrap();
        let cutoff = now_millis() - 30 * 86_400 * 1000;
        assert!(
            oldest >= cutoff,
            "the only survivor must be inside the window"
        );
    }

    #[test]
    fn the_batch_select_orders_oldest_first() {
        // The behavioural test above cannot distinguish an ordered SELECT from
        // an unordered one on a small table — SQLite happens to return rowid
        // order anyway. This pins the clause against the statement that really
        // executed, so it cannot pass by agreeing with a copy of itself.
        let _guard = lock_hooks();
        CAPTURED_SQL
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();

        let mut conn = setup_db();
        let media_mgr = dummy_media_mgr();
        insert_aged_shot(&conn, 100);
        insert_aged_audio(&conn, 100);

        conn.trace_v2(TraceEventCodes::SQLITE_TRACE_STMT, Some(capture_stmt))
            .unwrap();
        let cleaned = run_cleanup(&conn, &media_mgr, 30);
        conn.trace_v2(
            TraceEventCodes::SQLITE_TRACE_STMT,
            None::<fn(TraceEvent<'_>)>,
        )
        .unwrap();
        // Unwrap after deregistering, as the other hook tests here do — a panic
        // inside the hook window leaves the hook installed on a live handle.
        cleaned.unwrap();

        let captured = CAPTURED_SQL
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();

        // The exact clause, not just the substring "ORDER BY" — that would
        // accept `ORDER BY id DESC`, the wrong column, or a dropped tiebreak.
        let shot_selects: Vec<&String> = captured
            .iter()
            .filter(|sql| sql.contains("SELECT s.id,") && sql.contains("FROM screenshots s"))
            .collect();
        assert!(
            !shot_selects.is_empty(),
            "the screenshot batch SELECT must have run, got: {captured:?}"
        );
        assert!(
            shot_selects
                .iter()
                .all(|sql| sql.contains("ORDER BY s.timestamp, s.id")),
            "screenshot batches must order by timestamp then id, got: {shot_selects:?}"
        );

        // The audio table's timestamp column differs, so assert it separately —
        // only checking one table would let a hand-edit to AUDIO_TABLE through.
        let audio_selects: Vec<&String> = captured
            .iter()
            .filter(|sql| sql.contains("SELECT id,") && sql.contains("FROM audio_segments WHERE"))
            .collect();
        assert!(
            !audio_selects.is_empty(),
            "the audio batch SELECT must have run, got: {captured:?}"
        );
        assert!(
            audio_selects
                .iter()
                .all(|sql| sql.contains("ORDER BY start_timestamp, id")),
            "audio batches must order by start_timestamp then id, got: {audio_selects:?}"
        );

        CAPTURED_SQL
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
    }

    #[test]
    fn cleanup_deletes_across_multiple_batches() {
        // No existing cleanup test crosses CLEANUP_BATCH_SIZE, so the loop that
        // repeats until a batch comes back short has never been exercised.
        // Three passes: two full batches and a short one that ends the loop.
        let conn = setup_db();
        let media_mgr = dummy_media_mgr();
        let expired = CLEANUP_BATCH_SIZE * 2 + 37;
        for _ in 0..expired {
            insert_aged_shot(&conn, 100);
        }
        insert_aged_shot(&conn, 1); // inside the window — must survive

        let stats = run_cleanup(&conn, &media_mgr, 30).unwrap();

        assert_eq!(
            stats.screenshots_deleted, expired,
            "every expired row must go, across all three batches"
        );
        assert_eq!(surviving_shots(&conn), 1, "and the fresh row must remain");

        // Row counts only. Every deleted row's file is under /tmp, outside
        // dummy_media_mgr's base. So every delete_file fails validate_path, and
        // cleanup_screenshots only logs a warning.
        // `bytes_freed` accumulating across batches is therefore still
        // uncovered — stats are CHR-29's, don't read this as covering them.
        assert_eq!(stats.bytes_freed, 0, "no file here is actually reclaimable");
    }

    #[test]
    fn an_absurd_retention_never_deletes_anything() {
        // Unchecked, `i64::MAX * 86_400 * 1000` wraps to -86_400_000, putting
        // the cutoff a day in the FUTURE — every row then qualifies for
        // deletion. Release builds wrap silently (no overflow-checks set).
        //
        // This is the end-to-end guard on that outcome, not on the arithmetic:
        // `MAX_RETENTION_DAYS` now rejects the value before the multiply is
        // reached, so either layer alone satisfies this test. The arithmetic
        // itself is pinned by `compute_cutoff_rejects_a_window_that_overflows`.
        let conn = setup_db();
        insert_aged_shot(&conn, 100);
        let media_mgr = dummy_media_mgr();

        // An error or a no-op are both acceptable. Deleting is not — and the
        // row count is the assertion that matters, since a broken counter
        // could report zero either way.
        let _ = run_from(&conn, &media_mgr, i64::MAX);

        assert_eq!(
            surviving_shots(&conn),
            1,
            "an absurd retention must never delete"
        );
    }

    #[test]
    fn a_value_just_over_the_bound_is_rejected() {
        // Pins the bound, not the arithmetic: this value is far too small to
        // overflow, so only the `> MAX_RETENTION_DAYS` clause can reject it.
        let conn = setup_db();
        insert_aged_shot(&conn, 1);
        let media_mgr = dummy_media_mgr();

        assert!(run_cleanup(&conn, &media_mgr, MAX_RETENTION_DAYS + 1).is_err());
        assert_eq!(
            surviving_shots(&conn),
            1,
            "a rejected value must not delete first"
        );
    }

    #[test]
    fn the_bound_itself_is_accepted() {
        // The `>` vs `>=` half. A 100-year retention is valid and deletes
        // nothing, which is the whole point of allowing it.
        let conn = setup_db();
        insert_aged_shot(&conn, 1);
        let media_mgr = dummy_media_mgr();

        let stats = run_cleanup(&conn, &media_mgr, MAX_RETENTION_DAYS).unwrap();
        assert_eq!(stats.screenshots_deleted, 0);
        assert_eq!(surviving_shots(&conn), 1);
    }

    #[test]
    fn zero_retention_days_deletes_nothing() {
        let conn = setup_db();
        insert_aged_shot(&conn, 100);
        let media_mgr = dummy_media_mgr();

        let stats = run_from(&conn, &media_mgr, 0).unwrap();

        assert_eq!(stats.screenshots_deleted, 0);
        assert_eq!(
            surviving_shots(&conn),
            1,
            "assert rows, not just the counter"
        );
    }

    #[test]
    fn a_negative_retention_also_deletes_nothing() {
        // Other half of `<= 0`. Relax it to `== 0` and this row is deleted.
        let conn = setup_db();
        insert_aged_shot(&conn, 100);
        let media_mgr = dummy_media_mgr();

        let stats = run_from(&conn, &media_mgr, -1).unwrap();
        assert_eq!(stats.screenshots_deleted, 0);
        assert_eq!(surviving_shots(&conn), 1);
    }

    #[test]
    fn compute_cutoff_rejects_a_window_that_overflows() {
        // The only tests that reach the checked arithmetic's error branches:
        // `run_cleanup` rejects anything above MAX_RETENTION_DAYS first, so
        // through the public path both guards are unreachable and swapping
        // either for wrapping arithmetic changes no observable behaviour.
        //
        // `checked_mul` and `checked_sub` are SEPARATE clauses and need
        // separate cases — a value large enough to overflow the multiply
        // short-circuits there and never exercises the subtract.
        assert!(
            compute_cutoff(now_millis(), i64::MAX).is_err(),
            "overflows checked_mul"
        );
        assert!(
            compute_cutoff(i64::MAX, -1).is_err(),
            "negative window makes the subtraction run off the top of i64 — \
             the only case here that overflows checked_sub"
        );
    }

    #[test]
    fn compute_cutoff_subtracts_the_window() {
        let now = 10_000_000_000i64;
        let one_day = 86_400 * 1000;
        assert_eq!(compute_cutoff(now, 1).unwrap(), now - one_day);
        assert_eq!(compute_cutoff(now, 30).unwrap(), now - 30 * one_day);
    }

    #[test]
    fn an_ordinary_retention_still_deletes() {
        // Guards against "fixing" the bug by disabling cleanup outright.
        let conn = setup_db();
        insert_aged_shot(&conn, 100);
        let media_mgr = dummy_media_mgr();

        let stats = run_cleanup(&conn, &media_mgr, 30).unwrap();
        assert_eq!(stats.screenshots_deleted, 1);
        assert_eq!(surviving_shots(&conn), 0);
    }

    // --- interruptible cleanup (CHR-30) ---

    /// Run to exhaustion with `retention_days` stored. Production reaches this
    /// through `Storage::run_cleanup`, which supplies the same never-stop
    /// predicate.
    fn run_cleanup(
        conn: &Connection,
        media_mgr: &MediaManager,
        retention_days: i64,
    ) -> Result<CleanupStats> {
        conn.execute(
            "UPDATE config SET value = ?1 WHERE key = 'retention_days'",
            [retention_days.to_string()],
        )
        .unwrap();
        run_from(conn, media_mgr, retention_days)
    }

    /// As `run_cleanup`, but leaves the stored setting alone. At the seeded 30
    /// days, only a guard in `RunWindow::at` can spare a 100-day-old row.
    fn run_from(
        conn: &Connection,
        media_mgr: &MediaManager,
        retention_days: i64,
    ) -> Result<CleanupStats> {
        let never: StopSignal = Arc::new(|| false);
        run_cleanup_interruptible(
            conn,
            media_mgr,
            &mut RunWindow::at(retention_days, now_millis(), 0)?,
            &never,
        )
    }

    #[test]
    fn files_that_cannot_be_deleted_are_counted() {
        let conn = setup_db();
        let (_dir, mgr) = temp_media_mgr();
        for i in 0..3 {
            insert_aged_shot_with_file(&conn, &mgr, i);
            let path = mgr
                .base_dir()
                .join("screenshots")
                .join(format!("s{i}.heif"));
            // A non-empty folder where the file was can't be removed as a file.
            std::fs::remove_file(&path).unwrap();
            std::fs::create_dir_all(path.join("keep")).unwrap();
        }
        let mut not_deleted = 0;
        let out = cleanup_screenshots(
            &conn,
            &mgr,
            &mut up_to_now(),
            &stop_after(usize::MAX),
            &mut || (),
            &mut not_deleted,
        )
        .unwrap();
        assert_eq!(out.deleted, 3);
        assert_eq!(not_deleted, 3);
    }

    #[test]
    fn a_run_reports_its_undeletable_files() {
        let conn = setup_db();
        let (_dir, mgr) = temp_media_mgr();
        for i in 0..3 {
            insert_aged_shot_with_file(&conn, &mgr, i);
            let path = mgr
                .base_dir()
                .join("screenshots")
                .join(format!("s{i}.heif"));
            std::fs::remove_file(&path).unwrap();
            std::fs::create_dir_all(path.join("keep")).unwrap();
        }
        let stats = run_cleanup_with_pause(
            &conn,
            &mgr,
            &mut up_to_now(),
            &stop_after(usize::MAX),
            &|| (),
        )
        .unwrap();
        assert_eq!(stats.files_not_deleted, 3);
    }

    #[test]
    fn a_run_keeps_one_count_across_tables() {
        let undeletable = |path: std::path::PathBuf| {
            std::fs::remove_file(&path).unwrap();
            std::fs::create_dir_all(path.join("keep")).unwrap();
        };
        let fill = |conn: &Connection, mgr: &crate::media::MediaManager| {
            insert_aged_shot_with_file(conn, mgr, 0);
            undeletable(mgr.base_dir().join("screenshots").join("s0.heif"));
            insert_aged_audio_with_file(conn, mgr, 0, FIXTURE_BYTES, None);
            undeletable(mgr.base_dir().join("audio").join("a0.opus"));
        };

        let conn = setup_db();
        let (_dir, mgr) = temp_media_mgr();
        fill(&conn, &mgr);
        let stats = run_cleanup_with_pause(
            &conn,
            &mgr,
            &mut up_to_now(),
            &stop_after(usize::MAX),
            &|| (),
        )
        .unwrap();
        assert_eq!(stats.files_not_deleted, 2);

        // A full screenshot batch, then a stop at its post-commit check, so the
        // run returns from the screenshot table with the audio table untouched.
        let conn = setup_db();
        let (_dir, mgr) = temp_media_mgr();
        fill(&conn, &mgr);
        for i in 1..=CLEANUP_BATCH_SIZE {
            insert_aged_shot_with_file(&conn, &mgr, i);
        }
        let stats =
            run_cleanup_with_pause(&conn, &mgr, &mut up_to_now(), &stop_after(1), &|| ()).unwrap();
        assert_eq!(stats.outcome, CleanupOutcome::StopObserved);
        assert_eq!(stats.audio_segments_deleted, 0);
        assert_eq!(stats.files_not_deleted, 1);
    }

    #[test]
    fn only_a_run_s_first_failed_delete_is_logged() {
        let e = || StorageError::Io(std::io::ErrorKind::PermissionDenied.into());
        let mut count = 0;
        assert!(note_not_deleted(&mut count, &e()));
        assert!(!note_not_deleted(&mut count, &e()));
        assert_eq!(count, 2);
    }

    /// A window whose own cutoff is now. The seeded 30-day setting still
    /// applies.
    fn up_to_now() -> RunWindow {
        RunWindow {
            doubt_ms: 0,
            cutoff: Some(now_millis()),
        }
    }

    /// The window of a run at the seeded 30-day setting.
    fn month() -> RunWindow {
        RunWindow::at(30, now_millis(), 0).unwrap()
    }

    /// Cleanup keeps the row at the cutoff and dates audio by its start, so
    /// the counts must too.
    #[test]
    fn the_counts_use_the_same_edge_and_column_as_cleanup() {
        let conn = setup_db();
        let cutoff = 1_000_000;
        for at in [cutoff - 1, cutoff, cutoff + 1] {
            conn.execute(
                "INSERT INTO screenshots (timestamp, display_id, image_path)
                 VALUES (?1, 'd1', '/x/' || ?1 || '.heif')",
                [at],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO audio_segments (start_timestamp, end_timestamp, source, audio_path)
                 VALUES (?1, ?1 + 30000, 'mic', '/x/' || ?1 || '.opus')",
                [at],
            )
            .unwrap();
        }
        assert_eq!(count_expired(&conn, cutoff).unwrap(), (1, 1));
    }

    /// A time kept from the start of the run would delete rows that the period
    /// keeps, once the clock steps back.
    #[test]
    fn every_batch_reads_the_clock_again() {
        let conn = setup_db();
        let mut window = month();
        let mut cutoff_now = || {
            window.cutoff = Some(i64::MAX);
            window.next_cutoff(&conn).unwrap().unwrap()
        };
        let first = cutoff_now();
        std::thread::sleep(std::time::Duration::from_millis(20));
        assert!(cutoff_now() > first);
    }

    #[test]
    fn a_run_keeps_the_earliest_cutoff_it_has_seen() {
        const DAY: i64 = 86_400_000;
        const HOUR: i64 = 3_600_000;
        let conn = setup_db();
        let set = |value: &str| {
            conn.execute(
                "UPDATE config SET value = ?1 WHERE key = 'retention_days'",
                [value],
            )
            .unwrap();
        };
        let start = 1_000 * DAY;
        let mut window = RunWindow {
            doubt_ms: 0,
            cutoff: Some(start - 30 * DAY),
        };
        let mut next = |now: i64| window.next_cutoff_at(&conn, now).unwrap();

        assert_eq!(next(start + HOUR), Some(start - 30 * DAY));
        // The clock steps back an hour, with the same period stored.
        assert_eq!(next(start - HOUR), Some(start - HOUR - 30 * DAY));
        set("90");
        assert_eq!(next(start - HOUR), Some(start - HOUR - 90 * DAY));
        // Shorter again: the rows this allows wait for the next run.
        set("7");
        assert_eq!(next(start), Some(start - HOUR - 90 * DAY));
        set("0");
        assert_eq!(next(start), None);
        set("7");
        assert_eq!(next(start), None, "forever ends the run for good");
    }

    /// A `StopSignal` that is true from the first call.
    fn stop_now() -> crate::StopSignal {
        std::sync::Arc::new(|| true)
    }

    /// A `StopSignal` that returns false for the first `n` calls, then true.
    ///
    /// The predicate captures, so a mid-run stop needs no process-global static
    /// and no `HOOK_LOCK`. These tests run under the parallel harness.
    fn stop_after(n: usize) -> crate::StopSignal {
        let seen = std::sync::Arc::new(AtomicUsize::new(0));
        std::sync::Arc::new(move || seen.fetch_add(1, AtomicOrdering::Relaxed) >= n)
    }

    /// A `StopSignal` that is true on the first call and false forever after.
    ///
    /// Non-monotone on purpose — see
    /// `a_screenshot_table_stop_does_not_fall_through_to_audio`.
    fn stop_once() -> crate::StopSignal {
        let seen = std::sync::Arc::new(AtomicUsize::new(0));
        std::sync::Arc::new(move || seen.fetch_add(1, AtomicOrdering::Relaxed) == 0)
    }

    fn surviving_audio(conn: &Connection) -> i64 {
        conn.query_row("SELECT COUNT(*) FROM audio_segments", [], |r| r.get(0))
            .unwrap()
    }

    #[test]
    fn a_stop_before_any_work_deletes_nothing() {
        let conn = setup_db();
        let media_mgr = dummy_media_mgr();
        insert_aged_shot(&conn, 100);
        insert_aged_audio(&conn, 100);

        let stats =
            run_cleanup_interruptible(&conn, &media_mgr, &mut month(), &stop_now()).unwrap();

        assert_eq!(stats.screenshots_deleted, 0);
        assert_eq!(stats.audio_segments_deleted, 0);
        assert_eq!(stats.outcome, CleanupOutcome::StopObserved);
        assert_eq!(surviving_shots(&conn), 1, "no row was deleted");
    }

    #[test]
    fn a_stop_in_the_screenshot_table_skips_the_audio_table() {
        let conn = setup_db();
        let media_mgr = dummy_media_mgr();
        for _ in 0..CLEANUP_BATCH_SIZE + 1 {
            insert_aged_shot(&conn, 100);
        }
        insert_aged_audio(&conn, 100);

        // False once (the screenshot table's first pre-batch check), then true.
        let stats =
            run_cleanup_interruptible(&conn, &media_mgr, &mut month(), &stop_after(1)).unwrap();

        assert_eq!(stats.outcome, CleanupOutcome::StopObserved);
        assert_eq!(
            stats.screenshots_deleted, CLEANUP_BATCH_SIZE,
            "a stopped table must still report the batch it committed"
        );
        assert_eq!(
            surviving_audio(&conn),
            1,
            "the audio table must not be touched after a screenshot-table stop"
        );
    }

    #[test]
    fn a_screenshot_table_stop_does_not_fall_through_to_audio() {
        // BR-3, and the clause `a_stop_in_the_screenshot_table_skips_the_audio_table`
        // cannot reach: delete the early return in `run_cleanup_interruptible`
        // and that test still passes, because the audio table's own pre-batch
        // check reads true and spares the row anyway.
        //
        // `stop_once` flips back to false, so the audio table's check would let
        // it through. The row survives only if the run returned after the
        // screenshot table.
        let conn = setup_db();
        let media_mgr = dummy_media_mgr();
        insert_aged_shot(&conn, 100);
        insert_aged_audio(&conn, 100);

        let stats =
            run_cleanup_interruptible(&conn, &media_mgr, &mut month(), &stop_once()).unwrap();

        assert_eq!(stats.outcome, CleanupOutcome::StopObserved);
        assert_eq!(
            surviving_audio(&conn),
            1,
            "the run must return after the screenshot table, not fall through"
        );
    }

    #[test]
    fn a_stop_in_the_audio_table_is_still_reported() {
        let conn = setup_db();
        let media_mgr = dummy_media_mgr();
        for _ in 0..CLEANUP_BATCH_SIZE + 1 {
            insert_aged_audio(&conn, 100);
        }

        // False for the screenshot table's one check (it selects nothing and
        // breaks), false for the audio table's first, then true.
        let stats =
            run_cleanup_interruptible(&conn, &media_mgr, &mut month(), &stop_after(2)).unwrap();

        assert_eq!(stats.outcome, CleanupOutcome::StopObserved);
    }

    /// A `MediaManager` over a fresh temp directory, plus the directory guard.
    ///
    /// `dummy_media_mgr()` cannot be used for these tests: its base is
    /// `/tmp/chronicle-test-dummy` while row paths point elsewhere, so every
    /// `delete_file` fails `validate_path` and is swallowed. Nothing is ever
    /// unlinked and `bytes_freed` stays zero.
    fn temp_media_mgr() -> (tempfile::TempDir, crate::media::MediaManager) {
        let dir = tempfile::tempdir().unwrap();
        let mgr = crate::media::MediaManager::new(dir.path().to_path_buf()).unwrap();
        (dir, mgr)
    }

    /// The payload both `_with_file` helpers write. `bytes_freed` assertions
    /// read its length rather than repeating the number.
    const FIXTURE_BYTES: &[u8] = b"12345678";
    // Empty would leave every `bytes_freed` assertion vacuously true, including
    // BR-8's only cross-table pin, with the suite fully green.
    const _: () = assert!(!FIXTURE_BYTES.is_empty());

    /// Insert one expired screenshot with a real file under the manager's base
    /// directory.
    fn insert_aged_shot_with_file(conn: &Connection, mgr: &crate::media::MediaManager, idx: usize) {
        let path = mgr
            .base_dir()
            .join("screenshots")
            .join(format!("s{idx}.heif"));
        // `MediaManager::new` does not create subdirectories, and `write_file`
        // does not create parents. `validate_path` also canonicalizes the
        // parent, so it must exist before the write.
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        mgr.write_file(&path, FIXTURE_BYTES).unwrap();
        let meta = ScreenshotMetadata {
            timestamp: now_millis() - 100 * 86_400 * 1000,
            display_id: "display1".into(),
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
        };
        screenshots::insert(conn, &meta).unwrap();
    }

    /// Insert one expired audio segment with a real file under the manager's
    /// base directory. `data` sets the file size, which is what `bytes_freed`
    /// accumulates; `transcript` decides whether the FTS delete triggers fire.
    fn insert_aged_audio_with_file(
        conn: &Connection,
        mgr: &crate::media::MediaManager,
        idx: usize,
        data: &[u8],
        transcript: Option<String>,
    ) {
        let path = mgr.base_dir().join("audio").join(format!("a{idx}.opus"));
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        mgr.write_file(&path, data).unwrap();
        let start = now_millis() - 100 * 86_400 * 1000;
        let meta = AudioSegmentMetadata {
            start_timestamp: start,
            end_timestamp: start + 30_000,
            source: "mic".into(),
            audio_path: path.to_string_lossy().into_owned(),
            transcript,
            whisper_model: None,
            language: None,
        };
        audio::insert(conn, &meta).unwrap();
    }

    #[test]
    fn a_stopped_run_leaves_no_batch_half_applied() {
        let conn = setup_db();
        let (_dir, mgr) = temp_media_mgr();
        for i in 0..CLEANUP_BATCH_SIZE * 2 {
            insert_aged_shot_with_file(&conn, &mgr, i);
        }

        // False for the first pre-batch check, false for the first post-commit
        // check, true from the second pre-batch check on.
        let stats = run_cleanup_interruptible(&conn, &mgr, &mut month(), &stop_after(2)).unwrap();

        assert_eq!(stats.outcome, CleanupOutcome::StopObserved);

        // Every row still in the table must still have its file. A batch that
        // unlinked files but never committed its rows would fail this.
        let survivors: Vec<String> = conn
            .prepare("SELECT image_path FROM screenshots")
            .unwrap()
            .query_map([], |r| r.get::<_, String>(0))
            .unwrap()
            .map(|r| r.unwrap())
            .collect();
        assert_eq!(survivors.len(), CLEANUP_BATCH_SIZE);
        for p in &survivors {
            assert!(
                Path::new(p).exists(),
                "surviving row {p} has no file: a batch was left half-applied"
            );
        }
    }

    #[test]
    fn a_stop_after_a_commit_leaves_no_batch_half_applied() {
        // BR-2, and the clause the test above cannot reach. `stop_after(2)`
        // always ends on a *pre-batch* boundary, so no batch is ever in flight
        // when it asserts — its file loop holds for every placement of the
        // check, including one inside the danger window between the unlink loop
        // and `tx.commit()`. `stop_after(1)` ends on the post-commit boundary
        // instead, which is the only arrangement that can observe files
        // unlinked against rows that were never deleted.
        let conn = setup_db();
        let (_dir, mgr) = temp_media_mgr();
        for i in 0..CLEANUP_BATCH_SIZE * 2 {
            insert_aged_shot_with_file(&conn, &mgr, i);
        }

        let stats = run_cleanup_interruptible(&conn, &mgr, &mut month(), &stop_after(1)).unwrap();

        assert_eq!(stats.outcome, CleanupOutcome::StopObserved);

        let survivors: Vec<String> = conn
            .prepare("SELECT image_path FROM screenshots")
            .unwrap()
            .query_map([], |r| r.get::<_, String>(0))
            .unwrap()
            .map(|r| r.unwrap())
            .collect();

        // File existence FIRST, so the failure names the invariant. A count
        // assertion would fire on the danger-window placement too, but for the
        // wrong reason — the deleted count going to zero, not a survivor losing
        // its file.
        for p in &survivors {
            assert!(
                Path::new(p).exists(),
                "surviving row {p} has no file: the stop landed inside a batch"
            );
        }
        // Not redundant with the sibling test: this is what proves a batch
        // committed at all. Let the fixture drift so the run stops before any
        // work and the loop above passes over untouched rows — this is the only
        // assertion left that fails.
        assert_eq!(
            survivors.len(),
            CLEANUP_BATCH_SIZE,
            "exactly one batch must have committed, or the file loop is vacuous"
        );
    }

    #[test]
    fn a_short_final_batch_reports_completed_even_under_a_stop() {
        // Drives `cleanup_screenshots` directly rather than the whole run: the claim
        // is about ONE table's exhaustion break winning over its own
        // post-commit check. Through `run_cleanup_interruptible` the audio
        // table's pre-batch check would consume the pending stop and report
        // `StopObserved` for the run — correctly, but for an unrelated reason,
        // which would make the assertion untestable here.
        let conn = setup_db();
        let (_dir, mgr) = temp_media_mgr();
        // Fewer than one full batch, so the loop breaks on exhaustion.
        for i in 0..3 {
            insert_aged_shot_with_file(&conn, &mgr, i);
        }

        // True from the second call on. The first pre-batch check passes, the
        // batch commits, and the exhaustion break fires before any second check.
        let out = cleanup_screenshots(
            &conn,
            &mgr,
            &mut up_to_now(),
            &stop_after(1),
            &mut || (),
            &mut 0,
        )
        .unwrap();

        assert!(
            !out.stopped,
            "an exhausted table has nothing for the next run to pick up"
        );
        assert_eq!(out.deleted, 3);
        assert_eq!(out.freed, (3 * FIXTURE_BYTES.len()) as u64);
    }

    #[test]
    fn a_stopped_run_returns_its_partial_statistics() {
        // BR-8. Both tables, because `bytes_freed` accumulates across them and
        // a dropped `+=` on the second table is invisible to a
        // screenshots-only test.
        let conn = setup_db();
        let (_dir, mgr) = temp_media_mgr();

        // Three screenshots: one short batch, so the table exhausts and the run
        // moves on to audio rather than stopping there.
        for i in 0..3 {
            insert_aged_shot_with_file(&conn, &mgr, i);
        }
        // Two full batches of audio, so a stop can land after the first commits.
        for i in 0..CLEANUP_BATCH_SIZE * 2 {
            insert_aged_audio_with_file(&conn, &mgr, i, FIXTURE_BYTES, None);
        }

        // Call 1: screenshots pre-batch, false. The table exhausts on its short
        // batch, so no post-commit check runs there. Call 2: audio pre-batch,
        // false. Call 3: audio post-commit, true.
        let stats = run_cleanup_interruptible(&conn, &mgr, &mut month(), &stop_after(2)).unwrap();

        assert_eq!(stats.outcome, CleanupOutcome::StopObserved);
        assert_eq!(
            stats.screenshots_deleted, 3,
            "the exhausted screenshot table must still be counted"
        );
        assert_eq!(
            stats.audio_segments_deleted, CLEANUP_BATCH_SIZE,
            "and the one committed audio batch"
        );
        assert_eq!(
            stats.bytes_freed,
            ((3 + CLEANUP_BATCH_SIZE) * FIXTURE_BYTES.len()) as u64,
            "bytes_freed must accumulate across both tables"
        );
    }

    #[test]
    fn a_batch_costs_at_most_two_predicate_calls() {
        // NFR-4. Equality rather than `<=`, even though NFR-4 states an upper
        // bound: a predicate called once per batch and cached satisfies `<=`
        // while missing every stop that arrives after the SELECT.
        let conn = setup_db();
        let (_dir, mgr) = temp_media_mgr();
        for i in 0..CLEANUP_BATCH_SIZE * 2 {
            insert_aged_shot_with_file(&conn, &mgr, i);
        }

        let calls = std::sync::Arc::new(AtomicUsize::new(0));
        let stop: crate::StopSignal = {
            let calls = std::sync::Arc::clone(&calls);
            std::sync::Arc::new(move || {
                calls.fetch_add(1, AtomicOrdering::Relaxed);
                false
            })
        };

        let stats = run_cleanup_interruptible(&conn, &mgr, &mut month(), &stop).unwrap();

        assert_eq!(stats.outcome, CleanupOutcome::Completed);
        // Two committed full batches at two calls each, then one pre-batch
        // check on the empty probe that ends the loop. The audio table and the
        // spans add one each, before their own empty batch.
        assert_eq!(
            calls.load(AtomicOrdering::Relaxed),
            2 * 2 + 1 + 1 + 1,
            "two calls per committed batch, plus one per empty probe — pinned \
             exactly, because an upper bound would admit a cached predicate"
        );
    }

    fn aged_shots(conn: &Connection, mgr: &MediaManager, batches: usize) {
        for i in 0..CLEANUP_BATCH_SIZE * batches {
            insert_aged_shot_with_file(conn, mgr, i);
        }
    }

    #[test]
    fn a_capture_can_write_in_every_pause() {
        let (dir, mgr) = temp_media_mgr();
        let open = || {
            let conn = Connection::open(dir.path().join("t.db")).unwrap();
            schema::setup_connection(&conn).unwrap();
            conn
        };
        let conn = open();
        schema::migrate(&conn).unwrap();
        aged_shots(&conn, &mgr, 3);
        let capture = open();
        // Fail at once if the run still holds a lock.
        capture.pragma_update(None, "busy_timeout", 0).unwrap();

        let left = std::cell::RefCell::new(Vec::new());
        let never: StopSignal = Arc::new(|| false);
        run_cleanup_with_pause(&conn, &mgr, &mut month(), &never, &|| {
            insert_aged_audio(&capture, 1);
            left.borrow_mut().push(surviving_shots(&capture) as usize);
        })
        .unwrap();

        // The last three come before the empty screenshot batch, the audio one
        // and the span one.
        assert_eq!(
            left.into_inner(),
            [2 * CLEANUP_BATCH_SIZE, CLEANUP_BATCH_SIZE, 0, 0, 0]
        );
        assert_eq!(surviving_audio(&conn), 5);
    }

    #[test]
    fn a_change_made_in_the_pause_applies_to_the_next_batch() {
        let conn = setup_db();
        let (_dir, mgr) = temp_media_mgr();
        aged_shots(&conn, &mgr, 3);
        let never: StopSignal = Arc::new(|| false);

        let stats = run_cleanup_with_pause(&conn, &mgr, &mut month(), &never, &|| {
            conn.execute(
                "UPDATE config SET value = '365' WHERE key = 'retention_days'",
                [],
            )
            .unwrap();
        })
        .unwrap();

        assert_eq!(stats.screenshots_deleted, CLEANUP_BATCH_SIZE);
    }

    /// Without a pause between the tables, a change that waits on a short last
    /// screenshot batch could miss the lock and lose a whole audio batch.
    #[test]
    fn a_change_in_the_pause_between_tables_spares_the_audio() {
        let conn = setup_db();
        let (_dir, mgr) = temp_media_mgr();
        insert_aged_shot_with_file(&conn, &mgr, 0);
        insert_aged_audio(&conn, 100);
        let never: StopSignal = Arc::new(|| false);

        let stats = run_cleanup_with_pause(&conn, &mgr, &mut month(), &never, &|| {
            conn.execute(
                "UPDATE config SET value = '0' WHERE key = 'retention_days'",
                [],
            )
            .unwrap();
        })
        .unwrap();

        assert_eq!(stats.screenshots_deleted, 1);
        assert_eq!(surviving_audio(&conn), 1);
    }

    /// Spans on one display that ended `age_days` ago, a millisecond apart.
    fn insert_aged_spans(conn: &Connection, age_days: i64, count: usize) {
        let end = now_millis() - age_days * 86_400 * 1000;
        let rows: Vec<crate::SpanWrite> = (0..count as i64)
            .map(|i| crate::SpanWrite {
                id: None,
                display_id: "1".into(),
                start: end - i - 1_000,
                end: end - i,
                reason: Some(crate::screen_timeline::EndReason::Paused),
            })
            .collect();
        crate::capture_spans::write(conn, &rows).unwrap();
    }

    fn surviving_spans(conn: &Connection) -> usize {
        conn.query_row("SELECT COUNT(*) FROM capture_spans", [], |r| {
            r.get::<_, i64>(0)
        })
        .unwrap() as usize
    }

    #[test]
    fn old_spans_go_and_one_across_the_cutoff_stays() {
        let conn = setup_db();
        let (_dir, mgr) = temp_media_mgr();
        insert_aged_spans(&conn, 100, CLEANUP_BATCH_SIZE + 1);
        insert_aged_spans(&conn, 1, 1);
        conn.execute(
            "UPDATE capture_spans SET start_timestamp = 0 WHERE id = (
                 SELECT MAX(id) FROM capture_spans)",
            [],
        )
        .unwrap();
        let never: StopSignal = Arc::new(|| false);

        let stats = run_cleanup_with_pause(&conn, &mgr, &mut month(), &never, &|| ()).unwrap();

        assert_eq!(stats.capture_spans_deleted, CLEANUP_BATCH_SIZE + 1);
        assert_eq!(stats.outcome, CleanupOutcome::Completed);
        assert_eq!(surviving_spans(&conn), 1);
    }

    #[test]
    fn a_stopped_run_leaves_the_newest_spans() {
        let conn = setup_db();
        insert_aged_spans(&conn, 100, CLEANUP_BATCH_SIZE + 1);
        let newest = "SELECT MAX(end_timestamp) FROM capture_spans";
        let last = || conn.query_row(newest, [], |r| r.get::<_, i64>(0)).unwrap();
        let before = last();
        let found = cleanup_spans(&conn, &mut month(), &stop_after(1), &mut || ()).unwrap();
        assert!(found.stopped);
        assert_eq!((surviving_spans(&conn), last()), (1, before));
    }

    #[test]
    fn a_span_that_ends_at_the_cutoff_stays() {
        let conn = setup_db();
        let mut window = month();
        let cutoff = window.cutoff.unwrap();
        insert_aged_spans(&conn, 100, 2);
        for (id, end) in [(1, cutoff), (2, cutoff - 1)] {
            conn.execute(
                "UPDATE capture_spans SET end_timestamp = ?1 WHERE id = ?2",
                [end, id],
            )
            .unwrap();
        }
        let never: StopSignal = Arc::new(|| false);
        let found = cleanup_spans(&conn, &mut window, &never, &mut || ()).unwrap();
        assert_eq!((found.deleted, surviving_spans(&conn)), (1, 1));
    }

    #[test]
    fn forever_picked_after_the_last_audio_batch_saves_the_spans() {
        let conn = setup_db();
        let (_dir, mgr) = temp_media_mgr();
        insert_aged_audio(&conn, 100);
        insert_aged_spans(&conn, 100, 1);
        let never: StopSignal = Arc::new(|| false);

        let stats = run_cleanup_with_pause(&conn, &mgr, &mut month(), &never, &|| {
            if surviving_audio(&conn) == 0 {
                conn.execute(
                    "UPDATE config SET value = '0' WHERE key = 'retention_days'",
                    [],
                )
                .unwrap();
            }
        })
        .unwrap();

        assert_eq!(stats.audio_segments_deleted, 1);
        assert_eq!(surviving_spans(&conn), 1);
    }

    #[test]
    fn a_longer_period_picked_during_the_run_saves_newer_spans() {
        let conn = setup_db();
        let (_dir, mgr) = temp_media_mgr();
        insert_aged_audio(&conn, 100);
        insert_aged_spans(&conn, 100, 1);
        insert_aged_spans(&conn, 40, 1);
        let never: StopSignal = Arc::new(|| false);

        let stats = run_cleanup_with_pause(&conn, &mgr, &mut month(), &never, &|| {
            conn.execute(
                "UPDATE config SET value = '60' WHERE key = 'retention_days'",
                [],
            )
            .unwrap();
        })
        .unwrap();

        assert_eq!(stats.capture_spans_deleted, 1);
        assert_eq!(surviving_spans(&conn), 1);
    }

    #[test]
    fn a_stop_ends_the_span_batches() {
        // Two empty tables take one check each. The next three are the first
        // span batch before and after, and the second batch before.
        for (checks, deleted) in [(2, 0), (3, 1), (4, 1)] {
            let conn = setup_db();
            let (_dir, mgr) = temp_media_mgr();
            insert_aged_spans(&conn, 100, CLEANUP_BATCH_SIZE * 2);
            let stats =
                run_cleanup_with_pause(&conn, &mgr, &mut month(), &stop_after(checks), &|| ())
                    .unwrap();
            assert_eq!(stats.outcome, CleanupOutcome::StopObserved, "{checks}");
            assert_eq!(
                stats.capture_spans_deleted,
                deleted * CLEANUP_BATCH_SIZE,
                "{checks}"
            );
        }
    }

    /// The stop turns false again, so only the early return spares the span.
    #[test]
    fn an_audio_table_stop_does_not_fall_through_to_spans() {
        let conn = setup_db();
        let (_dir, mgr) = temp_media_mgr();
        insert_aged_audio(&conn, 100);
        insert_aged_spans(&conn, 100, 1);
        let checks = AtomicUsize::new(0);
        // The empty screenshot table takes the first check.
        let stop: StopSignal = Arc::new(move || checks.fetch_add(1, AtomicOrdering::Relaxed) == 1);
        let stats = run_cleanup_with_pause(&conn, &mgr, &mut month(), &stop, &|| ()).unwrap();
        assert_eq!(stats.outcome, CleanupOutcome::StopObserved);
        assert_eq!(surviving_spans(&conn), 1);
    }

    #[test]
    fn a_span_batch_waits_for_the_lock_and_reads_the_setting_again() {
        let (dir, mgr) = temp_media_mgr();
        let open = || {
            let conn = Connection::open(dir.path().join("t.db")).unwrap();
            schema::setup_connection(&conn).unwrap();
            conn
        };
        let writer = open();
        schema::migrate(&writer).unwrap();
        insert_aged_spans(&writer, 100, 1);
        let conn = open();
        writer
            .execute_batch(
                "BEGIN IMMEDIATE;
                 UPDATE config SET value = '0' WHERE key = 'retention_days';",
            )
            .unwrap();
        let mut window = month();
        std::thread::scope(|scope| {
            let run = scope.spawn(move || {
                conn.pragma_update(None, "busy_timeout", 60_000).unwrap();
                let never: StopSignal = Arc::new(|| false);
                cleanup_spans(&conn, &mut window, &never, &mut || ()).unwrap()
            });
            std::thread::sleep(std::time::Duration::from_millis(200));
            writer.execute_batch("COMMIT").unwrap();
            assert_eq!(run.join().unwrap().deleted, 0);
        });
        drop(mgr);
        assert_eq!(surviving_spans(&writer), 1);
    }

    #[test]
    fn a_stop_in_the_pause_deletes_nothing_more() {
        let conn = setup_db();
        let (_dir, mgr) = temp_media_mgr();
        aged_shots(&conn, &mgr, 3);
        let stopped = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let stop: StopSignal = {
            let stopped = Arc::clone(&stopped);
            Arc::new(move || stopped.load(AtomicOrdering::Relaxed))
        };

        let stats = run_cleanup_with_pause(&conn, &mgr, &mut month(), &stop, &|| {
            stopped.store(true, AtomicOrdering::Relaxed);
        })
        .unwrap();

        assert_eq!(stats.outcome, CleanupOutcome::StopObserved);
        assert_eq!(stats.screenshots_deleted, CLEANUP_BATCH_SIZE);
    }

    /// Runs cleanup on a new connection while another one holds the write lock
    /// and runs `held`. Returns the rows deleted and whether the file survived.
    /// A new connection matters. A deferred transaction there fails at once.
    fn run_behind_a_writer(held: &str) -> (usize, bool) {
        let (dir, mgr) = temp_media_mgr();
        let db = dir.path().join("t.db");
        let writer = Connection::open(&db).unwrap();
        schema::setup_connection(&writer).unwrap();
        schema::migrate(&writer).unwrap();
        insert_aged_shot_with_file(&writer, &mgr, 0);
        let file = dir.path().join("screenshots/s0.heif");
        writer.execute_batch("BEGIN IMMEDIATE").unwrap();
        writer.execute_batch(held).unwrap();

        std::thread::scope(|scope| {
            let (started, ready) = std::sync::mpsc::channel();
            let run = scope.spawn(move || {
                let conn = Connection::open(&db).unwrap();
                schema::setup_connection(&conn).unwrap();
                conn.pragma_update(None, "busy_timeout", 60_000).unwrap();
                started.send(()).unwrap();
                let never: StopSignal = Arc::new(|| false);
                run_cleanup_interruptible(&conn, &mgr, &mut month(), &never)
                    .unwrap()
                    .screenshots_deleted
            });
            ready.recv().unwrap();
            std::thread::sleep(std::time::Duration::from_millis(200));
            let kept = file.exists();
            writer.execute_batch("COMMIT").unwrap();
            assert!(kept, "a file went before the run had the lock");
            (run.join().unwrap(), file.exists())
        })
    }

    #[test]
    fn a_batch_waits_for_the_lock_before_it_deletes_a_file() {
        assert_eq!(run_behind_a_writer(""), (1, false));
    }

    #[test]
    fn a_longer_period_stored_while_a_batch_waits_is_used() {
        let longer = "UPDATE config SET value = '365' WHERE key = 'retention_days'";
        assert_eq!(run_behind_a_writer(longer), (0, true));
    }

    #[test]
    fn a_stop_during_a_full_batch_skips_the_pause() {
        let conn = setup_db();
        let (_dir, mgr) = temp_media_mgr();
        aged_shots(&conn, &mgr, 2);
        run_cleanup_with_pause(&conn, &mgr, &mut month(), &stop_after(1), &|| {
            panic!("a stop seen after a full batch must end the run at once")
        })
        .unwrap();
        assert_eq!(surviving_shots(&conn) as usize, CLEANUP_BATCH_SIZE);
    }

    #[test]
    fn a_run_pauses_before_every_batch_but_the_first() {
        let conn = setup_db();
        let (_dir, mgr) = temp_media_mgr();
        aged_shots(&conn, &mgr, 2);
        for _ in 0..CLEANUP_BATCH_SIZE {
            insert_aged_audio(&conn, 100);
        }
        let never: StopSignal = Arc::new(|| false);
        let pauses = std::cell::Cell::new(0);
        run_cleanup_with_pause(&conn, &mgr, &mut month(), &never, &|| {
            pauses.set(pauses.get() + 1)
        })
        .unwrap();
        // Three screenshot batches, two audio ones and one for spans, each
        // table's last empty.
        assert_eq!(pauses.get(), 5);
    }

    /// The run is empty, so its three batches take almost no time of their own.
    #[test]
    fn a_real_run_sleeps_between_batches() {
        let conn = setup_db();
        let (_dir, mgr) = temp_media_mgr();
        let never: StopSignal = Arc::new(|| false);
        let start = std::time::Instant::now();
        run_cleanup_interruptible(&conn, &mgr, &mut month(), &never).unwrap();
        assert!(start.elapsed() >= BATCH_PAUSE);
    }

    #[test]
    fn a_run_stops_within_one_batch_of_the_signal() {
        // NFR-1, stated executably: a run never deletes more than the batches
        // already committed when the signal arrived, plus one. Sweeps the six
        // arrival points from batch 1's post-commit check to batch 4's
        // pre-batch. (Batch 1's pre-batch check is `n = 0`, which `(n - 1)`
        // cannot express; `a_stop_before_any_work_deletes_nothing` covers it.)
        // The derivation of the expected count is in the plan.

        // Two checks per batch is NFR-4, pinned by
        // `a_batch_costs_at_most_two_predicate_calls`.
        const CHECKS_PER_BATCH: usize = 2;

        for n in 1..=6 {
            let conn = setup_db();
            let (_dir, mgr) = temp_media_mgr();
            let total = CLEANUP_BATCH_SIZE * 5;
            for i in 0..total {
                insert_aged_shot_with_file(&conn, &mgr, i);
            }

            let stats =
                run_cleanup_interruptible(&conn, &mgr, &mut month(), &stop_after(n)).unwrap();

            let expected = CLEANUP_BATCH_SIZE * ((n - 1) / CHECKS_PER_BATCH + 1);
            assert_eq!(stats.outcome, CleanupOutcome::StopObserved, "n={n}");
            assert_eq!(
                stats.screenshots_deleted, expected,
                "n={n}: the batch the signal landed in may finish, and no later \
                 one may start"
            );
            assert_eq!(
                surviving_shots(&conn) as usize,
                total - expected,
                "n={n}: the rest of the table must be untouched"
            );
        }
    }

    /// NFR-3. Not a check — it asserts nothing and prints a duration.
    /// `#[ignore]` keeps it out of CI, which is what the design asks for: one
    /// number, recorded once, not a repeatable benchmark.
    ///
    /// Run with:
    ///   cargo test -p chronicle-storage measure_one_ -- --ignored --nocapture
    #[test]
    #[ignore = "measurement, not a check"]
    fn measure_one_screenshot_batch() {
        let conn = setup_db();
        let (_dir, mgr) = temp_media_mgr();
        std::fs::create_dir_all(mgr.base_dir().join("screenshots")).unwrap();
        let image = vec![0u8; 450 * 1024];
        for i in 0..CLEANUP_BATCH_SIZE {
            let path = mgr
                .base_dir()
                .join("screenshots")
                .join(format!("s{i}.heif"));
            // `du -sh` says 3.5G across 7,943 screenshots on this machine,
            // measured 2026-09-10 — binary, so ~462 KiB each; 450 KiB here.
            mgr.write_file(&path, &image).unwrap();
            let meta = ScreenshotMetadata {
                timestamp: now_millis() - 100 * 86_400 * 1000,
                display_id: "display1".into(),
                app_name: Some("Terminal".into()),
                app_bundle_id: Some("com.apple.Terminal".into()),
                window_title: Some("chronicle".into()),
                image_path: path.to_string_lossy().into_owned(),
                ocr_text: Some("lorem ipsum dolor sit amet ".repeat(40)),
                phash: None,
                resolution: None,
                media_offset_ms: None,
                ocr_still_path: None,
                ocr_skipped: false,
            };
            screenshots::insert(&conn, &meta).unwrap();
        }

        let never: StopSignal = Arc::new(|| false);
        let start = std::time::Instant::now();
        let out =
            cleanup_screenshots(&conn, &mgr, &mut up_to_now(), &never, &mut || (), &mut 0).unwrap();
        let elapsed = start.elapsed();

        // `freed` too: `cleanup_screenshots` swallows unlink failures as warnings,
        // so a fixture whose paths fall outside the manager's base would print
        // an identical row count while measuring no file I/O at all.
        println!(
            "screenshot batch: {} rows, {} bytes freed, in {elapsed:?}",
            out.deleted, out.freed
        );
    }

    /// The largest batch a video store gives: 500 picked rows that round up to
    /// two whole files of 600 rows each, one per display, as two displays at
    /// 2 fps give in 5 minutes. Every row has OCR text, so the FTS triggers
    /// fire on each delete. Compare it with `measure_one_screenshot_batch` and
    /// with `CLEANUP_GRACE` in the daemon. A number recorded once, not a
    /// repeatable benchmark.
    ///
    /// Run with:
    ///   cargo test -p chronicle-storage measure_one_ -- --ignored --nocapture
    #[test]
    #[ignore = "measurement, not a check"]
    fn measure_one_video_batch() {
        let conn = setup_db();
        let (_dir, mgr) = temp_media_mgr();
        std::fs::create_dir_all(mgr.base_dir().join("screenshots")).unwrap();
        let video = vec![0u8; 20 * 1024 * 1024];
        let start_ms = now_millis() - 100 * 86_400 * 1000;
        let files: Vec<PathBuf> = ["display1", "display2"]
            .iter()
            .map(|display| {
                let path = mgr
                    .base_dir()
                    .join("screenshots")
                    .join(format!("{display}.mov"));
                mgr.write_file(&path, &video).unwrap();
                path
            })
            .collect();
        for i in 0..600i64 {
            for (d, path) in files.iter().enumerate() {
                let meta = ScreenshotMetadata {
                    timestamp: start_ms + i * 500 + d as i64,
                    display_id: format!("display{}", d + 1),
                    app_name: Some("Terminal".into()),
                    app_bundle_id: Some("com.apple.Terminal".into()),
                    window_title: Some("chronicle".into()),
                    image_path: path.to_string_lossy().into_owned(),
                    ocr_text: Some("lorem ipsum dolor sit amet ".repeat(40)),
                    phash: None,
                    resolution: None,
                    media_offset_ms: Some(i * 500),
                    // A row that OCR is done with has no still left. Inserting
                    // needs one, so it is cleared below.
                    ocr_still_path: Some(format!("/nowhere/{d}_{i}.heif")),
                    ocr_skipped: false,
                };
                screenshots::insert(&conn, &meta).unwrap();
            }
        }
        conn.execute("UPDATE screenshots SET ocr_still_path = NULL", [])
            .unwrap();

        let never: StopSignal = Arc::new(|| false);
        let start = std::time::Instant::now();
        let out =
            cleanup_screenshots(&conn, &mgr, &mut up_to_now(), &never, &mut || (), &mut 0).unwrap();
        let elapsed = start.elapsed();

        assert_eq!(out.deleted, 1_200, "one batch takes both files whole");
        println!(
            "video batch: {} rows, {} bytes freed, in {elapsed:?}",
            out.deleted, out.freed
        );
    }

    /// NFR-3, audio half. CHR-30 gives the production shape as roughly a
    /// third of audio rows carrying transcripts, averaging ~120 characters.
    /// This seeds 167 of 500 rows with a 132-character string, so the FTS
    /// delete triggers index a realistic amount of text — they fire on all 500
    /// rows either way, since `audio_ad` has no `WHEN` clause.
    #[test]
    #[ignore = "measurement, not a check"]
    fn measure_one_audio_batch() {
        let conn = setup_db();
        let (_dir, mgr) = temp_media_mgr();
        // ~6 KB is one 30-second Opus segment at this daemon's encoder
        // settings. Not re-measured here; the live figure is not readable
        // without touching the user's recordings.
        let data = vec![0u8; 6 * 1024];
        for i in 0..CLEANUP_BATCH_SIZE {
            let transcript = if i % 3 == 0 {
                Some("the quick brown fox jumps over the lazy dog ".repeat(3))
            } else {
                None
            };
            insert_aged_audio_with_file(&conn, &mgr, i, &data, transcript);
        }

        let never: StopSignal = Arc::new(|| false);
        let start = std::time::Instant::now();
        let out = cleanup_media(
            &conn,
            &AUDIO_TABLE,
            &mgr,
            &mut up_to_now(),
            &never,
            &mut || (),
            &mut 0,
        )
        .unwrap();
        let elapsed = start.elapsed();

        println!(
            "audio batch: {} rows, {} bytes freed, in {elapsed:?}",
            out.deleted, out.freed
        );
    }

    /// Fails when storage gains a second place that deletes audio rows. Such a
    /// site must also reconcile the playback cache. A text scan cannot see a
    /// table name built at runtime from a non-constant, so review covers that.
    #[test]
    fn audio_rows_are_deleted_only_by_cleanup_media() {
        let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let mut hits = Vec::new();
        let mut files = vec![src.clone()];
        while let Some(path) = files.pop() {
            if path.is_dir() {
                files.extend(std::fs::read_dir(&path).unwrap().map(|e| e.unwrap().path()));
                continue;
            }
            let ext = path.extension().and_then(|e| e.to_str());
            if !matches!(ext, Some("rs" | "sql")) {
                continue;
            }
            let text = std::fs::read_to_string(&path).unwrap();
            let squashed = text
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ")
                .to_lowercase();
            let prod = without_test_module(&squashed);
            let prod = prod.as_str();
            if prod.contains("delete from audio_segments") {
                hits.push(format!("{}: delete from audio_segments", path.display()));
            }
            if ext == Some("rs") {
                let in_retention = path.file_name() == Some("retention.rs".as_ref());
                for (at, _) in prod.match_indices("audio_table") {
                    let before = &prod[..at];
                    let declaration = before.ends_with("const ");
                    let enclosing = enclosing_fn(before);
                    let allowed = in_retention
                        && (declaration
                            || matches!(
                                enclosing.as_deref(),
                                Some("run_cleanup_with_pause" | "sweep_orphans")
                            ));
                    if !allowed {
                        hits.push(format!(
                            "{}: audio_table in fn {enclosing:?}",
                            path.display()
                        ));
                    }
                }
            }
        }
        assert!(
            hits.is_empty(),
            "new audio-row deleter; reconcile the playback cache there too:\n{}",
            hits.join("\n")
        );
    }

    /// `text` with each `#[cfg(test)] mod <name> { ... }` block removed, braces
    /// matched by depth.
    fn without_test_module(text: &str) -> String {
        let mut out = String::with_capacity(text.len());
        let mut rest = text;
        while let Some(at) = rest.find("#[cfg(test)] mod ") {
            out.push_str(&rest[..at]);
            let Some(open) = rest[at..].find('{') else {
                return out;
            };
            let mut depth = 0usize;
            let mut end = rest.len();
            for (i, c) in rest[at + open..].char_indices() {
                match c {
                    '{' => depth += 1,
                    '}' => {
                        depth -= 1;
                        if depth == 0 {
                            end = at + open + i + 1;
                            break;
                        }
                    }
                    _ => {}
                }
            }
            rest = &rest[end..];
        }
        out.push_str(rest);
        out
    }

    /// The name of the last `fn <name>(` or `fn <name><` in `before`.
    fn enclosing_fn(before: &str) -> Option<String> {
        before.rmatch_indices("fn ").find_map(|(i, _)| {
            let rest = &before[i + 3..];
            let name: String = rest
                .chars()
                .take_while(|c| c.is_alphanumeric() || *c == '_')
                .collect();
            (!name.is_empty() && rest[name.len()..].starts_with(['(', '<'])).then_some(name)
        })
    }

    const T: i64 = 2_000_000_000_000;
    const DAY_MS: i64 = 86_400_000;

    #[test]
    fn run_window_starts_from_the_trusted_time() {
        let conn = setup_db();
        let mut window = RunWindow::at(30, T, 0).unwrap();
        assert_eq!(
            window.next_cutoff_at(&conn, T + 1).unwrap(),
            Some(T - 30 * DAY_MS)
        );
    }

    #[test]
    fn a_clock_jump_after_the_assessment_deletes_nothing_extra() {
        let conn = setup_db();
        let mut window = RunWindow::at(30, T, 0).unwrap();
        assert_eq!(
            window.next_cutoff_at(&conn, T + 60 * DAY_MS).unwrap(),
            Some(T - 30 * DAY_MS)
        );
    }

    #[test]
    fn later_batches_subtract_the_doubt() {
        let conn = setup_db();
        let doubt = 59 * DAY_MS;
        let mut window = RunWindow::at(30, T, doubt).unwrap();
        assert_eq!(
            window.next_cutoff_at(&conn, T + doubt - 10_000).unwrap(),
            Some(T - 10_000 - 30 * DAY_MS)
        );
    }

    #[test]
    fn the_hold_line_spells_durations_in_days_hours_and_seconds() {
        assert_eq!(span(59 * DAY_MS), "59 d 0 h");
        assert_eq!(span(90 * 60_000), "1 h 30 min");
        assert_eq!(span(-4_000), "-4 s");
    }

    #[test]
    fn begin_run_reads_the_setting_in_its_own_transaction() {
        let reading = ClockReading {
            wall_ms: T,
            mono_ms: Some(1_000),
            boot: Some("a".into()),
        };
        for (stored, ended) in [("0", Retention::Disabled), ("abc", Retention::Invalid)] {
            let conn = setup_db();
            crate::write_config(&conn, "retention_days", stored).unwrap();
            let start = begin_run(&conn, reading.clone(), None).unwrap();
            assert!(
                matches!(start, RunStart::Ended(r) if r == ended),
                "{stored}"
            );
            assert_eq!(
                stored_clock_row(&conn),
                None,
                "{stored}: no clock state may be written"
            );
        }
        let conn = setup_db();
        assert!(matches!(
            begin_run(&conn, reading, None).unwrap(),
            RunStart::Ready(_)
        ));
        assert!(stored_clock_row(&conn).is_some());
    }

    fn stored_clock_row(conn: &Connection) -> Option<String> {
        conn.query_row(
            "SELECT value FROM config WHERE key = ?1",
            [trusted_clock::STATE_KEY],
            |r| r.get(0),
        )
        .ok()
    }

    /// `n` orphan screenshot files with no rows, modified at `mtime`.
    fn orphans_at(dir: &Path, n: usize, mtime: std::time::SystemTime) -> Vec<PathBuf> {
        let shots = dir.join("screenshots");
        std::fs::create_dir_all(&shots).unwrap();
        (0..n)
            .map(|i| {
                let path = shots.join(format!("orphan-{i}-{}.heif", mtime_ms(mtime)));
                std::fs::write(&path, b"x").unwrap();
                std::fs::File::options()
                    .write(true)
                    .open(&path)
                    .unwrap()
                    .set_modified(mtime)
                    .unwrap();
                path
            })
            .collect()
    }

    fn mtime_ms(t: std::time::SystemTime) -> u128 {
        t.duration_since(std::time::UNIX_EPOCH).unwrap().as_millis()
    }

    fn ms_ago(ms: u64) -> std::time::SystemTime {
        std::time::SystemTime::now() - std::time::Duration::from_millis(ms)
    }

    #[test]
    fn before_trusted_handles_a_trusted_time_before_the_epoch() {
        let ms = std::time::Duration::from_millis;
        let epoch = std::time::UNIX_EPOCH;
        assert!(
            !before_trusted(epoch - ms(1), -5_000),
            "after a pre-epoch trusted time"
        );
        assert!(before_trusted(epoch - ms(6_000), -5_000));
        assert!(!before_trusted(epoch, 0), "a tie is kept");
        assert!(before_trusted(epoch + ms(1), 2));
    }

    #[test]
    fn sweep_skips_files_newer_than_trusted_now() {
        let conn = setup_db();
        let dir = tempfile::tempdir().unwrap();
        let old = orphans_at(dir.path(), 1, ms_ago(10 * DAY_MS as u64));
        let recent = orphans_at(dir.path(), 1, ms_ago(DAY_MS as u64));
        let media_mgr = crate::media::MediaManager::new(dir.path().to_path_buf()).unwrap();
        let trusted = now_millis() - 5 * DAY_MS;

        sweep_orphans(&conn, &media_mgr, &never(), trusted).unwrap();

        assert!(!old[0].exists());
        assert!(recent[0].exists(), "newer than the trusted present");
    }

    #[test]
    fn twenty_one_wall_clock_orphans_still_refuse_when_one_is_newer_than_trusted_now() {
        let conn = setup_db();
        let dir = tempfile::tempdir().unwrap();
        let mut files = orphans_at(dir.path(), 20, ms_ago(10 * DAY_MS as u64));
        files.extend(orphans_at(dir.path(), 1, ms_ago(DAY_MS as u64)));
        let media_mgr = crate::media::MediaManager::new(dir.path().to_path_buf()).unwrap();
        let trusted = now_millis() - 5 * DAY_MS;

        assert_eq!(
            sweep_orphans(&conn, &media_mgr, &never(), trusted).unwrap(),
            0
        );
        assert!(
            files.iter().all(|f| f.exists()),
            "21 by the wall-clock rule refuses all"
        );
    }
}
