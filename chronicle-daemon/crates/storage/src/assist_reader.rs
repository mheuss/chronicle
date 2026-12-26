//! Reads for assistants, on a read-only connection of their own.

use std::path::PathBuf;
use std::sync::{Mutex, PoisonError};

use rusqlite::{Connection, OpenFlags};

use crate::error::StorageError;
use crate::models::{SearchFilter, SearchResult, SearchSource};
use crate::search;

const MAX_RESULTS: u32 = 50;
const MAX_SNIPPET_CHARS: usize = 500;
/// Longest app name and window title.
const MAX_NAME_CHARS: usize = 200;

#[derive(Debug, thiserror::Error)]
pub enum AssistError {
    /// Not even the first match of the page fits.
    #[error("the budget is too small")]
    BudgetTooSmall,
    #[error(transparent)]
    Storage(#[from] StorageError),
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
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AssistRead {
    pub items: Vec<AssistItem>,
    /// The time the reply covers, without its end.
    pub covered: (i64, i64),
    pub sources: SearchFilter,
    pub rest: Rest,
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

/// What the caller allows and knows.
#[derive(Clone, Copy)]
pub struct AssistScope<'a> {
    /// The most that `item_size` of all items may add up to.
    pub budget: usize,
    pub item_size: &'a dyn Fn(&AssistItem) -> usize,
}

/// The scope of a read that is running.
pub(crate) struct Limits<'a> {
    pub budget: usize,
    pub item_size: &'a dyn Fn(&AssistItem) -> usize,
}

/// Runs one read at a time. The calls block.
pub struct AssistReader {
    db: PathBuf,
    /// `None` until the first read, and after a failed open.
    conn: Mutex<Option<Connection>>,
}

impl AssistReader {
    pub(crate) fn new(db: PathBuf) -> Self {
        Self {
            db,
            conn: Mutex::new(None),
        }
    }

    pub fn search(
        &self,
        request: &AssistSearch<'_>,
        scope: &AssistScope<'_>,
    ) -> Result<AssistRead, AssistError> {
        let covered = (request.from_ms, request.to_ms);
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
            Ok(AssistRead {
                covered,
                sources: request.filter,
                rest: Rest::Search {
                    next_offset: (given < all).then(|| request.offset.saturating_add(given as u32)),
                },
                items,
            })
        })
    }

    /// Run `read` in one transaction.
    fn run<T>(
        &self,
        scope: &AssistScope<'_>,
        read: impl FnOnce(&Connection, &Limits<'_>) -> Result<T, AssistError>,
    ) -> Result<T, AssistError> {
        let mut held = self.conn.lock().unwrap_or_else(PoisonError::into_inner);
        let conn = match &mut *held {
            Some(conn) => conn,
            none => none.insert(open(&self.db)?),
        };
        let limits = Limits {
            budget: scope.budget,
            item_size: scope.item_size,
        };
        let snapshot = conn.unchecked_transaction()?;
        read(&snapshot, &limits)
    }
}

fn open(db: &std::path::Path) -> rusqlite::Result<Connection> {
    let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    let conn = Connection::open_with_flags(db, flags)?;
    conn.pragma_update(None, "busy_timeout", 5000)?;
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
    /// After everything in a store.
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
            budget,
            item_size: &text_size,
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
            let reader = AssistReader::new(path);
            Self { dir, db, reader }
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
    }
}

#[cfg(test)]
mod tests {
    use super::testing::*;
    use super::*;
    use crate::models::StorageConfig;
    use rusqlite::ErrorCode;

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

    const PLENTY: usize = 1_000_000;

    fn times(read: &AssistRead) -> Vec<i64> {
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
            .search(&find("kettle", from, to), &scope(PLENTY))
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
            .search(&find("kettle", T0, T0 + MINUTE), &scope(PLENTY))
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
            let found = s.reader.search(&request, &scope(PLENTY)).unwrap();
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
            .search(&find("kettle", range.0, range.1), &scope(PLENTY))
            .unwrap();
        assert_eq!(times(&found), [6 * MINUTE, 5 * MINUTE]);
    }

    #[test]
    fn a_search_reads_only_the_index_of_its_range() {
        let s = Store::new();
        s.shot("1", T0, "w", Some("kettle"));
        let plans = s.plans_of(|r| {
            r.search(&find("kettle", T0, T0 + MINUTE), &scope(PLENTY))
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
            let read = s.reader.search(&request, &scope(budget)).unwrap();
            let Rest::Search { next_offset } = read.rest;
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
            .search(&find(&word, range.0, range.1), &scope(PLENTY))
            .unwrap();
        assert_eq!(found.items[0].text.chars().count(), 500);
        assert_eq!(found.items[0].window_title.as_ref().unwrap().len(), 200);
        let request = AssistSearch {
            limit: 80,
            ..find("kettle", range.0, range.1)
        };
        let found = s.reader.search(&request, &scope(PLENTY)).unwrap();
        assert_eq!(found.items.len(), 50);
    }

    #[test]
    fn a_snippet_has_no_marks() {
        let s = Store::new();
        s.shot("1", T0, "w", Some("the kettle is on"));
        s.sound("mic", T0, Some("a kettle again"));
        let found = s
            .reader
            .search(&find("kettle", T0, T0 + 1), &scope(PLENTY))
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
            .search(&find("kettle", T0, T0 + 1), &scope(6))
            .unwrap_err();
        assert!(matches!(e, AssistError::BudgetTooSmall));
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
        assert!(s.reader.search(&request, &scope(PLENTY)).is_err());
        std::fs::rename(&hidden, &db).unwrap();
        assert!(s.reader.search(&request, &scope(PLENTY)).is_ok());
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
                .search(&find("kettle", T0, T0 + 1), &scope(9))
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
            .search(&find("kettle", T0, T0 + 1), &scope(9))
            .unwrap();
        assert!(log.exists());
        drop(storage);
        assert!(!log.exists());
    }

    #[test]
    fn no_plan_reads_a_whole_table() {
        let s = Store::new();
        s.shot("1", T0, "w", Some("kettle"));
        s.sound("mic", T0, Some("kettle"));
        let to = T0 + MINUTE;
        let plans = s.plans_of(|r| {
            r.search(&find("kettle", T0, to), &scope(PLENTY)).unwrap();
        });
        assert!(plans.len() > 5, "{plans:#?}");
        for plan in &plans {
            let mut words = plan.split(' ');
            let whole = words.next() == Some("SCAN")
                && words
                    .next()
                    .is_some_and(|t| ["screenshots", "audio_segments", "s", "a"].contains(&t));
            assert!(!whole, "{plans:#?}");
        }
    }
}
