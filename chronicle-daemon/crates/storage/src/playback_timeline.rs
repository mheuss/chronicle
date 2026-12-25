//! Rules for playing stored audio on one clock timeline (ADR-026). No I/O.

/// Longest span one range covers.
pub const RANGE_MS: i64 = 60_000;
/// Longest stretch with no audio that a run joins across.
pub const GAP_MS: i64 = 10_000;
/// Silence ahead of the play position that stops playback.
pub const SILENCE_MS: i64 = 60_000;
/// How far past the start of a silence the resume scan looks.
pub const SCAN_MS: i64 = 600_000;
/// A source is silent in a window when its RMS is below this level.
pub const SILENCE_DBFS: f32 = -55.0;
/// Longest stored segment. The daemon never overrides `AudioConfig`'s 30 s
/// `segment_duration_secs` default (`chronicle-daemon/crates/audio/src/lib.rs`).
pub const MAX_SEGMENT_MS: i64 = 30_000;
/// Span of one run-walk step.
pub const WALK_CHUNK_MS: i64 = 3_600_000;
/// Farthest the run walk reaches on each side of its start point.
pub const WALK_CAP_MS: i64 = 86_400_000;
/// Samples per millisecond at 48 kHz.
pub const SAMPLES_PER_MS: i64 = 48;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Source {
    Mic,
    System,
}

impl Source {
    /// The value of `audio_segments.source`, which a CHECK limits to these two.
    pub fn from_column(value: &str) -> Option<Self> {
        match value {
            "mic" => Some(Self::Mic),
            "system" => Some(Self::System),
            _ => None,
        }
    }

    pub fn as_column(self) -> &'static str {
        match self {
            Self::Mic => "mic",
            Self::System => "system",
        }
    }
}

/// One `audio_segments` row, in clock milliseconds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Row {
    pub id: i64,
    pub start: i64,
    pub end: i64,
    pub source: Source,
}

impl Row {
    pub fn overlaps(&self, lo: i64, hi: i64) -> bool {
        self.start < hi && self.end > lo
    }
}

/// A stretch of stored audio with no gap over `GAP_MS`. A capped edge is where
/// the walk stopped, not where the audio ends.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Run {
    pub start: i64,
    pub end: i64,
    pub start_capped: bool,
    pub end_capped: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StopKind {
    Gap,
    Silence,
    End,
}

/// Where playback stops. `resume_found` is false on an `End` stop, and on a
/// `Silence` stop whose resume scan found nothing audible, where `resume_at` is
/// the scan's end.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Stop {
    pub kind: StopKind,
    pub resume_at: Option<i64>,
    pub resume_found: bool,
}

/// Both sources' rows joined into runs, sorted by start.
pub fn joined_runs(rows: &[Row]) -> Vec<(i64, i64)> {
    let mut spans: Vec<(i64, i64)> = rows.iter().map(|r| (r.start, r.end)).collect();
    spans.sort_unstable();
    let mut runs: Vec<(i64, i64)> = Vec::new();
    for (start, end) in spans {
        match runs.last_mut() {
            Some(last) if start - last.1 <= GAP_MS => last.1 = last.1.max(end),
            _ => runs.push((start, end)),
        }
    }
    runs
}

/// The run that holds `at`, with `start <= at < end`.
pub fn run_containing(rows: &[Row], at: i64) -> Option<(i64, i64)> {
    joined_runs(rows)
        .into_iter()
        .find(|&(start, end)| start <= at && at < end)
}

/// The run that holds `at`. `rows_in(lo, hi)` returns the rows that overlap
/// `[lo, hi)`. The window grows by `WALK_CHUNK_MS` on each side the run reaches,
/// out to `WALK_CAP_MS`, and each step queries only the new chunk.
pub fn walk_run<E>(
    at: i64,
    mut rows_in: impl FnMut(i64, i64) -> Result<Vec<Row>, E>,
) -> Result<Option<Run>, E> {
    let mut lo = at.saturating_sub(WALK_CHUNK_MS);
    let mut hi = at.saturating_add(WALK_CHUNK_MS);
    let mut rows = rows_in(lo, hi)?;
    loop {
        let Some((start, end)) = run_containing(&rows, at) else {
            return Ok(None);
        };
        let reaches_lo = start - lo <= GAP_MS;
        let reaches_hi = hi - end <= GAP_MS;
        let grow_lo = reaches_lo && lo > i64::MIN && at - lo < WALK_CAP_MS;
        let grow_hi = reaches_hi && hi < i64::MAX && hi - at < WALK_CAP_MS;
        if !grow_lo && !grow_hi {
            return Ok(Some(Run {
                start,
                end,
                start_capped: reaches_lo && lo > i64::MIN,
                end_capped: reaches_hi && hi < i64::MAX,
            }));
        }
        if grow_lo {
            let next = lo.saturating_sub(WALK_CHUNK_MS);
            rows.extend(rows_in(next, lo)?);
            lo = next;
        }
        if grow_hi {
            let next = hi.saturating_add(WALK_CHUNK_MS);
            rows.extend(rows_in(hi, next)?);
            hi = next;
        }
        rows.sort_by_key(|r| (r.start, r.id));
        rows.dedup_by_key(|r| r.id);
    }
}

/// What one range decodes, before the silence rule.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RangePlan {
    pub from: i64,
    pub planned_to: i64,
    /// Rows that overlap `[from, planned_to)`.
    pub placements: Vec<Row>,
    /// Other rows that overlap `[planned_to, scan_end)`. Decoded for the silence
    /// rule only.
    pub lookahead: Vec<Row>,
    /// `planned_to` is where the run's audio really ends.
    pub at_run_end: bool,
    /// `min(planned_to + SILENCE_MS, run end)`.
    pub scan_end: i64,
}

/// The range from `from` inside `run`. `rows` holds at least every row that
/// overlaps `[from, from + RANGE_MS + SILENCE_MS)`.
pub fn plan_range(rows: &[Row], run: Run, from: i64) -> RangePlan {
    debug_assert!(
        run.start <= from && from < run.end,
        "from lies outside the run"
    );
    let planned_to = from.saturating_add(RANGE_MS).min(run.end);
    let scan_end = planned_to.saturating_add(SILENCE_MS).min(run.end);
    let mut placements: Vec<Row> = rows
        .iter()
        .copied()
        .filter(|r| r.overlaps(from, planned_to))
        .collect();
    let mut lookahead: Vec<Row> = rows
        .iter()
        .copied()
        .filter(|r| !r.overlaps(from, planned_to) && r.overlaps(planned_to, scan_end))
        .collect();
    placements.sort_by_key(|r| (r.start, r.id));
    lookahead.sort_by_key(|r| (r.start, r.id));
    RangePlan {
        from,
        planned_to,
        placements,
        lookahead,
        at_run_end: planned_to == run.end && !run.end_capped,
        scan_end,
    }
}

/// The span whose rows a range file depends on. Prepare, the hit check, and the
/// reconcile all fingerprint the rows that overlap it, plus the lookbehind
/// `range_fp` names. The extra `GAP_MS` covers
/// a row that joins the run past the silence scan and so moves the run end the
/// scan reads.
pub fn dependency_interval(from: i64, planned_to: i64) -> (i64, i64) {
    (from, planned_to.saturating_add(SILENCE_MS + GAP_MS))
}

/// The fingerprint of a range file from `from`: every row in `rows` that
/// overlaps its dependency interval, and every row that ends at `from` where a
/// row of its source starts. That row decides whether the next one fades in.
/// The writer and the reconcile both use it.
pub fn range_fp(rows: &[Row], from: i64, planned_to: i64) -> u64 {
    let (lo, hi) = dependency_interval(from, planned_to);
    let fades_next =
        |r: &Row| r.end == from && rows.iter().any(|o| o.source == r.source && o.start == from);
    fingerprint(
        rows.iter()
            .filter(|r| r.overlaps(lo, hi) || fades_next(r))
            .map(|r| (r.id, r.start)),
    )
}

/// FNV-1a 64. Written here because `std`'s hasher output can change between
/// Rust releases, and file names must not.
pub fn fnv1a(bytes: &[u8]) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for b in bytes {
        hash ^= u64::from(*b);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

/// FNV-1a over the sorted `(id, start)` keys, each as two little-endian i64s.
pub fn fingerprint(keys: impl IntoIterator<Item = (i64, i64)>) -> u64 {
    let mut keys: Vec<(i64, i64)> = keys.into_iter().collect();
    keys.sort_unstable();
    let mut bytes = Vec::with_capacity(keys.len() * 16);
    for (id, start) in keys {
        bytes.extend_from_slice(&id.to_le_bytes());
        bytes.extend_from_slice(&start.to_le_bytes());
    }
    fnv1a(&bytes)
}

/// Level-scan window.
pub const WINDOW_MS: i64 = 1_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Level {
    Silent,
    Audible,
    /// Past the run's end, or a quiet window shorter than 1 s.
    Uncovered,
}

/// One source's samples at 48 kHz, with `samples[0]` at the `from` passed to
/// `window_levels`, and the spans its rows cover.
#[derive(Debug, Clone)]
pub struct Track {
    pub source: Source,
    pub samples: Vec<f32>,
    pub covered: Vec<(i64, i64)>,
}

fn rms(samples: &[f32]) -> f32 {
    if samples.is_empty() {
        return 0.0;
    }
    (samples.iter().map(|s| s * s).sum::<f32>() / samples.len() as f32).sqrt()
}

fn silence_threshold() -> f32 {
    10f32.powf(SILENCE_DBFS / 20.0)
}

/// Levels of the 1 s windows of `[from, end)`. A window is audible when any
/// source with a row in it is at or above `SILENCE_DBFS`. Windows at or past
/// `covered_end`, and a quiet window cut short by `end` or `covered_end`, are
/// `Uncovered`.
pub fn window_levels(from: i64, end: i64, covered_end: i64, tracks: &[Track]) -> Vec<Level> {
    let threshold = silence_threshold();
    let count = (end - from + WINDOW_MS - 1) / WINDOW_MS;
    (0..count)
        .map(|w| {
            let ws = from + w * WINDOW_MS;
            if ws >= covered_end {
                return Level::Uncovered;
            }
            let we = ws.saturating_add(WINDOW_MS).min(end);
            let audible = tracks.iter().any(|t| {
                let has_row = t.covered.iter().any(|&(s, e)| s < we && e > ws);
                let a = ((ws - from) * SAMPLES_PER_MS) as usize;
                let b = (((we - from) * SAMPLES_PER_MS) as usize).min(t.samples.len());
                has_row && a < b && rms(&t.samples[a..b]) >= threshold
            });
            if audible {
                Level::Audible
            } else if end.min(covered_end).saturating_sub(ws) < WINDOW_MS {
                Level::Uncovered
            } else {
                Level::Silent
            }
        })
        .collect()
}

/// The first window before `limit` that starts `SILENCE_MS` of silent windows.
pub fn silence_cut(levels: &[Level], limit: usize) -> Option<usize> {
    let need = (SILENCE_MS / WINDOW_MS) as usize;
    let mut i = 0;
    while i < limit.min(levels.len()) {
        let silent = levels[i..]
            .iter()
            .take_while(|l| **l == Level::Silent)
            .count();
        if silent >= need {
            return Some(i);
        }
        i += silent.max(1);
    }
    None
}

pub fn first_audible(levels: &[Level]) -> Option<usize> {
    levels.iter().position(|l| *l == Level::Audible)
}

/// Length of each fade at a segment-boundary hole: 2 ms.
pub const FADE_SAMPLES: usize = 96;

/// One source's decoded segments placed on a buffer of `len` samples that
/// starts at `from`. Each segment is clipped to its own `[start, end)`. Where a
/// segment's audio stops short of its `end`, its last samples fade out, and a
/// segment that starts at that `end` fades in.
pub fn place_track(from: i64, len: usize, segments: &[(Row, Vec<f32>)]) -> Vec<f32> {
    let mut out = vec![0.0f32; len];
    let mut ordered: Vec<&(Row, Vec<f32>)> = segments.iter().collect();
    ordered.sort_by_key(|(r, _)| (r.start, r.id));
    let mut short_end: Option<i64> = None;
    for (row, decoded) in ordered {
        let want = ((row.end - row.start) * SAMPLES_PER_MS) as usize;
        let mut samples = decoded[..decoded.len().min(want)].to_vec();
        if short_end == Some(row.start) {
            let n = FADE_SAMPLES.min(samples.len());
            for (k, s) in samples.iter_mut().take(n).enumerate() {
                *s *= k as f32 / n as f32;
            }
        }
        short_end = None;
        if samples.len() < want {
            let n = FADE_SAMPLES.min(samples.len());
            let last = samples.len();
            for k in 0..n {
                samples[last - 1 - k] *= k as f32 / n as f32;
            }
            short_end = Some(row.end);
        }
        let offset = (row.start - from) * SAMPLES_PER_MS;
        for (k, s) in samples.iter().enumerate() {
            let at = offset + k as i64;
            if at >= 0 && (at as usize) < len {
                out[at as usize] += s;
            }
        }
    }
    out
}

/// The sum of each track's first `len` samples. The WAV writer clamps.
pub fn mix(tracks: &[Vec<f32>], len: usize) -> Vec<f32> {
    let mut out = vec![0.0f32; len];
    for t in tracks {
        for (o, s) in out.iter_mut().zip(t.iter()) {
            *o += s;
        }
    }
    out
}

/// Synthetic test signals for the silence rule. No recorded audio is used.
pub mod synth {
    use super::rms;

    struct Noise(u64);

    impl Noise {
        fn new(seed: u64) -> Self {
            Self(seed.max(1))
        }
        /// Xorshift64 white noise in [-1, 1].
        fn next(&mut self) -> f32 {
            let mut x = self.0;
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            self.0 = x;
            ((x >> 40) as f32 / (1u64 << 24) as f32) * 2.0 - 1.0
        }
    }

    fn scale_to(samples: &mut [f32], dbfs: f32) {
        let now = rms(samples);
        if now > 0.0 {
            let k = 10f32.powf(dbfs / 20.0) / now;
            samples.iter_mut().for_each(|s| *s *= k);
        }
    }

    /// White noise at `floor_db` RMS: a quiet room.
    pub fn room(seconds: usize, floor_db: f32, seed: u64) -> Vec<f32> {
        let mut noise = Noise::new(seed);
        let mut out: Vec<f32> = (0..seconds * 48_000).map(|_| noise.next()).collect();
        scale_to(&mut out, floor_db);
        out
    }

    /// A quiet room plus soft speech. Speech is noise band-passed to about
    /// 300 to 3,000 Hz, at `speech_db` RMS, gated into 200 ms bursts every
    /// 250 ms, with a 2 s pause every 10 s.
    pub fn soft_speech(seconds: usize, floor_db: f32, speech_db: f32, seed: u64) -> Vec<f32> {
        let n = seconds * 48_000;
        let mut noise = Noise::new(seed ^ 0x9e37_79b9_7f4a_7c15);
        let hp = (-2.0 * std::f32::consts::PI * 300.0 / 48_000.0).exp();
        let lp = (-2.0 * std::f32::consts::PI * 3_000.0 / 48_000.0).exp();
        let (mut x_prev, mut hp_prev, mut lp_prev) = (0.0f32, 0.0f32, 0.0f32);
        let mut band: Vec<f32> = (0..n)
            .map(|_| {
                let x = noise.next();
                let h = hp * (hp_prev + x - x_prev);
                x_prev = x;
                hp_prev = h;
                lp_prev = (1.0 - lp) * h + lp * lp_prev;
                lp_prev
            })
            .collect();
        scale_to(&mut band, speech_db);
        let mut out = room(seconds, floor_db, seed);
        for (i, b) in band.iter().enumerate() {
            let paused = (i / 48_000) % 10 >= 8;
            let burst = i % 12_000 < 9_600;
            if !paused && burst {
                out[i] += b;
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sys(id: i64, start: i64, end: i64) -> Row {
        Row {
            id,
            start,
            end,
            source: Source::System,
        }
    }
    fn mic(id: i64, start: i64, end: i64) -> Row {
        Row {
            id,
            start,
            end,
            source: Source::Mic,
        }
    }

    #[test]
    fn a_gap_of_9999_or_10000_ms_joins_and_10001_splits() {
        for (gap, joined) in [(9_999, true), (10_000, true), (10_001, false)] {
            let rows = [sys(1, 0, 30_000), sys(2, 30_000 + gap, 60_000 + gap)];
            assert_eq!(joined_runs(&rows).len() == 1, joined, "gap {gap}");
        }
    }

    #[test]
    fn runs_join_both_sources() {
        let rows = [
            sys(1, 0, 30_000),
            mic(2, 35_000, 65_000),
            sys(3, 70_000, 100_000),
        ];
        assert_eq!(joined_runs(&rows), vec![(0, 100_000)]);
    }

    #[test]
    fn run_containing_is_start_inclusive_end_exclusive() {
        let rows = [sys(1, 1_000, 31_000)];
        assert_eq!(run_containing(&rows, 1_000), Some((1_000, 31_000)));
        assert_eq!(run_containing(&rows, 31_000), None);
        assert_eq!(run_containing(&rows, 999), None);
    }

    #[test]
    fn plan_places_unrelated_mic_and_system_starts_by_their_start() {
        let rows = [
            sys(1, 0, 30_000),
            mic(2, 12_345, 42_345),
            sys(3, 30_000, 60_000),
        ];
        let run = Run {
            start: 0,
            end: 60_000,
            start_capped: false,
            end_capped: false,
        };
        let plan = plan_range(&rows, run, 5_000);
        assert_eq!(plan.planned_to, 60_000);
        let starts: Vec<i64> = plan.placements.iter().map(|r| r.start).collect();
        assert_eq!(starts, vec![0, 12_345, 30_000]);
        assert!(plan.at_run_end);
        assert!(plan.lookahead.is_empty());
    }

    #[test]
    fn plan_ends_at_from_plus_range_and_lists_lookahead() {
        let rows: Vec<Row> = (0..6)
            .map(|i| sys(i, i * 30_000, (i + 1) * 30_000))
            .collect();
        let run = Run {
            start: 0,
            end: 180_000,
            start_capped: false,
            end_capped: false,
        };
        let plan = plan_range(&rows, run, 0);
        assert_eq!(plan.planned_to, RANGE_MS);
        assert_eq!(plan.scan_end, RANGE_MS + SILENCE_MS);
        assert_eq!(plan.placements.len(), 2);
        assert_eq!(plan.lookahead.len(), 2);
        assert!(!plan.at_run_end);
    }

    #[test]
    fn a_capped_run_end_is_not_a_run_end() {
        let rows = [sys(1, 0, 30_000)];
        let run = Run {
            start: 0,
            end: 30_000,
            start_capped: false,
            end_capped: true,
        };
        assert!(!plan_range(&rows, run, 0).at_run_end);
    }

    #[test]
    fn walk_grows_by_chunks_until_the_run_ends() {
        let rows: Vec<Row> = (0..400)
            .map(|i| sys(i, i * 30_000, (i + 1) * 30_000))
            .collect();
        let mut calls = 0;
        let run = walk_run(6_000_000, |lo, hi| {
            calls += 1;
            Ok::<_, ()>(
                rows.iter()
                    .copied()
                    .filter(|r| r.overlaps(lo, hi))
                    .collect(),
            )
        })
        .unwrap()
        .unwrap();
        assert_eq!((run.start, run.end), (0, 12_000_000));
        assert!(!run.start_capped && !run.end_capped);
        assert!(calls > 1);
    }

    #[test]
    fn walk_queries_each_new_chunk_once() {
        let rows: Vec<Row> = (0..400)
            .map(|i| sys(i, i * 30_000, (i + 1) * 30_000))
            .collect();
        let mut spans = Vec::new();
        walk_run(6_000_000, |lo, hi| {
            spans.push((lo, hi));
            Ok::<_, ()>(
                rows.iter()
                    .copied()
                    .filter(|r| r.overlaps(lo, hi))
                    .collect(),
            )
        })
        .unwrap();
        assert_eq!(
            spans[0],
            (6_000_000 - WALK_CHUNK_MS, 6_000_000 + WALK_CHUNK_MS)
        );
        for &(lo, hi) in &spans[1..] {
            assert_eq!(hi - lo, WALK_CHUNK_MS);
        }
        for (i, a) in spans.iter().enumerate() {
            for b in &spans[i + 1..] {
                assert!(a.1 <= b.0 || b.1 <= a.0, "{a:?} overlaps {b:?}");
            }
        }
    }

    fn walk(rows: &[Row], at: i64) -> Option<Run> {
        walk_run(at, |lo, hi| {
            Ok::<_, ()>(
                rows.iter()
                    .copied()
                    .filter(|r| r.overlaps(lo, hi))
                    .collect(),
            )
        })
        .unwrap()
    }

    #[test]
    fn walk_joins_a_10_s_gap_that_crosses_the_upper_chunk_edge() {
        let rows = [sys(1, -30_000, 3_595_000), sys(2, 3_605_000, 3_635_000)];
        let run = walk(&rows, 0).unwrap();
        assert_eq!((run.end, run.end_capped), (3_635_000, false));
    }

    #[test]
    fn walk_joins_a_10_s_gap_that_crosses_the_lower_chunk_edge() {
        let rows = [sys(1, -3_595_000, 30_000), sys(2, -3_635_000, -3_605_000)];
        let run = walk(&rows, 0).unwrap();
        assert_eq!((run.start, run.start_capped), (-3_635_000, false));
    }

    #[test]
    fn walk_does_not_cap_a_run_at_the_ends_of_i64() {
        let run = walk(&[sys(1, i64::MAX - 1_500, i64::MAX)], i64::MAX - 1_500).unwrap();
        assert_eq!((run.end, run.end_capped), (i64::MAX, false));
        let run = walk(&[sys(1, i64::MIN, i64::MIN + 1_500)], i64::MIN).unwrap();
        assert_eq!((run.start, run.start_capped), (i64::MIN, false));
    }

    #[test]
    fn walk_stops_at_a_gap_over_10_s_across_the_chunk_edge() {
        let rows = [sys(1, -30_000, 3_595_000), sys(2, 3_605_001, 3_635_001)];
        let run = walk(&rows, 0).unwrap();
        assert_eq!((run.end, run.end_capped), (3_595_000, false));
    }

    #[test]
    fn lookahead_excludes_a_row_that_crosses_planned_to() {
        let rows = [
            sys(1, 0, 30_000),
            sys(2, 45_000, 75_000),
            sys(3, 75_000, 100_000),
        ];
        let run = Run {
            start: 0,
            end: 100_000,
            start_capped: false,
            end_capped: false,
        };
        let plan = plan_range(&rows, run, 0);
        let ids = |v: &[Row]| v.iter().map(|r| r.id).collect::<Vec<_>>();
        assert_eq!(ids(&plan.placements), vec![1, 2]);
        assert_eq!(ids(&plan.lookahead), vec![3]);
        assert_eq!(plan.scan_end, 100_000);
    }

    #[test]
    fn walk_stops_at_24_h_each_side() {
        let day = WALK_CAP_MS;
        let rows: Vec<Row> = (0..(4 * day / 30_000))
            .map(|i| sys(i, i * 30_000, (i + 1) * 30_000))
            .collect();
        let at = 2 * day;
        let run = walk_run(at, |lo, hi| {
            Ok::<_, ()>(
                rows.iter()
                    .copied()
                    .filter(|r| r.overlaps(lo, hi))
                    .collect(),
            )
        })
        .unwrap()
        .unwrap();
        assert!(run.start_capped && run.end_capped);
        assert!(at - run.start <= day + MAX_SEGMENT_MS);
        assert!(run.end - at <= day + MAX_SEGMENT_MS);
    }

    #[test]
    fn walk_returns_none_outside_every_run() {
        let rows = [sys(1, 0, 30_000)];
        let r = walk_run(100_000, |lo, hi| {
            Ok::<_, ()>(
                rows.iter()
                    .copied()
                    .filter(|r| r.overlaps(lo, hi))
                    .collect(),
            )
        });
        assert_eq!(r, Ok(None));
    }

    #[test]
    fn the_dependency_interval_ends_silence_and_gap_past_planned_to() {
        assert_eq!(
            dependency_interval(1_000, 61_000),
            (1_000, 61_000 + SILENCE_MS + GAP_MS)
        );
    }

    #[test]
    fn fnv1a_matches_its_published_vectors() {
        assert_eq!(fnv1a(b""), 0xcbf2_9ce4_8422_2325);
        assert_eq!(fnv1a(b"a"), 0xaf63_dc4c_8601_ec8c);
    }

    #[test]
    fn the_fingerprint_ignores_order_and_sees_every_key() {
        let a = fingerprint([(1, 10), (2, 20)]);
        assert_eq!(a, fingerprint([(2, 20), (1, 10)]));
        assert_ne!(a, fingerprint([(1, 10)]));
        assert_ne!(a, fingerprint([(1, 10), (2, 21)]));
    }

    use super::synth::{room, soft_speech};

    fn track(source: Source, from: i64, samples: Vec<f32>) -> Track {
        let end = from + samples.len() as i64 / SAMPLES_PER_MS;
        Track {
            source,
            samples,
            covered: vec![(from, end)],
        }
    }

    fn levels_of(tracks: &[Track], seconds: i64) -> Vec<Level> {
        window_levels(0, seconds * 1_000, seconds * 1_000, tracks)
    }

    #[test]
    fn fixture_i_a_quiet_room_for_70_s_stops() {
        let t = [track(Source::Mic, 0, room(70, -62.0, 1))];
        assert_eq!(silence_cut(&levels_of(&t, 70), 70), Some(0));
    }

    #[test]
    fn fixture_ii_soft_speech_at_minus_45_never_stops() {
        let t = [track(Source::Mic, 0, soft_speech(120, -62.0, -45.0, 2))];
        assert_eq!(silence_cut(&levels_of(&t, 120), 120), None);
    }

    #[test]
    fn fixture_iii_soft_speech_at_minus_50_never_stops() {
        let t = [track(Source::Mic, 0, soft_speech(120, -62.0, -50.0, 3))];
        assert_eq!(silence_cut(&levels_of(&t, 120), 120), None);
    }

    #[test]
    fn fixture_iv_two_quiet_floors_each_below_the_threshold_stop() {
        let t = [
            track(Source::Mic, 0, room(70, -58.0, 4)),
            track(Source::System, 0, room(70, -58.0, 5)),
        ];
        assert_eq!(silence_cut(&levels_of(&t, 70), 70), Some(0));
    }

    #[test]
    fn fixture_v_one_silent_source_and_one_speaking_never_stops() {
        let t = [
            track(Source::Mic, 0, vec![0.0; 120 * 48_000]),
            track(Source::System, 0, soft_speech(120, -62.0, -45.0, 6)),
        ];
        assert_eq!(silence_cut(&levels_of(&t, 120), 120), None);
    }

    #[test]
    fn fifty_nine_silent_windows_do_not_cut_and_sixty_do() {
        let mut l = vec![Level::Audible; 5];
        l.extend(vec![Level::Silent; 59]);
        l.push(Level::Audible);
        assert_eq!(silence_cut(&l, l.len()), None);
        let mut l = vec![Level::Audible; 5];
        l.extend(vec![Level::Silent; 60]);
        assert_eq!(silence_cut(&l, l.len()), Some(5));
    }

    #[test]
    fn uncovered_windows_end_a_silent_stretch() {
        let mut l = vec![Level::Silent; 30];
        l.extend(vec![Level::Uncovered; 40]);
        assert_eq!(silence_cut(&l, 30), None);
    }

    #[test]
    fn a_cut_must_start_before_the_limit() {
        let l = vec![Level::Silent; 120];
        assert_eq!(silence_cut(&l, 0), None);
        assert_eq!(silence_cut(&l, 1), Some(0));
    }

    #[test]
    fn windows_at_or_past_covered_end_are_uncovered() {
        let t = [track(Source::System, 0, vec![0.5; 10 * 48_000])];
        let l = window_levels(0, 10_000, 5_000, &t);
        assert_eq!(l[4], Level::Audible);
        assert_eq!(l[5], Level::Uncovered);
    }

    #[test]
    fn a_source_with_no_row_in_a_window_is_silent_there() {
        let mut t = track(Source::System, 0, vec![0.5; 10 * 48_000]);
        t.covered = vec![(0, 3_000)];
        let l = window_levels(0, 10_000, 10_000, &[t]);
        assert_eq!(l[2], Level::Audible);
        assert_eq!(l[3], Level::Silent);
    }

    #[test]
    fn a_quiet_partial_last_second_does_not_count_toward_60_s() {
        let t = [track(Source::System, 0, vec![0.0; 59_999 * 48])];
        let l = window_levels(0, 59_999, 59_999, &t);
        assert_eq!(l[59], Level::Uncovered);
        assert_eq!(silence_cut(&l, l.len()), None);
        let t = [track(Source::System, 0, vec![0.0; 60_000 * 48])];
        assert_eq!(
            silence_cut(&window_levels(0, 60_000, 60_000, &t), 60),
            Some(0)
        );
    }

    #[test]
    fn a_seek_with_a_fractional_last_second_needs_60_full_seconds() {
        let t = [track(Source::System, 500, vec![0.0; 60_000 * 48])];
        let l = window_levels(500, 60_500, 60_000, &t);
        assert_eq!(silence_cut(&l, l.len()), None);
    }

    #[test]
    fn first_audible_finds_the_first_audible_window() {
        let l = [Level::Silent, Level::Audible, Level::Silent, Level::Audible];
        assert_eq!(first_audible(&l), Some(1));
        assert_eq!(first_audible(&[Level::Silent]), None);
    }

    #[test]
    fn an_audible_partial_window_stays_audible() {
        let t = [track(Source::System, 0, vec![0.5; 1_500 * 48])];
        assert_eq!(window_levels(0, 1_500, 1_500, &t)[1], Level::Audible);
        let t = [track(Source::System, 0, vec![0.5; 2_000 * 48])];
        assert_eq!(window_levels(0, 2_000, 1_500, &t)[1], Level::Audible);
    }

    #[test]
    fn a_quiet_partial_window_at_i64_max_stays_uncovered() {
        let from = i64::MAX - 1_500;
        let t = [track(Source::System, from, vec![0.0; 1_500 * 48])];
        let l = window_levels(from, i64::MAX, i64::MAX, &t);
        assert_eq!(l, vec![Level::Silent, Level::Uncovered]);
    }

    #[test]
    fn place_track_puts_a_segment_at_its_start_offset() {
        let row = sys(1, 1_000, 2_000);
        let out = place_track(0, 3_000 * 48, &[(row, vec![0.5; 48_000])]);
        assert_eq!(out[1_000 * 48 - 1], 0.0);
        assert_eq!(out[1_500 * 48], 0.5);
        assert_eq!(out[2_000 * 48], 0.0);
    }

    #[test]
    fn place_track_trims_a_head_before_from() {
        let row = sys(1, 0, 2_000);
        let mut decoded = vec![0.1; 48_000];
        decoded.extend(vec![0.7; 48_000]);
        let out = place_track(1_000, 1_000 * 48, &[(row, decoded)]);
        assert_eq!(out[0], 0.7);
    }

    #[test]
    fn place_track_clips_padding_past_a_segments_end() {
        let row = sys(1, 0, 1_000);
        let out = place_track(0, 2_000 * 48, &[(row, vec![0.5; 2 * 48_000])]);
        assert_eq!(out[1_000 * 48], 0.0);
    }

    #[test]
    fn a_short_segment_fades_out_and_its_follower_fades_in() {
        let a = sys(1, 0, 1_000);
        let b = sys(2, 1_000, 2_000);
        let short = vec![0.5; 48_000 - 312];
        let out = place_track(0, 2_000 * 48, &[(a, short), (b, vec![0.5; 48_000])]);
        let hole_start = 48_000 - 312;
        assert!(out[hole_start - 1].abs() < 0.01);
        assert_eq!(out[hole_start], 0.0);
        assert!(out[48_000].abs() < 0.01);
        assert_eq!(out[48_000 + FADE_SAMPLES], 0.5);
        let max_step = out
            .windows(2)
            .map(|w| (w[1] - w[0]).abs())
            .fold(0.0f32, f32::max);
        assert!(max_step <= 0.5 / FADE_SAMPLES as f32 + 1e-6, "{max_step}");
    }

    #[test]
    fn a_full_length_segment_is_not_faded() {
        let a = sys(1, 0, 1_000);
        let b = sys(2, 1_000, 2_000);
        let out = place_track(
            0,
            2_000 * 48,
            &[(a, vec![0.5; 48_000]), (b, vec![0.5; 48_000])],
        );
        assert!(out.iter().all(|s| *s == 0.5));
    }

    #[test]
    fn mix_sums_sources_and_opposite_polarity_cancels() {
        let m = mix(&[vec![0.25; 4], vec![0.5; 4]], 4);
        assert_eq!(m, vec![0.75; 4]);
        let m = mix(&[vec![0.5; 4], vec![-0.5; 4]], 4);
        assert!(m.iter().all(|s| s.abs() < 1e-6));
    }

    #[test]
    fn two_loud_sources_clamp_in_the_wav_without_wrapping() {
        let m = mix(&[vec![0.9; 4], vec![0.9; 4]], 4);
        let wav = crate::playback_cache::wav_bytes(&m);
        let first = i16::from_le_bytes([wav[44], wav[45]]);
        assert_eq!(first, 32_767);
    }
}
