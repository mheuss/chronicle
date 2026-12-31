//! Reads for assistants, on a read-only connection of their own.

use std::collections::HashSet;
use std::ops::Range;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use rusqlite::{Connection, ErrorCode, OpenFlags, params};

use crate::error::StorageError;
use crate::models::{SearchFilter, SearchResult, SearchSource};
use crate::read_text::{self, Around};
use crate::screen_rows::Now;
use crate::screenshots::MAX_OCR_ATTEMPTS;
use crate::search;

/// How long one read may take.
const READ_LIMIT: Duration = Duration::from_secs(5);
/// After this long, a text read takes no more moments.
const WALK_LIMIT: Duration = Duration::from_secs(4);
/// How many SQLite steps pass between two looks at the clock. Loading one row
/// takes more steps than this, and its snippet can be slow.
const STEPS_PER_CHECK: i32 = 10;
/// Times a request may name: from 1970 to the year 9999.
const CLOCK_MS: Range<i64> = 0..253_402_300_800_000;
/// Longest range of a text read.
const MAX_TEXT_RANGE_MS: i64 = 4 * 60 * 60 * 1000;
const MAX_RESULTS: u32 = 50;
const MAX_SNIPPET_CHARS: usize = 500;
/// Longest app name and window title.
const MAX_NAME_CHARS: usize = 200;

#[derive(Debug, thiserror::Error)]
pub enum AssistError {
    /// The request breaks a rule. The text says which one.
    #[error("bad request: {0}")]
    BadRequest(&'static str),
    #[error("the read took too long; narrow the request")]
    TooSlow,
    /// Not even the first match of the page fits, or the first moment with text,
    /// even when cut.
    #[error("the budget is too small")]
    BudgetTooSmall,
    #[error(transparent)]
    Storage(StorageError),
}

impl From<StorageError> for AssistError {
    fn from(e: StorageError) -> Self {
        match e {
            StorageError::Database(e)
                if e.sqlite_error_code() == Some(ErrorCode::OperationInterrupted) =>
            {
                Self::TooSlow
            }
            e => Self::Storage(e),
        }
    }
}

impl From<rusqlite::Error> for AssistError {
    fn from(e: rusqlite::Error) -> Self {
        StorageError::from(e).into()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AssistSource {
    Screen,
    Mic,
    System,
}

impl AssistSource {
    /// From the `source` column, which holds only `mic` or `system`.
    pub(crate) fn of_sound(source: &str) -> Self {
        if source == "mic" {
            Self::Mic
        } else {
            Self::System
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AssistItem {
    pub source: AssistSource,
    /// Clock milliseconds. A sound's time is its start.
    pub at_ms: i64,
    /// When a picture that stood on screen at `at_ms` was captured. `None`
    /// when that is `at_ms` itself, and for sound.
    pub captured_ms: Option<i64>,
    pub text: String,
    pub app: Option<String>,
    pub window_title: Option<String>,
    /// Whether the end of `text` was cut off to fit the budget.
    pub text_cut: bool,
}

fn first_chars(mut text: String, count: usize) -> String {
    if let Some((end, _)) = text.char_indices().nth(count) {
        text.truncate(end);
    }
    text
}

impl AssistItem {
    pub(crate) fn sound(source: AssistSource, at_ms: i64, text: String) -> Self {
        Self {
            source,
            at_ms,
            captured_ms: None,
            text,
            app: None,
            window_title: None,
            text_cut: false,
        }
    }

    /// A screen item without its text.
    pub(crate) fn screen(
        at_ms: i64,
        captured: i64,
        app: Option<String>,
        title: Option<String>,
    ) -> Self {
        Self {
            source: AssistSource::Screen,
            at_ms,
            captured_ms: Some(captured).filter(|&c| c != at_ms),
            text: String::new(),
            app: app.map(|a| first_chars(a, MAX_NAME_CHARS)),
            window_title: title.map(|t| first_chars(t, MAX_NAME_CHARS)),
            text_cut: false,
        }
    }

    fn found(result: SearchResult) -> Self {
        let mut item = match result.source {
            SearchSource::Screen(s) => {
                Self::screen(s.timestamp, s.timestamp, s.app_name, s.window_title)
            }
            SearchSource::Audio(a) => Self::sound(
                AssistSource::of_sound(&a.source),
                a.start_timestamp,
                String::new(),
            ),
        };
        item.text = first_chars(result.snippet, MAX_SNIPPET_CHARS);
        item
    }
}

/// What a reply left out.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Rest {
    /// The offset to ask for next, when more matches exist.
    Search { next_offset: Option<u32> },
    /// Whether moments of the range before and after `covered` were not read.
    Text { before: bool, after: bool },
}

/// Rows that still wait for their text.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct NotReady {
    pub pictures: u32,
    pub sound: u32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AssistOutput {
    pub items: Vec<AssistItem>,
    /// The stretch that was read, without its end. Near the present, sound that
    /// is still being recorded is missing.
    pub covered: (i64, i64),
    pub sources: SearchFilter,
    pub rest: Rest,
    pub not_ready: NotReady,
}

impl AssistOutput {
    fn empty(covered: (i64, i64), sources: SearchFilter, rest: Rest) -> Self {
        Self {
            items: Vec::new(),
            covered,
            sources,
            rest,
            not_ready: NotReady::default(),
        }
    }
}

/// A search for matches in `[from_ms, to_ms)`.
#[derive(Debug, Clone, Copy)]
pub struct AssistSearch<'a> {
    pub query: &'a str,
    pub from_ms: i64,
    pub to_ms: i64,
    pub filter: SearchFilter,
    pub limit: u32,
    pub offset: u32,
}

/// A read of the text in `[from_ms, to_ms)`, nearest to `at_ms` first.
#[derive(Debug, Clone, Copy)]
pub struct AssistText {
    pub from_ms: i64,
    pub to_ms: i64,
    pub at_ms: i64,
    pub filter: SearchFilter,
}

/// What the caller allows and knows.
#[derive(Clone, Copy)]
pub struct AssistScope<'a> {
    /// A read skips everything captured before this time.
    pub earliest_ms: Option<i64>,
    /// The most that `item_size` of all items may add up to.
    pub budget: usize,
    pub item_size: &'a dyn Fn(&AssistItem) -> usize,
    /// Attempts after which a sound segment without text is given up.
    pub max_transcribe_attempts: u32,
    /// The time between two pictures at present.
    pub capture_interval_ms: i64,
}

/// The scope of a read that is running.
pub(crate) struct Limits<'a> {
    pub budget: usize,
    pub item_size: &'a dyn Fn(&AssistItem) -> usize,
    max_transcribe_attempts: u32,
    deadline: Instant,
    walk_deadline: Instant,
}

impl Limits<'_> {
    pub(crate) fn check_time(&self) -> Result<(), AssistError> {
        if Instant::now() >= self.deadline {
            return Err(AssistError::TooSlow);
        }
        Ok(())
    }

    /// Whether a text read that has taken a moment stops here.
    pub(crate) fn walk_is_over(&self) -> bool {
        Instant::now() >= self.walk_deadline
    }
}

/// How many rows captured in `range` still wait for text.
pub(crate) fn not_ready(
    conn: &Connection,
    range: (i64, i64),
    filter: &SearchFilter,
    limits: &Limits<'_>,
) -> Result<NotReady, AssistError> {
    let count = |sql: &str, attempts: u32| {
        conn.query_row(sql, params![range.0, range.1, attempts], |r| r.get(0))
    };
    let mut out = NotReady::default();
    if *filter != SearchFilter::AudioOnly {
        // SQLite would choose the index on the time, and then read every picture
        // of the range.
        out.pictures = count(
            "SELECT COUNT(*) FROM screenshots INDEXED BY idx_screenshots_ocr_pending
             WHERE timestamp >= ?1 AND timestamp < ?2 AND ocr_completed_at IS NULL
               AND ocr_text IS NULL AND ocr_attempts < ?3",
            MAX_OCR_ATTEMPTS,
        )?;
    }
    if *filter != SearchFilter::ScreenOnly {
        out.sound = count(
            "SELECT COUNT(*) FROM audio_segments
             WHERE start_timestamp >= ?1 AND start_timestamp < ?2 AND whisper_model IS NULL
               AND transcript IS NULL AND transcribe_attempts < ?3",
            limits.max_transcribe_attempts,
        )?;
    }
    Ok(out)
}

fn check_range(from: i64, to: i64) -> Result<(), AssistError> {
    if !CLOCK_MS.contains(&from) || !CLOCK_MS.contains(&to) {
        return Err(AssistError::BadRequest("a time is out of range"));
    }
    if from >= to {
        return Err(AssistError::BadRequest(
            "the range has to end after it starts",
        ));
    }
    Ok(())
}

/// The part of `[from, to)` that may be read at `now`. It is empty when all of
/// the range is before `earliest` or after the present.
fn allowed(from: i64, to: i64, earliest: Option<i64>, now: i64) -> (i64, i64) {
    let from = from.max(earliest.unwrap_or(from));
    (from, to.min(now.saturating_add(1)).max(from))
}

/// Runs one read at a time. The calls block.
pub struct AssistReader {
    db: PathBuf,
    /// `None` until the first read, and after a failed open.
    conn: Mutex<Option<Connection>>,
    open_spans: Arc<Mutex<HashSet<i64>>>,
    limit: Duration,
    walk_limit: Duration,
}

impl AssistReader {
    pub(crate) fn new(db: PathBuf, open_spans: Arc<Mutex<HashSet<i64>>>) -> Self {
        Self {
            db,
            conn: Mutex::new(None),
            open_spans,
            limit: READ_LIMIT,
            walk_limit: WALK_LIMIT,
        }
    }

    /// A search at `now`, in clock milliseconds. The caller passes the present it
    /// uses for the rest of the read too.
    pub fn search_at(
        &self,
        request: &AssistSearch<'_>,
        scope: &AssistScope<'_>,
        now: i64,
    ) -> Result<AssistOutput, AssistError> {
        check_range(request.from_ms, request.to_ms)?;
        if request.limit == 0 {
            return Err(AssistError::BadRequest("the limit is 0"));
        }
        if !request.query.chars().any(char::is_alphanumeric) {
            return Err(AssistError::BadRequest("the query has no letter or digit"));
        }
        let covered = allowed(request.from_ms, request.to_ms, scope.earliest_ms, now);
        if covered.0 == covered.1 {
            let rest = Rest::Search { next_offset: None };
            return Ok(AssistOutput::empty(covered, request.filter, rest));
        }
        let limit = request.limit.min(MAX_RESULTS) as usize;
        self.run(scope, |conn, limits| {
            // One more than asked for, to know whether there are more.
            let found = search::search_range(
                conn,
                request.query,
                &request.filter,
                covered,
                limit + 1,
                request.offset as usize,
            )?;
            let all = found.len();
            let mut left = limits.budget;
            let mut items = Vec::new();
            for result in found.into_iter().take(limit) {
                let item = AssistItem::found(result);
                let size = (limits.item_size)(&item);
                if size > left {
                    break;
                }
                left -= size;
                items.push(item);
            }
            if items.is_empty() && all > 0 {
                return Err(AssistError::BudgetTooSmall);
            }
            let given = items.len();
            Ok(AssistOutput {
                covered,
                sources: request.filter,
                rest: Rest::Search {
                    next_offset: (given < all).then(|| request.offset.saturating_add(given as u32)),
                },
                not_ready: not_ready(conn, covered, &request.filter, limits)?,
                items,
            })
        })
    }

    /// A text read at `now`, in clock milliseconds. The caller passes the present it
    /// uses for the rest of the read too.
    pub fn read_text_at(
        &self,
        request: &AssistText,
        scope: &AssistScope<'_>,
        now: i64,
    ) -> Result<AssistOutput, AssistError> {
        check_range(request.from_ms, request.to_ms)?;
        if request.to_ms - request.from_ms > MAX_TEXT_RANGE_MS {
            return Err(AssistError::BadRequest("the range is over 4 hours"));
        }
        if request.at_ms < request.from_ms || request.at_ms > request.to_ms {
            return Err(AssistError::BadRequest("the time is outside the range"));
        }
        let (from, to) = allowed(request.from_ms, request.to_ms, scope.earliest_ms, now);
        if from == to {
            let rest = Rest::Text {
                before: false,
                after: false,
            };
            return Ok(AssistOutput::empty((from, to), request.filter, rest));
        }
        let around = Around {
            from,
            to,
            at: request.at_ms.clamp(from, to - 1),
            filter: request.filter,
            earliest: scope.earliest_ms.unwrap_or(i64::MIN),
        };
        // The lock is free again after this line. Capture needs it.
        let open = self
            .open_spans
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        let present = Now {
            // An open span lasts to the end of this millisecond.
            at: now.saturating_add(1),
            capture_interval_ms: scope.capture_interval_ms,
            open: &open,
        };
        self.run(scope, |conn, limits| {
            read_text::read(conn, &around, &present, limits)
        })
    }

    /// Run `read` in one transaction, and stop it when the time is up.
    fn run<T>(
        &self,
        scope: &AssistScope<'_>,
        read: impl FnOnce(&Connection, &Limits<'_>) -> Result<T, AssistError>,
    ) -> Result<T, AssistError> {
        let mut held = self.conn.lock().unwrap_or_else(PoisonError::into_inner);
        // A rollback that failed leaves the connection inside a transaction, and
        // it would refuse every later read.
        if held.as_ref().is_some_and(|conn| !conn.is_autocommit()) {
            *held = None;
        }
        let conn = match &mut *held {
            Some(conn) => conn,
            none => none.insert(open(&self.db)?),
        };
        let started = Instant::now();
        let deadline = started + self.limit;
        conn.progress_handler(STEPS_PER_CHECK, Some(move || Instant::now() >= deadline))?;
        let limits = Limits {
            budget: scope.budget,
            item_size: scope.item_size,
            max_transcribe_attempts: scope.max_transcribe_attempts,
            deadline,
            walk_deadline: started + self.walk_limit,
        };
        let snapshot = conn.unchecked_transaction()?;
        let result = read(&snapshot, &limits)?;
        limits.check_time()?;
        Ok(result)
    }
}

fn open(db: &std::path::Path) -> rusqlite::Result<Connection> {
    let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    let conn = Connection::open_with_flags(db, flags)?;
    // SQLite doesn't look at the clock while it waits for a lock.
    conn.pragma_update(None, "busy_timeout", 1_000)?;
    Ok(conn)
}

/// A made-up store and a reader for it.
#[cfg(test)]
pub(crate) mod testing {
    use super::*;
    use rusqlite::params;

    use crate::capture_spans::{SpanWrite, write};
    use crate::schema;

    /// The start of a 10-minute clock block.
    pub const T0: i64 = 1_700_000_400_000;
    pub const SECOND: i64 = 1_000;
    pub const MINUTE: i64 = 60_000;
    /// The present in the tests that pass one and don't name another.
    pub const NOW: i64 = T0 + 40 * 24 * 60 * MINUTE;

    pub struct Store {
        pub dir: tempfile::TempDir,
        pub db: Connection,
        pub reader: AssistReader,
    }

    pub fn text_size(item: &AssistItem) -> usize {
        item.text.len() + 1
    }

    pub fn scope(budget: usize) -> AssistScope<'static> {
        AssistScope {
            earliest_ms: None,
            budget,
            item_size: &text_size,
            max_transcribe_attempts: 3,
            capture_interval_ms: 2_000,
        }
    }

    impl Store {
        /// Display 1 was captured all the time.
        pub fn new() -> Self {
            let store = Self::without_spans();
            store.span("1", T0 - 24 * 60 * MINUTE, NOW);
            store
        }

        pub fn without_spans() -> Self {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("chronicle.db");
            let db = Connection::open(&path).unwrap();
            schema::setup_connection(&db).unwrap();
            schema::migrate(&db).unwrap();
            db.execute(
                "UPDATE config SET value = '0' WHERE key = 'spans_since'",
                [],
            )
            .unwrap();
            let reader = AssistReader::new(path, Arc::default());
            Self { dir, db, reader }
        }

        pub fn with_limit(mut self, limit: Duration) -> Self {
            self.reader.limit = limit;
            self
        }

        pub fn with_walk_limit(mut self, limit: Duration) -> Self {
            self.reader.walk_limit = limit;
            self
        }

        /// The query plans of the statements that `read` runs.
        pub fn plans_of(&self, read: impl Fn(&AssistReader)) -> Vec<String> {
            // Opens the connection.
            read(&self.reader);
            let seen = schema::trace(self.reader.conn.lock().unwrap().as_mut().unwrap());
            read(&self.reader);
            let ran = seen.lock().unwrap().clone();
            schema::plans(self.reader.conn.lock().unwrap().as_ref().unwrap(), &ran)
        }

        pub fn span(&self, display: &str, start: i64, end: i64) {
            let span = SpanWrite {
                id: None,
                display_id: display.into(),
                start,
                end,
                reason: None,
            };
            write(&self.db, &[span]).unwrap();
        }

        pub fn shot(&self, display: &str, at: i64, title: &str, text: Option<&str>) -> i64 {
            self.db
                .execute(
                    "INSERT INTO screenshots
                         (timestamp, display_id, app_name, window_title, image_path, ocr_text)
                     VALUES (?1, ?2, 'App', ?3, '/p', ?4)",
                    params![at, display, title, text],
                )
                .unwrap();
            self.db.last_insert_rowid()
        }

        pub fn sound(&self, source: &str, start: i64, text: Option<&str>) -> i64 {
            self.db
                .execute(
                    "INSERT INTO audio_segments (start_timestamp, end_timestamp, source,
                         audio_path, transcript, whisper_model)
                     VALUES (?1, ?1 + 30000, ?2, '/a', ?3, iif(?3 IS NULL, NULL, 'base'))",
                    params![start, source, text],
                )
                .unwrap();
            self.db.last_insert_rowid()
        }

        /// One row in each state from `T0`, 1 s apart, for screen and sound.
        /// Only the first of each still waits.
        pub fn one_row_in_each_state(&self) {
            for (i, set) in [
                "ocr_attempts = 2",
                "ocr_attempts = 3",
                "ocr_completed_at = 1",
                "ocr_text = 'words'",
                "ocr_text = 'words', ocr_completed_at = 1",
            ]
            .iter()
            .enumerate()
            {
                let id = self.shot("1", T0 + i as i64 * SECOND, "w", None);
                let sql = format!("UPDATE screenshots SET {set} WHERE id = {id}");
                self.db.execute(&sql, []).unwrap();
            }
            for (i, set) in [
                "transcribe_attempts = 2",
                "transcribe_attempts = 3",
                "whisper_model = 'base'",
                "whisper_model = 'base', transcript = 'words'",
            ]
            .iter()
            .enumerate()
            {
                let id = self.sound("mic", T0 + i as i64 * SECOND, None);
                let sql = format!("UPDATE audio_segments SET {set} WHERE id = {id}");
                self.db.execute(&sql, []).unwrap();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::testing::*;
    use super::*;
    use crate::models::StorageConfig;
    use crate::{audio, screenshots};

    fn find(query: &str, from_ms: i64, to_ms: i64) -> AssistSearch<'_> {
        AssistSearch {
            query,
            from_ms,
            to_ms,
            filter: SearchFilter::All,
            limit: 50,
            offset: 0,
        }
    }

    fn read(from_ms: i64, to_ms: i64, at_ms: i64) -> AssistText {
        AssistText {
            from_ms,
            to_ms,
            at_ms,
            filter: SearchFilter::All,
        }
    }

    const PLENTY: usize = 1_000_000;

    fn times(read: &AssistOutput) -> Vec<i64> {
        read.items.iter().map(|i| i.at_ms - T0).collect()
    }

    #[test]
    fn a_search_gives_only_matches_in_its_range() {
        let s = Store::new();
        let (from, to) = (T0 + MINUTE, T0 + 2 * MINUTE);
        for (i, at) in [from - 1, from, to - 1, to].into_iter().enumerate() {
            s.shot("1", at, &format!("w{i}"), Some("kettle"));
            s.sound("mic", at, Some("kettle"));
        }
        // Stored last, with a time from before the range and one inside it.
        s.shot("1", from - 5, "set back", Some("kettle"));
        s.shot("1", from + 5, "set back in", Some("kettle"));
        let found = s
            .reader
            .search_at(&find("kettle", from, to), &scope(PLENTY), NOW)
            .unwrap();
        assert!(found.items.iter().all(|i| (from..to).contains(&i.at_ms)));
        assert_eq!(found.items.len(), 5);
        assert_eq!(found.covered, (from, to));
    }

    #[test]
    fn a_search_lists_a_picture_before_a_sound_of_the_same_time() {
        let s = Store::new();
        s.sound("system", T0, Some("kettle"));
        s.shot("1", T0, "w", Some("kettle"));
        s.sound("mic", T0 + 1, Some("kettle"));
        let found = s
            .reader
            .search_at(&find("kettle", T0, T0 + MINUTE), &scope(PLENTY), NOW)
            .unwrap();
        let sources: Vec<_> = found.items.iter().map(|i| i.source).collect();
        use AssistSource::*;
        assert_eq!(sources, [Mic, Screen, System]);
    }

    #[test]
    fn a_search_gives_only_the_sources_it_asks_for() {
        use AssistSource::{Mic, Screen};
        let s = Store::new();
        s.shot("1", T0, "w", Some("kettle"));
        s.sound("mic", T0 + 1, Some("kettle"));
        for (filter, sources) in [
            (SearchFilter::All, vec![Mic, Screen]),
            (SearchFilter::ScreenOnly, vec![Screen]),
            (SearchFilter::AudioOnly, vec![Mic]),
        ] {
            let request = AssistSearch {
                filter,
                ..find("kettle", T0, T0 + MINUTE)
            };
            let found = s.reader.search_at(&request, &scope(PLENTY), NOW).unwrap();
            let given: Vec<_> = found.items.iter().map(|i| i.source).collect();
            assert_eq!((given, found.sources), (sources, filter));
        }
    }

    #[test]
    fn a_block_gives_its_newest_match_in_the_range() {
        let s = Store::new();
        for (minute, title) in [
            (2, "w"),
            (4, "w"),
            (5, "w"),
            (7, "w"),
            (1, "w"),
            (6, "other"),
        ] {
            s.shot("1", T0 + minute * MINUTE, title, Some("kettle"));
        }
        let range = (T0 + 3 * MINUTE, T0 + 7 * MINUTE);
        let found = s
            .reader
            .search_at(&find("kettle", range.0, range.1), &scope(PLENTY), NOW)
            .unwrap();
        assert_eq!(times(&found), [6 * MINUTE, 5 * MINUTE]);
    }

    #[test]
    fn a_search_reads_only_the_index_of_its_range() {
        let s = Store::new();
        s.shot("1", T0, "w", Some("kettle"));
        let plans = s.plans_of(|r| {
            r.search_at(&find("kettle", T0, T0 + MINUTE), &scope(PLENTY), NOW)
                .unwrap();
        });
        // "><" stands for the lowest and the highest row id.
        let limited = "SCAN screenshots_fts VIRTUAL TABLE INDEX 192:M3><";
        assert!(plans.iter().any(|p| p == limited), "{plans:#?}");
    }

    #[test]
    fn pages_of_any_size_join_into_the_full_list() {
        let s = Store::new();
        for i in 0..7 {
            s.shot("1", T0 + i * MINUTE, &format!("w{i}"), Some("kettle"));
            s.sound("mic", T0 + i * MINUTE + 1, Some("kettle"));
        }
        let range = (T0, T0 + 60 * MINUTE);
        let page = |limit, offset, budget| {
            let request = AssistSearch {
                limit,
                offset,
                ..find("kettle", range.0, range.1)
            };
            let read = s.reader.search_at(&request, &scope(budget), NOW).unwrap();
            let Rest::Search { next_offset } = read.rest else {
                panic!("{:?}", read.rest)
            };
            (times(&read), next_offset)
        };
        let (full, next) = page(50, 0, PLENTY);
        assert_eq!((full.len(), next), (14, None));
        // A budget of 21 holds three items of 7.
        assert_eq!(page(50, 0, 21).0.len(), 3);
        for (limit, budget) in (1..=15).map(|l| (l, PLENTY)).chain([(50, 21), (2, 21)]) {
            let mut joined = Vec::new();
            let mut offset = Some(0);
            while let Some(at) = offset {
                let (times, next) = page(limit, at, budget);
                joined.extend(times);
                assert_eq!(next.is_some(), joined.len() < full.len());
                assert!(next.is_none_or(|n| n as usize == joined.len()));
                offset = next;
            }
            assert_eq!(joined, full, "limit {limit}, budget {budget}");
        }
    }

    #[test]
    fn long_texts_and_pages_are_cut() {
        let s = Store::new();
        let word = "語".repeat(600);
        s.shot("1", T0, &"t".repeat(300), Some(&word));
        for i in 1..=80 {
            s.shot("1", T0 + i * SECOND, &format!("w{i}"), Some("kettle"));
        }
        let range = (T0, T0 + 60 * MINUTE);
        let found = s
            .reader
            .search_at(&find(&word, range.0, range.1), &scope(PLENTY), NOW)
            .unwrap();
        assert_eq!(found.items[0].text.chars().count(), 500);
        assert_eq!(found.items[0].window_title.as_ref().unwrap().len(), 200);
        let request = AssistSearch {
            limit: 80,
            ..find("kettle", range.0, range.1)
        };
        let found = s.reader.search_at(&request, &scope(PLENTY), NOW).unwrap();
        assert_eq!(found.items.len(), 50);
    }

    #[test]
    fn a_snippet_has_no_marks() {
        let s = Store::new();
        s.shot("1", T0, "w", Some("the kettle is on"));
        s.sound("mic", T0, Some("a kettle again"));
        let found = s
            .reader
            .search_at(&find("kettle", T0, T0 + 1), &scope(PLENTY), NOW)
            .unwrap();
        let texts: Vec<_> = found.items.iter().map(|i| i.text.as_str()).collect();
        assert_eq!(texts, ["the kettle is on", "a kettle again"]);
    }

    #[test]
    fn a_search_that_fits_no_match_says_so() {
        let s = Store::new();
        s.shot("1", T0, "w", Some("kettle"));
        let e = s
            .reader
            .search_at(&find("kettle", T0, T0 + 1), &scope(6), NOW)
            .unwrap_err();
        assert!(matches!(e, AssistError::BudgetTooSmall));
    }

    #[test]
    fn a_bad_request_is_refused() {
        let s = Store::new();
        let end = 253_402_300_800_000;
        let hour = 60 * MINUTE;
        let searches = [
            find("kettle", -1, T0),
            find("kettle", T0, end),
            find("kettle", T0, T0),
            find("--", T0, T0 + 1),
            AssistSearch {
                limit: 0,
                ..find("kettle", T0, T0 + 1)
            },
        ];
        for r in &searches {
            let e = s.reader.search_at(r, &scope(PLENTY), NOW).unwrap_err();
            assert!(matches!(e, AssistError::BadRequest(_)), "{r:?}: {e}");
        }
        let reads = [
            read(-1, T0, 0),
            read(T0, T0, T0),
            read(T0, T0 + 1, T0 - 1),
            read(T0, T0 + 1, T0 + 2),
            read(T0, T0 + 4 * hour + 1, T0),
        ];
        for r in &reads {
            let e = s.reader.read_text_at(r, &scope(PLENTY), NOW).unwrap_err();
            assert!(matches!(e, AssistError::BadRequest(_)), "{r:?}: {e}");
        }
        let longest = read(T0, T0 + 4 * hour, T0 + 4 * hour);
        assert!(s.reader.read_text_at(&longest, &scope(PLENTY), NOW).is_ok());
    }

    #[test]
    fn a_range_before_the_earliest_time_is_empty_and_no_error() {
        // Any read of the database would take too long.
        let s = Store::new().with_limit(Duration::ZERO);
        s.shot("1", T0, "w", Some("kettle"));
        s.sound("mic", T0 + 1, None);
        for earliest in [T0 + MINUTE, T0 + 5 * MINUTE] {
            let scope = AssistScope {
                earliest_ms: Some(earliest),
                ..scope(PLENTY)
            };
            let to = T0 + MINUTE;
            let found = s.reader.search_at(&find("kettle", T0, to), &scope, NOW);
            let text = s.reader.read_text_at(&read(T0, to, T0), &scope, NOW);
            for r in [found.unwrap(), text.unwrap()] {
                assert_eq!(r.items, []);
                assert_eq!(r.covered, (earliest, earliest));
                assert_eq!(r.not_ready, NotReady::default());
            }
        }
    }

    #[test]
    fn a_range_stops_at_the_present() {
        let s = Store::new();
        let now = T0 + MINUTE;
        for at in [now, now + 1] {
            s.shot("1", at, &format!("{at}"), Some("kettle"));
        }
        let (scope, to) = (scope(PLENTY), T0 + 5 * MINUTE);
        let found = s.reader.search_at(&find("kettle", T0, to), &scope, now);
        let text = s.reader.read_text_at(&read(T0, to, to), &scope, now);
        for r in [found.unwrap(), text.unwrap()] {
            assert_eq!(times(&r), [MINUTE]);
            assert_eq!(r.covered, (T0, now + 1));
        }
        let later = now + MINUTE;
        let found = s.reader.search_at(&find("kettle", later, to), &scope, now);
        let text = s.reader.read_text_at(&read(later, to, to), &scope, now);
        for r in [found.unwrap(), text.unwrap()] {
            assert_eq!((r.items.len(), r.covered), (0, (later, later)));
        }
    }

    #[test]
    fn what_waits_is_what_the_workers_would_take() {
        let s = Store::new();
        s.one_row_in_each_state();
        let request = find("words", T0, T0 + MINUTE);
        let found = s.reader.search_at(&request, &scope(PLENTY), NOW).unwrap();
        let pictures = (0..MAX_OCR_ATTEMPTS)
            .map(|n| {
                screenshots::pending_ocr(&s.db, n, i64::MAX, 100)
                    .unwrap()
                    .len()
            })
            .sum::<usize>();
        let sound = audio::pending_transcriptions(&s.db, 0, 3, 100).unwrap();
        let counted = (found.not_ready.pictures, found.not_ready.sound);
        assert_eq!(counted, (pictures as u32, sound.len() as u32));
    }

    #[test]
    fn the_waiting_pictures_are_counted_from_their_own_index() {
        let s = Store::new();
        let plans = s.plans_of(|r| {
            r.search_at(&find("words", T0, T0 + MINUTE), &scope(PLENTY), NOW)
                .unwrap();
        });
        let own = "SEARCH screenshots USING INDEX idx_screenshots_ocr_pending (ocr_attempts<?)";
        assert!(plans.iter().any(|p| p == own), "{plans:#?}");
    }

    #[test]
    fn only_rows_that_still_wait_are_counted() {
        let s = Store::new();
        s.one_row_in_each_state();
        // Out of the range.
        s.shot("1", T0 + MINUTE, "w", None);
        s.sound("mic", T0 + MINUTE, None);
        for (filter, pictures, sound) in [
            (SearchFilter::All, 1, 1),
            (SearchFilter::ScreenOnly, 1, 0),
            (SearchFilter::AudioOnly, 0, 1),
        ] {
            let to = T0 + MINUTE;
            let search = AssistSearch {
                filter,
                ..find("words", T0, to)
            };
            let text = AssistText {
                filter,
                ..read(T0, to, T0)
            };
            let found = s.reader.search_at(&search, &scope(PLENTY), NOW).unwrap();
            let text = s.reader.read_text_at(&text, &scope(PLENTY), NOW).unwrap();
            for r in [found, text] {
                assert_eq!(r.not_ready, NotReady { pictures, sound }, "{filter:?}");
                assert_eq!(r.sources, filter);
            }
        }
    }

    /// Design section 1.4: a skipped row waits for nothing and holds no text.
    /// A search on its window title still finds it.
    #[test]
    fn a_skipped_row_counts_nowhere_and_is_found_by_its_title() {
        let s = Store::new();
        screenshots::insert(
            &s.db,
            &crate::models::ScreenshotMetadata {
                timestamp: T0,
                display_id: "1".into(),
                app_name: Some("App".into()),
                app_bundle_id: None,
                window_title: Some("kettle".into()),
                image_path: "/v.mov".into(),
                ocr_text: None,
                phash: None,
                resolution: None,
                media_offset_ms: Some(0),
                ocr_still_path: None,
                ocr_skipped: true,
            },
        )
        .unwrap();
        for attempts in 0..MAX_OCR_ATTEMPTS {
            assert!(
                screenshots::pending_ocr(&s.db, attempts, i64::MAX, 10)
                    .unwrap()
                    .is_empty()
            );
        }
        let to = T0 + MINUTE;
        let found = s
            .reader
            .search_at(&find("words", T0, to), &scope(PLENTY), NOW)
            .unwrap();
        let text = s
            .reader
            .read_text_at(&read(T0, to, T0), &scope(PLENTY), NOW)
            .unwrap();
        for r in [&found, &text] {
            assert_eq!(r.not_ready, NotReady::default());
        }
        assert_eq!(text.items, [], "no text read and no waiting picture");
        // A read that starts after the row, while it still stands on screen,
        // reaches the waiting flag of read_text.
        let later = T0 + SECOND;
        let standing = s
            .reader
            .read_text_at(&read(later, to, later), &scope(PLENTY), NOW)
            .unwrap();
        assert_eq!(standing.not_ready, NotReady::default());
        let hits = crate::search::search(&s.db, "kettle", &SearchFilter::All, 10, 0).unwrap();
        assert_eq!(hits.len(), 1);
    }

    #[test]
    fn the_connection_cannot_write() {
        let s = Store::new();
        let e = s
            .reader
            .run(&scope(PLENTY), |conn, _| {
                Ok(conn.execute("DELETE FROM config", [])?)
            })
            .unwrap_err();
        let AssistError::Storage(StorageError::Database(e)) = e else {
            panic!("{e}")
        };
        assert_eq!(e.sqlite_error_code(), Some(ErrorCode::ReadOnly));
    }

    #[test]
    fn a_failed_open_is_tried_again() {
        let s = Store::new();
        let (db, hidden) = (s.dir.path().join("chronicle.db"), s.dir.path().join("x"));
        std::fs::rename(&db, &hidden).unwrap();
        let request = find("kettle", T0, T0 + 1);
        assert!(s.reader.search_at(&request, &scope(PLENTY), NOW).is_err());
        std::fs::rename(&hidden, &db).unwrap();
        assert!(s.reader.search_at(&request, &scope(PLENTY), NOW).is_ok());
    }

    #[test]
    fn a_delete_during_a_search_changes_nothing() {
        use rusqlite::trace::{TraceEvent, TraceEventCodes};

        let s = Store::new();
        s.shot("1", T0, "w", Some("kettle"));
        let search = || {
            let request = find("kettle", T0, T0 + 1);
            s.reader.search_at(&request, &scope(PLENTY), NOW).unwrap()
        };
        assert_eq!(search().items.len(), 1);
        // Delete the match after its id is found and before its row is loaded.
        let writer = Connection::open(s.dir.path().join("chronicle.db")).unwrap();
        let hook = move |event: TraceEvent<'_>| {
            if let TraceEvent::Stmt(_, sql) = event
                && sql.contains("snippet(")
            {
                writer.execute("DELETE FROM screenshots", []).unwrap();
            }
        };
        let mut conn = s.reader.conn.lock().unwrap();
        let traced = conn.as_mut().unwrap();
        traced
            .trace_v2(TraceEventCodes::SQLITE_TRACE_STMT, Some(hook))
            .unwrap();
        drop(conn);
        assert_eq!(search().items.len(), 1);
        assert!(search().items.is_empty(), "the delete must have run");
    }

    #[tokio::test]
    async fn reads_use_no_pool_connection() {
        let dir = tempfile::tempdir().unwrap();
        let storage = crate::Storage::open(StorageConfig {
            base_dir: dir.path().to_path_buf(),
            pool_size: 4,
        })
        .await
        .unwrap();
        let held: Vec<_> = (0..4).map(|_| storage.pool.get().unwrap()).collect();
        assert!(storage.pool.try_get().is_none());
        let reader = storage.assist_reader();
        assert!(
            reader
                .search_at(&find("kettle", T0, T0 + 1), &scope(9), NOW)
                .is_ok()
        );
        assert!(
            reader
                .read_text_at(&read(T0, T0 + 1, T0), &scope(9), NOW)
                .is_ok()
        );
        drop(held);
    }

    #[tokio::test]
    async fn a_used_reader_leaves_no_write_log_behind() {
        let dir = tempfile::tempdir().unwrap();
        let storage = crate::Storage::open(StorageConfig {
            base_dir: dir.path().to_path_buf(),
            pool_size: 4,
        })
        .await
        .unwrap();
        let log = dir.path().join("chronicle.db-wal");
        storage
            .assist_reader()
            .search_at(&find("kettle", T0, T0 + 1), &scope(9), NOW)
            .unwrap();
        assert!(log.exists());
        drop(storage);
        assert!(!log.exists());
    }

    #[test]
    fn a_slow_read_is_stopped_and_the_next_one_works() {
        let s = Store::new().with_limit(Duration::from_millis(10));
        let words: Vec<String> = ('a'..='z')
            .flat_map(|a| ('a'..='z').map(move |b| format!("{a}{b}")))
            .collect();
        let text = words.join(" ");
        s.db.execute_batch("BEGIN").unwrap();
        for i in 0..4_000 {
            s.shot("1", T0 + i * SECOND, "w", Some(&text));
        }
        s.db.execute_batch("COMMIT").unwrap();
        let query = words[..100].join(" ");
        let e = s
            .reader
            .search_at(&find(&query, T0, NOW), &scope(PLENTY), NOW)
            .unwrap_err();
        assert!(matches!(e, AssistError::TooSlow), "{e}");
        let held = s.reader.conn.lock().unwrap();
        assert!(held.as_ref().unwrap().is_autocommit());
        drop(held);

        let s = s.with_limit(READ_LIMIT);
        s.sound("mic", T0 + MINUTE, Some("later"));
        let quick = AssistSearch {
            limit: 1,
            ..find("later", T0, NOW)
        };
        let found = s.reader.search_at(&quick, &scope(PLENTY), NOW).unwrap();
        assert_eq!(found.items.len(), 1);
    }

    #[test]
    fn a_reader_left_inside_a_transaction_reads_again() {
        let s = Store::new();
        s.sound("mic", T0 + MINUTE, Some("later"));
        let request = find("later", T0, NOW);
        s.reader.search_at(&request, &scope(PLENTY), NOW).unwrap();
        let held = s.reader.conn.lock().unwrap();
        held.as_ref().unwrap().execute_batch("BEGIN").unwrap();
        drop(held);
        let found = s.reader.search_at(&request, &scope(PLENTY), NOW).unwrap();
        assert_eq!(found.items.len(), 1);
    }

    #[test]
    fn no_plan_reads_a_whole_table() {
        let s = Store::new();
        s.shot("1", T0, "w", Some("kettle"));
        s.sound("mic", T0, Some("kettle"));
        let to = T0 + MINUTE;
        let plans = s.plans_of(|r| {
            r.search_at(&find("kettle", T0, to), &scope(PLENTY), NOW)
                .unwrap();
            r.read_text_at(&read(T0, to, T0 + 1), &scope(PLENTY), NOW)
                .unwrap();
        });
        assert!(plans.len() > 10, "{plans:#?}");
        for plan in &plans {
            let mut words = plan.split(' ');
            let whole = words.next() == Some("SCAN")
                && words
                    .next()
                    .is_some_and(|t| ["screenshots", "audio_segments", "s", "a"].contains(&t));
            assert!(!whole, "{plans:#?}");
        }
    }

    #[test]
    fn asking_for_a_word_many_times_is_as_fast_as_once() {
        let s = Store::new().with_limit(Duration::from_secs(60));
        for i in 0..5 {
            s.shot("1", T0 + i, &format!("w{i}"), Some(&"0 ".repeat(1_800)));
        }
        let time = |query: &str| {
            let started = Instant::now();
            let found = s
                .reader
                .search_at(&find(query, T0, NOW), &scope(PLENTY), NOW)
                .unwrap();
            assert_eq!(found.items.len(), 5);
            started.elapsed()
        };
        let once = time("0");
        // FTS5 finds no word in the circled letters.
        for symbols in ["", "Ⓐ Ⓑ Ⓒ Ⓓ Ⓔ "] {
            let many = time(&format!("{symbols}{}", "0 ".repeat(100)));
            assert!(many < once * 8, "{many:?}, and {once:?} for one");
        }
    }

    #[test]
    fn rows_that_take_long_are_stopped_in_between() {
        let s = Store::new().with_limit(Duration::from_millis(50));
        for i in 0..30 {
            s.shot("1", T0 + i, "w", Some(&"0 ".repeat(600)));
        }
        let sql = "SELECT snippet(screenshots_fts, -1, '', '', '...', 32)
                   FROM screenshots_fts WHERE screenshots_fts MATCH ?1";
        let mut loaded = 0;
        let result = s.reader.run(&scope(PLENTY), |conn, _| {
            let mut stmt = conn.prepare(sql)?;
            let mut rows = stmt.query(["\"0\" ".repeat(20)])?;
            while rows.next()?.is_some() {
                loaded += 1;
            }
            Ok(())
        });
        assert!(matches!(result, Err(AssistError::TooSlow)));
        assert!(loaded < 10, "{loaded} rows were loaded");
    }

    #[test]
    fn sqlite_stops_a_statement_when_the_time_is_up() {
        let s = Store::new().with_limit(Duration::from_millis(50));
        let stopped = std::cell::Cell::new(false);
        let count = "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n LIMIT 5000000)
                     SELECT COUNT(*) FROM n";
        let result = s.reader.run(&scope(PLENTY), |conn, _| {
            let result = conn.query_row(count, [], |r| r.get::<_, i64>(0));
            stopped.set(result.is_err());
            Ok(result?)
        });
        assert!(matches!(result, Err(AssistError::TooSlow)));
        assert!(stopped.get(), "the statement ran to its end");
    }

    #[test]
    fn a_read_that_ends_late_without_a_query_is_not_given() {
        let s = Store::new().with_limit(Duration::from_millis(50));
        let result = s.reader.run(&scope(PLENTY), |_, _| {
            std::thread::sleep(Duration::from_millis(60));
            Ok(())
        });
        assert!(matches!(result, Err(AssistError::TooSlow)));
    }

    #[test]
    fn a_search_that_ends_late_is_not_given() {
        let s = Store::new().with_limit(Duration::from_millis(50));
        s.sound("mic", T0, Some("words"));
        let slow = |_: &AssistItem| {
            std::thread::sleep(Duration::from_millis(60));
            1
        };
        let slow = AssistScope {
            item_size: &slow,
            ..scope(PLENTY)
        };
        let request = find("words", T0, T0 + 1);
        let e = s.reader.search_at(&request, &slow, NOW).unwrap_err();
        assert!(matches!(e, AssistError::TooSlow), "{e}");
    }

    #[test]
    fn a_text_read_that_ends_late_is_not_given() {
        let s = Store::new().with_limit(Duration::from_millis(50));
        s.sound("mic", T0, Some("a"));
        s.sound("mic", T0 + 1, Some("b"));
        // The second moment ends the time, and it is also over the budget.
        let slow = |item: &AssistItem| {
            if item.text == "b" {
                std::thread::sleep(Duration::from_millis(60));
            }
            2
        };
        let slow = AssistScope {
            item_size: &slow,
            ..scope(2)
        };
        let request = read(T0, T0 + 2, T0);
        let e = s.reader.read_text_at(&request, &slow, NOW).unwrap_err();
        assert!(matches!(e, AssistError::TooSlow), "{e}");
    }

    #[test]
    fn a_still_screen_is_given_for_the_present() {
        let s = Store::without_spans();
        s.shot("1", T0, "w", Some("a page"));
        s.span("1", T0 - SECOND, T0 + 5 * SECOND);
        let id = s.db.last_insert_rowid();
        s.reader.open_spans.lock().unwrap().insert(id);
        let now = T0 + 10 * SECOND;
        for (from, to) in [(now, now + SECOND), (T0 + SECOND, now)] {
            let request = read(from, to, to);
            let read = s.reader.read_text_at(&request, &scope(PLENTY), now);
            let item = &read.unwrap().items[0];
            assert_eq!(item.captured_ms, Some(T0));
        }
    }

    #[test]
    fn a_span_that_closes_during_a_read_changes_nothing() {
        let s = Store::without_spans();
        s.shot("1", T0, "w", Some("a page"));
        s.span("1", T0 - SECOND, T0 + 5 * SECOND);
        let id = s.db.last_insert_rowid();
        s.reader.open_spans.lock().unwrap().insert(id);
        s.sound("mic", T0 + 8 * SECOND, Some("words"));
        s.shot("1", T0 + 9 * SECOND, "w", None);
        let now = T0 + 10 * SECOND;
        let request = read(T0 + SECOND, now + SECOND, T0 + 6 * SECOND);
        let quiet = s.reader.read_text_at(&request, &scope(PLENTY), now);
        let close = |item: &AssistItem| {
            let sql = "UPDATE capture_spans SET end_timestamp = ?1, end_reason = 'paused'
                       WHERE id = ?2";
            s.db.execute(sql, [T0 + 2 * SECOND, id]).unwrap();
            s.reader.open_spans.lock().unwrap().clear();
            text_size(item)
        };
        let closing = AssistScope {
            item_size: &close,
            ..scope(PLENTY)
        };
        let during = s.reader.read_text_at(&request, &closing, now).unwrap();
        assert_eq!(during, quiet.unwrap());
        let after = s.reader.read_text_at(&request, &scope(PLENTY), now);
        assert_ne!(during, after.unwrap());
    }

    #[test]
    fn a_text_read_does_not_hold_up_the_open_spans() {
        let s = Store::new();
        s.sound("mic", T0, Some("words"));
        let free = std::cell::Cell::new(false);
        let size = |item: &AssistItem| {
            free.set(s.reader.open_spans.try_lock().is_ok());
            item.text.len()
        };
        let watched = AssistScope {
            item_size: &size,
            ..scope(PLENTY)
        };
        let request = read(T0, T0 + 1, T0);
        s.reader.read_text_at(&request, &watched, NOW).unwrap();
        assert!(free.get());
    }

    fn slow_size(item: &AssistItem) -> usize {
        std::thread::sleep(Duration::from_millis(60));
        text_size(item)
    }

    #[test]
    fn a_long_text_read_gives_what_it_has() {
        // The time is over from the start, and the first moment is still taken.
        let s = Store::new().with_walk_limit(Duration::ZERO);
        for i in 0..5 {
            s.sound("mic", T0 + i, Some("words"));
        }
        let first = s
            .reader
            .read_text_at(&read(T0, T0 + 5, T0 + 2), &scope(PLENTY), NOW)
            .unwrap();
        assert_eq!(first.items.len(), 1);
        assert_eq!(first.covered, (T0 + 2, T0 + 3));
        assert!(matches!(
            first.rest,
            Rest::Text {
                before: true,
                after: true
            }
        ));
        let before = read(T0, first.covered.0, first.covered.0);
        let after = read(first.covered.1, T0 + 5, first.covered.1);
        let s = s.with_walk_limit(WALK_LIMIT);
        for rest in [before, after] {
            let rest = s.reader.read_text_at(&rest, &scope(PLENTY), NOW).unwrap();
            assert_eq!(rest.items.len(), 2);
        }
    }

    #[test]
    fn a_text_read_that_is_stuck_in_its_first_moment_is_stopped() {
        let s = Store::new()
            .with_walk_limit(Duration::from_millis(10))
            .with_limit(Duration::from_millis(50));
        for i in 0..3 {
            s.sound("mic", T0 + i, Some("words"));
        }
        let slow = AssistScope {
            item_size: &slow_size,
            ..scope(PLENTY)
        };
        let around = read(T0, T0 + 3, T0);
        let e = s.reader.read_text_at(&around, &slow, NOW).unwrap_err();
        assert!(matches!(e, AssistError::TooSlow), "{e}");
        let s = s.with_walk_limit(WALK_LIMIT).with_limit(READ_LIMIT);
        let next = s.reader.read_text_at(&around, &scope(PLENTY), NOW);
        assert_eq!(next.unwrap().items.len(), 3);
    }

    #[test]
    fn an_assistant_read_of_a_row_with_no_app_fields_has_no_app_or_title() {
        let s = Store::new();
        s.db.execute(
            "INSERT INTO screenshots (timestamp, display_id, image_path, ocr_text)
             VALUES (?1, '1', '/p', 'kettle')",
            rusqlite::params![T0],
        )
        .unwrap();
        let found = s
            .reader
            .search_at(&find("kettle", T0, T0 + MINUTE), &scope(PLENTY), NOW)
            .unwrap();
        assert_eq!(found.items.len(), 1);
        assert_eq!(found.items[0].app, None);
        assert_eq!(found.items[0].window_title, None);
        let read = s
            .reader
            .read_text_at(&read(T0, T0 + MINUTE, T0), &scope(PLENTY), NOW)
            .unwrap();
        assert_eq!(read.items.len(), 1);
        assert_eq!(read.items[0].text, "kettle");
        assert_eq!(read.items[0].app, None);
        assert_eq!(read.items[0].window_title, None);
    }
}
