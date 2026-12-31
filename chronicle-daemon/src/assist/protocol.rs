//! `assist.sock`'s line protocol: the token hello and the requests.

use std::collections::HashMap;
use std::sync::{Arc, PoisonError};
use std::time::Duration;

use chronicle_ipc::assist::{AssistErrorCode, AssistHello, AssistReply, AssistRequest, WhoamiData};
use chronicle_ipc::{
    CancellationToken, HelloAck, HelloTag, HelloVerdict, LineProtocol, LogLimiter,
};
use serde_json::error::Category;

use super::layer::{AssistRead, Layer};
use super::reads::{SearchRead, TextRead};
use super::registry::{Entry, Limits, MIN_TOKENS_LEFT, Registry};
use super::token::hash_presented;
use crate::session_lock::LockReading;

/// Reads the screen lock state. Tests pass their own.
pub type LockProbe = Arc<dyn Fn() -> LockReading + Send + Sync>;

/// What one request line asks for, from its one parse.
enum Routed {
    Read(Arc<dyn AssistRead>),
    Whoami,
    /// The fixed class of why the line didn't parse.
    Refused(&'static str),
}

/// The line that routes to a test's read.
#[cfg(test)]
const TEST_READ_LINE: &[u8] = br#"{"type":"stub_read"}"#;

/// The protocol of `assist.sock`. A connection's peer is its assistant's id.
pub struct AssistProtocol {
    registry: Arc<Registry>,
    lock: LockProbe,
    /// Holds the bad-request warning to one line a second, across connections.
    warn_log: LogLimiter,
    /// Holds each assistant's accepted-hello line to one a second, so one
    /// assistant's hellos never hide another's.
    hello_log: std::sync::Mutex<HashMap<i64, LogLimiter>>,
    /// Runs the reads, one at a time.
    layer: Arc<Layer>,
    /// One token for each assistant that has connected since it was last
    /// closed. Cancelling it closes that assistant's connections.
    closers: std::sync::Mutex<HashMap<i64, CancellationToken>>,
    #[cfg(test)]
    test_reads: std::sync::Mutex<HashMap<i64, Arc<dyn AssistRead>>>,
}

impl AssistProtocol {
    pub fn new(registry: Arc<Registry>, lock: LockProbe, layer: Arc<Layer>) -> Self {
        Self {
            registry,
            lock,
            warn_log: LogLimiter::new(),
            hello_log: std::sync::Mutex::new(HashMap::new()),
            layer,
            closers: std::sync::Mutex::new(HashMap::new()),
            #[cfg(test)]
            test_reads: std::sync::Mutex::default(),
        }
    }

    /// Close assistant `id`'s connections. A connection's running request
    /// finishes first.
    pub fn close(&self, id: i64) {
        let token = self
            .closers
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&id);
        if let Some(token) = token {
            token.cancel();
        }
    }

    /// The body of `peer_closer`. `between` runs after the token is taken and
    /// before the list is read, so a test can land a removal there.
    fn closer_for(&self, id: i64, between: impl FnOnce()) -> CancellationToken {
        let token = self
            .closers
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .entry(id)
            .or_default()
            .clone();
        between();
        if !self.registry.by_id(id).is_some_and(|e| e.on_list()) {
            self.close(id);
            token.cancel();
        }
        token
    }

    #[cfg(test)]
    fn holds_a_closer_for(&self, id: i64) -> bool {
        self.closers
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .contains_key(&id)
    }

    #[cfg(test)]
    fn test_read_for(&self, peer: i64, line: &[u8]) -> Option<Arc<dyn AssistRead>> {
        if line != TEST_READ_LINE {
            return None;
        }
        let reads = self
            .test_reads
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        reads.get(&peer).cloned()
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

    /// The name, limits, tokens left, expiry and whether reads may run now,
    /// from the map, the clock and the lock probe, with no database read. It
    /// writes nothing and doesn't count as use.
    fn whoami(&self, id: i64) -> AssistReply {
        let Some(entry) = self.registry.by_id(id).filter(Entry::on_list) else {
            return AssistReply::error(AssistErrorCode::Removed);
        };
        let clock = self.registry.clock();
        let now_ms = clock.now_ms();
        // After a time-zone change this can count too little use until a read
        // updates the count. Reads still meet the exact cap.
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

    /// The token comes first and the list check second. A removal that
    /// lands between the hello and this call then closes the connection
    /// here, since the removal's own close ran before this token existed.
    fn peer_closer(&self, peer: &i64) -> Option<CancellationToken> {
        Some(self.closer_for(*peer, || {}))
    }

    fn handle_line(&self, peer: &Self::Peer, line: &[u8]) -> impl Future<Output = Vec<u8>> + Send {
        let id = *peer;
        #[cfg(test)]
        let stub = self.test_read_for(id, line);
        #[cfg(not(test))]
        let stub = None;
        let routed = stub.map_or_else(|| route(line), Routed::Read);
        async move {
            match routed {
                Routed::Read(read) => self.layer.serve(id, read).await,
                Routed::Whoami => self.whoami(id).to_line(),
                Routed::Refused(class) => {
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
        Category::Data => "bad_request_shape",
        _ => "bad_json",
    })
}

fn route(line: &[u8]) -> Routed {
    match parse_request(line) {
        Ok(AssistRequest::Whoami) => Routed::Whoami,
        Ok(AssistRequest::Search(request)) => Routed::Read(Arc::new(SearchRead::new(request))),
        Ok(AssistRequest::ReadText(request)) => Routed::Read(Arc::new(TextRead::new(request))),
        Err(class) => Routed::Refused(class),
    }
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
mod read_tests {
    use std::sync::Arc;
    use std::time::Duration;

    use chronicle_ipc::{
        CancellationToken, LineProtocol, SearchFilter, ServerLimits, StreamServer,
    };
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader, DuplexStream};

    use super::*;
    use chronicle_ipc::assist::MIN_MAX_TOKENS;

    use crate::assist::layer::{LastReader, REPLY_TOKENS, Source};
    use crate::assist::stub::*;
    use crate::assist::testing::{self, ALL, HOUR_MS, NOON_MS, TestToken};
    use crate::session_lock::LockReading;

    fn protocol_for(h: &Harness) -> Arc<AssistProtocol> {
        let layer = Arc::clone(&h.layer);
        Arc::new(AssistProtocol::new(
            Arc::clone(&h.registry),
            h.lock.probe(),
            layer,
        ))
    }

    /// How much the slow helper's pipe holds each way. Its reply is about
    /// 80,000 bytes.
    const PIPE_BYTES: usize = 1024;

    /// Serves one in-memory pipe that holds `capacity` bytes each way, sends
    /// the hello on it, and reads the answer.
    async fn connect(
        server: &StreamServer<AssistProtocol>,
        capacity: usize,
        token: &TestToken,
    ) -> BufReader<DuplexStream> {
        let (client, served) = tokio::io::duplex(capacity);
        server.serve(served);
        let mut conn = BufReader::new(client);
        let hello = format!("{{\"type\":\"hello\",\"token\":\"{}\"}}\n", token.as_str());
        conn.get_mut().write_all(hello.as_bytes()).await.unwrap();
        let mut ack = Vec::new();
        conn.read_until(b'\n', &mut ack).await.unwrap();
        conn
    }

    async fn reply_value(protocol: &AssistProtocol, id: i64, line: &str) -> serde_json::Value {
        let reply = protocol.handle_line(&id, line.as_bytes()).await;
        let text = String::from_utf8(reply).unwrap();
        assert!(!text.contains("/made-up/"), "a reply holds no file path");
        serde_json::from_str(&text).unwrap()
    }

    #[tokio::test]
    async fn a_search_line_returns_the_matches_in_its_range() {
        let setup = Setup::new().await;
        let id = setup.add(ALL).await;
        insert_shot(
            &setup.storage,
            NOON_MS - 10 * MINUTE_MS,
            Some("kettle on the stove"),
        )
        .await;
        insert_sound(
            &setup.storage,
            NOON_MS - 5 * MINUTE_MS,
            Some("the kettle boiled"),
        )
        .await;
        insert_shot(
            &setup.storage,
            NOON_MS - 3 * HOUR_MS,
            Some("kettle long ago"),
        )
        .await;
        let h = setup.load().await;
        let protocol = protocol_for(&h);
        let line = format!(
            r#"{{"type":"search","query":"kettle","from_ms":{},"to_ms":{NOON_MS}}}"#,
            NOON_MS - HOUR_MS
        );
        let value = reply_value(&protocol, id, &line).await;
        assert_eq!(value["type"], "read");
        let items = value["data"]["items"].as_array().unwrap();
        let found: Vec<(i64, &str)> = items
            .iter()
            .map(|i| (i["at_ms"].as_i64().unwrap(), i["source"].as_str().unwrap()))
            .collect();
        let expected = [
            (NOON_MS - 5 * MINUTE_MS, "mic"),
            (NOON_MS - 10 * MINUTE_MS, "screen"),
        ];
        assert_eq!(found, expected);
        for item in items {
            let text = item["text"].as_str().unwrap();
            assert!(text.contains("kettle"), "a snippet holds the word");
        }
        assert_eq!(value["data"]["sources"], "all");
        let covered = serde_json::json!({"from_ms": NOON_MS - HOUR_MS, "to_ms": NOON_MS});
        assert_eq!(value["data"]["covered"], covered);
        assert_eq!(value["data"]["rest"], serde_json::json!({"kind": "search"}));
        let log = h.log(id).await;
        assert_eq!(log.len(), 1);
        assert_eq!(log[0].tool, "search");
        assert_eq!(log[0].query.as_deref(), Some("kettle"));
    }

    #[tokio::test]
    async fn a_read_text_line_returns_the_text_around_its_time() {
        let setup = Setup::new().await;
        let id = setup.add(ALL).await;
        insert_shot(
            &setup.storage,
            NOON_MS - 10 * MINUTE_MS,
            Some("kettle on the stove"),
        )
        .await;
        insert_sound(
            &setup.storage,
            NOON_MS - 5 * MINUTE_MS,
            Some("the kettle boiled"),
        )
        .await;
        let h = setup.load().await;
        let protocol = protocol_for(&h);
        let line = format!(
            r#"{{"type":"read_text","from_ms":{},"to_ms":{NOON_MS},"at_ms":{}}}"#,
            NOON_MS - 15 * MINUTE_MS,
            NOON_MS - 7 * MINUTE_MS
        );
        let value = reply_value(&protocol, id, &line).await;
        assert_eq!(value["type"], "read");
        let items = value["data"]["items"].as_array().unwrap();
        let screen: Vec<_> = items.iter().filter(|i| i["source"] == "screen").collect();
        assert_eq!(screen.len(), 1, "the picture's text comes once");
        assert_eq!(screen[0]["text"], "kettle on the stove");
        let heard: Vec<i64> = items
            .iter()
            .filter(|i| i["source"] == "mic")
            .map(|i| i["at_ms"].as_i64().unwrap())
            .collect();
        assert_eq!(heard, [NOON_MS - 5 * MINUTE_MS]);
        let transcript = items.iter().find(|i| i["source"] == "mic").unwrap();
        assert_eq!(transcript["text"], "the kettle boiled");
        let rest = serde_json::json!({"kind": "text", "before": false, "after": false});
        assert_eq!(value["data"]["rest"], rest);
        let log = h.log(id).await;
        assert_eq!(log.len(), 1);
        assert_eq!(log[0].tool, "read_text");
        assert_eq!(log[0].query, None);
    }

    #[tokio::test]
    async fn a_scope_without_audio_reads_only_screen_text() {
        let setup = Setup::new().await;
        let id = setup
            .add(Limits {
                audio: false,
                ..ALL
            })
            .await;
        insert_shot(
            &setup.storage,
            NOON_MS - 10 * MINUTE_MS,
            Some("kettle on the stove"),
        )
        .await;
        insert_sound(
            &setup.storage,
            NOON_MS - 5 * MINUTE_MS,
            Some("the kettle boiled"),
        )
        .await;
        let h = setup.load().await;
        let protocol = protocol_for(&h);
        let line = format!(
            r#"{{"type":"search","query":"kettle","from_ms":{},"to_ms":{NOON_MS}}}"#,
            NOON_MS - HOUR_MS
        );
        let value = reply_value(&protocol, id, &line).await;
        assert_eq!(value["data"]["sources"], "screen");
        let items = value["data"]["items"].as_array().unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0]["source"], "screen");
    }

    #[tokio::test]
    async fn a_search_for_a_switched_off_source_gets_source_off() {
        let setup = Setup::new().await;
        let id = setup
            .add(Limits {
                audio: false,
                ..ALL
            })
            .await;
        let h = setup.load().await;
        let protocol = protocol_for(&h);
        let line = format!(
            r#"{{"type":"search","query":"kettle","from_ms":{},"to_ms":{NOON_MS},"filter":"audio"}}"#,
            NOON_MS - HOUR_MS
        );
        let value = reply_value(&protocol, id, &line).await;
        assert_eq!(value["code"], "source_off");
        assert!(h.log(id).await.is_empty());
        assert_eq!(h.layer.last_reader(), None, "no read ran");
    }

    #[tokio::test]
    async fn a_read_line_out_of_bounds_gets_bad_request_and_logs_nothing() {
        let setup = Setup::new().await;
        let id = setup.add(ALL).await;
        let h = setup.load().await;
        let protocol = protocol_for(&h);
        let from = NOON_MS - HOUR_MS;
        let lines = [
            format!(
                r#"{{"type":"search","query":"kettle","from_ms":{from},"to_ms":{NOON_MS},"limit":0}}"#
            ),
            format!(r#"{{"type":"search","query":"kettle","from_ms":{from},"to_ms":{from}}}"#),
            format!(r#"{{"type":"search","query":"!!!","from_ms":{from},"to_ms":{NOON_MS}}}"#),
            format!(r#"{{"type":"search","query":"kettle","from_ms":-1,"to_ms":{NOON_MS}}}"#),
            format!(
                r#"{{"type":"search","query":"kettle","from_ms":{from},"to_ms":{NOON_MS},"limt":5}}"#
            ),
            format!(
                r#"{{"type":"read_text","from_ms":{},"to_ms":{NOON_MS},"at_ms":{from}}}"#,
                NOON_MS - 5 * HOUR_MS
            ),
            format!(
                r#"{{"type":"read_text","from_ms":{from},"to_ms":{NOON_MS},"at_ms":{}}}"#,
                NOON_MS + 1
            ),
            format!(r#"{{"type":"read_text","from_ms":{from},"to_ms":{NOON_MS}}}"#),
            format!(
                r#"{{"type":"search","query":"kettle","from_ms":{from},"to_ms":253402300800001}}"#
            ),
            format!(
                r#"{{"type":"read_text","from_ms":{from},"to_ms":{NOON_MS},"at_ms":{}}}"#,
                from - 1
            ),
        ];
        for line in &lines {
            let value = reply_value(&protocol, id, line).await;
            assert_eq!(value["code"], "bad_request", "{line}");
        }
        assert!(h.log(id).await.is_empty(), "a refused read logs nothing");
    }

    #[tokio::test]
    async fn a_bad_max_tokens_on_the_wire_gets_bad_request_and_logs_nothing() {
        let setup = Setup::new().await;
        let id = setup.add(ALL).await;
        let h = setup.load().await;
        let protocol = protocol_for(&h);
        let from = NOON_MS - HOUR_MS;
        let search = |max_tokens: &str| {
            format!(
                r#"{{"type":"search","query":"kettle","from_ms":{from},"to_ms":{NOON_MS},"max_tokens":{max_tokens}}}"#
            )
        };
        let text = |max_tokens: &str| {
            format!(
                r#"{{"type":"read_text","from_ms":{from},"to_ms":{NOON_MS},"at_ms":{from},"max_tokens":{max_tokens}}}"#
            )
        };
        let floor = MIN_MAX_TOKENS.to_string();
        let under = (MIN_MAX_TOKENS - 1).to_string();
        for line in [search(&floor), text(&floor)] {
            let value = reply_value(&protocol, id, &line).await;
            assert_eq!(value["type"], "read", "{line}");
        }
        let entries = h.log(id).await.len();
        assert_eq!(entries, 2, "each good read logs");
        for max_tokens in ["-1", r#""5000""#, &under] {
            for line in [search(max_tokens), text(max_tokens)] {
                let value = reply_value(&protocol, id, &line).await;
                assert_eq!(value["code"], "bad_request", "{line}");
            }
        }
        assert_eq!(
            h.log(id).await.len(),
            entries,
            "a refused read logs nothing"
        );
    }

    #[tokio::test]
    async fn a_read_line_reaches_the_layer() {
        let setup = Setup::new().await;
        let id = setup.add(ALL).await;
        let h = setup.load().await;
        let protocol = protocol_for(&h);
        let items = vec![item(Source::Mic, NOON_MS, "heard")];
        let stub = StubRead::new(SearchFilter::All, answer(items));
        protocol.test_reads.lock().unwrap().insert(id, stub.clone());
        let reply = protocol.handle_line(&id, TEST_READ_LINE).await;
        assert_eq!(reply_type(&reply), "read");
        assert_eq!(stub.seen().len(), 1);
        assert_eq!(h.log(id).await.len(), 1);
        let reader = h.layer.last_reader();
        h.clock.set_now_ms(NOON_MS + 60_000);
        let whoami = protocol.handle_line(&id, br#"{"type":"whoami"}"#).await;
        assert_eq!(reply_type(&whoami), "whoami", "whoami still answers itself");
        assert_eq!(h.log(id).await.len(), 1, "whoami logs no read");
        assert_eq!(h.layer.last_reader(), reader, "whoami runs no read");
    }

    #[tokio::test]
    async fn the_reading_state_follows_the_slot_and_the_last_reader() {
        let setup = Setup::new().await;
        let id = setup.add(ALL).await;
        let h = setup.load().await;
        let protocol = protocol_for(&h);
        let (stub, mut gate) = StubRead::held(SearchFilter::All, answer(vec![]));
        protocol.test_reads.lock().unwrap().insert(id, stub);
        assert!(!protocol.layer.reading_now());
        assert_eq!(protocol.layer.last_reader(), None);
        let serving = tokio::spawn({
            let protocol = Arc::clone(&protocol);
            async move { protocol.handle_line(&id, TEST_READ_LINE).await }
        });
        gate.entered().await;
        assert!(protocol.layer.reading_now());
        let running = LastReader {
            id,
            ended_at_ms: None,
            reading: true,
        };
        assert_eq!(protocol.layer.last_reader(), Some(running));
        gate.release();
        assert_eq!(reply_type(&serving.await.unwrap()), "read");
        assert!(!protocol.layer.reading_now());
        let ended = LastReader {
            id,
            ended_at_ms: Some(NOON_MS),
            reading: false,
        };
        assert_eq!(protocol.layer.last_reader(), Some(ended));
        h.lock.set(LockReading::Locked);
        let refused = StubRead::new(SearchFilter::All, answer(vec![]));
        protocol.test_reads.lock().unwrap().insert(id, refused);
        let reply = protocol.handle_line(&id, TEST_READ_LINE).await;
        assert_eq!(code(&reply).as_deref(), Some("locked"));
        assert_eq!(protocol.layer.last_reader(), Some(ended));
    }

    /// The paused clock moves only when every task waits. So a bound that
    /// runs out means the other read could not go on.
    #[tokio::test(start_paused = true)]
    async fn a_helper_that_never_reads_its_reply_holds_up_no_other_read() {
        let setup = Setup::new().await;
        let (slow, slow_token) = testing::add(&setup.storage, "Slow", NOON_MS, ALL).await;
        let (other, other_token) = testing::add(&setup.storage, "Other", NOON_MS, ALL).await;
        let h = setup.load().await;
        let protocol = protocol_for(&h);
        let full = StubRead::new(SearchFilter::All, |store| Ok(sized(store, REPLY_TOKENS)));
        let small = StubRead::new(SearchFilter::All, answer(vec![]));
        protocol.test_reads.lock().unwrap().insert(slow, full);
        protocol.test_reads.lock().unwrap().insert(other, small);
        let limits = ServerLimits {
            hello_deadline: Duration::from_secs(60 * 60),
            ..ServerLimits::ASSIST
        };
        let server = StreamServer::new(Arc::clone(&protocol), limits, CancellationToken::new());

        let mut slow_conn = connect(&server, PIPE_BYTES, &slow_token).await;
        slow_conn
            .get_mut()
            .write_all(b"{\"type\":\"stub_read\"}\n")
            .await
            .unwrap();
        let committed = tokio::time::timeout(Duration::from_secs(1), async {
            while h.log(slow).await.is_empty() || h.layer.reading_now() {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        });
        committed
            .await
            .expect("the slow read commits and frees the slot");

        let mut other_conn = connect(&server, 64 * 1024, &other_token).await;
        other_conn
            .get_mut()
            .write_all(b"{\"type\":\"stub_read\"}\n")
            .await
            .unwrap();
        let mut reply = Vec::new();
        let answered = tokio::time::timeout(
            Duration::from_secs(1),
            other_conn.read_until(b'\n', &mut reply),
        );
        answered
            .await
            .expect("the other read is answered within 1 s")
            .unwrap();
        assert_eq!(reply_type(reply.trim_ascii_end()), "read");

        // The send to the slow helper stays blocked until its timeout closes
        // the connection. The pipe then holds only the part that fit. Sleep
        // past the timeout, since on a paused clock both would end together.
        tokio::time::sleep(limits.send_timeout.unwrap() + Duration::from_millis(1)).await;
        let mut taken = Vec::new();
        slow_conn.read_to_end(&mut taken).await.unwrap();
        assert!(taken.len() <= PIPE_BYTES, "{} bytes", taken.len());
        assert!(!taken.ends_with(b"\n"), "the reply was never sent whole");
    }

    async fn whoami_data(protocol: &AssistProtocol, id: i64) -> serde_json::Value {
        let line = protocol.handle_line(&id, br#"{"type":"whoami"}"#).await;
        let reply: serde_json::Value = serde_json::from_slice(&line).unwrap();
        reply["data"].clone()
    }

    #[tokio::test]
    async fn after_a_time_zone_change_the_first_read_corrects_whoami() {
        use crate::assist::registry::DAILY_TOKENS;
        use crate::assist::testing::DAY_MS;

        let setup = Setup::new().await;
        let id = setup.add_at(ALL, NOON_MS - DAY_MS).await;
        testing::log_read(&setup.storage, id, NOON_MS - HOUR_MS, 499_500).await;
        let h = setup.load().await;
        let protocol = protocol_for(&h);
        let stub = StubRead::new(SearchFilter::All, answer(vec![]));
        protocol.test_reads.lock().unwrap().insert(id, stub.clone());
        assert_eq!(whoami_data(&protocol, id).await["tokens_left_today"], 500);

        // 15:00 on the same date at UTC+3, whose day began at 21:00 UTC.
        h.clock.set_utc_offset_secs(3 * 3600);
        let before = whoami_data(&protocol, id).await;
        assert_eq!(
            before["tokens_left_today"], DAILY_TOKENS,
            "no use counted yet"
        );
        assert_eq!(before["reads_allowed_now"], true);

        let reply = protocol.handle_line(&id, TEST_READ_LINE).await;
        assert_eq!(code(&reply).as_deref(), Some("daily_cap_reached"));
        assert!(stub.seen().is_empty(), "the read is held to the exact cap");

        let after = whoami_data(&protocol, id).await;
        assert_eq!(after["tokens_left_today"], 500, "the read summed the day");
        assert_eq!(after["reads_allowed_now"], false);
    }

    /// Sends the hello and returns the peer id the connection keeps.
    fn hello_peer(protocol: &AssistProtocol, token: &TestToken) -> i64 {
        let line = format!(r#"{{"type":"hello","token":"{}"}}"#, token.as_str());
        match protocol.hello(line.as_bytes()) {
            HelloVerdict::Accept { peer, .. } => peer,
            HelloVerdict::Reject { reason, .. } => panic!("refused as {reason}"),
        }
    }

    #[tokio::test]
    async fn an_expired_assistants_read_gets_expired_and_no_content() {
        use crate::assist::registry::EXPIRY_MS;

        let setup = Setup::new().await;
        let added_at = NOON_MS - EXPIRY_MS - 1;
        let (id, token) = testing::add(&setup.storage, "Old", added_at, ALL).await;
        let h = setup.load().await;
        let protocol = protocol_for(&h);
        let items = vec![item(Source::Screen, NOON_MS, "SCREEN-WORDS")];
        let stub = StubRead::new(SearchFilter::All, answer(items));
        protocol.test_reads.lock().unwrap().insert(id, stub.clone());
        let peer = hello_peer(&protocol, &token);
        assert_eq!(peer, id, "an expired token passes the hello");

        let reply = protocol.handle_line(&peer, TEST_READ_LINE).await;

        assert_eq!(code(&reply).as_deref(), Some("expired"));
        assert!(
            !String::from_utf8_lossy(&reply).contains("WORDS"),
            "no content"
        );
        assert!(stub.seen().is_empty(), "the read never runs");
        assert!(h.log(id).await.is_empty(), "nothing is logged");
    }

    #[tokio::test]
    async fn a_change_and_a_removal_take_effect_on_the_next_read() {
        let no_screen = Limits {
            screen: false,
            ..ALL
        };
        let setup = Setup::new().await;
        let (id, token) = testing::add(&setup.storage, "Helper", NOON_MS, ALL).await;
        let h = setup.load().await;
        let protocol = protocol_for(&h);
        let screen_read = StubRead::new(SearchFilter::ScreenOnly, answer(vec![]));
        protocol.test_reads.lock().unwrap().insert(id, screen_read);
        let peer = hello_peer(&protocol, &token);

        let reply = protocol.handle_line(&peer, TEST_READ_LINE).await;
        assert_eq!(reply_type(&reply), "read");
        h.set_limits(id, no_screen).await;
        let reply = protocol.handle_line(&peer, TEST_READ_LINE).await;
        assert_eq!(
            code(&reply).as_deref(),
            Some("source_off"),
            "the change holds"
        );
        h.remove(id).await;
        let reply = protocol.handle_line(&peer, TEST_READ_LINE).await;
        assert_eq!(
            code(&reply).as_deref(),
            Some("removed"),
            "the removal holds"
        );
        let whoami = protocol.handle_line(&peer, br#"{"type":"whoami"}"#).await;
        assert_eq!(code(&whoami).as_deref(), Some("removed"));
    }

    #[tokio::test]
    async fn a_close_cancels_the_assistants_token_and_drops_it() {
        let setup = Setup::new().await;
        let (id, token) = testing::add(&setup.storage, "Helper", NOON_MS, ALL).await;
        let h = setup.load().await;
        let protocol = protocol_for(&h);
        let peer = hello_peer(&protocol, &token);
        let closer = protocol.peer_closer(&peer).unwrap();
        assert!(
            !closer.is_cancelled(),
            "an assistant on the list stays open"
        );
        assert!(protocol.holds_a_closer_for(id));
        let second = protocol.peer_closer(&peer).unwrap();
        h.remove(id).await;
        protocol.close(id);
        assert!(
            closer.is_cancelled() && second.is_cancelled(),
            "one token for both"
        );
        assert!(!protocol.holds_a_closer_for(id), "no entry is left");
    }

    /// The removal lands after the token is taken and before the list is
    /// read. Its close then finds the token and cancels it.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_removal_between_the_token_and_the_list_check_still_closes() {
        let setup = Setup::new().await;
        let (id, token) = testing::add(&setup.storage, "Helper", NOON_MS, ALL).await;
        let h = setup.load().await;
        let protocol = protocol_for(&h);
        let peer = hello_peer(&protocol, &token);
        let closer = protocol.closer_for(peer, || {
            tokio::task::block_in_place(|| {
                tokio::runtime::Handle::current().block_on(h.remove(id));
            });
            protocol.close(id);
        });
        assert!(
            closer.is_cancelled(),
            "the removal's close cancels the token"
        );
        assert!(!protocol.holds_a_closer_for(id), "no entry is left");
    }

    #[tokio::test]
    async fn a_removal_between_the_hello_and_the_closer_still_closes() {
        let setup = Setup::new().await;
        let (id, token) = testing::add(&setup.storage, "Helper", NOON_MS, ALL).await;
        let h = setup.load().await;
        let protocol = protocol_for(&h);
        let peer = hello_peer(&protocol, &token);
        h.remove(id).await;
        protocol.close(id);
        let closer = protocol.peer_closer(&peer).unwrap();
        assert!(
            closer.is_cancelled(),
            "the list check in peer_closer closes it"
        );
        assert!(!protocol.holds_a_closer_for(id), "no entry is left");
    }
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
            let layer = Arc::new(Layer::new(Arc::clone(&registry), Arc::clone(&lock)));
            (
                AssistProtocol::new(Arc::clone(&registry), lock, layer),
                registry,
            )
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

    /// A request carries only the peer id, so `handle_line` with A's id
    /// stands for a request on A's connection.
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
            ops.prune_assist(i64::MAX).await.unwrap().unwrap(),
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
        let cases: [(&[u8], &str); 4] = [
            (
                br#"{"type":"read_everything","query":"my bank password"}"#,
                "bad_request_shape",
            ),
            (
                br#"{"type":"search","query":"a","from_ms":1,"to_ms":2,"limt":3}"#,
                "bad_request_shape",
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
