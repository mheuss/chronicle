//! Catches a capture stream that stops delivering buffers without any
//! ScreenCaptureKit callback, as after a replayd crash (CHR-192).
//!
//! A healthy stream delivers one screen buffer per frame interval, even on
//! an unchanged screen. That cadence is measured, not promised:
//! SCStream.h calls `minimumFrameInterval` a throttle. The threshold is a
//! multiple of the interval. A floor keeps the stream delegate's -3815 ahead
//! of this check.

use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use chronicle_capture::EngineStatusProbe;
use tokio::time::MissedTickBehavior;

const MIN_STALL_THRESHOLD: Duration = Duration::from_secs(10);

/// The stall threshold T and the heartbeat H for a frame interval.
pub fn stall_timing(frame_interval_secs: f64) -> (Duration, Duration) {
    let threshold = Duration::from_secs_f64(frame_interval_secs * 5.0).max(MIN_STALL_THRESHOLD);
    (threshold, threshold / 2)
}

/// The heartbeat. Its first tick is one period out, and missed ticks are
/// skipped, so a wake or a busy loop never bursts ticks.
pub fn stall_heartbeat(period: Duration) -> tokio::time::Interval {
    let mut interval = tokio::time::interval_at(tokio::time::Instant::now() + period, period);
    interval.set_missed_tick_behavior(MissedTickBehavior::Skip);
    interval
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Stall {
    pub display_id: u32,
    pub quiet_for: Duration,
}

/// What one heartbeat decided.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StallCheck {
    Quiet,
    /// A display stalled, but the engine had already left Running.
    Lost(Stall),
    /// `ended_at` is the tick that last saw the display make progress, up to
    /// one heartbeat after its last buffer, or the run's start if it never
    /// did. For a stuck filter update, it is the update's submit time. The
    /// death budget measures the run up to it, so the stall's quiet time
    /// doesn't count as healthy.
    Stalled {
        run: u64,
        stall: Stall,
        ended_at: Instant,
    },
}

struct Seen {
    display_id: u32,
    count: u64,
    moved_at: Instant,
}

/// Per display, the last count seen and the uptime Instant it last moved.
/// `Instant` doesn't advance during system sleep, so sleep never counts as
/// quiet time.
pub struct StallWatch {
    threshold: Duration,
    seen: Vec<Seen>,
}

impl StallWatch {
    pub fn new(threshold: Duration) -> Self {
        Self {
            threshold,
            seen: Vec::new(),
        }
    }

    /// The baseline at a successful start. Every display's quiet time starts
    /// at `now`, so each run gets a full threshold.
    pub fn reset(&mut self, now: Instant, counts: impl Iterator<Item = (u32, u64)>) {
        self.seen.clear();
        self.seen.extend(counts.map(|(display_id, count)| Seen {
            display_id,
            count,
            moved_at: now,
        }));
    }

    pub fn clear(&mut self) {
        self.seen.clear();
    }

    /// Note every count that moved, then return the first display, in start
    /// order, quiet for the threshold or longer.
    pub fn observe(
        &mut self,
        now: Instant,
        counts: impl Iterator<Item = (u32, u64)>,
    ) -> Option<Stall> {
        let mut stall = None;
        for (seen, (display_id, count)) in self.seen.iter_mut().zip(counts) {
            debug_assert_eq!(seen.display_id, display_id, "counts out of start order");
            if count != seen.count {
                seen.count = count;
                seen.moved_at = now;
                continue;
            }
            let quiet_for = now.saturating_duration_since(seen.moved_at);
            if stall.is_none() && quiet_for >= self.threshold {
                stall = Some(Stall {
                    display_id: seen.display_id,
                    quiet_for,
                });
            }
        }
        stall
    }
}

/// Each display's buffer count, in start order.
pub fn buffer_counts(probe: &EngineStatusProbe) -> impl Iterator<Item = (u32, u64)> + '_ {
    probe
        .display_buffers
        .iter()
        .map(|d| (d.display_id, d.count.load(Ordering::Relaxed)))
}

/// One heartbeat for the current run. On a stall, `fail_if_running` decides
/// between Stalled and Lost. A stall clears the watch either way. One run
/// reports at most one stall. The first stall stops the runtime, so a second
/// frozen display in the same run is never reported.
pub fn decide_stall(
    probe: &EngineStatusProbe,
    watch: &mut StallWatch,
    run: u64,
    now: Instant,
) -> StallCheck {
    let Some(stall) = watch.observe(now, buffer_counts(probe)) else {
        return StallCheck::Quiet;
    };
    watch.clear();
    if probe.fail_if_running() {
        StallCheck::Stalled {
            run,
            stall,
            ended_at: now - stall.quiet_for,
        }
    } else {
        StallCheck::Lost(stall)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, AtomicUsize};

    use chronicle_capture::{DisplayBuffers, EngineState};

    const T: Duration = Duration::from_secs(10);
    const H: Duration = Duration::from_secs(5);
    const MS: Duration = Duration::from_millis(1);

    fn one(display_id: u32, count: u64) -> std::iter::Once<(u32, u64)> {
        std::iter::once((display_id, count))
    }

    fn probe(state: EngineState, counts: &[(u32, u64)]) -> EngineStatusProbe {
        EngineStatusProbe {
            frames_captured: Arc::new(AtomicU64::new(0)),
            frames_dropped: Arc::new(AtomicU64::new(0)),
            state: Arc::new(AtomicU8::new(state as u8)),
            active_displays: Arc::new(AtomicUsize::new(counts.len())),
            display_buffers: counts
                .iter()
                .map(|&(display_id, count)| DisplayBuffers {
                    display_id,
                    count: Arc::new(AtomicU64::new(count)),
                })
                .collect(),
            ui_exclusion_known: Arc::new(AtomicBool::new(false)),
        }
    }

    #[test]
    fn timing_is_five_intervals_with_a_ten_second_floor() {
        let s = Duration::from_secs;
        assert_eq!(stall_timing(2.0), (s(10), s(5)));
        assert_eq!(stall_timing(0.5), (s(10), s(5)));
        assert_eq!(stall_timing(4.0), (s(20), s(10)));
        assert_eq!(stall_timing(60.0), (s(300), s(150)));
    }

    #[tokio::test]
    async fn the_heartbeat_skips_missed_ticks() {
        let interval = stall_heartbeat(H);
        assert_eq!(interval.missed_tick_behavior(), MissedTickBehavior::Skip);
        assert_eq!(interval.period(), H);
    }

    #[test]
    fn moving_counts_never_stall() {
        let t0 = Instant::now();
        let mut watch = StallWatch::new(T);
        watch.reset(t0, one(1, 0));
        for k in 1..=10u32 {
            assert_eq!(watch.observe(t0 + H * k, one(1, u64::from(k))), None);
        }
    }

    #[test]
    fn a_frozen_count_stalls_at_the_threshold_and_not_before() {
        let t0 = Instant::now();
        let mut watch = StallWatch::new(T);
        watch.reset(t0, one(1, 5));
        assert_eq!(watch.observe(t0 + T - MS, one(1, 5)), None);
        assert_eq!(
            watch.observe(t0 + T, one(1, 5)),
            Some(Stall {
                display_id: 1,
                quiet_for: T
            })
        );
    }

    #[test]
    fn of_two_displays_the_frozen_one_stalls() {
        let t0 = Instant::now();
        let mut watch = StallWatch::new(T);
        watch.reset(t0, [(1, 0), (2, 0)].into_iter());
        assert_eq!(watch.observe(t0 + H, [(1, 1), (2, 0)].into_iter()), None);
        let stall = watch.observe(t0 + T, [(1, 2), (2, 0)].into_iter());
        assert_eq!(stall.map(|s| s.display_id), Some(2));
    }

    #[test]
    fn a_reset_after_a_stall_gives_a_full_threshold() {
        let t0 = Instant::now();
        let mut watch = StallWatch::new(T);
        watch.reset(t0, one(1, 0));
        assert!(watch.observe(t0 + T, one(1, 0)).is_some());
        let t1 = t0 + T + H;
        watch.reset(t1, one(1, 0));
        assert_eq!(watch.observe(t1 + T - MS, one(1, 0)), None);
        assert!(watch.observe(t1 + T, one(1, 0)).is_some());
    }

    #[test]
    fn an_empty_or_cleared_watch_never_stalls() {
        let t0 = Instant::now();
        let mut watch = StallWatch::new(T);
        assert_eq!(watch.observe(t0 + T * 3, one(1, 0)), None);
        watch.reset(t0, one(1, 0));
        watch.clear();
        assert_eq!(watch.observe(t0 + T * 3, one(1, 0)), None);
    }

    #[test]
    fn a_late_observing_tick_costs_one_more_heartbeat() {
        // The last buffer lands at 0.1 s and the ticks run slightly late.
        let t0 = Instant::now();
        let at = |ms: u64| t0 + Duration::from_millis(ms);
        let mut watch = StallWatch::new(T);
        watch.reset(t0, one(1, 0));
        assert_eq!(
            watch.observe(at(5_002), one(1, 1)),
            None,
            "sees the 0.1 s buffer"
        );
        assert_eq!(watch.observe(at(10_001), one(1, 1)), None);
        assert_eq!(
            watch.observe(at(15_001), one(1, 1)),
            None,
            "9.999 s is under T"
        );
        let stall = watch
            .observe(at(20_001), one(1, 1))
            .expect("stalls at 20.001 s");
        assert_eq!(stall.quiet_for, Duration::from_millis(14_999));
    }

    #[test]
    fn detection_stays_within_t_plus_two_heartbeats() {
        // Buffers at 1 s and at `last`. The tick that first sees `last` runs
        // `late`; the others run on time.
        for phase_ms in [0u64, 1, 2_500, 4_999] {
            for late_ms in [0u64, 1, 500] {
                let t0 = Instant::now();
                let last = H + Duration::from_millis(phase_ms);
                let late = Duration::from_millis(late_ms);
                let count_at =
                    |at: Duration| u64::from(at >= Duration::from_secs(1)) + u64::from(at >= last);
                let mut watch = StallWatch::new(T);
                watch.reset(t0, one(1, 0));
                let mut saw_last = false;
                let mut delay = None;
                for k in 1..=20u32 {
                    let mut tick = H * k;
                    if !saw_last && tick >= last {
                        saw_last = true;
                        tick += late;
                    }
                    if watch.observe(t0 + tick, one(1, count_at(tick))).is_some() {
                        delay = Some(tick - last);
                        break;
                    }
                }
                let delay = delay.expect("a frozen stream stalls");
                assert!(
                    delay >= T && delay <= T + H * 2,
                    "phase {phase_ms} ms, late {late_ms} ms: detected after {delay:?}"
                );
            }
        }
    }

    #[test]
    fn a_running_engine_stalls_and_fails() {
        let p = probe(EngineState::Running, &[(1, 3)]);
        let t0 = Instant::now();
        let mut watch = StallWatch::new(T);
        watch.reset(t0, buffer_counts(&p));
        assert_eq!(decide_stall(&p, &mut watch, 7, t0 + H), StallCheck::Quiet);
        assert_eq!(
            decide_stall(&p, &mut watch, 7, t0 + T),
            StallCheck::Stalled {
                run: 7,
                stall: Stall {
                    display_id: 1,
                    quiet_for: T
                },
                ended_at: t0,
            }
        );
        assert_eq!(p.snapshot().state, EngineState::Failed);
    }

    #[test]
    fn an_exclusion_hold_that_drops_every_frame_is_not_a_stall() {
        // The gate drops every frame during a hold, so frames_captured stays
        // still. Buffers still arrive, and they are what the watch reads.
        let p = probe(EngineState::Running, &[(1, 0)]);
        let t0 = Instant::now();
        let mut watch = StallWatch::new(T);
        watch.reset(t0, buffer_counts(&p));
        for k in 1..=10u32 {
            p.display_buffers[0].count.fetch_add(1, Ordering::Relaxed);
            assert_eq!(
                decide_stall(&p, &mut watch, 7, t0 + H * k),
                StallCheck::Quiet
            );
        }
        assert_eq!(p.frames_captured.load(Ordering::Relaxed), 0);
        assert_eq!(p.snapshot().state, EngineState::Running);
    }

    #[test]
    fn an_engine_that_left_running_loses_the_stall() {
        for start in [
            EngineState::Failed,
            EngineState::Stopping,
            EngineState::Idle,
        ] {
            let p = probe(start, &[(1, 3)]);
            let t0 = Instant::now();
            let mut watch = StallWatch::new(T);
            watch.reset(t0, buffer_counts(&p));
            assert!(
                matches!(decide_stall(&p, &mut watch, 7, t0 + T), StallCheck::Lost(_)),
                "{start:?}"
            );
            assert_eq!(p.snapshot().state, start, "{start:?}");
        }
    }

    #[test]
    fn one_run_reports_one_stall() {
        let p = probe(EngineState::Running, &[(1, 0), (2, 0)]);
        let t0 = Instant::now();
        let mut watch = StallWatch::new(T);
        watch.reset(t0, buffer_counts(&p));
        p.display_buffers[0].count.store(1, Ordering::Relaxed);
        assert_eq!(decide_stall(&p, &mut watch, 7, t0 + H), StallCheck::Quiet);
        let first = decide_stall(&p, &mut watch, 7, t0 + T);
        assert!(
            matches!(first, StallCheck::Stalled { stall, .. } if stall.display_id == 2),
            "{first:?}"
        );
        assert_eq!(
            decide_stall(&p, &mut watch, 7, t0 + T * 3),
            StallCheck::Quiet
        );
    }
}
