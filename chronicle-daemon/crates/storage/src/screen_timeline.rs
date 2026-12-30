//! Rules for what was on each display when (ADR-027). No I/O.
//!
//! Times are clock milliseconds. Every interval includes its start and not its
//! end.

use crate::playback_timeline::GAP_MS;

/// How long a picture from before `spans_since` stands for. Also how far after
/// a span's end a picture still belongs to that span, as after a crash.
pub const PICTURE_MS: i64 = 60_000;
/// How far a picture reaches back to a span with a stored reason. Such a span
/// ended on purpose, so only a check or a stream's teardown lies between them.
/// The checks come this often at the default capture rate.
const STOPPED_MS: i64 = 5_000;
/// How far back the first picture of a stretch reaches.
pub const LEAD_IN_MS: i64 = 10_000;
/// Longest range to ask for at once.
pub const MAX_RANGE_MS: i64 = 86_400_000;
/// Most frames in one list.
pub const MAX_FRAMES: usize = 600;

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
    /// An exclusion hold paused capture on this display. Any hold kind
    /// counts, so no excluded app need have been on screen.
    ExcludedApp,
}

impl EndReason {
    pub const ALL: [Self; 8] = [
        Self::Paused,
        Self::Asleep,
        Self::Locked,
        Self::Permission,
        Self::Fault,
        Self::Quit,
        Self::ClockChanged,
        Self::ExcludedApp,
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
            Self::ExcludedApp => "excluded_app",
        }
    }

    pub fn from_column(value: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|r| r.as_str() == value)
    }
}

/// One stretch of capture on one display. The caller sets `end` to the
/// present for a span that is still open. `end` is never before `start`.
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
        let start = tail
            .filter(|s| s.reason.is_none() || at - s.end <= STOPPED_MS)
            .map_or(at, |s| s.end);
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
            reason: tail.and_then(|s| s.reason),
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

/// The time one picture stands for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Placed {
    pub id: i64,
    pub from: i64,
    pub to: i64,
}

/// Every picture inside `stretches`, with the time it stands for. Pictures with
/// one time collapse to the highest id, so no moment has two. The first and last
/// picture given are taken as the first and last of their stretch.
pub fn place(stretches: &[Stretch], pictures: &[Picture]) -> Vec<Placed> {
    let mut sorted = pictures.to_vec();
    sorted.sort_by_key(|p| (p.at, std::cmp::Reverse(p.id)));
    sorted.dedup_by_key(|p| p.at);
    let mut out = Vec::with_capacity(sorted.len());
    for s in stretches {
        let a = sorted.partition_point(|p| p.at < s.start);
        let b = sorted.partition_point(|p| p.at < s.end);
        let inside = &sorted[a..b];
        for (i, p) in inside.iter().enumerate() {
            let from = if i == 0 {
                s.start.max(p.at.saturating_sub(LEAD_IN_MS))
            } else {
                p.at
            };
            out.push(Placed {
                id: p.id,
                from,
                to: inside.get(i + 1).map_or(s.end, |n| n.at),
            });
        }
    }
    out
}

/// The frames for `[from, to)`, at most `MAX_FRAMES`, and the time the list is
/// complete to. `placed` holds every picture that stands anywhere in the steps
/// that touch the range.
///
/// With a `step` of 0 each picture stands for its exact time. With a larger
/// one, each step of the clock gets one picture for each stretch in it, or none
/// when no picture stands there. The steps don't depend on the range. `step` is
/// never negative.
pub fn frames(
    stretches: &[Stretch],
    placed: &[Placed],
    from: i64,
    to: i64,
    step: i64,
) -> (Vec<Placed>, i64) {
    let mut out = if step == 0 {
        placed
            .iter()
            .copied()
            .filter(|p| p.from < to && p.to > from)
            .take(MAX_FRAMES + 1)
            .collect()
    } else {
        stepped(stretches, placed, from, to, step)
    };
    let mut complete_to = to;
    if out.len() > MAX_FRAMES {
        out.truncate(MAX_FRAMES);
        complete_to = out.last().map_or(to, |p| p.to);
    }
    (out, complete_to)
}

fn stepped(stretches: &[Stretch], placed: &[Placed], from: i64, to: i64, step: i64) -> Vec<Placed> {
    let mut out = Vec::new();
    for s in stretches.iter().filter(|s| s.start < to && s.end > from) {
        let mut at = s.start.max(from);
        while at < s.end.min(to) && out.len() <= MAX_FRAMES {
            let cell = at.div_euclid(step) * step;
            let start = cell.max(s.start);
            let end = cell.saturating_add(step).min(s.end);
            // The first picture that stands at `start` or later.
            let i = placed.partition_point(|p| p.to <= start);
            match placed.get(i).filter(|p| p.from < s.end) {
                Some(p) if p.from < end => {
                    out.push(Placed {
                        id: p.id,
                        from: start,
                        to: end,
                    });
                    at = end;
                }
                // Nothing in this step. Go to the step that has the next one.
                Some(p) => at = p.from.div_euclid(step) * step,
                None => break,
            }
        }
    }
    out
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BreakReason {
    Ended(EndReason),
    /// Another display was recorded after this one stopped. After a stop with a
    /// reason, it holds to the end of the break, even once the other
    /// display stops too.
    NotRecorded,
}

/// One reason inside a break. `None` means nothing is known.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BreakPart {
    pub from: i64,
    pub to: i64,
    pub reason: Option<BreakReason>,
}

/// Unrecorded time on one display. `start` and `end` are the true edges, even
/// outside the range asked for. `None` means no recorded time on that side.
/// `parts` cover the break inside the range only, with no gap between them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Break {
    pub start: Option<i64>,
    pub end: Option<i64>,
    pub parts: Vec<BreakPart>,
}

/// When spans began, sorted. Empty spans are left out, though pictures after a
/// crash can still give one recorded time.
pub fn starts<'a>(spans: impl IntoIterator<Item = &'a Stretch>) -> Vec<i64> {
    let mut out: Vec<i64> = spans
        .into_iter()
        .filter(|s| s.start < s.end)
        .map(|s| s.start)
        .collect();
    out.sort_unstable();
    out
}

/// The breaks of one display that touch `[lo, hi)`.
///
/// `own` is its recorded time, with the nearest stretch on each side of the
/// range. `own_spans` is its merged spans. `others` is the recorded time of every
/// other display, merged. `other_starts` holds the [`starts`] of their spans,
/// back to this display's last stop. When that stop has a reason, they decide
/// when another display was recorded again.
pub fn breaks(
    own: &[Stretch],
    own_spans: &[Stretch],
    others: &[Stretch],
    other_starts: &[i64],
    lo: i64,
    hi: i64,
) -> Vec<Break> {
    uncovered(own, lo, hi)
        .into_iter()
        .map(|(a, b)| {
            let next = own.partition_point(|s| s.start < b);
            let before = next.checked_sub(1).map(|i| own[i]);
            let start = before.map(|s| s.end);
            Break {
                start,
                end: own.get(next).map(|s| s.start),
                parts: parts(before, own_spans, others, other_starts, a, b),
            }
        })
        .collect()
}

fn parts(
    before: Option<Stretch>,
    own_spans: &[Stretch],
    others: &[Stretch],
    other_starts: &[i64],
    a: i64,
    b: i64,
) -> Vec<BreakPart> {
    let part = |from, to, reason| BreakPart { from, to, reason };
    let elsewhere = Some(BreakReason::NotRecorded);
    if let Some((end, reason)) = before.and_then(|s| Some((s.end, s.reason?))) {
        // A picture just after the stop can end the recorded time later than the span.
        let ended = own_spans.partition_point(|s| s.end <= end);
        let stopped = own_spans[..ended].last().map_or(end, |s| s.end);
        let first = other_starts.partition_point(|&t| t < stopped);
        let again = other_starts.get(first).map_or(b, |&t| t.clamp(a, b));
        return [
            part(a, again, Some(BreakReason::Ended(reason))),
            part(again, b, elsewhere),
        ]
        .into_iter()
        .filter(|p| p.from < p.to)
        .collect();
    }
    let mut out = Vec::new();
    let mut at = a;
    for (from, to) in uncovered(others, a, b) {
        if at < from {
            out.push(part(at, from, elsewhere));
        }
        out.push(part(from, to, None));
        at = to;
    }
    if at < b {
        out.push(part(at, b, elsewhere));
    }
    out
}

/// Intervals joined where they overlap, touch, or lie within `gap`.
fn join(intervals: impl IntoIterator<Item = (i64, i64)>, gap: i64) -> Vec<(i64, i64)> {
    let mut sorted: Vec<(i64, i64)> = intervals.into_iter().filter(|(a, b)| a < b).collect();
    sorted.sort_unstable();
    let mut out: Vec<(i64, i64)> = Vec::new();
    for (start, end) in sorted {
        match out.last_mut() {
            Some(last) if start.saturating_sub(last.1) <= gap => last.1 = last.1.max(end),
            _ => out.push((start, end)),
        }
    }
    out
}

/// Time when a display or a sound source was recorded, breaks of `GAP_MS` or
/// less joined.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Runs {
    /// Cut to the range asked for.
    pub runs: Vec<(i64, i64)>,
    /// The end of the last run before the range. `None` when a run holds the
    /// range's start, or none came before.
    pub previous_end: Option<i64>,
    /// The start of the first run after the range. `None` when a run goes on
    /// past the range's end, or none comes after.
    pub next_start: Option<i64>,
}

/// `recorded` holds every recorded interval that touches the range, and the
/// nearest one on each side of it.
pub fn runs(recorded: impl IntoIterator<Item = (i64, i64)>, lo: i64, hi: i64) -> Runs {
    let joined = join(recorded, GAP_MS);
    Runs {
        previous_end: joined
            .iter()
            .rev()
            .map(|r| r.1)
            .find(|&end| end <= lo)
            .filter(|_| !joined.iter().any(|&(a, b)| a <= lo && lo < b)),
        next_start: joined
            .iter()
            .map(|r| r.0)
            .find(|&start| start >= hi)
            .filter(|_| !joined.iter().any(|&(a, b)| a < hi && hi < b)),
        runs: joined
            .iter()
            .map(|&(a, b)| (a.max(lo), b.min(hi)))
            .filter(|(a, b)| a < b)
            .collect(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use EndReason::*;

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
    fn excluded_app_round_trips_its_stored_name() {
        assert_eq!(EndReason::ExcludedApp.as_str(), "excluded_app");
        assert_eq!(
            EndReason::from_column("excluded_app"),
            Some(EndReason::ExcludedApp)
        );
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
        let crashed = span(since - 30_000, since - 25_000, None);
        let new = since + 22_000;
        let all = covered(&[crashed], &[since - 11_000, new]);
        assert_eq!(all, [stretch(since - 30_000, new + 2_000, None)]);
        let later = covered(&[crashed], &[new]);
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
    fn a_picture_well_after_a_stop_leaves_the_break_before_it() {
        let stopped = [span(T, T + 100, Some(Asleep))];
        let near = T + 100 + STOPPED_MS;
        assert_eq!(
            covered(&stopped, &[near]),
            [stretch(T, near + 2_000, Some(Asleep))]
        );
        for at in [near + 1, T + 100 + PICTURE_MS] {
            assert_eq!(
                covered(&stopped, &[at]),
                [
                    stretch(T, T + 100, Some(Asleep)),
                    stretch(at, at + 2_000, Some(Asleep))
                ]
            );
        }
        assert_eq!(covered(&stopped, &[T + 101 + PICTURE_MS])[1].reason, None);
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

    #[test]
    fn a_picture_stands_until_the_next_or_the_end() {
        let s = [stretch(T, T + 10_000, None)];
        assert_eq!(
            place(&s, &pics(&[T, T + 2_000])),
            [
                Placed {
                    id: 1,
                    from: T,
                    to: T + 2_000
                },
                Placed {
                    id: 2,
                    from: T + 2_000,
                    to: T + 10_000
                },
            ]
        );
    }

    #[test]
    fn the_first_picture_reaches_back_ten_seconds_at_most() {
        let s = [stretch(T, T + 60_000, None)];
        assert_eq!(place(&s, &pics(&[T + 10_000]))[0].from, T);
        assert_eq!(place(&s, &pics(&[T + 10_001]))[0].from, T + 1);
    }

    #[test]
    fn a_span_with_no_picture_places_nothing() {
        assert!(place(&[stretch(T, T + 60_000, None)], &[]).is_empty());
    }

    #[test]
    fn of_pictures_with_one_time_the_highest_id_stands() {
        let s = [stretch(T, T + 10, None)];
        let same = [
            Picture { id: 7, at: T },
            Picture { id: 9, at: T },
            Picture { id: 8, at: T },
        ];
        assert_eq!(
            place(&s, &same),
            [Placed {
                id: 9,
                from: T,
                to: T + 10
            }]
        );
    }

    #[test]
    fn exact_frames_keep_their_own_times() {
        let s = [stretch(0, 10_000, None)];
        let placed = place(&s, &pics(&[0, 2_000, 4_000]));
        let (out, complete_to) = frames(&s, &placed, 2_500, 4_000, 0);
        assert_eq!(
            out,
            [Placed {
                id: 2,
                from: 2_000,
                to: 4_000
            }]
        );
        assert_eq!(complete_to, 4_000);
    }

    #[test]
    fn a_long_reply_is_cut_and_says_where() {
        let end = 2 * MAX_FRAMES as i64;
        let s = [stretch(0, end, None)];
        let times: Vec<i64> = (0..end).collect();
        let placed = place(&s, &pics(&times));
        for step in [0, 1] {
            let (out, complete_to) = frames(&s, &placed, 0, end, step);
            assert_eq!(out, placed[..MAX_FRAMES], "step {step}");
            assert_eq!(complete_to, MAX_FRAMES as i64, "step {step}");
            let (rest, complete_to) = frames(&s, &placed, complete_to, end, step);
            assert_eq!(rest, placed[MAX_FRAMES..], "step {step}");
            assert_eq!(complete_to, end, "step {step}");
        }
        let placed = place(&s, &pics(&times[..MAX_FRAMES]));
        let (out, complete_to) = frames(&s, &placed, 0, end - 1, 0);
        assert_eq!(
            (out.len(), complete_to),
            (MAX_FRAMES, end - 1),
            "a list that just fits is not cut"
        );
    }

    #[test]
    fn a_step_is_whole_when_the_range_starts_or_ends_inside_it() {
        let s = [stretch(0, 9_000, None)];
        let placed = place(&s, &pics(&[0, 2_500, 5_500]));
        let (out, complete_to) = frames(&s, &placed, 3_000, 5_000, 2_000);
        let frame = |id, from, to| Placed { id, from, to };
        assert_eq!(out, [frame(1, 2_000, 4_000), frame(2, 4_000, 6_000)]);
        assert_eq!(complete_to, 5_000);
    }

    #[test]
    fn a_step_never_reaches_across_a_break() {
        let s = [stretch(0, 1_000, None), stretch(1_500, 4_000, None)];
        let placed = place(&s, &pics(&[0, 500, 1_500, 3_000]));
        let (out, _) = frames(&s, &placed, 0, 4_000, 2_000);
        assert_eq!(
            out,
            [
                Placed {
                    id: 1,
                    from: 0,
                    to: 1_000
                },
                Placed {
                    id: 3,
                    from: 1_500,
                    to: 2_000
                },
                Placed {
                    id: 3,
                    from: 2_000,
                    to: 4_000
                },
            ]
        );
    }

    #[test]
    fn a_step_skips_time_with_no_picture() {
        let s = [stretch(0, 100_000, None)];
        let placed = place(&s, &pics(&[50_000]));
        let (out, _) = frames(&s, &placed, 0, 100_000, 30_000);
        assert_eq!(
            out,
            [
                Placed {
                    id: 1,
                    from: 30_000,
                    to: 60_000
                },
                Placed {
                    id: 1,
                    from: 60_000,
                    to: 90_000
                },
                Placed {
                    id: 1,
                    from: 90_000,
                    to: 100_000
                },
            ]
        );
    }

    fn ended(reason: EndReason) -> Option<BreakReason> {
        Some(BreakReason::Ended(reason))
    }

    fn part(from: i64, to: i64, reason: Option<BreakReason>) -> BreakPart {
        BreakPart { from, to, reason }
    }

    #[test]
    fn every_stored_reason_reaches_its_break() {
        for reason in EndReason::ALL {
            let own = [stretch(0, 100, Some(reason)), stretch(500, 600, None)];
            assert_eq!(
                breaks(&own, &own, &[], &[], 200, 300),
                [Break {
                    start: Some(100),
                    end: Some(500),
                    parts: vec![part(200, 300, ended(reason))],
                }]
            );
        }
    }

    #[test]
    fn a_break_with_no_stored_reason_has_none() {
        let own = [stretch(0, 100, None)];
        assert_eq!(
            breaks(&own, &own, &[], &[], 50, 300),
            [Break {
                start: Some(100),
                end: None,
                parts: vec![part(100, 300, None)],
            }]
        );
    }

    #[test]
    fn time_before_the_first_recording_is_a_break_with_no_start() {
        let own = [stretch(500, 600, None)];
        let found = breaks(&own, &own, &[], &[], 0, 550);
        assert_eq!((found[0].start, found[0].end), (None, Some(500)));
    }

    #[test]
    fn a_resume_without_this_display_changes_the_reason() {
        let own = [stretch(0, 100, Some(Paused))];
        let other = [
            stretch(0, 100, Some(Paused)),
            stretch(200, 300, Some(Paused)),
        ];
        assert_eq!(
            breaks(&own, &own, &other, &starts(&other), 0, 1_000)[0].parts,
            [
                part(100, 200, ended(Paused)),
                part(200, 1_000, Some(BreakReason::NotRecorded)),
            ]
        );
        assert_eq!(
            breaks(&own, &own, &other, &starts(&other), 400, 500)[0].parts,
            [part(400, 500, Some(BreakReason::NotRecorded))],
            "the answer holds past the other display's own stop"
        );
    }

    #[test]
    fn a_display_that_froze_first_keeps_its_reason_until_a_restart() {
        let own = [stretch(0, 100, Some(Fault))];
        let other = [stretch(0, 115, Some(Fault)), stretch(200, 300, None)];
        assert_eq!(
            breaks(&own, &own, &other, &starts(&other), 0, 300)[0].parts,
            [
                part(100, 200, ended(Fault)),
                part(200, 300, Some(BreakReason::NotRecorded)),
            ]
        );
    }

    #[test]
    fn an_unexplained_break_follows_the_other_display() {
        let own = [stretch(0, 100, None)];
        let other = [stretch(150, 200, Some(Paused)), stretch(250, 260, None)];
        assert_eq!(
            breaks(&own, &own, &other, &starts(&other), 0, 300)[0].parts,
            [
                part(100, 150, None),
                part(150, 200, Some(BreakReason::NotRecorded)),
                part(200, 250, None),
                part(250, 260, Some(BreakReason::NotRecorded)),
                part(260, 300, None),
            ]
        );
    }

    #[test]
    fn runs_join_ten_seconds_and_no_more() {
        let found = runs([(0, 1_000), (11_000, 12_000), (22_001, 23_000)], 0, 30_000);
        assert_eq!(found.runs, [(0, 12_000), (22_001, 23_000)]);
    }

    #[test]
    fn a_run_goes_on_through_sound_with_no_picture() {
        let screen = [(0, 60_000)];
        let sound = [(50_000, 90_000)];
        let found = runs(screen.into_iter().chain(sound), 0, 100_000);
        assert_eq!(found.runs, [(0, 90_000)]);
    }

    #[test]
    fn runs_outside_the_range_give_the_nearest_edges() {
        let recorded = [(0, 1_000), (50_000, 60_000), (100_000, 110_000)];
        let quiet = runs(recorded, 20_000, 30_000);
        assert!(quiet.runs.is_empty());
        assert_eq!(quiet.previous_end, Some(1_000));
        assert_eq!(quiet.next_start, Some(50_000));

        let inside = runs(recorded, 52_000, 55_000);
        assert_eq!(inside.runs, [(52_000, 55_000)]);
        assert_eq!((inside.previous_end, inside.next_start), (None, None));

        let ends_there = runs(recorded, 50_000, 60_000);
        assert_eq!(ends_there.previous_end, None);
        assert_eq!(ends_there.next_start, Some(100_000));
    }

    #[test]
    fn a_run_joined_across_the_ranges_edge_holds_it() {
        let found = runs([(0, 1_000), (9_000, 20_000)], 5_000, 30_000);
        assert_eq!(found.runs, [(5_000, 20_000)]);
        assert_eq!(found.previous_end, None);
    }

    #[test]
    fn another_display_that_starts_at_the_stop_leaves_no_time_for_its_reason() {
        let own = [stretch(0, 100, Some(Paused))];
        let other = [stretch(100, 300, None)];
        assert_eq!(
            breaks(&own, &own, &other, &starts(&other), 0, 300)[0].parts,
            [part(100, 300, Some(BreakReason::NotRecorded))]
        );
    }

    #[test]
    fn an_empty_span_elsewhere_is_no_restart() {
        let own = [stretch(0, 100, Some(Paused))];
        let spans = [stretch(150, 150, None), stretch(200, 300, None)];
        assert_eq!(
            breaks(&own, &own, &spans[1..], &starts(&spans), 0, 300)[0].parts,
            [
                part(100, 200, ended(Paused)),
                part(200, 300, Some(BreakReason::NotRecorded)),
            ]
        );
    }

    #[test]
    fn a_range_can_end_while_only_another_display_is_recorded() {
        let own = [stretch(0, 100, None)];
        let other = [stretch(150, 300, None)];
        assert_eq!(
            breaks(&own, &own, &other, &starts(&other), 0, 250)[0].parts,
            [
                part(100, 150, None),
                part(150, 250, Some(BreakReason::NotRecorded)),
            ]
        );
    }

    #[test]
    fn joining_takes_nested_empty_and_unsorted_intervals() {
        let intervals = [(50, 60), (0, 100), (10, 20), (300, 300), (110, 120)];
        assert_eq!(join(intervals, 10), [(0, 120)]);
    }

    #[test]
    fn runs_that_touch_the_range_are_the_nearest_edges() {
        let recorded = [
            (0, 1_000),
            (20_000, 30_000),
            (60_000, 70_000),
            (90_000, 95_000),
        ];
        let found = runs(recorded, 30_000, 60_000);
        assert!(found.runs.is_empty());
        assert_eq!(found.previous_end, Some(30_000));
        assert_eq!(found.next_start, Some(60_000));
    }

    #[test]
    fn a_restart_elsewhere_just_before_a_late_picture_counts() {
        let own_spans = [stretch(T, T + 100_000, Some(Fault))];
        let other = [
            stretch(T, T + 100_000, Some(Fault)),
            stretch(T + 101_000, T + 900_000, None),
        ];
        let own = coverage(&own_spans, &pics(&[T + 100_300]), RULES, 0);
        assert_eq!(own[0].end, T + 102_300);
        assert_eq!(
            breaks(&own, &own_spans, &other, &starts(&other), T, T + 900_000)[0].parts,
            [part(
                T + 102_300,
                T + 900_000,
                Some(BreakReason::NotRecorded)
            )]
        );
    }

    #[test]
    fn a_third_display_can_start_while_the_second_is_recorded() {
        let own = [stretch(0, 100, Some(Paused))];
        let (second, third) = (stretch(0, 500, None), stretch(200, 400, None));
        let spans = [third, second, stretch(150, 150, None)];
        assert_eq!(starts(&spans), [0, 200]);
        assert_eq!(
            breaks(&own, &own, &[second], &starts(&spans), 0, 500)[0].parts,
            [
                part(100, 200, ended(Paused)),
                part(200, 500, Some(BreakReason::NotRecorded)),
            ]
        );
    }

    #[test]
    fn only_a_restart_after_the_last_stop_counts() {
        let own = [
            stretch(0, 100, Some(Paused)),
            stretch(500, 600, Some(Locked)),
        ];
        let other = [stretch(300, 400, None), stretch(800, 900, None)];
        assert_eq!(
            breaks(&own, &own, &other, &starts(&other), 600, 900)[0].parts,
            [
                part(600, 800, ended(Locked)),
                part(800, 900, Some(BreakReason::NotRecorded)),
            ]
        );
    }

    /// Xorshift64, so a failure repeats from its seed.
    struct Random(u64);

    impl Random {
        fn below(&mut self, n: i64) -> i64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            (self.0 % n as u64) as i64
        }
    }

    /// The `oldest` that random displays use. Some of their pictures are older.
    const OLDEST: i64 = RULES.spans_since - 250_000;

    /// Merged spans and picture times on one display over some eleven minutes. Both lie
    /// on both sides of `spans_since`, with overlaps, shared times and pictures
    /// outside spans. All of them fall on whole seconds, so that spans touch or
    /// are empty, and pictures land on their edges.
    fn random_rows(r: &mut Random) -> (Vec<Stretch>, Vec<i64>) {
        let since = RULES.spans_since;
        let spans: Vec<Span> = (0..r.below(6))
            .map(|_| {
                let start = since - 100_000 + r.below(400) * 1_000;
                let reason = EndReason::ALL.get(r.below(9) as usize).copied();
                span(start, start + r.below(90) * 1_000, reason)
            })
            .collect();
        let times: Vec<i64> = (0..r.below(60))
            .map(|_| since - 300_000 + r.below(600) * 1_000)
            .collect();
        (merge_spans(&spans), times)
    }

    fn random_display(r: &mut Random) -> (Vec<Stretch>, Vec<Stretch>, Vec<Placed>) {
        let (merged, times) = random_rows(r);
        let covered = coverage(&merged, &pics(&times), RULES, OLDEST);
        let placed = place(&covered, &pics(&times));
        (merged, covered, placed)
    }

    const FROM: i64 = RULES.spans_since - 300_000;
    const TO: i64 = RULES.spans_since + 400_000;

    /// Half of the ranges start and end on whole seconds, as the rows do.
    fn random_range(r: &mut Random) -> (i64, i64) {
        let from = FROM + r.below(TO - FROM - 1);
        let to = from + 1 + r.below(TO - from);
        if r.below(2) == 0 {
            (from, to)
        } else {
            (
                from.div_euclid(1_000) * 1_000,
                (to + 999).div_euclid(1_000) * 1_000,
            )
        }
    }

    /// Every frame of `[FROM, TO)`, asked for page by page.
    fn all_frames(covered: &[Stretch], placed: &[Placed], step: i64) -> Vec<Placed> {
        let (mut all, mut next) = (Vec::new(), FROM);
        while next < TO {
            let (page, complete_to) = frames(covered, placed, next, TO, step);
            all.extend(page);
            next = complete_to;
        }
        all
    }

    #[test]
    fn a_moment_has_one_picture_at_most() {
        for seed in 1..=500 {
            let (_, covered, placed) = random_display(&mut Random(seed));
            for step in [0, 700, 7_000, 60_000] {
                let found = all_frames(&covered, &placed, step);
                for f in &found {
                    assert!(f.from < f.to, "seed {seed} step {step}: empty {f:?}");
                    assert!(
                        covered.iter().any(|s| s.start <= f.from && f.to <= s.end),
                        "seed {seed} step {step}: {f:?} leaves recorded time"
                    );
                    assert!(
                        placed
                            .iter()
                            .any(|p| p.id == f.id && p.from < f.to && f.from < p.to),
                        "seed {seed} step {step}: {f:?} stands elsewhere"
                    );
                }
                for pair in found.windows(2) {
                    assert!(
                        pair[0].to <= pair[1].from,
                        "seed {seed} step {step}: {pair:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn a_moments_picture_is_the_same_from_any_range() {
        for seed in 1..=500 {
            let mut r = Random(seed);
            let (_, covered, placed) = random_display(&mut r);
            for step in [0, 700, 7_000, 60_000] {
                let at = |found: &[Placed], t: i64| {
                    found.iter().copied().find(|f| f.from <= t && t < f.to)
                };
                let whole = all_frames(&covered, &placed, step);
                let (from, to) = random_range(&mut r);
                let (part, complete_to) = frames(&covered, &placed, from, to, step);
                for _ in 0..50 {
                    let t = from + r.below(complete_to - from);
                    assert_eq!(
                        at(&part, t),
                        at(&whole, t),
                        "seed {seed} step {step} [{from}, {to}) at {t}"
                    );
                }
            }
        }
    }

    #[test]
    fn a_ranges_own_pictures_and_their_neighbors_are_enough() {
        for seed in 1..=2_000 {
            let mut r = Random(seed);
            let (spans, times) = random_rows(&mut r);
            let (other_spans, others, _) = random_display(&mut r);
            let (from, to) = random_range(&mut r);
            let mut some: Vec<i64> = uncovered(&spans, from, to)
                .into_iter()
                .flat_map(|(a, b)| times.iter().copied().filter(move |t| (a..b).contains(t)))
                .collect();
            some.extend(times.iter().copied().filter(|&t| t < from).max());
            some.extend(times.iter().copied().filter(|&t| t >= to).min());
            some.extend(times.iter().copied().max());
            let found = |times: &[i64]| {
                let own = coverage(&spans, &pics(times), RULES, OLDEST);
                breaks(&own, &spans, &others, &starts(&other_spans), from, to)
            };
            assert_eq!(found(&some), found(&times), "seed {seed} [{from}, {to})");
        }
    }

    #[test]
    fn a_moments_break_and_reason_are_the_same_from_any_range() {
        for seed in 1..=500 {
            let mut r = Random(seed);
            let (own_spans, own, _) = random_display(&mut r);
            let (other_spans, others, _) = random_display(&mut r);
            let at = |found: &[Break], t: i64| {
                found.iter().find_map(|b| {
                    let part = b.parts.iter().find(|p| p.from <= t && t < p.to)?;
                    Some((b.start, b.end, part.reason))
                })
            };
            let whole = breaks(&own, &own_spans, &others, &starts(&other_spans), FROM, TO);
            let (from, to) = random_range(&mut r);
            let part = breaks(&own, &own_spans, &others, &starts(&other_spans), from, to);
            for _ in 0..100 {
                let t = from + r.below(to - from);
                let found = at(&part, t);
                assert_eq!(found, at(&whole, t), "seed {seed} [{from}, {to}) at {t}");
                let recorded = own.iter().any(|s| s.start <= t && t < s.end);
                assert_eq!(found.is_some(), !recorded, "seed {seed} at {t}");
            }
        }
    }
}
