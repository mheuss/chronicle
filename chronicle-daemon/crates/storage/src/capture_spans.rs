//! Writes to `capture_spans` (ADR-027).

use std::collections::HashSet;

use rusqlite::{Connection, params};

use crate::error::Result;
use crate::screen_timeline::EndReason;

/// One span to store. `id` is `None` until the first write. A later write changes
/// only the end and the reason. Times are clock milliseconds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpanWrite {
    pub id: Option<i64>,
    pub display_id: String,
    pub start: i64,
    pub end: i64,
    /// `None` while the display is still being captured.
    pub reason: Option<EndReason>,
}

/// Store every span in one transaction and return their row ids, in order.
pub(crate) fn write(conn: &Connection, spans: &[SpanWrite]) -> Result<Vec<i64>> {
    let tx = conn.unchecked_transaction()?;
    let mut ids = Vec::with_capacity(spans.len());
    for s in spans {
        let reason = s.reason.map(EndReason::as_str);
        let id = match s.id {
            Some(id) => {
                tx.prepare_cached(
                    "UPDATE capture_spans SET end_timestamp = ?1, end_reason = ?2 WHERE id = ?3",
                )?
                .execute(params![s.end, reason, id])?;
                // A row that is gone is not an error.
                id
            }
            None => {
                tx.prepare_cached(
                    "INSERT INTO capture_spans \
                     (display_id, start_timestamp, end_timestamp, end_reason) \
                     VALUES (?1, ?2, ?3, ?4)",
                )?
                .execute(params![s.display_id, s.start, s.end, reason])?;
                tx.last_insert_rowid()
            }
        };
        ids.push(id);
    }
    tx.commit()?;
    Ok(ids)
}

/// Update the set of rows this process still has open.
pub(crate) fn note_open(open: &mut HashSet<i64>, spans: &[SpanWrite], ids: &[i64]) {
    for (s, id) in spans.iter().zip(ids) {
        if s.reason.is_none() {
            open.insert(*id);
        } else {
            open.remove(id);
        }
    }
}

/// After a failed write, stop counting the spans it would have closed as open.
/// Until a retry works, they end at their last stored end.
pub(crate) fn note_failed(open: &mut HashSet<i64>, spans: &[SpanWrite]) {
    for s in spans.iter().filter(|s| s.reason.is_some()) {
        if let Some(id) = s.id {
            open.remove(&id);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn span(id: Option<i64>, end: i64, reason: Option<EndReason>) -> SpanWrite {
        SpanWrite {
            id,
            display_id: "1".into(),
            start: 1_000,
            end,
            reason,
        }
    }

    #[test]
    fn a_failed_batch_ends_only_the_spans_it_would_have_closed() {
        let mut open = HashSet::from([1, 2]);
        let batch = [
            span(Some(1), 9_000, None),
            span(Some(2), 9_000, Some(EndReason::Paused)),
            span(None, 9_000, Some(EndReason::Paused)),
        ];
        note_failed(&mut open, &batch);
        assert_eq!(open, HashSet::from([1]));
    }

    #[test]
    fn a_span_is_inserted_once_and_then_updated() {
        let conn = Connection::open_in_memory().unwrap();
        crate::schema::setup_connection(&conn).unwrap();
        crate::schema::migrate(&conn).unwrap();
        let ids = write(&conn, &[span(None, 1_000, None), span(None, 2_000, None)]).unwrap();
        let again = [
            span(Some(ids[0]), 3_000, Some(EndReason::Locked)),
            span(Some(ids[1]), 4_000, None),
        ];
        assert_eq!(write(&conn, &again).unwrap(), ids);
        let display: String = conn
            .query_row("SELECT DISTINCT display_id FROM capture_spans", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(display, "1");
        let mut stmt = conn
            .prepare(
                "SELECT id, start_timestamp, end_timestamp, end_reason
                 FROM capture_spans ORDER BY id",
            )
            .unwrap();
        type Row = (i64, i64, i64, Option<String>);
        let rows: Vec<Row> = stmt
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert_eq!(
            rows,
            [
                (ids[0], 1_000, 3_000, Some("locked".into())),
                (ids[1], 1_000, 4_000, None),
            ]
        );
    }

    #[test]
    fn a_failed_span_leaves_the_others_out_too() {
        let conn = Connection::open_in_memory().unwrap();
        crate::schema::setup_connection(&conn).unwrap();
        crate::schema::migrate(&conn).unwrap();
        conn.execute_batch(
            "CREATE TRIGGER fail BEFORE INSERT ON capture_spans WHEN new.end_timestamp = 2000
             BEGIN SELECT RAISE(ABORT, 'forced'); END;",
        )
        .unwrap();
        assert!(write(&conn, &[span(None, 1_000, None), span(None, 2_000, None)]).is_err());
        let rows: i64 = conn
            .query_row("SELECT count(*) FROM capture_spans", [], |r| r.get(0))
            .unwrap();
        assert_eq!(rows, 0);
    }

    #[test]
    fn a_span_can_be_closed_from_the_first_write_or_deleted_before_the_last() {
        let conn = Connection::open_in_memory().unwrap();
        crate::schema::setup_connection(&conn).unwrap();
        crate::schema::migrate(&conn).unwrap();
        let paused = Some(EndReason::Paused);
        let ids = write(&conn, &[span(None, 2_000, paused)]).unwrap();
        let reason: String = conn
            .query_row("SELECT end_reason FROM capture_spans", [], |r| r.get(0))
            .unwrap();
        assert_eq!(reason, "paused");
        conn.execute("DELETE FROM capture_spans", []).unwrap();
        let again = [span(Some(ids[0]), 3_000, paused)];
        assert_eq!(write(&conn, &again).unwrap(), ids);
    }

    #[test]
    fn only_spans_with_no_reason_count_as_open() {
        let mut open = HashSet::from([1]);
        let spans = [span(Some(1), 5, Some(EndReason::Quit)), span(None, 5, None)];
        note_open(&mut open, &spans, &[1, 2]);
        assert_eq!(open, HashSet::from([2]));
    }

    /// NFR 5. Not a check. It prints the write-ahead log that one extension of
    /// two displays adds, and the time it takes. Run it alone:
    ///   cargo test --release -p chronicle-storage --lib -- --ignored --exact \
    ///     capture_spans::tests::measure_span_write_cost --nocapture
    #[test]
    #[ignore = "measurement, not a check"]
    fn measure_span_write_cost() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("t.db");
        let conn = Connection::open(&db).unwrap();
        crate::schema::setup_connection(&conn).unwrap();
        crate::schema::migrate(&conn).unwrap();
        let mut spans: Vec<SpanWrite> = ["1", "2"]
            .map(|d| SpanWrite {
                id: None,
                display_id: d.into(),
                start: 1_700_000_000_000,
                end: 1_700_000_000_000,
                reason: None,
            })
            .into();
        let ids = write(&conn, &spans).unwrap();
        conn.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(()))
            .unwrap();
        const WRITES: u64 = 100;
        let start = std::time::Instant::now();
        for _ in 0..WRITES {
            for (s, id) in spans.iter_mut().zip(&ids) {
                s.id = Some(*id);
                s.end += 30_000;
            }
            write(&conn, &spans).unwrap();
        }
        let took = start.elapsed() / WRITES as u32;
        let log = std::fs::metadata(dir.path().join("t.db-wal"))
            .unwrap()
            .len();
        println!("{} bytes of log and {took:?} a write", log / WRITES);
    }
}
