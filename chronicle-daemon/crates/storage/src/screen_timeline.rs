//! Rules for when each display was recorded, and which picture stands for a
//! moment (ADR-027). No I/O.
//!
//! Times are clock milliseconds. Every interval includes its start and not its
//! end.

/// How long a picture from before `spans_since` stands for. Also how far after
/// a span's end a picture still belongs to that span, as after a crash.
pub const PICTURE_MS: i64 = 60_000;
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
}
