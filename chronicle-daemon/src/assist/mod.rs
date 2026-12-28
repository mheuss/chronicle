//! The daemon's code for the assistant socket.

pub mod clock;
pub mod layer;
pub mod protocol;
pub mod reads;
pub mod registry;
pub mod socket;
pub mod token;

#[cfg(test)]
mod stub;

/// Fixtures for the assistant modules' tests.
#[cfg(test)]
pub(crate) mod testing {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU64, Ordering};

    use chronicle_storage::assistants::{CommitOutcome, NewReadLogEntry};
    use chronicle_storage::{Storage, StorageConfig};

    use super::registry::Limits;
    use super::token::{TokenHash, hash_presented};

    /// 2026-12-25T12:00:00Z.
    pub(crate) const NOON_MS: i64 = 1_798_200_000_000;
    /// 2026-12-25T00:00:00Z.
    pub(crate) const MIDNIGHT_MS: i64 = 1_798_156_800_000;
    pub(crate) const HOUR_MS: i64 = 3_600_000;
    pub(crate) const DAY_MS: i64 = 24 * HOUR_MS;
    pub(crate) const ALL: Limits = Limits {
        max_age_days: None,
        screen: true,
        audio: true,
        allow_locked: false,
    };

    /// A test token in the real form: `chra_` and 43 characters. A counter
    /// stands in for the random bytes.
    pub(crate) struct TestToken(String);

    impl TestToken {
        pub(crate) fn generate() -> Self {
            static NEXT: AtomicU64 = AtomicU64::new(0);
            Self(format!("chra_{:043}", NEXT.fetch_add(1, Ordering::Relaxed)))
        }

        pub(crate) fn as_str(&self) -> &str {
            &self.0
        }

        pub(crate) fn hash(&self) -> TokenHash {
            hash_presented(&self.0)
        }
    }

    pub(crate) async fn open_storage(dir: &std::path::Path) -> Arc<Storage> {
        Arc::new(
            Storage::open(StorageConfig {
                base_dir: dir.to_path_buf(),
                pool_size: 2,
            })
            .await
            .unwrap(),
        )
    }

    pub(crate) async fn add(
        storage: &Storage,
        name: &str,
        added_at_ms: i64,
        limits: Limits,
    ) -> (i64, TestToken) {
        let token = TestToken::generate();
        let Limits {
            max_age_days,
            screen,
            audio,
            allow_locked,
        } = limits;
        let id = storage
            .insert_assistant(
                name,
                token.hash().0,
                added_at_ms,
                max_age_days,
                screen,
                audio,
                allow_locked,
            )
            .await
            .unwrap();
        (id, token)
    }

    /// Log a served read of `tokens` at `at_ms`, as a read's commit does.
    pub(crate) async fn log_read(storage: &Storage, assistant_id: i64, at_ms: i64, tokens: u32) {
        let entry = NewReadLogEntry {
            assistant_id,
            at_ms,
            tool: "test".to_string(),
            query: None,
            result_count: 0,
            from_ms: None,
            to_ms: None,
            tokens,
        };
        assert_eq!(
            storage.commit_read(entry).await.unwrap(),
            CommitOutcome::Committed
        );
    }
}
