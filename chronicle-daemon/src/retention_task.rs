//! The scheduled retention cleanup task and the hourly clock checkpoint refresh.
//!
//! One deadline governs the loop: sleep until it, run, recompute. There is no
//! `tokio::time::interval` and no separate due check, and adding either back
//! would reintroduce a scheduling bug — three earlier designs did exactly that.
//! See CHR-31 before changing the shape here.
//!
//! The wait is computed from the wall clock but slept on tokio's timer, which
//! is monotonic. On macOS that timer is `CLOCK_UPTIME_RAW`, which does not
//! advance while the machine is asleep, so a laptop that suspends for hours
//! runs its next cleanup that much later than the wall clock says it is due.
//! Accepted: retention is counted in days, a few hours of lateness is noise,
//! and every restart re-derives the deadline from the wall clock and resets
//! the drift.

#![allow(
    clippy::disallowed_macros,
    reason = "a few lines per cleanup run, scheduler start or checkpoint refresh"
)]

use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use chronicle_ipc::CancellationToken;
use chronicle_storage::assistants::AssistPruneStats;
use chronicle_storage::{
    CleanupOutcome, CleanupStats, ClockReading, StopSignal, Storage, StorageError,
};

use crate::assist::registry::Registry;

/// How long after startup the first run may fire.
///
/// Short enough that an ordinary session reaches it. A session shorter than
/// this never cleans — an accepted residual gap. The original 15 minutes was
/// guarding against CHR-54's 249-second startup stall, which is fixed.
pub(crate) const CLEANUP_START_DELAY: Duration = Duration::from_secs(3 * 60);

/// Time from one run finishing to the next starting.
pub(crate) const CLEANUP_PERIOD: Duration = Duration::from_secs(6 * 60 * 60);

/// Time between refreshes of the clock checkpoint (ADR-032), in running time.
/// While refreshes are accepted, a reboot gap reads at most this much running
/// time, plus any sleep in it, longer than it was.
pub(crate) const CHECKPOINT_PERIOD: Duration = Duration::from_secs(60 * 60);

/// The clamp in `run_cleanup_loop` is a no-op in normal operation only while the
/// start delay fits inside one period. Raise `CLEANUP_START_DELAY` past
/// `CLEANUP_PERIOD` and the clamp would truncate the first wait, firing the
/// first run one period after start instead of waiting out the full delay —
/// earlier than configured, and only incidentally caught by tests that hardcode
/// the current offsets.
const _: () = assert!(CLEANUP_START_DELAY.as_millis() <= CLEANUP_PERIOD.as_millis());

/// Config key holding the last completed run's wall-clock time, in ms.
pub(crate) const LAST_CLEANUP_KEY: &str = "last_cleanup_ms";

/// When the first run of this process is due, in wall-clock ms.
///
/// `last_raw` is the stored `last_cleanup_ms` value, exactly as read. The four
/// reading rules:
///
/// * absent — never run, due now
/// * unparseable — treated as absent, so corrupt state cannot wedge retention
///   off permanently
/// * in the future (the clock moved backwards) — due now, not waited out
/// * otherwise — due one period after the stored time
///
/// The start delay floors all four.
pub(crate) fn initial_deadline_ms(
    now_ms: i64,
    last_raw: Option<String>,
    start_delay_ms: i64,
    period_ms: i64,
) -> i64 {
    let start_delay_end = now_ms.saturating_add(start_delay_ms);
    let due = match last_raw
        .as_deref()
        .and_then(|s| s.trim().parse::<i64>().ok())
    {
        None => now_ms,
        Some(last) if last > now_ms => now_ms,
        Some(last) => last.saturating_add(period_ms),
    };
    std::cmp::max(start_delay_end, due)
}

/// The scheduler's dependencies, behind one seam.
///
/// Production uses [`StorageCleanupOps`]. Tests supply a fake with a
/// controllable run duration, a panicking variant, and a clock that tracks
/// tokio's paused timer.
#[async_trait]
pub(crate) trait CleanupOps: Send + Sync {
    /// Wall-clock now, in ms. Injected so paused-time tests move it with the
    /// timer.
    fn now_ms(&self) -> i64;
    /// The clocks, read now.
    fn clock_reading(&self) -> ClockReading;
    /// Run one cleanup pass, trusting the present that `reading` allows.
    async fn run_cleanup(&self, reading: ClockReading) -> Result<CleanupStats, StorageError>;
    /// Move the clock checkpoint to `reading`, if the clock agrees.
    async fn refresh_checkpoint(&self, reading: ClockReading) -> Result<bool, StorageError>;
    /// Read the stored `last_cleanup_ms`, exactly as stored.
    async fn read_last_cleanup(&self) -> Result<Option<String>, StorageError>;
    /// Record a completed run's finish time.
    async fn write_last_cleanup(&self, value_ms: i64) -> Result<(), StorageError>;
    /// Prune the assistants' read log under the assistant list's write lock.
    /// Its retention cutoff is measured from no later than `trusted_ms`, the
    /// run's trusted present. `None` when no list is wired or it isn't loaded,
    /// so nothing ran.
    async fn prune_assist(&self, trusted_ms: i64)
    -> Result<Option<AssistPruneStats>, StorageError>;
}

/// The production implementation, over the real [`Storage`].
pub(crate) struct StorageCleanupOps {
    storage: Arc<Storage>,
    stop: StopSignal,
    assist: Option<Arc<Registry>>,
}

impl StorageCleanupOps {
    pub(crate) fn new(storage: Arc<Storage>, stop: StopSignal) -> Self {
        Self {
            storage,
            stop,
            assist: None,
        }
    }

    /// Prune the assistants' read log after each completed run that reports a
    /// trusted time.
    pub(crate) fn with_assist(mut self, registry: Arc<Registry>) -> Self {
        self.assist = Some(registry);
        self
    }
}

#[async_trait]
impl CleanupOps for StorageCleanupOps {
    fn now_ms(&self) -> i64 {
        chrono::Utc::now().timestamp_millis()
    }

    fn clock_reading(&self) -> ClockReading {
        crate::clock_reading::read()
    }

    async fn run_cleanup(&self, reading: ClockReading) -> Result<CleanupStats, StorageError> {
        self.storage
            .run_cleanup_interruptible(Arc::clone(&self.stop), reading)
            .await
    }

    async fn refresh_checkpoint(&self, reading: ClockReading) -> Result<bool, StorageError> {
        self.storage.refresh_clock_checkpoint(reading).await
    }

    async fn read_last_cleanup(&self) -> Result<Option<String>, StorageError> {
        self.storage.get_config(LAST_CLEANUP_KEY).await
    }

    async fn write_last_cleanup(&self, value_ms: i64) -> Result<(), StorageError> {
        self.storage
            .set_config(LAST_CLEANUP_KEY, &value_ms.to_string())
            .await
    }

    async fn prune_assist(
        &self,
        trusted_ms: i64,
    ) -> Result<Option<AssistPruneStats>, StorageError> {
        let Some(registry) = &self.assist else {
            return Ok(None);
        };
        let guard = registry.write().await;
        if !registry.is_loaded() {
            log::warn!("the assistant list is not loaded, so no read log or assistant is pruned");
            return Ok(None);
        }
        let now_ms = registry.clock().now_ms();
        let day_start_ms = registry.clock().day_start_ms(now_ms);
        let stats = registry
            .storage()
            .prune_assist(now_ms, day_start_ms, trusted_ms)
            .await?;
        if !stats.assistant_ids.is_empty() {
            let pruned: HashSet<i64> = stats.assistant_ids.iter().copied().collect();
            registry.publish(&guard, |map| {
                map.retain(|_, entry| !pruned.contains(&entry.row.id))
            });
        }
        Ok(Some(stats))
    }
}

/// True if this error is a panic in a blocking storage worker.
///
/// Classifies the cleanup run, both checkpoint calls and the read-log prune —
/// they all cross the same `spawn_blocking` boundary. `JoinError` also covers
/// cancellation, which is not a panic and not fatal;
/// `a_cancelled_join_is_not_a_worker_panic` pins that half.
fn is_worker_panic(e: &StorageError) -> bool {
    matches!(e, StorageError::Join(j) if j.is_panic())
}

/// Run retention cleanup on a schedule until cancelled.
///
/// One deadline governs the loop — see the module docs before changing its
/// shape.
pub(crate) async fn run_cleanup_loop<O>(
    ops: Arc<O>,
    cancel: CancellationToken,
) -> Result<(), StorageError>
where
    O: CleanupOps + 'static,
{
    // Read once. From here the loop owns its schedule; the persisted value
    // exists for the NEXT process, not for this one.
    //
    // Fail open on a read error: treat it as "never ran". The cost of being
    // wrong is one redundant idempotent cleanup. The cost of failing closed is
    // retention silently never running after a transient boot error.
    //
    // A PANIC is not a read error. `get_config` also runs in `spawn_blocking`,
    // so a panic in it arrives here as `StorageError::Join` — and swallowing
    // that as "never ran" would hide a genuinely broken storage layer behind a
    // routine-looking fallback.
    let last_raw = match ops.read_last_cleanup().await {
        Ok(v) => v,
        Err(e) if is_worker_panic(&e) => {
            log::error!("retention: checkpoint read panicked; stopping the scheduler: {e}");
            return Err(e);
        }
        Err(e) => {
            log::warn!("retention: reading {LAST_CLEANUP_KEY} failed, treating as never run: {e}");
            None
        }
    };

    let mut next_attempt = initial_deadline_ms(
        ops.now_ms(),
        last_raw,
        CLEANUP_START_DELAY.as_millis() as i64,
        CLEANUP_PERIOD.as_millis() as i64,
    );

    loop {
        // Both terms are wall-clock, but the sleep below is monotonic, so a
        // backwards step in the wall clock inflates the computed wait. The
        // `.min(CLEANUP_PERIOD)` is a BOUND, not a re-derivation: a backwards
        // step costs at most one period here, where `initial_deadline_ms` says
        // "due now". That asymmetry is deliberate, and it is reachable only
        // between a deadline being derived and the wait being computed from it —
        // a step during the monotonic sleep does not delay that run at all.
        // Re-deriving instead would need loop state, which is too high a price
        // for a window that small; see the module docs before reshaping this
        // loop.
        //
        // The clamp is a no-op in normal operation only while
        // CLEANUP_START_DELAY <= CLEANUP_PERIOD, which the const assert beside
        // those constants enforces.
        //
        // The `.max(0)` is a real guard, and like `biased;` below it is
        // unpinned: no test drives `next_attempt` under `now_ms()`, because the
        // first deadline is floored at the start delay and every later one is a
        // period out, with only result handling, the checkpoint write and the
        // read-log prune between the two clock reads — and the one test that
        // steps the clock there steps it backwards, which only inflates the
        // wait. Delete the guard and a negative i64 becomes a ~u64::MAX
        // millisecond sleep, which the clamp below then truncates to one
        // period, so the already-due run is delayed by one full period rather
        // than the scheduler being wedged until restart. It stays for two
        // reasons: running now is the right response to a deadline already in
        // the past, and that mildness is borrowed from a clamp that exists for
        // an unrelated hazard — remove the clamp and the sign-cast is exposed
        // again with nothing to catch it.
        let wait = Duration::from_millis(next_attempt.saturating_sub(ops.now_ms()).max(0) as u64)
            .min(CLEANUP_PERIOD);
        tokio::select! {
            // `biased` so a ready cancellation is never passed over in favour
            // of a simultaneously-ready deadline.
            biased;
            _ = cancel.cancelled() => break,
            _ = tokio::time::sleep(wait) => {}
        }
        if cancel.is_cancelled() {
            break;
        }

        let result = ops.run_cleanup(ops.clock_reading()).await;

        // One clock read, used for both the next deadline and the persisted
        // checkpoint. Two separate `now_ms()` calls would drift apart if the
        // wall clock moved between them, making in-process cadence and restart
        // cadence disagree for no reason. No test pins this: under paused time
        // two adjacent reads return the same value, so splitting them is an
        // invisible mutant.
        let completed_at = ops.now_ms();

        // Rescheduled unconditionally, BEFORE inspecting the result. Without
        // this, an outcome that records no timestamp leaves the deadline in the
        // past and the loop spins at full speed.
        next_attempt = completed_at.saturating_add(CLEANUP_PERIOD.as_millis() as i64);

        match result {
            Ok(stats) => {
                // Exhaustive on purpose: a future `CleanupOutcome` variant must
                // be a compile error here, not a silent fall-through into the
                // finished arm that also skips the checkpoint.
                match stats.outcome {
                    CleanupOutcome::Completed => {
                        // The log line goes AFTER the write attempt so it cannot
                        // claim success while the checkpoint silently failed.
                        match ops.write_last_cleanup(completed_at).await {
                            Ok(()) => log::info!("retention cleanup finished: {stats:?}"),
                            // Same reasoning as the read above: `set_config` runs
                            // in `spawn_blocking` too, and a panic there is a
                            // broken storage layer, not a checkpoint that failed
                            // to stick.
                            Err(e) if is_worker_panic(&e) => {
                                log::error!(
                                    "retention cleanup finished: {stats:?}; checkpoint write panicked, stopping the scheduler: {e}"
                                );
                                return Err(e);
                            }
                            Err(e) => log::warn!(
                                "retention cleanup finished: {stats:?}; {LAST_CLEANUP_KEY} not recorded: {e}"
                            ),
                        }
                        match stats.trusted_now_ms {
                            None => log::warn!(
                                "assistant read log prune skipped: the run reported no trusted time"
                            ),
                            Some(trusted_ms) => match ops.prune_assist(trusted_ms).await {
                                Ok(Some(pruned)) => {
                                    log::info!("assistant read log pruned: {pruned:?}")
                                }
                                Ok(None) => {}
                                Err(e) if is_worker_panic(&e) => {
                                    log::error!(
                                        "assistant read log prune panicked; stopping the scheduler: {}",
                                        e.for_log()
                                    );
                                    return Err(e);
                                }
                                Err(e) => {
                                    log::warn!("assistant read log prune failed: {}", e.for_log())
                                }
                            },
                        }
                    }
                    // Reports what the run did, not what it implies about the
                    // database — `StopObserved` does not mean rows remain.
                    CleanupOutcome::StopObserved => log::info!(
                        "retention cleanup stopped at shutdown, no checkpoint recorded: {stats:?}"
                    ),
                    CleanupOutcome::Disabled => {
                        log::info!("retention cleanup finished: {stats:?}")
                    }
                    // `warn`, unlike the `info` beside it: `Disabled` is a
                    // setting someone chose, a refused value is a fault nobody
                    // chose. Neither the value nor `{stats:?}` appears here —
                    // `ConfigInvalid` carries no payload and its counts are
                    // structural zeros. When storage refuses the value on its first
                    // read, its own warning names the value once. A value that turns
                    // invalid under the run's lock is not named.
                    CleanupOutcome::ConfigInvalid => log::warn!(
                        "retention cleanup skipped, no checkpoint recorded: \
                         retention_days was refused"
                    ),
                }
            }
            Err(e) if is_worker_panic(&e) => {
                log::error!("retention cleanup worker panicked; stopping the scheduler: {e}");
                return Err(e);
            }
            Err(e) => log::error!("retention cleanup failed: {e}"),
        }
    }
    // An orderly shutdown tries one more refresh, so the next boot's gap
    // starts near the stop.
    refresh_checkpoint(ops.as_ref()).await;
    Ok(())
}

/// Refresh the clock checkpoint every [`CHECKPOINT_PERIOD`] until cancelled.
/// A separate loop, so the cleanup loop keeps its single deadline. It keeps
/// going if the cleanup loop stops on a panic: a refresh can only move the
/// checkpoint, never change a hold.
pub(crate) async fn run_checkpoint_loop<O>(ops: Arc<O>, cancel: CancellationToken)
where
    O: CleanupOps + 'static,
{
    loop {
        tokio::select! {
            biased;
            _ = cancel.cancelled() => return,
            _ = tokio::time::sleep(CHECKPOINT_PERIOD) => {}
        }
        refresh_checkpoint(ops.as_ref()).await;
    }
}

async fn refresh_checkpoint<O: CleanupOps>(ops: &O) {
    if let Err(e) = ops.refresh_checkpoint(ops.clock_reading()).await {
        log::warn!("clock checkpoint refresh failed: {}", e.for_log());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: i64 = 1_700_000_000_000;
    const DELAY: i64 = 3 * 60 * 1000;
    const PERIOD: i64 = 6 * 60 * 60 * 1000;

    #[test]
    fn an_absent_timestamp_is_due_after_the_start_delay() {
        // First ever run: due immediately, but the start delay still applies.
        assert_eq!(initial_deadline_ms(NOW, None, DELAY, PERIOD), NOW + DELAY);
    }

    #[test]
    fn an_unparseable_timestamp_is_treated_as_absent() {
        // Corrupt state must not wedge retention off permanently.
        let got = initial_deadline_ms(NOW, Some("not a number".into()), DELAY, PERIOD);
        assert_eq!(got, NOW + DELAY);
    }

    #[test]
    fn a_future_timestamp_is_due_now_rather_than_waited_out() {
        // The clock moved backwards. Waiting out the difference could park
        // retention for an arbitrarily long time.
        let got = initial_deadline_ms(NOW, Some((NOW + PERIOD * 10).to_string()), DELAY, PERIOD);
        assert_eq!(got, NOW + DELAY);
    }

    #[test]
    fn an_i64_max_timestamp_takes_the_future_branch() {
        // i64::MAX is in the future, so the future branch catches it before the
        // addition runs. The saturating_add behind it is defence for a caller
        // that ever reorders these branches — an overflow here would panic in
        // debug and wrap to a deadline in the past in release.
        let got = initial_deadline_ms(NOW, Some(i64::MAX.to_string()), DELAY, PERIOD);
        assert_eq!(got, NOW + DELAY);
    }

    #[test]
    fn an_overdue_run_waits_only_the_start_delay() {
        // Persisted run 7 hours old against a 6 hour period: due an hour ago,
        // so the start delay is what governs.
        let last = NOW - 7 * 60 * 60 * 1000;
        assert_eq!(
            initial_deadline_ms(NOW, Some(last.to_string()), DELAY, PERIOD),
            NOW + DELAY
        );
    }

    #[test]
    fn a_nearly_due_run_waits_out_its_remainder() {
        // Revision-3 regression. A process starting with a run 5h56m old must
        // wait the remaining ~4 minutes, NOT defer to the following period.
        // The bug this pins produced a 12-hour gap from a 6-hour policy.
        let last = NOW - (5 * 60 + 56) * 60 * 1000;
        let got = initial_deadline_ms(NOW, Some(last.to_string()), DELAY, PERIOD);
        assert_eq!(
            got,
            last + PERIOD,
            "must be the remainder, not a further period"
        );
        assert!(
            got > NOW + DELAY,
            "and the remainder must outlast the start delay here"
        );
    }

    #[test]
    fn surrounding_whitespace_is_tolerated() {
        // Pins the trim. Without it the value reads as unparseable, and the
        // run lands at the start delay instead of one period after the
        // stored time.
        let last = NOW - (5 * 60 + 56) * 60 * 1000;
        let got = initial_deadline_ms(NOW, Some(format!("  {last}\n")), DELAY, PERIOD);
        assert_eq!(got, last + PERIOD);
    }

    #[test]
    fn a_timestamp_equal_to_now_still_waits_a_full_period() {
        // Pins the `>` in the future guard. Relaxed to `>=`, a restart inside
        // the same millisecond as the last run would clean again after the
        // start delay rather than a full period, so a crash-restart loop
        // would clean repeatedly.
        assert_eq!(
            initial_deadline_ms(NOW, Some(NOW.to_string()), DELAY, PERIOD),
            NOW + PERIOD
        );
    }

    #[test]
    fn the_start_delay_floors_every_case() {
        // A run due 1ms from now still waits the delay out.
        let last = NOW - PERIOD + 1;
        assert_eq!(
            initial_deadline_ms(NOW, Some(last.to_string()), DELAY, PERIOD),
            NOW + DELAY
        );
    }
}

#[cfg(test)]
mod loop_tests {
    use super::*;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicI64, AtomicUsize, Ordering};

    use chronicle_ipc::CancellationToken;
    use chronicle_storage::{CleanupOutcome, CleanupStats};

    const NOW: i64 = 1_700_000_000_000;

    /// A real `JoinError` carrying a panic.
    ///
    /// The production paths all panic inside `spawn_blocking`, which tokio
    /// converts to a `JoinError`. Reproduce that shape rather than panicking
    /// directly, so the tests exercise the branch the real error takes.
    async fn join_error_from_panic() -> tokio::task::JoinError {
        tokio::task::spawn_blocking(|| panic!("storage worker died"))
            .await
            .unwrap_err()
    }

    /// A fake whose clock tracks tokio's paused timer.
    ///
    /// `now_ms` is NOT a stored constant — it is the base, plus however much
    /// tokio's clock has advanced, plus an optional wall-clock offset. The
    /// first two are what let a test assert the *next* deadline against a run
    /// of nonzero duration; the offset is what lets a test move the wall clock
    /// independently of the monotonic timer, which is the hazard the
    /// `.min(CLEANUP_PERIOD)` clamp in `run_cleanup_loop` bounds.
    struct FakeOps {
        origin: tokio::time::Instant,
        runs: AtomicUsize,
        run_duration: Duration,
        outcome: CleanupOutcome,
        /// Return a `Join` error carrying a real panic — fatal to the loop.
        panic_on_run: bool,
        /// Return an ordinary error — the loop must keep going.
        run_fails: bool,
        /// Fail the checkpoint read — the loop must fail open.
        read_fails: bool,
        /// Panic the checkpoint read — fatal, unlike `read_fails`.
        read_panics: bool,
        /// Fail the checkpoint write — logged, and the loop keeps going.
        write_fails: bool,
        /// Every call to `write_last_cleanup`, failed ones included.
        write_calls: AtomicUsize,
        /// Panic the checkpoint write — fatal, unlike `write_fails`.
        write_panics: bool,
        stored: Mutex<Option<String>>,
        writes: Mutex<Vec<i64>>,
        /// Added to every `now_ms()` reading. Lets a test move the wall clock
        /// independently of tokio's monotonic timer.
        clock_offset_ms: AtomicI64,
        /// Milliseconds to step the wall clock BACKWARDS, applied on the first
        /// write that reaches `Ok(())` — not once per write, and never on a
        /// write that fails or panics. Consumed on use; see the comment there.
        step_back_on_write_ms: AtomicI64,
        /// Monotonic time at the START of each run. Lets a test assert the gap
        /// between two run starts exactly, rather than straddling it with a
        /// margin. With the wall clock untouched, that gap is
        /// `run_duration + CLEANUP_PERIOD`, so a test wanting a bare period
        /// must leave `run_duration` at zero.
        run_times: Mutex<Vec<Duration>>,
        /// Every reading `run_cleanup` received.
        readings: Mutex<Vec<ClockReading>>,
        /// Calls to `refresh_checkpoint`.
        refreshes: AtomicUsize,
        /// Calls to `prune_assist`.
        prunes: AtomicUsize,
        /// What `run_cleanup` reports as its trusted time.
        trusted_now: Option<i64>,
        /// Every `trusted_ms` that `prune_assist` received.
        prune_args: Mutex<Vec<i64>>,
        /// Return an ordinary error from the prune — the loop must keep going.
        prune_fails: bool,
        /// Panic the prune — fatal.
        prune_panics: bool,
    }

    impl FakeOps {
        fn new() -> Self {
            Self {
                origin: tokio::time::Instant::now(),
                runs: AtomicUsize::new(0),
                run_duration: Duration::ZERO,
                outcome: CleanupOutcome::Completed,
                panic_on_run: false,
                run_fails: false,
                read_fails: false,
                read_panics: false,
                write_fails: false,
                write_calls: AtomicUsize::new(0),
                write_panics: false,
                stored: Mutex::new(None),
                writes: Mutex::new(Vec::new()),
                clock_offset_ms: AtomicI64::new(0),
                step_back_on_write_ms: AtomicI64::new(0),
                run_times: Mutex::new(Vec::new()),
                readings: Mutex::new(Vec::new()),
                refreshes: AtomicUsize::new(0),
                prunes: AtomicUsize::new(0),
                trusted_now: Some(NOW),
                prune_args: Mutex::new(Vec::new()),
                prune_fails: false,
                prune_panics: false,
            }
        }
        fn run_count(&self) -> usize {
            self.runs.load(Ordering::SeqCst)
        }
    }

    #[async_trait]
    impl CleanupOps for FakeOps {
        fn now_ms(&self) -> i64 {
            NOW + self.origin.elapsed().as_millis() as i64
                + self.clock_offset_ms.load(Ordering::SeqCst)
        }
        fn clock_reading(&self) -> ClockReading {
            ClockReading {
                wall_ms: self.now_ms(),
                mono_ms: Some(self.origin.elapsed().as_millis() as i64),
                boot: Some("fake".into()),
            }
        }
        async fn refresh_checkpoint(&self, _reading: ClockReading) -> Result<bool, StorageError> {
            self.refreshes.fetch_add(1, Ordering::SeqCst);
            Ok(true)
        }
        async fn run_cleanup(&self, reading: ClockReading) -> Result<CleanupStats, StorageError> {
            self.readings.lock().unwrap().push(reading);
            self.runs.fetch_add(1, Ordering::SeqCst);
            self.run_times.lock().unwrap().push(self.origin.elapsed());
            tokio::time::sleep(self.run_duration).await;
            if self.panic_on_run {
                return Err(StorageError::Join(join_error_from_panic().await));
            }
            if self.run_fails {
                // An ORDINARY error — not a Join — so `is_worker_panic` is
                // false and the loop must survive it.
                return Err(StorageError::Other("db down".into()));
            }
            Ok(CleanupStats {
                outcome: self.outcome,
                trusted_now_ms: self.trusted_now,
                ..CleanupStats::default()
            })
        }
        async fn read_last_cleanup(&self) -> Result<Option<String>, StorageError> {
            if self.read_panics {
                return Err(StorageError::Join(join_error_from_panic().await));
            }
            if self.read_fails {
                return Err(StorageError::Other("pool exhausted".into()));
            }
            Ok(self.stored.lock().unwrap().clone())
        }
        async fn write_last_cleanup(&self, value_ms: i64) -> Result<(), StorageError> {
            self.write_calls.fetch_add(1, Ordering::SeqCst);
            if self.write_panics {
                return Err(StorageError::Join(join_error_from_panic().await));
            }
            if self.write_fails {
                return Err(StorageError::Other("disk full".into()));
            }
            self.writes.lock().unwrap().push(value_ms);
            *self.stored.lock().unwrap() = Some(value_ms.to_string());
            // Consumed with `swap`, so the step fires exactly once no matter how
            // many runs complete. `write_last_cleanup` takes `&self`, so a plain
            // `i64` could not be cleared and would step the clock on every write.
            // Deriving the one-shot from `runs` or `writes` instead would couple
            // the fake to call counts, which is exactly what the injection point
            // was chosen to avoid.
            let step = self.step_back_on_write_ms.swap(0, Ordering::SeqCst);
            if step != 0 {
                self.clock_offset_ms.fetch_sub(step, Ordering::SeqCst);
            }
            Ok(())
        }
        async fn prune_assist(
            &self,
            trusted_ms: i64,
        ) -> Result<Option<AssistPruneStats>, StorageError> {
            self.prune_args.lock().unwrap().push(trusted_ms);
            self.prunes.fetch_add(1, Ordering::SeqCst);
            if self.prune_panics {
                return Err(StorageError::Join(join_error_from_panic().await));
            }
            if self.prune_fails {
                return Err(StorageError::Other("db busy".into()));
            }
            Ok(Some(AssistPruneStats::default()))
        }
    }

    #[tokio::test(start_paused = true)]
    async fn the_first_run_fires_at_the_start_delay_and_not_before() {
        let ops = Arc::new(FakeOps::new());
        let cancel = CancellationToken::new();
        let task = tokio::spawn(run_cleanup_loop(Arc::clone(&ops), cancel.clone()));

        // sleep(), not advance(): going idle auto-advances to the EARLIEST
        // deadline, so a task scheduled too soon delivers its run before this
        // sleep completes and the assertion catches it. advance() would bump
        // the clock past the sleeper before it is first polled, hiding the bug.
        // Same reasoning as the StartRetry tests in main.rs.
        tokio::time::sleep(Duration::from_secs(2 * 60)).await;
        assert_eq!(ops.run_count(), 0, "must not run before the start delay");

        tokio::time::sleep(Duration::from_secs(2 * 60)).await;
        assert_eq!(ops.run_count(), 1, "must run once the start delay elapses");

        cancel.cancel();
        task.await.unwrap().unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn a_run_of_nonzero_duration_is_followed_one_period_later() {
        // Revision-2 regression. With a ticker anchored at tick time and the
        // timestamp written at completion, the next tick saw PERIOD minus the
        // run duration elapsed, said "not yet", and pushed the run to the tick
        // after — a 12-hour cadence from a 6-hour policy. Only expressible
        // because the clock is injected and the fake run consumes real
        // (paused) time.
        let mut fake = FakeOps::new();
        fake.run_duration = Duration::from_secs(90);
        let ops = Arc::new(fake);
        let cancel = CancellationToken::new();
        let task = tokio::spawn(run_cleanup_loop(Arc::clone(&ops), cancel.clone()));

        // Start delay + run, then just under one period.
        tokio::time::sleep(Duration::from_secs(3 * 60 + 90 + 6 * 60 * 60 - 60)).await;
        assert_eq!(ops.run_count(), 1, "the second run must not have fired yet");

        tokio::time::sleep(Duration::from_secs(120)).await;
        assert_eq!(
            ops.run_count(),
            2,
            "the second run must fire one period after the first finished"
        );

        cancel.cancel();
        task.await.unwrap().unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn a_backwards_clock_step_delays_the_next_run_by_at_most_one_period() {
        // The wait is computed from the wall clock but slept on tokio's
        // monotonic timer, so a backwards step inflates it. The step is injected
        // inside the checkpoint write because that is the real production
        // window: `next_attempt` is assigned, the write runs, and only then does
        // the loop re-read the clock. A step during the sleep is harmless — the
        // sleep is monotonic and the next deadline is derived from the already-
        // stepped clock.
        const TEN_HOURS_MS: i64 = 10 * 60 * 60 * 1000;

        let mut fake = FakeOps::new();
        fake.step_back_on_write_ms = AtomicI64::new(TEN_HOURS_MS);
        let ops = Arc::new(fake);
        let cancel = CancellationToken::new();
        let task = tokio::spawn(run_cleanup_loop(Arc::clone(&ops), cancel.clone()));

        // Run 1 fires at the start delay and its checkpoint write steps the wall
        // clock back ten hours, so the loop computes a wait of PERIOD + 10h.
        // Clamped, run 2 lands one period after run 1; unclamped it is 16h out
        // and never happens inside this window.
        tokio::time::sleep(Duration::from_secs(3 * 60 + 6 * 60 * 60 + 60)).await;
        assert_eq!(
            ops.run_count(),
            2,
            "the clamp must cap the wait at one period"
        );

        // Asserted exactly rather than straddled with a margin. A margin wide
        // enough to be safe is also wide enough for a miscalibrated clamp
        // (PERIOD ± a little) to pass, which would leave the bound itself
        // unpinned. Paused time makes the exact value deterministic, and
        // `run_duration` is zero here so the run-start gap is the bare wait.
        // Copied out rather than asserted under the guard: `await_holding_lock`
        // fires on a guard alive across the `task.await` below, and an explicit
        // `drop` does not silence it — the lint is scope-based, not flow-based.
        // Clippy's own help text suggests the `drop`, so do not take that route.
        let times = ops.run_times.lock().unwrap().clone();
        assert_eq!(times.len(), 2, "expected exactly two runs in this window");
        assert_eq!(
            times[1] - times[0],
            CLEANUP_PERIOD,
            "the clamped wait must be exactly one period"
        );

        cancel.cancel();
        task.await.unwrap().unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn an_interrupted_run_does_not_persist_a_checkpoint() {
        // The behavior rests on one comparison in the result arm. Mutating it
        // to `!= Disabled` satisfies every other test in this file while
        // breaking this requirement, which is why it gets its own test.
        //
        // Same construction idiom as
        // `a_disabled_outcome_reschedules_rather_than_spinning`: `outcome` is a
        // plain field, set before the `Arc`.
        let mut fake = FakeOps::new();
        fake.outcome = CleanupOutcome::StopObserved;
        let ops = Arc::new(fake);
        let cancel = CancellationToken::new();
        let task = tokio::spawn(run_cleanup_loop(Arc::clone(&ops), cancel.clone()));

        tokio::time::sleep(Duration::from_secs(3 * 60 + 1)).await;
        assert_eq!(ops.run_count(), 1, "the run must have happened");

        cancel.cancel();
        task.await.unwrap().unwrap();

        assert!(
            ops.writes.lock().unwrap().is_empty(),
            "an interrupted run may have eligible rows left and must not suppress \
             the next attempt"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_refused_config_records_no_checkpoint() {
        // A refused `retention_days` deletes nothing, so it must not record a
        // cleanup that did not happen.
        //
        // Nothing about the current process's schedule depends on this: the
        // reschedule above the match is unconditional, and the checkpoint is
        // read once at loop start. A checkpoint here would break the NEXT
        // process, whose `initial_deadline_ms` would treat the refused run as a
        // completed one and wait a full period before its first attempt, while
        // the database keeps growing.
        //
        // Mutating the arm to write one fails this test and no other in the
        // file — verified by running it.
        let mut fake = FakeOps::new();
        fake.outcome = CleanupOutcome::ConfigInvalid;
        let ops = Arc::new(fake);
        let cancel = CancellationToken::new();
        let task = tokio::spawn(run_cleanup_loop(Arc::clone(&ops), cancel.clone()));

        tokio::time::sleep(Duration::from_secs(3 * 60 + 1)).await;
        assert_eq!(ops.run_count(), 1, "the run must have happened");

        cancel.cancel();
        task.await.unwrap().unwrap();

        assert!(
            ops.writes.lock().unwrap().is_empty(),
            "a refused run examined nothing, so it must not record a completed \
             cleanup"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_disabled_outcome_reschedules_rather_than_spinning() {
        // Without reschedule-before-inspect, a Disabled run records no
        // timestamp, leaves the deadline in the past, and the loop hammers the
        // database. Assert exactly one run per period, not a burst.
        let mut fake = FakeOps::new();
        fake.outcome = CleanupOutcome::Disabled;
        let ops = Arc::new(fake);
        let cancel = CancellationToken::new();
        let task = tokio::spawn(run_cleanup_loop(Arc::clone(&ops), cancel.clone()));

        tokio::time::sleep(Duration::from_secs(3 * 60 + 60)).await;
        assert_eq!(ops.run_count(), 1, "one run, not a spin");
        assert!(
            ops.writes.lock().unwrap().is_empty(),
            "a disabled run must not persist last_cleanup_ms"
        );

        tokio::time::sleep(Duration::from_secs(6 * 60 * 60)).await;
        assert_eq!(ops.run_count(), 2, "and the next comes a period later");

        cancel.cancel();
        task.await.unwrap().unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn a_completed_run_persists_its_finish_time() {
        let mut fake = FakeOps::new();
        fake.run_duration = Duration::from_secs(90);
        let ops = Arc::new(fake);
        let cancel = CancellationToken::new();
        let task = tokio::spawn(run_cleanup_loop(Arc::clone(&ops), cancel.clone()));

        tokio::time::sleep(Duration::from_secs(3 * 60 + 90 + 1)).await;

        let writes = ops.writes.lock().unwrap().clone();
        assert_eq!(writes.len(), 1);
        // The recorded time is the run's COMPLETION, not its start: start delay
        // plus the run's own 90 seconds.
        assert_eq!(writes[0], NOW + (3 * 60 + 90) * 1000);

        cancel.cancel();
        task.await.unwrap().unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn cancellation_while_sleeping_exits_without_running() {
        let ops = Arc::new(FakeOps::new());
        let cancel = CancellationToken::new();
        let task = tokio::spawn(run_cleanup_loop(Arc::clone(&ops), cancel.clone()));

        tokio::time::sleep(Duration::from_secs(60)).await;
        cancel.cancel();
        task.await.unwrap().unwrap();

        assert_eq!(
            ops.run_count(),
            0,
            "cancelling before the deadline must not run cleanup"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_worker_panic_stops_the_loop() {
        let mut fake = FakeOps::new();
        fake.panic_on_run = true;
        let ops = Arc::new(fake);
        let cancel = CancellationToken::new();
        let task = tokio::spawn(run_cleanup_loop(Arc::clone(&ops), cancel.clone()));

        // One run, then the loop must be gone — not retrying every period.
        tokio::time::sleep(Duration::from_secs(3 * 60 + 1)).await;
        assert_eq!(ops.run_count(), 1);

        // The task ends on its own, without anyone cancelling it, AND it ends
        // in a failed state — that Err is what the join in `run` turns into a
        // nonzero exit code. A loop that stopped but returned Ok would look
        // like an orderly shutdown.
        let outcome = tokio::time::timeout(Duration::from_secs(1), task)
            .await
            .expect("a panicked worker must stop the loop")
            .unwrap();
        assert!(
            matches!(outcome, Err(StorageError::Join(ref j)) if j.is_panic()),
            "a panicked worker must leave the task failed, got: {outcome:?}"
        );

        tokio::time::sleep(Duration::from_secs(12 * 60 * 60)).await;
        assert_eq!(
            ops.run_count(),
            1,
            "a panicked cleanup must not retry every period"
        );
        assert_eq!(
            ops.refreshes.load(Ordering::SeqCst),
            0,
            "an Err exit skips the shutdown refresh"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn cancellation_during_a_run_stops_the_loop_before_the_next() {
        // Design §5 lists "a ready cancellation is taken over a
        // simultaneously-ready deadline (`biased`)". That exact race is not
        // constructible in a test — a select only randomises among branches
        // that are ready in the SAME poll, and paused time gives no way to
        // arrange that deterministically. A test that pretended to would be
        // flaky rather than useful.
        //
        // What this test pins: cancelling mid-run makes the loop exit after the
        // in-flight run returns rather than sleeping on to the next deadline.
        // It isolates no clause of its own — `cancellation_while_sleeping_exits_
        // without_running` kills both mutants below that this one does — so it
        // earns its place by covering the mid-run entry point, not by
        // discriminating a guard.
        //
        // What it does NOT pin, verified by mutation: neither `biased;` nor the
        // `is_cancelled()` recheck. Delete either, or both, and this suite stays
        // green, because by the time the loop reaches the next select the
        // deadline is a period out and the cancel branch is the only ready one.
        //
        // The two guards are not interchangeable. The recheck is load-bearing:
        // it reads the token later than the select structurally can, narrowing
        // the window where cancel lands after the select resolves on the sleep
        // branch but before `run_cleanup(..)` is entered. It cannot close that
        // window, but the window is now bounded rather than open-ended: a run
        // that starts into it observes the token through its stop predicate and
        // ends at the next batch boundary. `biased;` is redundant given the
        // recheck — if the deadline branch ever won the coin flip, the recheck
        // breaks immediately — and is kept only because the design names it as
        // a required property.
        //
        // The reachable race is a deschedule, not a zero `wait`: `wait` is
        // floored at the start delay and every reschedule is a full period out,
        // so zero would need the wall clock to jump minutes on the first
        // iteration, hours on every one after, between two adjacent statements. The real window is the loop going unpolled while the timer
        // fires and `cancel()` lands in the same gap.
        //
        // `docs/development/storage.md` ("two guards on one invariant means the
        // outer one is untestable") prescribes deleting the redundant guard and
        // commenting on its absence, not keeping it with a comment. That rule is consciously overridden here because the
        // design names `biased;` by hand. Do not read the green suite as
        // evidence `biased;` does anything.
        let mut fake = FakeOps::new();
        fake.run_duration = Duration::from_secs(60);
        let ops = Arc::new(fake);
        let cancel = CancellationToken::new();
        let task = tokio::spawn(run_cleanup_loop(Arc::clone(&ops), cancel.clone()));

        // Land inside the first run: past the 3-minute delay, before the run's
        // own 60 seconds are up.
        tokio::time::sleep(Duration::from_secs(3 * 60 + 30)).await;
        assert_eq!(ops.run_count(), 1, "the first run must be in flight");
        cancel.cancel();

        // The in-flight run ends at its next batch boundary — the fake's
        // `run_cleanup` ignores the predicate, so here it simply returns — and
        // then the loop must exit rather than sleeping to the next deadline.
        tokio::time::timeout(Duration::from_secs(120), task)
            .await
            .expect("the loop must exit after the in-flight run returns")
            .unwrap()
            .unwrap();
        assert_eq!(ops.run_count(), 1, "no run may start after cancellation");
    }

    #[tokio::test(start_paused = true)]
    async fn an_ordinary_failure_reschedules_rather_than_retrying() {
        // The non-panic error branch. Reschedule-before-inspect is what stops a
        // failing run from spinning: the deadline is already moved forward by
        // the time the error is matched. Without it, a database that is down
        // hammers itself in a tight loop.
        //
        // Distinct from the panic test: that one STOPS the loop, this one must
        // keep it going at the normal cadence.
        let mut fake = FakeOps::new();
        fake.run_fails = true;
        let ops = Arc::new(fake);
        let cancel = CancellationToken::new();
        let task = tokio::spawn(run_cleanup_loop(Arc::clone(&ops), cancel.clone()));

        tokio::time::sleep(Duration::from_secs(3 * 60 + 1)).await;
        assert_eq!(ops.run_count(), 1);
        assert!(
            ops.writes.lock().unwrap().is_empty(),
            "a failed run must not persist last_cleanup_ms"
        );

        // Nothing for almost a period — no immediate retry.
        tokio::time::sleep(Duration::from_secs(6 * 60 * 60 - 60)).await;
        assert_eq!(ops.run_count(), 1, "a failure must not retry immediately");

        tokio::time::sleep(Duration::from_secs(120)).await;
        assert_eq!(
            ops.run_count(),
            2,
            "and the loop keeps running at the normal cadence"
        );

        cancel.cancel();
        task.await.unwrap().unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn a_stored_timestamp_places_the_first_deadline() {
        // The loop reads the persisted value once at start. A run 5h56m old
        // against a 6h period waits its ~4 minute remainder.
        let fake = FakeOps::new();
        *fake.stored.lock().unwrap() = Some((NOW - (5 * 60 + 56) * 60 * 1000).to_string());
        let ops = Arc::new(fake);
        let cancel = CancellationToken::new();
        let task = tokio::spawn(run_cleanup_loop(Arc::clone(&ops), cancel.clone()));

        tokio::time::sleep(Duration::from_secs(3 * 60)).await;
        assert_eq!(
            ops.run_count(),
            0,
            "not yet — the remainder outlasts the start delay"
        );

        tokio::time::sleep(Duration::from_secs(2 * 60)).await;
        assert_eq!(
            ops.run_count(),
            1,
            "runs at the remainder, not a further period"
        );

        cancel.cancel();
        task.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn a_cancelled_join_is_not_a_worker_panic() {
        // The other half of `is_worker_panic`. A `JoinError` from an aborted
        // task is not a panic and must not be fatal: at shutdown the runtime
        // can abort a queued blocking task, and classifying that as a panic
        // would turn an orderly exit into a nonzero exit code, because `run`
        // joins this loop.
        let handle = tokio::spawn(async { std::future::pending::<()>().await });
        handle.abort();
        let e = StorageError::Join(handle.await.unwrap_err());
        assert!(
            !is_worker_panic(&e),
            "a cancelled join is not a worker panic"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_panicking_checkpoint_read_stops_the_loop() {
        // The read fails OPEN on an ordinary error — see `a_failed_read_fails_open`.
        // A panic is not that. `get_config` runs in `spawn_blocking` too, so a
        // panic arrives as `StorageError::Join`, and treating it as "never ran"
        // would hide a broken storage layer behind a routine-looking fallback.
        let mut fake = FakeOps::new();
        fake.read_panics = true;
        let ops = Arc::new(fake);
        let cancel = CancellationToken::new();
        let task = tokio::spawn(run_cleanup_loop(Arc::clone(&ops), cancel.clone()));

        let outcome = tokio::time::timeout(Duration::from_secs(60), task)
            .await
            .expect("a panicked checkpoint read must stop the loop")
            .unwrap();
        assert!(
            matches!(outcome, Err(StorageError::Join(ref j)) if j.is_panic()),
            "must leave the task failed, got: {outcome:?}"
        );
        assert_eq!(ops.run_count(), 0, "and no cleanup may run");
        assert_eq!(
            ops.refreshes.load(Ordering::SeqCst),
            0,
            "an Err exit skips the shutdown refresh"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_panicking_checkpoint_write_stops_the_loop() {
        // Same classification as the read and the run: `set_config` crosses the
        // same `spawn_blocking` boundary. Distinct from an ordinary write
        // failure, which the next test pins as non-fatal.
        let mut fake = FakeOps::new();
        fake.write_panics = true;
        let ops = Arc::new(fake);
        let cancel = CancellationToken::new();
        let task = tokio::spawn(run_cleanup_loop(Arc::clone(&ops), cancel.clone()));

        let outcome = tokio::time::timeout(Duration::from_secs(4 * 60), task)
            .await
            .expect("a panicked checkpoint write must stop the loop")
            .unwrap();
        assert!(
            matches!(outcome, Err(StorageError::Join(ref j)) if j.is_panic()),
            "must leave the task failed, got: {outcome:?}"
        );
        assert_eq!(ops.run_count(), 1, "after exactly one run");
        assert_eq!(
            ops.refreshes.load(Ordering::SeqCst),
            0,
            "an Err exit skips the shutdown refresh"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn an_ordinary_write_failure_keeps_the_loop_running() {
        // Bounded and self-correcting: the next process starts from an older
        // timestamp and runs once more than it strictly needed to. Making it
        // fatal would disable retention over a transient database error.
        let mut fake = FakeOps::new();
        fake.write_fails = true;
        let ops = Arc::new(fake);
        let cancel = CancellationToken::new();
        let task = tokio::spawn(run_cleanup_loop(Arc::clone(&ops), cancel.clone()));

        tokio::time::sleep(Duration::from_secs(3 * 60 + 1)).await;
        assert_eq!(ops.run_count(), 1);

        tokio::time::sleep(Duration::from_secs(6 * 60 * 60)).await;
        assert_eq!(
            ops.run_count(),
            2,
            "a write failure must not stop the schedule"
        );

        cancel.cancel();
        task.await.unwrap().unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn a_failed_read_fails_open() {
        // A transient database error at boot must not wedge retention off —
        // that is the exact bug this ticket exists to fix. Treat it as "never
        // ran".
        let mut fake = FakeOps::new();
        fake.read_fails = true;
        let ops = Arc::new(fake);
        let cancel = CancellationToken::new();
        let task = tokio::spawn(run_cleanup_loop(Arc::clone(&ops), cancel.clone()));

        tokio::time::sleep(Duration::from_secs(3 * 60 + 1)).await;
        assert_eq!(
            ops.run_count(),
            1,
            "a failed read schedules at the start delay"
        );

        cancel.cancel();
        task.await.unwrap().unwrap();
    }

    /// The only test that runs the production adapter's cleanup.
    ///
    /// The loop tests use `FakeOps`, and the prune tests below reach
    /// `StorageCleanupOps` only through `prune_assist`. This adapter is the
    /// only place that decides whether the interruptible variant is called. Without
    /// this test, swap `run_cleanup_interruptible` back to `run_cleanup` and the
    /// whole workspace stays green apart from a dead-field lint, which vanishes the
    /// moment someone deletes the field too.
    #[tokio::test]
    async fn the_production_ops_honour_their_stop_signal() {
        let dir = tempfile::tempdir().unwrap();
        let storage = Arc::new(
            Storage::open(chronicle_storage::StorageConfig {
                base_dir: dir.path().to_path_buf(),
                pool_size: 2,
            })
            .await
            .unwrap(),
        );

        // Explicit, so a change to the absent-row default in
        // `Retention::from_stored` can't fail this test for an unrelated reason.
        storage.set_config("retention_days", "30").await.unwrap();

        let reading = chronicle_storage::test_support::trusted_reading(&storage).await;
        let ops = StorageCleanupOps::new(storage, Arc::new(|| true));
        let stats = ops.run_cleanup(reading).await.unwrap();

        assert_eq!(
            stats.outcome,
            CleanupOutcome::StopObserved,
            "an always-true predicate must reach the batch loop"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_completed_run_prunes_the_assistant_read_log() {
        let ops = Arc::new(FakeOps::new());
        let cancel = CancellationToken::new();
        let task = tokio::spawn(run_cleanup_loop(Arc::clone(&ops), cancel.clone()));

        tokio::time::sleep(Duration::from_secs(3 * 60 + 1)).await;
        assert_eq!(ops.run_count(), 1);
        assert_eq!(ops.prunes.load(Ordering::SeqCst), 1);

        cancel.cancel();
        task.await.unwrap().unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn only_a_completed_run_prunes_the_assistant_read_log() {
        for outcome in [
            CleanupOutcome::StopObserved,
            CleanupOutcome::Disabled,
            CleanupOutcome::ConfigInvalid,
        ] {
            let mut fake = FakeOps::new();
            fake.outcome = outcome;
            let ops = Arc::new(fake);
            let cancel = CancellationToken::new();
            let task = tokio::spawn(run_cleanup_loop(Arc::clone(&ops), cancel.clone()));

            tokio::time::sleep(Duration::from_secs(3 * 60 + 1)).await;
            assert_eq!(ops.run_count(), 1, "{outcome:?}");
            assert_eq!(ops.prunes.load(Ordering::SeqCst), 0, "{outcome:?}");

            cancel.cancel();
            task.await.unwrap().unwrap();
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_failed_checkpoint_write_still_prunes_the_assistant_read_log() {
        let mut fake = FakeOps::new();
        fake.write_fails = true;
        let ops = Arc::new(fake);
        let cancel = CancellationToken::new();
        let task = tokio::spawn(run_cleanup_loop(Arc::clone(&ops), cancel.clone()));

        tokio::time::sleep(Duration::from_secs(3 * 60 + 1)).await;
        assert_eq!(ops.run_count(), 1);
        assert_eq!(
            ops.write_calls.load(Ordering::SeqCst),
            1,
            "the checkpoint write ran"
        );
        assert!(ops.writes.lock().unwrap().is_empty(), "and failed");
        assert_eq!(ops.prunes.load(Ordering::SeqCst), 1);

        cancel.cancel();
        task.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn an_unwired_prune_runs_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let storage = crate::assist::testing::open_storage(dir.path()).await;
        let ops = StorageCleanupOps::new(storage, Arc::new(|| false));
        assert_eq!(ops.prune_assist(i64::MAX).await.unwrap(), None);
    }

    #[tokio::test(start_paused = true)]
    async fn a_failed_assistant_prune_keeps_the_schedule() {
        let mut fake = FakeOps::new();
        fake.prune_fails = true;
        let ops = Arc::new(fake);
        let cancel = CancellationToken::new();
        let task = tokio::spawn(run_cleanup_loop(Arc::clone(&ops), cancel.clone()));

        tokio::time::sleep(Duration::from_secs(3 * 60 + 1)).await;
        tokio::time::sleep(CLEANUP_PERIOD).await;
        assert_eq!(ops.run_count(), 2);
        assert_eq!(ops.prunes.load(Ordering::SeqCst), 2);

        cancel.cancel();
        task.await.unwrap().unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn a_panicking_assistant_prune_stops_the_loop() {
        let mut fake = FakeOps::new();
        fake.prune_panics = true;
        let ops = Arc::new(fake);
        let cancel = CancellationToken::new();
        let task = tokio::spawn(run_cleanup_loop(Arc::clone(&ops), cancel.clone()));

        let outcome = tokio::time::timeout(Duration::from_secs(4 * 60), task)
            .await
            .expect("a panicked prune must stop the loop")
            .unwrap();
        assert!(
            matches!(outcome, Err(StorageError::Join(ref j)) if j.is_panic()),
            "must leave the task failed, got: {outcome:?}"
        );
        assert_eq!(
            ops.refreshes.load(Ordering::SeqCst),
            0,
            "an Err exit skips the shutdown refresh"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn the_production_prune_runs_under_the_registry_lock() {
        use crate::assist::clock::TestClock;
        use crate::assist::registry::Registry;
        use crate::assist::testing::{self, ALL, DAY_MS, HOUR_MS, NOON_MS};

        let dir = tempfile::tempdir().unwrap();
        let storage = testing::open_storage(dir.path()).await;
        storage.set_config("retention_days", "1").await.unwrap();
        let (gone, gone_token) = testing::add(&storage, "Gone", NOON_MS - 10 * DAY_MS, ALL).await;
        let (kept, kept_token) = testing::add(&storage, "Kept", NOON_MS - 10 * DAY_MS, ALL).await;
        testing::log_read(&storage, gone, NOON_MS - 3 * DAY_MS, 10).await;
        testing::log_read(&storage, kept, NOON_MS - 3 * DAY_MS, 20).await;
        testing::log_read(&storage, kept, NOON_MS - HOUR_MS, 30).await;
        assert!(
            storage
                .remove_assistant(gone, NOON_MS - 2 * DAY_MS)
                .await
                .unwrap()
        );
        let registry = Registry::load(Arc::clone(&storage), Arc::new(TestClock::new(NOON_MS, 0)))
            .await
            .unwrap();
        let ops = Arc::new(
            StorageCleanupOps::new(Arc::clone(&storage), Arc::new(|| false))
                .with_assist(Arc::clone(&registry)),
        );

        let held = registry.write().await;
        let prune = tokio::spawn({
            let ops = Arc::clone(&ops);
            async move { ops.prune_assist(i64::MAX).await }
        });
        // A database call holds the paused clock still, so a prune that skipped
        // the lock would finish before this sleep ends.
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert!(!prune.is_finished(), "the prune waits for the write lock");
        assert!(registry.lookup(&gone_token.hash()).is_some());
        assert_eq!(
            storage.read_tokens_since(kept, 0).await.unwrap(),
            50,
            "the database prune waits for the write lock too"
        );
        drop(held);

        let stats = prune
            .await
            .unwrap()
            .unwrap()
            .expect("a wired, loaded list prunes");
        assert_eq!(
            stats,
            AssistPruneStats {
                entries: 2,
                assistant_ids: vec![gone]
            }
        );
        assert!(
            registry.lookup(&gone_token.hash()).is_none(),
            "a pruned assistant leaves the map"
        );
        assert!(registry.lookup(&kept_token.hash()).is_some());
        assert_eq!(
            storage.read_tokens_since(kept, 0).await.unwrap(),
            30,
            "today's entry stays"
        );
    }

    /// The map entry with id 999 has no row in the database. A prune that
    /// rebuilt the map from a fresh load would drop it.
    #[tokio::test]
    async fn the_production_prune_drops_exactly_the_pruned_ids_from_the_map() {
        use crate::assist::clock::TestClock;
        use crate::assist::registry::{Entry, Registry};
        use crate::assist::testing::{self, ALL, DAY_MS, MIDNIGHT_MS, NOON_MS, TestToken};

        let dir = tempfile::tempdir().unwrap();
        let storage = testing::open_storage(dir.path()).await;
        let (first, first_token) =
            testing::add(&storage, "First", NOON_MS - 10 * DAY_MS, ALL).await;
        let (used, used_token) = testing::add(&storage, "Used", NOON_MS - 10 * DAY_MS, ALL).await;
        let (last, last_token) = testing::add(&storage, "Last", NOON_MS - 10 * DAY_MS, ALL).await;
        let (listed, listed_token) =
            testing::add(&storage, "Listed", NOON_MS - 10 * DAY_MS, ALL).await;
        testing::log_read(&storage, used, NOON_MS - 2 * DAY_MS, 10).await;
        for id in [first, used, last] {
            assert!(
                storage
                    .remove_assistant(id, NOON_MS - DAY_MS)
                    .await
                    .unwrap()
            );
        }
        let registry = Registry::load(Arc::clone(&storage), Arc::new(TestClock::new(NOON_MS, 0)))
            .await
            .unwrap();
        let memory_only = TestToken::generate();
        let mut row = registry.by_id(listed).unwrap().row;
        row.id = 999;
        row.token_hash = memory_only.hash().0;
        let guard = registry.write().await;
        registry.publish(&guard, |map| {
            map.insert(
                memory_only.hash(),
                Entry {
                    row,
                    day_start_ms: MIDNIGHT_MS,
                    tokens_today: 0,
                },
            );
        });
        drop(guard);
        let ops = StorageCleanupOps::new(Arc::clone(&storage), Arc::new(|| false))
            .with_assist(Arc::clone(&registry));

        let stats = ops.prune_assist(i64::MAX).await.unwrap().unwrap();

        assert_eq!(stats.assistant_ids, [first, last]);
        assert!(registry.lookup(&first_token.hash()).is_none(), "pruned");
        assert!(registry.lookup(&last_token.hash()).is_none(), "pruned");
        assert!(
            registry.lookup(&used_token.hash()).is_some(),
            "removed, but its entry keeps it"
        );
        assert!(
            registry.lookup(&listed_token.hash()).is_some(),
            "on the list"
        );
        assert!(
            registry.lookup(&memory_only.hash()).is_some(),
            "the map drops only the ids the prune returned"
        );
    }

    #[tokio::test]
    async fn the_production_prune_skips_when_the_load_fails() {
        use crate::assist::clock::TestClock;
        use crate::assist::registry::Registry;
        use crate::assist::testing::{self, ALL, DAY_MS, NOON_MS};

        let dir = tempfile::tempdir().unwrap();
        let storage = testing::open_storage(dir.path()).await;
        storage.set_config("retention_days", "1").await.unwrap();
        let (gone, _) = testing::add(&storage, "Gone", NOON_MS - 10 * DAY_MS, ALL).await;
        testing::log_read(&storage, gone, NOON_MS - 3 * DAY_MS, 10).await;
        assert!(
            storage
                .remove_assistant(gone, NOON_MS - 2 * DAY_MS)
                .await
                .unwrap()
        );
        let db = rusqlite::Connection::open(dir.path().join("chronicle.db")).unwrap();
        db.execute_batch("ALTER TABLE assistants RENAME TO assistants_hidden")
            .unwrap();
        let registry =
            Registry::open(Arc::clone(&storage), Arc::new(TestClock::new(NOON_MS, 0))).await;
        assert!(!registry.is_loaded());
        db.execute_batch("ALTER TABLE assistants_hidden RENAME TO assistants")
            .unwrap();
        let ops =
            StorageCleanupOps::new(Arc::clone(&storage), Arc::new(|| false)).with_assist(registry);

        let stats = ops.prune_assist(i64::MAX).await.unwrap();

        assert_eq!(stats, None, "nothing ran");
        let entries = storage.read_log_page(Some(gone), None, 200).await.unwrap();
        assert_eq!(entries.len(), 1, "the old entry stays");
        assert_eq!(
            storage.load_assistants().await.unwrap().len(),
            1,
            "the removed row stays"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn the_loop_passes_a_fresh_reading_to_each_run() {
        let ops = Arc::new(FakeOps::new());
        let cancel = CancellationToken::new();
        let task = tokio::spawn(run_cleanup_loop(Arc::clone(&ops), cancel.clone()));

        tokio::time::sleep(CLEANUP_START_DELAY + CLEANUP_PERIOD + Duration::from_secs(1)).await;
        cancel.cancel();
        task.await.unwrap().unwrap();

        let readings = ops.readings.lock().unwrap().clone();
        assert_eq!(readings.len(), 2);
        assert!(readings[1].mono_ms > readings[0].mono_ms);
    }

    #[tokio::test(start_paused = true)]
    async fn the_checkpoint_loop_refreshes_every_hour() {
        let ops = Arc::new(FakeOps::new());
        let cancel = CancellationToken::new();
        let task = tokio::spawn(run_checkpoint_loop(Arc::clone(&ops), cancel.clone()));

        tokio::time::sleep(CHECKPOINT_PERIOD - Duration::from_secs(1)).await;
        assert_eq!(ops.refreshes.load(Ordering::SeqCst), 0);
        tokio::time::sleep(CHECKPOINT_PERIOD).await;
        assert_eq!(ops.refreshes.load(Ordering::SeqCst), 1);
        tokio::time::sleep(CHECKPOINT_PERIOD).await;
        assert_eq!(ops.refreshes.load(Ordering::SeqCst), 2);

        cancel.cancel();
        task.await.unwrap();
        assert_eq!(ops.refreshes.load(Ordering::SeqCst), 2);
    }

    #[tokio::test(start_paused = true)]
    async fn an_orderly_shutdown_refreshes_once() {
        let ops = Arc::new(FakeOps::new());
        let cancel = CancellationToken::new();
        let task = tokio::spawn(run_cleanup_loop(Arc::clone(&ops), cancel.clone()));

        tokio::time::sleep(Duration::from_secs(10)).await;
        cancel.cancel();
        task.await.unwrap().unwrap();

        assert_eq!(ops.refreshes.load(Ordering::SeqCst), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn a_run_without_trusted_time_skips_the_prune() {
        let ops = Arc::new(FakeOps {
            trusted_now: None,
            ..FakeOps::new()
        });
        let cancel = CancellationToken::new();
        let task = tokio::spawn(run_cleanup_loop(Arc::clone(&ops), cancel.clone()));

        tokio::time::sleep(CLEANUP_START_DELAY + Duration::from_secs(1)).await;
        assert_eq!(ops.run_count(), 1);
        assert_eq!(ops.prunes.load(Ordering::SeqCst), 0);

        cancel.cancel();
        task.await.unwrap().unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn the_prune_gets_the_runs_trusted_time() {
        let ops = Arc::new(FakeOps {
            trusted_now: Some(NOW - 1_000),
            ..FakeOps::new()
        });
        let cancel = CancellationToken::new();
        let task = tokio::spawn(run_cleanup_loop(Arc::clone(&ops), cancel.clone()));

        tokio::time::sleep(CLEANUP_START_DELAY + Duration::from_secs(1)).await;
        assert_eq!(*ops.prune_args.lock().unwrap(), [NOW - 1_000]);

        cancel.cancel();
        task.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn the_production_prune_measures_from_the_trusted_time() {
        use crate::assist::clock::TestClock;
        use crate::assist::registry::Registry;
        use crate::assist::testing::{self, ALL, DAY_MS, NOON_MS};

        let dir = tempfile::tempdir().unwrap();
        let storage = testing::open_storage(dir.path()).await;
        storage.set_config("retention_days", "30").await.unwrap();
        let (id, _token) = testing::add(&storage, "Reader", NOON_MS - 50 * DAY_MS, ALL).await;
        testing::log_read(&storage, id, NOON_MS - 40 * DAY_MS, 10).await;
        testing::log_read(&storage, id, NOON_MS - 31 * DAY_MS, 10).await;
        let registry = Registry::load(Arc::clone(&storage), Arc::new(TestClock::new(NOON_MS, 0)))
            .await
            .unwrap();
        let ops =
            StorageCleanupOps::new(Arc::clone(&storage), Arc::new(|| false)).with_assist(registry);

        let stats = ops
            .prune_assist(NOON_MS - 2 * DAY_MS)
            .await
            .unwrap()
            .unwrap();

        assert_eq!(
            stats.entries, 1,
            "only the entry past 30 days of trusted time"
        );
    }
}
