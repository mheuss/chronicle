//! ISO 8601 times in and out, in the Mac's time zone at the moment of a call.

use chrono::{
    DateTime, FixedOffset, LocalResult, NaiveDate, NaiveDateTime, NaiveTime, Offset, SecondsFormat,
    TimeDelta, TimeZone, Utc,
};
use chrono_tz::Tz;

/// The zone one call works in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Zone {
    /// A named IANA zone.
    Named(Tz),
    /// The system zone, for a name that can't be read or that chrono-tz doesn't know.
    Local,
}

impl Zone {
    /// The Mac's zone now. The name is read fresh on each call.
    pub fn current() -> Self {
        Self::from_name(iana_time_zone::get_timezone().ok().as_deref())
    }

    /// The zone `name` stands for, or `Local` for none or a name chrono-tz doesn't know.
    pub fn from_name(name: Option<&str>) -> Self {
        name.and_then(|name| name.parse::<Tz>().ok())
            .map_or(Self::Local, Self::Named)
    }

    /// The zone's name, or the offset in force at `at_ms` when it has none.
    pub fn label(self, at_ms: i64) -> String {
        match self {
            Self::Named(tz) => tz.name().to_owned(),
            Self::Local => offset_text(self.offset_at(at_ms)),
        }
    }

    fn offset_at(self, at_ms: i64) -> FixedOffset {
        let utc = utc(at_ms).naive_utc();
        match self {
            Self::Named(tz) => tz.offset_from_utc_datetime(&utc).fix(),
            Self::Local => chrono::Local.offset_from_utc_datetime(&utc),
        }
    }

    fn instant(self, wall: NaiveDateTime) -> Option<i64> {
        match self {
            Self::Named(tz) => resolve(&tz, wall),
            Self::Local => resolve(&chrono::Local, wall),
        }
    }
}

/// The earliest of `times` that `zone` really shows as `wall`, in ms, or
/// `None` in a gap. chrono's `Local` can list the later instant first, and can
/// offer one that shows another wall time at the end of a repeated hour.
fn earliest_ms<Z: TimeZone>(
    zone: &Z,
    wall: NaiveDateTime,
    times: LocalResult<DateTime<Z>>,
) -> Option<i64> {
    let candidates = match times {
        LocalResult::Single(time) => vec![time],
        LocalResult::Ambiguous(a, b) => vec![a, b],
        LocalResult::None => Vec::new(),
    };
    candidates
        .into_iter()
        .filter(|time| zone.from_utc_datetime(&time.naive_utc()).naive_local() == wall)
        .map(|time| time.timestamp_millis())
        .min()
}

/// The instant of `wall` in `zone`, in ms. A wall time in a gap moves forward
/// by the gap's length. A wall time in an overlap takes the earlier instant.
fn resolve<Z: TimeZone>(zone: &Z, wall: NaiveDateTime) -> Option<i64> {
    if let Some(at_ms) = earliest_ms(zone, wall, zone.from_local_datetime(&wall)) {
        return Some(at_ms);
    }
    // In a gap. The offset a day earlier is the one in force before the gap.
    let day_before = wall.checked_sub_signed(TimeDelta::days(1))?;
    let before = zone.offset_from_utc_datetime(&day_before).fix();
    let wall_ms = wall.and_utc().timestamp_millis();
    Some(wall_ms - i64::from(before.local_minus_utc()) * 1000)
}

/// The instant `text` names, in ms. A time with an offset or `Z` is used as
/// given. A time without one is a wall time in `zone`. A date alone is the
/// start of that day, or of the next day when `next_day` is true. Anything
/// else is `None`.
pub fn parse(text: &str, zone: Zone, next_day: bool) -> Option<i64> {
    let text = text.trim();
    if let Ok(time) = DateTime::parse_from_rfc3339(text) {
        return Some(time.timestamp_millis());
    }
    let with_offset = match text.strip_suffix(['Z', 'z']) {
        Some(head) => format!("{head}+00:00"),
        None => text.to_owned(),
    };
    if let Ok(time) = DateTime::parse_from_str(&with_offset, "%Y-%m-%dT%H:%M%:z") {
        return Some(time.timestamp_millis());
    }
    for form in ["%Y-%m-%dT%H:%M:%S%.f", "%Y-%m-%dT%H:%M"] {
        if let Ok(wall) = NaiveDateTime::parse_from_str(text, form) {
            return zone.instant(wall);
        }
    }
    let day = NaiveDate::parse_from_str(text, "%Y-%m-%d").ok()?;
    let day = if next_day { day.succ_opt()? } else { day };
    zone.instant(day.and_time(NaiveTime::MIN))
}

/// `at_ms` as RFC 3339 with milliseconds, at the offset `zone` has then.
pub fn format(at_ms: i64, zone: Zone) -> String {
    utc(at_ms)
        .with_timezone(&zone.offset_at(at_ms))
        .to_rfc3339_opts(SecondsFormat::Millis, false)
}

fn utc(at_ms: i64) -> DateTime<Utc> {
    DateTime::from_timestamp_millis(at_ms).unwrap_or_default()
}

/// An offset as `+hh:mm` or `-hh:mm`.
fn offset_text(offset: FixedOffset) -> String {
    let seconds = offset.local_minus_utc();
    let sign = if seconds < 0 { '-' } else { '+' };
    let seconds = seconds.unsigned_abs();
    format!("{sign}{:02}:{:02}", seconds / 3600, seconds / 60 % 60)
}

#[cfg(test)]
mod tests {
    use chrono_tz::America::New_York;

    use super::*;

    const NY: Zone = Zone::Named(New_York);

    fn ms(rfc3339: &str) -> i64 {
        DateTime::parse_from_rfc3339(rfc3339)
            .unwrap()
            .timestamp_millis()
    }

    #[test]
    fn a_time_with_an_offset_or_z_is_used_as_given() {
        let expected = Some(ms("2026-12-28T14:00:00Z"));
        assert_eq!(parse("2026-12-28T09:00:00-05:00", NY, false), expected);
        assert_eq!(parse("2026-12-28T14:00:00Z", NY, false), expected);
        assert_eq!(parse("2026-12-28T09:00-05:00", NY, false), expected);
        assert_eq!(parse("2026-12-28T14:00Z", NY, false), expected);
    }

    #[test]
    fn a_time_without_an_offset_is_a_wall_time_in_the_zone() {
        assert_eq!(
            parse("2026-12-28T09:00", NY, false),
            Some(ms("2026-12-28T14:00:00Z"))
        );
        assert_eq!(
            parse("2026-12-28T09:00:30.250", NY, false),
            Some(ms("2026-12-28T14:00:30.250Z"))
        );
        assert_eq!(
            parse("2026-07-01T09:00:00", NY, false),
            Some(ms("2026-07-01T13:00:00Z"))
        );
    }

    #[test]
    fn a_date_alone_is_the_start_of_that_day_or_the_next() {
        assert_eq!(
            parse("2026-12-28", NY, false),
            Some(ms("2026-12-28T05:00:00Z"))
        );
        assert_eq!(
            parse("2026-12-28", NY, true),
            Some(ms("2026-12-29T05:00:00Z"))
        );
    }

    #[test]
    fn a_wall_time_in_a_dst_gap_moves_forward_by_the_gap() {
        // New York's clocks went from 02:00 to 03:00 on 2026-03-08.
        assert_eq!(
            parse("2026-03-08T02:30", NY, false),
            Some(ms("2026-03-08T03:30:00-04:00"))
        );
    }

    #[test]
    fn a_wall_time_in_a_dst_overlap_takes_the_earlier_instant() {
        // New York had 01:30 twice on 2026-11-01, first at -04:00.
        assert_eq!(
            parse("2026-11-01T01:30", NY, false),
            Some(ms("2026-11-01T01:30:00-04:00"))
        );
    }

    fn ny(rfc3339: &str) -> DateTime<Tz> {
        utc(ms(rfc3339)).with_timezone(&New_York)
    }

    fn wall(text: &str) -> NaiveDateTime {
        NaiveDateTime::parse_from_str(text, "%Y-%m-%dT%H:%M").unwrap()
    }

    #[test]
    fn an_ambiguous_time_listed_later_first_gives_the_earlier_instant() {
        let at = wall("2026-11-01T01:30");
        let (earlier, later) = (ny("2026-11-01T05:30:00Z"), ny("2026-11-01T06:30:00Z"));
        let both = |a: &DateTime<Tz>, b: &DateTime<Tz>| LocalResult::Ambiguous(*a, *b);
        let first = Some(ms("2026-11-01T05:30:00Z"));
        assert_eq!(earliest_ms(&New_York, at, both(&later, &earlier)), first);
        assert_eq!(earliest_ms(&New_York, at, both(&earlier, &later)), first);
        assert_eq!(earliest_ms(&New_York, at, LocalResult::None), None);
    }

    #[test]
    fn a_candidate_that_does_not_show_the_asked_wall_time_is_dropped() {
        // 06:00Z is already 01:00 EST, so it can't be 02:00. Only 07:00Z is.
        let at = wall("2026-11-01T02:00");
        let not_it = utc(ms("2026-11-01T06:00:00Z"))
            .with_timezone(&FixedOffset::west_opt(4 * 3600).unwrap())
            .with_timezone(&New_York);
        let real = ny("2026-11-01T07:00:00Z");
        let found = earliest_ms(&New_York, at, LocalResult::Ambiguous(not_it, real));
        assert_eq!(found, Some(ms("2026-11-01T07:00:00Z")));
        assert_eq!(earliest_ms(&New_York, at, LocalResult::Single(real)), found);
    }

    #[test]
    fn the_edges_of_a_named_zones_changes_resolve_to_their_one_instant() {
        assert_eq!(
            parse("2026-11-01T02:00", NY, false),
            Some(ms("2026-11-01T07:00:00Z"))
        );
        assert_eq!(
            parse("2026-03-08T03:00", NY, false),
            Some(ms("2026-03-08T07:00:00Z"))
        );
        let havana = Zone::Named(chrono_tz::America::Havana);
        assert_eq!(
            parse("2026-03-08", havana, false),
            Some(ms("2026-03-08T01:00:00-04:00"))
        );
        assert_eq!(
            parse("2026-12-28T14:00z", NY, false),
            Some(ms("2026-12-28T14:00:00Z"))
        );
    }

    #[test]
    fn a_date_alone_resolves_where_the_clocks_fall_back_at_midnight() {
        // Santiago's clocks went from 00:00 -03:00 back to 23:00 -04:00 on
        // 2026-04-05, so midnight of the 5th came only once, at -04:00.
        let santiago = Zone::Named(chrono_tz::America::Santiago);
        let fifth = Some(ms("2026-04-05T00:00:00-04:00"));
        assert_eq!(parse("2026-04-05", santiago, false), fifth);
        assert_eq!(parse("2026-04-04", santiago, true), fifth);
        assert_eq!(
            parse("2026-04-04", santiago, false),
            Some(ms("2026-04-04T00:00:00-03:00"))
        );
        assert_eq!(
            parse("2026-04-04T23:30", santiago, false),
            Some(ms("2026-04-04T23:30:00-03:00"))
        );
    }

    #[test]
    fn anything_else_is_not_a_time() {
        for text in [
            "",
            "this morning",
            "2026-13-01",
            "09:00",
            "2026-12-28T25:00",
        ] {
            assert_eq!(parse(text, NY, false), None, "{text}");
        }
    }

    #[test]
    fn output_is_rfc3339_with_milliseconds_at_the_offset_then() {
        assert_eq!(
            format(ms("2026-12-28T14:05:31Z"), NY),
            "2026-12-28T09:05:31.000-05:00"
        );
        assert_eq!(
            format(ms("2026-07-01T13:00:00.250Z"), NY),
            "2026-07-01T09:00:00.250-04:00"
        );
        let at = ms("2026-12-28T14:05:31.123Z");
        assert_eq!(parse(&format(at, NY), NY, false), Some(at));
    }

    #[test]
    fn a_named_zone_is_labeled_by_its_name() {
        assert_eq!(NY.label(0), "America/New_York");
        assert_eq!(Zone::from_name(Some("America/New_York")), NY);
    }

    #[test]
    fn a_missing_or_unknown_name_falls_back_to_the_system_zone() {
        assert_eq!(Zone::from_name(None), Zone::Local);
        assert_eq!(Zone::from_name(Some("Not/A_Zone")), Zone::Local);
        let offset = chrono::Local.offset_from_utc_datetime(&utc(0).naive_utc());
        assert_eq!(Zone::Local.label(0), offset_text(offset));
        let wall = NaiveDate::from_ymd_opt(2026, 12, 28)
            .unwrap()
            .and_hms_opt(9, 0, 0)
            .unwrap();
        let expected = chrono::Local
            .from_local_datetime(&wall)
            .earliest()
            .map(|t| t.timestamp_millis());
        assert_eq!(parse("2026-12-28T09:00", Zone::Local, false), expected);
    }

    #[test]
    fn the_production_zone_call_gives_a_labeled_zone() {
        assert!(!Zone::current().label(0).is_empty());
    }

    #[test]
    fn offsets_print_with_a_sign_hours_and_minutes() {
        assert_eq!(
            offset_text(FixedOffset::west_opt(5 * 3600).unwrap()),
            "-05:00"
        );
        assert_eq!(
            offset_text(FixedOffset::east_opt(5 * 3600 + 1800).unwrap()),
            "+05:30"
        );
        assert_eq!(offset_text(FixedOffset::east_opt(0).unwrap()), "+00:00");
    }
}
