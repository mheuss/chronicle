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
}
