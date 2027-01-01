use rusqlite::Connection;

use crate::error::Result;

const MIGRATIONS: &[&str] = &[
    include_str!("migrations/001_initial_schema.sql"),
    include_str!("migrations/002_path_indexes.sql"),
    include_str!("migrations/003_null_marker_transcripts.sql"),
    include_str!("migrations/004_transcribe_attempts.sql"),
    include_str!("migrations/005_ocr_completion.sql"),
    include_str!("migrations/006_capture_spans.sql"),
    include_str!("migrations/007_assistants.sql"),
    include_str!("migrations/008_live_video.sql"),
];

/// Configure connection-level PRAGMAs. Call on every new connection that can
/// write.
pub(crate) fn setup_connection(conn: &Connection) -> Result<()> {
    conn.pragma_update(None, "journal_mode", "WAL")?;
    conn.pragma_update(None, "synchronous", "NORMAL")?;
    conn.pragma_update(None, "foreign_keys", "ON")?;
    conn.pragma_update(None, "busy_timeout", 5000)?;
    Ok(())
}

/// Count rows currently holding transcript text, for the migration log line.
///
/// Returns `None` rather than erroring when the table does not exist yet — on a
/// fresh database, migration 001 is what creates it, so this is called before
/// there is anything to count. A failure here must never fail a migration.
fn rows_with_transcript(conn: &Connection) -> Option<i64> {
    conn.query_row(
        "SELECT count(*) FROM audio_segments WHERE transcript IS NOT NULL",
        [],
        |r| r.get(0),
    )
    .ok()
}

/// Run pending migrations. Uses PRAGMA user_version to track progress.
pub(crate) fn migrate(conn: &Connection) -> Result<()> {
    migrate_with(conn, MIGRATIONS)
}

/// Run each of `migrations` above the stored `user_version`. `migrations[i]` is
/// version `i + 1`. A database stamped past the end of the list runs none and
/// keeps its version.
pub(crate) fn migrate_with(conn: &Connection, migrations: &[&str]) -> Result<()> {
    let current_version: u32 = conn.pragma_query_value(None, "user_version", |row| row.get(0))?;

    for (i, migration) in migrations.iter().enumerate() {
        let version = (i + 1) as u32;
        if version > current_version {
            // The migration and its version stamp must land together. As two
            // separate autocommit statements, a crash between them leaves the
            // schema at version N stamped N-1, and the replay re-runs the whole
            // migration. For 001-003 that is harmless. Two different mechanisms
            // make it so: 001 and 002 are entirely `IF NOT EXISTS` /
            // `INSERT OR IGNORE`, while 003 is a data UPDATE that cannot
            // re-touch a row it already cleared — every clause of its WHERE
            // propagates NULL, so a cleared (NULL) transcript makes the whole
            // predicate NULL (asserted by
            // `migration_003_nulls_marker_transcripts_only`). 004 and 005 use
            // `ALTER TABLE ADD COLUMN`, which has no idempotent form. 006 and 007
            // create their tables without `IF NOT EXISTS`, and 008 does both.
            // All five fail on replay, so only this transaction protects them.
            //
            // Announce before running. 003 is the first migration that mutates
            // existing user data rather than only shaping the schema, and it
            // cannot be undone from inside the app — so "when did my transcripts
            // change?" has to be answerable from the daemon log.
            //
            // `execute_batch` returns `Result<()>`, so it hands back no
            // per-statement counts. `Connection::changes()` is still callable
            // and would be correct for 003 as it stands — one UPDATE, and the
            // `user_version` PRAGMA that follows modifies no rows — but it
            // reports only the most recent INSERT/UPDATE/DELETE, so it would
            // silently start reporting the wrong statement the moment a
            // migration contains two. The count is taken by measuring the
            // affected shape either side of the batch instead, which does not
            // depend on how many statements the migration has.
            log::info!("applying storage migration {version}");
            // `rows_with_transcript` ends in `.ok()`, so a `None` from it means
            // "the read failed" for any reason — missing table, SQLITE_BUSY, I/O
            // error. Capture the table's existence separately, before the
            // migration that may create it, so the fresh-database arm below
            // rests on a fact instead of inferring one from an absent count.
            //
            // `count(*)` rather than `SELECT 1`: an aggregate with no `GROUP BY`
            // always returns exactly one row — that missing `GROUP BY` is the
            // load-bearing part — so an `Err` here means the read itself failed
            // and can never mean "the table is absent". `SELECT 1` returns zero rows
            // in the absent case, which rusqlite reports as
            // `Err(QueryReturnedNoRows)` — collapsing the two states back into
            // one and rebuilding the exact conflation this guard removes.
            let had_table: Option<bool> = conn
                .query_row(
                    "SELECT count(*) FROM sqlite_master \
                     WHERE type='table' AND name='audio_segments'",
                    [],
                    |r| r.get::<_, i64>(0),
                )
                .map(|n| n > 0)
                .ok();
            let before = rows_with_transcript(conn);

            let tx = conn.unchecked_transaction()?;
            tx.execute_batch(migration)?;
            tx.pragma_update(None, "user_version", version)?;
            tx.commit()?;

            // Report "nothing cleared" ONLY when that is measured. A count we
            // could not read is not a count of zero, and on an irreversible
            // migration a confidently wrong "no transcripts cleared" is worse
            // than saying nothing.
            match (before, rows_with_transcript(conn)) {
                (Some(b), Some(a)) if b > a => log::info!(
                    "migration {version} cleared {} transcript(s); \
                     {a} row(s) still hold text",
                    b - a
                ),
                (Some(b), Some(a)) if b < a => log::info!(
                    "migration {version} added {} transcript(s); \
                     {a} row(s) now hold text",
                    a - b
                ),
                (Some(_), Some(_)) => {
                    log::info!("migration {version} applied (no transcripts cleared)")
                }
                // No count beforehand, and the table provably did not exist
                // before this migration ran: a fresh database, where migration
                // 001 creates it. Nothing could have been cleared. A `None`
                // that is NOT explained by a missing table is a failed read,
                // and falls through to the catch-all below rather than being
                // reported as zero. So does an unreadable probe, which arrives
                // here as `had_table == None`.
                //
                // Deliberately not pinned by a test: this arm selects a log
                // message and nothing else, and the crate has no log-capture
                // harness. Deleting the guard leaves the suite green — do not
                // read that as a test covering it.
                (None, Some(a)) if had_table == Some(false) => log::info!(
                    "migration {version} applied (no prior transcripts; {a} row(s) hold text)"
                ),
                // Everything else: `(None, Some(_))` whose guard failed,
                // `(Some(_), None)`, and `(None, None)`. These differ in WHICH
                // count is missing — the before-count is available in the second
                // — so the message says only what is true of all three: no delta
                // can be stated. It deliberately does not claim both counts were
                // unreadable.
                _ => log::info!("migration {version} applied (transcript delta unavailable)"),
            }
        }
    }

    Ok(())
}

/// Notes every statement that `conn` runs from now on.
#[cfg(test)]
pub(crate) fn trace(conn: &mut Connection) -> std::sync::Arc<std::sync::Mutex<Vec<String>>> {
    use rusqlite::trace::{TraceEvent, TraceEventCodes};

    let seen: std::sync::Arc<std::sync::Mutex<Vec<String>>> = Default::default();
    let note = std::sync::Arc::clone(&seen);
    let hook = move |event: TraceEvent<'_>| {
        if let TraceEvent::Stmt(_, sql) = event {
            note.lock().unwrap().push(sql.to_owned());
        }
    };
    conn.trace_v2(TraceEventCodes::SQLITE_TRACE_STMT, Some(hook))
        .unwrap();
    seen
}

/// The query plans of the `statements` that read the screenshots or the sound.
#[cfg(test)]
pub(crate) fn plans(conn: &Connection, statements: &[String]) -> Vec<String> {
    let ours = |sql: &&String| {
        let sql = format!("{sql} ").replace('\n', " ");
        ["screenshots", "audio_segments"]
            .iter()
            .any(|t| sql.contains(&format!("FROM {t} ")) || sql.contains(&format!("JOIN {t} ")))
    };
    let mut plans = Vec::new();
    for sql in statements.iter().filter(ours) {
        let mut stmt = conn.prepare(&format!("EXPLAIN QUERY PLAN {sql}")).unwrap();
        let mut rows = stmt.raw_query();
        while let Some(row) = rows.next().unwrap() {
            plans.push(row.get(3).unwrap());
        }
    }
    plans
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusqlite::Connection;

    /// Migration 003 clears whisper's own markers from persisted transcripts.
    /// Stops at version 2 first, so `migrate` below runs 003 and every later
    /// migration. Only 003 touches transcripts.
    ///
    /// The fixture is built so that removing any single element of the
    /// predicate changes the outcome. The principle: when two clauses can each
    /// independently spare a fixture row, a test aimed at one of them proves
    /// nothing — so every clause needs a row that only it spares.
    ///
    /// Verified by mutation. Dropping `trim()` spares row 12; dropping the
    /// provenance, length, space, tab, newline, CR, or ASCII clause pulls in
    /// row 15, 8, 5, 9, 10, 11, or 6 respectively. The bracket clause is two
    /// conditions in one, so it takes two rows: relaxing it to `LIKE '%]'`
    /// pulls in row 14, relaxing it to `LIKE '[%'` pulls in row 7, and dropping
    /// it outright pulls in both. The full predicate clears exactly rows 1, 2
    /// and 12.
    ///
    /// `transcript IS NOT NULL` is the one element that is genuinely redundant:
    /// dropping it leaves the cleared set identical, because every other clause
    /// that READS `transcript` propagates NULL, so a NULL transcript makes the
    /// whole WHERE evaluate to NULL and the row is never touched. Two caveats
    /// on that wording, both measured: the clause itself yields *false* rather
    /// than NULL, and so does `whisper_model IS NOT NULL` — which is true for a
    /// cleared row, since the model survives, and so never rescues one either.
    /// The clause stays because it states the intent at a glance, but NULL
    /// propagation through the transcript-reading clauses — not this clause —
    /// is what actually makes a replay harmless. Row 13 documents the case; it
    /// does not pin it.
    #[test]
    fn migration_003_nulls_marker_transcripts_only() {
        let conn = Connection::open_in_memory().unwrap();
        setup_connection(&conn).unwrap();
        conn.execute_batch(MIGRATIONS[0]).unwrap();
        conn.execute_batch(MIGRATIONS[1]).unwrap();
        conn.pragma_update(None, "user_version", 2u32).unwrap();

        // Seed a language on every row. Without it the "language is cleared"
        // assertion below passes vacuously, since the column would be NULL
        // already.
        let insert = |id: i64, transcript: &str| {
            conn.execute(
                "INSERT INTO audio_segments
                   (id, start_timestamp, end_timestamp, source, audio_path, transcript, whisper_model, language)
                 VALUES (?1, 1, 2, 'mic', '/tmp/x.opus', ?2, 'base', 'nn')",
                rusqlite::params![id, transcript],
            )
            .unwrap();
        };
        insert(1, "[BLANK_AUDIO]");
        insert(2, "[Motor]");
        insert(3, "the quick brown fox");
        insert(4, "the [sic] answer");
        insert(5, "[hello world]");
        // Spaceless script: no internal whitespace, so ONLY the ASCII clause
        // can spare it. Deleting this row would be irreversible loss of real
        // speech, and only for non-English users.
        insert(6, "[这是一个完整的句子]");
        // Only the closing-bracket half of `LIKE '[%]'` spares this one.
        insert(7, "[unclosed");
        // ...and only the OPENING-bracket half spares this one. Without it,
        // mutating the clause to `LIKE '%]'` changes nothing and the leading
        // bracket goes untested.
        insert(14, "sic]");
        // Only the length clause spares this one.
        insert(8, "[]");
        // The Rust rule before CHR-35 rejected ANY whitespace. SQL has to name
        // each kind, so these three pin the tab, newline and CR clauses.
        // Without them those clauses could be deleted and every assertion
        // would still pass.
        insert(9, "[tab\there]");
        insert(10, "[nl\nhere]");
        insert(11, "[cr\rhere]");
        // Pins `trim()` itself. Every other fixture row is already
        // whitespace-clean, so every trim() call in the migration is a no-op
        // across them — delete `trim(` throughout and they all still pass.
        // This row is a marker ONLY after trimming, so it is cleared only if
        // trim() is doing its job.
        insert(12, "  [BLANK_AUDIO]  ");
        // Pins the provenance clause, and ONLY that clause: a perfect marker
        // by shape, with no whisper_model. Every look-alike test above would
        // still pass with `whisper_model IS NOT NULL` deleted, so without this
        // row the clause ships unpinned — the exact trap the rest of this
        // fixture is built to avoid.
        conn.execute(
            "INSERT INTO audio_segments
               (id, start_timestamp, end_timestamp, source, audio_path, transcript, whisper_model, language)
             VALUES (15, 1, 2, 'mic', '/tmp/x.opus', '[BLANK_AUDIO]', NULL, 'nn')",
            [],
        )
        .unwrap();
        // A row that was never transcribed. `transcript IS NOT NULL` must skip
        // it, so the audio_au trigger never hands a NULL OLD.transcript to the
        // FTS5 'delete' command — which is what the integrity-check below would
        // catch.
        conn.execute(
            "INSERT INTO audio_segments
               (id, start_timestamp, end_timestamp, source, audio_path, transcript, whisper_model, language)
             VALUES (13, 1, 2, 'mic', '/tmp/x.opus', NULL, NULL, NULL)",
            [],
        )
        .unwrap();

        migrate(&conn).unwrap();

        let col = |id: i64, c: &str| -> Option<String> {
            conn.query_row(
                &format!("SELECT {c} FROM audio_segments WHERE id = ?1"),
                [id],
                |r| r.get(0),
            )
            .unwrap()
        };

        assert_eq!(col(1, "transcript"), None, "[BLANK_AUDIO] is cleared");
        assert_eq!(
            col(2, "transcript"),
            None,
            "any bracketed ASCII token is cleared"
        );

        // language is cleared with the transcript, so a migrated legacy row
        // matches what the pipeline now writes for the same state (CHR-38).
        assert_eq!(
            col(1, "language"),
            None,
            "a cleared row keeps no detected language"
        );
        // whisper_model survives — it is what still marks the row as attempted.
        assert_eq!(
            col(1, "whisper_model").as_deref(),
            Some("base"),
            "whisper_model survives — the row still reads as attempted, not untranscribed"
        );

        assert_eq!(
            col(3, "transcript").as_deref(),
            Some("the quick brown fox"),
            "speech survives"
        );
        assert_eq!(
            col(4, "transcript").as_deref(),
            Some("the [sic] answer"),
            "bracketed aside in prose survives (whitespace clause)"
        );
        assert_eq!(
            col(5, "transcript").as_deref(),
            Some("[hello world]"),
            "multi-word bracket survives (whitespace clause)"
        );
        assert_eq!(
            col(6, "transcript").as_deref(),
            Some("[这是一个完整的句子]"),
            "spaceless-script speech survives — only the ASCII clause spares this"
        );
        assert_eq!(
            col(7, "transcript").as_deref(),
            Some("[unclosed"),
            "unclosed bracket survives (closing-bracket half of LIKE)"
        );
        assert_eq!(
            col(14, "transcript").as_deref(),
            Some("sic]"),
            "a trailing bracket alone survives (opening-bracket half of LIKE)"
        );
        assert_eq!(
            col(15, "transcript").as_deref(),
            Some("[BLANK_AUDIO]"),
            "a marker-shaped transcript with no whisper_model survives \
             — only the provenance clause spares this"
        );
        assert_eq!(
            col(15, "language").as_deref(),
            Some("nn"),
            "a spared row keeps its language — the UPDATE never touched it"
        );
        assert_eq!(
            col(8, "transcript").as_deref(),
            Some("[]"),
            "empty brackets survive (length clause)"
        );
        assert_eq!(
            col(9, "transcript").as_deref(),
            Some("[tab\there]"),
            "an internal tab survives (tab clause)"
        );
        assert_eq!(
            col(10, "transcript").as_deref(),
            Some("[nl\nhere]"),
            "an internal newline survives (newline clause)"
        );
        assert_eq!(
            col(11, "transcript").as_deref(),
            Some("[cr\rhere]"),
            "an internal carriage return survives (CR clause)"
        );
        assert_eq!(
            col(12, "transcript"),
            None,
            "a marker padded with whitespace is still a marker (trim clause)"
        );
        assert_eq!(
            col(13, "transcript"),
            None,
            "an untranscribed row is untouched — it was already NULL"
        );
        assert_eq!(
            col(13, "whisper_model"),
            None,
            "and it stays untranscribed: the migration must not stamp it"
        );
        // A spared row keeps every column, not just its text.
        assert_eq!(
            col(3, "language").as_deref(),
            Some("nn"),
            "rows the migration does not touch are left entirely alone"
        );

        // The whole point of clearing them: the trigger reindexes audio_fts,
        // so the marker's tokens stop matching. Without this the migration
        // could pass while leaving the search pollution in place.
        //
        // Row 15 is the deliberate exception, and asserting the exact rowid
        // rather than a count of zero is what keeps that honest. The provenance
        // clause is not free: text that LOOKS like a marker but carries no
        // model stays in the index and stays searchable. That is the trade —
        // pollution we cannot attribute to whisper is left alone rather than
        // destroyed — and this assertion is where it is visible.
        let hits: Vec<i64> = conn
            .prepare("SELECT rowid FROM audio_fts WHERE audio_fts MATCH 'blank' ORDER BY rowid")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<std::result::Result<_, _>>()
            .unwrap();
        assert_eq!(
            hits,
            vec![15],
            "clearing a transcript must clear the FTS index too; only the \
             provenance-spared row 15 may still match"
        );

        // External-content FTS5 desyncs silently; ask SQLite directly.
        conn.execute_batch("INSERT INTO audio_fts(audio_fts) VALUES('integrity-check')")
            .expect("audio_fts must stay consistent with audio_segments");

        // Replay safety. `migrate` is version-gated, so running it again is a
        // no-op and proves nothing — apply the migration body directly instead.
        // A crash between `execute_batch` and the `user_version` stamp replays
        // exactly this, and NULL propagation through the transcript-reading
        // clauses is what makes it harmless — not `transcript IS NOT NULL`,
        // which yields false rather than NULL. See this test's doc comment.
        // Count rows rather than read `changes()`: in a batch that only
        // reflects the LAST DML statement, so if 003 ever grows a second one
        // the assertion would silently stop covering the UPDATE.
        let with_text = || -> i64 {
            conn.query_row(
                "SELECT count(*) FROM audio_segments WHERE transcript IS NOT NULL",
                [],
                |r| r.get(0),
            )
            .unwrap()
        };
        let before = with_text();
        conn.execute_batch(MIGRATIONS[2]).unwrap();
        assert_eq!(
            with_text(),
            before,
            "replaying 003 must clear nothing further — every clause that READS \
             transcript propagates NULL, so an already-cleared row can never \
             match again"
        );
        conn.execute_batch("INSERT INTO audio_fts(audio_fts) VALUES('integrity-check')")
            .expect("audio_fts must survive a replay too");
    }

    #[test]
    fn migration_creates_all_tables() {
        let conn = Connection::open_in_memory().unwrap();
        setup_connection(&conn).unwrap();
        migrate(&conn).unwrap();

        let tables: Vec<String> = conn
            .prepare("SELECT name FROM sqlite_master WHERE type='table' ORDER BY name")
            .unwrap()
            .query_map([], |row| row.get(0))
            .unwrap()
            .collect::<std::result::Result<Vec<_>, _>>()
            .unwrap();

        assert!(tables.contains(&"screenshots".to_string()));
        assert!(tables.contains(&"audio_segments".to_string()));
        assert!(tables.contains(&"config".to_string()));
        assert!(tables.contains(&"screenshots_fts".to_string()));
        assert!(tables.contains(&"audio_fts".to_string()));
    }

    #[test]
    fn migration_seeds_default_config() {
        let conn = Connection::open_in_memory().unwrap();
        setup_connection(&conn).unwrap();
        migrate(&conn).unwrap();

        let retention: String = conn
            .query_row(
                "SELECT value FROM config WHERE key = 'retention_days'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(retention, "30");
    }

    #[test]
    fn migration_is_idempotent() {
        let conn = Connection::open_in_memory().unwrap();
        setup_connection(&conn).unwrap();
        migrate(&conn).unwrap();
        migrate(&conn).unwrap(); // second run should not error
    }

    fn index_names(conn: &Connection) -> Vec<String> {
        conn.prepare("SELECT name FROM sqlite_master WHERE type='index' ORDER BY name")
            .unwrap()
            .query_map([], |row| row.get(0))
            .unwrap()
            .collect::<std::result::Result<Vec<_>, _>>()
            .unwrap()
    }

    #[test]
    fn migration_creates_path_indexes() {
        let conn = Connection::open_in_memory().unwrap();
        setup_connection(&conn).unwrap();
        migrate(&conn).unwrap();

        let indexes = index_names(&conn);
        assert!(
            indexes.contains(&"idx_screenshots_path_time".to_string()),
            "missing screenshots path index, got: {indexes:?}"
        );
        assert!(
            indexes.contains(&"idx_audio_segments_audio_path".to_string()),
            "missing audio path index, got: {indexes:?}"
        );
    }

    #[test]
    fn migration_upgrades_from_v1() {
        let conn = Connection::open_in_memory().unwrap();
        setup_connection(&conn).unwrap();

        // Simulate a database created before 002 existed: apply only migration 001
        // and stamp user_version to match.
        conn.execute_batch(MIGRATIONS[0]).unwrap();
        conn.pragma_update(None, "user_version", 1u32).unwrap();

        migrate(&conn).unwrap();

        let version: u32 = conn
            .pragma_query_value(None, "user_version", |row| row.get(0))
            .unwrap();
        assert_eq!(
            version,
            MIGRATIONS.len() as u32,
            "migrate() must advance user_version to the latest migration"
        );
        assert!(index_names(&conn).contains(&"idx_screenshots_path_time".to_string()));
    }

    /// The same upgrade, but on a real file-backed WAL database — the path that
    /// actually ships to every existing install.
    ///
    /// `migration_upgrades_from_v1` runs in memory, where there is no WAL, no
    /// journal, and no reopen. The on-disk case was verified once by hand against
    /// a 128 MB production database, but that evidence does not live in the repo
    /// and would not protect migration 003. This does.
    #[test]
    fn migration_upgrades_from_v1_on_disk() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("chronicle.db");

        // Build a v1 database and close it, so the upgrade runs against a file
        // this process is opening fresh rather than a connection it already holds.
        {
            let conn = Connection::open(&db_path).unwrap();
            setup_connection(&conn).unwrap();
            conn.execute_batch(MIGRATIONS[0]).unwrap();
            conn.pragma_update(None, "user_version", 1u32).unwrap();
        }

        let conn = Connection::open(&db_path).unwrap();
        setup_connection(&conn).unwrap();
        let before: u32 = conn
            .pragma_query_value(None, "user_version", |row| row.get(0))
            .unwrap();
        assert_eq!(before, 1, "fixture must start at v1 or this proves nothing");

        migrate(&conn).unwrap();

        let after: u32 = conn
            .pragma_query_value(None, "user_version", |row| row.get(0))
            .unwrap();
        assert_eq!(after, MIGRATIONS.len() as u32);

        let indexes = index_names(&conn);
        assert!(
            indexes.contains(&"idx_screenshots_path_time".to_string()),
            "missing screenshots path index after on-disk upgrade, got: {indexes:?}"
        );
        assert!(
            indexes.contains(&"idx_audio_segments_audio_path".to_string()),
            "missing audio path index after on-disk upgrade, got: {indexes:?}"
        );

        // The v1 data must still be there — an upgrade that drops user captures
        // would be catastrophic and is exactly what a file-backed test can catch.
        let retention: String = conn
            .query_row(
                "SELECT value FROM config WHERE key = 'retention_days'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(
            retention, "30",
            "migration 002 must not disturb seeded config"
        );
    }

    #[test]
    fn migration_004_adds_transcribe_attempts_at_zero() {
        let conn = Connection::open_in_memory().unwrap();
        setup_connection(&conn).unwrap();
        for migration in &MIGRATIONS[..3] {
            conn.execute_batch(migration).unwrap();
        }
        conn.pragma_update(None, "user_version", 3u32).unwrap();
        conn.execute(
            "INSERT INTO audio_segments (start_timestamp, end_timestamp, source, audio_path)
             VALUES (1, 2, 'mic', '/tmp/x.opus')",
            [],
        )
        .unwrap();

        migrate(&conn).unwrap();

        let attempts: i64 = conn
            .query_row("SELECT transcribe_attempts FROM audio_segments", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(attempts, 0, "existing rows start with no attempts");
        let not_null: i64 = conn
            .query_row(
                "SELECT \"notnull\" FROM pragma_table_info('audio_segments')
                 WHERE name = 'transcribe_attempts'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            not_null, 1,
            "a NULL count would fall out of the pending predicate"
        );
        let version: u32 = conn
            .pragma_query_value(None, "user_version", |row| row.get(0))
            .unwrap();
        assert_eq!(version, MIGRATIONS.len() as u32);
        assert!(
            conn.execute_batch(MIGRATIONS[3]).is_err(),
            "004 fails on replay, so only migrate's transaction protects it"
        );
    }

    #[test]
    fn capture_spans_is_the_sixth_migration() {
        assert!(MIGRATIONS[4].contains("ocr_completed_at"));
        assert!(MIGRATIONS[5].contains("CREATE TABLE capture_spans"));
        let conn = Connection::open_in_memory().unwrap();
        setup_connection(&conn).unwrap();
        migrate_with(&conn, &MIGRATIONS[..6]).unwrap();
        let version: u32 = conn
            .pragma_query_value(None, "user_version", |r| r.get(0))
            .unwrap();
        assert_eq!(version, 6);
        assert!(
            conn.execute_batch(MIGRATIONS[5]).is_err(),
            "006 fails on replay, so only migrate's transaction protects it"
        );
    }

    #[test]
    fn a_failed_006_leaves_version_5_and_a_retry_works() {
        let conn = Connection::open_in_memory().unwrap();
        setup_connection(&conn).unwrap();
        for migration in &MIGRATIONS[..5] {
            conn.execute_batch(migration).unwrap();
        }
        conn.pragma_update(None, "user_version", 5u32).unwrap();
        // 006 creates this index after its table.
        conn.execute_batch("CREATE INDEX idx_screenshots_display_time ON screenshots(id)")
            .unwrap();
        let state = || -> (u32, i64) {
            conn.query_row(
                "SELECT (SELECT user_version FROM pragma_user_version),
                        (SELECT count(*) FROM sqlite_master WHERE name = 'capture_spans')",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap()
        };
        assert!(migrate_with(&conn, &MIGRATIONS[..6]).is_err());
        assert_eq!(state(), (5, 0));
        conn.execute_batch("DROP INDEX idx_screenshots_display_time")
            .unwrap();
        migrate_with(&conn, &MIGRATIONS[..6]).unwrap();
        assert_eq!(state(), (6, 1));
    }

    #[test]
    fn assistants_is_the_seventh_migration() {
        assert!(MIGRATIONS[6].contains("CREATE TABLE assistants"));
        let conn = Connection::open_in_memory().unwrap();
        setup_connection(&conn).unwrap();
        migrate_with(&conn, &MIGRATIONS[..7]).unwrap();
        let version: u32 = conn
            .pragma_query_value(None, "user_version", |r| r.get(0))
            .unwrap();
        assert_eq!(version, 7);
        let tables: Vec<String> = conn
            .prepare(
                "SELECT name FROM sqlite_master WHERE type = 'table'
                 AND name IN ('assistants', 'assist_reads') ORDER BY name",
            )
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert_eq!(tables, ["assist_reads", "assistants"]);
        assert!(index_names(&conn).contains(&"idx_assist_reads_assistant_at".to_string()));
        assert!(
            conn.execute_batch(MIGRATIONS[6]).is_err(),
            "007 fails on replay, so only migrate's transaction protects it"
        );
    }

    #[test]
    fn live_video_is_the_eighth_migration() {
        assert!(MIGRATIONS[7].contains("CREATE TABLE video_files"));
        let conn = Connection::open_in_memory().unwrap();
        setup_connection(&conn).unwrap();
        migrate_with(&conn, &MIGRATIONS[..8]).unwrap();
        let version: u32 = conn
            .pragma_query_value(None, "user_version", |r| r.get(0))
            .unwrap();
        assert_eq!(version, 8);
        let indexes = index_names(&conn);
        assert!(indexes.contains(&"idx_screenshots_path_time".to_string()));
        assert!(indexes.contains(&"idx_screenshots_ocr_still".to_string()));
        assert!(!indexes.contains(&"idx_screenshots_image_path".to_string()));
        assert!(
            conn.execute_batch(MIGRATIONS[7]).is_err(),
            "008 fails on replay, so only migrate's transaction protects it"
        );
    }

    #[test]
    fn migration_008_leaves_old_rows_as_stills() {
        let conn = Connection::open_in_memory().unwrap();
        setup_connection(&conn).unwrap();
        migrate_with(&conn, &MIGRATIONS[..7]).unwrap();
        conn.execute_batch(
            "INSERT INTO screenshots (id, timestamp, display_id, image_path, ocr_text, ocr_attempts)
             VALUES (1, 1, 'd', '/a.heif', 'old text', 2)",
        )
        .unwrap();

        migrate(&conn).unwrap();

        type Row = (Option<i64>, Option<String>, i64, Option<String>, i64);
        let row: Row = conn
            .query_row(
                "SELECT media_offset_ms, ocr_still_path, ocr_skipped, ocr_text, ocr_attempts
                 FROM screenshots WHERE id = 1",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
            )
            .unwrap();
        assert_eq!(row, (None, None, 0, Some("old text".into()), 2));
        let files: i64 = conn
            .query_row("SELECT count(*) FROM video_files", [], |r| r.get(0))
            .unwrap();
        assert_eq!(files, 0);
    }

    /// Design section 1.3: the check binds inserts only.
    #[test]
    fn a_video_row_is_refused_at_insert_without_a_still_or_the_skip_mark() {
        let conn = Connection::open_in_memory().unwrap();
        setup_connection(&conn).unwrap();
        migrate(&conn).unwrap();
        let insert = |still: Option<&str>, skipped: i64| {
            conn.execute(
                "INSERT INTO screenshots (timestamp, display_id, image_path, media_offset_ms,
                     ocr_still_path, ocr_skipped)
                 VALUES (1, 'd', '/v.mov', 0, ?1, ?2)",
                rusqlite::params![still, skipped],
            )
        };
        let refused = insert(None, 0).unwrap_err();
        assert!(refused.to_string().contains("temporary still"), "{refused}");
        insert(Some("/s.heif"), 0).unwrap();
        insert(None, 1).unwrap();
        conn.execute(
            "UPDATE screenshots SET ocr_still_path = NULL WHERE ocr_still_path IS NOT NULL",
            [],
        )
        .unwrap();
        let mixed: i64 = conn
            .query_row(
                "SELECT count(*) FROM screenshots
                 WHERE media_offset_ms IS NOT NULL AND ocr_still_path IS NULL AND ocr_skipped = 0",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(mixed, 1, "an update may leave that shape");
    }

    /// Non-functional requirement N12 of CHR-309.
    #[test]
    fn a_build_without_008_inserts_still_rows_into_a_version_8_database() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("chronicle.db");
        {
            let conn = Connection::open(&db_path).unwrap();
            setup_connection(&conn).unwrap();
            migrate(&conn).unwrap();
        }

        let conn = Connection::open(&db_path).unwrap();
        setup_connection(&conn).unwrap();
        migrate_with(&conn, &MIGRATIONS[..7]).unwrap();
        // The insert of a build from before migration 008, word for word.
        conn.execute(
            "INSERT INTO screenshots (timestamp, display_id, app_name, app_bundle_id, window_title, image_path, ocr_text, phash, resolution)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            rusqlite::params![
                1_700_000_000_000i64,
                "1",
                None::<String>,
                None::<String>,
                None::<String>,
                "/a.heif",
                Some("kubernetes deployment"),
                None::<Vec<u8>>,
                None::<String>,
            ],
        )
        .unwrap();

        let version: u32 = conn
            .pragma_query_value(None, "user_version", |r| r.get(0))
            .unwrap();
        assert_eq!(version, 8, "an older build must not move the version back");
        let row: (Option<i64>, Option<String>, i64) = conn
            .query_row(
                "SELECT media_offset_ms, ocr_still_path, ocr_skipped FROM screenshots",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap();
        assert_eq!(
            row,
            (None, None, 0),
            "a still row, so the trigger never fires"
        );
        let hits =
            crate::search::search(&conn, "kubernetes", &crate::SearchFilter::All, 10, 0).unwrap();
        assert_eq!(hits.len(), 1);
    }

    /// Business requirement 9 of CHR-261.
    #[test]
    fn a_build_without_007_opens_and_searches_a_version_7_database() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("chronicle.db");
        {
            let conn = Connection::open(&db_path).unwrap();
            setup_connection(&conn).unwrap();
            migrate_with(&conn, &MIGRATIONS[..7]).unwrap();
            conn.execute(
                "INSERT INTO screenshots (timestamp, display_id, image_path, ocr_text)
                 VALUES (1700000000000, '1', '/a.heif', 'kubernetes deployment')",
                [],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO assistants (name, token_hash, added_at, screen, audio, allow_locked)
                 VALUES ('a', zeroblob(32), 1, 1, 1, 0)",
                [],
            )
            .unwrap();
        }

        let conn = Connection::open(&db_path).unwrap();
        setup_connection(&conn).unwrap();
        migrate_with(&conn, &MIGRATIONS[..6]).unwrap();

        let version: u32 = conn
            .pragma_query_value(None, "user_version", |r| r.get(0))
            .unwrap();
        assert_eq!(version, 7, "an older build must not move the version back");
        let assistants: i64 = conn
            .query_row("SELECT count(*) FROM assistants", [], |r| r.get(0))
            .unwrap();
        assert_eq!(assistants, 1, "an older build leaves 007's tables alone");
        let hits =
            crate::search::search(&conn, "kubernetes", &crate::SearchFilter::All, 10, 0).unwrap();
        assert_eq!(hits.len(), 1);
    }

    #[test]
    fn capture_spans_upgrades_a_filled_store() {
        let conn = Connection::open_in_memory().unwrap();
        setup_connection(&conn).unwrap();
        for migration in &MIGRATIONS[..5] {
            conn.execute_batch(migration).unwrap();
        }
        conn.pragma_update(None, "user_version", 5u32).unwrap();
        conn.execute_batch(
            "INSERT INTO screenshots (id, timestamp, display_id, image_path, ocr_attempts)
             VALUES (1, 1, 'd', '/a.heif', 2)",
        )
        .unwrap();

        let before = chrono::Utc::now().timestamp_millis();
        migrate(&conn).unwrap();
        let after = chrono::Utc::now().timestamp_millis();

        let attempts: i64 = conn
            .query_row("SELECT ocr_attempts FROM screenshots", [], |r| r.get(0))
            .unwrap();
        assert_eq!(attempts, 2);
        let spans: i64 = conn
            .query_row("SELECT count(*) FROM capture_spans", [], |r| r.get(0))
            .unwrap();
        assert_eq!(spans, 0);
        let since: String = conn
            .query_row(
                "SELECT value FROM config WHERE key = 'spans_since'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        let since: i64 = since.parse().expect("a whole number of milliseconds");
        assert!(
            (before..=after).contains(&since),
            "{before} {since} {after}"
        );
    }

    #[test]
    fn a_displays_pictures_are_read_from_the_index_alone() {
        let conn = Connection::open_in_memory().unwrap();
        setup_connection(&conn).unwrap();
        migrate(&conn).unwrap();
        let plan: String = conn
            .query_row(
                "EXPLAIN QUERY PLAN SELECT id, timestamp FROM screenshots
                 WHERE display_id = 'd' AND timestamp >= 1 AND timestamp < 2",
                [],
                |r| r.get(3),
            )
            .unwrap();
        assert!(
            plan.contains("COVERING INDEX idx_screenshots_display_time"),
            "{plan}"
        );
    }

    #[test]
    fn a_displays_spans_are_read_through_their_index() {
        let conn = Connection::open_in_memory().unwrap();
        setup_connection(&conn).unwrap();
        migrate(&conn).unwrap();
        let plan: String = conn
            .query_row(
                "EXPLAIN QUERY PLAN SELECT * FROM capture_spans WHERE display_id = 'd'",
                [],
                |r| r.get(3),
            )
            .unwrap();
        assert!(plan.contains("INDEX idx_capture_spans_display"), "{plan}");
    }

    #[test]
    fn migration_005_makes_old_rows_without_text_pending() {
        let conn = Connection::open_in_memory().unwrap();
        setup_connection(&conn).unwrap();
        for migration in &MIGRATIONS[..4] {
            conn.execute_batch(migration).unwrap();
        }
        conn.pragma_update(None, "user_version", 4u32).unwrap();
        conn.execute_batch(
            "INSERT INTO screenshots (id, timestamp, display_id, image_path, ocr_text)
             VALUES (1, 1, 'd', '/a.heif', NULL), (2, 2, 'd', '/b.heif', 'old text')",
        )
        .unwrap();

        migrate(&conn).unwrap();

        let mut stmt = conn
            .prepare(
                "SELECT id, ocr_text, ocr_completed_at, ocr_attempts,
                        ocr_completed_at IS NULL AND ocr_text IS NULL AND ocr_attempts < 3
                 FROM screenshots ORDER BY id",
            )
            .unwrap();
        type Row = (i64, Option<String>, Option<i64>, i64, bool);
        let rows: Vec<Row> = stmt
            .query_map([], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
            })
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert_eq!(
            rows,
            [
                (1, None, None, 0, true),
                (2, Some("old text".into()), None, 0, false),
            ]
        );
        let not_null: i64 = conn
            .query_row(
                "SELECT \"notnull\" FROM pragma_table_info('screenshots')
                 WHERE name = 'ocr_attempts'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            not_null, 1,
            "a NULL count would fall out of the pending predicate"
        );
        assert!(
            conn.execute_batch(MIGRATIONS[4]).is_err(),
            "005 fails on replay, so only migrate's transaction protects it"
        );
    }

    #[test]
    fn path_indexes_cover_the_sweep_query() {
        let conn = Connection::open_in_memory().unwrap();
        setup_connection(&conn).unwrap();
        migrate(&conn).unwrap();

        // Asserting the index exists in sqlite_master proves nothing about
        // whether the planner uses it, and "the planner uses it" is the entire
        // point of migrations 002 and 008. Without this, dropping the index or
        // changing the sweep's query shape can slow the sweep down with every
        // test still green. See CHR-54.
        for (sql, index) in [
            (
                "SELECT image_path FROM screenshots",
                "idx_screenshots_path_time",
            ),
            (
                "SELECT audio_path FROM audio_segments",
                "idx_audio_segments_audio_path",
            ),
            (
                "SELECT ocr_still_path FROM screenshots WHERE ocr_still_path IS NOT NULL",
                "idx_screenshots_ocr_still",
            ),
            (
                "SELECT path FROM video_files",
                "sqlite_autoindex_video_files_1",
            ),
        ] {
            let plan: String = conn
                .query_row(&format!("EXPLAIN QUERY PLAN {sql}"), [], |row| row.get(3))
                .unwrap();
            assert!(
                plan.contains(index),
                "planner ignored {index} for `{sql}`: {plan}"
            );
        }
    }

    /// Three still-row reads of the code before migration 008, copied from
    /// d3ab71e: the pending query, `needs_ocr` and the sweep's image paths.
    const MAIN_READS: [&str; 3] = [
        "SELECT id, image_path FROM screenshots
     WHERE ocr_completed_at IS NULL AND ocr_text IS NULL AND ocr_attempts = ?1 AND id < ?2
     ORDER BY id DESC LIMIT ?3",
        "SELECT EXISTS(SELECT 1 FROM screenshots
         WHERE id = ?1 AND image_path = ?2 AND ocr_completed_at IS NULL
           AND ocr_text IS NULL AND ocr_attempts = ?3)",
        "SELECT image_path FROM screenshots",
    ];

    /// Four screenshots reads whose SQL this ticket leaves as it is, copied
    /// from `Storage::status` and from `count_expired` and `newest_stamp`.
    const UNCHANGED_READS: [&str; 4] = [
        "SELECT COUNT(*) FROM screenshots",
        "SELECT MIN(timestamp) FROM screenshots",
        "SELECT COUNT(*) FROM screenshots WHERE timestamp < ?1",
        "SELECT MAX(t) FROM (
             SELECT MAX(timestamp) AS t FROM screenshots
             UNION ALL SELECT MAX(start_timestamp) FROM audio_segments
             UNION ALL SELECT MAX(end_timestamp) FROM capture_spans)",
    ];

    /// A plan line that scans a table without a covering index. `SCAN CONSTANT ROW`
    /// is the row of a `SELECT EXISTS(...)`, not a table.
    fn bare_scan(line: &str) -> bool {
        line.starts_with("SCAN ") && !line.contains("COVERING INDEX") && line != "SCAN CONSTANT ROW"
    }

    /// The pending, `needs_ocr`, OCR-write, `names_file`, sweep, status,
    /// expiry-count and newest-stamp reads use an index on the current schema,
    /// as on main. None scans a table without a covering index. A lookup by id
    /// reads the primary key. Writes are out of scope. Run with `--nocapture`
    /// to print both sets of plans.
    #[test]
    fn still_row_reads_use_an_index_as_on_main() {
        let main = Connection::open_in_memory().unwrap();
        setup_connection(&main).unwrap();
        migrate_with(&main, &MIGRATIONS[..7]).unwrap();
        let main_reads: Vec<String> = MAIN_READS.iter().map(|s| s.to_string()).collect();
        let unchanged: Vec<String> = UNCHANGED_READS.iter().map(|s| s.to_string()).collect();
        let mut main_plans = plans(&main, &main_reads);
        main_plans.extend(plans(&main, &unchanged));

        let mut conn = Connection::open_in_memory().unwrap();
        setup_connection(&conn).unwrap();
        migrate(&conn).unwrap();
        conn.execute(
            "INSERT INTO screenshots (timestamp, display_id, image_path) VALUES (1, 'd', '/a.heif')",
            [],
        )
        .unwrap();
        let seen = trace(&mut conn);
        let path = std::path::Path::new("/a.heif");
        crate::screenshots::pending_ocr(&conn, 0, i64::MAX, 10).unwrap();
        crate::screenshots::needs_ocr(&conn, 1, path, 0).unwrap();
        crate::screenshots::record_failed_ocr(&conn, 1, path).unwrap();
        crate::screenshots::give_up_ocr(&conn, 1, path).unwrap();
        crate::screenshots::complete_ocr(&conn, 1, path, "").unwrap();
        crate::screenshots::names_file(&conn, path).unwrap();
        for (_, sql) in crate::retention::KNOWN_PATHS {
            conn.prepare(sql)
                .unwrap()
                .query([])
                .unwrap()
                .next()
                .unwrap();
        }
        let ran = seen.lock().unwrap().clone();
        let mut branch_plans = plans(&conn, &ran);
        branch_plans.extend(plans(&conn, &unchanged));

        println!("main plans: {main_plans:#?}");
        println!("branch plans: {branch_plans:#?}");
        let scans_screenshots = |plans: &[String]| {
            plans
                .iter()
                .any(|p| p.contains("screenshots") && bare_scan(p))
        };
        assert!(!scans_screenshots(&main_plans), "{main_plans:#?}");
        assert!(!scans_screenshots(&branch_plans), "{branch_plans:#?}");
        for line in branch_plans.iter().filter(|p| p.contains("screenshots")) {
            assert!(
                line.contains("INDEX") || line.contains("PRIMARY KEY"),
                "{line} in {branch_plans:#?}"
            );
        }
        assert!(
            !branch_plans.iter().any(|p| p.contains("TEMP B-TREE")),
            "{branch_plans:#?}"
        );
        // Each traced read is planned on its own, so none drops out unseen:
        // pending, needs_ocr, the three OCR writes' reads, names_file and the
        // three sweep reads on screenshots and audio_segments.
        let planned: Vec<(&String, Vec<String>)> = ran
            .iter()
            .map(|sql| (sql, plans(&conn, std::slice::from_ref(sql))))
            .filter(|(_, p)| !p.is_empty())
            .collect();
        assert_eq!(planned.len(), 9, "{planned:#?}");
        for (sql, p) in &planned {
            if sql.contains("WHERE id = ?1") {
                for line in p.iter().filter(|l| l.contains("screenshots")) {
                    assert!(line.contains("INTEGER PRIMARY KEY"), "{line} for {sql}");
                }
            }
        }
        let by_path = plans(
            &conn,
            &[planned
                .iter()
                .find(|(sql, _)| sql.contains("ocr_still_path = ?1"))
                .map(|(sql, _)| sql.to_string())
                .unwrap()],
        )
        .into_iter()
        .filter(|line| line.contains("screenshots"))
        .collect::<Vec<_>>();
        assert_eq!(
            by_path,
            [
                "SEARCH screenshots USING COVERING INDEX idx_screenshots_path_time (image_path=?)",
                "SEARCH screenshots USING COVERING INDEX idx_screenshots_ocr_still (ocr_still_path=?)",
            ],
            "names_file searches both indexes"
        );
        let pending = plans(&conn, &[crate::screenshots::PENDING_QUERY.to_string()]);
        assert_eq!(
            pending,
            plans(&main, &main_reads[..1]),
            "the same pending plan"
        );
    }

    #[test]
    fn setup_connection_enables_wal() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("test.db");
        let conn = Connection::open(&db_path).unwrap();
        setup_connection(&conn).unwrap();

        let journal_mode: String = conn
            .pragma_query_value(None, "journal_mode", |row| row.get(0))
            .unwrap();
        assert_eq!(journal_mode.to_lowercase(), "wal");
    }
}
