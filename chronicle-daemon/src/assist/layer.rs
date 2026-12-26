#![cfg_attr(not(test), expect(dead_code, reason = "no caller yet"))]
//! The scope layer of `assist.sock`. It stands between an assistant's read
//! and storage.

use std::sync::Arc;

use chronicle_ipc::assist::AssistErrorCode;
use chronicle_ipc::{LogLimiter, SearchFilter};
use chronicle_storage::{Storage, StorageError};
use serde::Serialize;

use super::protocol::warn_limited;
use super::registry::Limits;

/// The most text tokens one reply may hold.
pub const REPLY_TOKENS: u32 = 20_000;
/// The most bytes a reply can need outside `items`. A read's byte budget
/// holds it back.
pub const ENVELOPE_ALLOWANCE_BYTES: usize = 1_024;
pub(super) const DAY_MS: i64 = 24 * 60 * 60 * 1000;

/// Where an item's text came from. Both audio sources are transcripts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Source {
    Screen,
    Mic,
    System,
}

/// A query an assistant sent. Its `Debug` hides the text.
#[derive(Clone, PartialEq, Eq)]
pub struct Query(String);

impl Query {
    pub fn new(text: String) -> Self {
        Self(text)
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Debug for Query {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Query(…)")
    }
}

/// What one read may see.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReadScope {
    earliest_ms: Option<i64>,
    sources: SearchFilter,
    reply_tokens: u32,
}

impl ReadScope {
    pub(super) fn new(earliest_ms: Option<i64>, sources: SearchFilter, reply_tokens: u32) -> Self {
        Self {
            earliest_ms,
            sources,
            reply_tokens,
        }
    }

    /// The earliest time the read may return. None means everything
    /// Chronicle keeps.
    pub fn earliest_ms(&self) -> Option<i64> {
        self.earliest_ms
    }

    pub fn sources(&self) -> SearchFilter {
        self.sources
    }

    pub fn reply_tokens(&self) -> u32 {
        self.reply_tokens
    }
}

/// The only way a read reaches storage. A storage method added here must pass
/// the scope's earliest time to storage.
pub struct ScopedStore {
    storage: Arc<Storage>,
    scope: ReadScope,
}

impl ScopedStore {
    pub(super) fn new(storage: Arc<Storage>, scope: ReadScope) -> Self {
        Self { storage, scope }
    }

    pub fn scope(&self) -> &ReadScope {
        &self.scope
    }

    pub fn earliest_ms(&self) -> Option<i64> {
        self.scope.earliest_ms
    }

    pub fn sources(&self) -> SearchFilter {
        self.scope.sources
    }

    /// The bytes the read may spend on `items`: the reply limit in bytes, less
    /// the envelope allowance.
    pub fn item_budget_bytes(&self) -> usize {
        (self.scope.reply_tokens as usize)
            .saturating_mul(4)
            .saturating_sub(ENVELOPE_ALLOWANCE_BYTES)
    }
}

/// One read request on `assist.sock`.
pub trait AssistRead: Send + Sync + 'static {
    /// The tool name the read log records.
    fn tool(&self) -> &'static str;
    /// The query the read log records. No log line ever holds it.
    fn query_for_log(&self) -> Option<&str>;
    /// The sources this read asks for.
    fn wanted(&self) -> SearchFilter;
    /// A blocking call. An implementation must stop itself after 5 s.
    fn run(&self, store: &ScopedStore) -> Result<ReadOutput, ReadError>;
}

/// What a read hands back.
#[derive(Clone)]
pub struct ReadOutput {
    pub items: Vec<TextItem>,
    /// `(from_ms, to_ms)`, the range really covered.
    pub covered: (i64, i64),
    pub rest: Rest,
    pub not_ready: NotReady,
    /// The sources really read, from the scope.
    pub sources: SearchFilter,
}

/// What a read left out.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Rest {
    Search {
        #[serde(skip_serializing_if = "Option::is_none")]
        next_offset: Option<u32>,
    },
    Text {
        before: bool,
        after: bool,
    },
}

/// Text not ready yet inside `covered`, for the sources the scope allows.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize)]
pub struct NotReady {
    pub pictures: u32,
    pub sound: u32,
}

/// One item of a reply. It has one moment, `at_ms`.
#[derive(Clone, Serialize)]
pub struct TextItem {
    pub source: Source,
    pub at_ms: i64,
    /// The picture's real capture time, when it differs from `at_ms`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub captured_ms: Option<i64>,
    pub text: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub app: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub window_title: Option<String>,
    /// The item's own text was cut at a line end.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub text_cut: bool,
}

/// Why a read returned no output.
pub enum ReadError {
    /// The read's arguments are out of bounds.
    BadRequest,
    /// The read stopped itself after 5 s.
    TimedOut,
    /// Not even one cut item fits the budget.
    BudgetTooSmall,
    Storage(StorageError),
}

/// The refusal for a failed read. `cap_set_budget` is true when today's cap,
/// not the reply limit, set the budget.
fn read_error_code(
    assistant_id: i64,
    error: &ReadError,
    cap_set_budget: bool,
    warn_log: &LogLimiter,
) -> AssistErrorCode {
    match error {
        ReadError::BadRequest => AssistErrorCode::BadRequest,
        ReadError::TimedOut => AssistErrorCode::ReadTimedOut,
        ReadError::BudgetTooSmall if cap_set_budget => AssistErrorCode::DailyCapReached,
        ReadError::BudgetTooSmall => {
            warn_limited(
                warn_log,
                format_args!("assistant {assistant_id}: no item fit the full reply limit"),
            );
            AssistErrorCode::Internal
        }
        ReadError::Storage(e) => {
            warn_limited(
                warn_log,
                format_args!("assistant {assistant_id}: read failed: {}", e.for_log()),
            );
            AssistErrorCode::Internal
        }
    }
}

fn has_screen(sources: SearchFilter) -> bool {
    matches!(sources, SearchFilter::All | SearchFilter::ScreenOnly)
}

fn has_audio(sources: SearchFilter) -> bool {
    matches!(sources, SearchFilter::All | SearchFilter::AudioOnly)
}

/// The sources a read asks for, narrowed to the ones the assistant allows.
/// None means every source it asks for is switched off.
pub fn narrow(wanted: SearchFilter, limits: &Limits) -> Option<SearchFilter> {
    let screen = limits.screen && has_screen(wanted);
    let audio = limits.audio && has_audio(wanted);
    match (screen, audio) {
        (true, true) => Some(SearchFilter::All),
        (true, false) => Some(SearchFilter::ScreenOnly),
        (false, true) => Some(SearchFilter::AudioOnly),
        (false, false) => None,
    }
}

/// A scope's earliest time: `max_age_days` before now, or none.
pub(super) fn scope_earliest_ms(now_ms: i64, max_age_days: Option<u32>) -> Option<i64> {
    max_age_days.map(|days| now_ms.saturating_sub(i64::from(days) * DAY_MS))
}

/// A reply's token limit: the reply limit, or what is left today when that
/// is less.
pub(super) fn reply_limit(tokens_left: u64) -> u32 {
    let left = tokens_left.min(u64::from(REPLY_TOKENS));
    u32::try_from(left).unwrap_or(REPLY_TOKENS)
}

#[derive(Serialize)]
struct Envelope<'a> {
    #[serde(rename = "type")]
    kind: &'static str,
    ok: bool,
    data: Data<'a>,
}

#[derive(Serialize)]
struct Data<'a> {
    items: &'a [TextItem],
    covered: Covered,
    rest: Rest,
    not_ready: NotReady,
    sources: SearchFilter,
}

#[derive(Serialize)]
struct Covered {
    from_ms: i64,
    to_ms: i64,
}

/// The one encoder from a read's output to its whole reply line, without the
/// newline. Empty optional fields are left out.
pub fn encode(output: &ReadOutput) -> Vec<u8> {
    let (from_ms, to_ms) = output.covered;
    let envelope = Envelope {
        kind: "read",
        ok: true,
        data: Data {
            items: &output.items,
            covered: Covered { from_ms, to_ms },
            rest: output.rest,
            not_ready: output.not_ready,
            sources: output.sources,
        },
    };
    serde_json::to_vec(&envelope).expect("a read reply always serializes")
}

/// The JSON bytes of one item plus its comma, the way `encode` writes them.
pub fn item_bytes(item: &TextItem) -> usize {
    let json = serde_json::to_vec(item).expect("a text item always serializes");
    json.len() + 1
}

/// A reply's text tokens: its JSON bytes divided by 4, rounded up.
pub fn tokens(json: &[u8]) -> u32 {
    u32::try_from(json.len().div_ceil(4)).unwrap_or(u32::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::assist::stub::*;
    use crate::assist::testing::{self, NOON_MS};

    fn full_output() -> ReadOutput {
        let first = TextItem {
            source: Source::Screen,
            at_ms: 1_000,
            captured_ms: Some(900),
            text: "Total\n150".to_owned(),
            app: Some("Mail".to_owned()),
            window_title: Some("Inbox".to_owned()),
            text_cut: true,
        };
        ReadOutput {
            items: vec![first, item(Source::System, 2_000, "heard")],
            covered: (500, 3_000),
            rest: Rest::Text {
                before: true,
                after: false,
            },
            not_ready: NotReady {
                pictures: 2,
                sound: 1,
            },
            sources: SearchFilter::All,
        }
    }

    #[test]
    fn encode_writes_the_documented_reply_line() {
        let line = encode(&full_output());
        let value: serde_json::Value = serde_json::from_slice(&line).unwrap();
        let expected = serde_json::json!({
            "type": "read",
            "ok": true,
            "data": {
                "items": [
                    {
                        "source": "screen",
                        "at_ms": 1000,
                        "captured_ms": 900,
                        "text": "Total\n150",
                        "app": "Mail",
                        "window_title": "Inbox",
                        "text_cut": true
                    },
                    {"source": "system", "at_ms": 2000, "text": "heard"}
                ],
                "covered": {"from_ms": 500, "to_ms": 3000},
                "rest": {"kind": "text", "before": true, "after": false},
                "not_ready": {"pictures": 2, "sound": 1},
                "sources": "all"
            }
        });
        assert_eq!(value, expected);
    }

    #[test]
    fn encode_leaves_out_empty_fields_and_keeps_the_text_exact() {
        let text = "a \"quote\"\n\u{1} \u{1F600} 中文";
        let output = ReadOutput {
            items: vec![item(Source::Mic, 5, text)],
            covered: (0, 10),
            rest: Rest::Search { next_offset: None },
            not_ready: NotReady::default(),
            sources: SearchFilter::AudioOnly,
        };
        let line = encode(&output);
        assert!(!line.contains(&b'\n'), "one line");
        let value: serde_json::Value = serde_json::from_slice(&line).unwrap();
        let first = &value["data"]["items"][0];
        assert_eq!(first["text"], text);
        for key in ["captured_ms", "app", "window_title", "text_cut"] {
            assert!(first.get(key).is_none(), "{key} is left out");
        }
        assert_eq!(value["data"]["rest"], serde_json::json!({"kind": "search"}));
        assert_eq!(value["data"]["sources"], "audio");
    }

    #[test]
    fn tokens_are_json_bytes_divided_by_4_rounded_up() {
        let cases = [
            (0, 0),
            (1, 1),
            (4, 1),
            (5, 2),
            (8, 2),
            (80_000, 20_000),
            (80_001, 20_001),
        ];
        for (bytes, expected) in cases {
            assert_eq!(tokens(&vec![b'{'; bytes]), expected, "{bytes} bytes");
        }
    }

    #[test]
    fn the_envelope_allowance_covers_the_largest_envelope() {
        let rests = [
            Rest::Search {
                next_offset: Some(u32::MAX),
            },
            Rest::Text {
                before: false,
                after: false,
            },
        ];
        let filters = [
            SearchFilter::All,
            SearchFilter::ScreenOnly,
            SearchFilter::AudioOnly,
        ];
        for rest in rests {
            for sources in filters {
                let output = ReadOutput {
                    items: Vec::new(),
                    covered: (i64::MIN, i64::MIN),
                    rest,
                    not_ready: NotReady {
                        pictures: u32::MAX,
                        sound: u32::MAX,
                    },
                    sources,
                };
                let size = encode(&output).len();
                assert!(
                    size <= ENVELOPE_ALLOWANCE_BYTES,
                    "{size} bytes for {rest:?}"
                );
            }
        }
    }

    #[test]
    fn item_bytes_add_up_to_what_encode_writes() {
        let full = full_output();
        let empty = ReadOutput {
            items: Vec::new(),
            ..full.clone()
        };
        let summed: usize = full.items.iter().map(item_bytes).sum();
        assert_eq!(encode(&full).len(), encode(&empty).len() + summed - 1);
    }

    #[test]
    fn narrowing_keeps_only_the_sources_the_assistant_allows() {
        use SearchFilter::{All, AudioOnly as Audio, ScreenOnly as Screen};
        // (wanted, screen on, audio on, what the read may use)
        let cases = [
            (All, true, true, Some(All)),
            (All, true, false, Some(Screen)),
            (All, false, true, Some(Audio)),
            (All, false, false, None),
            (Screen, true, true, Some(Screen)),
            (Screen, true, false, Some(Screen)),
            (Screen, false, true, None),
            (Screen, false, false, None),
            (Audio, true, true, Some(Audio)),
            (Audio, true, false, None),
            (Audio, false, true, Some(Audio)),
            (Audio, false, false, None),
        ];
        for (wanted, screen, audio, narrowed) in cases {
            let limits = Limits {
                max_age_days: None,
                screen,
                audio,
                allow_locked: false,
            };
            let what = format!("{wanted:?} with screen {screen} and audio {audio}");
            assert_eq!(narrow(wanted, &limits), narrowed, "{what}");
        }
    }

    #[test]
    fn a_scope_starts_max_age_days_before_now() {
        assert_eq!(scope_earliest_ms(NOON_MS, None), None);
        assert_eq!(
            scope_earliest_ms(NOON_MS, Some(7)),
            Some(NOON_MS - 7 * DAY_MS)
        );
        assert_eq!(scope_earliest_ms(i64::MIN + 1, Some(3_650)), Some(i64::MIN));
    }

    #[test]
    fn the_reply_limit_is_20000_or_what_is_left_today() {
        assert_eq!(reply_limit(500_000), REPLY_TOKENS);
        assert_eq!(reply_limit(20_000), 20_000);
        assert_eq!(reply_limit(5_000), 5_000);
        assert_eq!(reply_limit(0), 0);
    }

    #[tokio::test]
    async fn a_scoped_store_holds_its_storage_and_scope() {
        let dir = tempfile::tempdir().unwrap();
        let storage = testing::open_storage(dir.path()).await;
        let cases = [(20_000, 78_976), (1_000, 2_976), (256, 0), (100, 0)];
        for (reply_tokens, budget) in cases {
            let scope = ReadScope::new(Some(FROM_MS), SearchFilter::AudioOnly, reply_tokens);
            assert_eq!(scope.earliest_ms(), Some(FROM_MS));
            assert_eq!(scope.sources(), SearchFilter::AudioOnly);
            assert_eq!(scope.reply_tokens(), reply_tokens);
            let store = ScopedStore::new(Arc::clone(&storage), scope);
            assert!(Arc::ptr_eq(&store.storage, &storage));
            assert_eq!(*store.scope(), scope);
            assert_eq!(store.earliest_ms(), Some(FROM_MS));
            assert_eq!(store.sources(), SearchFilter::AudioOnly);
            assert_eq!(store.item_budget_bytes(), budget, "{reply_tokens} tokens");
        }
    }

    #[test]
    fn read_errors_map_to_their_codes() {
        let cases = [
            (ReadError::BadRequest, false, AssistErrorCode::BadRequest),
            (ReadError::TimedOut, false, AssistErrorCode::ReadTimedOut),
            (
                ReadError::BudgetTooSmall,
                true,
                AssistErrorCode::DailyCapReached,
            ),
            (ReadError::BudgetTooSmall, false, AssistErrorCode::Internal),
            (
                ReadError::Storage(StorageError::Other("stub".to_owned())),
                false,
                AssistErrorCode::Internal,
            ),
        ];
        let warn_log = LogLimiter::new();
        for (error, cap_set_budget, code) in cases {
            assert_eq!(read_error_code(1, &error, cap_set_budget, &warn_log), code);
        }
    }

    #[test]
    fn a_query_hides_its_text_in_debug() {
        let query = Query::new("my bank password".to_owned());
        assert_eq!(format!("{query:?}"), "Query(…)");
        assert_eq!(query.as_str(), "my bank password");
    }

    #[tokio::test]
    async fn the_stub_answers_as_set_and_records_its_scope() {
        let dir = tempfile::tempdir().unwrap();
        let storage = testing::open_storage(dir.path()).await;
        let scope = ReadScope::new(None, SearchFilter::ScreenOnly, 300);
        let store = ScopedStore::new(storage, scope);
        let items = vec![item(Source::Screen, NOON_MS, "a")];
        let stub = StubRead::new(SearchFilter::All, answer(items));
        assert_eq!(stub.tool(), STUB_TOOL);
        assert_eq!(stub.query_for_log(), Some(STUB_QUERY));
        assert_eq!(stub.wanted(), SearchFilter::All);
        let Ok(output) = stub.run(&store) else {
            panic!("the stub answers");
        };
        assert_eq!(output.items.len(), 1);
        assert_eq!(output.covered, (FROM_MS, NOON_MS));
        assert_eq!(output.sources, SearchFilter::ScreenOnly);
        let seen = Seen {
            scope,
            item_budget_bytes: 176,
        };
        assert_eq!(stub.seen(), [seen]);
    }
}
