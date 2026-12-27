//! The assistant list in memory.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, PoisonError, RwLock, RwLockReadGuard};

use chronicle_storage::assistants::AssistantRow;
use chronicle_storage::{Storage, StorageError};

use super::clock::Clock;
use super::token::TokenHash;

/// An assistant expires this long after the latest of its add, renewal and last
/// use.
pub const EXPIRY_MS: i64 = 30 * 24 * 60 * 60 * 1000;
/// The text tokens one assistant may read in a day.
pub const DAILY_TOKENS: u64 = 500_000;
/// Reads aren't allowed when fewer than this many of the day's tokens are left.
pub const MIN_TOKENS_LEFT: u64 = 1_000;

/// What an assistant may read: the four limit fields of its row, as one value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Limits {
    /// How many days back it may read. `None` is everything Chronicle keeps.
    pub max_age_days: Option<u32>,
    /// Whether it may read screen text.
    pub screen: bool,
    /// Whether it may read transcripts.
    pub audio: bool,
    /// Whether it may read while the screen is locked.
    pub allow_locked: bool,
}

impl Limits {
    pub fn of(row: &AssistantRow) -> Self {
        Self {
            max_age_days: row.max_age_days,
            screen: row.screen,
            audio: row.audio,
            allow_locked: row.allow_locked,
        }
    }
}

/// One assistant in the map: its row and today's use.
#[derive(Clone)]
pub struct Entry {
    pub row: AssistantRow,
    /// The local midnight that `tokens_today` counts from.
    pub day_start_ms: i64,
    /// The read log's tokens since `day_start_ms`.
    pub tokens_today: u64,
}

impl Entry {
    pub fn expires_at_ms(&self) -> i64 {
        let row = &self.row;
        let latest = [row.renewed_at_ms, row.last_used_at_ms]
            .into_iter()
            .flatten()
            .fold(row.added_at_ms, i64::max);
        latest.saturating_add(EXPIRY_MS)
    }

    pub fn is_expired(&self, now_ms: i64) -> bool {
        now_ms >= self.expires_at_ms()
    }

    pub fn on_list(&self) -> bool {
        self.row.removed_at_ms.is_none()
    }

    /// Today's use as the map holds it. It is 0 for a day the map hasn't
    /// counted.
    pub fn tokens_on(&self, day_start_ms: i64) -> u64 {
        if self.day_start_ms == day_start_ms {
            self.tokens_today
        } else {
            0
        }
    }

    /// The day's tokens left, from the map.
    pub fn tokens_left(&self, day_start_ms: i64) -> u64 {
        DAILY_TOKENS.saturating_sub(self.tokens_on(day_start_ms))
    }
}

/// The map from token hash to assistant, removed assistants included. Every
/// change to assistants or the read log runs under [`Registry::write`].
pub struct Registry {
    map: RwLock<HashMap<TokenHash, Entry>>,
    write: tokio::sync::Mutex<()>,
    storage: Arc<Storage>,
    clock: Arc<dyn Clock>,
    /// False while the list couldn't be loaded from the database.
    loaded: AtomicBool,
}

impl Registry {
    /// Load every stored assistant, and sum today's use of those on the list.
    pub async fn load(
        storage: Arc<Storage>,
        clock: Arc<dyn Clock>,
    ) -> Result<Arc<Self>, StorageError> {
        let day_start_ms = clock.day_start_ms(clock.now_ms());
        let mut map = HashMap::new();
        for row in storage.load_assistants().await? {
            let tokens_today = if row.removed_at_ms.is_none() {
                storage.read_tokens_since(row.id, day_start_ms).await?
            } else {
                0
            };
            map.insert(
                TokenHash(row.token_hash),
                Entry {
                    row,
                    day_start_ms,
                    tokens_today,
                },
            );
        }
        Ok(Arc::new(Self {
            map: RwLock::new(map),
            write: tokio::sync::Mutex::new(()),
            storage,
            clock,
            loaded: AtomicBool::new(true),
        }))
    }

    /// Load the list as `load` does. If that fails, log it and return an empty
    /// list that isn't loaded, so the daemon runs on without assistants.
    #[expect(clippy::disallowed_macros, reason = "once per start")]
    pub async fn open(storage: Arc<Storage>, clock: Arc<dyn Clock>) -> Arc<Self> {
        match Self::load(Arc::clone(&storage), Arc::clone(&clock)).await {
            Ok(registry) => registry,
            Err(e) => {
                let why = e.for_log();
                log::warn!("the assistant list did not load, so assist.sock stays closed: {why}");
                Arc::new(Self {
                    map: RwLock::new(HashMap::new()),
                    write: tokio::sync::Mutex::new(()),
                    storage,
                    clock,
                    loaded: AtomicBool::new(false),
                })
            }
        }
    }

    /// Load the list from the database when it isn't loaded. `guard` must be
    /// this registry's write lock, so `loaded` turns true only under it.
    pub async fn load_again(
        &self,
        guard: &tokio::sync::MutexGuard<'_, ()>,
    ) -> Result<(), StorageError> {
        if self.is_loaded() {
            return Ok(());
        }
        let fresh = Self::load(Arc::clone(&self.storage), Arc::clone(&self.clock)).await?;
        let mut fresh_map = fresh.map.write().unwrap_or_else(PoisonError::into_inner);
        let loaded = std::mem::take(&mut *fresh_map);
        drop(fresh_map);
        self.publish(guard, |map| *map = loaded);
        self.loaded.store(true, Ordering::SeqCst);
        Ok(())
    }

    /// False after a failed load at startup, until `load_again` loads the list.
    pub fn is_loaded(&self) -> bool {
        self.loaded.load(Ordering::SeqCst)
    }

    pub fn lookup(&self, hash: &TokenHash) -> Option<Entry> {
        self.read_map().get(hash).cloned()
    }

    pub fn by_id(&self, id: i64) -> Option<Entry> {
        self.read_map()
            .values()
            .find(|entry| entry.row.id == id)
            .cloned()
    }

    /// The assistants that aren't removed.
    pub fn list_len(&self) -> usize {
        self.read_map()
            .values()
            .filter(|entry| entry.on_list())
            .count()
    }

    /// Every entry on the list, by id.
    pub fn listed(&self) -> Vec<Entry> {
        let map = self.read_map();
        let mut entries: Vec<Entry> = map.values().filter(|e| e.on_list()).cloned().collect();
        entries.sort_by_key(|e| e.row.id);
        entries
    }

    /// The one write lock: save to the database, publish to the map, then
    /// release.
    pub async fn write(&self) -> tokio::sync::MutexGuard<'_, ()> {
        self.write.lock().await
    }

    /// Change the map. `guard` must be this registry's write lock. `f` runs
    /// under the map's own lock, so it must not call back into the registry.
    pub fn publish(
        &self,
        guard: &tokio::sync::MutexGuard<'_, ()>,
        f: impl FnOnce(&mut HashMap<TokenHash, Entry>),
    ) {
        assert!(
            std::ptr::eq(tokio::sync::MutexGuard::mutex(guard), &self.write),
            "publish needs this registry's write lock"
        );
        f(&mut self.map.write().unwrap_or_else(PoisonError::into_inner));
    }

    /// Today's use of assistant `id`. When the day start has changed since the
    /// map counted it, the read log is summed again under the write lock.
    pub async fn tokens_today(&self, id: i64) -> Result<u64, StorageError> {
        let day_start_ms = self.clock.day_start_ms(self.clock.now_ms());
        match self.by_id(id) {
            None => return Ok(0),
            Some(entry) if entry.day_start_ms == day_start_ms => return Ok(entry.tokens_today),
            Some(_) => {}
        }
        let guard = self.write().await;
        if let Some(entry) = self.by_id(id)
            && entry.day_start_ms == day_start_ms
        {
            return Ok(entry.tokens_today);
        }
        let tokens = self.storage.read_tokens_since(id, day_start_ms).await?;
        self.publish(&guard, |map| {
            if let Some(entry) = map.values_mut().find(|entry| entry.row.id == id) {
                entry.day_start_ms = day_start_ms;
                entry.tokens_today = tokens;
            }
        });
        Ok(tokens)
    }

    pub fn clock(&self) -> &dyn Clock {
        self.clock.as_ref()
    }

    pub fn storage(&self) -> &Arc<Storage> {
        &self.storage
    }

    fn read_map(&self) -> RwLockReadGuard<'_, HashMap<TokenHash, Entry>> {
        self.map.read().unwrap_or_else(PoisonError::into_inner)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    use crate::assist::clock::TestClock;
    use crate::assist::testing::{self, ALL, DAY_MS, HOUR_MS, MIDNIGHT_MS, NOON_MS, TestToken};
    use crate::assist::token::hash_presented;

    fn entry(renewed: Option<i64>, used: Option<i64>) -> Entry {
        Entry {
            row: AssistantRow {
                id: 1,
                name: "A".to_string(),
                token_hash: [0; 32],
                added_at_ms: NOON_MS,
                renewed_at_ms: renewed,
                last_used_at_ms: used,
                removed_at_ms: None,
                max_age_days: ALL.max_age_days,
                screen: ALL.screen,
                audio: ALL.audio,
                allow_locked: ALL.allow_locked,
            },
            day_start_ms: MIDNIGHT_MS,
            tokens_today: 0,
        }
    }

    #[tokio::test]
    async fn the_map_holds_removed_assistants_and_the_list_does_not() {
        let dir = tempfile::tempdir().unwrap();
        let storage = testing::open_storage(dir.path()).await;
        let (kept, kept_token) = testing::add(&storage, "Kept", NOON_MS, ALL).await;
        let (gone, gone_token) = testing::add(&storage, "Gone", NOON_MS, ALL).await;
        assert!(storage.remove_assistant(gone, NOON_MS + 1).await.unwrap());

        let registry = Registry::load(
            Arc::clone(&storage),
            Arc::new(TestClock::new(NOON_MS + 2, 0)),
        )
        .await
        .unwrap();

        assert_eq!(registry.list_len(), 1);
        assert!(registry.lookup(&kept_token.hash()).unwrap().on_list());
        let removed = registry
            .lookup(&gone_token.hash())
            .expect("a removed assistant stays in the map");
        assert!(!removed.on_list());
        assert_eq!(registry.by_id(kept).unwrap().row.id, kept);
        assert_eq!(registry.by_id(gone).unwrap().row.id, gone);
        assert!(registry.lookup(&hash_presented("chra_unknown")).is_none());
    }

    #[test]
    fn expiry_counts_30_days_from_the_latest_of_added_renewed_and_used() {
        assert_eq!(EXPIRY_MS, 30 * DAY_MS);
        let added = entry(None, None);
        assert_eq!(added.expires_at_ms(), NOON_MS + EXPIRY_MS);
        assert!(!added.is_expired(NOON_MS + EXPIRY_MS - 1));
        assert!(added.is_expired(NOON_MS + EXPIRY_MS));
        assert_eq!(
            entry(Some(NOON_MS + DAY_MS), None).expires_at_ms(),
            NOON_MS + DAY_MS + EXPIRY_MS
        );
        assert_eq!(
            entry(Some(NOON_MS + DAY_MS), Some(NOON_MS + 5 * DAY_MS)).expires_at_ms(),
            NOON_MS + 5 * DAY_MS + EXPIRY_MS
        );
        assert_eq!(
            entry(Some(NOON_MS + 5 * DAY_MS), Some(NOON_MS + DAY_MS)).expires_at_ms(),
            NOON_MS + 5 * DAY_MS + EXPIRY_MS
        );
    }

    #[test]
    fn the_cache_counts_only_for_its_own_day() {
        assert_eq!((DAILY_TOKENS, MIN_TOKENS_LEFT), (500_000, 1_000));
        let mut cached = entry(None, None);
        cached.tokens_today = 400_000;
        assert_eq!(cached.tokens_on(MIDNIGHT_MS), 400_000);
        assert_eq!(cached.tokens_left(MIDNIGHT_MS), 100_000);
        assert_eq!(cached.tokens_on(MIDNIGHT_MS + DAY_MS), 0);
        assert_eq!(cached.tokens_left(MIDNIGHT_MS + DAY_MS), DAILY_TOKENS);
        cached.tokens_today = 600_000;
        assert_eq!(cached.tokens_left(MIDNIGHT_MS), 0);
    }

    #[tokio::test]
    async fn load_sums_today_from_the_read_log() {
        let dir = tempfile::tempdir().unwrap();
        let storage = testing::open_storage(dir.path()).await;
        let (id, _) = testing::add(&storage, "A", NOON_MS - 2 * DAY_MS, ALL).await;
        testing::log_read(&storage, id, MIDNIGHT_MS - HOUR_MS, 300).await;
        testing::log_read(&storage, id, MIDNIGHT_MS + HOUR_MS, 200).await;

        let registry = Registry::load(Arc::clone(&storage), Arc::new(TestClock::new(NOON_MS, 0)))
            .await
            .unwrap();

        let loaded = registry.by_id(id).unwrap();
        assert_eq!(
            (loaded.day_start_ms, loaded.tokens_today),
            (MIDNIGHT_MS, 200)
        );
    }

    /// Renaming the table makes every read of it fail, as a damaged database
    /// would.
    #[tokio::test]
    async fn open_runs_on_with_an_empty_list_when_the_load_fails() {
        let dir = tempfile::tempdir().unwrap();
        let storage = testing::open_storage(dir.path()).await;
        let (_, token) = testing::add(&storage, "A", NOON_MS, ALL).await;
        let db = rusqlite::Connection::open(dir.path().join("chronicle.db")).unwrap();
        db.execute_batch("ALTER TABLE assistants RENAME TO assistants_hidden")
            .unwrap();

        let clock = Arc::new(TestClock::new(NOON_MS, 0));
        let registry = Registry::open(Arc::clone(&storage), clock.clone()).await;

        assert!(!registry.is_loaded());
        assert_eq!(registry.list_len(), 0);
        assert!(registry.lookup(&token.hash()).is_none());

        db.execute_batch("ALTER TABLE assistants_hidden RENAME TO assistants")
            .unwrap();
        let registry = Registry::open(storage, clock).await;
        assert!(registry.is_loaded());
        assert_eq!(registry.list_len(), 1);
    }

    #[tokio::test]
    async fn tokens_today_keeps_the_cache_within_a_day() {
        let dir = tempfile::tempdir().unwrap();
        let storage = testing::open_storage(dir.path()).await;
        let (id, _) = testing::add(&storage, "A", NOON_MS - DAY_MS, ALL).await;
        let registry = Registry::load(Arc::clone(&storage), Arc::new(TestClock::new(NOON_MS, 0)))
            .await
            .unwrap();
        testing::log_read(&storage, id, NOON_MS + 1, 500).await;

        assert_eq!(
            registry.tokens_today(id).await.unwrap(),
            0,
            "the same day reads the map, not the database"
        );
    }

    #[tokio::test]
    async fn tokens_today_sums_again_after_midnight() {
        let dir = tempfile::tempdir().unwrap();
        let storage = testing::open_storage(dir.path()).await;
        let (id, _) = testing::add(&storage, "A", NOON_MS - DAY_MS, ALL).await;
        let clock = Arc::new(TestClock::new(NOON_MS, 0));
        let registry = Registry::load(Arc::clone(&storage), clock.clone())
            .await
            .unwrap();
        testing::log_read(&storage, id, MIDNIGHT_MS + DAY_MS + HOUR_MS, 700).await;

        clock.set_now_ms(MIDNIGHT_MS + DAY_MS + 2 * HOUR_MS);

        assert_eq!(registry.tokens_today(id).await.unwrap(), 700);
        let cached = registry.by_id(id).unwrap();
        assert_eq!(
            (cached.day_start_ms, cached.tokens_today),
            (MIDNIGHT_MS + DAY_MS, 700)
        );
    }

    #[tokio::test]
    async fn tokens_today_sums_again_after_a_time_zone_change() {
        let dir = tempfile::tempdir().unwrap();
        let storage = testing::open_storage(dir.path()).await;
        let (id, _) = testing::add(&storage, "A", MIDNIGHT_MS - 2 * DAY_MS, ALL).await;
        testing::log_read(&storage, id, MIDNIGHT_MS - HOUR_MS, 300).await;
        testing::log_read(&storage, id, MIDNIGHT_MS + HOUR_MS, 200).await;
        let clock = Arc::new(TestClock::new(MIDNIGHT_MS + 3 * HOUR_MS, 0));
        let registry = Registry::load(Arc::clone(&storage), clock.clone())
            .await
            .unwrap();
        assert_eq!(registry.tokens_today(id).await.unwrap(), 200);

        // 03:00 UTC is 22:00 the day before at UTC-5, whose day began at 05:00 UTC.
        clock.set_utc_offset_secs(-5 * 3600);

        assert_eq!(registry.tokens_today(id).await.unwrap(), 500);
        assert_eq!(
            registry.by_id(id).unwrap().day_start_ms,
            MIDNIGHT_MS - 19 * HOUR_MS
        );
    }

    #[tokio::test(start_paused = true)]
    async fn tokens_today_waits_for_the_write_lock_to_sum_again() {
        let dir = tempfile::tempdir().unwrap();
        let storage = testing::open_storage(dir.path()).await;
        let (id, _) = testing::add(&storage, "A", NOON_MS - DAY_MS, ALL).await;
        let clock = Arc::new(TestClock::new(NOON_MS, 0));
        let registry = Registry::load(Arc::clone(&storage), clock.clone())
            .await
            .unwrap();
        clock.set_now_ms(NOON_MS + DAY_MS);

        let held = registry.write().await;
        let sum = tokio::spawn({
            let registry = Arc::clone(&registry);
            async move { registry.tokens_today(id).await }
        });
        // A database call holds the paused clock still, so a sum that skipped
        // the lock would finish before this sleep ends.
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert!(
            !sum.is_finished(),
            "the new day is summed under the write lock"
        );
        // A sum taken before the lock would miss this use.
        testing::log_read(&storage, id, NOON_MS + DAY_MS, 300).await;
        drop(held);

        assert_eq!(sum.await.unwrap().unwrap(), 300);
    }

    #[tokio::test]
    async fn publish_changes_what_lookups_see() {
        let dir = tempfile::tempdir().unwrap();
        let storage = testing::open_storage(dir.path()).await;
        let registry = Registry::load(Arc::clone(&storage), Arc::new(TestClock::new(NOON_MS, 0)))
            .await
            .unwrap();
        assert_eq!(registry.list_len(), 0);
        let token = TestToken::generate();

        let guard = registry.write().await;
        registry.publish(&guard, |map| {
            let mut added = entry(None, None);
            added.row.token_hash = token.hash().0;
            map.insert(token.hash(), added);
        });
        drop(guard);

        assert_eq!(registry.list_len(), 1);
        assert_eq!(registry.lookup(&token.hash()).unwrap().row.id, 1);
        assert!(std::ptr::eq(registry.storage().as_ref(), storage.as_ref()));
    }

    #[tokio::test]
    #[should_panic(expected = "publish needs this registry's write lock")]
    async fn publish_refuses_another_registrys_lock() {
        let dir = tempfile::tempdir().unwrap();
        let storage = testing::open_storage(dir.path()).await;
        let registry = Registry::load(storage, Arc::new(TestClock::new(NOON_MS, 0)))
            .await
            .unwrap();
        let other = tokio::sync::Mutex::new(());
        let guard = other.lock().await;
        registry.publish(&guard, |map| map.clear());
    }

    #[tokio::test]
    async fn listed_holds_only_the_assistants_on_the_list() {
        let dir = tempfile::tempdir().unwrap();
        let storage = Arc::new(
            chronicle_storage::Storage::open(chronicle_storage::StorageConfig {
                base_dir: dir.path().to_path_buf(),
                pool_size: 1,
            })
            .await
            .unwrap(),
        );
        let second = storage
            .insert_assistant("Second", [2; 32], 10, None, true, true, false)
            .await
            .unwrap();
        let first = storage
            .insert_assistant("First", [1; 32], 10, None, true, true, false)
            .await
            .unwrap();
        let gone = storage
            .insert_assistant("Gone", [3; 32], 10, None, true, true, false)
            .await
            .unwrap();
        assert!(storage.remove_assistant(gone, 20).await.unwrap());
        let clock: Arc<dyn crate::assist::clock::Clock> =
            Arc::new(crate::assist::clock::TestClock::new(30, 0));
        let registry = Registry::load(storage, clock).await.unwrap();

        let ids: Vec<i64> = registry.listed().iter().map(|e| e.row.id).collect();
        assert_eq!(ids, [second, first], "by id, and a removed one is left out");
        assert!(
            registry.by_id(gone).is_some(),
            "the map still holds the removed one"
        );
    }
}
