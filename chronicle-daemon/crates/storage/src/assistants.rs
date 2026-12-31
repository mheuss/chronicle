//! Rows of `assistants` and `assist_reads` (migration 007). Times are clock
//! milliseconds.

use rusqlite::{Connection, Row, Transaction, TransactionBehavior, params};

use crate::error::Result;

/// One row of `assistants`. No `Debug`, because it holds the name. The table
/// keeps `max_age_days` between 1 and the `u32` maximum. The caller checks its
/// own, lower limit.
#[derive(Clone, PartialEq, Eq)]
pub struct AssistantRow {
    pub id: i64,
    pub name: String,
    /// The SHA-256 of the token.
    pub token_hash: [u8; 32],
    pub added_at_ms: i64,
    pub renewed_at_ms: Option<i64>,
    /// `None` until the first counted read.
    pub last_used_at_ms: Option<i64>,
    /// `None` while the assistant is on the list.
    pub removed_at_ms: Option<i64>,
    /// How many days back it may read. `None` is everything Chronicle keeps.
    pub max_age_days: Option<u32>,
    /// Whether it may read screen text.
    pub screen: bool,
    /// Whether it may read transcripts.
    pub audio: bool,
    /// Whether it may read while the screen is locked.
    pub allow_locked: bool,
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn insert(
    conn: &Connection,
    name: &str,
    token_hash: &[u8; 32],
    added_at_ms: i64,
    max_age_days: Option<u32>,
    screen: bool,
    audio: bool,
    allow_locked: bool,
) -> Result<i64> {
    conn.prepare_cached(
        "INSERT INTO assistants \
         (name, token_hash, added_at, max_age_days, screen, audio, allow_locked) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
    )?
    .execute(params![
        name,
        token_hash,
        added_at_ms,
        max_age_days,
        screen,
        audio,
        allow_locked,
    ])?;
    Ok(conn.last_insert_rowid())
}

pub(crate) fn set_limits(
    conn: &Connection,
    id: i64,
    max_age_days: Option<u32>,
    screen: bool,
    audio: bool,
    allow_locked: bool,
) -> Result<bool> {
    let changed = conn
        .prepare_cached(
            "UPDATE assistants \
             SET max_age_days = ?2, screen = ?3, audio = ?4, allow_locked = ?5 \
             WHERE id = ?1 AND removed_at IS NULL",
        )?
        .execute(params![id, max_age_days, screen, audio, allow_locked])?;
    Ok(changed > 0)
}

pub(crate) fn renew(conn: &Connection, id: i64, at_ms: i64) -> Result<bool> {
    let changed = conn
        .prepare_cached(
            "UPDATE assistants SET renewed_at = ?2 WHERE id = ?1 AND removed_at IS NULL",
        )?
        .execute(params![id, at_ms])?;
    Ok(changed > 0)
}

pub(crate) fn remove(conn: &Connection, id: i64, at_ms: i64) -> Result<bool> {
    let changed = conn
        .prepare_cached(
            "UPDATE assistants SET removed_at = ?2 WHERE id = ?1 AND removed_at IS NULL",
        )?
        .execute(params![id, at_ms])?;
    Ok(changed > 0)
}

pub(crate) fn load(conn: &Connection) -> Result<Vec<AssistantRow>> {
    let mut stmt = conn.prepare_cached(
        "SELECT id, name, token_hash, added_at, renewed_at, last_used_at, removed_at, \
                max_age_days, screen, audio, allow_locked \
         FROM assistants ORDER BY id",
    )?;
    let rows = stmt
        .query_map([], |r| {
            Ok(AssistantRow {
                id: r.get(0)?,
                name: r.get(1)?,
                token_hash: r.get(2)?,
                added_at_ms: r.get(3)?,
                renewed_at_ms: r.get(4)?,
                last_used_at_ms: r.get(5)?,
                removed_at_ms: r.get(6)?,
                max_age_days: r.get(7)?,
                screen: r.get(8)?,
                audio: r.get(9)?,
                allow_locked: r.get(10)?,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows)
}

/// The most entries that one page of the read log holds.
const READ_LOG_PAGE_MAX: u32 = 200;

/// One read to log. No `Debug`, because it holds the query.
#[derive(Clone, PartialEq, Eq)]
pub struct NewReadLogEntry {
    pub assistant_id: i64,
    pub at_ms: i64,
    pub tool: String,
    pub query: Option<String>,
    pub result_count: u32,
    /// The range the results cover.
    pub from_ms: Option<i64>,
    pub to_ms: Option<i64>,
    pub tokens: u32,
}

/// One row of `assist_reads`. No `Debug`, because it holds the query.
#[derive(Clone, PartialEq, Eq)]
pub struct ReadLogEntry {
    pub id: i64,
    pub assistant_id: i64,
    pub at_ms: i64,
    pub tool: String,
    pub query: Option<String>,
    pub result_count: u32,
    pub from_ms: Option<i64>,
    pub to_ms: Option<i64>,
    pub tokens: u32,
}

/// What [`Storage::commit_read`](crate::Storage::commit_read) did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CommitOutcome {
    /// The entry is stored, and its time is the assistant's last use.
    Committed,
    /// No assistant on the list has the entry's id. Nothing was written.
    Gone,
}

pub(crate) fn commit_read(conn: &Connection, entry: &NewReadLogEntry) -> Result<CommitOutcome> {
    let tx = Transaction::new_unchecked(conn, TransactionBehavior::Immediate)?;
    let live = tx
        .prepare_cached(
            "UPDATE assistants SET last_used_at = ?2 WHERE id = ?1 AND removed_at IS NULL",
        )?
        .execute(params![entry.assistant_id, entry.at_ms])?;
    if live == 0 {
        tx.rollback()?;
        return Ok(CommitOutcome::Gone);
    }
    tx.prepare_cached(
        "INSERT INTO assist_reads \
         (assistant_id, at, tool, query, result_count, from_ms, to_ms, tokens) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
    )?
    .execute(params![
        entry.assistant_id,
        entry.at_ms,
        entry.tool,
        entry.query,
        entry.result_count,
        entry.from_ms,
        entry.to_ms,
        entry.tokens,
    ])?;
    tx.commit()?;
    Ok(CommitOutcome::Committed)
}

pub(crate) fn read_tokens_since(
    conn: &Connection,
    assistant_id: i64,
    since_ms: i64,
) -> Result<u64> {
    let sum: i64 = conn
        .prepare_cached(
            "SELECT COALESCE(SUM(tokens), 0) FROM assist_reads \
             WHERE assistant_id = ?1 AND at >= ?2",
        )?
        .query_row(params![assistant_id, since_ms], |r| r.get(0))?;
    Ok(sum.max(0).unsigned_abs())
}

/// Newest first by `(at, id)`. `before` is the `(at, id)` of the last entry on
/// the previous page.
pub(crate) fn read_log_page(
    conn: &Connection,
    assistant_id: Option<i64>,
    before: Option<(i64, i64)>,
    limit: u32,
) -> Result<Vec<ReadLogEntry>> {
    let (before_at, before_id) = before.unwrap_or((i64::MAX, i64::MAX));
    let limit = limit.min(READ_LOG_PAGE_MAX);
    let page = match assistant_id {
        Some(assistant_id) => conn
            .prepare_cached(
                "SELECT id, assistant_id, at, tool, query, result_count, from_ms, to_ms, tokens \
                 FROM assist_reads WHERE assistant_id = ?1 AND (at, id) < (?2, ?3) \
                 ORDER BY at DESC, id DESC LIMIT ?4",
            )?
            .query_map(
                params![assistant_id, before_at, before_id, limit],
                log_entry,
            )?
            .collect::<rusqlite::Result<Vec<_>>>()?,
        None => conn
            .prepare_cached(
                "SELECT id, assistant_id, at, tool, query, result_count, from_ms, to_ms, tokens \
                 FROM assist_reads WHERE (at, id) < (?1, ?2) \
                 ORDER BY at DESC, id DESC LIMIT ?3",
            )?
            .query_map(params![before_at, before_id, limit], log_entry)?
            .collect::<rusqlite::Result<Vec<_>>>()?,
    };
    Ok(page)
}

fn log_entry(r: &Row<'_>) -> rusqlite::Result<ReadLogEntry> {
    Ok(ReadLogEntry {
        id: r.get(0)?,
        assistant_id: r.get(1)?,
        at_ms: r.get(2)?,
        tool: r.get(3)?,
        query: r.get(4)?,
        result_count: r.get(5)?,
        from_ms: r.get(6)?,
        to_ms: r.get(7)?,
        tokens: r.get(8)?,
    })
}

/// What [`Storage::prune_assist`](crate::Storage::prune_assist) deleted.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct AssistPruneStats {
    /// Read-log entries.
    pub entries: u64,
    /// The ids of the removed assistants that had no entries left, in id order.
    pub assistant_ids: Vec<i64>,
}

/// Delete the entries before `before_ms`, then the removed assistants that have
/// no entries left. Returns the deleted assistants' ids, so the caller can drop
/// them from memory without reading the database again.
pub(crate) fn prune(conn: &Connection, before_ms: i64) -> Result<AssistPruneStats> {
    let entries = conn.execute("DELETE FROM assist_reads WHERE at < ?1", [before_ms])?;
    let mut assistant_ids = conn
        .prepare(
            "DELETE FROM assistants WHERE removed_at IS NOT NULL \
             AND NOT EXISTS (SELECT 1 FROM assist_reads WHERE assist_reads.assistant_id = assistants.id) \
             RETURNING id",
        )?
        .query_map([], |r| r.get(0))?
        .collect::<rusqlite::Result<Vec<i64>>>()?;
    assistant_ids.sort_unstable();
    Ok(AssistPruneStats {
        entries: entries as u64,
        assistant_ids,
    })
}

#[cfg(test)]
mod tests {
    use tempfile::TempDir;

    use super::*;
    use crate::{Storage, StorageConfig, StorageError};

    const NOW: i64 = 1_800_000_000_000;
    const DAY: i64 = 24 * 60 * 60 * 1000;

    async fn open() -> (TempDir, Storage) {
        let dir = tempfile::tempdir().unwrap();
        let storage = Storage::open(StorageConfig {
            base_dir: dir.path().to_path_buf(),
            pool_size: 2,
        })
        .await
        .unwrap();
        (dir, storage)
    }

    /// Add an assistant whose token hash is 32 copies of `byte`. It may read
    /// everything, but not while the screen is locked.
    async fn add(storage: &Storage, byte: u8) -> i64 {
        storage
            .insert_assistant(
                &format!("assistant {byte}"),
                [byte; 32],
                NOW - 10 * DAY,
                None,
                true,
                true,
                false,
            )
            .await
            .unwrap()
    }

    fn limits(row: &AssistantRow) -> (Option<u32>, bool, bool, bool) {
        (row.max_age_days, row.screen, row.audio, row.allow_locked)
    }

    async fn row(storage: &Storage, id: i64) -> AssistantRow {
        storage
            .load_assistants()
            .await
            .unwrap()
            .into_iter()
            .find(|r| r.id == id)
            .expect("the row is loaded")
    }

    #[tokio::test]
    async fn an_added_assistant_loads_back_as_stored() {
        let (_dir, storage) = open().await;
        let id = storage
            .insert_assistant("Notes helper", [7; 32], NOW, Some(7), false, true, true)
            .await
            .unwrap();
        let loaded = storage.load_assistants().await.unwrap();
        assert_eq!(loaded.len(), 1);
        let expected = AssistantRow {
            id,
            name: "Notes helper".into(),
            token_hash: [7; 32],
            added_at_ms: NOW,
            renewed_at_ms: None,
            last_used_at_ms: None,
            removed_at_ms: None,
            max_age_days: Some(7),
            screen: false,
            audio: true,
            allow_locked: true,
        };
        assert!(
            loaded[0] == expected,
            "the row differs from what was stored"
        );
    }

    #[tokio::test]
    async fn flags_are_stored_as_0_or_1_and_the_hash_as_32_bytes() {
        let (_dir, storage) = open().await;
        add(&storage, 1).await;
        let stored: (String, i64, i64, i64, String, i64) = storage
            .pool
            .get()
            .unwrap()
            .query_row(
                "SELECT typeof(screen), screen, audio, allow_locked,
                        typeof(token_hash), length(token_hash)
                 FROM assistants",
                [],
                |r| {
                    Ok((
                        r.get(0)?,
                        r.get(1)?,
                        r.get(2)?,
                        r.get(3)?,
                        r.get(4)?,
                        r.get(5)?,
                    ))
                },
            )
            .unwrap();
        assert_eq!(stored, ("integer".into(), 1, 1, 0, "blob".into(), 32));
    }

    #[tokio::test]
    async fn a_token_hash_already_stored_is_refused() {
        let (_dir, storage) = open().await;
        add(&storage, 1).await;
        let err = storage
            .insert_assistant("another", [1; 32], NOW, None, true, true, false)
            .await
            .unwrap_err();
        assert!(
            matches!(&err, StorageError::Database(rusqlite::Error::SqliteFailure(e, _))
                if e.code == rusqlite::ErrorCode::ConstraintViolation),
            "{}",
            err.for_log()
        );
        assert_eq!(storage.load_assistants().await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn limits_and_renewal_change_only_an_assistant_on_the_list() {
        let (_dir, storage) = open().await;
        let live = add(&storage, 1).await;
        let removed = add(&storage, 2).await;
        assert!(storage.remove_assistant(removed, NOW).await.unwrap());
        let tighter = (Some(1), true, false, false);

        assert!(
            storage
                .set_assistant_limits(live, Some(1), true, false, false)
                .await
                .unwrap()
        );
        let changed = row(&storage, live).await;
        assert_eq!(limits(&changed), tighter);
        assert_eq!(
            changed.renewed_at_ms, None,
            "a change of limits never renews"
        );
        assert!(storage.renew_assistant(live, NOW + 1).await.unwrap());
        let renewed = row(&storage, live).await;
        assert_eq!(renewed.renewed_at_ms, Some(NOW + 1));
        assert_eq!(limits(&renewed), tighter, "a renewal keeps the limits");
        assert_eq!(renewed.token_hash, [1; 32], "a renewal keeps the token");

        for id in [removed, 999] {
            let changed = storage
                .set_assistant_limits(id, Some(1), true, false, false)
                .await
                .unwrap();
            assert!(!changed, "{id}");
            assert!(!storage.renew_assistant(id, NOW + 1).await.unwrap(), "{id}");
        }
        let still = row(&storage, removed).await;
        assert_eq!(limits(&still), (None, true, true, false));
        assert_eq!(still.renewed_at_ms, None);
    }

    /// `a` and `b` differ in every pair of flags, so any two swapped flags
    /// read back wrong.
    #[tokio::test]
    async fn each_limit_reads_back_in_its_own_field() {
        let (_dir, storage) = open().await;
        let a = storage
            .insert_assistant("A", [8; 32], NOW, Some(30), true, false, true)
            .await
            .unwrap();
        let b = storage
            .insert_assistant("B", [9; 32], NOW, None, true, true, false)
            .await
            .unwrap();
        assert_eq!(
            limits(&row(&storage, a).await),
            (Some(30), true, false, true),
            "a, added"
        );
        assert_eq!(
            limits(&row(&storage, b).await),
            (None, true, true, false),
            "b, added"
        );

        assert!(
            storage
                .set_assistant_limits(a, None, false, true, false)
                .await
                .unwrap()
        );
        assert!(
            storage
                .set_assistant_limits(b, Some(5), false, false, true)
                .await
                .unwrap()
        );
        assert_eq!(
            limits(&row(&storage, a).await),
            (None, false, true, false),
            "a, changed"
        );
        assert_eq!(
            limits(&row(&storage, b).await),
            (Some(5), false, false, true),
            "b, changed"
        );
    }

    #[tokio::test]
    async fn a_removed_assistant_is_still_loaded_with_its_first_removal_time() {
        let (_dir, storage) = open().await;
        let kept = add(&storage, 1).await;
        let removed = add(&storage, 2).await;
        assert!(storage.remove_assistant(removed, NOW).await.unwrap());
        assert!(!storage.remove_assistant(removed, NOW + 1).await.unwrap());
        assert!(!storage.remove_assistant(999, NOW).await.unwrap());
        let rows = storage.load_assistants().await.unwrap();
        let ids: Vec<i64> = rows.iter().map(|r| r.id).collect();
        assert_eq!(ids, [kept, removed]);
        assert_eq!(rows[0].removed_at_ms, None);
        assert_eq!(rows[1].removed_at_ms, Some(NOW));
        assert_eq!(rows[1].token_hash, [2; 32]);
    }

    const HOUR: i64 = 60 * 60 * 1000;

    fn entry(assistant_id: i64, at_ms: i64, tokens: u32) -> NewReadLogEntry {
        NewReadLogEntry {
            assistant_id,
            at_ms,
            tool: "search".into(),
            query: Some("quarterly plan".into()),
            result_count: 3,
            from_ms: Some(at_ms - HOUR),
            to_ms: Some(at_ms),
            tokens,
        }
    }

    async fn log_read(storage: &Storage, assistant_id: i64, at_ms: i64, tokens: u32) {
        let outcome = storage
            .commit_read(entry(assistant_id, at_ms, tokens))
            .await
            .unwrap();
        assert_eq!(outcome, CommitOutcome::Committed);
    }

    /// `(at_ms, id)` of each entry on one page.
    async fn page(
        storage: &Storage,
        assistant_id: Option<i64>,
        before: Option<(i64, i64)>,
        limit: u32,
    ) -> Vec<(i64, i64)> {
        storage
            .read_log_page(assistant_id, before, limit)
            .await
            .unwrap()
            .iter()
            .map(|e| (e.at_ms, e.id))
            .collect()
    }

    #[tokio::test]
    async fn a_committed_read_is_logged_and_sets_the_last_use() {
        let (_dir, storage) = open().await;
        let id = add(&storage, 1).await;
        let outcome = storage.commit_read(entry(id, NOW, 120)).await.unwrap();
        assert_eq!(outcome, CommitOutcome::Committed);
        let logged = storage.read_log_page(None, None, 10).await.unwrap();
        assert_eq!(logged.len(), 1);
        let stored = ReadLogEntry {
            id: logged[0].id,
            assistant_id: id,
            at_ms: NOW,
            tool: "search".into(),
            query: Some("quarterly plan".into()),
            result_count: 3,
            from_ms: Some(NOW - HOUR),
            to_ms: Some(NOW),
            tokens: 120,
        };
        assert!(logged[0] == stored, "the entry differs from the read");
        assert_eq!(row(&storage, id).await.last_used_at_ms, Some(NOW));
    }

    #[tokio::test]
    async fn a_read_for_a_removed_or_missing_assistant_is_gone_and_leaves_nothing() {
        let (_dir, storage) = open().await;
        let id = add(&storage, 1).await;
        assert!(storage.remove_assistant(id, NOW).await.unwrap());
        for assistant_id in [id, 999] {
            let outcome = storage
                .commit_read(entry(assistant_id, NOW + 1, 50))
                .await
                .unwrap();
            assert_eq!(outcome, CommitOutcome::Gone, "{assistant_id}");
        }
        assert!(page(&storage, None, None, 200).await.is_empty());
        assert_eq!(row(&storage, id).await.last_used_at_ms, None);
    }

    #[tokio::test]
    async fn a_failed_log_insert_leaves_the_last_use_unset() {
        let (_dir, storage) = open().await;
        let id = add(&storage, 1).await;
        storage
            .pool
            .get()
            .unwrap()
            .execute_batch(
                "CREATE TRIGGER fail BEFORE INSERT ON assist_reads
                 BEGIN SELECT RAISE(ABORT, 'forced'); END;",
            )
            .unwrap();
        assert!(storage.commit_read(entry(id, NOW, 50)).await.is_err());
        assert_eq!(row(&storage, id).await.last_used_at_ms, None);
    }

    #[tokio::test]
    async fn tokens_since_count_one_assistant_from_that_time_on() {
        let (_dir, storage) = open().await;
        let id = add(&storage, 1).await;
        let other = add(&storage, 2).await;
        let day_start = NOW - 5 * HOUR;
        log_read(&storage, id, day_start - 1, 1_000).await;
        log_read(&storage, id, day_start, 200).await;
        log_read(&storage, id, NOW, 30).await;
        log_read(&storage, other, NOW, 4_000).await;
        assert_eq!(storage.read_tokens_since(id, day_start).await.unwrap(), 230);
        assert_eq!(storage.read_tokens_since(id, NOW + 1).await.unwrap(), 0);
    }

    #[tokio::test]
    async fn the_log_pages_newest_first_and_a_cursor_splits_a_tie() {
        let (_dir, storage) = open().await;
        let id = add(&storage, 1).await;
        let other = add(&storage, 2).await;
        for (assistant_id, at) in [
            (id, NOW - 2),
            (id, NOW),
            (other, NOW),
            (id, NOW),
            (id, NOW - 1),
        ] {
            log_read(&storage, assistant_id, at, 1).await;
        }

        let all = page(&storage, None, None, 10).await;
        let times: Vec<i64> = all.iter().map(|&(at, _)| at).collect();
        assert_eq!(times, [NOW, NOW, NOW, NOW - 1, NOW - 2]);
        assert!(
            all[0].1 > all[1].1 && all[1].1 > all[2].1,
            "a tie on the time goes newest id first: {all:?}"
        );

        let first = page(&storage, None, None, 2).await;
        let rest = page(&storage, None, Some(first[1]), 10).await;
        assert_eq!(
            [first, rest].concat(),
            all,
            "the cursor neither skips nor repeats an entry"
        );

        let mine = storage.read_log_page(Some(id), None, 10).await.unwrap();
        assert!(mine.iter().all(|e| e.assistant_id == id));
        let mine_all = page(&storage, Some(id), None, 10).await;
        let expected: Vec<(i64, i64)> = all
            .iter()
            .copied()
            .filter(|&(_, entry)| mine.iter().any(|e| e.id == entry))
            .collect();
        assert_eq!(mine_all.len(), 4);
        assert_eq!(
            mine_all, expected,
            "one assistant's page is newest first too"
        );

        let mine_first = page(&storage, Some(id), None, 1).await;
        let mine_rest = page(&storage, Some(id), Some(mine_first[0]), 10).await;
        assert_eq!(
            [mine_first, mine_rest].concat(),
            mine_all,
            "the cursor neither skips nor repeats one assistant's entry"
        );
    }

    #[tokio::test]
    async fn a_page_holds_at_most_200_entries() {
        let (_dir, storage) = open().await;
        let id = add(&storage, 1).await;
        storage
            .pool
            .get()
            .unwrap()
            .execute(
                "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 201)
                 INSERT INTO assist_reads (assistant_id, at, tool, result_count, tokens)
                 SELECT ?1, i, 'search', 0, 1 FROM n",
                [id],
            )
            .unwrap();
        let all = storage.read_log_page(None, None, u32::MAX).await.unwrap();
        assert_eq!(all.len(), 200);
        let mine = storage.read_log_page(Some(id), None, 1_000).await.unwrap();
        assert_eq!(mine.len(), 200);
        let few = storage.read_log_page(None, None, 5).await.unwrap();
        assert_eq!(few.len(), 5);
    }

    async fn times(storage: &Storage, assistant_id: i64) -> Vec<i64> {
        page(storage, Some(assistant_id), None, 200)
            .await
            .iter()
            .map(|&(at, _)| at)
            .collect()
    }

    #[tokio::test]
    async fn prune_uses_the_retention_cutoff() {
        let (_dir, storage) = open().await;
        storage.set_config("retention_days", "30").await.unwrap();
        let id = add(&storage, 1).await;
        log_read(&storage, id, NOW - 31 * DAY, 10).await;
        log_read(&storage, id, NOW - 29 * DAY, 10).await;
        let stats = storage
            .prune_assist(NOW, NOW - HOUR, i64::MAX)
            .await
            .unwrap();
        assert_eq!(
            stats,
            AssistPruneStats {
                entries: 1,
                assistant_ids: vec![]
            }
        );
        assert_eq!(times(&storage, id).await, [NOW - 29 * DAY]);
    }

    #[tokio::test]
    async fn prune_never_reaches_into_today_even_past_the_cutoff() {
        let (_dir, storage) = open().await;
        storage.set_config("retention_days", "1").await.unwrap();
        let id = add(&storage, 1).await;
        // A 25-hour day, as when daylight saving time ends.
        let day_start = NOW - 25 * HOUR;
        let before_cutoff_but_today = NOW - 24 * HOUR - HOUR / 2;
        log_read(&storage, id, day_start - 1, 10).await;
        log_read(&storage, id, day_start, 10).await;
        log_read(&storage, id, before_cutoff_but_today, 10).await;
        let stats = storage
            .prune_assist(NOW, day_start, i64::MAX)
            .await
            .unwrap();
        assert_eq!(
            stats,
            AssistPruneStats {
                entries: 1,
                assistant_ids: vec![]
            }
        );
        assert_eq!(
            times(&storage, id).await,
            [before_cutoff_but_today, day_start]
        );
    }

    #[tokio::test]
    async fn prune_does_nothing_when_retention_keeps_everything() {
        for value in ["0", "soon"] {
            let (_dir, storage) = open().await;
            let used = add(&storage, 1).await;
            log_read(&storage, used, NOW - 400 * DAY, 10).await;
            let removed = add(&storage, 2).await;
            assert!(
                storage
                    .remove_assistant(removed, NOW - 300 * DAY)
                    .await
                    .unwrap()
            );
            let changed = storage
                .pool
                .get()
                .unwrap()
                .execute(
                    "UPDATE config SET value = ?1 WHERE key = 'retention_days'",
                    params![value],
                )
                .unwrap();
            assert_eq!(changed, 1, "{value}");
            let stats = storage
                .prune_assist(NOW, NOW - HOUR, i64::MAX)
                .await
                .unwrap();
            assert_eq!(stats, AssistPruneStats::default(), "{value}");
            assert_eq!(times(&storage, used).await, [NOW - 400 * DAY], "{value}");
            assert_eq!(storage.load_assistants().await.unwrap().len(), 2, "{value}");
        }
    }

    #[tokio::test]
    async fn prune_takes_a_removed_assistant_only_once_its_entries_are_gone() {
        let (_dir, storage) = open().await;
        let gone = add(&storage, 1).await;
        log_read(&storage, gone, NOW - 40 * DAY, 10).await;
        assert!(
            storage
                .remove_assistant(gone, NOW - 35 * DAY)
                .await
                .unwrap()
        );
        let kept = add(&storage, 2).await;
        log_read(&storage, kept, NOW - 40 * DAY, 10).await;
        log_read(&storage, kept, NOW - 2 * DAY, 10).await;
        assert!(storage.remove_assistant(kept, NOW - DAY).await.unwrap());

        let stats = storage
            .prune_assist(NOW, NOW - HOUR, i64::MAX)
            .await
            .unwrap();

        assert_eq!(
            stats,
            AssistPruneStats {
                entries: 2,
                assistant_ids: vec![gone]
            }
        );
        let hashes: Vec<[u8; 32]> = storage
            .load_assistants()
            .await
            .unwrap()
            .iter()
            .map(|r| r.token_hash)
            .collect();
        assert_eq!(hashes, [[2; 32]]);
        assert_eq!(times(&storage, kept).await, [NOW - 2 * DAY]);
    }

    #[tokio::test]
    async fn prune_never_takes_an_assistant_on_the_list() {
        let (_dir, storage) = open().await;
        let unused = add(&storage, 1).await;
        let used = add(&storage, 2).await;
        log_read(&storage, used, NOW - 40 * DAY, 10).await;
        let stats = storage
            .prune_assist(NOW, NOW - HOUR, i64::MAX)
            .await
            .unwrap();
        assert_eq!(
            stats,
            AssistPruneStats {
                entries: 1,
                assistant_ids: vec![]
            }
        );
        let ids: Vec<i64> = storage
            .load_assistants()
            .await
            .unwrap()
            .iter()
            .map(|r| r.id)
            .collect();
        assert_eq!(ids, [unused, used]);
    }

    #[tokio::test]
    async fn prune_never_lets_a_new_assistant_reuse_a_pruned_id() {
        let (_dir, storage) = open().await;
        let gone = add(&storage, 1).await;
        assert!(storage.remove_assistant(gone, NOW - DAY).await.unwrap());
        let stats = storage
            .prune_assist(NOW, NOW - HOUR, i64::MAX)
            .await
            .unwrap();
        assert_eq!(
            stats,
            AssistPruneStats {
                entries: 0,
                assistant_ids: vec![gone]
            }
        );
        assert!(storage.load_assistants().await.unwrap().is_empty());
        let next = add(&storage, 2).await;
        assert_ne!(
            next, gone,
            "a pruned assistant's id is never given out again"
        );
    }

    #[tokio::test]
    async fn prune_returns_the_id_of_each_assistant_it_takes() {
        let (_dir, storage) = open().await;
        let first = add(&storage, 1).await;
        let used = add(&storage, 2).await;
        let last = add(&storage, 3).await;
        let listed = add(&storage, 4).await;
        log_read(&storage, used, NOW - 2 * DAY, 10).await;
        for id in [last, used, first] {
            assert!(storage.remove_assistant(id, NOW - DAY).await.unwrap());
        }

        let stats = storage
            .prune_assist(NOW, NOW - HOUR, i64::MAX)
            .await
            .unwrap();

        assert_eq!(stats.assistant_ids, [first, last], "in id order");
        let ids: Vec<i64> = storage
            .load_assistants()
            .await
            .unwrap()
            .iter()
            .map(|r| r.id)
            .collect();
        assert_eq!(ids, [used, listed]);
    }

    /// Writes one row straight into `assistants`, past the row functions.
    fn insert_raw(
        storage: &Storage,
        max_age_days: Option<i64>,
        screen: i64,
        audio: i64,
        allow_locked: i64,
    ) -> rusqlite::Result<usize> {
        storage.pool.get().unwrap().execute(
            "INSERT INTO assistants
             (name, token_hash, added_at, max_age_days, screen, audio, allow_locked)
             VALUES ('raw', randomblob(32), 1, ?1, ?2, ?3, ?4)",
            params![max_age_days, screen, audio, allow_locked],
        )
    }

    fn refused_by(result: rusqlite::Result<usize>, extended_code: i32) -> bool {
        matches!(result, Err(rusqlite::Error::SqliteFailure(e, _))
            if e.extended_code == extended_code)
    }

    #[tokio::test]
    async fn the_table_refuses_a_screen_flag_other_than_0_or_1() {
        let (_dir, storage) = open().await;
        let result = insert_raw(&storage, None, 2, 1, 0);
        assert!(refused_by(result, rusqlite::ffi::SQLITE_CONSTRAINT_CHECK));
    }

    #[tokio::test]
    async fn the_table_refuses_an_audio_flag_other_than_0_or_1() {
        let (_dir, storage) = open().await;
        let result = insert_raw(&storage, None, 1, -1, 0);
        assert!(refused_by(result, rusqlite::ffi::SQLITE_CONSTRAINT_CHECK));
    }

    #[tokio::test]
    async fn the_table_refuses_an_allow_locked_flag_other_than_0_or_1() {
        let (_dir, storage) = open().await;
        let result = insert_raw(&storage, None, 1, 1, 7);
        assert!(refused_by(result, rusqlite::ffi::SQLITE_CONSTRAINT_CHECK));
    }

    #[tokio::test]
    async fn the_table_refuses_a_max_age_below_1() {
        let (_dir, storage) = open().await;
        let result = insert_raw(&storage, Some(0), 1, 1, 0);
        assert!(refused_by(result, rusqlite::ffi::SQLITE_CONSTRAINT_CHECK));
        assert_eq!(insert_raw(&storage, Some(1), 1, 1, 0).unwrap(), 1);
        assert_eq!(insert_raw(&storage, Some(100_000), 0, 0, 1).unwrap(), 1);
    }

    #[tokio::test]
    async fn the_read_log_refuses_an_entry_for_an_unknown_assistant() {
        let (_dir, storage) = open().await;
        let result = storage.pool.get().unwrap().execute(
            "INSERT INTO assist_reads (assistant_id, at, tool, result_count, tokens)
             VALUES (999, 1, 'search', 0, 1)",
            [],
        );
        assert!(refused_by(
            result,
            rusqlite::ffi::SQLITE_CONSTRAINT_FOREIGNKEY
        ));
    }

    #[tokio::test]
    async fn the_table_refuses_a_max_age_past_u32() {
        let (_dir, storage) = open().await;
        let result = insert_raw(&storage, Some(i64::from(u32::MAX) + 1), 1, 1, 0);
        assert!(refused_by(result, rusqlite::ffi::SQLITE_CONSTRAINT_CHECK));
        assert_eq!(
            insert_raw(&storage, Some(i64::from(u32::MAX)), 1, 1, 0).unwrap(),
            1
        );
    }

    #[tokio::test]
    async fn the_table_refuses_a_token_hash_that_is_not_32_bytes() {
        let (_dir, storage) = open().await;
        let result = storage.pool.get().unwrap().execute(
            "INSERT INTO assistants (name, token_hash, added_at, screen, audio, allow_locked)
             VALUES ('raw', randomblob(31), 1, 1, 1, 0)",
            [],
        );
        assert!(refused_by(result, rusqlite::ffi::SQLITE_CONSTRAINT_CHECK));
    }

    /// Writes one entry straight into `assist_reads`, past `commit_read`.
    fn insert_read_raw(
        storage: &Storage,
        assistant_id: i64,
        result_count: i64,
        tokens: i64,
    ) -> rusqlite::Result<usize> {
        storage.pool.get().unwrap().execute(
            "INSERT INTO assist_reads (assistant_id, at, tool, result_count, tokens)
             VALUES (?1, 1, 'search', ?2, ?3)",
            params![assistant_id, result_count, tokens],
        )
    }

    #[tokio::test]
    async fn the_read_log_refuses_a_negative_result_count() {
        let (_dir, storage) = open().await;
        let id = add(&storage, 1).await;
        let result = insert_read_raw(&storage, id, -1, 1);
        assert!(refused_by(result, rusqlite::ffi::SQLITE_CONSTRAINT_CHECK));
        assert_eq!(insert_read_raw(&storage, id, 0, 0).unwrap(), 1);
    }

    #[tokio::test]
    async fn the_read_log_refuses_negative_tokens() {
        let (_dir, storage) = open().await;
        let id = add(&storage, 1).await;
        let result = insert_read_raw(&storage, id, 1, -1);
        assert!(refused_by(result, rusqlite::ffi::SQLITE_CONSTRAINT_CHECK));
    }

    #[tokio::test]
    async fn prune_assist_uses_trusted_now() {
        let (_dir, storage) = open().await;
        storage.set_config("retention_days", "30").await.unwrap();
        let id = add(&storage, 1).await;
        log_read(&storage, id, NOW - 40 * DAY, 10).await;
        log_read(&storage, id, NOW - 31 * DAY, 10).await;
        let stats = storage
            .prune_assist(NOW, NOW - HOUR, NOW - 2 * DAY)
            .await
            .unwrap();
        assert_eq!(stats.entries, 1);
        assert_eq!(times(&storage, id).await, [NOW - 31 * DAY]);
    }
}
