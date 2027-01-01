use std::path::{Path, PathBuf};

use rusqlite::{Connection, OptionalExtension, Row, Transaction, TransactionBehavior, params};

use crate::error::Result;
use crate::models::{FailedOcr, OcrWrite, PendingOcr, Screenshot, ScreenshotMetadata};

fn row_to_screenshot(row: &Row<'_>) -> rusqlite::Result<Screenshot> {
    Ok(Screenshot {
        id: row.get(0)?,
        timestamp: row.get(1)?,
        display_id: row.get(2)?,
        app_name: row.get(3)?,
        app_bundle_id: row.get(4)?,
        window_title: row.get(5)?,
        image_path: row.get(6)?,
        ocr_text: row.get(7)?,
        phash: row.get(8)?,
        resolution: row.get(9)?,
        created_at: row.get(10)?,
    })
}

pub(crate) fn insert(conn: &Connection, meta: &ScreenshotMetadata) -> Result<i64> {
    conn.execute(
        "INSERT INTO screenshots (timestamp, display_id, app_name, app_bundle_id, window_title,
             image_path, ocr_text, phash, resolution, media_offset_ms, ocr_still_path, ocr_skipped,
             ocr_completed_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12,
             iif(?12, unixepoch('subsec') * 1000, NULL))",
        params![
            meta.timestamp,
            meta.display_id,
            meta.app_name,
            meta.app_bundle_id,
            meta.window_title,
            meta.image_path,
            meta.ocr_text,
            meta.phash,
            meta.resolution,
            meta.media_offset_ms,
            meta.ocr_still_path,
            meta.ocr_skipped,
        ],
    )?;
    Ok(conn.last_insert_rowid())
}

#[cfg(test)]
pub(crate) fn get(conn: &Connection, id: i64) -> Result<Screenshot> {
    let screenshot = conn.query_row(
        "SELECT id, timestamp, display_id, app_name, app_bundle_id, window_title, image_path, ocr_text, phash, resolution, created_at
         FROM screenshots WHERE id = ?1",
        params![id],
        row_to_screenshot,
    )?;
    Ok(screenshot)
}

pub(crate) fn get_timeline(
    conn: &Connection,
    start: i64,
    end: i64,
    display_id: Option<&str>,
) -> Result<Vec<Screenshot>> {
    let results = match display_id {
        Some(did) => {
            let mut stmt = conn.prepare(
                "SELECT id, timestamp, display_id, app_name, app_bundle_id, window_title, image_path, ocr_text, phash, resolution, created_at
                 FROM screenshots
                 WHERE timestamp >= ?1 AND timestamp <= ?2 AND display_id = ?3
                 ORDER BY timestamp ASC",
            )?;
            let rows = stmt.query_map(params![start, end, did], row_to_screenshot)?;
            rows.collect::<std::result::Result<Vec<_>, _>>()?
        }
        None => {
            let mut stmt = conn.prepare(
                "SELECT id, timestamp, display_id, app_name, app_bundle_id, window_title, image_path, ocr_text, phash, resolution, created_at
                 FROM screenshots
                 WHERE timestamp >= ?1 AND timestamp <= ?2
                 ORDER BY timestamp ASC",
            )?;
            let rows = stmt.query_map(params![start, end], row_to_screenshot)?;
            rows.collect::<std::result::Result<Vec<_>, _>>()?
        }
    };
    Ok(results)
}

/// Reads the temporary still and attempt count of the row at `id` that reads
/// `ocr_path`. `condition` has to hold for the row. Runs inside the caller's
/// write transaction. `None` when no row matches. `?3` in `condition` is
/// `extra`.
fn still_of_matching(
    tx: &Transaction<'_>,
    id: i64,
    ocr_path: &Path,
    condition: &'static str,
    extra: &dyn rusqlite::ToSql,
) -> Result<Option<(Option<String>, i64)>> {
    Ok(tx
        .query_row(
            &format!(
                "SELECT ocr_still_path, ocr_attempts FROM screenshots
                 WHERE id = ?1 AND COALESCE(ocr_still_path, image_path) = ?2 AND {condition}"
            ),
            params![id, ocr_path.to_string_lossy(), extra],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?)
}

/// Text applies only to a row without text. An empty result applies only to a
/// row that has not completed. `ocr_path` is the file OCR read.
pub(crate) fn complete_ocr(
    conn: &Connection,
    id: i64,
    ocr_path: &Path,
    text: &str,
) -> Result<OcrWrite> {
    let text = Some(text).filter(|t| !t.trim().is_empty());
    let tx = Transaction::new_unchecked(conn, TransactionBehavior::Immediate)?;
    let condition = "ocr_text IS NULL AND (?3 IS NOT NULL OR ocr_completed_at IS NULL)";
    let Some((still, _)) = still_of_matching(&tx, id, ocr_path, condition, &text)? else {
        return Ok(OcrWrite::Unchanged);
    };
    tx.execute(
        "UPDATE screenshots
         SET ocr_text = ?2, ocr_completed_at = unixepoch('subsec') * 1000, ocr_still_path = NULL
         WHERE id = ?1 AND COALESCE(ocr_still_path, image_path) = ?3",
        params![id, text, ocr_path.to_string_lossy()],
    )?;
    tx.commit()?;
    Ok(OcrWrite::Changed {
        cleared_still: still.map(PathBuf::from),
    })
}

/// Failed OCR attempts after which a screenshot is given up.
pub const MAX_OCR_ATTEMPTS: u32 = 3;

/// `?1` is the attempt count, `?2` the id to stay below.
pub(crate) const PENDING_QUERY: &str =
    "SELECT id, COALESCE(ocr_still_path, image_path) FROM screenshots
     WHERE ocr_completed_at IS NULL AND ocr_text IS NULL AND ocr_attempts = ?1 AND id < ?2
     ORDER BY id DESC LIMIT ?3";

/// `still_of_matching` always binds `?3`, so a condition with no use for it
/// still names it. `?3 IS NULL` with a NULL argument is always true.
const WAITING: &str = "ocr_completed_at IS NULL AND ocr_text IS NULL AND ?3 IS NULL";

pub(crate) fn record_failed_ocr(conn: &Connection, id: i64, ocr_path: &Path) -> Result<FailedOcr> {
    let tx = Transaction::new_unchecked(conn, TransactionBehavior::Immediate)?;
    let Some((still, attempts)) = still_of_matching(&tx, id, ocr_path, WAITING, &None::<i64>)?
    else {
        return Ok(FailedOcr::Unchanged);
    };
    let gave_up = attempts.saturating_add(1) >= i64::from(MAX_OCR_ATTEMPTS);
    tx.execute(
        "UPDATE screenshots SET ocr_attempts = ocr_attempts + 1,
             ocr_still_path = iif(?2, NULL, ocr_still_path)
         WHERE id = ?1 AND COALESCE(ocr_still_path, image_path) = ?3",
        params![id, gave_up, ocr_path.to_string_lossy()],
    )?;
    tx.commit()?;
    Ok(if gave_up {
        FailedOcr::GaveUp {
            cleared_still: still.map(PathBuf::from),
        }
    } else {
        FailedOcr::Counted
    })
}

pub(crate) fn give_up_ocr(conn: &Connection, id: i64, ocr_path: &Path) -> Result<OcrWrite> {
    let tx = Transaction::new_unchecked(conn, TransactionBehavior::Immediate)?;
    let Some((still, _)) = still_of_matching(&tx, id, ocr_path, WAITING, &None::<i64>)? else {
        return Ok(OcrWrite::Unchanged);
    };
    tx.execute(
        "UPDATE screenshots SET ocr_attempts = ?2, ocr_still_path = NULL
         WHERE id = ?1 AND COALESCE(ocr_still_path, image_path) = ?3",
        params![id, MAX_OCR_ATTEMPTS, ocr_path.to_string_lossy()],
    )?;
    tx.commit()?;
    Ok(OcrWrite::Changed {
        cleared_still: still.map(PathBuf::from),
    })
}

pub(crate) fn pending_ocr(
    conn: &Connection,
    attempts: u32,
    below_id: i64,
    limit: u32,
) -> Result<Vec<PendingOcr>> {
    let mut stmt = conn.prepare(PENDING_QUERY)?;
    let rows = stmt.query_map(params![attempts, below_id, limit], |row| {
        Ok(PendingOcr {
            id: row.get(0)?,
            ocr_path: PathBuf::from(row.get::<_, String>(1)?),
        })
    })?;
    Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
}

pub(crate) fn needs_ocr(
    conn: &Connection,
    id: i64,
    ocr_path: &Path,
    attempts: u32,
) -> Result<bool> {
    Ok(conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM screenshots
         WHERE id = ?1 AND COALESCE(ocr_still_path, image_path) = ?2
           AND ocr_completed_at IS NULL AND ocr_text IS NULL AND ocr_attempts = ?3)",
        params![id, ocr_path.to_string_lossy(), attempts],
        |row| row.get(0),
    )?)
}

/// Whether any row names `path` as its image or its temporary still.
pub(crate) fn names_file(conn: &Connection, path: &Path) -> Result<bool> {
    Ok(conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM screenshots WHERE image_path = ?1)
             OR EXISTS(SELECT 1 FROM screenshots WHERE ocr_still_path = ?1)",
        params![path.to_string_lossy()],
        |row| row.get(0),
    )?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::schema;

    fn setup_db() -> Connection {
        let conn = Connection::open_in_memory().unwrap();
        schema::setup_connection(&conn).unwrap();
        schema::migrate(&conn).unwrap();
        conn
    }

    fn sample_meta() -> ScreenshotMetadata {
        ScreenshotMetadata {
            timestamp: 1_700_000_000_000,
            display_id: "display1".into(),
            app_name: Some("Safari".into()),
            app_bundle_id: Some("com.apple.Safari".into()),
            window_title: Some("Google".into()),
            image_path: "/data/screenshots/shot.heif".into(),
            ocr_text: Some("Hello world login button".into()),
            phash: None,
            resolution: Some("2560x1440".into()),
            media_offset_ms: None,
            ocr_still_path: None,
            ocr_skipped: false,
        }
    }

    #[test]
    fn insert_and_get_screenshot() {
        let conn = setup_db();
        let meta = sample_meta();
        let id = insert(&conn, &meta).unwrap();
        assert!(id > 0);

        let screenshot = get(&conn, id).unwrap();
        assert_eq!(screenshot.id, id);
        assert_eq!(screenshot.timestamp, meta.timestamp);
        assert_eq!(screenshot.display_id, meta.display_id);
        assert_eq!(screenshot.app_name, meta.app_name);
        assert_eq!(screenshot.app_bundle_id, meta.app_bundle_id);
        assert_eq!(screenshot.window_title, meta.window_title);
        assert_eq!(screenshot.image_path, meta.image_path);
        assert_eq!(screenshot.ocr_text, meta.ocr_text);
        assert_eq!(screenshot.resolution, meta.resolution);
        assert!(screenshot.created_at > 0);
    }

    #[test]
    fn get_timeline_filters_by_range_and_display() {
        let conn = setup_db();

        // Insert 3 screenshots: 2 in range on display1, 1 out of range
        let mut m1 = sample_meta();
        m1.timestamp = 1000;
        m1.display_id = "display1".into();
        insert(&conn, &m1).unwrap();

        let mut m2 = sample_meta();
        m2.timestamp = 2000;
        m2.display_id = "display1".into();
        insert(&conn, &m2).unwrap();

        let mut m3 = sample_meta();
        m3.timestamp = 3000;
        m3.display_id = "display2".into();
        insert(&conn, &m3).unwrap();

        // All in range, no display filter
        let all = get_timeline(&conn, 500, 3500, None).unwrap();
        assert_eq!(all.len(), 3);

        // Range filter: only 1000..2500
        let ranged = get_timeline(&conn, 500, 2500, None).unwrap();
        assert_eq!(ranged.len(), 2);

        // Display filter
        let filtered = get_timeline(&conn, 500, 3500, Some("display1")).unwrap();
        assert_eq!(filtered.len(), 2);

        let filtered2 = get_timeline(&conn, 500, 3500, Some("display2")).unwrap();
        assert_eq!(filtered2.len(), 1);
    }

    #[test]
    fn insert_triggers_fts_index() {
        let conn = setup_db();
        let meta = sample_meta(); // ocr_text = "Hello world login button"
        insert(&conn, &meta).unwrap();

        let count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM screenshots_fts WHERE screenshots_fts MATCH 'login'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(count, 1);
    }

    #[test]
    fn insert_stores_a_video_row_and_a_still_row_with_defaults() {
        let conn = setup_db();
        let video = ScreenshotMetadata {
            image_path: "/v.mov".into(),
            ocr_text: None,
            media_offset_ms: Some(1_500),
            ocr_still_path: Some("/s.heif".into()),
            ..sample_meta()
        };
        let id = insert(&conn, &video).unwrap();
        let still = insert(&conn, &sample_meta()).unwrap();
        let media = |id: i64| -> (Option<i64>, Option<String>, bool) {
            conn.query_row(
                "SELECT media_offset_ms, ocr_still_path, ocr_skipped FROM screenshots WHERE id = ?1",
                params![id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap()
        };
        assert_eq!(media(id), (Some(1_500), Some("/s.heif".into()), false));
        assert_eq!(media(still), (None, None, false));
    }

    #[test]
    fn get_nonexistent_id_returns_error() {
        let conn = setup_db();
        let result = get(&conn, 9999);
        assert!(result.is_err());
    }

    /// Insert a row with no text, as capture does.
    fn insert_textless(conn: &Connection, image_path: &str) -> i64 {
        let meta = ScreenshotMetadata {
            image_path: image_path.into(),
            ocr_text: None,
            ..sample_meta()
        };
        insert(conn, &meta).unwrap()
    }

    fn now_ms() -> i64 {
        let now = std::time::SystemTime::now();
        let since = now.duration_since(std::time::UNIX_EPOCH).unwrap();
        since.as_millis() as i64
    }

    /// Whether OCR completed, the stored text, and the failed attempts.
    fn ocr_state(conn: &Connection, id: i64) -> (bool, Option<String>, i64) {
        conn.query_row(
            "SELECT ocr_completed_at IS NOT NULL, ocr_text, ocr_attempts
             FROM screenshots WHERE id = ?1",
            params![id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .unwrap()
    }

    /// Replace the row at `id` with a different image at `new_path`, as SQLite
    /// does when it reuses a deleted row's id.
    fn replace_row(conn: &Connection, id: i64, new_path: &str) {
        conn.execute("DELETE FROM screenshots WHERE id = ?1", params![id])
            .unwrap();
        conn.execute(
            "INSERT INTO screenshots (id, timestamp, display_id, image_path)
             VALUES (?1, 1, 'd', ?2)",
            params![id, new_path],
        )
        .unwrap();
    }

    fn matches(conn: &Connection, word: &str) -> i64 {
        conn.query_row(
            "SELECT COUNT(*) FROM screenshots_fts WHERE screenshots_fts MATCH ?1",
            params![word],
            |r| r.get(0),
        )
        .unwrap()
    }

    fn assert_index_matches_table(conn: &Connection) {
        conn.execute_batch(
            "INSERT INTO screenshots_fts(screenshots_fts, rank) VALUES('integrity-check', 1)",
        )
        .unwrap();
    }

    #[test]
    fn complete_ocr_makes_text_searchable() {
        let conn = setup_db();
        let path = Path::new("/a.heif");
        let id = insert_textless(&conn, "/a.heif");
        assert_eq!(matches(&conn, "dashboard"), 0);

        let before = now_ms();
        assert!(
            complete_ocr(&conn, id, path, "Dashboard settings")
                .unwrap()
                .changed()
        );
        let after = now_ms();

        assert_eq!(
            ocr_state(&conn, id),
            (true, Some("Dashboard settings".into()), 0)
        );
        assert_eq!(matches(&conn, "dashboard"), 1);
        let completed_at: i64 = conn
            .query_row("SELECT ocr_completed_at FROM screenshots", [], |r| r.get(0))
            .unwrap();
        assert!((before..=after).contains(&completed_at), "{completed_at}");
        assert_index_matches_table(&conn);
    }

    #[test]
    fn complete_ocr_records_blank_text_as_no_text() {
        let conn = setup_db();
        for (path, text) in [("/a.heif", ""), ("/b.heif", " \n\t")] {
            let id = insert_textless(&conn, path);
            assert!(
                complete_ocr(&conn, id, Path::new(path), text)
                    .unwrap()
                    .changed()
            );
            assert_eq!(ocr_state(&conn, id), (true, None, 0), "{text:?}");
        }
    }

    #[test]
    fn the_first_text_stays_and_replaces_an_empty_result() {
        let conn = setup_db();
        let path = Path::new("/a.heif");
        let id = insert_textless(&conn, "/a.heif");
        assert!(complete_ocr(&conn, id, path, "").unwrap().changed());
        assert!(!complete_ocr(&conn, id, path, "").unwrap().changed());
        assert_eq!(matches(&conn, "google"), 1, "the window title stays");
        assert_index_matches_table(&conn);
        assert!(complete_ocr(&conn, id, path, "first").unwrap().changed());
        assert!(!complete_ocr(&conn, id, path, "second").unwrap().changed());
        assert!(!complete_ocr(&conn, id, path, "").unwrap().changed());
        assert_eq!(ocr_state(&conn, id), (true, Some("first".into()), 0));
        assert_eq!(matches(&conn, "first"), 1);
        assert_index_matches_table(&conn);
    }

    #[test]
    fn complete_ocr_keeps_text_from_before_migration_005() {
        let conn = setup_db();
        let meta = sample_meta();
        let id = insert(&conn, &meta).unwrap();
        for text in ["new", ""] {
            assert!(
                !complete_ocr(&conn, id, Path::new(&meta.image_path), text)
                    .unwrap()
                    .changed()
            );
        }
        assert_eq!(ocr_state(&conn, id), (false, meta.ocr_text, 0));
    }

    #[test]
    fn complete_ocr_ignores_a_missing_row_and_another_image() {
        let conn = setup_db();
        let old = Path::new("/old.heif");
        let id = insert_textless(&conn, "/old.heif");
        assert!(!complete_ocr(&conn, id + 1, old, "text").unwrap().changed());
        replace_row(&conn, id, "/new.heif");
        assert!(!complete_ocr(&conn, id, old, "text").unwrap().changed());
        assert_eq!(ocr_state(&conn, id), (false, None, 0));
    }

    fn pending_ids(conn: &Connection, attempts: u32) -> Vec<i64> {
        let rows = pending_ocr(conn, attempts, i64::MAX, 10).unwrap();
        rows.into_iter().map(|row| row.id).collect()
    }

    fn assert_not_pending(conn: &Connection, id: i64, path: &Path) {
        for attempts in 0..MAX_OCR_ATTEMPTS {
            assert!(!pending_ids(conn, attempts).contains(&id));
            assert!(!needs_ocr(conn, id, path, attempts).unwrap());
        }
    }

    /// A video row whose temporary still is `still`.
    fn insert_video_row(conn: &Connection, still: &str) -> i64 {
        let meta = ScreenshotMetadata {
            image_path: "/v.mov".into(),
            ocr_text: None,
            media_offset_ms: Some(0),
            ocr_still_path: Some(still.into()),
            ..sample_meta()
        };
        insert(conn, &meta).unwrap()
    }

    fn still_of(conn: &Connection, id: i64) -> Option<String> {
        conn.query_row(
            "SELECT ocr_still_path FROM screenshots WHERE id = ?1",
            params![id],
            |r| r.get(0),
        )
        .unwrap()
    }

    #[test]
    fn ocr_reads_a_video_row_through_its_still() {
        let conn = setup_db();
        let still = Path::new("/s.heif");
        let id = insert_video_row(&conn, "/s.heif");
        let page = pending_ocr(&conn, 0, i64::MAX, 10).unwrap();
        assert_eq!(
            page,
            [PendingOcr {
                id,
                ocr_path: still.into(),
            }]
        );
        assert!(needs_ocr(&conn, id, still, 0).unwrap());
        assert!(!needs_ocr(&conn, id, Path::new("/v.mov"), 0).unwrap());
        assert_eq!(
            complete_ocr(&conn, id, Path::new("/v.mov"), "x").unwrap(),
            OcrWrite::Unchanged
        );

        assert_eq!(
            complete_ocr(&conn, id, still, "kettle").unwrap(),
            OcrWrite::Changed {
                cleared_still: Some(still.into())
            }
        );
        assert_eq!(still_of(&conn, id), None);
        assert_eq!(ocr_state(&conn, id), (true, Some("kettle".into()), 0));
        assert_eq!(matches(&conn, "kettle"), 1);
    }

    #[test]
    fn giving_up_on_a_video_row_clears_its_still() {
        let conn = setup_db();
        let still = Path::new("/s.heif");
        let id = insert_video_row(&conn, "/s.heif");
        assert_eq!(
            give_up_ocr(&conn, id, still).unwrap(),
            OcrWrite::Changed {
                cleared_still: Some(still.into())
            }
        );
        assert_eq!(still_of(&conn, id), None);
        assert_eq!(ocr_state(&conn, id), (false, None, 3));
    }

    #[test]
    fn the_last_failed_attempt_clears_the_still_and_returns_it() {
        let conn = setup_db();
        let still = Path::new("/s.heif");
        let id = insert_video_row(&conn, "/s.heif");
        for _ in 1..MAX_OCR_ATTEMPTS {
            assert_eq!(
                record_failed_ocr(&conn, id, still).unwrap(),
                FailedOcr::Counted
            );
            assert_eq!(still_of(&conn, id).as_deref(), Some("/s.heif"));
        }
        assert_eq!(
            record_failed_ocr(&conn, id, still).unwrap(),
            FailedOcr::GaveUp {
                cleared_still: Some(still.into())
            }
        );
        assert_eq!(still_of(&conn, id), None);
        assert_eq!(ocr_state(&conn, id), (false, None, 3));
    }

    /// Design section 1.3: a completed or given-up video row has no temporary
    /// still and no skip mark. It never comes back as pending.
    #[test]
    fn pending_ocr_never_returns_a_completed_or_given_up_video_row() {
        let conn = setup_db();
        let done = insert_video_row(&conn, "/done.heif");
        complete_ocr(&conn, done, Path::new("/done.heif"), "").unwrap();
        let gone = insert_video_row(&conn, "/gone.heif");
        give_up_ocr(&conn, gone, Path::new("/gone.heif")).unwrap();
        for id in [done, gone] {
            assert_eq!(still_of(&conn, id), None);
            assert_not_pending(&conn, id, Path::new("/v.mov"));
        }
    }

    #[test]
    fn a_failed_attempt_past_the_limit_still_gives_the_row_up() {
        let conn = setup_db();
        let path = Path::new("/a.heif");
        let id = insert_textless(&conn, "/a.heif");
        conn.execute(
            "UPDATE screenshots SET ocr_attempts = 5 WHERE id = ?1",
            params![id],
        )
        .unwrap();
        let failed = record_failed_ocr(&conn, id, path).unwrap();
        assert_eq!(
            failed,
            FailedOcr::GaveUp {
                cleared_still: None
            }
        );
        assert!(failed.changed());
        assert_eq!(ocr_state(&conn, id), (false, None, 6));
    }

    #[test]
    fn writes_on_a_still_row_clear_no_still() {
        let conn = setup_db();
        let path = Path::new("/a.heif");
        let id = insert_textless(&conn, "/a.heif");
        assert_eq!(
            complete_ocr(&conn, id, path, "t").unwrap(),
            OcrWrite::Changed {
                cleared_still: None
            }
        );
        let other = insert_textless(&conn, "/b.heif");
        let path = Path::new("/b.heif");
        for _ in 1..MAX_OCR_ATTEMPTS {
            record_failed_ocr(&conn, other, path).unwrap();
        }
        assert_eq!(
            record_failed_ocr(&conn, other, path).unwrap(),
            FailedOcr::GaveUp {
                cleared_still: None
            }
        );
    }

    #[test]
    fn three_failed_attempts_give_a_row_up() {
        let conn = setup_db();
        let path = Path::new("/a.heif");
        let id = insert_textless(&conn, "/a.heif");
        for attempts in 0..MAX_OCR_ATTEMPTS {
            assert_eq!(pending_ids(&conn, attempts), [id]);
            assert!(needs_ocr(&conn, id, path, attempts).unwrap());
            assert!(record_failed_ocr(&conn, id, path).unwrap().changed());
        }
        assert_not_pending(&conn, id, path);
        assert_eq!(ocr_state(&conn, id), (false, None, 3));

        assert!(complete_ocr(&conn, id, path, "late").unwrap().changed());
        assert_eq!(ocr_state(&conn, id), (true, Some("late".into()), 3));
    }

    #[test]
    fn give_up_ocr_leaves_a_row_not_pending() {
        let conn = setup_db();
        let path = Path::new("/a.heif");
        let id = insert_textless(&conn, "/a.heif");
        assert!(give_up_ocr(&conn, id, path).unwrap().changed());
        assert_not_pending(&conn, id, path);
        assert_eq!(ocr_state(&conn, id), (false, None, 3));
    }

    #[test]
    fn a_failure_changes_no_row_that_has_a_result() {
        let conn = setup_db();
        let empty = insert_textless(&conn, "/empty.heif");
        complete_ocr(&conn, empty, Path::new("/empty.heif"), "").unwrap();
        let text = insert_textless(&conn, "/text.heif");
        complete_ocr(&conn, text, Path::new("/text.heif"), "text").unwrap();
        // A row from before migration 005 can have text and no completion time.
        let old = insert(&conn, &sample_meta()).unwrap();
        for (id, path) in [
            (empty, "/empty.heif"),
            (text, "/text.heif"),
            (old, "/data/screenshots/shot.heif"),
        ] {
            let before = ocr_state(&conn, id);
            assert!(
                !record_failed_ocr(&conn, id, Path::new(path))
                    .unwrap()
                    .changed()
            );
            assert!(!give_up_ocr(&conn, id, Path::new(path)).unwrap().changed());
            assert_not_pending(&conn, id, Path::new(path));
            assert_eq!(ocr_state(&conn, id), before, "{path}");
        }
        assert!(pending_ids(&conn, 0).is_empty());
    }

    #[test]
    fn a_failure_ignores_a_missing_row_and_another_image() {
        let conn = setup_db();
        let old = Path::new("/old.heif");
        let id = insert_textless(&conn, "/old.heif");
        assert!(!record_failed_ocr(&conn, id + 1, old).unwrap().changed());
        assert!(!give_up_ocr(&conn, id + 1, old).unwrap().changed());
        assert!(!needs_ocr(&conn, id + 1, old, 0).unwrap());
        replace_row(&conn, id, "/new.heif");
        assert!(!record_failed_ocr(&conn, id, old).unwrap().changed());
        assert!(!give_up_ocr(&conn, id, old).unwrap().changed());
        assert!(!needs_ocr(&conn, id, old, 0).unwrap());
        assert_eq!(ocr_state(&conn, id), (false, None, 0));
        assert!(needs_ocr(&conn, id, Path::new("/new.heif"), 0).unwrap());
    }

    #[test]
    fn pending_ocr_lists_one_attempt_count_newest_first() {
        let conn = setup_db();
        let ids: Vec<i64> = (0..4)
            .map(|i| insert_textless(&conn, &format!("/{i}.heif")))
            .collect();
        record_failed_ocr(&conn, ids[1], Path::new("/1.heif")).unwrap();

        assert_eq!(pending_ids(&conn, 0), [ids[3], ids[2], ids[0]]);
        assert_eq!(pending_ids(&conn, 1), [ids[1]]);
        let failed = Path::new("/1.heif");
        assert!(!needs_ocr(&conn, ids[1], failed, 0).unwrap());
        assert!(!needs_ocr(&conn, ids[1], failed, 2).unwrap());
        let page = pending_ocr(&conn, 0, ids[3], 1).unwrap();
        assert_eq!(
            page,
            [PendingOcr {
                id: ids[2],
                ocr_path: "/2.heif".into(),
            }]
        );
    }

    #[test]
    fn the_pending_query_reads_its_index() {
        let conn = setup_db();
        let mut stmt = conn
            .prepare(&format!("EXPLAIN QUERY PLAN {PENDING_QUERY}"))
            .unwrap();
        let plan: Vec<String> = stmt
            .query_map(params![0, i64::MAX, 10], |r| r.get(3))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        // A second line would be a sort.
        assert_eq!(plan.len(), 1, "{plan:?}");
        assert!(plan[0].contains("idx_screenshots_ocr_pending"), "{plan:?}");
    }
}
