//! `assist.sock`'s line protocol: the token hello and the requests.

use std::collections::HashMap;
use std::sync::{Arc, PoisonError};
use std::time::Duration;

use chronicle_ipc::assist::{AssistErrorCode, AssistHello, AssistReply, AssistRequest, WhoamiData};
use chronicle_ipc::{HelloAck, HelloTag, HelloVerdict, LineProtocol, LogLimiter};
use serde_json::error::Category;

use super::registry::{Entry, Limits, MIN_TOKENS_LEFT, Registry};
use super::token::hash_presented;
use crate::session_lock::LockReading;

/// Reads the screen lock state. Tests pass their own.
pub type LockProbe = Arc<dyn Fn() -> LockReading + Send + Sync>;

/// The protocol of `assist.sock`. A connection's peer is its assistant's id.
pub struct AssistProtocol {
    registry: Arc<Registry>,
    lock: LockProbe,
    /// Holds the bad-request warning to one line a second, across connections.
    warn_log: LogLimiter,
    /// Holds each assistant's accepted-hello line to one a second, so one
    /// assistant's hellos never hide another's.
    hello_log: std::sync::Mutex<HashMap<i64, LogLimiter>>,
}

impl AssistProtocol {
    pub fn new(registry: Arc<Registry>, lock: LockProbe) -> Self {
        Self {
            registry,
            lock,
            warn_log: LogLimiter::new(),
            hello_log: std::sync::Mutex::new(HashMap::new()),
        }
    }

    /// Whether assistant `id`'s accepted hello may be logged, at `elapsed` on
    /// its limiter's clock, or now.
    fn hello_log_allows(&self, id: i64, elapsed: Option<Duration>) -> bool {
        let mut logs = self
            .hello_log
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let limit = logs.entry(id).or_default();
        limit.allow(elapsed.unwrap_or_else(|| limit.elapsed()))
    }

    fn reply(&self, id: i64, line: &[u8]) -> Vec<u8> {
        match parse_request(line) {
            Ok(AssistRequest::Whoami) => self.whoami(id).to_line(),
            Err(class) => {
                warn_limited(
                    &self.warn_log,
                    format_args!(
                        "assist.sock: assistant {id} sent a request that failed to parse: {class}"
                    ),
                );
                AssistReply::error(AssistErrorCode::BadRequest).to_line()
            }
        }
    }

    /// The name, limits, tokens left, expiry and whether reads may run now,
    /// from the map, the clock and the lock probe, with no database read. It
    /// writes nothing and doesn't count as use.
    fn whoami(&self, id: i64) -> AssistReply {
        let Some(entry) = self.registry.by_id(id).filter(Entry::on_list) else {
            return AssistReply::error(AssistErrorCode::Removed);
        };
        let clock = self.registry.clock();
        let now_ms = clock.now_ms();
        let left = entry.tokens_left(clock.day_start_ms(now_ms));
        let limits = Limits::of(&entry.row);
        let lock_allows = limits.allow_locked || (self.lock)() == LockReading::Unlocked;
        let reads_allowed_now = !entry.is_expired(now_ms) && lock_allows && left >= MIN_TOKENS_LEFT;
        let expires_at_ms = entry.expires_at_ms();
        AssistReply::Whoami {
            ok: true,
            data: WhoamiData {
                id,
                name: entry.row.name,
                max_age_days: limits.max_age_days,
                screen: limits.screen,
                audio: limits.audio,
                allow_locked: limits.allow_locked,
                tokens_left_today: u32::try_from(left).unwrap_or(u32::MAX),
                expires_at_ms,
                reads_allowed_now,
            },
        }
    }
}

impl LineProtocol for AssistProtocol {
    type Peer = i64;

    const SOCKET: &'static str = super::socket::ASSIST_SOCKET_NAME;

    /// One SHA-256 and one map lookup. An expired assistant passes. An accepted
    /// hello logs only the assistant's id, at most once a second for each
    /// assistant.
    fn hello(&self, line: &[u8]) -> HelloVerdict<i64> {
        let hello = match parse_hello(line) {
            Ok(hello) => hello,
            Err(class) => return refuse(AssistErrorCode::Unauthorized, class),
        };
        match self.registry.lookup(&hash_presented(&hello.token)) {
            None => refuse(AssistErrorCode::Unauthorized, "unknown_token"),
            Some(entry) if !entry.on_list() => refuse(AssistErrorCode::Removed, "removed"),
            Some(entry) => {
                if self.hello_log_allows(entry.row.id, None) {
                    #[expect(
                        clippy::disallowed_macros,
                        reason = "one a second per assistant, limited by LogLimiter (CHR-261)"
                    )]
                    {
                        log::info!("assist.sock: hello accepted for assistant {}", entry.row.id);
                    }
                }
                HelloVerdict::Accept {
                    peer: entry.row.id,
                    ack: ack_line(),
                }
            }
        }
    }

    fn handle_line(&self, peer: &Self::Peer, line: &[u8]) -> impl Future<Output = Vec<u8>> + Send {
        std::future::ready(self.reply(*peer, line))
    }

    fn too_many(&self) -> Vec<u8> {
        AssistReply::error(AssistErrorCode::TooManyConnections).to_line()
    }

    fn too_large(&self) -> Vec<u8> {
        AssistReply::error(AssistErrorCode::RequestTooLarge).to_line()
    }
}

/// Refuse a hello with `code`'s reply, logging the fixed `reason`.
fn refuse(code: AssistErrorCode, reason: &'static str) -> HelloVerdict<i64> {
    HelloVerdict::Reject {
        reply: Some(AssistReply::error(code).to_line()),
        reason,
    }
}

fn ack_line() -> Vec<u8> {
    serde_json::to_vec(&HelloAck {
        kind: HelloTag::Hello,
        ok: true,
    })
    .unwrap_or_default()
}

/// The hello, or the fixed class of why it isn't one. A class never holds the
/// line's text or the parser's message.
fn parse_hello(line: &[u8]) -> Result<AssistHello, &'static str> {
    let text = std::str::from_utf8(line).map_err(|_| "bad_utf8")?;
    serde_json::from_str(text.trim()).map_err(|e| match e.classify() {
        Category::Data => "not_a_hello",
        _ => "bad_json",
    })
}

/// The request, or the fixed class of why it doesn't parse. A class never holds
/// the line's text or the parser's message.
fn parse_request(line: &[u8]) -> Result<AssistRequest, &'static str> {
    let text = std::str::from_utf8(line).map_err(|_| "bad_utf8")?;
    serde_json::from_str(text.trim()).map_err(|e| match e.classify() {
        Category::Data => "unknown_request",
        _ => "bad_json",
    })
}

/// Logs `line` as a warning, at most once a second for `limit`.
pub(super) fn warn_limited(limit: &LogLimiter, line: std::fmt::Arguments<'_>) {
    warn_limited_at(limit, limit.elapsed(), line);
}

/// [`warn_limited`] at `elapsed` on the limiter's clock. True when it logged.
#[expect(
    clippy::disallowed_macros,
    reason = "logs only when its LogLimiter allows, at most one a second (CHR-261)"
)]
fn warn_limited_at(limit: &LogLimiter, elapsed: Duration, line: std::fmt::Arguments<'_>) -> bool {
    let logged = limit.allow(elapsed);
    if logged {
        log::warn!("{line}");
    }
    logged
}

#[cfg(test)]
mod tests {
    use super::*;

    use chronicle_storage::Storage;

    use crate::assist::clock::TestClock;
    use crate::assist::registry::{DAILY_TOKENS, EXPIRY_MS};
    use crate::assist::testing::{self, ALL, DAY_MS, HOUR_MS, NOON_MS, TestToken};

    /// One stored assistant, "Helper", added a day before the clock's noon.
    struct Fixture {
        _dir: tempfile::TempDir,
        storage: Arc<Storage>,
        clock: Arc<TestClock>,
        id: i64,
        token: TestToken,
    }

    async fn fixture(limits: Limits) -> Fixture {
        let dir = tempfile::tempdir().unwrap();
        let storage = testing::open_storage(dir.path()).await;
        let (id, token) = testing::add(&storage, "Helper", NOON_MS - DAY_MS, limits).await;
        Fixture {
            _dir: dir,
            storage,
            clock: Arc::new(TestClock::new(NOON_MS, 0)),
            id,
            token,
        }
    }

    impl Fixture {
        /// Load the registry now, and a protocol whose lock probe reads `reading`.
        async fn protocol(&self, reading: LockReading) -> (AssistProtocol, Arc<Registry>) {
            let registry = Registry::load(Arc::clone(&self.storage), self.clock.clone())
                .await
                .unwrap();
            let lock: LockProbe = Arc::new(move || reading);
            (AssistProtocol::new(Arc::clone(&registry), lock), registry)
        }
    }

    fn hello_line(token: &str) -> Vec<u8> {
        format!(r#"{{"type":"hello","token":"{token}"}}"#).into_bytes()
    }

    fn json(line: &[u8]) -> serde_json::Value {
        serde_json::from_slice(line).unwrap()
    }

    /// The code a refused hello replies with, and the reason it logs.
    fn refusal(verdict: HelloVerdict<i64>) -> (String, &'static str) {
        match verdict {
            HelloVerdict::Reject {
                reply: Some(reply),
                reason,
            } => (json(&reply)["code"].as_str().unwrap().to_string(), reason),
            HelloVerdict::Reject { reply: None, .. } => {
                panic!("a refusal on assist.sock carries a reply")
            }
            HelloVerdict::Accept { .. } => panic!("expected a refusal"),
        }
    }

    fn accepted(verdict: HelloVerdict<i64>) -> i64 {
        match verdict {
            HelloVerdict::Accept { peer, ack } => {
                assert_eq!(json(&ack), serde_json::json!({"type": "hello", "ok": true}));
                peer
            }
            HelloVerdict::Reject { reason, .. } => panic!("refused as {reason}"),
        }
    }

    async fn whoami(protocol: &AssistProtocol, id: i64) -> serde_json::Value {
        json(&protocol.handle_line(&id, br#"{"type":"whoami"}"#).await)
    }

    #[tokio::test]
    async fn a_known_token_is_accepted_as_its_assistant() {
        let f = fixture(ALL).await;
        let (protocol, _) = f.protocol(LockReading::Unlocked).await;
        assert_eq!(
            accepted(protocol.hello(&hello_line(f.token.as_str()))),
            f.id
        );
    }

    #[tokio::test]
    async fn an_unknown_token_or_a_line_that_is_no_hello_gets_unauthorized() {
        let f = fixture(ALL).await;
        let (protocol, _) = f.protocol(LockReading::Unlocked).await;
        let app_form = format!(r#"{{"type":"hello","secret":"{}"}}"#, f.token.as_str());
        for (line, reason) in [
            (hello_line("chra_not_a_real_token"), "unknown_token"),
            (app_form.into_bytes(), "not_a_hello"),
            (br#"{"type":"whoami"}"#.to_vec(), "not_a_hello"),
            (b"not json".to_vec(), "bad_json"),
            (Vec::new(), "bad_json"),
            (vec![0xff, 0xfe], "bad_utf8"),
        ] {
            assert_eq!(
                refusal(protocol.hello(&line)),
                ("unauthorized".to_string(), reason)
            );
        }
    }

    #[tokio::test]
    async fn a_removed_assistants_token_gets_removed() {
        let f = fixture(ALL).await;
        assert!(f.storage.remove_assistant(f.id, NOON_MS).await.unwrap());
        let (protocol, _) = f.protocol(LockReading::Unlocked).await;
        assert_eq!(
            refusal(protocol.hello(&hello_line(f.token.as_str()))),
            ("removed".to_string(), "removed")
        );
    }

    #[tokio::test]
    async fn an_expired_assistants_token_is_accepted() {
        let f = fixture(ALL).await;
        f.clock.set_now_ms(NOON_MS - DAY_MS + EXPIRY_MS + 1);
        let (protocol, _) = f.protocol(LockReading::Unlocked).await;
        let id = accepted(protocol.hello(&hello_line(f.token.as_str())));
        let reply = whoami(&protocol, id).await;
        assert_eq!(reply["ok"], true, "whoami answers an expired assistant");
        assert_eq!(reply["data"]["reads_allowed_now"], false);
    }

    #[tokio::test]
    async fn the_hello_reads_the_map_and_not_the_database() {
        let f = fixture(ALL).await;
        let (protocol, _) = f.protocol(LockReading::Unlocked).await;
        assert!(f.storage.remove_assistant(f.id, NOON_MS).await.unwrap());
        assert_eq!(
            accepted(protocol.hello(&hello_line(f.token.as_str()))),
            f.id,
            "nothing published the removal, so the map still lists it"
        );
    }

    #[tokio::test]
    async fn whoami_answers_the_name_limits_tokens_left_and_expiry() {
        let limits = Limits {
            max_age_days: Some(7),
            screen: true,
            audio: false,
            allow_locked: false,
        };
        let f = fixture(limits).await;
        testing::log_read(&f.storage, f.id, NOON_MS - HOUR_MS, 1_500).await;
        let (protocol, _) = f.protocol(LockReading::Unlocked).await;

        let line = protocol.handle_line(&f.id, br#"{"type":"whoami"}"#).await;

        assert!(
            !String::from_utf8_lossy(&line).contains(f.token.as_str()),
            "a reply never carries the token"
        );
        assert_eq!(
            json(&line),
            serde_json::json!({"type": "whoami", "ok": true, "data": {
                "id": f.id, "name": "Helper", "max_age_days": 7, "screen": true,
                "audio": false, "allow_locked": false,
                "tokens_left_today": DAILY_TOKENS - 1_500,
                "expires_at_ms": NOON_MS - HOUR_MS + EXPIRY_MS,
                "reads_allowed_now": true}})
        );
    }

    #[tokio::test]
    async fn whoami_reads_no_database_and_counts_as_no_use() {
        let f = fixture(ALL).await;
        let (protocol, registry) = f.protocol(LockReading::Unlocked).await;
        testing::log_read(&f.storage, f.id, NOON_MS, 9_000).await;
        let rows = f.storage.load_assistants().await.unwrap();
        let logged = f
            .storage
            .read_log_page(Some(f.id), None, 200)
            .await
            .unwrap()
            .len();
        let before = registry.by_id(f.id).unwrap().row;

        let reply = whoami(&protocol, f.id).await;

        assert_eq!(
            reply["data"]["tokens_left_today"], DAILY_TOKENS,
            "today's use comes from the map, which the direct write skipped"
        );
        assert!(
            registry.by_id(f.id).unwrap().row == before,
            "the map is unchanged"
        );
        assert!(
            f.storage.load_assistants().await.unwrap() == rows,
            "the rows are unchanged"
        );
        assert_eq!(
            f.storage
                .read_log_page(Some(f.id), None, 200)
                .await
                .unwrap()
                .len(),
            logged,
            "whoami logs no read"
        );
    }

    #[tokio::test]
    async fn whoami_answers_while_locked_and_says_whether_reads_may_run() {
        for (allow_locked, reading, allowed) in [
            (false, LockReading::Unlocked, true),
            (false, LockReading::Locked, false),
            (false, LockReading::Unavailable, false),
            (true, LockReading::Locked, true),
        ] {
            let f = fixture(Limits {
                allow_locked,
                ..ALL
            })
            .await;
            let (protocol, _) = f.protocol(reading).await;
            let reply = whoami(&protocol, f.id).await;
            assert_eq!(reply["ok"], true);
            assert_eq!(
                reply["data"]["reads_allowed_now"], allowed,
                "allow_locked {allow_locked}, {reading:?}"
            );
        }
    }

    #[tokio::test]
    async fn whoami_says_reads_wait_under_1000_tokens_left() {
        let f = fixture(ALL).await;
        testing::log_read(&f.storage, f.id, NOON_MS - HOUR_MS, 499_001).await;
        let (protocol, _) = f.protocol(LockReading::Unlocked).await;
        let reply = whoami(&protocol, f.id).await;
        assert_eq!(reply["data"]["tokens_left_today"], 999);
        assert_eq!(reply["data"]["reads_allowed_now"], false);
    }

    #[tokio::test]
    async fn a_removal_reaches_an_open_connection_at_its_next_request() {
        let f = fixture(ALL).await;
        let (protocol, registry) = f.protocol(LockReading::Unlocked).await;
        let id = accepted(protocol.hello(&hello_line(f.token.as_str())));

        let guard = registry.write().await;
        assert!(f.storage.remove_assistant(id, NOON_MS).await.unwrap());
        registry.publish(&guard, |map| {
            if let Some(entry) = map.get_mut(&f.token.hash()) {
                entry.row.removed_at_ms = Some(NOON_MS);
            }
        });
        drop(guard);

        assert_eq!(whoami(&protocol, id).await["code"], "removed");
    }

    /// An open connection keeps only its peer id, so `handle_line` with A's id
    /// stands for A's connection.
    #[tokio::test]
    async fn a_pruned_assistants_connection_never_passes_as_the_next_one() {
        use chronicle_storage::assistants::AssistPruneStats;

        use crate::assist::testing::MIDNIGHT_MS;
        use crate::retention_task::{CleanupOps, StorageCleanupOps};

        let f = fixture(ALL).await;
        let (a, a_token) = testing::add(&f.storage, "A", NOON_MS - DAY_MS, ALL).await;
        let (protocol, registry) = f.protocol(LockReading::Unlocked).await;
        let peer = accepted(protocol.hello(&hello_line(a_token.as_str())));
        assert_eq!(peer, a);

        let guard = registry.write().await;
        assert!(f.storage.remove_assistant(a, NOON_MS).await.unwrap());
        registry.publish(&guard, |map| {
            if let Some(entry) = map.get_mut(&a_token.hash()) {
                entry.row.removed_at_ms = Some(NOON_MS);
            }
        });
        drop(guard);
        let ops = StorageCleanupOps::new(Arc::clone(&f.storage), Arc::new(|| false))
            .with_assist(Arc::clone(&registry));
        assert_eq!(
            ops.prune_assist().await.unwrap().unwrap(),
            AssistPruneStats {
                entries: 0,
                assistant_ids: vec![a]
            }
        );
        assert!(registry.lookup(&a_token.hash()).is_none(), "A left the map");

        let (b, b_token) = testing::add(&f.storage, "B", NOON_MS, ALL).await;
        let rows = f.storage.load_assistants().await.unwrap();
        let row = rows.into_iter().find(|row| row.id == b).unwrap();
        let guard = registry.write().await;
        registry.publish(&guard, |map| {
            let entry = Entry {
                row,
                day_start_ms: MIDNIGHT_MS,
                tokens_today: 0,
            };
            map.insert(b_token.hash(), entry);
        });
        drop(guard);

        assert_ne!(b, a, "a pruned assistant's id is never given out again");
        assert_eq!(
            whoami(&protocol, peer).await["code"],
            "removed",
            "A's connection is never served as B"
        );
    }

    #[tokio::test]
    async fn a_request_that_fails_to_parse_gets_bad_request_and_a_fixed_class() {
        let f = fixture(ALL).await;
        let (protocol, _) = f.protocol(LockReading::Unlocked).await;
        let cases: [(&[u8], &str); 3] = [
            (
                br#"{"type":"read_everything","query":"my bank password"}"#,
                "unknown_request",
            ),
            (br#"{"type":"#, "bad_json"),
            (&[0xff, b'{'], "bad_utf8"),
        ];
        for (line, class) in cases {
            assert_eq!(parse_request(line).unwrap_err(), class);
            assert_eq!(
                json(&protocol.handle_line(&f.id, line).await)["code"],
                "bad_request"
            );
        }
    }

    #[tokio::test]
    async fn the_cap_and_line_limit_replies_carry_their_codes() {
        let f = fixture(ALL).await;
        let (protocol, _) = f.protocol(LockReading::Unlocked).await;
        assert_eq!(json(&protocol.too_many())["code"], "too_many_connections");
        assert_eq!(json(&protocol.too_large())["code"], "request_too_large");
    }

    #[tokio::test]
    async fn an_accepted_hello_logs_under_its_own_assistants_id() {
        let f = fixture(ALL).await;
        let (other, other_token) = testing::add(&f.storage, "Other", NOON_MS - DAY_MS, ALL).await;
        let (protocol, _) = f.protocol(LockReading::Unlocked).await;
        accepted(protocol.hello(&hello_line(f.token.as_str())));
        accepted(protocol.hello(&hello_line(other_token.as_str())));
        let mut ids: Vec<i64> = protocol.hello_log.lock().unwrap().keys().copied().collect();
        ids.sort_unstable();
        assert_eq!(ids, [f.id, other]);
    }

    #[tokio::test]
    async fn each_assistants_accepted_hello_logs_at_most_once_a_second() {
        let f = fixture(ALL).await;
        let (protocol, _) = f.protocol(LockReading::Unlocked).await;
        let at = |ms| Some(Duration::from_millis(ms));
        assert!(protocol.hello_log_allows(1, at(5_000)));
        assert!(
            !protocol.hello_log_allows(1, at(5_400)),
            "the same assistant 0.4 s later"
        );
        assert!(
            protocol.hello_log_allows(2, at(5_400)),
            "another assistant in the same second"
        );
        assert!(protocol.hello_log_allows(1, at(6_000)), "1 s later");
    }

    #[test]
    fn two_quick_warnings_log_once() {
        let limit = LogLimiter::new();
        let at = Duration::from_millis;
        assert!(warn_limited_at(&limit, at(5_000), format_args!("first")));
        assert!(
            !warn_limited_at(&limit, at(5_400), format_args!("second")),
            "0.4 s later"
        );
        assert!(
            warn_limited_at(&limit, at(6_000), format_args!("third")),
            "1 s later"
        );
    }
}
