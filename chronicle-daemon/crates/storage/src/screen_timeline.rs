//! Rules for when each display was recorded (ADR-027). No I/O.
//!
//! Times are clock milliseconds. Every interval includes its start and not its
//! end.

/// How long a picture from before `spans_since` stands for. Also how far after
/// a span's end a picture still belongs to that span, as after a crash.
pub const PICTURE_MS: i64 = 60_000;

/// Why capture stopped.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EndReason {
    Paused,
    Asleep,
    Locked,
    Permission,
    Fault,
    Quit,
    ClockChanged,
}

impl EndReason {
    pub const ALL: [Self; 7] = [
        Self::Paused,
        Self::Asleep,
        Self::Locked,
        Self::Permission,
        Self::Fault,
        Self::Quit,
        Self::ClockChanged,
    ];

    /// The stored name of the reason.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Paused => "paused",
            Self::Asleep => "asleep",
            Self::Locked => "locked",
            Self::Permission => "permission",
            Self::Fault => "fault",
            Self::Quit => "quit",
            Self::ClockChanged => "clock_changed",
        }
    }

    pub fn from_column(value: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|r| r.as_str() == value)
    }
}

/// One stretch of capture on one display. The caller sets `end` to the
/// present for a span that is still open.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Span {
    pub start: i64,
    pub end: i64,
    pub reason: Option<EndReason>,
}

/// One stored picture on a display.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Picture {
    pub id: i64,
    pub at: i64,
}

/// Unbroken recorded time on one display, and why it ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Stretch {
    pub start: i64,
    pub end: i64,
    pub reason: Option<EndReason>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rules {
    /// Pictures from before this time have no spans.
    pub spans_since: i64,
    pub capture_interval_ms: i64,
}

/// Spans that overlap or touch, joined. A joined stretch takes the reason of
/// the span that ends last. When two end together, a stored reason beats none,
/// and of two stored ones the later start wins. Empty spans stay, because a crash
/// can leave one with pictures after it.
pub fn merge_spans(spans: &[Span]) -> Vec<Stretch> {
    let mut sorted = spans.to_vec();
    sorted.sort_by_key(|s| (s.start, s.end));
    let mut out: Vec<Stretch> = Vec::new();
    for s in sorted {
        match out.last_mut() {
            Some(last) if s.start <= last.end => {
                if s.end > last.end {
                    last.end = s.end;
                    last.reason = s.reason;
                } else if s.end == last.end {
                    last.reason = s.reason.or(last.reason);
                }
            }
            _ => out.push(Stretch {
                start: s.start,
                end: s.end,
                reason: s.reason,
            }),
        }
    }
    out
}

/// The parts of `[lo, hi)` that `stretches` leave open. `stretches` is sorted
/// and disjoint. An empty stretch splits the open time around it.
pub fn uncovered(stretches: &[Stretch], lo: i64, hi: i64) -> Vec<(i64, i64)> {
    let mut out = Vec::new();
    let mut at = lo;
    let first = stretches.partition_point(|s| s.end <= lo);
    for s in stretches[first..].iter().take_while(|s| s.start < hi) {
        if s.start > at {
            out.push((at, s.start));
        }
        at = at.max(s.end);
    }
    if at < hi {
        out.push((at, hi));
    }
    out
}

/// Recorded time on one display: its merged spans, plus the time that pictures
/// outside every span stand for. Time before `oldest`, the first picture or
/// sound still stored, is dropped.
pub fn coverage(
    spans: &[Stretch],
    pictures: &[Picture],
    rules: Rules,
    oldest: i64,
) -> Vec<Stretch> {
    let mut times: Vec<i64> = pictures.iter().map(|p| p.at).collect();
    times.sort_unstable();
    times.dedup();
    // The flag marks a part that sets the reason. A picture within a minute
    // after a span leaves the span's reason alone. Any other picture outside the
    // spans clears it.
    let mut parts: Vec<(Stretch, bool)> = spans.iter().map(|s| (*s, true)).collect();
    for (i, &at) in times.iter().enumerate() {
        let next = spans.partition_point(|s| s.start <= at);
        let before = next.checked_sub(1).map(|i| spans[i]);
        if before.is_some_and(|s| at < s.end) {
            continue;
        }
        let tail = before.filter(|s| at - s.end <= PICTURE_MS);
        let start = tail.map_or(at, |s| s.end);
        let len = if at < rules.spans_since {
            PICTURE_MS
        } else {
            rules.capture_interval_ms
        };
        let mut end = at.saturating_add(len);
        if let Some(&t) = times.get(i + 1) {
            end = end.min(t);
        }
        if let Some(s) = spans.get(next) {
            end = end.min(s.start);
        }
        let piece = Stretch {
            start,
            end,
            reason: None,
        };
        parts.push((piece, tail.is_none()));
    }
    parts.sort_by_key(|(s, _)| (s.start, s.end));
    let mut out: Vec<Stretch> = Vec::new();
    for (s, sets_reason) in parts {
        match out.last_mut() {
            Some(last) if s.start <= last.end => {
                last.end = last.end.max(s.end);
                if sets_reason {
                    last.reason = s.reason;
                }
            }
            _ => out.push(s),
        }
    }
    out.iter_mut().for_each(|s| s.start = s.start.max(oldest));
    out.retain(|s| s.start < s.end);
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use EndReason::*;

    /// Spans began at 1,000,000 and one picture comes every 2 s.
    const RULES: Rules = Rules {
        spans_since: 1_000_000,
        capture_interval_ms: 2_000,
    };
    /// A time after `spans_since`.
    const T: i64 = 2_000_000;

    fn span(start: i64, end: i64, reason: Option<EndReason>) -> Span {
        Span { start, end, reason }
    }

    fn stretch(start: i64, end: i64, reason: Option<EndReason>) -> Stretch {
        Stretch { start, end, reason }
    }

    /// Pictures at these times, with ids from 1.
    fn pics(times: &[i64]) -> Vec<Picture> {
        times
            .iter()
            .zip(1..)
            .map(|(&at, id)| Picture { id, at })
            .collect()
    }

    fn covered(spans: &[Span], pictures: &[i64]) -> Vec<Stretch> {
        coverage(&merge_spans(spans), &pics(pictures), RULES, 0)
    }

    #[test]
    fn end_reasons_round_trip_through_the_column() {
        for reason in EndReason::ALL {
            assert_eq!(EndReason::from_column(reason.as_str()), Some(reason));
        }
        assert_eq!(EndReason::from_column("other"), None);
    }

    #[test]
    fn overlapping_nested_and_touching_spans_merge() {
        let merged = merge_spans(&[
            span(0, 100, Some(ClockChanged)),
            span(10, 20, Some(Paused)),
            span(100, 200, Some(Locked)),
            span(201, 300, None),
        ]);
        assert_eq!(
            merged,
            [stretch(0, 200, Some(Locked)), stretch(201, 300, None)]
        );
    }

    #[test]
    fn of_spans_with_one_end_the_stored_reason_wins() {
        let a = span(0, 100, Some(Paused));
        let b = span(50, 100, None);
        assert_eq!(merge_spans(&[a, b]), [stretch(0, 100, Some(Paused))]);
    }

    #[test]
    fn of_two_reasons_at_one_end_the_later_start_wins() {
        let a = span(0, 100, Some(Paused));
        let b = span(50, 100, Some(Locked));
        for spans in [[a, b], [b, a]] {
            assert_eq!(merge_spans(&spans), [stretch(0, 100, Some(Locked))]);
        }
    }

    #[test]
    fn open_time_is_cut_to_the_range() {
        let s = [stretch(10, 20, None), stretch(30, 40, None)];
        assert_eq!(uncovered(&s, 0, 50), [(0, 10), (20, 30), (40, 50)]);
        assert_eq!(uncovered(&s, 15, 35), [(20, 30)]);
        assert_eq!(uncovered(&s, 20, 30), [(20, 30)]);
        assert_eq!(uncovered(&s, 10, 20), []);
        assert_eq!(uncovered(&[], 0, 5), [(0, 5)]);
        assert_eq!(uncovered(&[stretch(5, 5, None)], 0, 9), [(0, 5), (5, 9)]);
    }

    #[test]
    fn a_picture_inside_a_span_adds_nothing() {
        let paused = span(T, T + 100, Some(Paused));
        let expected = [stretch(T, T + 100, Some(Paused))];
        assert_eq!(covered(&[paused], &[T, T + 50, T + 99]), expected);
    }

    #[test]
    fn a_picture_at_a_spans_end_is_outside_it() {
        let expected = [stretch(T, T + 2_100, None)];
        assert_eq!(covered(&[span(T, T + 100, None)], &[T + 100]), expected);
    }

    #[test]
    fn a_picture_at_a_spans_start_leaves_the_break_before_it() {
        let a = span(T, T + 100, Some(Paused));
        let b = span(T + 1_000, T + 2_000, None);
        let expected = [
            stretch(T, T + 100, Some(Paused)),
            stretch(T + 1_000, T + 2_000, None),
        ];
        assert_eq!(covered(&[a, b], &[T + 1_000]), expected);
        assert_eq!(covered(&[b, a], &[T + 1_000]), expected, "in any order");
    }

    #[test]
    fn pictures_count_in_any_order() {
        let crashed = [span(T, T + 100, None)];
        let times = [T + 5_000, T + 1_000, T + 90_000, T + 3_000];
        let mut sorted = times;
        sorted.sort_unstable();
        assert_eq!(covered(&crashed, &times), covered(&crashed, &sorted));
        assert_eq!(covered(&crashed, &times)[0], stretch(T, T + 7_000, None));
    }

    #[test]
    fn an_empty_span_with_no_picture_covers_nothing() {
        assert_eq!(covered(&[span(T, T, None)], &[]), []);
    }

    #[test]
    fn an_old_picture_just_after_a_span_belongs_to_it_too() {
        // Only a clock set back past the update leaves a span from before
        // `spans_since`.
        let since = RULES.spans_since;
        let quit = span(since - 30_000, since - 25_000, Some(Quit));
        let new = since + 22_000;
        let all = covered(&[quit], &[since - 11_000, new]);
        assert_eq!(all, [stretch(since - 30_000, new + 2_000, Some(Quit))]);
        let later = covered(&[quit], &[new]);
        assert_eq!(later, all, "the older picture makes no difference");
    }

    #[test]
    fn an_old_picture_covers_a_minute_or_up_to_the_next() {
        assert_eq!(
            covered(&[], &[100_000, 130_000, 500_000]),
            [
                stretch(100_000, 190_000, None),
                stretch(500_000, 560_000, None)
            ]
        );
    }

    #[test]
    fn an_old_picture_stops_at_the_next_span() {
        let since = RULES.spans_since;
        assert_eq!(
            covered(&[span(since + 5, since + 100, Some(Quit))], &[since - 10]),
            [stretch(since - 10, since + 100, Some(Quit)),]
        );
    }

    #[test]
    fn a_picture_at_spans_since_uses_the_new_rule() {
        let since = RULES.spans_since;
        assert_eq!(
            covered(&[], &[since]),
            [stretch(since, since + 2_000, None)]
        );
        assert_eq!(
            covered(&[], &[since - 1]),
            [stretch(since - 1, since + 59_999, None)]
        );
    }

    #[test]
    fn the_last_old_picture_stops_at_a_newer_one() {
        let since = RULES.spans_since;
        assert_eq!(
            covered(&[], &[since - 1, since + 5_000]),
            [stretch(since - 1, since + 7_000, None)]
        );
    }

    #[test]
    fn a_crash_tail_reaches_back_to_the_span_and_one_interval_on() {
        let crashed = span(T, T + 30_000, None);
        assert_eq!(
            covered(&[crashed], &[T + 32_000, T + 40_000]),
            [stretch(T, T + 42_000, None)]
        );
    }

    #[test]
    fn a_crash_before_the_first_extension_keeps_its_pictures() {
        assert_eq!(
            covered(&[span(T, T, None)], &[T + 1_000]),
            [stretch(T, T + 3_000, None)]
        );
    }

    #[test]
    fn a_tail_picture_over_a_minute_late_stands_alone() {
        let crashed = span(T, T + 1, None);
        assert_eq!(
            covered(&[crashed], &[T + 1 + PICTURE_MS]),
            [stretch(T, T + 62_001, None)],
            "exactly a minute still joins"
        );
        assert_eq!(
            covered(&[crashed], &[T + 2 + PICTURE_MS]),
            [
                stretch(T, T + 1, None),
                stretch(T + 60_002, T + 62_002, None)
            ]
        );
    }

    #[test]
    fn a_picture_just_after_a_stop_keeps_the_stored_reason() {
        assert_eq!(
            covered(&[span(T, T + 100, Some(Paused))], &[T + 101]),
            [stretch(T, T + 2_101, Some(Paused))]
        );
    }

    #[test]
    fn pictures_that_outlast_a_span_by_a_minute_clear_its_reason() {
        let mut times: Vec<i64> = (0..=40).map(|i| T + 100 + i * 2_000).collect();
        let stopped = [span(T, T + 100, Some(Quit))];
        assert_eq!(covered(&stopped, &times)[0].reason, None);
        times.truncate(20);
        assert_eq!(covered(&stopped, &times)[0].reason, Some(Quit));
    }

    #[test]
    fn a_tail_stops_at_the_next_span_and_takes_its_reason() {
        let spans = [
            span(T, T + 100, None),
            span(T + 1_000, T + 5_000, Some(Quit)),
        ];
        assert_eq!(
            covered(&spans, &[T + 200]),
            [stretch(T, T + 5_000, Some(Quit))]
        );
    }

    #[test]
    fn nothing_before_the_oldest_recording_is_covered() {
        let spans = merge_spans(&[
            span(T, T + 100, Some(Paused)),
            span(T + 200, T + 300, Some(Paused)),
        ]);
        assert_eq!(
            coverage(&spans, &[], RULES, T + 250),
            [stretch(T + 250, T + 300, Some(Paused))]
        );
    }
}
