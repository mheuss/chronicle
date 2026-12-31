//! Records when each display was being captured (ADR-027).
//!
//! Updates go out on an unbounded channel, so a slow or stuck disk never holds up
//! a capture stop.

#![allow(
    clippy::disallowed_macros,
    reason = "one line per clock jump, capture stop or writer exit; a write failure run logs its first line and its recovery"
)]

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::Arc;
use std::time::{Duration, Instant};

use chronicle_storage::screen_timeline::EndReason;
use chronicle_storage::{SpanWrite, Storage};
use tokio::sync::mpsc;

/// Extensions come every 30 s. The stall check runs every 5 s, so a second of
/// slack keeps a tick that runs early from waiting for the next one.
const EXTEND_AFTER: Duration = Duration::from_secs(29);
/// Clocks that move more than this far apart between two checks count as a clock
/// change. A sleep that is handled late looks the same.
const CLOCK_STEP_MS: i64 = 2_000;
/// How long the writer waits to repeat a failed write.
const RETRY_AFTER: Duration = Duration::from_secs(5);

/// One moment on both clocks. The uptime clock stops while the Mac sleeps.
#[derive(Debug, Clone, Copy)]
pub struct Moment {
    pub wall_ms: i64,
    pub uptime: Instant,
}

impl Moment {
    pub fn at(uptime: Instant) -> Self {
        Self {
            wall_ms: chrono::Utc::now().timestamp_millis(),
            uptime,
        }
    }
}

/// The state of one span. A later update with the same key replaces it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpanUpdate {
    pub key: u64,
    pub display_id: u32,
    pub start: i64,
    pub end: i64,
    /// `None` while the display is still being captured.
    pub reason: Option<EndReason>,
}

struct Live {
    key: u64,
    display_id: u32,
    start: i64,
    /// The end sent last.
    end: i64,
    count: u64,
    /// The last check that saw the buffer count move. After a clock change, a
    /// quiet display keeps that uptime with the new wall time.
    moved: Moment,
}

impl Live {
    fn update(&self, end: i64, reason: Option<EndReason>) -> SpanUpdate {
        SpanUpdate {
            key: self.key,
            display_id: self.display_id,
            start: self.start,
            end: end.max(self.start),
            reason,
        }
    }
}

pub struct SpanRecorder {
    updates: mpsc::UnboundedSender<Vec<SpanUpdate>>,
    /// A display quiet for this long at a stop is frozen.
    frozen_after: Duration,
    live: Vec<Live>,
    /// Displays whose span an exclusion hold ended. A release reopens them.
    held: BTreeSet<u32>,
    checked: Option<Moment>,
    extended: Option<Instant>,
    next_key: u64,
}

impl SpanRecorder {
    /// `heartbeat` is the time between two stall checks.
    pub fn new(updates: mpsc::UnboundedSender<Vec<SpanUpdate>>, heartbeat: Duration) -> Self {
        Self {
            updates,
            // Two frame intervals or more, so a working display isn't normally this
            // quiet. It is under one heartbeat, so one quiet check is enough.
            frozen_after: heartbeat * 4 / 5,
            live: Vec::new(),
            held: BTreeSet::new(),
            checked: None,
            extended: None,
            next_key: 0,
        }
    }

    /// Capture started. Opens one span for each display. A real start must pass a
    /// `began` from before its first stream, because a display can send pictures
    /// while the next one is still starting. The span reaches back only as far as
    /// the uptime clock moved, so a sleep during the start isn't recorded time.
    pub fn started(
        &mut self,
        began: Moment,
        now: Moment,
        counts: impl Iterator<Item = (u32, u64)>,
    ) {
        debug_assert!(self.live.is_empty(), "spans left open by the last stop");
        self.held.clear();
        let took = now.uptime.saturating_duration_since(began.uptime);
        let start = now.wall_ms - took.as_millis() as i64;
        self.open(now, counts.map(|(d, count)| (d, count, start, now.uptime)));
        self.send(self.live.iter().map(|l| l.update(l.end, None)).collect());
    }

    /// `displays` holds each display with its buffer count, the span's start and
    /// the uptime when it last moved.
    fn open(&mut self, now: Moment, displays: impl Iterator<Item = (u32, u64, i64, Instant)>) {
        self.live = displays
            .map(|(display_id, count, start, uptime)| {
                self.next_key += 1;
                Live {
                    key: self.next_key,
                    display_id,
                    start,
                    end: now.wall_ms,
                    count,
                    moved: Moment { uptime, ..now },
                }
            })
            .collect();
        self.checked = Some(now);
        self.extended = Some(now.uptime);
    }

    /// One stall check while capture runs.
    pub fn observe(&mut self, now: Moment, counts: impl Iterator<Item = (u32, u64)>) {
        if self.live.is_empty() {
            if !self.held.is_empty() {
                // Every display is held. Keep the last check current, so a
                // clock change before this check isn't charged to the span a
                // release opens.
                self.checked = Some(now);
            }
            return;
        }
        let counts: Vec<(u32, u64)> = counts.collect();
        if self.split_if_stepped(now, counts.iter().copied()) {
            return;
        }
        self.checked = Some(now);
        self.note_counts(now, counts.into_iter());
        if self
            .extended
            .is_some_and(|t| now.uptime.saturating_duration_since(t) < EXTEND_AFTER)
        {
            return;
        }
        self.extended = Some(now.uptime);
        let mut moved = Vec::new();
        for l in &mut self.live {
            if l.moved.wall_ms > l.end {
                l.end = l.moved.wall_ms;
                moved.push(l.update(l.end, None));
            }
        }
        self.send(moved);
    }

    /// Capture is stopping. Closes every open span. A frozen display ends where
    /// it last made progress, and any other ends now. After a clock change, each
    /// display gets a second span, which is empty when no buffer came since the
    /// last check.
    pub fn stopped(
        &mut self,
        now: Moment,
        reason: EndReason,
        counts: impl Iterator<Item = (u32, u64)>,
    ) {
        self.held.clear();
        if self.live.is_empty() {
            return;
        }
        log::info!(
            "capture spans ended: displays={} reason={}",
            self.live.len(),
            reason.as_str()
        );
        // A sleep that was handled only after the wake looks like this too.
        if self.clock_stepped(now) {
            self.split_at_last_check(now, reason, counts);
        } else {
            self.note_counts(now, counts);
        }
        let frozen_after = self.frozen_after;
        let closed = self
            .live
            .drain(..)
            .map(|l| {
                let quiet = now.uptime.saturating_duration_since(l.moved.uptime);
                let end = if quiet >= frozen_after {
                    l.moved.wall_ms
                } else {
                    now.wall_ms
                };
                l.update(end, Some(reason))
            })
            .collect();
        self.send(closed);
    }

    fn clock_stepped(&self, now: Moment) -> bool {
        self.checked.is_some_and(|then| {
            let wall = now.wall_ms - then.wall_ms;
            let uptime = now.uptime.saturating_duration_since(then.uptime);
            (wall - uptime.as_millis() as i64).abs() > CLOCK_STEP_MS
        })
    }

    /// After a wall clock jump, closes every live span with `ClockChanged` and
    /// opens the next, as `observe` does. Returns whether it did.
    fn split_if_stepped(&mut self, now: Moment, counts: impl Iterator<Item = (u32, u64)>) -> bool {
        if !self.clock_stepped(now) {
            return false;
        }
        log::info!("the wall clock jumped; starting new capture spans");
        self.split_at_last_check(now, EndReason::ClockChanged, counts);
        self.send(self.live.iter().map(|l| l.update(l.end, None)).collect());
        true
    }

    /// An exclusion hold started on `display_id`: its span ends at `at`. A
    /// display with no open span is ignored, as after a failed start. A clock
    /// jump between the last check and `at` splits the spans first, so the
    /// held one ends on the new clock.
    pub fn held(&mut self, display_id: u32, at: Moment, counts: impl Iterator<Item = (u32, u64)>) {
        if !self.live.iter().any(|l| l.display_id == display_id) {
            return;
        }
        // An event older than the last check can't show a jump: its time
        // came before the check's.
        if self.checked.is_none_or(|c| at.uptime >= c.uptime) {
            self.split_if_stepped(at, counts);
        }
        let Some(i) = self.live.iter().position(|l| l.display_id == display_id) else {
            return;
        };
        let l = self.live.remove(i);
        self.held.insert(display_id);
        self.send(vec![l.update(at.wall_ms, Some(EndReason::ExcludedApp))]);
    }

    /// The hold on `display_id` ended: a new span opens there at `at`, if a
    /// hold ended its last one. `count` is the display's buffer count at
    /// `now`, when the release is handled, so the display last moved then.
    pub fn released(&mut self, display_id: u32, at: Moment, now: Moment, count: u64) {
        if !self.held.remove(&display_id) {
            return;
        }
        self.next_key += 1;
        let l = Live {
            key: self.next_key,
            display_id,
            start: at.wall_ms,
            end: at.wall_ms,
            count,
            moved: now,
        };
        self.send(vec![l.update(l.end, None)]);
        self.live.push(l);
    }

    fn note_counts(&mut self, now: Moment, counts: impl Iterator<Item = (u32, u64)>) {
        let counts: HashMap<u32, u64> = counts.collect();
        for l in &mut self.live {
            if let Some(&count) = counts.get(&l.display_id)
                && count != l.count
            {
                l.count = count;
                l.moved = now;
            }
        }
    }

    /// Closes each span at the last check that saw its display move, and opens
    /// the next one without sending it. That one reaches back to the last check
    /// on the new clock, unless its display is quiet. A picture from after the
    /// jump would otherwise lie outside both, like one that a crash left behind.
    fn split_at_last_check(
        &mut self,
        now: Moment,
        reason: EndReason,
        counts: impl Iterator<Item = (u32, u64)>,
    ) {
        let since = self.checked.map_or(Duration::ZERO, |then| {
            now.uptime.saturating_duration_since(then.uptime)
        });
        let back = now.wall_ms - since.as_millis() as i64;
        let counts: HashMap<u32, u64> = counts.collect();
        let (closed, next): (Vec<_>, Vec<_>) = self
            .live
            .iter()
            .map(|l| {
                let display_id = l.display_id;
                let count = counts.get(&display_id).copied().unwrap_or(l.count);
                let (start, moved) = if count == l.count {
                    (now.wall_ms, l.moved.uptime)
                } else {
                    (back, now.uptime)
                };
                (
                    l.update(l.moved.wall_ms.max(l.end), Some(reason)),
                    (display_id, count, start, moved),
                )
            })
            .unzip();
        self.send(closed);
        self.open(now, next.into_iter());
    }

    /// Never waits and never fails. With no writer left, spans are lost and
    /// capture goes on.
    fn send(&self, updates: Vec<SpanUpdate>) {
        if !updates.is_empty() && self.updates.send(updates).is_err() {
            log::debug!("no span writer; capture spans not stored");
        }
    }
}

/// Writes span updates in order until the recorder is dropped. A failed write
/// stays pending, and goes out with the next update or after `RETRY_AFTER`. Only
/// the first failure in a row is logged.
pub async fn write_spans(
    storage: Arc<Storage>,
    mut updates: mpsc::UnboundedReceiver<Vec<SpanUpdate>>,
) {
    let mut pending: BTreeMap<u64, SpanUpdate> = BTreeMap::new();
    let mut ids: HashMap<u64, i64> = HashMap::new();
    let mut open = true;
    let mut failing = false;
    while open {
        let next = if pending.is_empty() {
            updates.recv().await
        } else {
            match tokio::time::timeout(RETRY_AFTER, updates.recv()).await {
                Ok(next) => next,
                Err(_) => Some(Vec::new()),
            }
        };
        open = next.is_some();
        pending.extend(next.into_iter().flatten().map(|u| (u.key, u)));
        while let Ok(more) = updates.try_recv() {
            pending.extend(more.into_iter().map(|u| (u.key, u)));
        }
        if pending.is_empty() {
            continue;
        }
        let writes = pending
            .values()
            .map(|u| SpanWrite {
                id: ids.get(&u.key).copied(),
                display_id: u.display_id.to_string(),
                start: u.start,
                end: u.end,
                reason: u.reason,
            })
            .collect();
        match storage.write_capture_spans(writes).await {
            Ok(rows) => {
                if std::mem::take(&mut failing) {
                    log::info!("capture spans are stored again");
                }
                for ((key, update), id) in std::mem::take(&mut pending).into_iter().zip(rows) {
                    if update.reason.is_none() {
                        ids.insert(key, id);
                    } else {
                        ids.remove(&key);
                    }
                }
            }
            Err(e) => {
                if !std::mem::replace(&mut failing, true) {
                    log::warn!("capture spans not stored ({}); trying again", e.for_log());
                }
            }
        }
    }
    if !pending.is_empty() {
        log::warn!("the last {} capture spans were never stored", pending.len());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chronicle_storage::StorageConfig;

    const WALL: i64 = 1_700_000_000_000;
    const HEARTBEAT: Duration = Duration::from_secs(5);

    /// A recorder with a clock the test moves.
    struct Rig {
        recorder: SpanRecorder,
        sent: mpsc::UnboundedReceiver<Vec<SpanUpdate>>,
        now: Moment,
        counts: Vec<(u32, u64)>,
    }

    impl Rig {
        fn started(displays: &[u32]) -> Self {
            let (tx, sent) = mpsc::unbounded_channel();
            let mut rig = Self {
                recorder: SpanRecorder::new(tx, HEARTBEAT),
                sent,
                now: Moment {
                    wall_ms: WALL,
                    uptime: Instant::now(),
                },
                counts: displays.iter().map(|&d| (d, 0)).collect(),
            };
            rig.recorder
                .started(rig.now, rig.now, rig.counts.clone().into_iter());
            rig
        }

        fn pass(&mut self, seconds: u64) {
            self.now.wall_ms += seconds as i64 * 1_000;
            self.now.uptime += Duration::from_secs(seconds);
        }

        /// One stall check 5 s on. The displays in `moving` got a buffer.
        fn tick(&mut self, moving: &[u32]) {
            self.pass(5);
            for (display, count) in &mut self.counts {
                *count += u64::from(moving.contains(display));
            }
            self.recorder
                .observe(self.now, self.counts.clone().into_iter());
        }

        fn stop(&mut self, reason: EndReason) {
            self.recorder
                .stopped(self.now, reason, self.counts.clone().into_iter());
        }

        fn hold(&mut self, display: u32) {
            self.recorder
                .held(display, self.now, self.counts.clone().into_iter());
        }

        fn release(&mut self, display: u32) {
            let count = self.counts.iter().find(|(d, _)| *d == display).unwrap().1;
            self.recorder.released(display, self.now, self.now, count);
        }

        /// Everything sent so far, as (key, display, start, end, reason). Times
        /// are seconds after `WALL`.
        fn take(&mut self) -> Vec<(u64, u32, i64, i64, Option<EndReason>)> {
            let mut out = Vec::new();
            while let Ok(batch) = self.sent.try_recv() {
                out.extend(batch.into_iter().map(|u| {
                    let s = |t: i64| (t - WALL) / 1_000;
                    (u.key, u.display_id, s(u.start), s(u.end), u.reason)
                }));
            }
            out
        }
    }

    #[test]
    fn a_start_opens_one_span_for_each_display() {
        let mut rig = Rig::started(&[1, 2]);
        assert_eq!(rig.take(), [(1, 1, 0, 0, None), (2, 2, 0, 0, None)]);
    }

    #[test]
    fn pin_start_opens_every_display_in_start_order() {
        let mut rig = Rig::started(&[3, 1]);
        assert_eq!(rig.take(), [(1, 3, 0, 0, None), (2, 1, 0, 0, None)]);
    }

    #[test]
    fn pin_stop_closes_every_display_with_the_reason() {
        let mut rig = Rig::started(&[3, 1]);
        rig.tick(&[3, 1]);
        rig.pass(3);
        rig.take();
        rig.stop(EndReason::Quit);
        let quit = Some(EndReason::Quit);
        assert_eq!(rig.take(), [(1, 3, 0, 8, quit), (2, 1, 0, 8, quit)]);
    }

    #[test]
    fn pin_clock_change_splits_every_display_at_the_last_check() {
        let mut rig = Rig::started(&[3, 1]);
        for _ in 0..7 {
            rig.tick(&[3, 1]);
        }
        rig.take();
        rig.now.wall_ms += 3_600_000;
        rig.tick(&[3, 1]);
        let at = 40 + 3_600;
        let changed = Some(EndReason::ClockChanged);
        assert_eq!(
            rig.take(),
            [
                (1, 3, 0, 35, changed),
                (2, 1, 0, 35, changed),
                (3, 3, at - 5, at, None),
                (4, 1, at - 5, at, None),
            ]
        );
    }

    #[test]
    fn pin_quiet_display_ends_where_it_last_moved() {
        let mut rig = Rig::started(&[3, 1]);
        rig.tick(&[3, 1]);
        rig.tick(&[3]);
        rig.pass(3);
        rig.take();
        rig.stop(EndReason::Paused);
        let paused = Some(EndReason::Paused);
        assert_eq!(rig.take(), [(1, 3, 0, 13, paused), (2, 1, 0, 5, paused)]);
    }

    const EXCLUDED: Option<EndReason> = Some(EndReason::ExcludedApp);

    #[test]
    fn a_hold_ends_one_display_span_with_excluded_app() {
        let mut rig = Rig::started(&[1, 2]);
        rig.tick(&[1, 2]);
        rig.pass(1);
        rig.take();
        rig.hold(1);
        assert_eq!(rig.take(), [(1, 1, 0, 6, EXCLUDED)]);
    }

    #[test]
    fn a_hold_handled_late_ends_at_its_own_time_with_no_clock_split() {
        let (tx, mut sent) = mpsc::unbounded_channel();
        let mut r = SpanRecorder::new(tx, HEARTBEAT);
        let t0 = Instant::now();
        let began = Moment {
            wall_ms: WALL,
            uptime: t0,
        };
        let at = Moment {
            wall_ms: WALL + 1_000,
            uptime: t0 + Duration::from_secs(1),
        };
        let now = Moment {
            wall_ms: WALL + 4_000,
            uptime: t0 + Duration::from_secs(4),
        };
        r.started(began, now, [(1, 0)].into_iter());
        r.held(1, at, [(1, 0)].into_iter());
        let mut last = None;
        while let Ok(batch) = sent.try_recv() {
            for u in batch {
                assert_ne!(u.reason, Some(EndReason::ClockChanged));
                last = Some(u);
            }
        }
        let last = last.unwrap();
        assert_eq!(
            (last.key, last.end, last.reason),
            (1, WALL + 1_000, Some(EndReason::ExcludedApp))
        );
    }

    #[test]
    fn a_hold_after_a_clock_jump_splits_the_span_first() {
        let mut rig = Rig::started(&[1]);
        rig.tick(&[1]);
        rig.take();
        rig.now.wall_ms += 3_600_000;
        rig.pass(1);
        rig.hold(1);
        let sent = rig.take();
        assert_eq!(sent[0], (1, 1, 0, 5, Some(EndReason::ClockChanged)));
        assert_eq!(sent.last().unwrap().4, EXCLUDED);
        assert!(
            sent.last().unwrap().3 >= 3_600,
            "the hold ends on the new clock"
        );
    }

    #[test]
    fn a_release_opens_a_new_span_for_that_display() {
        let mut rig = Rig::started(&[1, 2]);
        rig.tick(&[1, 2]);
        rig.hold(1);
        rig.pass(2);
        rig.take();
        rig.release(1);
        assert_eq!(rig.take(), [(3, 1, 7, 7, None)]);
    }

    #[test]
    fn a_short_hold_is_recorded() {
        let mut rig = Rig::started(&[1]);
        rig.tick(&[1]);
        rig.take();
        rig.hold(1);
        rig.release(1);
        assert_eq!(rig.take(), [(1, 1, 0, 5, EXCLUDED), (2, 1, 5, 5, None)]);
    }

    #[test]
    fn displays_released_at_different_times_each_reopen() {
        let mut rig = Rig::started(&[1, 2]);
        rig.tick(&[1, 2]);
        rig.hold(1);
        rig.hold(2);
        rig.pass(2);
        rig.take();
        rig.release(2);
        rig.pass(2);
        rig.release(1);
        assert_eq!(rig.take(), [(3, 2, 7, 7, None), (4, 1, 9, 9, None)]);
    }

    #[test]
    fn a_stop_during_a_hold_closes_only_live_spans() {
        let mut rig = Rig::started(&[1, 2]);
        rig.tick(&[1, 2]);
        rig.hold(1);
        rig.pass(2);
        rig.take();
        rig.stop(EndReason::Paused);
        assert_eq!(rig.take(), [(2, 2, 0, 7, Some(EndReason::Paused))]);
    }

    #[test]
    fn counts_match_by_display_after_a_hold() {
        let mut rig = Rig::started(&[1, 2]);
        rig.tick(&[1, 2]);
        rig.hold(1);
        rig.release(1);
        rig.tick(&[1]);
        rig.tick(&[1]);
        rig.pass(1);
        rig.take();
        rig.stop(EndReason::Paused);
        let paused = Some(EndReason::Paused);
        assert_eq!(rig.take(), [(2, 2, 0, 5, paused), (3, 1, 5, 16, paused)]);
    }

    #[test]
    fn a_release_after_a_stop_opens_no_span() {
        let mut rig = Rig::started(&[1, 2]);
        rig.tick(&[1, 2]);
        rig.hold(1);
        rig.hold(2);
        rig.stop(EndReason::Quit);
        rig.take();
        rig.release(1);
        rig.release(2);
        assert_eq!(rig.take(), []);
    }

    #[test]
    fn a_clock_change_while_every_display_is_held_reaches_no_reopened_span() {
        let mut rig = Rig::started(&[1, 2]);
        rig.tick(&[1, 2]);
        rig.hold(1);
        rig.hold(2);
        rig.tick(&[]);
        rig.now.wall_ms += 3_600_000;
        rig.tick(&[]);
        rig.take();
        rig.release(1);
        rig.tick(&[1]);
        assert_eq!(rig.take(), [(3, 1, 3_615, 3_615, None)]);
    }

    #[test]
    fn a_hold_on_a_display_with_no_span_is_ignored_and_its_release_opens_nothing() {
        let mut rig = Rig::started(&[1]);
        rig.take();
        rig.hold(2);
        rig.counts.push((2, 0));
        rig.release(2);
        assert_eq!(rig.take(), []);
    }

    #[test]
    fn a_picture_at_the_release_keeps_a_short_hold_a_break() {
        use chronicle_storage::screen_timeline::{BreakReason, merge_spans};
        use chronicle_storage::screen_timeline::{Picture, Rules, Span, breaks, coverage};
        let mut rig = Rig::started(&[1]);
        rig.tick(&[1]);
        rig.hold(1);
        rig.pass(2);
        rig.release(1);
        let mut spans = std::collections::BTreeMap::new();
        while let Ok(batch) = rig.sent.try_recv() {
            for u in batch {
                let (start, end, reason) = (u.start, u.end, u.reason);
                spans.insert(u.key, Span { start, end, reason });
            }
        }
        let spans: Vec<Span> = spans.into_values().collect();
        // The release carries the first accepted picture's own stamp.
        let picture = Picture {
            id: 1,
            at: rig.now.wall_ms,
        };
        let rules = Rules {
            spans_since: 0,
            capture_interval_ms: 2_000,
        };
        let own = coverage(&merge_spans(&spans), &[picture], rules, 0);
        let found = breaks(&own, &merge_spans(&spans), &[], &[], WALL, rig.now.wall_ms);
        assert_eq!(found.len(), 1, "{own:?}");
        assert_eq!(
            (found[0].start, found[0].end),
            (Some(WALL + 5_000), Some(WALL + 7_000))
        );
        let reason = Some(BreakReason::Ended(EndReason::ExcludedApp));
        assert!(found[0].parts.iter().all(|p| p.reason == reason));
    }

    #[test]
    fn spans_grow_every_thirty_seconds_in_one_send() {
        let mut rig = Rig::started(&[1, 2]);
        rig.take();
        for _ in 0..5 {
            rig.tick(&[1, 2]);
        }
        assert_eq!(rig.take(), [], "nothing before 30 s");
        rig.tick(&[1, 2]);
        let batch = rig.sent.try_recv().expect("one send at 30 s");
        assert_eq!(batch.len(), 2, "both displays share it");
        assert!(batch.iter().all(|u| u.end == WALL + 30_000));
        assert!(rig.sent.try_recv().is_err());
        for _ in 0..6 {
            rig.tick(&[1, 2]);
        }
        assert_eq!(rig.take(), [(1, 1, 0, 60, None), (2, 2, 0, 60, None)]);
    }

    #[test]
    fn a_quiet_display_grows_only_to_where_it_last_moved() {
        let mut rig = Rig::started(&[1, 2]);
        rig.take();
        for i in 0..6 {
            rig.tick(if i < 5 { &[1, 2] } else { &[1] });
        }
        assert_eq!(rig.take(), [(1, 1, 0, 30, None), (2, 2, 0, 25, None)]);
        for _ in 0..6 {
            rig.tick(&[1]);
        }
        assert_eq!(rig.take(), [(1, 1, 0, 60, None)], "nothing new to write");
    }

    #[test]
    fn a_stop_ends_each_span_now_with_the_reason() {
        let mut rig = Rig::started(&[1, 2]);
        rig.tick(&[1, 2]);
        rig.pass(3);
        rig.take();
        rig.stop(EndReason::Paused);
        let paused = Some(EndReason::Paused);
        assert_eq!(rig.take(), [(1, 1, 0, 8, paused), (2, 2, 0, 8, paused)]);
        rig.stop(EndReason::Quit);
        assert_eq!(rig.take(), [], "the first reason stays");
    }

    #[test]
    fn a_picture_from_a_slow_start_leaves_the_break_before_it() {
        use chronicle_storage::screen_timeline::{BreakReason, merge_spans};
        use chronicle_storage::screen_timeline::{Picture, Rules, Span, breaks, coverage};
        let mut rig = Rig::started(&[1]);
        rig.tick(&[1]);
        rig.stop(EndReason::Paused);
        rig.pass(20);
        let began = rig.now;
        rig.pass(3);
        rig.recorder
            .started(began, rig.now, rig.counts.clone().into_iter());
        let mut spans = std::collections::BTreeMap::new();
        while let Ok(batch) = rig.sent.try_recv() {
            for u in batch {
                let (start, end, reason) = (u.start, u.end, u.reason);
                spans.insert(u.key, Span { start, end, reason });
            }
        }
        let spans: Vec<Span> = spans.into_values().collect();
        // Stamped a second before the start was over.
        let picture = Picture {
            id: 1,
            at: rig.now.wall_ms - 1_000,
        };
        let rules = Rules {
            spans_since: 0,
            capture_interval_ms: 2_000,
        };
        let own = coverage(&merge_spans(&spans), &[picture], rules, 0);
        let found = breaks(&own, &merge_spans(&spans), &[], &[], WALL, rig.now.wall_ms);
        assert_eq!(found.len(), 1, "{own:?}");
        assert_eq!(
            (found[0].start, found[0].end),
            (Some(WALL + 5_000), Some(began.wall_ms))
        );
        let reason = Some(BreakReason::Ended(EndReason::Paused));
        assert!(found[0].parts.iter().all(|p| p.reason == reason));
    }

    #[test]
    fn a_sleep_or_clock_change_during_a_start_is_not_recorded_time() {
        for jump in [28_800, -3_600] {
            let mut rig = Rig::started(&[1]);
            rig.stop(EndReason::Paused);
            rig.take();
            let began = rig.now;
            rig.pass(3);
            rig.now.wall_ms += jump * 1_000;
            rig.recorder
                .started(began, rig.now, rig.counts.clone().into_iter());
            assert_eq!(rig.take(), [(2, 1, jump, jump + 3, None)], "jump {jump}");
        }
    }

    #[test]
    fn a_frozen_display_ends_where_it_last_moved() {
        let mut rig = Rig::started(&[1, 2]);
        rig.tick(&[1, 2]);
        rig.tick(&[1]);
        rig.tick(&[1]);
        rig.take();
        rig.stop(EndReason::Fault);
        let fault = Some(EndReason::Fault);
        assert_eq!(rig.take(), [(1, 1, 0, 15, fault), (2, 2, 0, 5, fault)]);
    }

    #[test]
    fn displays_that_freeze_one_check_apart_each_end_where_they_last_moved() {
        let mut rig = Rig::started(&[1, 2]);
        rig.tick(&[1, 2]);
        rig.tick(&[2]);
        rig.tick(&[]);
        rig.take();
        rig.stop(EndReason::Fault);
        let fault = Some(EndReason::Fault);
        assert_eq!(rig.take(), [(1, 1, 0, 5, fault), (2, 2, 0, 10, fault)]);
    }

    #[test]
    fn a_stop_soon_after_a_clock_change_adds_no_time_to_a_frozen_display() {
        let mut rig = Rig::started(&[1, 2]);
        rig.tick(&[1, 2]);
        rig.now.wall_ms += 3_600_000;
        rig.tick(&[1]);
        rig.pass(3);
        rig.take();
        rig.stop(EndReason::Paused);
        let paused = Some(EndReason::Paused);
        assert_eq!(
            rig.take(),
            [(3, 1, 3_605, 3_613, paused), (4, 2, 3_610, 3_610, paused)]
        );
    }

    #[test]
    fn a_small_step_back_before_a_big_jump_keeps_the_end_already_stored() {
        let mut rig = Rig::started(&[1]);
        for _ in 0..6 {
            rig.tick(&[1]);
        }
        rig.now.wall_ms -= 2_000;
        rig.pass(1);
        rig.counts[0].1 += 1;
        rig.recorder
            .observe(rig.now, rig.counts.clone().into_iter());
        rig.take();
        rig.now.wall_ms += 3_600_000;
        rig.tick(&[1]);
        assert_eq!(rig.take()[0], (1, 1, 0, 30, Some(EndReason::ClockChanged)));
    }

    #[test]
    fn a_display_frozen_across_a_clock_change_gets_no_time_after_it() {
        let mut rig = Rig::started(&[1, 2]);
        rig.tick(&[1, 2]);
        rig.now.wall_ms += 3_600_000;
        rig.tick(&[1]);
        rig.tick(&[1]);
        rig.take();
        rig.stop(EndReason::Fault);
        let fault = Some(EndReason::Fault);
        assert_eq!(
            rig.take(),
            [(3, 1, 3_605, 3_615, fault), (4, 2, 3_610, 3_610, fault)]
        );
    }

    #[test]
    fn a_buffer_since_the_last_check_counts_at_the_stop() {
        let mut rig = Rig::started(&[1]);
        rig.pass(12);
        rig.counts[0].1 += 1;
        rig.take();
        rig.stop(EndReason::Paused);
        assert_eq!(rig.take(), [(1, 1, 0, 12, Some(EndReason::Paused))]);
    }

    #[test]
    fn a_clock_change_splits_the_span_at_the_last_check() {
        for step in [3_600, -3_600, 3, -3] {
            let mut rig = Rig::started(&[1]);
            for _ in 0..7 {
                rig.tick(&[1]);
            }
            rig.take();
            rig.now.wall_ms += step * 1_000;
            rig.tick(&[1]);
            let at = 40 + step;
            assert_eq!(
                rig.take(),
                [
                    (1, 1, 0, 35, Some(EndReason::ClockChanged)),
                    (2, 1, at - 5, at, None),
                ],
                "step {step}"
            );
            for _ in 0..6 {
                rig.tick(&[1]);
            }
            assert_eq!(rig.take(), [(2, 1, at - 5, at + 30, None)], "step {step}");
        }
    }

    #[test]
    fn a_two_second_drift_is_not_a_clock_change() {
        for drift in [2_000, -2_000] {
            let mut rig = Rig::started(&[1]);
            rig.take();
            rig.now.wall_ms += drift;
            rig.tick(&[1]);
            assert_eq!(rig.take(), [], "drift {drift}");
        }
    }

    #[test]
    fn small_corrections_do_not_add_up_to_a_clock_change() {
        let mut rig = Rig::started(&[1]);
        rig.take();
        for _ in 0..5 {
            rig.now.wall_ms += 1_000;
            rig.tick(&[1]);
        }
        assert_eq!(rig.take(), []);
    }

    #[test]
    fn a_span_never_ends_before_it_starts() {
        let mut rig = Rig::started(&[1]);
        rig.take();
        rig.now.wall_ms -= 1_000;
        rig.stop(EndReason::Paused);
        assert_eq!(rig.take(), [(1, 1, 0, 0, Some(EndReason::Paused))]);
    }

    #[test]
    fn a_stop_after_a_clock_change_keeps_its_reason() {
        for step in [3_600, -3_600] {
            let mut rig = Rig::started(&[1]);
            for _ in 0..7 {
                rig.tick(&[1]);
            }
            rig.take();
            rig.now.wall_ms += step * 1_000;
            rig.stop(EndReason::Asleep);
            assert_eq!(
                rig.take(),
                [
                    (1, 1, 0, 35, Some(EndReason::Asleep)),
                    (2, 1, 35 + step, 35 + step, Some(EndReason::Asleep)),
                ],
                "step {step}"
            );
        }
    }

    /// One display with a picture every 2 s. The clock jumps at `jump_at`.
    /// Capture stops 60 s after that, or at the next check when `sleep` is true.
    /// Returns the breaks before the stop.
    fn breaks_after_a_jump(jump_at: u64, step: i64, sleep: bool) -> Vec<(i64, i64, EndReason)> {
        use chronicle_storage::screen_timeline::{BreakReason, merge_spans};
        use chronicle_storage::screen_timeline::{Picture, Rules, Span, breaks, coverage};
        let mut rig = Rig::started(&[1]);
        let mut pictures = Vec::new();
        for second in 1..=jump_at + 60 {
            if second == jump_at {
                rig.now.wall_ms += step * 1_000;
            }
            rig.pass(1);
            if second % 2 == 0 {
                rig.counts[0].1 += 1;
                pictures.push(Picture {
                    id: second as i64,
                    at: rig.now.wall_ms,
                });
            }
            if second % 5 == 0 {
                if sleep && second >= jump_at {
                    break;
                }
                rig.recorder
                    .observe(rig.now, rig.counts.clone().into_iter());
            }
        }
        let end = rig.now.wall_ms;
        rig.stop(if sleep {
            EndReason::Asleep
        } else {
            EndReason::Paused
        });
        let mut spans = std::collections::BTreeMap::new();
        while let Ok(batch) = rig.sent.try_recv() {
            for u in batch {
                let (start, end, reason) = (u.start, u.end, u.reason);
                spans.insert(u.key, Span { start, end, reason });
            }
        }
        let spans = merge_spans(&spans.into_values().collect::<Vec<_>>());
        let rules = Rules {
            spans_since: 0,
            capture_interval_ms: 2_000,
        };
        let own = coverage(&spans, &pictures, rules, 0);
        breaks(&own, &spans, &[], &[], WALL, end)
            .into_iter()
            .map(|b| {
                assert_eq!(b.parts.len(), 1, "{b:?}");
                let Some(BreakReason::Ended(reason)) = b.parts[0].reason else {
                    panic!("no stored reason: {b:?}");
                };
                let s = |t: Option<i64>| (t.unwrap() - WALL) / 1_000;
                (s(b.start), s(b.end), reason)
            })
            .collect()
    }

    #[test]
    fn time_skipped_by_a_jump_or_a_short_sleep_is_a_break() {
        for sleep in [false, true] {
            let reason = if sleep {
                EndReason::Asleep
            } else {
                EndReason::ClockChanged
            };
            // Every phase between two extensions.
            for jump_at in 6..=36 {
                for step in [3, 8, 40, 90, 3_600] {
                    let found = breaks_after_a_jump(jump_at, step, sleep);
                    let case = format!("jump at {jump_at}, {step} s, sleep {sleep}: {found:?}");
                    // The time between two checks can count on both clocks, and
                    // the last picture stands for 2 s more.
                    let unsure = 7;
                    if found.is_empty() {
                        assert!(step <= unsure, "{case}");
                        continue;
                    }
                    assert_eq!(found.len(), 1, "{case}");
                    let (start, end, why) = found[0];
                    assert_eq!(why, reason, "{case}");
                    let missing = step - (end - start);
                    assert!((0..=unsure).contains(&missing), "{case}");
                }
            }
        }
    }

    /// The recorded time that the spans sent so far and `pictures` give, in
    /// seconds after `WALL`. The breaks are the time between the stretches.
    fn recorded(rig: &mut Rig, pictures: &[i64]) -> Vec<(i64, i64, Option<EndReason>)> {
        use chronicle_storage::screen_timeline::{Picture, Rules, Span, coverage, merge_spans};
        let mut spans = std::collections::BTreeMap::new();
        for (key, _, start, end, reason) in rig.take() {
            let (start, end) = (start * 1_000, end * 1_000);
            spans.insert(key, Span { start, end, reason });
        }
        let pictures: Vec<Picture> = (1..)
            .zip(pictures)
            .map(|(id, &at)| Picture { id, at: at * 1_000 })
            .collect();
        let rules = Rules {
            spans_since: -1,
            capture_interval_ms: 2_000,
        };
        let spans = merge_spans(&spans.into_values().collect::<Vec<_>>());
        coverage(&spans, &pictures, rules, 0)
            .into_iter()
            .map(|s| (s.start / 1_000, s.end / 1_000, s.reason))
            .collect()
    }

    #[test]
    fn a_picture_during_the_teardown_after_a_short_sleep_leaves_the_break() {
        let asleep = Some(EndReason::Asleep);
        for sleep in [8, 40, 55, 90] {
            let mut rig = Rig::started(&[1]);
            for _ in 0..4 {
                rig.tick(&[1]);
            }
            rig.pass(1);
            rig.now.wall_ms += sleep * 1_000;
            rig.stop(EndReason::Asleep);
            let stop = 21 + sleep;
            assert_eq!(
                recorded(&mut rig, &[stop + 1]),
                [(0, 20, asleep), (stop, stop + 3, asleep)],
                "{sleep} s asleep"
            );
        }
    }

    #[test]
    fn two_jumps_between_two_checks_leave_both_breaks() {
        let mut rig = Rig::started(&[1]);
        rig.tick(&[1]);
        rig.tick(&[1]);
        rig.now.wall_ms += 80_000;
        rig.tick(&[1]);
        rig.stop(EndReason::Paused);
        // The clock stood at 52 s between the two jumps of 40 s.
        assert_eq!(
            recorded(&mut rig, &[52]),
            [
                (0, 10, Some(EndReason::ClockChanged)),
                (52, 54, Some(EndReason::ClockChanged)),
                (90, 95, Some(EndReason::Paused)),
            ]
        );
    }

    #[test]
    fn a_frozen_display_ends_where_it_last_moved_when_the_clock_changes() {
        for stop in [false, true] {
            let mut rig = Rig::started(&[1, 2]);
            rig.tick(&[1, 2]);
            rig.tick(&[1]);
            rig.take();
            rig.now.wall_ms += 3_600_000;
            let reason = if stop {
                rig.pass(5);
                rig.stop(EndReason::Asleep);
                EndReason::Asleep
            } else {
                rig.tick(&[]);
                EndReason::ClockChanged
            };
            let sent = rig.take();
            assert_eq!(
                sent[..2],
                [(1, 1, 0, 10, Some(reason)), (2, 2, 0, 5, Some(reason))],
                "stop {stop}"
            );
        }
    }

    #[test]
    fn after_a_step_back_the_merged_time_takes_the_reason_that_ends_last() {
        use chronicle_storage::screen_timeline::{Span, Stretch, merge_spans};
        // The clock goes back 20 s at 35 s. A stop before 35 s comes round again
        // leaves the clock change as the last reason.
        for (checks, end, reason) in [
            (1, 35, EndReason::ClockChanged),
            (4, 35, EndReason::Paused),
            (6, 45, EndReason::Paused),
        ] {
            let mut rig = Rig::started(&[1]);
            for _ in 0..7 {
                rig.tick(&[1]);
            }
            rig.now.wall_ms -= 20_000;
            for _ in 0..checks {
                rig.tick(&[1]);
            }
            rig.stop(EndReason::Paused);
            let mut spans = std::collections::BTreeMap::new();
            for (key, _, start, end, reason) in rig.take() {
                spans.insert(key, Span { start, end, reason });
            }
            let spans: Vec<Span> = spans.into_values().collect();
            assert!(spans[1].start < spans[0].end, "they overlap: {spans:?}");
            assert_eq!(
                merge_spans(&spans),
                [Stretch {
                    start: 0,
                    end,
                    reason: Some(reason)
                }],
                "{checks} checks after the step"
            );
        }
    }

    #[test]
    fn a_stop_after_a_clock_change_keeps_the_time_since_the_last_check() {
        let mut rig = Rig::started(&[1, 2]);
        rig.tick(&[1, 2]);
        rig.take();
        rig.now.wall_ms += 3_600_000;
        rig.pass(3);
        rig.counts[0].1 += 1;
        rig.stop(EndReason::Asleep);
        let asleep = Some(EndReason::Asleep);
        assert_eq!(
            rig.take(),
            [
                (1, 1, 0, 5, asleep),
                (2, 2, 0, 5, asleep),
                (3, 1, 3_605, 3_608, asleep),
                (4, 2, 3_608, 3_608, asleep),
            ]
        );
    }

    #[test]
    fn with_no_writer_nothing_fails() {
        let mut rig = Rig::started(&[1]);
        rig.sent.close();
        rig.tick(&[1]);
        rig.stop(EndReason::Quit);
    }

    async fn open_storage(dir: &std::path::Path) -> Arc<Storage> {
        let config = StorageConfig {
            base_dir: dir.to_path_buf(),
            pool_size: 2,
        };
        Arc::new(Storage::open(config).await.unwrap())
    }

    fn update(key: u64, end: i64, reason: Option<EndReason>) -> SpanUpdate {
        SpanUpdate {
            key,
            display_id: 7,
            start: WALL,
            end,
            reason,
        }
    }

    fn stored(dir: &std::path::Path) -> Vec<(String, i64, Option<String>)> {
        let db = rusqlite::Connection::open(dir.join("chronicle.db")).unwrap();
        let mut stmt = db
            .prepare("SELECT display_id, end_timestamp, end_reason FROM capture_spans ORDER BY id")
            .unwrap();
        stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap()
    }

    #[tokio::test]
    async fn the_writer_keeps_one_row_for_each_span() {
        let dir = tempfile::tempdir().unwrap();
        let storage = open_storage(dir.path()).await;
        let (tx, rx) = mpsc::unbounded_channel();
        let writer = tokio::spawn(write_spans(storage, rx));
        tx.send(vec![update(1, WALL, None)]).unwrap();
        tokio::time::timeout(Duration::from_secs(10), async {
            while stored(dir.path()).is_empty() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("the first write");
        tx.send(vec![update(1, WALL + 30_000, None)]).unwrap();
        tx.send(vec![update(1, WALL + 31_000, Some(EndReason::Locked))])
            .unwrap();
        tx.send(vec![update(2, WALL + 40_000, None)]).unwrap();
        drop(tx);
        writer.await.unwrap();
        assert_eq!(
            stored(dir.path()),
            [
                ("7".into(), WALL + 31_000, Some("locked".into())),
                ("7".into(), WALL + 40_000, None),
            ]
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_failed_write_goes_out_again() {
        let dir = tempfile::tempdir().unwrap();
        let storage = open_storage(dir.path()).await;
        let db = rusqlite::Connection::open(dir.path().join("chronicle.db")).unwrap();
        db.execute_batch(
            "CREATE TRIGGER fail BEFORE INSERT ON capture_spans
             BEGIN SELECT RAISE(ABORT, 'forced'); END;",
        )
        .unwrap();
        let (tx, rx) = mpsc::unbounded_channel();
        tx.send(vec![update(1, WALL + 1, None)]).unwrap();
        let writer = tokio::spawn(write_spans(storage, rx));
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(stored(dir.path()).is_empty());
        db.execute_batch("DROP TRIGGER fail").unwrap();
        tx.send(vec![update(2, WALL + 2, Some(EndReason::Quit))])
            .unwrap();
        drop(tx);
        writer.await.unwrap();
        assert_eq!(stored(dir.path()).len(), 2);
    }

    #[tokio::test(start_paused = true)]
    async fn a_failed_write_is_repeated_with_no_new_update() {
        let dir = tempfile::tempdir().unwrap();
        let storage = open_storage(dir.path()).await;
        let db = rusqlite::Connection::open(dir.path().join("chronicle.db")).unwrap();
        db.execute_batch(
            "CREATE TRIGGER fail BEFORE INSERT ON capture_spans
             BEGIN SELECT RAISE(ABORT, 'forced'); END;",
        )
        .unwrap();
        let (tx, rx) = mpsc::unbounded_channel();
        let writer = tokio::spawn(write_spans(storage, rx));
        tx.send(vec![update(1, WALL + 1, None)]).unwrap();
        tokio::time::sleep(Duration::from_secs(1)).await;
        db.execute_batch("DROP TRIGGER fail").unwrap();
        assert!(stored(dir.path()).is_empty());
        tokio::time::sleep(RETRY_AFTER * 2).await;
        assert_eq!(stored(dir.path()), [("7".into(), WALL + 1, None)]);
        drop(tx);
        writer.await.unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn a_failed_write_is_tried_once_more_at_the_end() {
        let dir = tempfile::tempdir().unwrap();
        let storage = open_storage(dir.path()).await;
        let db = rusqlite::Connection::open(dir.path().join("chronicle.db")).unwrap();
        db.execute_batch(
            "CREATE TRIGGER fail BEFORE INSERT ON capture_spans
             BEGIN SELECT RAISE(ABORT, 'forced'); END;",
        )
        .unwrap();
        let (tx, rx) = mpsc::unbounded_channel();
        let writer = tokio::spawn(write_spans(storage, rx));
        tx.send(vec![update(1, WALL + 1, Some(EndReason::Quit))])
            .unwrap();
        tokio::time::sleep(Duration::from_millis(200)).await;
        db.execute_batch("DROP TRIGGER fail").unwrap();
        assert!(stored(dir.path()).is_empty());
        drop(tx);
        writer.await.unwrap();
        assert_eq!(stored(dir.path()).len(), 1);
    }
}
