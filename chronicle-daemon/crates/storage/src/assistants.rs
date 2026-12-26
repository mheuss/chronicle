//! Rows of `assistants` and `assist_reads` (migration 007). Times are clock
//! milliseconds.

use rusqlite::{Connection, params};

use crate::error::Result;

/// One row of `assistants`. No `Debug`, because it holds the name. Storage
/// does not check the limits.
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
                .set_assistant_limits(a, Some(2), false, true, false)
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
            (Some(2), false, true, false),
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
}
