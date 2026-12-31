use std::cmp::Reverse;
use std::collections::{HashMap, HashSet};

use rusqlite::{Connection, ToSql, Transaction, params};

use crate::error::{Result, StorageError};
use crate::models::{AudioSegment, Screenshot, SearchFilter, SearchResult, SearchSource};

/// Length of one block. Screenshots of one display, app and window title in one
/// block share a result. Blocks are fixed to the clock.
const BLOCK_MS: i64 = 10 * 60 * 1000;
/// The most terms that the snippets of a range search look for at once.
const SNIPPET_TERMS: usize = 5;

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

/// Hits that came from one MATCH expression.
struct Section {
    match_query: String,
    /// `None` when the list has no sections.
    words_together: Option<bool>,
    hits: Vec<Hit>,
}

/// What a snippet puts around a matched word.
#[derive(Clone, Copy)]
enum Marks {
    Bold,
    None,
}

impl Marks {
    fn sql(self) -> &'static str {
        match self {
            Marks::Bold => "'<b>', '</b>'",
            Marks::None => "'', ''",
        }
    }
}

/// One search term: a word outside quotes, or a quoted phrase.
#[derive(Clone)]
struct Term {
    /// Holds no double quote and no NUL.
    text: String,
    /// Whether the last word can be partly typed.
    prefix: bool,
}

impl Term {
    /// Whether this term counts toward the two terms that sections need. A term
    /// with no letter or digit does not. FTS5 ignores most of them, but it can
    /// find some, such as newer emoji.
    fn counts(&self) -> bool {
        self.text.chars().any(char::is_alphanumeric)
    }

    fn quoted(&self) -> String {
        format!("\"{}\"{}", self.text, if self.prefix { "*" } else { "" })
    }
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
    // otherwise surface to the user as a misleading "No matches". Split the
    // input into terms with `sanitize_fts5_query`. The query builders quote
    // each term, so arbitrary input is safe. A query with no alphanumeric
    // characters has no search terms, so return empty rather than building a
    // degenerate MATCH expression. See CHR-68 / CHR-63.
    if !query.chars().any(char::is_alphanumeric) {
        return Ok(Vec::new());
    }
    let mut terms = sanitize_fts5_query(query);
    if held(&terms) != Held::No {
        terms.pop();
    }
    if !terms.iter().any(Term::counts) {
        return Ok(Vec::new());
    }

    // One snapshot for every read, so a delete in between can't shorten the page.
    let tx = conn.unchecked_transaction()?;
    find_page(&tx, &terms, filter, limit, offset, all_words)
        .and_then(|sections| load_page(&tx, &sections))
        .map_err(|e| map_fts5_error(e, query.chars().count()))
}

/// The matches whose time is in `[from, to)`, in one list, newest first, with
/// plain snippets. A block gives its newest match. A sound's time is its start.
/// Pictures are ordered by row id, so both can be off after the clock was set
/// back. The caller holds the transaction.
pub(crate) fn search_range(
    conn: &Connection,
    query: &str,
    filter: &SearchFilter,
    range: (i64, i64),
    limit: usize,
    offset: usize,
) -> Result<Vec<SearchResult>> {
    if !query.chars().any(char::is_alphanumeric) {
        return Ok(Vec::new());
    }
    let terms = sanitize_fts5_query(query);
    let match_query = all_words(&terms);
    let want = offset + limit;
    hits_in(
        conn,
        &match_query,
        filter,
        Some(range),
        want,
        &mut HashSet::new(),
    )
    .and_then(|mut hits| {
        hits.drain(..offset.min(hits.len()));
        let mut section = Section {
            match_query,
            words_together: None,
            hits,
        };
        let mut found = Vec::new();
        for few in snippet_terms(&terms).chunks(SNIPPET_TERMS) {
            section.match_query = all_words(few);
            found = load_results(conn, &section, Marks::None)?;
            // Some terms hold only symbols in which FTS5 finds no word. If all
            // of these do, they match nothing. Otherwise they match every hit.
            if found.len() == section.hits.len() {
                break;
            }
        }
        Ok(found)
    })
    .map_err(|e| map_fts5_error(e, query.chars().count()))
}

/// The hits at `offset..offset + limit`, counted across both sections.
/// `join_all` builds the "all words" expression. Tests pass one that drops no
/// term.
fn find_page(
    tx: &Transaction,
    terms: &[Term],
    filter: &SearchFilter,
    limit: usize,
    offset: usize,
    join_all: fn(&[Term]) -> String,
) -> rusqlite::Result<Vec<Section>> {
    let want = offset + limit;
    let mut seen = HashSet::new();
    let mut sections = Vec::new();
    if let Some(together) = words_together(terms) {
        let hits = find_hits(tx, &together, filter, want, &mut seen)?;
        if !hits.is_empty() {
            let left = want - hits.len();
            let apart = words_apart(&join_all(terms), &together);
            sections.push(Section {
                match_query: together,
                words_together: Some(true),
                hits,
            });
            // Fewer than `want` "words together" hits means every match was read.
            // So `seen` holds every block that "words apart" has to skip.
            if left > 0 {
                let hits = find_hits(tx, &apart, filter, left, &mut seen)?;
                sections.push(Section {
                    match_query: apart,
                    words_together: Some(false),
                    hits,
                });
            }
        }
    }
    if sections.is_empty() {
        let all = join_all(terms);
        let hits = find_hits(tx, &all, filter, want, &mut seen)?;
        sections.push(Section {
            match_query: all,
            words_together: None,
            hits,
        });
    }
    let mut skip = offset;
    for section in &mut sections {
        let dropped = skip.min(section.hits.len());
        section.hits.drain(..dropped);
        skip -= dropped;
    }
    Ok(sections)
}

fn load_page(tx: &Transaction, sections: &[Section]) -> rusqlite::Result<Vec<SearchResult>> {
    let mut page = Vec::new();
    for section in sections {
        page.extend(load_results(tx, section, Marks::Bold)?);
    }
    Ok(page)
}

/// [`hits_in`] over all time.
fn find_hits(
    tx: &Connection,
    match_query: &str,
    filter: &SearchFilter,
    want: usize,
    seen: &mut HashSet<BlockKey>,
) -> rusqlite::Result<Vec<Hit>> {
    hits_in(tx, match_query, filter, None, want, seen)
}

/// The newest `want` results in `range`, with screen and audio merged by time.
/// Skips screenshots whose block is in `seen`, and adds each new block it reads.
fn hits_in(
    tx: &Connection,
    match_query: &str,
    filter: &SearchFilter,
    range: Option<(i64, i64)>,
    want: usize,
    seen: &mut HashSet<BlockKey>,
) -> rusqlite::Result<Vec<Hit>> {
    // A page can come entirely from one source, so each one is read up to `want`.
    let screen = match filter {
        SearchFilter::All | SearchFilter::ScreenOnly => {
            screen_hits(tx, match_query, range, want, seen)?
        }
        SearchFilter::AudioOnly => Vec::new(),
    };
    let audio = match filter {
        SearchFilter::All | SearchFilter::AudioOnly => audio_hits(tx, match_query, range, want)?,
        SearchFilter::ScreenOnly => Vec::new(),
    };
    let mut hits = merge_by_time(screen, audio);
    hits.truncate(want);
    Ok(hits)
}

/// The newest matching screenshot of each block that is not in `seen`, newest
/// first.
///
/// Row id stands in for capture time, so the read can stop early. A new code
/// path that inserts old screenshots would break this order.
fn screen_hits(
    tx: &Connection,
    match_query: &str,
    range: Option<(i64, i64)>,
    want: usize,
    seen: &mut HashSet<BlockKey>,
) -> rusqlite::Result<Vec<Hit>> {
    let ids = match range {
        Some((from, to)) => match ids_between(tx, from, to)? {
            Some(ids) => Some(ids),
            None => return Ok(Vec::new()),
        },
        None => None,
    };
    let mut values: Vec<&dyn ToSql> = vec![&match_query];
    let mut within = "";
    if let Some((low, high)) = &ids {
        within = "AND screenshots_fts.rowid BETWEEN ?2 AND ?3";
        values.extend([low as &dyn ToSql, high]);
    }
    let mut stmt = tx.prepare(&format!(
        "SELECT s.id, s.timestamp, s.display_id, s.app_name, s.window_title
         FROM screenshots_fts
         JOIN screenshots s ON s.id = screenshots_fts.rowid
         WHERE screenshots_fts MATCH ?1 {within}
         ORDER BY screenshots_fts.rowid DESC"
    ))?;
    let mut rows = stmt.query(values.as_slice())?;
    let mut hits = Vec::new();
    while hits.len() < want {
        let Some(row) = rows.next()? else { break };
        let time: i64 = row.get(1)?;
        // After the clock was set back, an id in between can be out of range.
        if range.is_some_and(|(from, to)| time < from || time >= to) {
            continue;
        }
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

/// The lowest and highest row id of the screenshots in `[from, to)`.
fn ids_between(tx: &Connection, from: i64, to: i64) -> rusqlite::Result<Option<(i64, i64)>> {
    tx.query_row(
        "SELECT MIN(id), MAX(id) FROM screenshots WHERE timestamp >= ?1 AND timestamp < ?2",
        params![from, to],
        |r| Ok(r.get::<_, Option<i64>>(0)?.zip(r.get(1)?)),
    )
}

/// Matching audio segments, newest first. Sorted by start time, because a
/// leftover segment can be saved long after it started.
fn audio_hits(
    tx: &Connection,
    match_query: &str,
    range: Option<(i64, i64)>,
    want: usize,
) -> rusqlite::Result<Vec<Hit>> {
    let want = want as i64;
    let mut values: Vec<&dyn ToSql> = vec![&match_query, &want];
    let mut within = "";
    if let Some((from, to)) = &range {
        within = "AND a.start_timestamp >= ?3 AND a.start_timestamp < ?4";
        values.extend([from as &dyn ToSql, to]);
    }
    let mut stmt = tx.prepare(&format!(
        "SELECT a.id, a.start_timestamp
         FROM audio_fts
         JOIN audio_segments a ON a.id = audio_fts.rowid
         WHERE audio_fts MATCH ?1 {within}
         ORDER BY a.start_timestamp DESC, a.id DESC
         LIMIT ?2"
    ))?;
    stmt.query_map(values.as_slice(), |row| {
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

/// Load the rows and snippets for a section's hits, in the same order.
fn load_results(
    tx: &Connection,
    section: &Section,
    marks: Marks,
) -> rusqlite::Result<Vec<SearchResult>> {
    let mut screen_ids = Vec::new();
    let mut audio_ids = Vec::new();
    for hit in &section.hits {
        match hit.id {
            HitId::Screen(id) => screen_ids.push(id),
            HitId::Audio(id) => audio_ids.push(id),
        }
    }
    let mut loaded = HashMap::with_capacity(section.hits.len());
    load_screens(tx, section, marks, &screen_ids, &mut loaded)?;
    load_audio(tx, section, marks, &audio_ids, &mut loaded)?;
    Ok(section
        .hits
        .iter()
        .filter_map(|h| loaded.remove(&h.id))
        .collect())
}

/// The ids as a SQL list, with the lowest and the highest. `None` when empty.
/// The range keeps FTS5 from stepping through matches above the highest id or
/// below the lowest. The list picks the exact rows.
fn id_list(ids: &[i64]) -> Option<(String, i64, i64)> {
    let list = ids.iter().map(i64::to_string).collect::<Vec<_>>().join(",");
    Some((list, *ids.iter().min()?, *ids.iter().max()?))
}

fn load_screens(
    tx: &Connection,
    section: &Section,
    marks: Marks,
    ids: &[i64],
    out: &mut HashMap<HitId, SearchResult>,
) -> rusqlite::Result<()> {
    let Some((list, low, high)) = id_list(ids) else {
        return Ok(());
    };
    let marks = marks.sql();
    let mut stmt = tx.prepare(&format!(
        "SELECT s.id, s.timestamp, s.display_id, s.app_name, s.app_bundle_id,
                s.window_title, s.image_path, s.ocr_text, s.phash, s.resolution,
                s.created_at,
                snippet(screenshots_fts, -1, {marks}, '...', 32) AS snip,
                rank
         FROM screenshots_fts
         JOIN screenshots s ON s.id = screenshots_fts.rowid
         WHERE screenshots_fts MATCH ?1
           AND screenshots_fts.rowid BETWEEN ?2 AND ?3
           AND +screenshots_fts.rowid IN ({list})"
    ))?;
    let mut rows = stmt.query(params![section.match_query, low, high])?;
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
                words_together: section.words_together,
            },
        );
    }
    Ok(())
}

fn load_audio(
    tx: &Connection,
    section: &Section,
    marks: Marks,
    ids: &[i64],
    out: &mut HashMap<HitId, SearchResult>,
) -> rusqlite::Result<()> {
    let Some((list, low, high)) = id_list(ids) else {
        return Ok(());
    };
    let marks = marks.sql();
    let mut stmt = tx.prepare(&format!(
        "SELECT a.id, a.start_timestamp, a.end_timestamp, a.source, a.audio_path,
                a.transcript, a.whisper_model, a.language, a.created_at,
                snippet(audio_fts, -1, {marks}, '...', 32) AS snip,
                rank
         FROM audio_fts
         JOIN audio_segments a ON a.id = audio_fts.rowid
         WHERE audio_fts MATCH ?1
           AND audio_fts.rowid BETWEEN ?2 AND ?3
           AND +audio_fts.rowid IN ({list})"
    ))?;
    let mut rows = stmt.query(params![section.match_query, low, high])?;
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
                words_together: section.words_together,
            },
        );
    }
    Ok(())
}

/// Split raw user input into search terms that are safe in an FTS5 MATCH.
///
/// Each word outside quotes is a prefix term. Text inside a pair of double
/// quotes is an exact phrase. A quote left open at the start of the input or
/// after whitespace runs to the end of the input, and its last word matches as
/// a prefix. A quote left open anywhere else (`6" pipe`) acts as a space.
///
/// No user quote or NUL reaches a term, so every term is a valid FTS5 string
/// and its punctuation is literal. Punctuation inside a word (`foo.bar`) still
/// matches `foo` next to `bar`, not two independent terms.
///
/// A phrase with no alphanumeric character is dropped. `search()` returns early
/// on a query with none at all, because an empty MATCH is a syntax error.
fn sanitize_fts5_query(query: &str) -> Vec<Term> {
    let query = query
        .replace(['\u{201C}', '\u{201D}'], "\"")
        .replace('\0', " ");
    let mut terms = Vec::new();
    let mut rest = query.as_str();
    while let Some((before, after)) = rest.split_once('"') {
        push_words(&mut terms, before);
        if let Some((phrase, tail)) = after.split_once('"') {
            push_phrase(&mut terms, phrase, false);
            rest = tail;
        } else {
            let quote_at = query.len() - after.len() - 1;
            if query[..quote_at].ends_with(|c: char| !c.is_whitespace()) {
                push_words(&mut terms, after);
            } else {
                push_phrase(&mut terms, after, true);
            }
            rest = "";
        }
    }
    push_words(&mut terms, rest);
    terms
}

fn push_words(terms: &mut Vec<Term>, text: &str) {
    terms.extend(text.split_whitespace().map(|word| Term {
        text: word.into(),
        prefix: true,
    }));
}

fn push_phrase(terms: &mut Vec<Term>, phrase: &str, prefix: bool) {
    let term = Term {
        text: phrase.into(),
        prefix,
    };
    if term.counts() {
        terms.push(term);
    }
}

/// How `search()` treats the last term while it is typed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Held {
    No,
    /// No term before it has a letter or digit.
    Lone,
    /// A term before it has a letter or digit.
    After,
}

/// Says whether the last term waits for a second letter or digit. In scripts
/// without case, one character can be a whole word, so such a letter is never
/// held.
fn held(terms: &[Term]) -> Held {
    let Some((last, before)) = terms.split_last() else {
        return Held::No;
    };
    let mut found = last.text.chars().filter(|c| c.is_alphanumeric());
    let (Some(one), None) = (found.next(), found.next()) else {
        return Held::No;
    };
    if !last.prefix || !(one.is_uppercase() || one.is_lowercase() || one.is_numeric()) {
        return Held::No;
    }
    if before.iter().any(Term::counts) {
        Held::After
    } else {
        Held::Lone
    }
}

/// A match has every term, in any order. FTS5 ANDs terms with only a space
/// between them, and leaves a term with no words out of that AND. An explicit
/// `AND` would not.
///
/// Terms that can't change the rows are left out, since FTS5 builds a full
/// match list for each prefix term. Text is compared as written. Dropping a
/// prefix term is safe only while the tokenizer does no stemming.
fn all_words(terms: &[Term]) -> String {
    let mut kept: Vec<&Term> = Vec::new();
    for term in terms {
        if !kept
            .iter()
            .any(|k| k.text == term.text && k.prefix == term.prefix)
        {
            kept.push(term);
        }
    }
    let implied = |t: &Term| {
        t.prefix
            && kept.iter().any(|other| {
                (other.text.len() > t.text.len() && other.text.starts_with(&t.text))
                    || (!other.prefix && other.text == t.text)
            })
    };
    let quoted: Vec<String> = kept
        .iter()
        .filter(|t| !implied(t))
        .map(|t| t.quoted())
        .collect();
    quoted.join(" ")
}

/// The terms without those that another one starts with, the longest first.
/// FTS5's `snippet` compares all matches of a row with each other and can't be
/// stopped, so many terms for the same words would take very long.
fn snippet_terms(terms: &[Term]) -> Vec<Term> {
    let mut sorted: Vec<(String, &Term)> =
        terms.iter().map(|t| (t.text.to_lowercase(), t)).collect();
    sorted.sort_by_key(|(text, _)| Reverse(text.len()));
    let mut kept: Vec<(String, &Term)> = Vec::new();
    for (text, term) in sorted {
        if !kept.iter().any(|(k, _)| k.starts_with(&text)) {
            kept.push((text, term));
        }
    }
    kept.into_iter().map(|(_, term)| term.clone()).collect()
}

/// Every counted term next to the one before it, in typed order. Only the last
/// one can be partly typed. The other terms can be in any place. `None` for
/// fewer than two counted terms.
fn words_together(terms: &[Term]) -> Option<String> {
    let (counted, others): (Vec<&Term>, Vec<&Term>) = terms.iter().partition(|t| t.counts());
    let [first, .., last] = counted.as_slice() else {
        return None;
    };
    let mut phrase = format!("\"{}\"", first.text);
    for term in &counted[1..] {
        phrase.push_str(&format!(" + \"{}\"", term.text));
    }
    if last.prefix {
        phrase.push('*');
    }
    for term in others {
        phrase.push_str(&format!(" {}", term.quoted()));
    }
    Some(phrase)
}

fn words_apart(all: &str, together: &str) -> String {
    format!("({all}) NOT ({together})")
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
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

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
            media_offset_ms: None,
            ocr_still_path: None,
            ocr_skipped: false,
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
            media_offset_ms: None,
            ocr_still_path: None,
            ocr_skipped: false,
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
                media_offset_ms: None,
                ocr_still_path: None,
                ocr_skipped: false,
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

    fn sectioned(results: &[SearchResult]) -> Vec<((&'static str, i64), Option<bool>)> {
        let sections = results.iter().map(|r| r.words_together);
        hit_keys(results).into_iter().zip(sections).collect()
    }

    #[test]
    fn section_queries_for_typed_input() {
        let cases = [
            ("deploy failed", Some(r#""deploy" + "failed"*"#)),
            (
                "deploy failed again",
                Some(r#""deploy" + "failed" + "again"*"#),
            ),
            (
                r#""deploy failed" prod"#,
                Some(r#""deploy failed" + "prod"*"#),
            ),
            (
                r#"prod "deploy failed""#,
                Some(r#""prod" + "deploy failed""#),
            ),
            (r#"prod "deploy fai"#, Some(r#""prod" + "deploy fai"*"#)),
            // A term with no letter or digit can be anywhere.
            ("deploy - failed", Some(r#""deploy" + "failed"* "-"*"#)),
            ("deploy -", None),
            ("deploy", None),
            ("code code", Some(r#""code" + "code"*"#)),
            (r#""deploy failed""#, None),
        ];
        for (input, expected) in cases {
            let together = words_together(&sanitize_fts5_query(input));
            assert_eq!(together.as_deref(), expected, "input: {input:?}");
        }
        let terms = sanitize_fts5_query("deploy - failed");
        let together = words_together(&terms).unwrap();
        assert_eq!(
            words_apart(&all_words(&terms), &together),
            r#"("deploy"* "-"* "failed"*) NOT ("deploy" + "failed"* "-"*)"#
        );
    }

    #[test]
    fn an_old_match_with_the_words_together_comes_first() {
        let conn = setup_db();
        let old = screen_at(&conn, T0, "one", "the deploy failed again");
        let old_audio = audio_at(&conn, T0 + 1, "our deploy failed");
        let new = screen_at(&conn, T0 + 60 * MINUTE, "two", "failed to deploy");
        let new_audio = audio_at(&conn, T0 + 61 * MINUTE, "deploy it, it failed");
        let results = search(&conn, "deploy failed", &SearchFilter::All, 10, 0).unwrap();
        assert_eq!(
            sectioned(&results),
            [
                (("audio", old_audio), Some(true)),
                (("screen", old), Some(true)),
                (("audio", new_audio), Some(false)),
                (("screen", new), Some(false)),
            ]
        );
        assert!(results[0].snippet.contains("<b>deploy failed</b>"));
        assert!(results[1].snippet.contains("<b>deploy failed</b>"));
    }

    #[test]
    fn both_sections_keep_to_the_filter() {
        let conn = setup_db();
        let screen = screen_at(&conn, T0, "one", "deploy failed");
        let audio = audio_at(&conn, T0, "deploy failed");
        let screen_apart = screen_at(&conn, T0, "two", "failed to deploy");
        let audio_apart = audio_at(&conn, T0, "failed to deploy");
        let find = |filter| search(&conn, "deploy failed", &filter, 10, 0).unwrap();
        assert_eq!(
            sectioned(&find(SearchFilter::ScreenOnly)),
            [
                (("screen", screen), Some(true)),
                (("screen", screen_apart), Some(false)),
            ]
        );
        assert_eq!(
            sectioned(&find(SearchFilter::AudioOnly)),
            [
                (("audio", audio), Some(true)),
                (("audio", audio_apart), Some(false)),
            ]
        );
    }

    #[test]
    fn a_typed_emoji_is_in_every_hit() {
        let conn = setup_db();
        // FTS5 indexes this emoji, and `is_alphanumeric` is false for it.
        let emoji = "\u{1FAE8}";
        screen_at(&conn, T0, "one", "deploy failed");
        let apart = screen_at(&conn, T0, "two", &format!("deploy {emoji} failed"));
        let query = format!("deploy {emoji} failed");
        let find = || search(&conn, &query, &SearchFilter::All, 10, 0).unwrap();
        assert_eq!(sectioned(&find()), [(("screen", apart), None)]);

        let together = screen_at(&conn, T0, "three", &format!("deploy failed {emoji}"));
        assert_eq!(
            sectioned(&find()),
            [
                (("screen", together), Some(true)),
                (("screen", apart), Some(false)),
            ]
        );
    }

    #[test]
    fn a_list_without_sections_says_so() {
        let conn = setup_db();
        screen_at(&conn, T0, "one", "failed to deploy, cluster gone");
        for query in [
            "deploy",
            r#""failed to deploy""#,
            "deploy failed",
            "deploy -",
        ] {
            let results = search(&conn, query, &SearchFilter::All, 10, 0).unwrap();
            assert_eq!(results.len(), 1, "query: {query:?}");
            assert_eq!(results[0].words_together, None, "query: {query:?}");
        }
    }

    #[test]
    fn a_block_with_both_kinds_of_match_shows_once_under_words_together() {
        let conn = setup_db();
        screen_at(&conn, T0, "plan", "deploy failed");
        let together = screen_at(&conn, T0 + MINUTE, "plan", "deploy failed");
        screen_at(&conn, T0 + 2 * MINUTE, "plan", "failed to deploy");
        let results = search(&conn, "deploy failed", &SearchFilter::All, 10, 0).unwrap();
        assert_eq!(sectioned(&results), [(("screen", together), Some(true))]);
    }

    #[test]
    fn blocks_already_listed_do_not_use_up_the_limit() {
        let conn = setup_db();
        let old = screen_at(&conn, T0 - 60 * MINUTE, "old", "failed to deploy");
        let mut expected = Vec::new();
        for i in 0..30 {
            let title = format!("window {i}");
            let id = screen_at(&conn, T0 + 2 * i, &title, "deploy failed");
            screen_at(&conn, T0 + 2 * i + 1, &title, "failed to deploy");
            expected.insert(0, (("screen", id), Some(true)));
        }
        expected.push((("screen", old), Some(false)));
        let results = search(&conn, "deploy failed", &SearchFilter::All, 31, 0).unwrap();
        assert_eq!(sectioned(&results), expected);
    }

    #[test]
    fn only_the_last_word_can_be_partial_in_words_together() {
        let conn = setup_db();
        let full = screen_at(&conn, T0, "one", "the deploy failed");
        let short = screen_at(&conn, T0 - MINUTE, "two", "the dep failed");
        let find = |query| search(&conn, query, &SearchFilter::All, 10, 0).unwrap();
        assert_eq!(
            sectioned(&find("deploy fai")),
            [(("screen", full), Some(true))]
        );
        assert_eq!(
            sectioned(&find("dep failed")),
            [
                (("screen", short), Some(true)),
                (("screen", full), Some(false)),
            ]
        );
    }

    #[test]
    fn words_split_between_title_and_text_are_apart() {
        let conn = setup_db();
        let split = screen_at(&conn, T0, "failed", "deploy");
        let together = screen_at(&conn, T0 - MINUTE, "two", "deploy failed");
        let results = search(&conn, "deploy failed", &SearchFilter::All, 10, 0).unwrap();
        assert_eq!(
            sectioned(&results),
            [
                (("screen", together), Some(true)),
                (("screen", split), Some(false)),
            ]
        );
    }

    #[test]
    fn pages_cross_the_section_boundary() {
        let conn = setup_db();
        for i in 0..3 {
            screen_at(&conn, T0 + i * MINUTE, &format!("a {i}"), "deploy failed");
            screen_at(
                &conn,
                T0 + i * MINUTE,
                &format!("b {i}"),
                "failed to deploy",
            );
        }
        let full = search(&conn, "deploy failed", &SearchFilter::All, 10, 0).unwrap();
        let sections: Vec<_> = full.iter().map(|r| r.words_together).collect();
        assert_eq!(sections, [[Some(true); 3], [Some(false); 3]].concat());
        let mut joined = Vec::new();
        for offset in [0, 2, 4, 6] {
            let page = search(&conn, "deploy failed", &SearchFilter::All, 2, offset).unwrap();
            joined.extend(sectioned(&page));
        }
        assert_eq!(joined, sectioned(&full));
    }

    #[test]
    fn every_page_size_joins_into_the_same_sections() {
        let conn = setup_db();
        for i in 0..3 {
            let time = T0 + i * MINUTE;
            let window = format!("window {i}");
            screen_at(&conn, time, &window, "deploy failed");
            audio_at(&conn, time + 1, "deploy failed");
            screen_at(&conn, time + 2, &format!("other {i}"), "failed to deploy");
            audio_at(&conn, time + 3, "failed to deploy");
            // Its block is already under "words together".
            screen_at(&conn, time + 4, &window, "failed to deploy");
        }
        let full = search(&conn, "deploy failed", &SearchFilter::All, 100, 0).unwrap();
        let sections: Vec<_> = full.iter().map(|r| r.words_together).collect();
        assert_eq!(sections, [[Some(true); 6], [Some(false); 6]].concat());
        for limit in 1..=13 {
            let mut joined = Vec::new();
            for offset in (0..13).step_by(limit) {
                let page =
                    search(&conn, "deploy failed", &SearchFilter::All, limit, offset).unwrap();
                joined.extend(sectioned(&page));
            }
            assert_eq!(joined, sectioned(&full), "limit {limit}");
        }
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
    fn a_word_becomes_a_quoted_prefix_term() {
        assert_eq!(
            all_words(&sanitize_fts5_query("foo bar")),
            "\"foo\"* \"bar\"*"
        );
        // FTS5-significant punctuation stays inside the quoted literal.
        assert_eq!(all_words(&sanitize_fts5_query("foo(bar)")), "\"foo(bar)\"*");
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
            let query = all_words(&sanitize_fts5_query(input));
            assert_eq!(query, expected, "input: {input:?}");
        }
    }

    #[test]
    fn search_phrase_matches_adjacent_words_in_order() {
        let conn = setup_db();
        insert_test_screenshot(&conn); // "deployment pipeline kubernetes cluster"
        insert_test_audio(&conn); // "discussing the kubernetes deployment strategy"
        let sources = |q| kinds(&search(&conn, q, &SearchFilter::All, 10, 0).unwrap());

        // Unquoted, both records hold both words. Audio has them side by side.
        assert_eq!(sources("kubernetes deployment"), ["audio", "screen"]);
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
            // `search` runs "words apart" only after a "words together" match,
            // so run both section queries here for every input.
            let terms = sanitize_fts5_query(query);
            let Some(together) = words_together(&terms) else {
                continue;
            };
            let apart = words_apart(&all_words(&terms), &together);
            let tx = conn.unchecked_transaction().unwrap();
            for section in [&together, &apart] {
                let result = find_hits(&tx, section, &SearchFilter::All, 10, &mut HashSet::new());
                assert!(result.is_ok(), "{query:?} as {section}: {:?}", result.err());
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

    const HELD_CASES: &str = include_str!("../tests/held_terms.tsv");

    /// Decodes the table's `\u{...}` escapes.
    fn unescape(text: &str) -> String {
        let mut out = String::new();
        let mut rest = text;
        while let Some(at) = rest.find("\\u{") {
            out.push_str(&rest[..at]);
            let tail = &rest[at + 3..];
            let end = tail.find('}').unwrap();
            let code = u32::from_str_radix(&tail[..end], 16).unwrap();
            out.push(char::from_u32(code).unwrap());
            rest = &tail[end + 1..];
        }
        out.push_str(rest);
        out
    }

    /// The table's rows: the result and the typed text.
    fn held_cases() -> Vec<(String, String)> {
        HELD_CASES
            .lines()
            .filter(|line| !line.is_empty() && !line.starts_with('#'))
            .map(|line| {
                let fields: Vec<&str> = line.split('\t').collect();
                assert_eq!(fields.len(), 3, "{line:?}");
                (fields[0].to_string(), unescape(fields[1]))
            })
            .collect()
    }

    #[test]
    fn the_shared_cases_hold_the_right_term() {
        let cases = held_cases();
        assert_eq!(cases.len(), 27);
        assert!(
            cases.iter().any(|(_, typed)| typed == "e\u{301}"),
            "the decomposed é must stay two scalars"
        );
        assert!(
            cases.iter().any(|(_, typed)| typed == "plan b "),
            "the trailing space must stay"
        );
        for (result, typed) in &cases {
            let expected = match result.as_str() {
                "none" => Held::No,
                "lone" => Held::Lone,
                "after" => Held::After,
                other => panic!("unknown result {other:?}"),
            };
            assert_eq!(
                held(&sanitize_fts5_query(typed)),
                expected,
                "typed: {typed:?}"
            );
        }
    }

    /// Counts the statements that run on `conn` from now on.
    fn statements(conn: &mut Connection) -> Arc<AtomicUsize> {
        let count = Arc::new(AtomicUsize::new(0));
        let seen = Arc::clone(&count);
        let hook = move |_: TraceEvent<'_>| {
            seen.fetch_add(1, Ordering::SeqCst);
        };
        conn.trace_v2(TraceEventCodes::SQLITE_TRACE_STMT, Some(hook))
            .unwrap();
        count
    }

    #[test]
    fn a_held_letter_alone_runs_no_query() {
        let mut conn = setup_db();
        screen_at(&conn, T0, "w1", "c code cat 7 77");
        let ran = statements(&mut conn);
        for query in ["c", "C", "7", "(c", "\"c", "- c", "& 7"] {
            let results = search(&conn, query, &SearchFilter::All, 10, 0).unwrap();
            assert!(results.is_empty(), "{query}");
        }
        assert_eq!(ran.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn a_held_letter_after_words_searches_the_words() {
        let conn = setup_db();
        screen_at(&conn, T0, "w1", "code review");
        screen_at(&conn, T0 + 20 * MINUTE, "w2", "code only");
        audio_at(&conn, T0 + 30 * MINUTE, "code talk");
        screen_at(&conn, T0 + 40 * MINUTE, "w3", "kubernetes");
        let held = search(&conn, "code t", &SearchFilter::All, 10, 0).unwrap();
        let words = search(&conn, "code", &SearchFilter::All, 10, 0).unwrap();
        assert_eq!(sectioned(&held), sectioned(&words));
        assert_eq!(held.len(), 3);
    }

    #[test]
    fn a_quoted_letter_searches_exactly() {
        let conn = setup_db();
        let exact = screen_at(&conn, T0, "w1", "the c language");
        screen_at(&conn, T0 + 20 * MINUTE, "w2", "code only");
        let results = search(&conn, "\"c\"", &SearchFilter::All, 10, 0).unwrap();
        assert_eq!(hit_keys(&results), [("screen", exact)]);
    }

    #[test]
    fn all_words_leaves_out_terms_that_change_no_rows() {
        for (query, expected) in [
            ("code code", r#""code"*"#),
            ("a apple", r#""apple"*"#),
            ("apple a", r#""apple"*"#),
            ("C code", r#""C"* "code"*"#),
            (r#""a" about"#, r#""a" "about"*"#),
            (r#"a "a""#, r#""a""#),
            (r#""a" "a""#, r#""a""#),
            ("a-b a-bc-d", r#""a-bc-d"*"#),
            ("- -foo", r#""-foo"*"#),
            ("deploy - failed", r#""deploy"* "-"* "failed"*"#),
        ] {
            assert_eq!(all_words(&sanitize_fts5_query(query)), expected, "{query}");
        }
    }

    fn all_words_unreduced(terms: &[Term]) -> String {
        terms.iter().map(Term::quoted).collect::<Vec<_>>().join(" ")
    }

    /// A page as `search()` builds it, without the hold, with `join_all` as the
    /// "all words" serializer.
    fn page_with(
        conn: &Connection,
        terms: &[Term],
        filter: &SearchFilter,
        (limit, offset): (usize, usize),
        join_all: fn(&[Term]) -> String,
    ) -> Vec<((&'static str, i64), Option<bool>)> {
        let tx = conn.unchecked_transaction().unwrap();
        let sections = find_page(&tx, terms, filter, limit, offset, join_all).unwrap();
        sectioned(&load_page(&tx, &sections).unwrap())
    }

    struct Rng(u64);

    impl Rng {
        fn below(&mut self, n: usize) -> usize {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            (self.0 % n as u64) as usize
        }

        fn pick<'a>(&mut self, words: &[&'a str]) -> &'a str {
            words[self.below(words.len())]
        }

        fn text(&mut self, words: &[&str], most: usize) -> String {
            let n = 1 + self.below(most);
            (0..n)
                .map(|_| self.pick(words))
                .collect::<Vec<_>>()
                .join(" ")
        }
    }

    #[test]
    fn dropped_terms_change_no_rows_order_or_section() {
        let words = [
            "a",
            "ab",
            "abc",
            "Ab",
            "ABC",
            "about",
            "apple",
            "code",
            "Code",
            "co",
            "c",
            "C",
            "e",
            "école",
            "e\u{301}cole",
            "ecole",
            "a-b",
            "a-bc",
            "bc",
            "b",
            "-",
            "-foo",
            "foo",
            "Ⓐ",
            "Ⓐfoo",
            "7",
            "77",
            "中",
            "中文",
        ];
        let conn = setup_db();
        let mut rng = Rng(41);
        for i in 0..240_i64 {
            // Three screenshots share each timestamp. A block holds two or three timestamps.
            let time = T0 + (i / 3) * 4 * MINUTE;
            let meta = ScreenshotMetadata {
                timestamp: time,
                display_id: "display1".into(),
                app_name: Some(["Notes", "Code", "a-b"][rng.below(3)].into()),
                app_bundle_id: None,
                window_title: Some(rng.text(&words[..6], 2)),
                image_path: "/data/screenshots/shot.heif".into(),
                ocr_text: Some(rng.text(&words, 6)),
                phash: None,
                resolution: None,
                media_offset_ms: None,
                ocr_still_path: None,
                ocr_skipped: false,
            };
            screenshots::insert(&conn, &meta).unwrap();
            if i % 2 == 0 {
                audio_at(&conn, time, &rng.text(&words, 6));
            }
        }
        let filters = [
            SearchFilter::All,
            SearchFilter::ScreenOnly,
            SearchFilter::AudioOnly,
        ];
        let (mut compared, mut differed, mut rows, mut crossed) = (0, 0, 0, 0);
        let mut reduced_with_rows = 0;
        for _ in 0..1_500 {
            let mut parts: Vec<String> = Vec::new();
            for _ in 0..1 + rng.below(5) {
                let part = if !parts.is_empty() && rng.below(4) == 0 {
                    parts[rng.below(parts.len())].clone()
                } else {
                    let word = rng.pick(&words);
                    match rng.below(5) {
                        0 => format!("\"{word}\""),
                        1 => format!("\"{word} {}\"", rng.pick(&words)),
                        _ => word.to_string(),
                    }
                };
                parts.push(part);
            }
            if rng.below(6) == 0 {
                parts.push(format!("\"{}", rng.pick(&words)));
            }
            let query = parts.join(" ");
            if !query.chars().any(char::is_alphanumeric) {
                continue;
            }
            let terms = sanitize_fts5_query(&query);
            let reduced = all_words(&terms) != all_words_unreduced(&terms);
            if reduced {
                differed += 1;
            }
            let filter = &filters[rng.below(3)];
            let page = (1 + rng.below(8), rng.below(12));
            let want = page_with(&conn, &terms, filter, page, all_words_unreduced);
            let got = page_with(&conn, &terms, filter, page, all_words);
            assert_eq!(got, want, "{query:?} page {page:?}");
            // The public path, with the hold, against the same hold and no drop.
            let mut kept = sanitize_fts5_query(&query);
            if held(&kept) != Held::No {
                kept.pop();
            }
            let reference = if kept.iter().any(Term::counts) {
                page_with(&conn, &kept, filter, page, all_words_unreduced)
            } else {
                Vec::new()
            };
            let searched = search(&conn, &query, filter, page.0, page.1).unwrap();
            assert_eq!(
                sectioned(&searched),
                reference,
                "search() for {query:?} page {page:?}"
            );
            compared += 1;
            rows += want.len();
            if reduced && !want.is_empty() {
                reduced_with_rows += 1;
            }
            if want.iter().any(|(_, s)| *s == Some(true))
                && want.iter().any(|(_, s)| *s == Some(false))
            {
                crossed += 1;
            }
        }
        assert!(compared > 1_000, "{compared}");
        assert!(differed > 200, "{differed}");
        assert!(reduced_with_rows > 150, "{reduced_with_rows}");
        assert!(rows > 500, "{rows}");
        assert!(
            crossed > 0,
            "no page crossed from one section into the next"
        );
    }

    #[test]
    fn the_plans_of_a_search_of_all_time() {
        let mut conn = setup_db();
        screen_at(&conn, T0, "w", "kubernetes cluster");
        audio_at(&conn, T0, "kubernetes cluster");
        let seen = schema::trace(&mut conn);
        search(&conn, "kubernetes cluster", &SearchFilter::All, 10, 0).unwrap();
        let ran = seen.lock().unwrap().clone();
        let plans = schema::plans(&conn, &ran);
        assert_eq!(
            plans,
            [
                "SCAN screenshots_fts VIRTUAL TABLE INDEX 192:M3",
                "SEARCH s USING INTEGER PRIMARY KEY (rowid=?)",
                "SCAN audio_fts VIRTUAL TABLE INDEX 0:M1",
                "SEARCH a USING INTEGER PRIMARY KEY (rowid=?)",
                "USE TEMP B-TREE FOR ORDER BY",
                "SCAN screenshots_fts VIRTUAL TABLE INDEX 192:M3",
                "SEARCH s USING INTEGER PRIMARY KEY (rowid=?)",
                "SCAN audio_fts VIRTUAL TABLE INDEX 0:M1",
                "SEARCH a USING INTEGER PRIMARY KEY (rowid=?)",
                "USE TEMP B-TREE FOR ORDER BY",
                "SCAN screenshots_fts VIRTUAL TABLE INDEX 0:M3><",
                "SEARCH s USING INTEGER PRIMARY KEY (rowid=?)",
                "SCAN audio_fts VIRTUAL TABLE INDEX 0:M1><",
                "SEARCH a USING INTEGER PRIMARY KEY (rowid=?)",
            ]
        );
    }

    #[test]
    fn snippets_look_for_different_terms() {
        for (query, kept) in [
            ("0 0 0", "\"0\"*"),
            ("al alpha ALP beta", "\"alpha\"* \"beta\"*"),
            ("-- red kettle", "\"kettle\"* \"red\"* \"--\"*"),
            ("a b c d e alpha", "\"alpha\"* \"b\"* \"c\"* \"d\"* \"e\"*"),
        ] {
            let terms = snippet_terms(&sanitize_fts5_query(query));
            assert_eq!(all_words(&terms), kept, "{query}");
        }
    }

    #[test]
    fn a_range_search_gives_every_row_that_matches() {
        let mut state = 7_u64;
        let mut below = move |n: usize| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            (state % n as u64) as usize
        };
        let words = [
            "a", "al", "alp", "b", "be", "A", "é", "a.b", "al-be", "be—a", "一", "al.—", "Ⓐ", "Ⓑ",
        ];
        let conn = setup_db();
        for i in 0..200 {
            let text: Vec<_> = (0..1 + below(8)).map(|_| words[below(14)]).collect();
            screen_at(&conn, T0 + i, &format!("w{i}"), &text.join(" "));
        }
        let mut stmt = conn
            .prepare(
                "SELECT rowid FROM screenshots_fts WHERE screenshots_fts MATCH ?1
                 ORDER BY rowid DESC",
            )
            .unwrap();
        let mut found = 0;
        for _ in 0..1_000 {
            let mut query = "Ⓐ Ⓑ Ⓒ Ⓓ Ⓔ ".repeat(below(2));
            for _ in 0..1 + below(7) {
                let quote = ["", "\""][below(2)];
                query.push_str(&format!("{quote}{}{quote} ", words[below(14)]));
            }
            let all = all_words_unreduced(&sanitize_fts5_query(&query));
            let want: Vec<i64> = stmt
                .query_map([all], |row| row.get(0))
                .unwrap()
                .map(|row| row.unwrap())
                .collect();
            let range = (T0, T0 + MINUTE);
            let given = search_range(&conn, &query, &SearchFilter::All, range, 500, 0).unwrap();
            let given: Vec<i64> = given
                .iter()
                .map(|result| match &result.source {
                    SearchSource::Screen(s) => s.id,
                    SearchSource::Audio(a) => panic!("sound {}", a.id),
                })
                .collect();
            assert_eq!(given, want, "{query}");
            found += want.len();
        }
        assert!(found > 1_000, "{found}");
    }

    #[test]
    fn a_range_search_keeps_a_one_letter_last_word() {
        let conn = setup_db();
        let both = screen_at(&conn, T0, "w1", "harbor cabin");
        screen_at(&conn, T0 + 1, "w2", "harbor only");
        let range = (T0, T0 + MINUTE);
        let found = search_range(&conn, "harbor c", &SearchFilter::All, range, 10, 0).unwrap();
        assert_eq!(hit_keys(&found), [("screen", both)]);
    }

    #[test]
    fn a_row_with_no_app_fields_matches_no_app_search() {
        let conn = setup_db();
        let insert = |timestamp, app: Option<&str>, title: Option<&str>| {
            let meta = ScreenshotMetadata {
                timestamp,
                display_id: "1".into(),
                app_name: app.map(Into::into),
                app_bundle_id: app.map(|_| "com.example.zephyrly".into()),
                window_title: title.map(Into::into),
                image_path: "/data/screenshots/shot.heif".into(),
                ocr_text: Some("kettle".into()),
                phash: None,
                resolution: None,
                media_offset_ms: None,
                ocr_still_path: None,
                ocr_skipped: false,
            };
            screenshots::insert(&conn, &meta).unwrap()
        };
        let named = insert(T0, Some("Zephyrly"), Some("draft"));
        insert(T0 + 10 * MINUTE, None, None);
        let results = search(&conn, "Zephyrly", &SearchFilter::All, 10, 0).unwrap();
        assert_eq!(hit_keys(&results), [("screen", named)]);
        let results = search(&conn, "draft", &SearchFilter::All, 10, 0).unwrap();
        assert_eq!(hit_keys(&results), [("screen", named)]);
    }
}
