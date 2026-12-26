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
    let local = now.naive_local();
    let midnight = local.date().and_time(NaiveTime::MIN);
    pick_day_start(
        tz.from_local_datetime(&midnight)
            .map(|start| start.timestamp_millis()),
        now_ms,
        (local - midnight).num_milliseconds(),
    )
}

/// The day's start from the instants that local midnight maps to. A repeated
/// midnight gives the earlier instant, whatever order the time zone lists
/// them in. A midnight with no instant counts back `since_midnight_ms` from
/// `now_ms`. The result is never after `now_ms`.
fn pick_day_start(midnight: LocalResult<i64>, now_ms: i64, since_midnight_ms: i64) -> i64 {
    let start = match midnight {
        LocalResult::Single(start) => start,
        LocalResult::Ambiguous(a, b) => a.min(b),
        LocalResult::None => now_ms - since_midnight_ms,
    };
    start.min(now_ms)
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

    #[test]
    fn a_repeated_midnight_starts_the_day_at_the_earlier_instant() {
        let (first, second) = (MIDNIGHT_MS, MIDNIGHT_MS + HOUR_MS);
        let now = MIDNIGHT_MS + 2 * HOUR_MS;
        assert_eq!(
            pick_day_start(LocalResult::Ambiguous(first, second), now, 0),
            first
        );
        assert_eq!(
            pick_day_start(LocalResult::Ambiguous(second, first), now, 0),
            first,
            "a time zone may list the later instant first"
        );
    }

    #[test]
    fn a_skipped_midnight_counts_back_from_now() {
        assert_eq!(
            pick_day_start(LocalResult::None, NOON_MS, 11 * HOUR_MS),
            NOON_MS - 11 * HOUR_MS
        );
    }

    #[test]
    fn the_day_never_starts_after_now() {
        assert_eq!(
            pick_day_start(LocalResult::Single(NOON_MS + 1), NOON_MS, 0),
            NOON_MS
        );
        assert_eq!(
            pick_day_start(LocalResult::Ambiguous(NOON_MS + 1, NOON_MS + 2), NOON_MS, 0),
            NOON_MS
        );
    }
}
