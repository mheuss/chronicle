//! The two MCP tools: their arguments, the checks on them, and the
//! `assist.sock` request each one sends.

use chronicle_ipc::assist::{AssistRequest, ReadTextRequest, SearchRequest};
use chronicle_ipc::{ReadQuery, SearchFilter};
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::{Map, Value};

use crate::errors::InputError;
use crate::render::MAX_TOKENS;
use crate::time::{self, Zone};

pub const SEARCH: &str = "search";
pub const READ_AROUND: &str = "read_around";
const MINUTE_MS: i64 = 60_000;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SearchArgs {
    query: String,
    from: String,
    to: String,
    #[serde(default)]
    sources: Option<String>,
    #[serde(default)]
    limit: Option<i64>,
    #[serde(default)]
    offset: Option<i64>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ReadAroundArgs {
    at: String,
    #[serde(default)]
    minutes: Option<i64>,
    #[serde(default)]
    direction: Option<String>,
    #[serde(default)]
    sources: Option<String>,
}

/// Which way a text read goes from its time.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Direction {
    Around,
    Before,
    After,
}

/// The request `tool` sends for `arguments`, or what is wrong with them.
/// `None` for a tool this helper doesn't have.
pub fn request(
    tool: &str,
    arguments: Option<Map<String, Value>>,
    zone: Zone,
) -> Option<Result<AssistRequest, InputError>> {
    match tool {
        SEARCH => Some(parse::<SearchArgs>(arguments).and_then(|args| search(args, zone))),
        READ_AROUND => {
            Some(parse::<ReadAroundArgs>(arguments).and_then(|args| read_around(args, zone)))
        }
        _ => None,
    }
}

/// The arguments as `T`. A null value is the wrong type, as the schema says.
fn parse<T: DeserializeOwned>(arguments: Option<Map<String, Value>>) -> Result<T, InputError> {
    let arguments = arguments.unwrap_or_default();
    if arguments.values().any(Value::is_null) {
        return Err(InputError::Shape);
    }
    serde_json::from_value(Value::Object(arguments)).map_err(|_| InputError::Shape)
}

fn search(args: SearchArgs, zone: Zone) -> Result<AssistRequest, InputError> {
    let filter = sources(args.sources.as_deref())?;
    let limit = within("limit", args.limit.unwrap_or(20), 1, 50)?;
    let offset = within("offset", args.offset.unwrap_or(0), 0, i64::from(u32::MAX))?;
    let from_ms =
        time::parse(&args.from, zone, false).ok_or(InputError::BadTime { field: "from" })?;
    let to_ms = time::parse(&args.to, zone, true).ok_or(InputError::BadTime { field: "to" })?;
    if from_ms >= to_ms {
        return Err(InputError::FromNotBeforeTo);
    }
    Ok(AssistRequest::Search(SearchRequest {
        query: ReadQuery::new(args.query),
        from_ms,
        to_ms,
        filter,
        limit,
        offset,
        max_tokens: Some(MAX_TOKENS),
    }))
}

fn read_around(args: ReadAroundArgs, zone: Zone) -> Result<AssistRequest, InputError> {
    let filter = sources(args.sources.as_deref())?;
    let minutes = within("minutes", args.minutes.unwrap_or(15), 1, 240)?;
    let direction = direction(args.direction.as_deref())?;
    let at_ms = time::parse(&args.at, zone, false).ok_or(InputError::BadTime { field: "at" })?;
    let (from_ms, to_ms) = window(at_ms, minutes, direction);
    Ok(AssistRequest::ReadText(ReadTextRequest {
        from_ms,
        to_ms,
        at_ms,
        filter,
        max_tokens: Some(MAX_TOKENS),
    }))
}

/// The range a text read covers, end exclusive: `minutes` centered on
/// `at_ms`, ending at it, or starting at it.
pub fn window(at_ms: i64, minutes: u32, direction: Direction) -> (i64, i64) {
    let span = i64::from(minutes) * MINUTE_MS;
    match direction {
        Direction::Around => (
            at_ms.saturating_sub(span / 2),
            at_ms.saturating_add(span - span / 2),
        ),
        Direction::Before => (at_ms.saturating_sub(span), at_ms),
        Direction::After => (at_ms, at_ms.saturating_add(span)),
    }
}

fn within(field: &'static str, value: i64, low: i64, high: i64) -> Result<u32, InputError> {
    let out = InputError::OutOfRange { field, low, high };
    if !(low..=high).contains(&value) {
        return Err(out);
    }
    u32::try_from(value).map_err(|_| out)
}

fn sources(value: Option<&str>) -> Result<SearchFilter, InputError> {
    match value.unwrap_or("all") {
        "all" => Ok(SearchFilter::All),
        "screen" => Ok(SearchFilter::ScreenOnly),
        "audio" => Ok(SearchFilter::AudioOnly),
        _ => Err(InputError::NotOneOf {
            field: "sources",
            values: "all, screen or audio",
        }),
    }
}

fn direction(value: Option<&str>) -> Result<Direction, InputError> {
    match value.unwrap_or("around") {
        "around" => Ok(Direction::Around),
        "before" => Ok(Direction::Before),
        "after" => Ok(Direction::After),
        _ => Err(InputError::NotOneOf {
            field: "direction",
            values: "around, before or after",
        }),
    }
}

#[cfg(test)]
mod tests {
    use chronicle_ipc::assist::{ReadTextRequest, SearchRequest};
    use chronicle_ipc::{ReadQuery, SearchFilter};
    use chrono_tz::America::New_York;
    use serde_json::json;

    use super::*;
    use crate::render::MAX_TOKENS;

    const NY: Zone = Zone::Named(New_York);

    fn ms(rfc3339: &str) -> i64 {
        chrono::DateTime::parse_from_rfc3339(rfc3339)
            .unwrap()
            .timestamp_millis()
    }

    fn args(value: Value) -> Option<Map<String, Value>> {
        value.as_object().cloned()
    }

    #[test]
    fn search_sends_its_fields_with_the_helpers_max_tokens() {
        let arguments = json!({"query": "kettle", "from": "2026-12-28T09:00",
            "to": "2026-12-28T12:00", "sources": "screen", "limit": 5, "offset": 10});
        assert_eq!(
            request(SEARCH, args(arguments), NY),
            Some(Ok(AssistRequest::Search(SearchRequest {
                query: ReadQuery::new("kettle"),
                from_ms: ms("2026-12-28T14:00:00Z"),
                to_ms: ms("2026-12-28T17:00:00Z"),
                filter: SearchFilter::ScreenOnly,
                limit: 5,
                offset: 10,
                max_tokens: Some(MAX_TOKENS),
            })))
        );
    }

    #[test]
    fn search_defaults_to_all_sources_and_twenty_results_from_the_start() {
        let arguments = json!({"query": "kettle", "from": "2026-12-28", "to": "2026-12-28"});
        let Some(Ok(AssistRequest::Search(sent))) = request(SEARCH, args(arguments), NY) else {
            panic!("a search");
        };
        assert_eq!(
            (sent.filter, sent.limit, sent.offset),
            (SearchFilter::All, 20, 0)
        );
        assert_eq!(sent.from_ms, ms("2026-12-28T05:00:00Z"));
        assert_eq!(
            sent.to_ms,
            ms("2026-12-29T05:00:00Z"),
            "a date alone for `to` is that day's end"
        );
    }

    #[test]
    fn read_around_sends_a_window_for_each_direction() {
        let at = ms("2026-12-28T14:00:00Z");
        let cases = [
            ("around", at - 450_000, at + 450_000),
            ("before", at - 900_000, at),
            ("after", at, at + 900_000),
        ];
        for (direction, from_ms, to_ms) in cases {
            let arguments = json!({"at": "2026-12-28T09:00", "direction": direction});
            assert_eq!(
                request(READ_AROUND, args(arguments), NY),
                Some(Ok(AssistRequest::ReadText(ReadTextRequest {
                    from_ms,
                    to_ms,
                    at_ms: at,
                    filter: SearchFilter::All,
                    max_tokens: Some(MAX_TOKENS),
                }))),
                "{direction}"
            );
        }
    }

    #[test]
    fn the_window_splits_its_minutes_and_stays_in_range() {
        assert_eq!(window(0, 1, Direction::Around), (-30_000, 30_000));
        assert_eq!(window(0, 15, Direction::Before), (-900_000, 0));
        assert_eq!(
            window(i64::MAX, 240, Direction::After),
            (i64::MAX, i64::MAX)
        );
    }

    #[test]
    fn bad_arguments_get_their_input_errors() {
        let day = json!({"query": "a", "from": "2026-12-28", "to": "2026-12-29"});
        let with = |key: &str, value: Value| {
            let mut arguments = day.clone();
            arguments[key] = value;
            arguments
        };
        let cases = [
            (
                SEARCH,
                with("from", json!("this morning")),
                InputError::BadTime { field: "from" },
            ),
            (
                SEARCH,
                with("to", json!("noon")),
                InputError::BadTime { field: "to" },
            ),
            (
                SEARCH,
                with("from", json!("2026-12-30")),
                InputError::FromNotBeforeTo,
            ),
            (
                SEARCH,
                with("limit", json!(51)),
                InputError::OutOfRange {
                    field: "limit",
                    low: 1,
                    high: 50,
                },
            ),
            (
                SEARCH,
                with("limit", json!(0)),
                InputError::OutOfRange {
                    field: "limit",
                    low: 1,
                    high: 50,
                },
            ),
            (
                SEARCH,
                with("offset", json!(-1)),
                InputError::OutOfRange {
                    field: "offset",
                    low: 0,
                    high: i64::from(u32::MAX),
                },
            ),
            (
                SEARCH,
                with("sources", json!("video")),
                InputError::NotOneOf {
                    field: "sources",
                    values: "all, screen or audio",
                },
            ),
            (SEARCH, with("limt", json!(3)), InputError::Shape),
            (SEARCH, with("query", json!(7)), InputError::Shape),
            (
                SEARCH,
                json!({"from": "2026-12-28", "to": "2026-12-29"}),
                InputError::Shape,
            ),
            (
                READ_AROUND,
                json!({"at": "2026-12-28T09:00", "minutes": 0}),
                InputError::OutOfRange {
                    field: "minutes",
                    low: 1,
                    high: 240,
                },
            ),
            (
                READ_AROUND,
                json!({"at": "2026-12-28T09:00", "minutes": 241}),
                InputError::OutOfRange {
                    field: "minutes",
                    low: 1,
                    high: 240,
                },
            ),
            (
                READ_AROUND,
                json!({"at": "2026-12-28T09:00", "direction": "sideways"}),
                InputError::NotOneOf {
                    field: "direction",
                    values: "around, before or after",
                },
            ),
            (
                READ_AROUND,
                json!({"at": "yesterday"}),
                InputError::BadTime { field: "at" },
            ),
            (READ_AROUND, json!({}), InputError::Shape),
        ];
        for (tool, arguments, expected) in cases {
            assert_eq!(
                request(tool, args(arguments.clone()), NY),
                Some(Err(expected)),
                "{tool} {arguments}"
            );
        }
        assert_eq!(request(SEARCH, None, NY), Some(Err(InputError::Shape)));
        let optional = [
            (SEARCH, "sources"),
            (SEARCH, "limit"),
            (SEARCH, "offset"),
            (READ_AROUND, "minutes"),
            (READ_AROUND, "direction"),
            (READ_AROUND, "sources"),
        ];
        for (tool, key) in optional {
            let mut arguments = if tool == SEARCH {
                day.clone()
            } else {
                json!({"at": "2026-12-28T09:00"})
            };
            arguments[key] = Value::Null;
            assert_eq!(
                request(tool, args(arguments), NY),
                Some(Err(InputError::Shape)),
                "{tool} {key}: null"
            );
        }
    }

    #[test]
    fn an_unknown_tool_has_no_request() {
        assert_eq!(request("write", args(json!({})), NY), None);
    }
}
