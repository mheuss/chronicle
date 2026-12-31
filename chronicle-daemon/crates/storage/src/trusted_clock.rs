//! The present that paths deleting by age may trust (ADR-032).
//!
//! Pure. It reads no clock and does no I/O.

use serde::{Deserialize, Serialize};

use crate::error::{Result, StorageError};

/// The `config` key that holds the saved [`ClockState`].
pub const STATE_KEY: &str = "trusted_clock";

/// A gap across a reboot longer than this is doubted.
pub const JUMP_MS: i64 = 24 * 60 * 60 * 1000;

/// How long the clock must agree with the monotonic clock before a doubt is dropped.
pub const CONFIRM_MS: i64 = 24 * 60 * 60 * 1000;

/// The warning for a saved state that can't be used. A constant, so the row's
/// content can't reach the log.
pub const CORRUPT_STATE_LOG: &str =
    "cleanup: config key trusted_clock could not be read; the hold state was reset";

const VERSION: u32 = 1;

/// One reading of the clocks. `None` marks a part that could not be read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClockReading {
    /// The wall clock, in ms since the epoch.
    pub wall_ms: i64,
    /// `CLOCK_MONOTONIC` in ms. It counts through sleep and resets at boot.
    pub mono_ms: Option<i64>,
    /// `kern.bootsessionuuid`.
    pub boot: Option<String>,
}

/// The saved checkpoint and hold.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClockState {
    pub v: u32,
    pub boot: Option<String>,
    pub mono_ms: Option<i64>,
    pub wall_ms: i64,
    pub assess_boot: Option<String>,
    pub assess_mono_ms: Option<i64>,
    pub doubt_ms: i64,
    pub confirmed_ms: i64,
}

/// What the saved row held.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Stored {
    Missing,
    Corrupt,
    Valid(ClockState),
}

impl ClockState {
    /// A checkpoint and assessment at `r`, with no hold.
    pub fn checkpoint(r: &ClockReading) -> Self {
        Self {
            v: VERSION,
            boot: r.boot.clone(),
            mono_ms: r.mono_ms,
            wall_ms: r.wall_ms,
            assess_boot: r.boot.clone(),
            assess_mono_ms: r.mono_ms,
            doubt_ms: 0,
            confirmed_ms: 0,
        }
    }

    pub fn to_json(&self) -> Result<String> {
        serde_json::to_string(self)
            .map_err(|e| StorageError::Other(format!("can't encode the clock state: {e}")))
    }

    fn in_range(&self) -> bool {
        self.v == VERSION
            && self.doubt_ms >= 0
            && (0..=CONFIRM_MS).contains(&self.confirmed_ms)
            && self.mono_ms.is_none_or(|m| m >= 0)
            && self.assess_mono_ms.is_none_or(|m| m >= 0)
    }
}

/// Reads the saved row. Anything but an in-range version 1 state is `Corrupt`.
pub fn parse_state(raw: Option<&str>) -> Stored {
    let Some(raw) = raw else {
        return Stored::Missing;
    };
    match serde_json::from_str::<ClockState>(raw) {
        Ok(state) if state.in_range() => Stored::Valid(state),
        _ => Stored::Corrupt,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: i64 = 1_800_000_000_000;

    fn reading(wall_ms: i64, mono_ms: i64, boot: &str) -> ClockReading {
        ClockReading {
            wall_ms,
            mono_ms: Some(mono_ms),
            boot: Some(boot.into()),
        }
    }

    #[test]
    fn a_state_round_trips_through_its_json() {
        let state = ClockState {
            doubt_ms: 7,
            confirmed_ms: 9,
            ..ClockState::checkpoint(&reading(NOW, 5_000, "a"))
        };
        assert_eq!(
            parse_state(Some(&state.to_json().unwrap())),
            Stored::Valid(state)
        );
    }

    #[test]
    fn a_missing_row_is_missing() {
        assert_eq!(parse_state(None), Stored::Missing);
    }

    #[test]
    fn unparseable_state_is_corrupt() {
        for raw in ["", "not json", "{}", "{\"v\":1}"] {
            assert_eq!(parse_state(Some(raw)), Stored::Corrupt, "{raw:?}");
        }
    }

    #[test]
    fn a_wrong_version_is_corrupt() {
        let state = ClockState {
            v: 2,
            ..ClockState::checkpoint(&reading(NOW, 0, "a"))
        };
        assert_eq!(
            parse_state(Some(&state.to_json().unwrap())),
            Stored::Corrupt
        );
    }

    #[test]
    fn out_of_range_values_are_corrupt() {
        let base = ClockState::checkpoint(&reading(NOW, 0, "a"));
        let bad = [
            ClockState {
                doubt_ms: -1,
                ..base.clone()
            },
            ClockState {
                confirmed_ms: -1,
                ..base.clone()
            },
            ClockState {
                confirmed_ms: CONFIRM_MS + 1,
                ..base.clone()
            },
            ClockState {
                mono_ms: Some(-1),
                ..base.clone()
            },
            ClockState {
                assess_mono_ms: Some(-1),
                ..base.clone()
            },
        ];
        for state in bad {
            assert_eq!(
                parse_state(Some(&state.to_json().unwrap())),
                Stored::Corrupt,
                "{state:?}"
            );
        }
    }

    #[test]
    fn the_corrupt_state_warning_names_the_key() {
        assert!(CORRUPT_STATE_LOG.contains(STATE_KEY));
    }
}
