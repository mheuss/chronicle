//! What an assistant is told when a call fails. Every text is fixed or built
//! from fixed parts. None can hold the token, wire text or captured text.

use chronicle_ipc::assist::AssistErrorCode;
use serde_json::json;

/// Why a call returned no data.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CallError {
    NoToken,
    NoDataFolder,
    NotRunning,
    /// A refusal with this code: the daemon's, for the hello or the request,
    /// or the helper's own for a request line over the socket's limit.
    Daemon(AssistErrorCode),
    TimedOut,
    Input(InputError),
    Failed,
}

/// What is wrong with a tool's arguments.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InputError {
    BadTime {
        field: &'static str,
    },
    OutOfRange {
        field: &'static str,
        low: i64,
        high: i64,
    },
    FromNotBeforeTo,
    NotOneOf {
        field: &'static str,
        values: &'static str,
    },
    /// A missing required field, an unknown field, or a value of the wrong type.
    Shape,
}

impl CallError {
    /// The sentence the assistant gets.
    pub fn message(self) -> String {
        match self {
            Self::NoToken => "No Chronicle token is set up for this assistant.".to_owned(),
            Self::NoDataFolder => "Chronicle's data folder can't be found.".to_owned(),
            Self::NotRunning => {
                "Chronicle isn't running, or no assistant is set up in it.".to_owned()
            }
            Self::Daemon(code) => code.message().to_owned(),
            Self::TimedOut => "Chronicle didn't answer in time.".to_owned(),
            Self::Input(input) => input.message(),
            Self::Failed => "Chronicle couldn't answer this request.".to_owned(),
        }
    }

    /// The error as a tool result's JSON text. Like every result, it carries
    /// the present and the zone. A daemon refusal adds its code.
    pub fn to_json(self, now: &str, time_zone: &str) -> String {
        let mut value = json!({"now": now, "time_zone": time_zone, "error": self.message()});
        if let Self::Daemon(code) = self {
            value["code"] = json!(code);
        }
        value.to_string()
    }
}

impl InputError {
    fn message(self) -> String {
        match self {
            Self::BadTime { field } => format!(
                "`{field}` isn't a time Chronicle understands. Use a form like 2026-12-28T09:00 or 2026-12-28T09:00:00-05:00."
            ),
            Self::OutOfRange { field, low, high } => {
                format!("`{field}` must be from {low} to {high}.")
            }
            Self::FromNotBeforeTo => "`from` must come before `to`.".to_owned(),
            Self::NotOneOf { field, values } => format!("`{field}` must be one of {values}."),
            Self::Shape => "The arguments don't match this tool's input schema.".to_owned(),
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::Value;

    use super::*;

    #[test]
    fn each_error_has_its_sentence() {
        let cases = [
            (
                CallError::NoToken,
                "No Chronicle token is set up for this assistant.",
            ),
            (
                CallError::NoDataFolder,
                "Chronicle's data folder can't be found.",
            ),
            (
                CallError::NotRunning,
                "Chronicle isn't running, or no assistant is set up in it.",
            ),
            (CallError::TimedOut, "Chronicle didn't answer in time."),
            (CallError::Failed, "Chronicle couldn't answer this request."),
            (
                CallError::Input(InputError::BadTime { field: "at" }),
                "`at` isn't a time Chronicle understands. Use a form like 2026-12-28T09:00 or 2026-12-28T09:00:00-05:00.",
            ),
            (
                CallError::Input(InputError::OutOfRange {
                    field: "minutes",
                    low: 1,
                    high: 240,
                }),
                "`minutes` must be from 1 to 240.",
            ),
            (
                CallError::Input(InputError::FromNotBeforeTo),
                "`from` must come before `to`.",
            ),
            (
                CallError::Input(InputError::NotOneOf {
                    field: "direction",
                    values: "around, before or after",
                }),
                "`direction` must be one of around, before or after.",
            ),
            (
                CallError::Input(InputError::Shape),
                "The arguments don't match this tool's input schema.",
            ),
        ];
        for (error, expected) in cases {
            assert_eq!(error.message(), expected);
        }
        assert_eq!(
            CallError::Daemon(AssistErrorCode::Locked).message(),
            AssistErrorCode::Locked.message()
        );
    }

    #[test]
    fn an_error_carries_now_and_the_zone_and_a_refusal_its_code() {
        const NOW: &str = "2026-12-28T09:00:00.000-05:00";
        let refused =
            CallError::Daemon(AssistErrorCode::SourceOff).to_json(NOW, "America/New_York");
        let refused: Value = serde_json::from_str(&refused).unwrap();
        assert_eq!(refused["now"], NOW);
        assert_eq!(refused["time_zone"], "America/New_York");
        assert_eq!(refused["code"], "source_off");
        assert_eq!(refused["error"], AssistErrorCode::SourceOff.message());
        let failed: Value =
            serde_json::from_str(&CallError::Failed.to_json(NOW, "America/New_York")).unwrap();
        assert_eq!(failed["now"], NOW);
        assert!(failed.get("code").is_none(), "{failed}");
    }
}
