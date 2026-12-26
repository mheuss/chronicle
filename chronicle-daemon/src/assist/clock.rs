#![cfg_attr(not(test), expect(dead_code, reason = "no caller yet"))]
//! Wall-clock time for the assistant list: expiry and the start of the local day.

use chrono::{LocalResult, NaiveTime, TimeZone};

/// The wall clock the assistant list reads. Tests inject their own.
pub trait Clock: Send + Sync + 'static {
    /// Milliseconds since the Unix epoch.
    fn now_ms(&self) -> i64;
    /// The first instant of the local day that holds `now_ms`, on the Mac's
    /// time zone now. It is never after `now_ms`.
    fn day_start_ms(&self, now_ms: i64) -> i64;
}

/// The Mac's clock and time zone.
pub struct SystemClock;

impl Clock for SystemClock {
    fn now_ms(&self) -> i64 {
        chrono::Utc::now().timestamp_millis()
    }

    fn day_start_ms(&self, now_ms: i64) -> i64 {
        day_start_in(&chrono::Local, now_ms)
    }
}

/// The first instant of the local day that holds `now_ms`, in `tz`.
fn day_start_in<Tz: TimeZone>(tz: &Tz, now_ms: i64) -> i64 {
    let Some(now) = tz.timestamp_millis_opt(now_ms).single() else {
        return now_ms;
    };
    let today = now.naive_local().date();
    let on_today = |ms: i64| {
        tz.timestamp_millis_opt(ms)
            .single()
            .is_some_and(|t| t.naive_local().date() == today)
    };
    let midnight = tz
        .from_local_datetime(&today.and_time(NaiveTime::MIN))
        .map(|start| start.timestamp_millis());
    pick_day_start(midnight, now_ms, on_today)
}

/// How far back from now the search for the day's first instant looks. It
/// covers a day that a daylight saving change makes longer.
const SEARCH_BACK_MS: i64 = 26 * 60 * 60 * 1000;

/// The day's first instant: the earliest of the instants that local midnight
/// maps to that is on today's date and not after `now_ms`. When none is, as
/// when clocks jump from before midnight to after it, it is the first instant
/// on today's date, found by halving. `on_today(now_ms)` must hold.
fn pick_day_start(midnight: LocalResult<i64>, now_ms: i64, on_today: impl Fn(i64) -> bool) -> i64 {
    let candidates = match midnight {
        LocalResult::Single(start) => [Some(start), None],
        LocalResult::Ambiguous(a, b) => [Some(a), Some(b)],
        LocalResult::None => [None, None],
    };
    let first = candidates
        .into_iter()
        .flatten()
        .filter(|&start| start <= now_ms && on_today(start))
        .min();
    first.unwrap_or_else(|| {
        let (mut before, mut on) = (now_ms - SEARCH_BACK_MS, now_ms);
        while on - before > 1 {
            let mid = before + (on - before) / 2;
            if on_today(mid) {
                on = mid;
            } else {
                before = mid;
            }
        }
        on
    })
}

/// A clock a test sets, on a fixed offset from UTC.
#[cfg(test)]
pub struct TestClock {
    now_ms: std::sync::atomic::AtomicI64,
    utc_offset_secs: std::sync::atomic::AtomicI32,
}

#[cfg(test)]
impl TestClock {
    pub fn new(now_ms: i64, utc_offset_secs: i32) -> Self {
        Self {
            now_ms: std::sync::atomic::AtomicI64::new(now_ms),
            utc_offset_secs: std::sync::atomic::AtomicI32::new(utc_offset_secs),
        }
    }

    pub fn set_now_ms(&self, now_ms: i64) {
        self.now_ms
            .store(now_ms, std::sync::atomic::Ordering::SeqCst);
    }

    pub fn set_utc_offset_secs(&self, utc_offset_secs: i32) {
        self.utc_offset_secs
            .store(utc_offset_secs, std::sync::atomic::Ordering::SeqCst);
    }
}

#[cfg(test)]
impl Clock for TestClock {
    fn now_ms(&self) -> i64 {
        self.now_ms.load(std::sync::atomic::Ordering::SeqCst)
    }

    fn day_start_ms(&self, now_ms: i64) -> i64 {
        let secs = self
            .utc_offset_secs
            .load(std::sync::atomic::Ordering::SeqCst);
        let offset = chrono::FixedOffset::east_opt(secs).expect("an offset under a day");
        day_start_in(&offset, now_ms)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::assist::testing::{HOUR_MS, MIDNIGHT_MS, NOON_MS};

    #[test]
    fn the_day_starts_at_midnight_on_the_clocks_offset() {
        let clock = TestClock::new(NOON_MS, 0);
        assert_eq!(clock.day_start_ms(NOON_MS), MIDNIGHT_MS);
        assert_eq!(
            clock.day_start_ms(MIDNIGHT_MS),
            MIDNIGHT_MS,
            "midnight starts its own day"
        );
        assert_eq!(
            clock.day_start_ms(MIDNIGHT_MS - 1),
            MIDNIGHT_MS - 24 * HOUR_MS
        );
        clock.set_utc_offset_secs(-5 * 3600);
        assert_eq!(
            clock.day_start_ms(NOON_MS),
            MIDNIGHT_MS + 5 * HOUR_MS,
            "07:00 at UTC-5: the day began at 05:00 UTC"
        );
        clock.set_utc_offset_secs(9 * 3600);
        assert_eq!(
            clock.day_start_ms(NOON_MS),
            MIDNIGHT_MS - 9 * HOUR_MS,
            "21:00 at UTC+9: the day began at 15:00 UTC the day before"
        );
        clock.set_now_ms(NOON_MS + 1);
        assert_eq!(clock.now_ms(), NOON_MS + 1);
    }

    /// Only the local date is checked: on a day whose midnight a clock change
    /// skips, the day's first instant isn't 00:00.
    #[test]
    fn the_system_clock_day_starts_on_todays_local_date_before_now() {
        let clock = SystemClock;
        let now = clock.now_ms();
        let start = clock.day_start_ms(now);
        assert!(start <= now && now - start < 25 * HOUR_MS, "{start} {now}");
        let local = |ms| chrono::Local.timestamp_millis_opt(ms).single().unwrap();
        assert_eq!(local(start).date_naive(), local(now).date_naive());
    }

    /// A day that starts at `start_ms`, as `pick_day_start`'s date test.
    fn from(start_ms: i64) -> impl Fn(i64) -> bool {
        move |ms| ms >= start_ms
    }

    #[test]
    fn a_midnight_repeated_within_the_day_starts_it_at_the_earlier_instant() {
        let (first, second) = (MIDNIGHT_MS, MIDNIGHT_MS + HOUR_MS);
        let now = MIDNIGHT_MS + 2 * HOUR_MS;
        let ambiguous = |a, b| LocalResult::Ambiguous(a, b);
        assert_eq!(
            pick_day_start(ambiguous(first, second), now, from(first)),
            first
        );
        assert_eq!(
            pick_day_start(ambiguous(second, first), now, from(first)),
            first,
            "a time zone may list the later instant first"
        );
    }

    #[test]
    fn a_midnight_repeated_across_the_days_edge_starts_it_at_the_instant_on_its_date() {
        // Clocks go back from 24:00 to 23:00: the earlier midnight is the
        // previous day's 24:00, so the day starts at the later one.
        let (previous, own) = (MIDNIGHT_MS - HOUR_MS, MIDNIGHT_MS);
        assert_eq!(
            pick_day_start(LocalResult::Ambiguous(own, previous), NOON_MS, from(own)),
            own
        );
    }

    #[test]
    fn a_skipped_midnight_starts_the_day_where_its_date_begins() {
        // Clocks go forward from 23:30 to 00:30: the day's first instant is
        // the end of the gap, half an hour after midnight's slot.
        let begins = MIDNIGHT_MS + HOUR_MS / 2;
        assert_eq!(
            pick_day_start(LocalResult::None, NOON_MS, from(begins)),
            begins
        );
    }

    #[test]
    fn the_day_never_starts_after_now() {
        let start = MIDNIGHT_MS;
        assert_eq!(
            pick_day_start(LocalResult::Single(NOON_MS + 1), NOON_MS, from(start)),
            start
        );
        assert_eq!(
            pick_day_start(
                LocalResult::Ambiguous(NOON_MS + 1, NOON_MS + 2),
                NOON_MS,
                from(start)
            ),
            start
        );
    }
}
