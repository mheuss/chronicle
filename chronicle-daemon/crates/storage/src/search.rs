use std::collections::{HashMap, HashSet};

use rusqlite::{Connection, Transaction, params};

use crate::error::{Result, StorageError};
use crate::models::{AudioSegment, Screenshot, SearchFilter, SearchResult, SearchSource};

/// Length of one block. Screenshots of one display, app and window title in one
/// block share a result. Blocks are fixed to the clock.
const BLOCK_MS: i64 = 10 * 60 * 1000;

#[derive(PartialEq, Eq, Hash)]
struct BlockKey {
    display_id: String,
    app_name: String,
    window_title: String,
    block: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum HitId {
    Screen(i64),
    Audio(i64),
}

/// A result before its row and snippet are loaded.
struct Hit {
    id: HitId,
    time: i64,
}

pub(crate) fn search(
    conn: &Connection,
    query: &str,
    filter: &SearchFilter,
    limit: usize,
    offset: usize,
) -> Result<Vec<SearchResult>> {
    // FTS5 parses the MATCH argument as query syntax, so raw user input with
    // punctuation (parens, quotes, `*`, ...) triggers a syntax error that would
    // otherwise surface to the user as a misleading "No matches". Convert the
    // input into quoted terms via `sanitize_fts5_query` so arbitrary
    // input is safe. A query with no alphanumeric characters has no search
    // terms, so return empty rather than building a degenerate MATCH
    // expression. See CHR-68 / CHR-63.
    if !query.chars().any(char::is_alphanumeric) {
        return Ok(Vec::new());
    }
    let match_query = sanitize_fts5_query(query);

    // One snapshot for every read, so a delete in between can't shorten the page.
    let tx = conn.unchecked_transaction()?;
    find_hits(&tx, &match_query, filter, offset + limit)
        .and_then(|mut hits| {
            hits.drain(..offset.min(hits.len()));
            load_results(&tx, &match_query, &hits)
        })
        .map_err(|e| map_fts5_error(e, query.chars().count()))
}

/// The newest `want` results, with screen and audio merged by time.
fn find_hits(
    tx: &Transaction,
    match_query: &str,
    filter: &SearchFilter,
    want: usize,
) -> rusqlite::Result<Vec<Hit>> {
    // A page can come entirely from one source, so each one is read up to `want`.
    let screen = match filter {
        SearchFilter::All | SearchFilter::ScreenOnly => screen_hits(tx, match_query, want)?,
        SearchFilter::AudioOnly => Vec::new(),
    };
    let audio = match filter {
        SearchFilter::All | SearchFilter::AudioOnly => audio_hits(tx, match_query, want)?,
        SearchFilter::ScreenOnly => Vec::new(),
    };
    let mut hits = merge_by_time(screen, audio);
    hits.truncate(want);
    Ok(hits)
}

/// The newest matching screenshot of each block, newest first.
///
/// Row id stands in for capture time, so the read can stop early. A new code
/// path that inserts old screenshots would break this order.
fn screen_hits(tx: &Transaction, match_query: &str, want: usize) -> rusqlite::Result<Vec<Hit>> {
    let mut stmt = tx.prepare(
        "SELECT s.id, s.timestamp, s.display_id, s.app_name, s.window_title
         FROM screenshots_fts
         JOIN screenshots s ON s.id = screenshots_fts.rowid
         WHERE screenshots_fts MATCH ?1
         ORDER BY screenshots_fts.rowid DESC",
    )?;
    let mut rows = stmt.query(params![match_query])?;
    let mut seen = HashSet::new();
    let mut hits = Vec::new();
    while hits.len() < want {
        let Some(row) = rows.next()? else { break };
        let time: i64 = row.get(1)?;
        let key = BlockKey {
            display_id: row.get(2)?,
            app_name: row.get::<_, Option<String>>(3)?.unwrap_or_default(),
            window_title: row.get::<_, Option<String>>(4)?.unwrap_or_default(),
            block: time.div_euclid(BLOCK_MS),
        };
        if seen.insert(key) {
            let id = HitId::Screen(row.get(0)?);
            hits.push(Hit { id, time });
        }
    }
    Ok(hits)
}

/// Matching audio segments, newest first. Sorted by start time, because a
/// leftover segment can be saved long after it started.
fn audio_hits(tx: &Transaction, match_query: &str, want: usize) -> rusqlite::Result<Vec<Hit>> {
    let mut stmt = tx.prepare(
        "SELECT a.id, a.start_timestamp
         FROM audio_fts
         JOIN audio_segments a ON a.id = audio_fts.rowid
         WHERE audio_fts MATCH ?1
         ORDER BY a.start_timestamp DESC, a.id DESC
         LIMIT ?2",
    )?;
    stmt.query_map(params![match_query, want as i64], |row| {
        Ok(Hit {
            id: HitId::Audio(row.get(0)?),
            time: row.get(1)?,
        })
    })?
    .collect()
}

/// Merge two newest-first lists by time. A screen hit goes first on a tie.
fn merge_by_time(screen: Vec<Hit>, audio: Vec<Hit>) -> Vec<Hit> {
    let mut out = Vec::with_capacity(screen.len() + audio.len());
    let mut screen = screen.into_iter().peekable();
    let mut audio = audio.into_iter().peekable();
    while let (Some(s), Some(a)) = (screen.peek(), audio.peek()) {
        let next = if s.time >= a.time {
            screen.next()
        } else {
            audio.next()
        };
        out.extend(next);
    }
    out.extend(screen);
    out.extend(audio);
    out
}

/// Load the rows and snippets for `hits`, in the same order.
fn load_results(
    tx: &Transaction,
    match_query: &str,
    hits: &[Hit],
) -> rusqlite::Result<Vec<SearchResult>> {
    let mut screen_ids = Vec::new();
    let mut audio_ids = Vec::new();
    for hit in hits {
        match hit.id {
            HitId::Screen(id) => screen_ids.push(id),
            HitId::Audio(id) => audio_ids.push(id),
        }
    }
    let mut loaded = HashMap::with_capacity(hits.len());
    load_screens(tx, match_query, &screen_ids, &mut loaded)?;
    load_audio(tx, match_query, &audio_ids, &mut loaded)?;
    Ok(hits.iter().filter_map(|h| loaded.remove(&h.id)).collect())
}

/// The ids as a SQL list, with the lowest and the highest. `None` when empty.
/// The range keeps FTS5 from stepping through matches above the highest id or
/// below the lowest. The list picks the exact rows.
fn id_list(ids: &[i64]) -> Option<(String, i64, i64)> {
    let list = ids.iter().map(i64::to_string).collect::<Vec<_>>().join(",");
    Some((list, *ids.iter().min()?, *ids.iter().max()?))
}

fn load_screens(
    tx: &Transaction,
    match_query: &str,
    ids: &[i64],
    out: &mut HashMap<HitId, SearchResult>,
) -> rusqlite::Result<()> {
    let Some((list, low, high)) = id_list(ids) else {
        return Ok(());
    };
    let mut stmt = tx.prepare(&format!(
        "SELECT s.id, s.timestamp, s.display_id, s.app_name, s.app_bundle_id,
                s.window_title, s.image_path, s.ocr_text, s.phash, s.resolution,
                s.created_at,
                snippet(screenshots_fts, -1, '<b>', '</b>', '...', 32) AS snip,
                rank
         FROM screenshots_fts
         JOIN screenshots s ON s.id = screenshots_fts.rowid
         WHERE screenshots_fts MATCH ?1
           AND screenshots_fts.rowid BETWEEN ?2 AND ?3
           AND +screenshots_fts.rowid IN ({list})"
    ))?;
    let mut rows = stmt.query(params![match_query, low, high])?;
    while let Some(row) = rows.next()? {
        let screenshot = Screenshot {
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
        };
        out.insert(
            HitId::Screen(screenshot.id),
            SearchResult {
                source: SearchSource::Screen(screenshot),
                snippet: row.get(11)?,
                rank: row.get(12)?,
            },
        );
    }
    Ok(())
}

fn load_audio(
    tx: &Transaction,
    match_query: &str,
    ids: &[i64],
    out: &mut HashMap<HitId, SearchResult>,
) -> rusqlite::Result<()> {
    let Some((list, low, high)) = id_list(ids) else {
        return Ok(());
    };
    let mut stmt = tx.prepare(&format!(
        "SELECT a.id, a.start_timestamp, a.end_timestamp, a.source, a.audio_path,
                a.transcript, a.whisper_model, a.language, a.created_at,
                snippet(audio_fts, -1, '<b>', '</b>', '...', 32) AS snip,
                rank
         FROM audio_fts
         JOIN audio_segments a ON a.id = audio_fts.rowid
         WHERE audio_fts MATCH ?1
           AND audio_fts.rowid BETWEEN ?2 AND ?3
           AND +audio_fts.rowid IN ({list})"
    ))?;
    let mut rows = stmt.query(params![match_query, low, high])?;
    while let Some(row) = rows.next()? {
        let segment = AudioSegment {
            id: row.get(0)?,
            start_timestamp: row.get(1)?,
            end_timestamp: row.get(2)?,
            source: row.get(3)?,
            audio_path: row.get(4)?,
            transcript: row.get(5)?,
            whisper_model: row.get(6)?,
            language: row.get(7)?,
            created_at: row.get(8)?,
        };
        out.insert(
            HitId::Audio(segment.id),
            SearchResult {
                source: SearchSource::Audio(segment),
                snippet: row.get(9)?,
                rank: row.get(10)?,
            },
        );
    }
    Ok(())
}

/// Convert raw user input into a safe FTS5 MATCH expression.
///
/// Each word outside quotes becomes a quoted prefix term (`tok` -> `"tok"*`).
/// Text inside a pair of double quotes becomes an exact phrase. A quote left
/// open at the start of the input or after whitespace runs to the end of the
/// input, and its last word matches as a prefix. A quote left open anywhere
/// else (`6" pipe`) acts as a space. FTS5 ANDs the terms.
///
/// No user quote or NUL reaches a term, so every term is a valid FTS5 string
/// and its punctuation is literal. Punctuation inside a word (`foo.bar`) still
/// matches `foo` next to `bar`, not two independent terms.
///
/// A phrase with no alphanumeric character is dropped. `search()` returns early
/// on a query with none at all, because an empty MATCH is a syntax error.
fn sanitize_fts5_query(query: &str) -> String {
    let query = query
        .replace(['\u{201C}', '\u{201D}'], "\"")
        .replace('\0', " ");
    let mut terms = Vec::new();
    let mut rest = query.as_str();
    while let Some((before, after)) = rest.split_once('"') {
        push_words(&mut terms, before);
        if let Some((phrase, tail)) = after.split_once('"') {
            push_phrase(&mut terms, phrase, "");
            rest = tail;
        } else {
            let quote_at = query.len() - after.len() - 1;
            if query[..quote_at].ends_with(|c: char| !c.is_whitespace()) {
                push_words(&mut terms, after);
            } else {
                push_phrase(&mut terms, after, "*");
            }
            rest = "";
        }
    }
    push_words(&mut terms, rest);
    terms.join(" ")
}

fn push_words(terms: &mut Vec<String>, text: &str) {
    terms.extend(text.split_whitespace().map(|word| format!("\"{word}\"*")));
}

fn push_phrase(terms: &mut Vec<String>, phrase: &str, suffix: &str) {
    if phrase.chars().any(char::is_alphanumeric) {
        terms.push(format!("\"{phrase}\"{suffix}"));
    }
}

/// Map an FTS5 `MATCH` query failure to a generic, PII-safe `StorageError`.
///
/// Takes the query *length*, not the query, so it cannot leak user content. FTS5
/// MATCH parse failures — syntax errors, `"no such column: <token>"` from a
/// `tok:` / `-1` column-filter form, unterminated strings — all surface as
/// SQLite's generic error code (`ErrorCode::Unknown` == SQLITE_ERROR), and their
/// messages can echo the user's query token. Any such error is scrubbed to a
/// fixed message, because the returned text flows to the UI as `Response::Error`
/// and `StorageError::Database`'s `Display` would otherwise carry that token.
/// Genuine infrastructure failures (I/O, corruption, locking — distinct codes)
/// pass through unchanged. Only the length is logged. See CHR-67. (After
/// `sanitize_fts5_query`, user input is valid FTS5, so this is defense-in-depth.)
fn map_fts5_error(err: rusqlite::Error, query_len: usize) -> StorageError {
    if matches!(
        &err,
        rusqlite::Error::SqliteFailure(e, _) if e.code == rusqlite::ErrorCode::Unknown
    ) {
        log::debug!("rejected invalid FTS5 query (q_len={query_len})");
        return StorageError::Other("invalid search query syntax".into());
    }
    StorageError::Database(err)
}

#[cfg(test)]
mod tests {
    use rusqlite::trace::{TraceEvent, TraceEventCodes};

    use super::*;
    use crate::models::{AudioSegmentMetadata, ScreenshotMetadata};
    use crate::schema;
    use crate::{audio, screenshots};

    fn setup_db() -> Connection {
        let conn = Connection::open_in_memory().unwrap();
        schema::setup_connection(&conn).unwrap();
        schema::migrate(&conn).unwrap();
        conn
    }

    fn insert_test_screenshot(conn: &Connection) -> i64 {
        let meta = ScreenshotMetadata {
            timestamp: 1_700_000_000_000,
            display_id: "display1".into(),
            app_name: Some("Terminal".into()),
            app_bundle_id: Some("com.apple.Terminal".into()),
            window_title: Some("kubectl".into()),
            image_path: "/data/screenshots/shot.heif".into(),
            ocr_text: Some("deployment pipeline kubernetes cluster".into()),
            phash: None,
            resolution: Some("2560x1440".into()),
        };
        screenshots::insert(conn, &meta).unwrap()
    }

    fn insert_test_audio(conn: &Connection) -> i64 {
        let meta = AudioSegmentMetadata {
            start_timestamp: 1_700_000_000_000,
            end_timestamp: 1_700_000_030_000,
            source: "mic".into(),
            audio_path: "/data/audio/segment.opus".into(),
            transcript: Some("discussing the kubernetes deployment strategy".into()),
            whisper_model: Some("base".into()),
            language: Some("en".into()),
        };
        audio::insert(conn, &meta).unwrap()
    }

    /// The start of a 10-minute clock block.
    const T0: i64 = 1_700_000_400_000;
    const MINUTE: i64 = 60_000;

    fn screen_at(conn: &Connection, timestamp: i64, title: &str, ocr: &str) -> i64 {
        let meta = ScreenshotMetadata {
            timestamp,
            display_id: "display1".into(),
            app_name: Some("Notes".into()),
            app_bundle_id: None,
            window_title: Some(title.into()),
            image_path: "/data/screenshots/shot.heif".into(),
            ocr_text: Some(ocr.into()),
            phash: None,
            resolution: None,
        };
        screenshots::insert(conn, &meta).unwrap()
    }

    fn audio_at(conn: &Connection, start: i64, transcript: &str) -> i64 {
        let meta = AudioSegmentMetadata {
            start_timestamp: start,
            end_timestamp: start + 30_000,
            source: "mic".into(),
            audio_path: "/data/audio/segment.opus".into(),
            transcript: Some(transcript.into()),
            whisper_model: Some("base".into()),
            language: Some("en".into()),
        };
        audio::insert(conn, &meta).unwrap()
    }

    fn kinds(results: &[SearchResult]) -> Vec<&'static str> {
        results
            .iter()
            .map(|r| match r.source {
                SearchSource::Screen(_) => "screen",
                SearchSource::Audio(_) => "audio",
            })
            .collect()
    }

    fn hit_keys(results: &[SearchResult]) -> Vec<(&'static str, i64)> {
        results
            .iter()
            .map(|r| match &r.source {
                SearchSource::Screen(s) => ("screen", s.id),
                SearchSource::Audio(a) => ("audio", a.id),
            })
            .collect()
    }

    #[test]
    fn results_are_newest_first_across_sources() {
        let conn = setup_db();
        let s1 = screen_at(&conn, T0, "one", "kubernetes");
        let a1 = audio_at(&conn, T0 + MINUTE, "kubernetes");
        let s2 = screen_at(&conn, T0 + 2 * MINUTE, "two", "kubernetes");
        let a2 = audio_at(&conn, T0 + 3 * MINUTE, "kubernetes");
        let results = search(&conn, "kubernetes", &SearchFilter::All, 10, 0).unwrap();
        assert_eq!(
            hit_keys(&results),
            [("audio", a2), ("screen", s2), ("audio", a1), ("screen", s1)]
        );
    }

    #[test]
    fn audio_saved_late_is_listed_at_its_start_time() {
        let conn = setup_db();
        let newer = audio_at(&conn, T0 + 2 * MINUTE, "kubernetes");
        let shot = screen_at(&conn, T0 + MINUTE, "one", "kubernetes");
        let late = audio_at(&conn, T0, "kubernetes");
        assert!(
            late > newer,
            "fixture premise: the old segment has the higher id"
        );
        let results = search(&conn, "kubernetes", &SearchFilter::All, 10, 0).unwrap();
        assert_eq!(
            hit_keys(&results),
            [("audio", newer), ("screen", shot), ("audio", late)]
        );
    }

    #[test]
    fn a_screen_hit_goes_first_on_a_tie() {
        let conn = setup_db();
        let a = audio_at(&conn, T0, "kubernetes");
        let s = screen_at(&conn, T0, "one", "kubernetes");
        let results = search(&conn, "kubernetes", &SearchFilter::All, 10, 0).unwrap();
        assert_eq!(hit_keys(&results), [("screen", s), ("audio", a)]);
    }

    #[test]
    fn audio_with_the_same_start_time_is_listed_by_id() {
        let conn = setup_db();
        let first = audio_at(&conn, T0, "kubernetes");
        let second = audio_at(&conn, T0, "kubernetes");
        let results = search(&conn, "kubernetes", &SearchFilter::All, 10, 0).unwrap();
        assert_eq!(hit_keys(&results), [("audio", second), ("audio", first)]);
    }

    #[test]
    fn audio_is_ordered_by_its_start_not_its_end() {
        let conn = setup_db();
        let long = audio_at(&conn, T0, "kubernetes");
        let end = T0 + 5 * MINUTE;
        conn.execute(
            "UPDATE audio_segments SET end_timestamp = ?1 WHERE id = ?2",
            [end, long],
        )
        .unwrap();
        let short = audio_at(&conn, T0 + MINUTE, "kubernetes");
        let results = search(&conn, "kubernetes", &SearchFilter::All, 10, 0).unwrap();
        assert_eq!(hit_keys(&results), [("audio", short), ("audio", long)]);
    }

    #[test]
    fn a_common_word_returns_the_newest_match_first() {
        let conn = setup_db();
        let mut newest = Vec::new();
        for i in 0..30 {
            // The oldest match has the best bm25 score.
            let text = match i {
                0 => "kubernetes kubernetes kubernetes",
                i if i % 3 == 2 => "nothing here",
                _ => "kubernetes in a longer line of other words",
            };
            let id = screen_at(&conn, T0 + i * MINUTE, &format!("window {i}"), text);
            if i % 3 != 2 {
                newest.insert(0, ("screen", id));
            }
        }
        let results = search(&conn, "kubernetes", &SearchFilter::All, 5, 0).unwrap();
        assert_eq!(hit_keys(&results), newest[..5]);
    }

    #[test]
    fn pages_join_into_the_full_list() {
        let conn = setup_db();
        for i in 0..5 {
            screen_at(&conn, T0 + i * MINUTE, &format!("window {i}"), "kubernetes");
        }
        // More than one page of audio, so its reads must go past the limit too.
        for i in 0..3 {
            audio_at(&conn, T0 + i * MINUTE + 1, "kubernetes");
        }
        let full = search(&conn, "kubernetes", &SearchFilter::All, 10, 0).unwrap();
        assert_eq!(full.len(), 8, "fixture premise: eight matches");
        let mut joined = Vec::new();
        for offset in (0..8).step_by(2) {
            let page = search(&conn, "kubernetes", &SearchFilter::All, 2, offset).unwrap();
            joined.extend(hit_keys(&page));
        }
        assert_eq!(joined, hit_keys(&full));
    }

    #[test]
    fn one_window_in_one_block_gives_its_newest_match() {
        let conn = setup_db();
        let mut last = 0;
        for i in 0..=9 {
            last = screen_at(&conn, T0 + i * MINUTE, "plan", "kubernetes");
        }
        let results = search(&conn, "kubernetes", &SearchFilter::All, 10, 0).unwrap();
        assert_eq!(hit_keys(&results), [("screen", last)]);
    }

    #[test]
    fn another_display_app_title_or_block_gives_another_hit() {
        let conn = setup_db();
        let insert = |timestamp, display: &str, app: Option<&str>, title: Option<&str>| {
            let meta = ScreenshotMetadata {
                timestamp,
                display_id: display.into(),
                app_name: app.map(Into::into),
                app_bundle_id: None,
                window_title: title.map(Into::into),
                image_path: "/data/screenshots/shot.heif".into(),
                ocr_text: Some("kubernetes".into()),
                phash: None,
                resolution: None,
            };
            screenshots::insert(&conn, &meta).unwrap()
        };
        let base = insert(T0, "1", Some("Notes"), Some("plan"));
        let display = insert(T0 + 1, "2", Some("Notes"), Some("plan"));
        let app = insert(T0 + 2, "1", Some("Mail"), Some("plan"));
        let title = insert(T0 + 3, "1", Some("Notes"), Some("todo"));
        insert(T0 + 4, "1", None, None);
        // A missing app or title is the same as an empty one.
        let untitled = insert(T0 + 5, "1", Some(""), Some(""));
        let next_block = insert(T0 + 10 * MINUTE, "1", Some("Notes"), Some("plan"));
        let results = search(&conn, "kubernetes", &SearchFilter::All, 10, 0).unwrap();
        assert_eq!(
            hit_keys(&results),
            [next_block, untitled, title, app, display, base].map(|id| ("screen", id))
        );
    }

    #[test]
    fn different_text_in_one_window_and_block_gives_one_hit() {
        let conn = setup_db();
        screen_at(&conn, T0, "plan", "kubernetes upgrade notes");
        let newest = screen_at(&conn, T0 + MINUTE, "plan", "lunch and kubernetes");
        let results = search(&conn, "kubernetes", &SearchFilter::All, 10, 0).unwrap();
        assert_eq!(hit_keys(&results), [("screen", newest)]);
    }

    #[test]
    fn grouped_screenshots_do_not_use_up_the_limit() {
        let conn = setup_db();
        let old = screen_at(&conn, T0, "todo", "kubernetes");
        let mut newest = 0;
        for i in 1..=9 {
            newest = screen_at(&conn, T0 + i * MINUTE, "plan", "kubernetes");
        }
        let results = search(&conn, "kubernetes", &SearchFilter::All, 2, 0).unwrap();
        assert_eq!(hit_keys(&results), [("screen", newest), ("screen", old)]);
    }

    #[test]
    fn windows_that_take_turns_in_one_block_give_one_hit_each() {
        let conn = setup_db();
        let mut last = [0; 2];
        for i in 0..6 {
            let title = ["plan", "todo"][i % 2];
            last[i % 2] = screen_at(&conn, T0 + i as i64, title, "kubernetes");
        }
        let results = search(&conn, "kubernetes", &SearchFilter::All, 10, 0).unwrap();
        assert_eq!(
            hit_keys(&results),
            [("screen", last[1]), ("screen", last[0])]
        );
    }

    #[test]
    fn a_delete_during_a_search_does_not_shorten_the_page() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("search.db");
        let mut reader = Connection::open(&path).unwrap();
        schema::setup_connection(&reader).unwrap();
        schema::migrate(&reader).unwrap();
        let id = screen_at(&reader, T0, "plan", "kubernetes");
        let writer = Connection::open(&path).unwrap();
        schema::setup_connection(&writer).unwrap();

        // Delete the match after its id is found and before its row is loaded.
        let hook = move |event: TraceEvent<'_>| {
            if let TraceEvent::Stmt(_, sql) = event
                && sql.contains("snippet(")
            {
                writer.execute("DELETE FROM screenshots", []).unwrap();
            }
        };
        reader
            .trace_v2(TraceEventCodes::SQLITE_TRACE_STMT, Some(hook))
            .unwrap();
        let results = search(&reader, "kubernetes", &SearchFilter::All, 10, 0).unwrap();
        assert_eq!(hit_keys(&results), [("screen", id)]);

        let after = search(&reader, "kubernetes", &SearchFilter::All, 10, 0).unwrap();
        assert!(after.is_empty(), "the delete must have run");
    }

    #[test]
    fn search_finds_screenshot_by_ocr_text() {
        let conn = setup_db();
        insert_test_screenshot(&conn);

        let results = search(&conn, "pipeline", &SearchFilter::All, 10, 0).unwrap();
        assert_eq!(results.len(), 1);
        assert!(results[0].snippet.contains("<b>pipeline</b>"));
        let SearchSource::Screen(shot) = &results[0].source else {
            panic!("expected a screen hit");
        };
        assert_eq!(shot.app_name.as_deref(), Some("Terminal"));
        assert_eq!(shot.window_title.as_deref(), Some("kubectl"));
    }

    #[test]
    fn search_finds_audio_by_transcript() {
        let conn = setup_db();
        insert_test_audio(&conn);

        let results = search(&conn, "strategy", &SearchFilter::All, 10, 0).unwrap();
        assert_eq!(results.len(), 1);
        assert!(matches!(results[0].source, SearchSource::Audio(_)));
    }

    #[test]
    fn search_finds_both_with_shared_term() {
        let conn = setup_db();
        insert_test_screenshot(&conn);
        insert_test_audio(&conn);

        let results = search(&conn, "kubernetes", &SearchFilter::All, 10, 0).unwrap();
        assert_eq!(results.len(), 2);

        let has_screen = results
            .iter()
            .any(|r| matches!(r.source, SearchSource::Screen(_)));
        let has_audio = results
            .iter()
            .any(|r| matches!(r.source, SearchSource::Audio(_)));
        assert!(has_screen);
        assert!(has_audio);
    }

    #[test]
    fn search_screen_only_filter() {
        let conn = setup_db();
        insert_test_screenshot(&conn);
        insert_test_audio(&conn);

        let results = search(&conn, "kubernetes", &SearchFilter::ScreenOnly, 10, 0).unwrap();
        assert_eq!(results.len(), 1);
        assert!(matches!(results[0].source, SearchSource::Screen(_)));
    }

    #[test]
    fn search_audio_only_filter() {
        let conn = setup_db();
        insert_test_screenshot(&conn);
        insert_test_audio(&conn);

        let results = search(&conn, "kubernetes", &SearchFilter::AudioOnly, 10, 0).unwrap();
        assert_eq!(results.len(), 1);
        assert!(matches!(results[0].source, SearchSource::Audio(_)));
    }

    #[test]
    fn search_respects_limit_and_offset() {
        let conn = setup_db();
        insert_test_screenshot(&conn);
        insert_test_audio(&conn);

        // Both match "kubernetes", limit to 1
        let results = search(&conn, "kubernetes", &SearchFilter::All, 1, 0).unwrap();
        assert_eq!(results.len(), 1);

        // Offset past first result
        let results = search(&conn, "kubernetes", &SearchFilter::All, 10, 1).unwrap();
        assert_eq!(results.len(), 1);

        // Offset past all results
        let results = search(&conn, "kubernetes", &SearchFilter::All, 10, 2).unwrap();
        assert_eq!(results.len(), 0);
    }

    #[test]
    fn search_returns_empty_for_no_match() {
        let conn = setup_db();
        insert_test_screenshot(&conn);
        insert_test_audio(&conn);

        let results = search(&conn, "nonexistentterm", &SearchFilter::All, 10, 0).unwrap();
        assert_eq!(results.len(), 0);
    }

    #[test]
    fn search_with_punctuation_does_not_error() {
        // FTS5-significant punctuation (parens, `*`) must be treated as
        // literal text, not query syntax — otherwise a syntax error surfaces as
        // a misleading "No matches". Regression: CHR-68.
        let conn = setup_db();
        insert_test_screenshot(&conn); // ocr: "deployment pipeline kubernetes cluster"

        let results = search(&conn, "pipeline)", &SearchFilter::All, 10, 0)
            .expect("punctuation query must not be an FTS5 syntax error");
        assert_eq!(results.len(), 1);
        assert!(matches!(results[0].source, SearchSource::Screen(_)));
    }

    #[test]
    fn search_multi_word_uses_and_not_phrase() {
        // Multi-word queries must match documents containing all the words in
        // any order/position (AND), not only as an adjacent phrase. Guards
        // against a phrase-quoting fix that would silently regress search.
        let conn = setup_db();
        insert_test_screenshot(&conn); // "deployment pipeline kubernetes cluster"

        // Both words are present but reversed and non-adjacent in the doc.
        let results = search(&conn, "kubernetes deployment", &SearchFilter::All, 10, 0).unwrap();
        assert_eq!(results.len(), 1);
        assert!(matches!(results[0].source, SearchSource::Screen(_)));
    }

    #[test]
    fn search_supports_prefix_match() {
        // A partial word should match longer terms (deploy -> deployment).
        let conn = setup_db();
        insert_test_screenshot(&conn); // "deployment pipeline kubernetes cluster"

        let results = search(&conn, "deploy", &SearchFilter::All, 10, 0).unwrap();
        assert_eq!(results.len(), 1);
        assert!(matches!(results[0].source, SearchSource::Screen(_)));
    }

    #[test]
    fn search_punctuation_only_returns_empty() {
        let conn = setup_db();
        insert_test_screenshot(&conn);
        // A query with no actual search terms must return empty, not error.
        let results = search(&conn, "()", &SearchFilter::All, 10, 0).unwrap();
        assert!(results.is_empty());
    }

    #[test]
    fn sanitize_fts5_query_quotes_and_prefixes_tokens() {
        assert_eq!(sanitize_fts5_query("foo bar"), "\"foo\"* \"bar\"*");
        // FTS5-significant punctuation stays inside the quoted literal.
        assert_eq!(sanitize_fts5_query("foo(bar)"), "\"foo(bar)\"*");
    }

    #[test]
    fn sanitize_fts5_query_handles_quotes() {
        let cases = [
            // A closed pair is exact. An open quote prefixes its last word.
            (r#""foo bar""#, r#""foo bar""#),
            (r#""foo ba"#, r#""foo ba"*"#),
            (r#"baz "foo bar" qux"#, r#""baz"* "foo bar" "qux"*"#),
            (r#""foo bar" "baz qu"#, r#""foo bar" "baz qu"*"#),
            // Curly quotes, including one paired with a straight quote.
            ("\u{201C}foo bar\u{201D}", r#""foo bar""#),
            ("\u{201C}foo bar\"", r#""foo bar""#),
            // A pair is a phrase anywhere. A lone quote right after a word
            // or a closed pair is a space.
            (r#"foo"bar baz""#, r#""foo"* "bar baz""#),
            (r#"6" pipe fitting"#, r#""6"* "pipe"* "fitting"*"#),
            (r#""foo bar"" baz qux"#, r#""foo bar" "baz"* "qux"*"#),
            // Phrases with nothing to search for are dropped.
            (r#""" foo"#, r#""foo"*"#),
            (r#""--" foo"#, r#""foo"*"#),
            (r#"foo ""#, r#""foo"*"#),
            ("foo\0bar", r#""foo"* "bar"*"#),
        ];
        for (input, expected) in cases {
            assert_eq!(sanitize_fts5_query(input), expected, "input: {input:?}");
        }
    }

    #[test]
    fn search_phrase_matches_adjacent_words_in_order() {
        let conn = setup_db();
        insert_test_screenshot(&conn); // "deployment pipeline kubernetes cluster"
        insert_test_audio(&conn); // "discussing the kubernetes deployment strategy"
        let sources = |q| kinds(&search(&conn, q, &SearchFilter::All, 10, 0).unwrap());

        // Unquoted, both records hold both words.
        assert_eq!(sources("kubernetes deployment"), ["screen", "audio"]);
        assert_eq!(sources(r#""kubernetes deployment""#), ["audio"]);
        assert_eq!(sources(r#""deployment pipeline""#), ["screen"]);
        // Wrong order, then right order but apart.
        assert!(sources(r#""pipeline deployment""#).is_empty());
        assert!(sources(r#""deployment kubernetes""#).is_empty());

        // The last word matches as a prefix only while the quote is open.
        assert_eq!(sources(r#""kubernetes deploy"#), ["audio"]);
        assert!(sources(r#""kubernetes deploy""#).is_empty());

        assert_eq!(sources(r#""kubernetes deployment" strat"#), ["audio"]);
        assert!(sources(r#""kubernetes deployment" pipeline"#).is_empty());
    }

    #[test]
    fn search_empty_phrases() {
        let conn = setup_db();
        insert_test_screenshot(&conn);
        for query in [r#""""#, r#""--""#] {
            let results = search(&conn, query, &SearchFilter::All, 10, 0).unwrap();
            assert!(results.is_empty(), "query: {query:?}");
        }
        let results = search(&conn, r#""--" kubernetes"#, &SearchFilter::All, 10, 0).unwrap();
        assert_eq!(results.len(), 1);
    }

    #[test]
    fn search_never_errors_on_awkward_input() {
        let conn = setup_db();
        insert_test_screenshot(&conn);
        insert_test_audio(&conn);
        let queries = [
            r#"""#,
            r#""foo bar"#,
            r#"foo""#,
            r#"foo " bar"#,
            r#""""#,
            r#""""foo""""#,
            r#"""foo"""#,
            r#""foo""bar""#,
            r#""foo bar" "baz"#,
            r#"foo"bar baz""#,
            r#"6" pipe"#,
            "\u{201C}foo bar\u{201D}",
            "\u{201C}foo bar",
            "\u{201D}foo\u{201C}",
            "foo\0bar",
            "\"foo\0bar\"",
            "\"foo\0",
            "\0\"\0\"\0foo",
            r#""foo (bar)""#,
            r#""foo* bar""#,
            r#""ocr_text: foo""#,
            r#""-foo - bar""#,
            r#""foo"* AND NOT ("bar""#,
            r#"NEAR("foo" "bar", 2)"#,
            r#"ocr_text:"foo" ^"bar" + "baz""#,
            // Rust counts this symbol as alphanumeric. FTS5 finds no token in it.
            "\u{24B6}",
            "\"\u{24B6}\"",
        ];
        for query in queries {
            for filter in [SearchFilter::ScreenOnly, SearchFilter::AudioOnly] {
                let result = search(&conn, query, &filter, 10, 0);
                assert!(result.is_ok(), "query {query:?}: {:?}", result.err());
            }
        }
    }

    #[test]
    fn map_fts5_error_does_not_leak_query() {
        // CHR-67: a syntax error must not echo the raw query back to the UI.
        let conn = setup_db();
        let secret = "leakyterm)";
        let mut stmt = conn
            .prepare("SELECT rowid FROM screenshots_fts WHERE screenshots_fts MATCH ?1")
            .unwrap();
        let err = stmt
            .query_map(params![secret], |_| -> rusqlite::Result<()> { Ok(()) })
            .and_then(|rows| rows.collect::<rusqlite::Result<Vec<()>>>())
            .expect_err("raw punctuation must trigger an FTS5 syntax error");
        let msg = map_fts5_error(err, secret.chars().count()).to_string();
        assert!(!msg.contains("leakyterm"), "must not leak the query: {msg}");
    }

    #[test]
    fn map_fts5_error_scrubs_non_syntax_parse_errors() {
        // A column-filter form ("tok:") yields "no such column: <tok>", which is
        // NOT "fts5: syntax error" but still echoes the user's token, so it must
        // be scrubbed too. Regression for the PR #27 review (CHR-67).
        let conn = setup_db();
        let secret = "topsecret:x";
        let mut stmt = conn
            .prepare("SELECT rowid FROM screenshots_fts WHERE screenshots_fts MATCH ?1")
            .unwrap();
        let err = stmt
            .query_map(params![secret], |_| -> rusqlite::Result<()> { Ok(()) })
            .and_then(|rows| rows.collect::<rusqlite::Result<Vec<()>>>())
            .expect_err("column-filter query should be an FTS5 parse error");
        assert!(
            err.to_string().contains("no such column"),
            "test premise: expected a non-syntax FTS5 parse error, got: {err}"
        );
        let msg = map_fts5_error(err, secret.chars().count()).to_string();
        assert!(
            !msg.contains("topsecret"),
            "must not leak the query token: {msg}"
        );
    }

    #[test]
    fn search_with_punctuation_matches_audio() {
        // The same sanitization must protect the audio FTS branch, not just screens.
        let conn = setup_db();
        insert_test_audio(&conn); // transcript: "discussing the kubernetes deployment strategy"

        let results = search(&conn, "deployment)", &SearchFilter::All, 10, 0)
            .expect("punctuation query must not be an FTS5 syntax error");
        assert_eq!(results.len(), 1);
        assert!(matches!(results[0].source, SearchSource::Audio(_)));
    }

    #[test]
    fn search_whitespace_only_returns_empty() {
        // No alphanumeric characters -> no search terms -> empty, not an error.
        let conn = setup_db();
        insert_test_screenshot(&conn);

        let results = search(&conn, "   \t  ", &SearchFilter::All, 10, 0).unwrap();
        assert!(results.is_empty());
    }

    #[test]
    fn search_intra_token_punctuation_is_adjacent_phrase() {
        // A token with internal punctuation sanitizes to a quoted phrase, so it
        // matches the words ADJACENT (finds "kubernetes deployment" together)
        // rather than as independent AND terms anywhere in the document.
        let conn = setup_db();
        insert_test_screenshot(&conn); // "deployment pipeline kubernetes cluster" (not adjacent)
        insert_test_audio(&conn); // "...the kubernetes deployment strategy" (adjacent)

        let results = search(&conn, "kubernetes.deployment", &SearchFilter::All, 10, 0).unwrap();
        assert_eq!(results.len(), 1);
        assert!(matches!(results[0].source, SearchSource::Audio(_)));
    }
}
