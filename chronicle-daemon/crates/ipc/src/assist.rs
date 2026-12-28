//! The wire types of `assist.sock`, the socket that approved assistants read
//! through.

use serde::{Deserialize, Serialize};

use crate::{HelloTag, ReadQuery, SearchFilter};

/// The first line on `assist.sock`. It has no `Debug`, so formatting the
/// hello can't print the token.
#[derive(Clone, Deserialize, Serialize)]
pub struct AssistHello {
    #[serde(rename = "type")]
    pub kind: HelloTag,
    pub token: String,
}

/// The machine-readable code of an error reply on `assist.sock`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AssistErrorCode {
    Unauthorized,
    Removed,
    Expired,
    Locked,
    SourceOff,
    DailyCapReached,
    LimitsChanged,
    Busy,
    TooManyConnections,
    RequestTooLarge,
    BadRequest,
    ReadTimedOut,
    Internal,
}

impl AssistErrorCode {
    /// A fixed sentence a client can show to the person using the assistant.
    pub fn message(self) -> &'static str {
        match self {
            Self::Unauthorized => "Chronicle doesn't know this token.",
            Self::Removed => "This assistant was removed in Chronicle's settings.",
            Self::Expired => {
                "This assistant's access expired after 30 days without use. Renew it in Chronicle's settings."
            }
            Self::Locked => "This assistant can't read while the screen is locked.",
            Self::SourceOff => {
                "This assistant isn't allowed to read the history this request asks for."
            }
            Self::DailyCapReached => {
                "This assistant has used today's reading allowance. It resets at midnight."
            }
            Self::LimitsChanged => "This assistant's limits changed during the request. Ask again.",
            Self::Busy => "Chronicle is answering another request. Try again in a moment.",
            Self::TooManyConnections => "Too many connections to Chronicle are open.",
            Self::RequestTooLarge => "The request is over 8 KiB.",
            Self::BadRequest => {
                "Chronicle doesn't understand this request, or its arguments are out of bounds."
            }
            Self::ReadTimedOut => "The search took too long. Narrow it and try again.",
            Self::Internal => "Chronicle couldn't answer this request.",
        }
    }
}

/// A request on `assist.sock`, after the hello.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum AssistRequest {
    /// The assistant's own name, limits and use.
    Whoami,
    Search(SearchRequest),
    ReadText(ReadTextRequest),
}

fn all_sources() -> SearchFilter {
    SearchFilter::All
}

fn twenty() -> u32 {
    20
}

/// `search`: matches in `[from_ms, to_ms)`, newest first. An unknown field is
/// refused, so a misspelled one can't fall back to its default.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SearchRequest {
    pub query: ReadQuery,
    pub from_ms: i64,
    pub to_ms: i64,
    #[serde(default = "all_sources")]
    pub filter: SearchFilter,
    #[serde(default = "twenty")]
    pub limit: u32,
    #[serde(default)]
    pub offset: u32,
    /// Asks for a smaller reply limit than the assistant's own, in tokens.
    /// Left out, the reply may use the assistant's whole limit.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_tokens: Option<u32>,
}

/// `read_text`: the text in `[from_ms, to_ms)` around `at_ms`, in time order.
/// The nearest text is taken first. An unknown field is refused.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReadTextRequest {
    pub from_ms: i64,
    pub to_ms: i64,
    pub at_ms: i64,
    #[serde(default = "all_sources")]
    pub filter: SearchFilter,
    /// Asks for a smaller reply limit than the assistant's own, in tokens.
    /// Left out, the reply may use the assistant's whole limit.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_tokens: Option<u32>,
}

/// The smallest `max_tokens` a read may ask for. A smaller one is refused as
/// `bad_request`.
pub const MIN_MAX_TOKENS: u32 = 2_000;
/// The most text tokens one reply may hold.
pub const REPLY_TOKENS: u32 = 20_000;
/// A reply's JSON bytes counted as one token.
pub const BYTES_PER_TOKEN: usize = 4;
/// The most bytes a reply can need outside `items`. A read's byte budget
/// holds it back.
pub const ENVELOPE_ALLOWANCE_BYTES: usize = 1_024;

/// The bytes a read may spend on `items` at a reply limit of `tokens`.
pub const fn item_budget_bytes(tokens: u32) -> usize {
    (tokens as usize)
        .saturating_mul(BYTES_PER_TOKEN)
        .saturating_sub(ENVELOPE_ALLOWANCE_BYTES)
}

/// Where a read item's text came from. Both audio sources are transcripts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ItemSource {
    Screen,
    Mic,
    System,
}

/// One item of a read reply, as a client reads it. Its `Debug` leaves out the
/// text, the app and the window title.
#[derive(Clone, PartialEq, Eq, Deserialize)]
pub struct ReadItem {
    pub source: ItemSource,
    pub at_ms: i64,
    #[serde(default)]
    pub captured_ms: Option<i64>,
    pub text: String,
    #[serde(default)]
    pub app: Option<String>,
    #[serde(default)]
    pub window_title: Option<String>,
    #[serde(default)]
    pub text_cut: bool,
}

impl std::fmt::Debug for ReadItem {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ReadItem")
            .field("source", &self.source)
            .field("at_ms", &self.at_ms)
            .field("captured_ms", &self.captured_ms)
            .field("text_cut", &self.text_cut)
            .finish()
    }
}

/// The range a read really covered, `[from_ms, to_ms)`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
pub struct Covered {
    pub from_ms: i64,
    pub to_ms: i64,
}

/// What a read left out.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ReadRest {
    Search {
        #[serde(default)]
        next_offset: Option<u32>,
    },
    Text {
        before: bool,
        after: bool,
    },
}

/// Text inside the covered range that isn't ready yet.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize)]
pub struct ReadNotReady {
    pub pictures: u32,
    pub sound: u32,
}

/// A read reply's `data`, as a client reads it.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct ReadData {
    pub items: Vec<ReadItem>,
    pub covered: Covered,
    pub rest: ReadRest,
    pub not_ready: ReadNotReady,
    pub sources: SearchFilter,
}

/// A line the daemon sends on `assist.sock`, as a client reads it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AssistLine {
    HelloAck,
    Whoami,
    Read(ReadData),
    Error(AssistErrorCode),
}

/// The tagged form `AssistLine::parse` reads. Fields it doesn't need are ignored.
#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum WireLine {
    Hello { ok: bool },
    Whoami {},
    Read { ok: bool, data: ReadData },
    Error { code: AssistErrorCode },
}

/// Why a line isn't an `AssistLine`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ParseError {
    NotJson,
    /// JSON this side doesn't know, such as a new type or error code, or a
    /// missing field. A new field is ignored.
    Shape,
    /// A hello or read line with `ok` false.
    NotOk,
}

impl AssistLine {
    /// The line parsed, or why it isn't one.
    pub fn parse(line: &[u8]) -> Result<Self, ParseError> {
        let value: serde_json::Value =
            serde_json::from_slice(line).map_err(|_| ParseError::NotJson)?;
        match WireLine::deserialize(value).map_err(|_| ParseError::Shape)? {
            WireLine::Hello { ok: true } => Ok(Self::HelloAck),
            WireLine::Whoami {} => Ok(Self::Whoami),
            WireLine::Read { ok: true, data } => Ok(Self::Read(data)),
            WireLine::Error { code } => Ok(Self::Error(code)),
            WireLine::Hello { ok: false } | WireLine::Read { ok: false, .. } => {
                Err(ParseError::NotOk)
            }
        }
    }
}

/// The `whoami` answer. It holds the name, so its `Debug` leaves the name out.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
pub struct WhoamiData {
    pub id: i64,
    pub name: String,
    /// `None` reads everything Chronicle keeps.
    pub max_age_days: Option<u32>,
    pub screen: bool,
    pub audio: bool,
    pub allow_locked: bool,
    pub tokens_left_today: u32,
    pub expires_at_ms: i64,
    pub reads_allowed_now: bool,
}

impl std::fmt::Debug for WhoamiData {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WhoamiData")
            .field("id", &self.id)
            .field("name", &"<redacted>")
            .field("max_age_days", &self.max_age_days)
            .field("screen", &self.screen)
            .field("audio", &self.audio)
            .field("allow_locked", &self.allow_locked)
            .field("tokens_left_today", &self.tokens_left_today)
            .field("expires_at_ms", &self.expires_at_ms)
            .field("reads_allowed_now", &self.reads_allowed_now)
            .finish()
    }
}

/// A reply line on `assist.sock`.
#[derive(Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum AssistReply {
    Whoami {
        ok: bool,
        data: WhoamiData,
    },
    Error {
        ok: bool,
        code: AssistErrorCode,
        message: String,
    },
}

impl AssistReply {
    /// The error reply for `code`, with its fixed message.
    pub fn error(code: AssistErrorCode) -> Self {
        Self::Error {
            ok: false,
            code,
            message: code.message().to_string(),
        }
    }

    /// The reply as one JSON line, without its newline. A serializing failure
    /// gives an empty line, which closes the connection.
    pub fn to_line(&self) -> Vec<u8> {
        serde_json::to_vec(self).unwrap_or_default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn search() -> SearchRequest {
        SearchRequest {
            query: crate::ReadQuery::new("deploy failed"),
            from_ms: 1_798_150_000_000,
            to_ms: 1_798_236_400_000,
            filter: crate::SearchFilter::ScreenOnly,
            limit: 5,
            offset: 10,
            max_tokens: None,
        }
    }

    #[test]
    fn search_and_read_text_requests_parse_with_their_defaults() {
        let full = r#"{"type":"search","query":"deploy failed","from_ms":1798150000000,"to_ms":1798236400000,"filter":"screen","limit":5,"offset":10}"#;
        assert_eq!(
            serde_json::from_str::<AssistRequest>(full).unwrap(),
            AssistRequest::Search(search())
        );
        let short = r#"{"type":"search","query":"kettle","from_ms":1,"to_ms":2}"#;
        let AssistRequest::Search(parsed) = serde_json::from_str(short).unwrap() else {
            panic!("a search");
        };
        assert_eq!(parsed.filter, crate::SearchFilter::All);
        assert_eq!((parsed.limit, parsed.offset), (20, 0));
        let text = r#"{"type":"read_text","from_ms":1,"to_ms":3,"at_ms":2}"#;
        assert_eq!(
            serde_json::from_str::<AssistRequest>(text).unwrap(),
            AssistRequest::ReadText(ReadTextRequest {
                from_ms: 1,
                to_ms: 3,
                at_ms: 2,
                filter: crate::SearchFilter::All,
                max_tokens: None,
            })
        );
    }

    #[test]
    fn a_read_request_with_an_unknown_wrong_or_missing_field_is_refused() {
        let lines = [
            r#"{"type":"search","query":"a","from_ms":1,"to_ms":2,"limt":3}"#,
            r#"{"type":"search","from_ms":1,"to_ms":2}"#,
            r#"{"type":"search","query":"a","from_ms":1,"to_ms":2,"limit":-1}"#,
            r#"{"type":"search","query":"a","from_ms":"1","to_ms":2}"#,
            r#"{"type":"search","query":"a","from_ms":1,"to_ms":2,"filter":"video"}"#,
            r#"{"type":"read_text","from_ms":1,"to_ms":3}"#,
            r#"{"type":"read_text","from_ms":1,"to_ms":3,"at_ms":2,"minutes":15}"#,
        ];
        for line in lines {
            assert!(
                serde_json::from_str::<AssistRequest>(line).is_err(),
                "{line}"
            );
        }
        let whoami = r#"{"type":"whoami","extra":1}"#;
        assert_eq!(
            serde_json::from_str::<AssistRequest>(whoami).unwrap(),
            AssistRequest::Whoami,
            "whoami keeps its own rule"
        );
    }

    #[test]
    fn read_requests_round_trip_and_hide_the_query_in_debug() {
        let request = AssistRequest::Search(search());
        let json = serde_json::to_string(&request).unwrap();
        assert_eq!(
            serde_json::from_str::<AssistRequest>(&json).unwrap(),
            request
        );
        let shown = format!("{request:?}");
        assert!(!shown.contains("deploy"), "{shown}");
    }

    const CODES: [(AssistErrorCode, &str); 13] = [
        (AssistErrorCode::Unauthorized, "unauthorized"),
        (AssistErrorCode::Removed, "removed"),
        (AssistErrorCode::Expired, "expired"),
        (AssistErrorCode::Locked, "locked"),
        (AssistErrorCode::SourceOff, "source_off"),
        (AssistErrorCode::DailyCapReached, "daily_cap_reached"),
        (AssistErrorCode::LimitsChanged, "limits_changed"),
        (AssistErrorCode::Busy, "busy"),
        (AssistErrorCode::TooManyConnections, "too_many_connections"),
        (AssistErrorCode::RequestTooLarge, "request_too_large"),
        (AssistErrorCode::BadRequest, "bad_request"),
        (AssistErrorCode::ReadTimedOut, "read_timed_out"),
        (AssistErrorCode::Internal, "internal"),
    ];

    fn data() -> WhoamiData {
        WhoamiData {
            id: 7,
            name: "Helper".to_string(),
            max_age_days: Some(30),
            screen: true,
            audio: false,
            allow_locked: false,
            tokens_left_today: 499_000,
            expires_at_ms: 1_800_000_000_000,
            reads_allowed_now: true,
        }
    }

    #[test]
    fn the_assist_hello_round_trips_through_json() {
        let json = r#"{"type":"hello","token":"chra_abc"}"#;
        let hello: AssistHello = serde_json::from_str(json).unwrap();
        assert_eq!(hello.token, "chra_abc");
        assert_eq!(serde_json::to_string(&hello).unwrap(), json);
    }

    #[test]
    fn neither_socket_parses_the_other_sockets_hello() {
        assert!(serde_json::from_str::<AssistHello>(r#"{"type":"hello","secret":"abc"}"#).is_err());
        assert!(
            serde_json::from_str::<crate::Hello>(r#"{"type":"hello","token":"chra_abc"}"#).is_err()
        );
    }

    #[test]
    fn error_codes_use_their_wire_names() {
        for (code, name) in CODES {
            assert_eq!(serde_json::to_value(code).unwrap(), name);
            assert_eq!(
                serde_json::from_value::<AssistErrorCode>(name.into()).unwrap(),
                code
            );
        }
    }

    #[test]
    fn every_error_code_has_its_own_fixed_message() {
        let messages: std::collections::HashSet<&str> =
            CODES.iter().map(|(code, _)| code.message()).collect();
        assert_eq!(messages.len(), CODES.len());
        assert!(messages.iter().all(|m| !m.is_empty() && m.ends_with('.')));
    }

    #[test]
    fn whoami_round_trips_and_an_unknown_request_fails() {
        let json = r#"{"type":"whoami"}"#;
        assert_eq!(
            serde_json::from_str::<AssistRequest>(json).unwrap(),
            AssistRequest::Whoami
        );
        assert_eq!(serde_json::to_string(&AssistRequest::Whoami).unwrap(), json);
        assert!(
            serde_json::from_str::<AssistRequest>(r#"{"type":"set_mic_enabled","enabled":true}"#)
                .is_err()
        );
    }

    #[test]
    fn the_whoami_reply_has_its_wire_shape() {
        let reply = AssistReply::Whoami {
            ok: true,
            data: data(),
        };
        let value: serde_json::Value = serde_json::from_slice(&reply.to_line()).unwrap();
        assert_eq!(
            value,
            serde_json::json!({"type": "whoami", "ok": true, "data": {
                "id": 7, "name": "Helper", "max_age_days": 30, "screen": true,
                "audio": false, "allow_locked": false, "tokens_left_today": 499_000,
                "expires_at_ms": 1_800_000_000_000_i64, "reads_allowed_now": true}})
        );
        let back: WhoamiData = serde_json::from_value(value["data"].clone()).unwrap();
        assert!(back == data());
    }

    #[test]
    fn an_error_reply_carries_its_code_and_fixed_message() {
        let line = AssistReply::error(AssistErrorCode::Busy).to_line();
        let value: serde_json::Value = serde_json::from_slice(&line).unwrap();
        assert_eq!(
            value,
            serde_json::json!({"type": "error", "ok": false, "code": "busy",
                "message": AssistErrorCode::Busy.message()})
        );
    }

    #[test]
    fn whoami_data_debug_leaves_out_the_name() {
        let shown = format!("{:?}", data());
        assert!(!shown.contains("Helper"), "{shown}");
        assert!(shown.contains("tokens_left_today: 499000"), "{shown}");
    }

    /// The `read_text` reply in the daemon guide's "Reads on `assist.sock`".
    const GUIDE_READ_REPLY: &str = r#"{"type":"read","ok":true,"data":{"items":[{"source":"screen","at_ms":1000,"captured_ms":900,"text":"Total\n150","app":"Mail","window_title":"Inbox","text_cut":true},{"source":"system","at_ms":2000,"text":"heard"}],"covered":{"from_ms":500,"to_ms":3000},"rest":{"kind":"text","before":true,"after":false},"not_ready":{"pictures":2,"sound":1},"sources":"all"}}"#;

    #[test]
    fn the_guides_read_reply_parses() {
        let Ok(AssistLine::Read(data)) = AssistLine::parse(GUIDE_READ_REPLY.as_bytes()) else {
            panic!("a read line");
        };
        assert_eq!(data.items.len(), 2);
        let screen = &data.items[0];
        assert_eq!(
            (screen.source, screen.at_ms, screen.captured_ms),
            (ItemSource::Screen, 1000, Some(900))
        );
        assert_eq!(screen.text, "Total\n150");
        assert_eq!(
            (screen.app.as_deref(), screen.window_title.as_deref()),
            (Some("Mail"), Some("Inbox"))
        );
        assert!(screen.text_cut);
        let heard = &data.items[1];
        assert_eq!(
            (
                heard.source,
                heard.captured_ms,
                heard.app.as_deref(),
                heard.text_cut
            ),
            (ItemSource::System, None, None, false)
        );
        assert_eq!(
            data.covered,
            Covered {
                from_ms: 500,
                to_ms: 3000
            }
        );
        assert_eq!(
            data.rest,
            ReadRest::Text {
                before: true,
                after: false
            }
        );
        assert_eq!(
            data.not_ready,
            ReadNotReady {
                pictures: 2,
                sound: 1
            }
        );
        assert_eq!(data.sources, crate::SearchFilter::All);
    }

    #[test]
    fn a_search_reply_parses_with_and_without_next_offset() {
        let line = |rest: &str| {
            format!(
                r#"{{"type":"read","ok":true,"data":{{"items":[{{"source":"mic","at_ms":5,"text":"kettle"}}],"covered":{{"from_ms":0,"to_ms":10}},"rest":{rest},"not_ready":{{"pictures":0,"sound":0}},"sources":"audio"}}}}"#
            )
        };
        let Ok(AssistLine::Read(more)) =
            AssistLine::parse(line(r#"{"kind":"search","next_offset":20}"#).as_bytes())
        else {
            panic!("a read line");
        };
        assert_eq!(
            more.rest,
            ReadRest::Search {
                next_offset: Some(20)
            }
        );
        assert_eq!(more.items[0].source, ItemSource::Mic);
        let Ok(AssistLine::Read(last)) = AssistLine::parse(line(r#"{"kind":"search"}"#).as_bytes())
        else {
            panic!("a read line");
        };
        assert_eq!(last.rest, ReadRest::Search { next_offset: None });
    }

    #[test]
    fn hello_whoami_and_error_lines_parse_and_others_say_why_not() {
        assert_eq!(
            AssistLine::parse(br#"{"type":"hello","ok":true}"#),
            Ok(AssistLine::HelloAck)
        );
        let whoami = AssistReply::Whoami {
            ok: true,
            data: data(),
        }
        .to_line();
        assert_eq!(AssistLine::parse(&whoami), Ok(AssistLine::Whoami));
        let locked = AssistReply::error(AssistErrorCode::Locked).to_line();
        assert_eq!(
            AssistLine::parse(&locked),
            Ok(AssistLine::Error(AssistErrorCode::Locked))
        );
        let others: [(&[u8], ParseError); 6] = [
            (b"not json", ParseError::NotJson),
            (br#"{"type":"hello","ok":false}"#, ParseError::NotOk),
            (
                br#"{"type":"read","ok":false,"data":null}"#,
                ParseError::Shape,
            ),
            (br#"{"type":"read","ok":true}"#, ParseError::Shape),
            (
                br#"{"type":"error","ok":false,"code":"no_such_code","message":"x"}"#,
                ParseError::Shape,
            ),
            (br#"{"type":"set_mic_enabled"}"#, ParseError::Shape),
        ];
        for (line, why) in others {
            assert_eq!(
                AssistLine::parse(line),
                Err(why),
                "{}",
                String::from_utf8_lossy(line)
            );
        }
        let refused = GUIDE_READ_REPLY.replacen(r#""ok":true"#, r#""ok":false"#, 1);
        assert_ne!(refused, GUIDE_READ_REPLY);
        assert_eq!(
            AssistLine::parse(refused.as_bytes()),
            Err(ParseError::NotOk)
        );
    }

    #[test]
    fn max_tokens_round_trips_and_is_left_out_when_absent() {
        let asked = SearchRequest {
            max_tokens: Some(5_000),
            ..search()
        };
        let json = serde_json::to_string(&AssistRequest::Search(asked.clone())).unwrap();
        assert!(json.contains(r#""max_tokens":5000"#), "{json}");
        assert_eq!(
            serde_json::from_str::<AssistRequest>(&json).unwrap(),
            AssistRequest::Search(asked)
        );
        let plain = serde_json::to_string(&AssistRequest::Search(search())).unwrap();
        assert!(!plain.contains("max_tokens"), "{plain}");
        let text = r#"{"type":"read_text","from_ms":1,"to_ms":3,"at_ms":2,"max_tokens":2000}"#;
        let AssistRequest::ReadText(parsed) = serde_json::from_str(text).unwrap() else {
            panic!("a read_text");
        };
        assert_eq!(parsed.max_tokens, Some(2_000));
    }

    #[test]
    fn the_guides_request_lines_parse() {
        let lines = [
            r#"{"type":"search","query":"deploy failed","from_ms":1798150000000,"to_ms":1798236400000,"filter":"all","limit":20,"offset":0}"#,
            r#"{"type":"read_text","from_ms":1798199550000,"to_ms":1798200450000,"at_ms":1798200000000,"filter":"all"}"#,
        ];
        for line in lines {
            assert!(
                serde_json::from_str::<AssistRequest>(line).is_ok(),
                "{line}"
            );
        }
    }

    #[test]
    fn read_data_debug_leaves_out_captured_text() {
        let Ok(AssistLine::Read(data)) = AssistLine::parse(GUIDE_READ_REPLY.as_bytes()) else {
            panic!("a read line");
        };
        let shown = format!("{data:?}");
        for captured in ["Total", "Mail", "Inbox", "heard"] {
            assert!(!shown.contains(captured), "{shown}");
        }
    }
}
