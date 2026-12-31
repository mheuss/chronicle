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

/// The fixed part of the tolerance when a cleanup run assesses the clock.
const ASSESS_TOLERANCE_MS: i64 = 60_000;

/// The fixed part of the tolerance for an hourly checkpoint refresh. Tighter
/// than an assessment's, to limit how much small steps add up between
/// assessments.
const REFRESH_TOLERANCE_MS: i64 = 5_000;

/// The end of the year 9999 in milliseconds. A saved wall time or doubt past it
/// is corrupt, so its arithmetic can't overflow on every run.
const MAX_STATE_MS: i64 = 253_402_300_799_999;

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

/// Where a cleanup run gets its reading. The run takes it once, under its write
/// lock, so a checkpoint saved while the run waited can't be newer than it.
pub trait ReadClock: Send + 'static {
    fn read_clock(self) -> ClockReading;
}

/// A fixed reading, for tests.
impl ReadClock for ClockReading {
    fn read_clock(self) -> ClockReading {
        self
    }
}

impl<F: FnOnce() -> ClockReading + Send + 'static> ReadClock for F {
    fn read_clock(self) -> ClockReading {
        self()
    }
}

/// The saved checkpoint and hold.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClockState {
    pub v: u32,
    pub boot: Option<String>,
    pub mono_ms: Option<i64>,
    pub wall_ms: i64,
    // Every writer sets the assess point equal to the checkpoint. Both stay in
    // the format, so a later rule can split them without a new version.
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
            && (0..=MAX_STATE_MS).contains(&self.wall_ms)
            && (0..=MAX_STATE_MS).contains(&self.doubt_ms)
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

/// What a cleanup run may take as the present, and the state to save.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Assessment {
    /// `wall_ms - doubt_ms`.
    pub trusted_ms: i64,
    pub doubt_ms: i64,
    /// How far the clock moved against the monotonic clock within one boot,
    /// when it moved past the tolerance.
    pub step_ms: Option<i64>,
    /// True when this assessment dropped a doubt after 24 h of agreement.
    pub accepted: bool,
    pub state: ClockState,
}

/// Works out the trusted present for `r`. `newest_stamp` counts only when there
/// is no saved state.
pub fn assess(
    prev: Option<&ClockState>,
    r: &ClockReading,
    newest_stamp: Option<i64>,
) -> Result<Assessment> {
    let mut doubt = prev.map_or(0, |p| p.doubt_ms.max(0));
    let mut confirmed = prev.map_or(0, |p| p.confirmed_ms);
    // Refreshes can earn the 24 h between runs. That hold is accepted before
    // this reading's own gap can start a new one.
    let mut accepted = doubt > 0 && confirmed >= CONFIRM_MS;
    if accepted {
        doubt = 0;
        confirmed = 0;
    }
    let mut step_ms = None;
    match prev.and_then(|p| same_boot(p, r).map(|elapsed| (p, elapsed))) {
        Some((p, elapsed)) => {
            let moved = sub(r.wall_ms, add(p.wall_ms, elapsed)?)?;
            if agrees(moved, elapsed)? {
                confirmed = add(confirmed, since_assessment(p, r))?.min(CONFIRM_MS);
            } else {
                doubt = add(doubt, moved)?.max(0);
                confirmed = 0;
                step_ms = Some(moved);
            }
        }
        None => {
            let anchor = match prev {
                Some(p) => Some(p.wall_ms),
                None => newest_stamp,
            };
            if let Some(anchor) = anchor {
                let gap = sub(r.wall_ms, anchor)?;
                if gap > JUMP_MS {
                    doubt = add(doubt, sub(gap, JUMP_MS)?)?;
                    confirmed = 0;
                }
            }
        }
    }
    let accepted_now = doubt > 0 && confirmed >= CONFIRM_MS;
    if accepted_now || doubt == 0 {
        doubt = 0;
        confirmed = 0;
    }
    accepted |= accepted_now;
    // Saturates, so a hold past the bound stays readable and can still be
    // accepted. A larger doubt only deletes less.
    let doubt = doubt.min(MAX_STATE_MS);
    let state = ClockState {
        doubt_ms: doubt,
        confirmed_ms: confirmed,
        ..ClockState::checkpoint(r)
    };
    // A state the reader would call corrupt would drop the hold on the next run,
    // so it is an error here and nothing is saved or deleted.
    if !state.in_range() {
        return Err(overflow());
    }
    Ok(Assessment {
        trusted_ms: sub(r.wall_ms, doubt)?,
        doubt_ms: doubt,
        step_ms,
        accepted,
        state,
    })
}

/// `prev` with its checkpoint and assess point moved to `r`, or `None` unless
/// `r` is in the same boot and the clock agrees within 5 s plus 0.1% of the
/// time elapsed. A hold gains the agreeing time as confirmation. The doubt
/// never changes here.
pub fn refresh(prev: &ClockState, r: &ClockReading) -> Option<ClockState> {
    let elapsed = same_boot(prev, r)?;
    let moved = r.wall_ms.checked_sub(prev.wall_ms.checked_add(elapsed)?)?;
    if !agrees_within(REFRESH_TOLERANCE_MS, moved, elapsed).ok()? {
        return None;
    }
    let confirmed_ms = if prev.doubt_ms > 0 {
        prev.confirmed_ms
            .checked_add(since_assessment(prev, r))?
            .min(CONFIRM_MS)
    } else {
        prev.confirmed_ms
    };
    Some(ClockState {
        boot: r.boot.clone(),
        mono_ms: r.mono_ms,
        wall_ms: r.wall_ms,
        assess_boot: r.boot.clone(),
        assess_mono_ms: r.mono_ms,
        confirmed_ms,
        ..prev.clone()
    })
    .filter(ClockState::in_range)
}

/// The monotonic time since `p`'s checkpoint, when `r` is in the same boot.
fn same_boot(p: &ClockState, r: &ClockReading) -> Option<i64> {
    let (Some(saved), Some(now), Some(then), Some(mono)) = (&p.boot, &r.boot, p.mono_ms, r.mono_ms)
    else {
        return None;
    };
    (saved == now && mono >= then).then(|| mono - then)
}

/// The monotonic time since the last assessment, or 0 when it was in another
/// boot.
fn since_assessment(p: &ClockState, r: &ClockReading) -> i64 {
    match (&p.assess_boot, &r.boot, p.assess_mono_ms, r.mono_ms) {
        (Some(saved), Some(now), Some(then), Some(mono)) if saved == now && mono >= then => {
            mono - then
        }
        _ => 0,
    }
}

fn agrees(moved: i64, elapsed: i64) -> Result<bool> {
    agrees_within(ASSESS_TOLERANCE_MS, moved, elapsed)
}

fn agrees_within(base_ms: i64, moved: i64, elapsed: i64) -> Result<bool> {
    let limit = add(base_ms, elapsed / 1000)?;
    Ok(moved.checked_abs().ok_or_else(overflow)? <= limit)
}

fn add(a: i64, b: i64) -> Result<i64> {
    a.checked_add(b).ok_or_else(overflow)
}

fn sub(a: i64, b: i64) -> Result<i64> {
    a.checked_sub(b).ok_or_else(overflow)
}

fn overflow() -> StorageError {
    StorageError::Other("the trusted clock's arithmetic overflowed".into())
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
            ClockState {
                wall_ms: -1,
                ..base.clone()
            },
            ClockState {
                wall_ms: MAX_STATE_MS + 1,
                ..base.clone()
            },
            ClockState {
                doubt_ms: MAX_STATE_MS + 1,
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

    const HOUR: i64 = 60 * 60 * 1000;
    const DAY: i64 = 24 * HOUR;

    fn held(
        wall_ms: i64,
        mono_ms: i64,
        boot: &str,
        doubt_ms: i64,
        confirmed_ms: i64,
    ) -> ClockState {
        ClockState {
            doubt_ms,
            confirmed_ms,
            ..ClockState::checkpoint(&reading(wall_ms, mono_ms, boot))
        }
    }

    #[test]
    fn same_boot_agreeing_clock_is_trusted_however_old_the_newest_row() {
        let prev = held(NOW, 1_000, "a", 0, 0);
        let r = reading(NOW + 40 * DAY, 1_000 + 40 * DAY, "a");
        let a = assess(Some(&prev), &r, Some(NOW - 50 * DAY)).unwrap();
        assert_eq!((a.trusted_ms, a.doubt_ms, a.step_ms), (r.wall_ms, 0, None));
    }

    #[test]
    fn same_boot_step_ahead_starts_a_hold() {
        let prev = held(NOW, 1_000, "a", 0, 0);
        let r = reading(NOW + HOUR + 60 * DAY, 1_000 + HOUR, "a");
        let a = assess(Some(&prev), &r, None).unwrap();
        assert_eq!(a.doubt_ms, 60 * DAY);
        assert_eq!(a.trusted_ms, NOW + HOUR);
        assert_eq!(a.step_ms, Some(60 * DAY));
        assert_eq!(a.state.confirmed_ms, 0);
    }

    #[test]
    fn same_boot_step_back_shrinks_doubt_not_below_zero() {
        let prev = held(NOW, 1_000, "a", 10 * HOUR, 0);
        let back = assess(
            Some(&prev),
            &reading(NOW + HOUR - 4 * HOUR, 1_000 + HOUR, "a"),
            None,
        );
        assert_eq!(back.unwrap().doubt_ms, 6 * HOUR);
        let past = assess(
            Some(&prev),
            &reading(NOW + HOUR - 20 * HOUR, 1_000 + HOUR, "a"),
            None,
        );
        assert_eq!(past.unwrap().doubt_ms, 0);
    }

    #[test]
    fn a_monotonic_value_below_the_saved_one_takes_the_new_boot_rule() {
        let prev = held(NOW, 5_000_000, "a", 0, 0);
        let a = assess(Some(&prev), &reading(NOW + 2 * DAY, 1_000, "a"), None).unwrap();
        assert_eq!(a.doubt_ms, DAY);
        assert_eq!(a.step_ms, None);
    }

    #[test]
    fn the_same_boot_tolerance_is_60s_plus_a_thousandth() {
        let prev = held(NOW, 1_000, "a", 0, 0);
        let elapsed = 1_000_000;
        let inside = reading(NOW + elapsed + 61_000, 1_000 + elapsed, "a");
        assert_eq!(assess(Some(&prev), &inside, None).unwrap().step_ms, None);
        let outside = reading(NOW + elapsed + 61_001, 1_000 + elapsed, "a");
        assert_eq!(
            assess(Some(&prev), &outside, None).unwrap().step_ms,
            Some(61_001)
        );
    }

    #[test]
    fn new_boot_gap_over_24h_starts_a_hold() {
        let prev = held(NOW, 1_000, "a", 0, 0);
        let a = assess(Some(&prev), &reading(NOW + 60 * DAY, 50, "b"), None).unwrap();
        assert_eq!(a.doubt_ms, 59 * DAY);
        assert_eq!(a.trusted_ms, NOW + DAY);
    }

    #[test]
    fn a_new_boot_id_takes_the_new_boot_rule_even_with_a_later_monotonic_value() {
        let prev = held(NOW, 1_000, "a", 0, 0);
        let r = reading(NOW + 2 * DAY, 1_000 + HOUR, "b");
        let a = assess(Some(&prev), &r, None).unwrap();
        assert_eq!((a.doubt_ms, a.step_ms), (DAY, None));
    }

    #[test]
    fn new_boot_gap_under_24h_passes() {
        let prev = held(NOW, 1_000, "a", 0, 0);
        let r = reading(NOW + 20 * HOUR, 50, "b");
        let a = assess(Some(&prev), &r, None).unwrap();
        assert_eq!((a.trusted_ms, a.doubt_ms), (r.wall_ms, 0));
    }

    #[test]
    fn new_boot_ignores_rows_captured_under_the_jumped_clock() {
        let prev = held(NOW, 1_000, "a", 0, 0);
        let r = reading(NOW + 60 * DAY, 50, "b");
        let a = assess(Some(&prev), &r, Some(r.wall_ms - 60_000)).unwrap();
        assert_eq!(a.doubt_ms, 59 * DAY);
    }

    #[test]
    fn new_boot_with_a_hold_carries_doubt_when_rows_followed_the_jump() {
        let prev = held(NOW + 60 * DAY, 9_000, "a", 59 * DAY, 3 * HOUR);
        let r = reading(NOW + 60 * DAY + 10 * HOUR, 20, "b");
        let a = assess(Some(&prev), &r, Some(r.wall_ms - 1_000)).unwrap();
        assert_eq!(a.doubt_ms, 59 * DAY);
        assert_eq!(a.state.confirmed_ms, 3 * HOUR);
    }

    #[test]
    fn new_boot_with_the_wall_clock_behind_the_checkpoint_keeps_doubt() {
        let prev = held(NOW, 1_000, "a", 59 * DAY, 0);
        let r = reading(NOW - 30 * DAY, 50, "b");
        let a = assess(Some(&prev), &r, None).unwrap();
        assert_eq!(a.doubt_ms, 59 * DAY);
        assert_eq!(a.trusted_ms, r.wall_ms - 59 * DAY);
    }

    #[test]
    fn confirmation_carries_across_a_reboot_that_adds_no_doubt() {
        let prev = held(NOW, 1_000, "a", 5 * HOUR, 20 * HOUR);
        let a = assess(Some(&prev), &reading(NOW + 12 * HOUR, 50, "b"), None).unwrap();
        assert_eq!((a.doubt_ms, a.state.confirmed_ms), (5 * HOUR, 20 * HOUR));
    }

    #[test]
    fn a_reboot_that_adds_doubt_resets_confirmation() {
        let prev = held(NOW, 1_000, "a", 5 * HOUR, 20 * HOUR);
        let a = assess(Some(&prev), &reading(NOW + 30 * HOUR, 50, "b"), None).unwrap();
        assert_eq!((a.doubt_ms, a.state.confirmed_ms), (11 * HOUR, 0));
    }

    #[test]
    fn a_same_boot_disagreement_resets_confirmation() {
        let prev = held(NOW, 1_000, "a", 5 * HOUR, 20 * HOUR);
        let r = reading(NOW + HOUR + 2 * HOUR, 1_000 + HOUR, "a");
        let a = assess(Some(&prev), &r, None).unwrap();
        assert_eq!((a.doubt_ms, a.state.confirmed_ms), (7 * HOUR, 0));
    }

    #[test]
    fn confirmation_at_24h_minus_1ms_holds_and_at_24h_accepts() {
        let prev = held(NOW, 1_000, "a", 5 * HOUR, CONFIRM_MS - 10);
        let short = assess(Some(&prev), &reading(NOW + 9, 1_009, "a"), None).unwrap();
        assert_eq!(
            (short.doubt_ms, short.state.confirmed_ms, short.accepted),
            (5 * HOUR, CONFIRM_MS - 1, false)
        );
        let r = reading(NOW + 10, 1_010, "a");
        let full = assess(Some(&prev), &r, None).unwrap();
        assert_eq!(
            (full.doubt_ms, full.state.confirmed_ms, full.accepted),
            (0, 0, true)
        );
        assert_eq!(full.trusted_ms, r.wall_ms);
    }

    #[test]
    fn a_failed_reading_takes_the_new_boot_rule() {
        let prev = held(NOW, 1_000, "a", 0, 0);
        for r in [
            ClockReading {
                wall_ms: NOW + 2 * DAY,
                mono_ms: None,
                boot: Some("a".into()),
            },
            ClockReading {
                wall_ms: NOW + 2 * DAY,
                mono_ms: Some(1_000 + 2 * DAY),
                boot: None,
            },
        ] {
            assert_eq!(
                assess(Some(&prev), &r, None).unwrap().doubt_ms,
                DAY,
                "{r:?}"
            );
        }
    }

    #[test]
    fn a_state_written_after_a_failed_read_never_counts_as_same_boot() {
        let failed = ClockReading {
            wall_ms: NOW,
            mono_ms: None,
            boot: None,
        };
        let first = assess(None, &failed, None).unwrap();
        let a = assess(
            Some(&first.state),
            &reading(NOW + 2 * DAY, 1_000, "a"),
            None,
        )
        .unwrap();
        assert_eq!(a.doubt_ms, DAY);
    }

    #[test]
    fn no_state_measures_from_the_newest_stamp() {
        let r = reading(NOW, 1_000, "a");
        assert_eq!(
            assess(None, &r, Some(NOW - 3 * DAY)).unwrap().doubt_ms,
            2 * DAY
        );
        assert_eq!(assess(None, &r, Some(NOW - HOUR)).unwrap().doubt_ms, 0);
    }

    #[test]
    fn no_state_and_no_stamps_trusts_the_wall_clock() {
        let r = reading(NOW, 1_000, "a");
        let a = assess(None, &r, None).unwrap();
        assert_eq!((a.trusted_ms, a.doubt_ms), (NOW, 0));
    }

    #[test]
    fn a_negative_saved_doubt_never_puts_trusted_time_ahead_of_the_wall_clock() {
        let prev = held(NOW, 1_000, "a", -5 * HOUR, 0);
        let r = reading(NOW + HOUR, 50, "b");
        let a = assess(Some(&prev), &r, None).unwrap();
        assert_eq!((a.trusted_ms, a.doubt_ms), (r.wall_ms, 0));
    }

    #[test]
    fn a_reading_past_the_state_bound_is_an_error_and_saves_nothing() {
        let prev = held(NOW, 1_000, "a", 0, 0);
        let past = reading(MAX_STATE_MS + 1, 1_000 + HOUR, "a");
        assert!(assess(Some(&prev), &past, None).is_err());
        assert_eq!(refresh(&prev, &past), None);
        let before_epoch = reading(-1, 1_000 + HOUR, "b");
        assert!(assess(Some(&prev), &before_epoch, None).is_err());
        let near = held(MAX_STATE_MS - 1_000, 1_000, "a", 0, 0);
        let agreeing = reading(MAX_STATE_MS - 1_000 + HOUR, 1_000 + HOUR, "a");
        assert_eq!(
            refresh(&near, &agreeing),
            None,
            "it agrees but crosses the bound"
        );
    }

    #[test]
    fn a_doubt_past_the_state_bound_saturates_and_can_still_be_accepted() {
        let prev = held(NOW, 1_000, "a", MAX_STATE_MS - HOUR, 0);
        let r = reading(NOW + HOUR + 2 * HOUR, 1_000 + HOUR, "a");
        let held = assess(Some(&prev), &r, None).unwrap();
        assert_eq!(held.doubt_ms, MAX_STATE_MS);
        let later = reading(r.wall_ms + CONFIRM_MS, 1_000 + HOUR + CONFIRM_MS, "a");
        let a = assess(Some(&held.state), &later, None).unwrap();
        assert!(a.accepted, "24 h of agreement still drops a saturated hold");
        assert_eq!(a.trusted_ms, later.wall_ms);
    }

    #[test]
    fn overflow_is_an_error() {
        let prev = held(i64::MIN, 0, "a", 0, 0);
        assert!(assess(Some(&prev), &reading(i64::MAX, 0, "b"), None).is_err());
    }

    #[test]
    fn an_assessment_saves_the_reading_as_its_checkpoint() {
        let r = reading(NOW, 1_000, "a");
        let state = assess(None, &r, None).unwrap().state;
        assert_eq!(state, ClockState::checkpoint(&r));
    }

    #[test]
    fn an_agreeing_refresh_moves_the_checkpoint_and_the_assess_point() {
        let prev = held(NOW, 1_000, "a", 0, 0);
        let r = reading(NOW + HOUR, 1_000 + HOUR, "a");
        let next = refresh(&prev, &r).unwrap();
        assert_eq!((next.wall_ms, next.mono_ms), (r.wall_ms, r.mono_ms));
        assert_eq!(
            (next.assess_boot, next.assess_mono_ms),
            (r.boot.clone(), r.mono_ms)
        );
        assert_eq!((next.doubt_ms, next.confirmed_ms), (0, 0));
    }

    #[test]
    fn an_agreeing_refresh_adds_confirmation_to_a_hold() {
        let prev = held(NOW, 1_000, "a", 5 * HOUR, 3 * HOUR);
        let next = refresh(&prev, &reading(NOW + HOUR, 1_000 + HOUR, "a")).unwrap();
        assert_eq!((next.doubt_ms, next.confirmed_ms), (5 * HOUR, 4 * HOUR));
    }

    #[test]
    fn a_refresh_that_sees_a_step_returns_nothing() {
        let prev = held(NOW, 1_000, "a", 5 * HOUR, 3 * HOUR);
        assert_eq!(
            refresh(&prev, &reading(NOW + HOUR + 10 * DAY, 1_000 + HOUR, "a")),
            None
        );
    }

    #[test]
    fn a_refresh_then_an_assessment_counts_the_time_once() {
        let prev = held(NOW, 1_000, "a", 5 * HOUR, 0);
        let refreshed = refresh(&prev, &reading(NOW + HOUR, 1_000 + HOUR, "a")).unwrap();
        let r = reading(NOW + 2 * HOUR, 1_000 + 2 * HOUR, "a");
        let a = assess(Some(&refreshed), &r, None).unwrap();
        assert_eq!((a.doubt_ms, a.state.confirmed_ms), (5 * HOUR, 2 * HOUR));
    }

    #[test]
    fn earned_confirmation_is_accepted_before_a_new_gap_is_doubted() {
        let prev = held(NOW, 1_000, "a", 40 * HOUR, CONFIRM_MS);
        let a = assess(Some(&prev), &reading(NOW + 67 * HOUR, 50, "b"), None).unwrap();
        assert!(a.accepted);
        assert_eq!((a.doubt_ms, a.state.confirmed_ms), (43 * HOUR, 0));
    }

    /// Five hours a day, Monday to Friday, with the Mac off at night and over
    /// the weekend. Each boot's first run is at +3 min.
    #[test]
    fn five_hour_weekdays_confirm_by_friday_and_monday_accepts() {
        const MIN: i64 = 60 * 1000;
        let monday = NOW;
        let mut state = held(monday + 3 * MIN, 3 * MIN, "d0", 40 * HOUR, 0);
        for day in 0..5 {
            let boot = format!("d{day}");
            let start = monday + day * DAY;
            if day > 0 {
                let r = reading(start + 3 * MIN, 3 * MIN, &boot);
                let a = assess(Some(&state), &r, None).unwrap();
                assert_eq!(a.doubt_ms, 40 * HOUR, "day {day}: a night adds no doubt");
                state = a.state;
            }
            for mono in [HOUR, 2 * HOUR, 3 * HOUR, 4 * HOUR, 5 * HOUR] {
                state = refresh(&state, &reading(start + mono, mono, &boot)).unwrap();
            }
            if day == 3 {
                assert!(state.confirmed_ms < CONFIRM_MS, "not yet by Thursday");
            }
        }
        assert_eq!(state.confirmed_ms, CONFIRM_MS, "confirmed by Friday");
        let next_monday = reading(monday + 7 * DAY + 3 * MIN, 3 * MIN, "next");
        let a = assess(Some(&state), &next_monday, None).unwrap();
        assert!(a.accepted, "Monday's first run accepts the old hold");
        assert_eq!(
            a.doubt_ms,
            67 * HOUR + 3 * MIN - JUMP_MS,
            "only the weekend"
        );
    }

    #[test]
    fn a_refresh_does_not_absorb_a_30s_step_that_an_assessment_would() {
        let prev = held(NOW, 1_000, "a", 0, 0);
        let r = reading(NOW + HOUR + 30_000, 1_000 + HOUR, "a");
        assert_eq!(refresh(&prev, &r), None);
        assert_eq!(assess(Some(&prev), &r, None).unwrap().step_ms, None);
        let inside = reading(NOW + HOUR + 8_600, 1_000 + HOUR, "a");
        assert!(refresh(&prev, &inside).is_some());
        let outside = reading(NOW + HOUR + 8_601, 1_000 + HOUR, "a");
        assert_eq!(refresh(&prev, &outside), None);
    }

    #[test]
    fn a_refresh_on_a_new_boot_returns_nothing() {
        let prev = held(NOW, 1_000, "a", 0, 0);
        assert_eq!(
            refresh(&prev, &reading(NOW + HOUR, 1_000 + HOUR, "b")),
            None
        );
    }

    #[test]
    fn a_refresh_after_a_failed_read_returns_nothing() {
        let prev = held(NOW, 1_000, "a", 0, 0);
        for r in [
            ClockReading {
                wall_ms: NOW + HOUR,
                mono_ms: None,
                boot: Some("a".into()),
            },
            ClockReading {
                wall_ms: NOW + HOUR,
                mono_ms: Some(1_000 + HOUR),
                boot: None,
            },
        ] {
            assert_eq!(refresh(&prev, &r), None, "{r:?}");
        }
    }
}
