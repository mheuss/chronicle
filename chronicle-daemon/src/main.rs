mod assist;
mod capture_runtime;
mod capture_supervisor;
mod child_process;
mod clock_reading;
mod drop_reporter;
#[cfg(debug_assertions)]
mod fault_hook;
mod instance_lock;
mod ipc_handler;
mod limited_log;
mod logging;
mod loop_watchdog;
mod media_presence;
mod mic_gate;
mod ocr_worker;
mod peer_auth;
mod permission_gate;
mod permission_monitor;
mod permissions;
mod pipeline;
mod poison_exit_record;
mod power;
mod provisioning;
mod qos;
mod retention_task;
mod session_lock;
mod settings;
mod span_recorder;
mod stall_watch;
#[cfg(test)]
mod test_log;

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::time::{Duration, Instant};

use anyhow::Result;
use arc_swap::ArcSwap;
use chronicle_audio::{AudioConfig, AudioPipeline};
use chronicle_ipc::{CancellationToken, IpcServer};
use chronicle_storage::{APP_GROUP_ID, Storage, StorageConfig};
use objc2_foundation::{NSFileManager, NSString};

use crate::capture_supervisor::{
    CaptureSupervisor, Gates, ReconcileOutcome, RetryStep, StartRetry, capture_phase,
};
use crate::loop_watchdog::LoopArm;
use crate::stall_watch::StallCheck;

/// Read the configured retention for the status snapshot.
///
/// A failed query is a database fault, not a verdict on the setting. `previous`
/// is what the caller already published, if anything: the refresher passes its
/// last snapshot, boot passes `None` because nothing came before it. Boot
/// therefore reports `None`, which the wire carries as "unknown" and the UI
/// renders as "Unavailable". Inventing a day count here would be a claim about
/// the user's configuration made because a query failed — the defect this
/// ticket removes, on the error path.
///
/// The unparseable-value warning that `parse_retention_days` used to log here
/// every 30 seconds now fires at most once per cleanup run, in
/// `chronicle-storage`. The first run is no sooner than `CLEANUP_START_DELAY`
/// after boot, so a daemon that lives under three minutes never mentions a
/// corrupt setting at all.
async fn retention_for_snapshot(
    storage: &Storage,
    previous: Option<chronicle_ipc::Retention>,
    limit: &crate::limited_log::LimitedLog,
) -> Option<chronicle_ipc::Retention> {
    match storage.retention().await {
        Ok(r) => {
            limit.recovered(format_args!("status: retention_days reads again"));
            Some(r)
        }
        Err(e) => match previous {
            Some(known) => {
                limit.failed(
                    log::Level::Warn,
                    format_args!(
                        "status: reading retention_days failed, keeping the last \
                         known value ({known:?}): {}",
                        e.for_log()
                    ),
                );
                Some(known)
            }
            None => {
                limit.failed(
                    log::Level::Warn,
                    format_args!(
                        "status: reading retention_days failed with no previous \
                         value; reporting it as unknown: {}",
                        e.for_log()
                    ),
                );
                None
            }
        },
    }
}

/// Limiters for the 30 s status refresh (ADR-029).
struct StatusLogs {
    refresh: crate::limited_log::LimitedLog,
    retention: crate::limited_log::LimitedLog,
    backlog: crate::limited_log::LimitedLog,
}

impl Default for StatusLogs {
    fn default() -> Self {
        Self {
            refresh: crate::limited_log::LimitedLog::new(module_path!()),
            retention: crate::limited_log::LimitedLog::new(module_path!()),
            backlog: crate::limited_log::LimitedLog::new(module_path!()),
        }
    }
}

/// Run the startup orphan sweep, then refresh the storage status every 30 s
/// until `cancel`.
///
/// The sweep goes first, so the first walk in this task already sees what it
/// deleted and the two never read the disk at once.
#[allow(
    clippy::disallowed_macros,
    reason = "the orphan sweep's result, once per start"
)]
async fn sweep_then_refresh_status(
    storage: Arc<Storage>,
    snapshot: Arc<ArcSwap<ipc_handler::StorageStatusSnapshot>>,
    retention_lock: Arc<tokio::sync::Mutex<()>>,
    cancel: CancellationToken,
) {
    let started = std::time::Instant::now();
    match storage
        .sweep_orphans(
            cancellation_stop_signal(&cancel),
            crate::clock_reading::read(),
        )
        .await
    {
        Ok(stats) if cancel.is_cancelled() => log::info!(
            "Shutdown came during the startup orphan sweep. It freed {} bytes",
            stats.bytes_freed
        ),
        Ok(stats) => log::info!(
            "Startup orphan sweep took {:.1} s and freed {} bytes",
            started.elapsed().as_secs_f64(),
            stats.bytes_freed
        ),
        Err(e) => log::error!("Startup orphan sweep failed: {e}"),
    }

    let logs = StatusLogs::default();
    let mut ticker = tokio::time::interval(Duration::from_secs(30));
    loop {
        tokio::select! {
            // So a shutdown during the sweep doesn't start a walk.
            biased;
            _ = cancel.cancelled() => break,
            _ = ticker.tick() => refresh_storage_status(&storage, &snapshot, &retention_lock, &logs).await,
        }
    }
}

/// The boot snapshot. The disk use is the total saved by an earlier run, and
/// the refresher corrects it. With none saved, or a saved 0, this walks the
/// media folders once. The backlog is left out: capture starts after this, so
/// the first refresh reads it instead (CHR-73).
#[expect(clippy::disallowed_macros, reason = "once per start")]
async fn prime_storage_status(storage: &Storage) -> ipc_handler::StorageStatusSnapshot {
    let retention_log = crate::limited_log::LimitedLog::new(module_path!());
    match storage.status().await {
        Ok(s) => ipc_handler::StorageStatusSnapshot {
            db_size_bytes: s.db_size_bytes,
            total_disk_usage_bytes: s.total_disk_usage_bytes,
            screenshot_count: s.screenshot_count,
            audio_segment_count: s.audio_segment_count,
            oldest_entry_ms: s.oldest_entry,
            retention: retention_for_snapshot(storage, None, &retention_log).await,
            transcription_backlog: None,
        },
        Err(e) => {
            // `status()` failing says nothing about the retention setting,
            // so read it anyway rather than publishing a defaulted 30-day
            // policy the daemon never looked at. The IPC server starts
            // soon after, so a Status landing in this window would
            // otherwise be served that claim for up to one refresh period.
            log::warn!("initial storage status read failed: {e}");
            ipc_handler::StorageStatusSnapshot {
                retention: retention_for_snapshot(storage, None, &retention_log).await,
                ..Default::default()
            }
        }
    }
}

/// Takes the first clock assessment before capture starts, while the newest
/// stored stamp still predates this start. Keeps it when the clock read
/// succeeds, and saves it when a period is set and no usable state is saved
/// (ADR-032). On failure the first cleanup run assesses instead.
#[expect(clippy::disallowed_macros, reason = "once per start")]
async fn seed_clock_state(storage: &Storage) {
    if let Err(e) = storage.seed_clock_state(clock_reading::read()).await {
        log::error!("cleanup: the clock state could not be seeded: {e}");
    }
}

/// Correct the disk use if it is stale, then publish a fresh snapshot.
async fn refresh_storage_status(
    storage: &Storage,
    snapshot: &ArcSwap<ipc_handler::StorageStatusSnapshot>,
    retention_lock: &tokio::sync::Mutex<()>,
    logs: &StatusLogs,
) {
    storage.refresh_media_total().await;
    let backlog = read_backlog(storage, &logs.backlog).await;
    match storage.status().await {
        Ok(s) => {
            logs.refresh
                .recovered(format_args!("storage status refreshes again"));
            publish_storage_status(
                storage,
                snapshot,
                retention_lock,
                s,
                backlog,
                &logs.retention,
            )
            .await
        }
        Err(e) => {
            logs.refresh.failed(
                log::Level::Warn,
                format_args!("storage status refresh failed: {}", e.for_log()),
            );
            publish_backlog(snapshot, retention_lock, backlog).await
        }
    }
}

/// The transcription backlog, or `None` when the read failed.
async fn read_backlog(
    storage: &Storage,
    log: &crate::limited_log::LimitedLog,
) -> Option<chronicle_storage::PendingAudio> {
    match storage.transcription_backlog().await {
        Ok(backlog) => {
            log.recovered(format_args!("the transcription backlog reads again"));
            Some(backlog)
        }
        Err(e) => {
            log.failed(
                log::Level::Warn,
                format_args!("transcription backlog read failed: {}", e.for_log()),
            );
            None
        }
    }
}

/// Store `backlog` and leave every other field as it is.
async fn publish_backlog(
    snapshot: &ArcSwap<ipc_handler::StorageStatusSnapshot>,
    retention_lock: &tokio::sync::Mutex<()>,
    backlog: Option<chronicle_storage::PendingAudio>,
) {
    let _held = retention_lock.lock().await;
    let mut next = (**snapshot.load()).clone();
    next.transcription_backlog = backlog;
    snapshot.store(Arc::new(next));
}

/// Publish a refreshed storage snapshot.
///
/// `retention_lock` is held while the setting is read and published, so this
/// can't put an old period back over a change that holds the same lock. Take
/// `s` before calling, because `Storage::status` counts every row.
async fn publish_storage_status(
    storage: &Storage,
    snapshot: &ArcSwap<ipc_handler::StorageStatusSnapshot>,
    retention_lock: &tokio::sync::Mutex<()>,
    s: chronicle_storage::StorageStatus,
    backlog: Option<chronicle_storage::PendingAudio>,
    retention_log: &crate::limited_log::LimitedLog,
) {
    let _held = retention_lock.lock().await;
    // Fall back to what is already published rather than to the default: a
    // transient read failure must not flip a configured 90 to 30 and back on
    // the next tick.
    let previous = snapshot.load().retention;
    let retention = retention_for_snapshot(storage, previous, retention_log).await;
    snapshot.store(Arc::new(ipc_handler::StorageStatusSnapshot {
        db_size_bytes: s.db_size_bytes,
        total_disk_usage_bytes: s.total_disk_usage_bytes,
        screenshot_count: s.screenshot_count,
        audio_segment_count: s.audio_segment_count,
        oldest_entry_ms: s.oldest_entry,
        retention,
        transcription_backlog: backlog,
    }));
}

/// Detached one-shot: after `delay`, nudge the event loop to re-run
/// reconcile. Not cancelled on recovery. The nudge carries the generation it
/// was armed in, and the retry arm drops a stale one.
fn spawn_start_retry(tx: tokio::sync::mpsc::Sender<u64>, delay: Duration, generation: u64) {
    tokio::spawn(async move {
        tokio::time::sleep(delay).await;
        let _ = tx.send(generation).await;
    });
}

/// A nudge acts only if it is the most recently scheduled one.
fn retry_is_current(generation: u64, start_retry: &StartRetry) -> bool {
    generation == start_retry.generation()
}

const POISON_EXIT_GRACE: std::time::Duration = std::time::Duration::from_secs(15);

/// Shutdown wait for an in-flight provision in any phase but downloading.
const LAND_GRACE: Duration = Duration::from_secs(5);

/// Shutdown wait for the transcription queue to drain before
/// `stop_transcription` is raised.
const DRAIN_GRACE: Duration = Duration::from_secs(5);

/// How long shutdown waits on the retention cleanup task before it logs a
/// warning. Expiry stops nothing.
///
/// Four times a measured batch (NFR-3), rounded up to a whole hundred: eight
/// runs per table of 500 rows (`CLEANUP_BATCH_SIZE`) spanned 29-49 ms idle
/// and 131 ms under load, so 4 x 131.2 = 524.8, rounded up to 600 ms. Sized
/// to the loaded figure, because a machine shutting down is often a busy
/// one. A stop can also wait out one pause between batches, which still fits.
///
/// Do not raise this to silence the "cleanup still running" warning. No
/// value here bounds anything: `busy_timeout` is 5000 ms
/// (`crates/storage/src/schema.rs`), so a batch waiting for the lock can outlast
/// any grace, and the timeout arm re-awaits to completion either way. After
/// the last batch, the task also writes one clock checkpoint refresh.
const CLEANUP_GRACE: Duration = Duration::from_millis(600);

/// How long shutdown waits for the last capture spans to be stored.
const SPAN_GRACE: Duration = Duration::from_secs(2);

/// launchd's `ExitTimeOut` for the daemon's agent: SIGKILL follows SIGTERM by
/// this much. `exit_timeout_matches_the_launch_agent_plist` keeps it equal to
/// the plist.
const EXIT_TIMEOUT: Duration = Duration::from_secs(30);

/// The shutdown waits that have a grace period. Each shutdown deadline must
/// exceed their sum (CHR-198).
const GRACE_FLOOR_MS: u128 = LAND_GRACE.as_millis()
    + capture_runtime::STOP_JOIN_LIMIT.as_millis()
    + DRAIN_GRACE.as_millis()
    + SPAN_GRACE.as_millis()
    + CLEANUP_GRACE.as_millis();
const _: () = assert!(loop_watchdog::SHUTDOWN_LIMIT.as_millis() > GRACE_FLOOR_MS);
const _: () = assert!(loop_watchdog::SIGNAL_DEADLINE.as_millis() > GRACE_FLOOR_MS);
const _: () = assert!(
    loop_watchdog::SIGNAL_DEADLINE.as_millis() + loop_watchdog::WATCHDOG_POLL.as_millis()
        < EXIT_TIMEOUT.as_millis()
);

/// Exit with code 3 after `grace` if the poisoned shutdown has not finished.
/// A survivor stream can hold an audio sender and block `audio_pipeline.stop()`.
fn spawn_poison_exit_watchdog(grace: std::time::Duration) {
    spawn_exit_watchdog(grace, 3);
}

/// The supervisor's stop-poisoned hook. It records the poison exit before the
/// watchdog starts. A shutdown the watchdog cuts short still counts.
fn stop_poisoned_hook(
    sink: Arc<dyn poison_exit_record::PoisonExitSink>,
    spawn_watchdog: impl Fn() + Send + Sync + 'static,
) -> impl Fn() + Send + Sync + 'static {
    move || {
        sink.record(poison_exit_record::PoisonReason::StopPoisoned);
        spawn_watchdog();
    }
}

/// Exit with `code` after `grace` if the shutdown has not finished.
#[allow(
    clippy::disallowed_macros,
    reason = "once, if the watchdog can't start"
)]
fn spawn_exit_watchdog(grace: std::time::Duration, code: u8) {
    let spawned = std::thread::Builder::new()
        .name("exit-watchdog".into())
        .spawn(move || {
            std::thread::sleep(grace);
            logging::fatal_direct(&format!(
                "shutdown did not finish within {}s; exiting with code {code}",
                grace.as_secs()
            ));
            std::process::exit(i32::from(code));
        });
    if let Err(e) = spawned {
        log::error!("exit watchdog failed to start: {e}");
    }
}

/// Awaits the boot model load, then ends the `Boot` entry and starts the
/// stall check, so the watchdog covers the boot reconcile through
/// `provisioning::boot` and the setup before the event loop's first arm.
async fn finish_boot<T>(
    beacon: &loop_watchdog::LoopBeacon,
    boot_entry: loop_watchdog::ArmGuard<'_>,
    load: impl std::future::Future<Output = T>,
) -> T {
    let out = load.await;
    drop(boot_entry);
    beacon.boot_done();
    out
}

/// The code the post-loop exit watchdog exits with, if one is needed. A
/// poisoned engine can leave a stream running that blocks the shutdown below.
/// A failed start after a grant exits with code 4 under the same bound. A
/// stopped monitor or OCR loop leaves the engine healthy. The normal teardown
/// stops capture, and no watchdog is armed.
fn exit_watchdog_code(loop_poisoned: bool, loop_exit: Option<u8>) -> Option<u8> {
    if loop_poisoned { Some(3) } else { loop_exit }
}

/// A [`StopSignal`](chronicle_storage::StopSignal) that is true once `cancel`
/// has been cancelled.
///
/// Reads the daemon's own token rather than a second flag, so `cancel.cancel()`
/// stays the only shutdown signal and there is no store-before-cancel ordering
/// to get right. Cleanup calls it at batch boundaries. The orphan sweep calls it
/// for every row, file and delete. `is_cancelled()` takes a mutex, which is cheap
/// at that rate and a happens-before edge against `cancel()`.
fn cancellation_stop_signal(
    cancel: &chronicle_ipc::CancellationToken,
) -> chronicle_storage::StopSignal {
    let cancel = cancel.clone();
    std::sync::Arc::new(move || cancel.is_cancelled())
}

/// Wait for the retention cleanup task, bounded by `grace`, and report whether
/// it failed.
///
/// The handle is borrowed. `tokio::time::timeout` consumes what it is given,
/// and a consumed `JoinHandle` detaches the task — runtime drop then destroys
/// its future without polling it while the blocking pool still waits out the
/// batch. See docs/development/tokio-shutdown.md.
///
/// `grace` is not a bound on how long a batch takes — it is the point at which
/// we stop waiting quietly and say so.
///
/// Assumes the caller has already raised the task's stop signal. Called
/// without that, the post-grace wait runs out the whole remaining run rather
/// than the batch it is already on.
#[allow(
    clippy::disallowed_macros,
    reason = "once per cleanup task end, at shutdown"
)]
async fn join_cleanup_task(
    mut handle: tokio::task::JoinHandle<Result<(), chronicle_storage::StorageError>>,
    grace: std::time::Duration,
) -> bool {
    fn report(
        res: Result<Result<(), chronicle_storage::StorageError>, tokio::task::JoinError>,
    ) -> bool {
        match res {
            Ok(Ok(())) => false,
            Ok(Err(e)) => {
                log::error!("retention cleanup task failed: {e}");
                true
            }
            Err(e) => {
                log::error!("retention cleanup task panicked: {e}");
                true
            }
        }
    }

    match tokio::time::timeout(grace, &mut handle).await {
        Ok(res) => report(res),
        Err(_) => {
            // Not necessarily a batch: a run blocked in `pool.get()` waits
            // r2d2's 30s default, which alone uses up the launch agent's 30s
            // ExitTimeOut.
            log::warn!("cleanup still running after {grace:?}; waiting for it to finish");
            // Re-await ONLY here. Polling a `JoinHandle` after it has returned
            // `Ready` is a contract violation.
            report(handle.await)
        }
    }
}

/// Wait up to `grace` for the span writer, and report whether it panicked. When
/// the time is up, updates that are still queued are dropped. A write that is
/// running goes on in the blocking pool and holds up the runtime's teardown. The
/// loop watchdog ends the process if it never returns.
#[allow(clippy::disallowed_macros, reason = "once, at shutdown")]
async fn join_span_writer(mut handle: tokio::task::JoinHandle<()>, grace: Duration) -> bool {
    match tokio::time::timeout(grace, &mut handle).await {
        Ok(Ok(())) => false,
        Ok(Err(e)) => {
            log::error!("span writer failed: {e}");
            true
        }
        Err(_) => {
            log::warn!("the last capture spans were not stored within {grace:?}");
            handle.abort();
            false
        }
    }
}

/// Handle a completed provision: persist the variant that just started
/// serving (AD-10, "persist on success").
///
/// **Called from the event loop, and once more from the shutdown drain after
/// that loop has exited** — never concurrently, which is the correctness
/// requirement here rather than a style choice. Every settings writer shares
/// one fixed temp path (`settings.tmp`) — see the single-writer note at
/// the mic arm below — so strict serialization is the only thing making that
/// safe. Two truly concurrent callers would surface a lost race as
/// `AlreadyExists`, and worse, the loser's cleanup can delete the winner's
/// temp file and break its rename. The drain is safe because `run` is
/// single-threaded past the loop and no other writer can still be running.
/// Extracted as a free function purely so it stays unit-testable.
///
/// A failed persist is surfaced, never swallowed: the swap already happened
/// and the UI is now reporting the new variant as active, so a silent failure
/// here means the daemon quietly reverts on next start — exactly the
/// divergence AD-10 exists to prevent.
#[allow(
    clippy::disallowed_macros,
    reason = "one line per model provisioning event"
)]
fn handle_provision_event(base_dir: &std::path::Path, evt: provisioning::ProvisionEvent) {
    match evt {
        provisioning::ProvisionEvent::Ready { variant } => {
            match settings::write_whisper_model(base_dir, variant) {
                Ok(()) => {
                    log::info!("whisper model '{variant}' provisioned; setting persisted")
                }
                // The io::Error from the settings read or write carries no
                // path, so name the directory — otherwise an operator gets
                // "No space left on device" twice with nothing saying which
                // file.
                Err(e) => log::error!(
                    "whisper model '{variant}' is serving, but persisting the setting \
                     under {} failed: {e} — the daemon will fall back to the previous \
                     variant on next start",
                    base_dir.display()
                ),
            }
        }
    }
}

/// Decide and start one model switch. Returns the accept/reject answer the
/// caller must reply with, plus the spawned task when one was started.
///
/// **Sync on purpose.** AD-9 says the reply must not wait on the download or
/// the load, and a `fn` returning a `JoinHandle` cannot await the provision
/// *inside this helper* — which is exactly where the slip would otherwise go
/// unnoticed. It does not make the property airtight: the caller can still
/// await the handle it gets back, and no test here would catch that.
/// Extracted from the event-loop arm because no handler-level test can reach
/// that arm — the handler tests supply their own fake loop, so an `await`
/// there would stall the real event loop for the length of a download with
/// the whole suite still green.
#[allow(clippy::disallowed_macros, reason = "one line per user model command")]
fn begin_model_switch(
    provisioner: &Arc<provisioning::ProvisionerContext>,
    variant: chronicle_transcription::ModelVariant,
    still_waiting: &std::sync::atomic::AtomicBool,
    evt_tx: &tokio::sync::mpsc::Sender<provisioning::ProvisionEvent>,
) -> (bool, Option<tokio::task::JoinHandle<()>>) {
    // Checked BEFORE `try_begin`, which is the whole point: `try_begin`
    // commits the entering state and takes the slot synchronously, so a check
    // after it would need a rollback path with no snapshot to roll back to.
    //
    // The requester is gone when the handler's 20s timeout fired — reachable
    // whenever the event loop is tied up by a slow pause/resume or a power
    // reconcile. It has already answered `ok: false`. Starting the download
    // and the engine swap now would do work nobody asked for, report it
    // nowhere, and on success persist a variant the user was told was
    // refused.
    //
    // The residual race — the handler giving up in the microseconds between
    // this load and the send below — leaves the old behaviour, but the window
    // shrinks from twenty seconds to the width of a CAS.
    if !still_waiting.load(std::sync::atomic::Ordering::Acquire) {
        log::warn!(
            "dropping model command for {variant}: the requester stopped waiting \
             and was already told it was rejected"
        );
        return (false, None);
    }
    if !provisioner.try_begin(variant) {
        return (false, None);
    }
    let ctx = Arc::clone(provisioner);
    let evt_tx = evt_tx.clone();
    (
        true,
        Some(tokio::spawn(
            async move { ctx.provision(variant, evt_tx).await },
        )),
    )
}

/// Arm or clear the start-retry schedule from a reconcile outcome (CHR-136):
/// `StartFailed` arms the next backoff or fallback step; every other outcome
/// ends the incident and restores the schedule.
#[allow(
    clippy::disallowed_macros,
    reason = "one line per capture start retry, paced by the retry back-off"
)]
fn note_reconcile_outcome(
    outcome: &ReconcileOutcome,
    start_retry: &mut StartRetry,
    retry_tx: &tokio::sync::mpsc::Sender<u64>,
) {
    match outcome {
        ReconcileOutcome::StartFailed { .. } => {
            let step = start_retry.arm();
            match step {
                RetryStep::Backoff(delay) => log::warn!(
                    "capture start failed; retrying in {}s (attempt {}/{})",
                    delay.as_secs(),
                    start_retry.attempt(),
                    StartRetry::MAX_ATTEMPTS,
                ),
                RetryStep::Fallback { entered: true } => log::info!(
                    "capture start retries exhausted; retrying every {}s",
                    StartRetry::FALLBACK_DELAY.as_secs(),
                ),
                RetryStep::Fallback { entered: false } => {
                    log::debug!("capture start failed; fallback retry scheduled")
                }
            }
            spawn_start_retry(retry_tx.clone(), step.delay(), start_retry.generation());
        }
        _ => start_retry.reset(),
    }
}

#[derive(Debug, PartialEq, Eq)]
enum BootDisposition {
    Continue,
    Exit,
}

/// A poisoned outcome exits at any time. A stream may still be running, and
/// only a fresh process ends it (ADR-034). Every other outcome arms or resets
/// the start retry.
fn route_reconcile_outcome(
    outcome: &ReconcileOutcome,
    start_retry: &mut StartRetry,
    retry_tx: &tokio::sync::mpsc::Sender<u64>,
    sink: &dyn poison_exit_record::PoisonExitSink,
) -> BootDisposition {
    let reason = match outcome {
        ReconcileOutcome::StopPoisoned => Some(poison_exit_record::PoisonReason::StopPoisoned),
        ReconcileOutcome::StartFailed {
            partial_teardown: true,
        } => Some(poison_exit_record::PoisonReason::StartPoisoned),
        _ => None,
    };
    if let Some(reason) = reason {
        sink.record(reason);
        return BootDisposition::Exit;
    }
    note_reconcile_outcome(outcome, start_retry, retry_tx);
    BootDisposition::Continue
}

/// What a stream-failure arm does after `on_stream_failed`: publish the new
/// gates, then route the outcome.
fn finish_stream_failure(
    outcome: &ReconcileOutcome,
    gates: crate::capture_supervisor::Gates,
    mode_tx: &tokio::sync::watch::Sender<permission_gate::MonitorState>,
    mic_generation: u64,
    start_retry: &mut StartRetry,
    retry_tx: &tokio::sync::mpsc::Sender<u64>,
    sink: &dyn poison_exit_record::PoisonExitSink,
) -> BootDisposition {
    permission_gate::publish_state(mode_tx, gates, mic_generation);
    route_reconcile_outcome(outcome, start_retry, retry_tx, sink)
}

/// How often a locked screen's state is re-read, to catch a missed unlock post.
const LOCK_RECHECK_PERIOD: Duration = Duration::from_secs(60);

fn lock_recheck_interval() -> tokio::time::Interval {
    let mut tick = tokio::time::interval_at(
        tokio::time::Instant::now() + LOCK_RECHECK_PERIOD,
        LOCK_RECHECK_PERIOD,
    );
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    tick
}

/// The next recheck tick while the screen is locked. Never resolves while unlocked.
async fn lock_recheck_due(locked: bool, tick: &mut tokio::time::Interval) {
    if locked {
        tick.tick().await;
    } else {
        std::future::pending::<()>().await;
    }
}

/// The recheck arm's test. A screen recorded as locked that now reads
/// unlocked is an unlock nothing has acted on yet.
#[allow(
    clippy::disallowed_macros,
    reason = "one line per unlock that the 60 s re-read finds"
)]
fn recheck_finds_unlock<M>(supervisor: &mut CaptureSupervisor<'_, M>) -> bool
where
    M: crate::pipeline::sinks::AppMetadataProvider + 'static + ?Sized,
{
    if !(supervisor.refresh_lock() && !supervisor.gates().screen_locked) {
        return false;
    }
    log::warn!("screen unlock found by the 60 s re-read");
    true
}

/// The next lock or unlock post. Never resolves without a watcher.
async fn next_lock_post(watcher: Option<&session_lock::SessionLockWatcher>) -> std::io::Result<()> {
    match watcher {
        Some(w) => w.changed().await,
        None => std::future::pending().await,
    }
}

/// The tail the power, capture-command, lock and lock-recheck arms share.
/// The lock is read before the first publish, so the monitor sees a lock
/// change this reconcile acts on.
#[allow(clippy::too_many_arguments)]
async fn reconcile_after_gate_change<'a, M>(
    supervisor: &mut CaptureSupervisor<'a, M>,
    audio: &'a AudioPipeline,
    mode_tx: &tokio::sync::watch::Sender<permission_gate::MonitorState>,
    mic_generation: &mut u64,
    start_retry: &mut StartRetry,
    retry_tx: &tokio::sync::mpsc::Sender<u64>,
    sink: &dyn poison_exit_record::PoisonExitSink,
) -> BootDisposition
where
    M: crate::pipeline::sinks::AppMetadataProvider + 'static + ?Sized,
{
    supervisor.refresh_lock();
    let gates = supervisor.gates();
    let outcome = permission_gate::publish_then_reconcile(
        mode_tx,
        gates,
        *mic_generation,
        supervisor.reconcile(audio),
    )
    .await;
    if permission_gate::start_decides_mic(&outcome) {
        *mic_generation += 1;
    }
    permission_gate::publish_state(mode_tx, supervisor.gates(), *mic_generation);
    route_reconcile_outcome(&outcome, start_retry, retry_tx, sink)
}

/// The lock arm's work for one drained wake. A post that leaves the lock
/// state unchanged runs no reconcile, so a repeated post logs no reconcile line.
/// Any reconcile that already saw the change published it afterwards.
#[allow(clippy::too_many_arguments)]
async fn handle_lock_post<'a, M>(
    supervisor: &mut CaptureSupervisor<'a, M>,
    audio: &'a AudioPipeline,
    mode_tx: &tokio::sync::watch::Sender<permission_gate::MonitorState>,
    mic_generation: &mut u64,
    start_retry: &mut StartRetry,
    retry_tx: &tokio::sync::mpsc::Sender<u64>,
    sink: &dyn poison_exit_record::PoisonExitSink,
    lock_recheck: &mut tokio::time::Interval,
) -> BootDisposition
where
    M: crate::pipeline::sinks::AppMetadataProvider + 'static + ?Sized,
{
    if !supervisor.refresh_lock() {
        return BootDisposition::Continue;
    }
    if supervisor.gates().screen_locked {
        lock_recheck.reset();
    }
    reconcile_after_gate_change(
        supervisor,
        audio,
        mode_tx,
        mic_generation,
        start_retry,
        retry_tx,
        sink,
    )
    .await
}

/// What the stop arm does with one stream stop notice.
#[derive(Debug, PartialEq, Eq)]
enum StopTriage {
    /// The notice moved its engine from Running to Failed.
    Act(chronicle_capture::StopCause),
    /// The engine was already stopping, idle, poisoned or failed.
    Ignore,
}

fn triage_stop_notice(won_cas: bool, is_stream_domain: bool, code: isize) -> StopTriage {
    if won_cas {
        StopTriage::Act(chronicle_capture::stop_cause(is_stream_domain, code))
    } else {
        StopTriage::Ignore
    }
}

/// The filter applied when `RUST_LOG` is unset.
///
/// `chronicle` is a prefix match, not a crate name — `env_filter` compares with
/// `target.starts_with(directive)` — so one directive covers every current and
/// future `chronicle_*` crate while dependencies stay at `warn`.
///
/// Named rather than inlined so a test can pin it. A logger cannot be installed
/// twice in a process, but the filter string handed to `logging::init` can be
/// tested.
const DEFAULT_LOG_FILTER: &str = "warn,chronicle=info";

/// What `run_main` does with the instance-lock result.
#[derive(Debug)]
enum Startup {
    Run(instance_lock::InstanceLock),
    AlreadyRunning(std::path::PathBuf),
}

/// Darwin's `sockaddr_un.sun_path` holds 104 bytes, including the trailing NUL.
const MAX_SOCKET_PATH_BYTES: usize = 103;

const SOCKET_NAME: &str = "ipc.sock";

/// [`SOCKET_NAME`] under `base_dir`. A longer path would fail only at `bind`,
/// after the preflight and storage open, and without naming the limit.
/// `assist.sock` checks its own length when it starts, and a path too long for
/// it leaves only that socket closed.
fn checked_socket_path(base_dir: &std::path::Path) -> Result<std::path::PathBuf> {
    let path = base_dir.join(SOCKET_NAME);
    let len = path.as_os_str().len();
    anyhow::ensure!(
        len <= MAX_SOCKET_PATH_BYTES,
        "socket path {} is {len} bytes, over the {MAX_SOCKET_PATH_BYTES}-byte limit",
        path.display()
    );
    Ok(path)
}

/// `AlreadyRunning` is a clean exit. Under launchd's
/// `KeepAlive{SuccessfulExit=false}` a non-zero exit would respawn the agent
/// every `ThrottleInterval` while another daemon holds the lock.
fn startup(
    acquired: std::result::Result<instance_lock::InstanceLock, instance_lock::InstanceLockError>,
) -> Result<Startup> {
    match acquired {
        Ok(lock) => Ok(Startup::Run(lock)),
        Err(instance_lock::InstanceLockError::AlreadyRunning(path)) => {
            Ok(Startup::AlreadyRunning(path))
        }
        Err(e) => Err(e.into()),
    }
}

#[allow(clippy::disallowed_macros, reason = "once per start")]
fn main() -> std::process::ExitCode {
    // The permission helper (design §1.3) exits before logging, IPC or capture.
    if let Some(code) = permissions::run_status_command(
        std::env::args_os()
            .skip(1)
            .map(|a| a.to_string_lossy().into_owned()),
        &mut std::io::stdout(),
        permissions::check_microphone,
        permissions::check_screen_recording,
    ) {
        return std::process::ExitCode::from(code);
    }
    if std::env::args_os().skip(1).eq([ocr_worker::WORKER_FLAG]) {
        return std::process::ExitCode::from(ocr_worker::run_worker(ocr_worker::recognize));
    }
    logging::init(DEFAULT_LOG_FILTER);
    chronicle_transcription::install_log_hook();
    log::info!("chronicle-daemon starting");
    std::process::ExitCode::from(exit_code_for(run_main()))
}

/// The first `Status` permissions block, from the boot reads.
fn boot_permissions_snapshot(
    boot: &permissions::BootPermissions,
    at_ms: i64,
) -> chronicle_ipc::PermissionsStats {
    chronicle_ipc::PermissionsStats {
        screen_recording: ipc_handler::wire_permission(boot.screen.into()),
        screen_recording_checked_at_ms: Some(at_ms),
        microphone: ipc_handler::wire_permission(boot.mic),
        microphone_checked_at_ms: Some(at_ms),
    }
}

/// The process exit status for `run_main`'s result.
///
/// | Code | Meaning |
/// |---|---|
/// | 0 | Clean shutdown, or another daemon holds the lock |
/// | 1 | Startup or runtime error |
/// | 3 | Capture start or stop left streams possibly running, or the permission monitor or OCR loop stopped (`process::exit`) |
/// | 4 | Restart for fresh permissions, after the full shutdown (design §4) |
/// | 5 | The loop watchdog ended a process that stopped making progress (`process::exit`, see `loop_watchdog`) |
///
/// The `--permission-status` helper has its own codes, 0 to 2, documented on
/// `permissions::run_status_command`. The OCR worker's are on
/// `ocr_worker::run_worker`.
fn exit_code_for(result: Result<u8>) -> u8 {
    match result {
        Ok(code) => code,
        Err(e) => {
            logging::fatal(&format!("chronicle-daemon failed: {e:#}"));
            1
        }
    }
}

/// Only this call creates the app group container. A `mkdir` of its path fails
/// with EPERM, even with the entitlement. The returned URL is unused. It
/// ignores `HOME`, so the root comes from `data_root`. Without the entitlement
/// the call creates nothing.
fn create_group_container() {
    let group = NSString::from_str(APP_GROUP_ID);
    let _ =
        NSFileManager::defaultManager().containerURLForSecurityApplicationGroupIdentifier(&group);
}

#[allow(clippy::disallowed_macros, reason = "once per start")]
fn run_main() -> Result<u8> {
    let storage_config = StorageConfig::from_env()?;
    create_group_container();
    let lock = match startup(instance_lock::acquire(&storage_config.base_dir))? {
        Startup::Run(lock) => lock,
        Startup::AlreadyRunning(path) => {
            log::warn!(
                "another chronicle-daemon is already running on {}; exiting",
                path.display()
            );
            return Ok(0);
        }
    };
    let socket_path = checked_socket_path(&storage_config.base_dir)?;
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    instance_lock::run_holding(lock, runtime, run(storage_config, socket_path))
}

#[allow(
    clippy::disallowed_macros,
    reason = "startup, shutdown, and one line per main-loop event, paced by the death budget and the retry back-off; the mic tick logs through note_mic_tick, and a new per-tick line here needs LimitedLog"
)]
async fn run(storage_config: StorageConfig, socket_path: std::path::PathBuf) -> Result<u8> {
    // --- Permission preflight ---
    let boot = permissions::preflight();
    let permissions_snapshot = Arc::new(ArcSwap::from_pointee(boot_permissions_snapshot(
        &boot,
        permission_monitor::unix_ms(),
    )));

    // --- Storage ---
    let opening = std::time::Instant::now();
    let storage = Arc::new(Storage::open(storage_config).await?);
    log::info!("Storage opened in {:.1} s", opening.elapsed().as_secs_f64());

    if let Err(e) = storage.wipe_playback_cache().await {
        log::error!("Startup playback cache wipe failed: {e}");
    }

    // --- Assistant list: a failed load leaves it empty, and the daemon runs on ---
    let assist_registry = assist::registry::Registry::open(
        Arc::clone(&storage),
        Arc::new(assist::clock::SystemClock),
    )
    .await;

    // --- Pipeline observability primitives (constructed before IPC server
    // so `DaemonHandler::new` can borrow them). The metadata provider is
    // kept here as well so the `capture_store_loop` spawn can pass it in.
    let counters = crate::pipeline::counters::PipelineCounters::new();
    // Held while `retention_days` is read or changed and the snapshot follows.
    // The boot store below needs no lock, because no other writer exists yet.
    let retention_lock = Arc::new(tokio::sync::Mutex::new(()));
    let storage_status_snapshot = Arc::new(ArcSwap::from_pointee(
        crate::ipc_handler::StorageStatusSnapshot::default(),
    ));

    let metadata_provider = Arc::new(
        crate::pipeline::metadata::CachingAppMetadataProvider::with_default_clock(
            chronicle_capture::get_frontmost_app,
            Duration::from_millis(250),
        ),
    );

    // Prime the storage status snapshot BEFORE the IPC server starts. The
    // refresher task below ticks every 30 s; without this prime, the first
    // `Status` request that lands during boot would see Default zeros.
    storage_status_snapshot.store(Arc::new(prime_storage_status(&storage).await));
    seed_clock_state(&storage).await;

    let cancel = CancellationToken::new();

    // --- Assistant socket: open only while the list holds an assistant ---
    let assist_lock: assist::protocol::LockProbe = Arc::new(session_lock::read);
    let assist_layer = Arc::new(assist::layer::Layer::new(
        Arc::clone(&assist_registry),
        Arc::clone(&assist_lock),
    ));
    let assist_socket = Arc::new(tokio::sync::Mutex::new(assist::socket::AssistSocket::new(
        socket_path.with_file_name(assist::socket::ASSIST_SOCKET_NAME),
        Arc::clone(&assist_registry),
        Arc::new(assist::protocol::AssistProtocol::new(
            Arc::clone(&assist_registry),
            assist_lock,
            Arc::clone(&assist_layer),
        )),
        cancel.clone(),
    )));
    if let Err(e) = assist_socket.lock().await.startup().await {
        let (step, why) = assist::socket::failed_step(&e);
        log::warn!(
            "assist.sock did not open at startup ({step} failed), and the daemon runs on without it: {why}"
        );
    }

    // --- IPC server ---
    // Control channel: the IPC handler forwards mic toggles to the event loop
    // below; the shared atom carries the latest result back for `Status`.
    let (mic_tx, mut mic_rx) = tokio::sync::mpsc::channel::<ipc_handler::MicCommand>(8);
    let mic_state_atom = Arc::new(std::sync::atomic::AtomicU8::new(
        chronicle_ipc::MicState::Off as u8,
    ));
    // Readiness gate: the handler rejects mic toggles until the event loop
    // below starts draining `mic_rx`. Opened just before the loop begins.
    let mic_ready = Arc::new(AtomicBool::new(false));
    // Capture pause/resume control channel. The handler forwards Pause/Resume
    // requests here; the event loop below drains them.
    let (capture_tx, mut capture_rx) = tokio::sync::mpsc::channel::<ipc_handler::CaptureCommand>(8);
    let initial_capture_paused = settings::read_capture_paused(storage.base_dir());
    let capture_paused = Arc::new(AtomicBool::new(initial_capture_paused));
    // Seeded from the persisted pause and the boot read, because the IPC
    // server answers Status before the supervisor exists.
    let capture_phase_mirror = Arc::new(AtomicU8::new(capture_phase(
        Gates {
            user_paused: initial_capture_paused,
            sr_denied: boot.screen == permissions::ScreenRecordingStatus::Denied,
            ..Gates::default()
        },
        false,
    ) as u8));
    // Model-switch control channel (CHR-71). The handler forwards
    // SetWhisperModel here; the event loop decides accept/reject and spawns
    // the provision.
    let (model_tx, mut model_rx) = tokio::sync::mpsc::channel::<ipc_handler::ModelCommand>(8);
    // Provision completions flow back so the event loop — and only the event
    // loop — persists the variant. See `handle_provision_event`.
    let (provision_evt_tx, mut provision_evt_rx) =
        tokio::sync::mpsc::channel::<provisioning::ProvisionEvent>(8);
    // Power observer (CHR-109). Sleep/wake transitions arrive on `power_rx`
    // and drive the supervisor's sleep flags. The observer thread is not
    // joined (design §4); dropping the handle is fine — process exit reaps
    // the thread. If registration fails, capture continues normally without
    // sleep/wake handling.
    let (power_tx, mut power_rx) = tokio::sync::mpsc::channel::<power::PowerEvent>(8);
    match power::spawn_power_observer(power_tx) {
        Ok(_handle) => log::info!("power observer started"),
        Err(e) => log::warn!(
            "power observer failed to start: {e} — sleep/wake handling disabled, \
             capture continues normally"
        ),
    }
    let mut lock_watcher = match session_lock::SessionLockWatcher::new() {
        Ok(w) => {
            log::info!("screen lock watcher started");
            Some(w)
        }
        Err(e) => {
            log::error!(
                "screen lock watcher failed to start: {e}; \
                 a lock is seen only at the next reconcile"
            );
            None
        }
    };
    // Start-retry channel (CHR-136, CHR-134). When a boot, wake, unlock or resume
    // reconcile fails to start capture — typically racing display
    // re-registration — a detached sleeper sends its retry generation here to
    // re-run reconcile. A reset bumps the generation, so the retry arm drops
    // a nudge from an incident that already ended.
    let (retry_tx, mut retry_rx) = tokio::sync::mpsc::channel::<u64>(4);
    let mut start_retry = StartRetry::new();
    // Written before every poison exit, by the router or the stop hook (ADR-034).
    let poison_sink = Arc::new(poison_exit_record::PoisonExitFile::new(
        storage.base_dir().join(poison_exit_record::RECORD_NAME),
        poison_exit_record::BuildKey::current(),
        clock_reading::boot_session(),
    ));
    // Stream stop notices from the capture engine's delegates (CHR-188).
    // Each notice carries its engine's run, so one channel serves every run.
    let (stop_tx, mut stop_rx) = tokio::sync::mpsc::channel::<chronicle_capture::StreamStopped>(64);
    // Whisper model status cell (CHR-71). Created — and, when the model is
    // on disk, put into Loading — BEFORE the IPC server below serves its
    // first Status, so the UI never sees Missing for a model that exists
    // (design §2.1: boot, file present → Loading). The engine-load block
    // finishes the story with ready/error. Missing model → transcription
    // stays idle, the rest of the daemon runs normally, and the UI shows why.
    let whisper_variant = settings::read_whisper_model(storage.base_dir());
    let model_present = chronicle_transcription::model_present(storage.base_dir(), whisper_variant);
    let transcription_status = crate::provisioning::TranscriptionStatusCell::new(whisper_variant);
    if model_present {
        transcription_status.set_loading(whisper_variant);
    } else {
        // Purely descriptive: name the variant so the log says which model is
        // missing, and promise nothing. Phase 1 has no in-app remediation —
        // the banner is deliberately CTA-less and the download button lands in
        // Phase 2 — so "enable it from the menu bar app" would be false today.
        // The fetch script stays out of user-facing strings (CHR-61).
        log::warn!(
            "whisper model \"{}\" is not downloaded — transcription is off; \
             the rest of Chronicle runs normally",
            whisper_variant.as_str()
        );
    }
    let capture_probe_holder: Arc<std::sync::Mutex<Option<chronicle_capture::EngineStatusProbe>>> =
        Arc::new(std::sync::Mutex::new(None));
    let capture_ready = Arc::new(AtomicBool::new(false));
    let exclusion_refresh = ipc_handler::ExclusionRefresh::new();
    // Shared by the IPC handler, which reads the list and the hold, and the
    // capture supervisor, which owns it.
    let (hold_tx, hold_rx) = tokio::sync::mpsc::unbounded_channel();
    let exclusion_state = Arc::new(
        chronicle_capture::exclusion::ExclusionState::new(Arc::new(
            chronicle_capture::windows::MacWindows,
        ))
        .with_hold_events(hold_tx),
    );
    let (exclusion_tx, mut exclusion_rx) =
        tokio::sync::mpsc::channel::<ipc_handler::ExclusionCommand>(8);
    let backfill_status = Arc::new(pipeline::backfill::BackfillStatus::default());
    let handler = ipc_handler::DaemonHandler::new(
        Arc::clone(&counters),
        Arc::clone(&capture_probe_holder),
        Arc::clone(&storage_status_snapshot),
        Arc::clone(&storage),
        mic_tx,
        Arc::clone(&mic_state_atom),
        Arc::clone(&mic_ready),
        capture_tx,
        Arc::clone(&capture_paused),
        Arc::clone(&capture_ready),
        Arc::clone(&transcription_status),
        model_tx,
    )
    .with_permissions(Arc::clone(&permissions_snapshot))
    .with_capture_phase(Arc::clone(&capture_phase_mirror))
    .with_backfill_status(Arc::clone(&backfill_status))
    .with_exclusion_refresh(Arc::clone(&exclusion_refresh))
    .with_exclusion(Arc::clone(&exclusion_state), exclusion_tx)
    .with_retention_lock(Arc::clone(&retention_lock))
    .with_assistants(
        Arc::clone(&assist_registry),
        Arc::clone(&assist_socket),
        Arc::clone(&assist_layer),
    );
    // Next to the socket, so the secret shares the socket's data root (§6).
    let secret_path = socket_path
        .parent()
        .expect("socket path has a parent")
        .join("ipc.secret");
    let authenticator = std::sync::Arc::new(crate::peer_auth::ContainerSecretAuthenticator::new(
        secret_path,
    ));
    let ipc_server = IpcServer::start(&socket_path, handler, authenticator, cancel.clone()).await?;
    log::info!("IPC server started");

    // --- Audio pipeline (create first — capture engine needs the handler) ---
    let audio_staging_dir = storage.base_dir().join("audio-staging");
    std::fs::create_dir_all(&audio_staging_dir)?;

    let audio_config = AudioConfig {
        output_dir: audio_staging_dir,
        ..AudioConfig::default()
    };
    let (mut audio_pipeline, audio_segment_rx) = AudioPipeline::create(audio_config)?;
    log::info!("Audio pipeline created");

    // --- Screen capture pipeline (with audio on primary display) ---
    //
    // CHR-121: `CaptureRuntime` wraps the engine + capture_store_loop
    // as one atomic unit so pause/resume cycle them together. If
    // the persisted `capture_paused` is true, we boot with no runtime, and
    // `Status` reports "paused" until Resume clears the flag.
    //
    // The runtime borrows the audio token, which borrows `audio_pipeline`.
    // `set_microphone_enabled(&self)` only takes a shared borrow, so the
    // event loop below can still toggle the mic while the runtime runs;
    // the pipeline is still stopped at shutdown.

    // Owned here, not by the supervisor or the engine: `CaptureEngine` is
    // rebuilt on every resume, so an engine-owned counter would reset each
    // cycle. The drop reporter spawned below reads it, and needs it to outlive
    // the supervisor.
    let capture_drops = Arc::new(chronicle_capture::CaptureDropCounters::default());

    // Outlives every capture runtime, so a capture stop never waits for OCR.
    let (ocr_tx, ocr_rx) = tokio::sync::mpsc::channel(1024);
    let live_ocr = Arc::new(pipeline::sinks::LiveOcr::new());
    let mut ocr_handle = tokio::spawn(pipeline::ocr_loop(
        Arc::clone(&storage),
        ocr_rx,
        ocr_worker::OcrClient::new(),
        Arc::clone(&live_ocr),
    ));

    let (span_tx, span_rx) = tokio::sync::mpsc::unbounded_channel();
    let span_writer = tokio::spawn(span_recorder::write_spans(Arc::clone(&storage), span_rx));

    let mut supervisor: CaptureSupervisor<
        '_,
        crate::pipeline::metadata::CachingAppMetadataProvider<_, _>,
    > = CaptureSupervisor::new(
        initial_capture_paused,
        Arc::clone(&storage),
        Arc::clone(&metadata_provider),
        Arc::clone(&counters),
        Arc::new(pipeline::sinks::TokioOcrSink::new(
            ocr_tx,
            Arc::clone(&live_ocr),
        )),
        Arc::clone(&capture_probe_holder),
        Arc::clone(&capture_paused),
        Arc::clone(&mic_state_atom),
        storage.base_dir().to_path_buf(),
        Arc::clone(&capture_drops),
    )
    .with_on_stop_poisoned(stop_poisoned_hook(
        Arc::clone(&poison_sink) as Arc<dyn poison_exit_record::PoisonExitSink>,
        || spawn_poison_exit_watchdog(POISON_EXIT_GRACE),
    ))
    .with_screen_recording_gate(boot.screen == permissions::ScreenRecordingStatus::Denied)
    .with_stop_notices(stop_tx)
    .with_span_updates(span_tx)
    .with_lock_reader(Box::new(session_lock::read))
    .with_exclusion(Arc::clone(&exclusion_state), hold_rx)
    // After the Screen Recording gate and the lock reader: a boot that is
    // already denied or locked clears a spent budget instead of holding, and
    // `with_poison_hold` reads both gates.
    .with_poison_record(poison_sink.path().to_path_buf())
    .with_poison_hold(poison_sink.budget_spent())
    .with_phase_mirror(Arc::clone(&capture_phase_mirror));
    // Before the first start, so its filters leave out the listed apps.
    let mut excluded_loaded = load_excluded_apps(storage.base_dir(), &supervisor.exclusion());

    if initial_capture_paused {
        log::info!("Capture is paused (persisted setting); skipping runtime start");
    }

    // Created before boot, so a signal during boot is held for the event
    // loop's first pass instead of being lost.
    let mut sigterm = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    let mut sigint = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::interrupt())?;
    let beacon = Arc::new(loop_watchdog::LoopBeacon::new());
    // Stamps the loop exit on an early return from `run`, so the shutdown limit
    // covers that teardown too. The guard dropped after the loop stamps first otherwise.
    let _run_exit = beacon.exit_guard();
    loop_watchdog::spawn(Arc::clone(&beacon));
    if let Err(e) = loop_watchdog::spawn_signal_listener(Arc::clone(&beacon)) {
        log::error!(
            "shutdown signal listener failed to start: {e}; \
             a hung event loop gets up to 120 s, not 28 s, after a signal"
        );
    }
    let boot_entry = beacon.enter(LoopArm::Boot);
    let outcome = supervisor.reconcile(&audio_pipeline).await;
    if route_reconcile_outcome(&outcome, &mut start_retry, &retry_tx, &*poison_sink)
        == BootDisposition::Exit
    {
        logging::fatal("capture start left streams possibly running; exiting with code 3");
        std::process::exit(3);
    }

    // Bounded channel (64) with blocking_send — backpressure over data loss
    let (audio_tx, audio_rx) = tokio::sync::mpsc::channel(64);

    // Bridge thread: std::sync::mpsc → tokio::mpsc
    let bridge_handle = std::thread::Builder::new()
        .name("audio-bridge".into())
        .spawn(move || pipeline::bridge_audio_segments(audio_segment_rx, audio_tx))?;

    let audio_storage = Arc::clone(&storage);
    let audio_counters = Arc::clone(&counters);
    // Transcription: load the model once if present; otherwise stay idle
    // (graceful degradation — capture/OCR/IPC unaffected).
    // Set only when the shutdown drain grace expires; tells `transcribe_loop` to
    // stop after the segment it is already working on.
    let stop_transcription = Arc::new(std::sync::atomic::AtomicBool::new(false));
    // Drop reporter. Spawned here, BEFORE provisioning::boot() below, not
    // beside the storage status refresher further down: the microphone is
    // restored early and a model load can take a long time, so a reporter
    // spawned after boot() stays silent through exactly the window CHR-53
    // describes. The counters accumulate either way and ReporterState starts at
    // zero, so a late reporter would still eventually report the burst — what a
    // late spawn costs is promptness, while an operator is watching the
    // terminal.
    //
    // It takes its own shutdown channel rather than the shared `cancel` token:
    // `cancel.cancel()` fires early in the shutdown block, while the SCK
    // callbacks are still live. That is the same reasoning `transcribe_loop`
    // already follows — see "Graceful Multi-Stage Shutdown" in
    // docs/use-cases/pipeline.md.
    let (drop_report_tx, drop_report_rx) = tokio::sync::oneshot::channel();
    let drop_reporter_handle = tokio::spawn(crate::drop_reporter::run_reporter(
        crate::drop_reporter::counter_reader(
            audio_pipeline.drop_counters(),
            Arc::clone(&capture_drops),
        ),
        drop_report_rx,
        crate::drop_reporter::REPORT_PERIOD,
    ));

    let engine_handle = Arc::new(provisioning::EngineHandle::new());
    // Awaited here, before `audio_store_loop` spawns below, so nothing can be
    // enqueued while the engine slot is still being filled — the no-loss
    // ordering this block has always had.
    let boot_load_failed = finish_boot(
        &beacon,
        boot_entry,
        provisioning::boot(
            storage.base_dir(),
            whisper_variant,
            &transcription_status,
            &engine_handle,
        ),
    )
    .await;
    // Built AFTER boot, over the same cell and handle. boot() must finish
    // before the event loop can drive a provision, or the two would race for
    // the engine slot — `boot().await` above is what guarantees that, and it
    // is load-bearing now rather than incidental.
    //
    // That ordering is also why `boot_load_failed` has to be threaded through
    // rather than left to the provisioner to discover: boot owns the only
    // load that happens before this line exists, so a corrupt model at
    // startup is invisible to AD-11 unless boot hands the verdict over.
    let provisioner = provisioning::ProvisionerContext::new(
        Arc::clone(&transcription_status),
        Arc::clone(&engine_handle),
        storage.base_dir(),
        boot_load_failed,
    );
    // One handle, one sink, one loop — unconditionally. The loop also reads a
    // capacity-1 backfill channel, after live work. "No model" is just an
    // empty handle: the sink gates on it, so every enqueue short-circuits to
    // `Disabled` without touching the live channel, identical to the old
    // `NoopTranscriptionSink` (design §3.4). Spawning the loop even with no
    // engine is what lets a mid-session `SetWhisperModel` start transcribing
    // without a restart — there is no loop to create later. The live channel
    // is bounded (64), matching the audio bridge: drop-on-full.
    let (transcription_tx, transcription_rx) = tokio::sync::mpsc::channel(64);
    let (backfill_tx, backfill_rx) = tokio::sync::mpsc::channel(1);
    let transcription_sink: Arc<dyn pipeline::sinks::TranscriptionSink> =
        Arc::new(pipeline::sinks::TokioTranscriptionSink {
            tx: transcription_tx,
            engine: Arc::clone(&engine_handle),
        });
    // Not the global cancellation token, by design — the loop must outlive it
    // so the shutdown flush still gets transcribed. `stop_transcription` means
    // "finish the segment you are on, then stop", and only the drain timeout
    // below sets it. See `transcribe_loop`'s contract.
    let transcribe_handle = tokio::spawn(pipeline::transcribe_loop(
        Arc::clone(&engine_handle),
        Arc::clone(&storage),
        transcription_rx,
        backfill_rx,
        Arc::clone(&counters.transcribe_speed),
        Arc::clone(&stop_transcription),
    ));
    // Stops on the shared token; see "Graceful Multi-Stage Shutdown" in
    // docs/use-cases/pipeline.md for why it is joined before the drain.
    let backfill_handle = tokio::spawn(pipeline::backfill::backfill_loop(
        Arc::clone(&engine_handle),
        Arc::clone(&storage),
        backfill_tx,
        pipeline::backfill::BackfillGate::new(power::on_external_power, Arc::clone(&live_ocr)),
        Arc::clone(&backfill_status),
        cancel.clone(),
    ));
    let ocr_backfill =
        pipeline::ocr_backfill::OcrBackfill::new(Arc::clone(&storage), Arc::clone(&live_ocr));
    let ocr_backfill_handle = tokio::spawn(ocr_backfill.run(cancel.clone()));
    let audio_store_handle = tokio::spawn(pipeline::audio_store_loop(
        audio_storage,
        audio_rx,
        Arc::clone(&transcription_sink),
        audio_counters,
    ));

    tokio::spawn(sweep_then_refresh_status(
        Arc::clone(&storage),
        Arc::clone(&storage_status_snapshot),
        Arc::clone(&retention_lock),
        cancel.clone(),
    ));

    // Retention cleanup. Spawned, never awaited on the startup path: CHR-54
    // was a 249-second startup stall and that shape must not come back.
    //
    // The handle is retained and joined as the last teardown step. Two things
    // about this task are worth knowing anyway:
    //
    // 1. A worker panic ends the loop, so retention stays off for the rest of
    //    the process lifetime. The join does surface it: `report` logs a second
    //    line and the daemon exits nonzero. But that happens at shutdown, which
    //    may be hours after the panic, and nothing restarts the loop in between.
    // 2. Unaffected by the join: a run holds one of the four pooled
    //    connections for its whole duration, not per batch. Steady state is
    //    seconds; the first enforcement run took minutes. An exhausted pool
    //    surfaces as `StorageError::Pool` after r2d2's 30s default —
    //    survivable for the loop, which reschedules, but a pipeline writer
    //    that loses a connection drops a capture. Note it does
    //    NOT log "database is locked" or "busy", so a grep for those does not
    //    rule it out.
    //
    // Stranded rows — files unlinked, rows not yet deleted — repair themselves
    // on the next run; see docs/guides/storage-engine.md, "Stranded rows repair
    // themselves". CHR-34 added counters that make it visible, not a repair.
    //
    // An in-flight run ends at its next batch boundary rather than running to
    // completion — see `cancellation_stop_signal` for why `cancel` alone
    // drives that.
    let cleanup_ops = Arc::new(
        retention_task::StorageCleanupOps::new(
            Arc::clone(&storage),
            cancellation_stop_signal(&cancel),
        )
        .with_assist(Arc::clone(&assist_registry)),
    );
    tokio::spawn(retention_task::run_checkpoint_loop(
        Arc::clone(&cleanup_ops),
        cancel.clone(),
    ));
    let cleanup_handle = tokio::spawn(retention_task::run_cleanup_loop(
        cleanup_ops,
        cancel.clone(),
    ));

    // --- Event loop: serve mic toggles until a shutdown signal arrives ---
    // Toggles are handled inline, one per iteration.
    //
    // **The single-writer note.** Every settings writer with a caller runs
    // from this loop — `write_mic_setting` here, `write_capture_paused` via
    // `mark_user_paused` in the capture arm and, for a -3817 stop, via
    // `on_stream_failed` in the stop arm, `write_whisper_model` via
    // `handle_provision_event`, `seed_excluded_apps` via `load_excluded_apps`
    // in the stall arm (and once before this loop starts, while nothing else
    // writes), `write_excluded_apps` via `apply_exclusion_command` in the
    // exclusion command arm, and `write_mic_setting(false)` inside the mic
    // gate (`mic_gate::apply_mic_intent`), which this arm, the supervisor's
    // `start()`, and `mic_gate::reapply_mic_gate` all reach. They share one
    // fixed temp path (`settings.tmp`), so one-at-a-time processing is the
    // only thing keeping that safe: concurrently, a lost race surfaces as
    // `AlreadyExists`, and the loser's cleanup can delete the winner's temp
    // file and break its rename.
    //
    // Three calls run outside this loop, and none can overlap it. The boot
    // `load_excluded_apps` and `supervisor.reconcile` above run before the
    // loop starts. The reconcile's `start()` can reach the gate.
    // `handle_provision_event` in the shutdown drain below runs after the loop
    // has exited. `handle_provision_event`'s doc points here for this
    // reasoning, so this note must keep naming every writer and all three
    // exceptions.
    //
    // The two permission arms (`screen_rx`, `mic_rx_perm`) follow the same
    // rule. They are the only callers of `set_sr_denied` and the only
    // permission-driven callers of `reapply_mic_gate` (design N5).
    // Open the readiness gates: from here the loop drains `mic_rx`,
    // `capture_rx`, `model_rx` and `exclusion_rx`, so the IPC handler can
    // forward toggles instead of rejecting them. All gates open together,
    // which is why the model and exclusion paths reuse `capture_ready` rather
    // than carrying more always-equal flags.
    mic_ready.store(true, Ordering::Release);
    capture_ready.store(true, Ordering::Release);
    // Adds 1 after each mic command and each capture start (design §3, AD20).
    let mut mic_generation: u64 = 0;
    let mic_tick_log = crate::limited_log::LimitedLog::new(module_path!());
    let mut mic_dropped_unavailable = false;
    // Permission monitor (design §2). Started after the readiness flags are set.
    // The first read then lands on a loop that drains it. The two arms below are the
    // only code that acts on its reads (N5).
    let (mode_tx, mode_rx) = tokio::sync::watch::channel(permission_gate::state_for(
        supervisor.gates(),
        mic_generation,
    ));
    let (screen_tx, mut screen_rx) = tokio::sync::mpsc::channel(8);
    let (mic_perm_tx, mut mic_rx_perm) = tokio::sync::mpsc::channel(8);
    let mut monitor_handle = tokio::spawn(permission_monitor::run(
        permission_monitor::helper_reader(),
        mode_rx,
        screen_tx,
        mic_perm_tx,
        cancel.clone(),
        permission_monitor::unix_ms,
    ));
    let mut sr_gate = permission_gate::SrGate::default();
    // The provision currently in flight, if any. At most one is ever doing
    // real work — the provisioner's in-flight CAS guarantees it — so the
    // latest handle is the only one worth holding, and shutdown waits on it
    // below. (Strictly, `InFlightGuard` drops a hair before the task itself
    // finishes, so a new switch can win the slot while the old handle is
    // technically still unfinished. Harmless: by then the superseded task has
    // already sent its event and has nothing left but to return.)
    let mut loop_poisoned = false;
    // Set when the permission monitor or `ocr_loop` ends early. The daemon then
    // shuts down in full and exits with code 3.
    let mut stopped: Option<&'static str> = None;
    // Set when the first start after a grant fails with no stream left
    // (design §4). The daemon then shuts down in full and exits with this code.
    let mut loop_exit: Option<u8> = None;
    let mut provision_task: Option<tokio::task::JoinHandle<()>> = None;
    let mut stall_tick = stall_watch::stall_heartbeat(supervisor.stall_heartbeat_period());
    let exclusion = supervisor.exclusion();
    let mut lock_recheck = lock_recheck_interval();
    let mut held = permission_gate::HeldSlot::default();
    let exit_guard = beacon.exit_guard();
    loop {
        tokio::select! {
            biased;
            _ = sigint.recv() => {
                let _arm = beacon.enter(LoopArm::Sigint);
                log::info!("SIGINT received, shutting down");
                break;
            }
            _ = sigterm.recv() => {
                let _arm = beacon.enter(LoopArm::Sigterm);
                log::info!("SIGTERM received, shutting down");
                break;
            }
            // The monitor returns on cancel or once the loop drops its channels, both
            // after this loop. Ending here means it panicked, and gates would stop moving.
            res = &mut monitor_handle => {
                let _arm = beacon.enter(LoopArm::MonitorStopped);
                log::error!("permission monitor stopped ({res:?}); shutting down for a fresh process");
                stopped = Some("permission monitor stopped");
                break;
            }
            reason = ocr_loop_stopped(&mut ocr_handle) => {
                let _arm = beacon.enter(LoopArm::OcrStopped);
                stopped = Some(reason);
                break;
            }
            Some(n) = stop_rx.recv() => {
                let _arm = beacon.enter(LoopArm::StreamStop);
                let code = n.code();
                let triage = triage_stop_notice(n.won_cas, n.is_stream_domain(), code);
                let StopTriage::Act(cause) = triage else {
                    log::debug!(
                        "capture stream stop ignored, engine not running: \
                         display_id={} run={} domain={} code={code}",
                        n.display_id,
                        n.run,
                        n.domain(),
                    );
                    continue;
                };
                if !supervisor.notice_acts(n.run, cause) {
                    log::debug!(
                        "capture stream stop dropped, its run is gone: \
                         display_id={} run={} domain={} code={code}",
                        n.display_id,
                        n.run,
                        n.domain(),
                    );
                    continue;
                }
                log::warn!(
                    "capture stream stopped: display_id={} run={} domain={} \
                     code={code} cause={cause:?} ({})",
                    n.display_id,
                    n.run,
                    n.domain(),
                    n.description(),
                );
                let outcome = supervisor
                    .on_stream_failed(n.run, cause, Instant::now(), &audio_pipeline)
                    .await;
                let disposition = finish_stream_failure(
                    &outcome,
                    supervisor.gates(),
                    &mode_tx,
                    mic_generation,
                    &mut start_retry,
                    &retry_tx,
                    &*poison_sink,
                );
                if disposition == BootDisposition::Exit {
                    log::error!("capture engine poisoned; shutting down for a fresh process");
                    loop_poisoned = true;
                    break;
                }
                held.after_reconcile(supervisor.gates(), supervisor.is_running());
            }
            Some(t) = screen_rx.recv() => {
                let _arm = beacon.enter(LoopArm::ScreenRead);
                let g = supervisor.gates();
                if !permission_gate::accept_screen_read(t.epoch, g) {
                    continue;
                }
                // Before the gate moves, so Status never pairs a new gate with the old read.
                let mut next = (**permissions_snapshot.load()).clone();
                next.screen_recording = ipc_handler::wire_permission(t.read);
                next.screen_recording_checked_at_ms = Some(t.at_ms);
                permissions_snapshot.store(Arc::new(next));
                if let Some(denied) = sr_gate.decide(g.sr_denied, g.sr_stale, t.read) {
                    let granted = permission_gate::grant_cleared(g.sr_denied, denied);
                    let outcome = supervisor.set_sr_denied(denied, &audio_pipeline).await;
                    if permission_gate::start_decides_mic(&outcome) {
                        mic_generation += 1;
                    }
                    if let Some(code) = permission_gate::exit_after_grant(granted, &outcome) {
                        log::error!("capture start after a Screen Recording grant failed; shutting down for a fresh process");
                        loop_exit = Some(code);
                        break;
                    }
                    let disposition = route_reconcile_outcome(
                        &outcome,
                        &mut start_retry,
                        &retry_tx,
                        &*poison_sink,
                    );
                    if disposition == BootDisposition::Exit {
                        log::error!("capture engine poisoned; shutting down for a fresh process");
                        loop_poisoned = true;
                        break;
                    }
                }
                permission_gate::publish_state(&mode_tx, supervisor.gates(), mic_generation);
                held.on_accepted_read();
            }
            Some(t) = mic_rx_perm.recv() => {
                let _arm = beacon.enter(LoopArm::MicRead);
                if !permission_gate::accept_mic_read(t.mic_generation, mic_generation) {
                    continue;
                }
                let atom = chronicle_ipc::MicState::from_u8(mic_state_atom.load(Ordering::Acquire));
                let intent_on = settings::read_mic_setting(storage.base_dir());
                let capture_running = supervisor.is_running() && !supervisor.gates().sr_denied;
                let state =
                    if permission_gate::mic_tick_calls_gate(t.read, atom, intent_on, capture_running) {
                        mic_gate::reapply_mic_gate(
                            &audio_pipeline,
                            storage.base_dir(),
                            || t.read,
                            capture_running,
                            &mic_state_atom,
                        )
                    } else {
                        atom
                    };
                note_mic_tick(&mic_tick_log, &mut mic_dropped_unavailable, t.read, atom, state);
                let mut next = (**permissions_snapshot.load()).clone();
                next.microphone = ipc_handler::wire_permission(t.read);
                next.microphone_checked_at_ms = Some(t.at_ms);
                permissions_snapshot.store(Arc::new(next));
            }
            Some(cmd) = mic_rx.recv() => {
                let _arm = beacon.enter(LoopArm::MicCommand);
                // Persist the user's intent first. The gate may then clear it
                // when the grant or the input device is missing.
                settings::write_mic_setting(storage.base_dir(), cmd.enabled);
                let reply = if supervisor.is_running() {
                    let reply = mic_gate::toggle_mic(
                        &audio_pipeline,
                        storage.base_dir(),
                        cmd.enabled,
                        &mic_state_atom,
                        permissions::fresh_microphone_status,
                    );
                    log::info!(
                        "mic toggle: requested enabled={}, result={reply:?}",
                        cmd.enabled,
                    );
                    reply
                } else {
                    // No runtime: save the preference only. `start()`
                    // applies the gate to it.
                    log::info!(
                        "mic toggle: requested enabled={} while capture not running — \
                         preference saved, device left off",
                        cmd.enabled,
                    );
                    let off = chronicle_ipc::MicState::Off;
                    mic_state_atom.store(off as u8, Ordering::Release);
                    off
                };
                // Every command has saved its intent, so older reads are stale
                // whatever the reply.
                mic_generation += 1;
                permission_gate::publish_state(&mode_tx, supervisor.gates(), mic_generation);
                let _ = cmd.reply.send(reply);
            }
            Some(cmd) = capture_rx.recv() => {
                let _arm = beacon.enter(LoopArm::CaptureCommand);
                let paused = matches!(cmd.action, ipc_handler::CaptureAction::Pause);
                supervisor.mark_user_paused(paused);
                let disposition = reconcile_after_gate_change(
                    &mut supervisor,
                    &audio_pipeline,
                    &mode_tx,
                    &mut mic_generation,
                    &mut start_retry,
                    &retry_tx,
                    &*poison_sink,
                )
                .await;
                let (gates, running) = (supervisor.gates(), supervisor.is_running());
                held.reply_or_hold(gates, running, cmd.reply, paused, tokio::time::Instant::now());
                if disposition == BootDisposition::Exit {
                    log::error!("capture engine poisoned; shutting down for a fresh process");
                    loop_poisoned = true;
                    break;
                }
            }
            Some(cmd) = model_rx.recv() => {
                let _arm = beacon.enter(LoopArm::ModelCommand);
                // Accept = the provisioner slot was free. try_begin commits
                // the entering state (Downloading/Loading) synchronously, so
                // the reply below already carries it (§2.2). Reply
                // immediately (AD-9); the spawned provision() does the slow
                // work. try_begin runs HERE and not in the IPC handler so
                // accept/reject is serialized with everything else this loop
                // owns.
                // A switch to the ALREADY-loaded variant is accepted and
                // reloaded rather than short-circuited. Deliberate: AD-11's
                // retry-after-load-failure works by re-requesting the same
                // variant, so a "same variant → no-op" guard would have to be
                // Ready-gated to avoid breaking it. The cost is a brief ~2x
                // model RAM while both engines are alive — noted for
                // finish-branch triage rather than guarded here.
                let (accepted, task) = begin_model_switch(
                    &provisioner,
                    cmd.variant,
                    &cmd.still_waiting,
                    &provision_evt_tx,
                );
                // Load-bearing, not defensive noise: a rejection means a
                // provision IS in flight, so `provision_task` is holding its
                // live handle. Assigning unconditionally would overwrite it
                // with None, detaching the running task and reopening the
                // shutdown bug below — for the "user clicks twice" case.
                if task.is_some() {
                    provision_task = task;
                }
                let _ = cmd.reply.send(accepted);
            }
            Some(evt) = provision_evt_rx.recv() => {
                let _arm = beacon.enter(LoopArm::ProvisionEvent);
                handle_provision_event(storage.base_dir(), evt);
            }
            Some(evt) = power_rx.recv() => {
                let _arm = beacon.enter(LoopArm::Power);
                log::info!("power event: {evt:?}");
                match evt {
                    power::PowerEvent::SystemSleep => supervisor.mark_system_asleep(true),
                    power::PowerEvent::SystemWake => supervisor.mark_system_awake(),
                }
                if reconcile_after_gate_change(
                    &mut supervisor,
                    &audio_pipeline,
                    &mode_tx,
                    &mut mic_generation,
                    &mut start_retry,
                    &retry_tx,
                    &*poison_sink,
                )
                .await
                    == BootDisposition::Exit
                {
                    log::error!("capture engine poisoned; shutting down for a fresh process");
                    loop_poisoned = true;
                    break;
                }
                held.after_reconcile(supervisor.gates(), supervisor.is_running());
            }
            res = next_lock_post(lock_watcher.as_ref()) => {
                let _arm = beacon.enter(LoopArm::LockPost);
                if let Err(e) = res {
                    log::error!(
                        "screen lock watcher stopped: {e}; \
                         a lock is seen only at the next reconcile"
                    );
                    lock_watcher = None;
                    continue;
                }
                if handle_lock_post(
                    &mut supervisor,
                    &audio_pipeline,
                    &mode_tx,
                    &mut mic_generation,
                    &mut start_retry,
                    &retry_tx,
                    &*poison_sink,
                    &mut lock_recheck,
                )
                .await
                    == BootDisposition::Exit
                {
                    log::error!("capture engine poisoned; shutting down for a fresh process");
                    loop_poisoned = true;
                    break;
                }
                held.after_reconcile(supervisor.gates(), supervisor.is_running());
            }
            Some(generation) = retry_rx.recv() => {
                let _arm = beacon.enter(LoopArm::StartRetry);
                if !retry_is_current(generation, &start_retry) {
                    log::debug!("stale start retry dropped");
                    continue;
                }
                let quiet = start_retry.in_fallback();
                log::log!(
                    capture_supervisor::attempt_level(quiet, log::Level::Info),
                    "start retry firing (attempt {}/{})",
                    start_retry.attempt(),
                    StartRetry::MAX_ATTEMPTS,
                );
                let outcome = supervisor.reconcile_with(&audio_pipeline, quiet).await;
                if outcome == ReconcileOutcome::Started {
                    log::info!("capture recovered on retry");
                }
                if permission_gate::start_decides_mic(&outcome) {
                    mic_generation += 1;
                }
                permission_gate::publish_state(&mode_tx, supervisor.gates(), mic_generation);
                let disposition = route_reconcile_outcome(
                    &outcome,
                    &mut start_retry,
                    &retry_tx,
                    &*poison_sink,
                );
                if disposition == BootDisposition::Exit {
                    log::error!("capture engine poisoned; shutting down for a fresh process");
                    loop_poisoned = true;
                    break;
                }
                held.after_reconcile(supervisor.gates(), supervisor.is_running());
            }
            _ = stall_tick.tick() => {
                let _arm = beacon.enter(LoopArm::StallTick);
                #[cfg(debug_assertions)]
                if fault_hook::take(fault_hook::HANG_ARM) {
                    std::future::pending::<()>().await;
                }
                #[cfg(debug_assertions)]
                if fault_hook::take(fault_hook::HANG_CHECKER) {
                    exclusion.debug_park_checker();
                }
                #[cfg(debug_assertions)]
                if fault_hook::take(fault_hook::EXCLUSION_UNLISTED) {
                    exclusion.debug_hide_from_lookup();
                    supervisor.on_exclusion_list_change(tokio::time::Instant::now());
                }
                #[cfg(debug_assertions)]
                if fault_hook::take(fault_hook::EXCLUSION_DOWNLOADS_FAIL)
                    && chronicle_capture::windows::debug_path_fail::fail_for(
                        std::time::Duration::from_secs(60),
                    )
                {
                    supervisor.on_exclusion_list_change(tokio::time::Instant::now());
                }
                #[cfg(debug_assertions)]
                if fault_hook::take(fault_hook::STICK_FILTER_UPDATE) {
                    chronicle_capture::engine::debug_stick::stick_next();
                }
                #[cfg(debug_assertions)]
                if fault_hook::take(fault_hook::STICK_FILTER_UPDATES) {
                    chronicle_capture::engine::debug_stick::stick_for(
                        std::time::Duration::from_secs(300),
                    );
                }
                if !excluded_loaded {
                    excluded_loaded = load_excluded_apps(storage.base_dir(), &exclusion);
                    if excluded_loaded {
                        supervisor.on_exclusion_list_change(tokio::time::Instant::now());
                    }
                }
                let now = Instant::now();
                match supervisor.check_stall(now) {
                    StallCheck::Quiet => {}
                    StallCheck::Lost(stall) => {
                        log::debug!(
                            "capture stream stall dropped, engine not running: \
                             display_id={} quiet_for_ms={}",
                            stall.display_id,
                            stall.quiet_for.as_millis(),
                        );
                    }
                    StallCheck::Stalled { run, stall, ended_at } => {
                        log::warn!(
                            "capture stream stalled: display_id={} run={run} quiet_for_ms={}",
                            stall.display_id,
                            stall.quiet_for.as_millis(),
                        );
                        let outcome = supervisor
                            .on_stream_failed(
                                run,
                                chronicle_capture::StopCause::Stalled,
                                ended_at,
                                &audio_pipeline,
                            )
                            .await;
                        let disposition = finish_stream_failure(
                            &outcome,
                            supervisor.gates(),
                            &mode_tx,
                            mic_generation,
                            &mut start_retry,
                            &retry_tx,
                            &*poison_sink,
                        );
                        if disposition == BootDisposition::Exit {
                            log::error!("capture engine poisoned; shutting down for a fresh process");
                            loop_poisoned = true;
                            break;
                        }
                        held.after_reconcile(supervisor.gates(), supervisor.is_running());
                    }
                }
            }
            _ = lock_recheck_due(supervisor.gates().screen_locked, &mut lock_recheck) => {
                let _arm = beacon.enter(LoopArm::LockRecheck);
                if !recheck_finds_unlock(&mut supervisor) {
                    continue;
                }
                if reconcile_after_gate_change(
                    &mut supervisor,
                    &audio_pipeline,
                    &mode_tx,
                    &mut mic_generation,
                    &mut start_retry,
                    &retry_tx,
                    &*poison_sink,
                )
                .await
                    == BootDisposition::Exit
                {
                    log::error!("capture engine poisoned; shutting down for a fresh process");
                    loop_poisoned = true;
                    break;
                }
                held.after_reconcile(supervisor.gates(), supervisor.is_running());
            }
            _ = permission_gate::held_resume_due(held.due()) => {
                let _arm = beacon.enter(LoopArm::HeldResume);
                held.on_deadline();
            }
            _ = exclusion_refresh.requested() => {
                let _arm = beacon.enter(LoopArm::ExclusionRefresh);
                let now = tokio::time::Instant::now();
                supervisor.on_exclusion_ui_trigger(now);
                ipc_handler::run_exclusion_refresh(&exclusion_refresh, || {
                    take_then_refresh(&exclusion, || supervisor.refresh_exclusion())
                })
                .await;
            }
            _ = exclusion.refresh_wanted.notified() => {
                let _arm = beacon.enter(LoopArm::ExclusionDrop);
                supervisor.on_exclusion_drop(tokio::time::Instant::now());
            }
            _ = due_at(supervisor.next_exclusion_refresh()) => {
                let _arm = beacon.enter(LoopArm::ExclusionDue);
                take_then_refresh(&exclusion, || supervisor.refresh_exclusion()).await;
            }
            Some(cmd) = exclusion_rx.recv() => {
                let _arm = beacon.enter(LoopArm::ExclusionCommand);
                // The handler gave up waiting, and has already answered with
                // the old list.
                if !cmd.still_waiting.load(Ordering::Acquire) {
                    continue;
                }
                let reply = apply_exclusion_command(storage.base_dir(), &exclusion, &cmd.ids, || {
                    supervisor.on_exclusion_list_change(tokio::time::Instant::now())
                });
                let _ = cmd.reply.send(reply);
            }
            _ = exclusion.hold_events_ready.notified() => {
                let _arm = beacon.enter(LoopArm::HoldEvents);
                supervisor.on_hold_events();
            }
        }
    }
    drop(exit_guard);
    monitor_handle.abort();
    if let Some(code) = exit_watchdog_code(loop_poisoned, loop_exit) {
        spawn_exit_watchdog(POISON_EXIT_GRACE, code);
    }
    // Before any shutdown wait, so the mic doesn't record through them. Nothing
    // starts the mic once the event loop has ended.
    mic_gate::mic_off(&audio_pipeline, &mic_state_atom);
    // Set when an owned task/thread panic is OBSERVED during shutdown — for
    // the provision join below, the panic itself may have happened much
    // earlier and only surfaces here, since nothing clears `provision_task`
    // when a provision completes. Those panics are deliberately swallowed
    // mid-sequence so the rest of the shutdown still runs; this flag surfaces
    // them in the exit code once it is done. Declared here rather than
    // further down because the provision wait is now the first step that can
    // observe one.
    let mut shutdown_failed = false;
    // Drain any control commands that raced this shutdown signal: reply now
    // so the IPC handler returns immediately instead of waiting out its
    // timeout. For mic, sending `MicState::Error` maps to `ok:false`.
    mic_rx.close();
    while let Ok(cmd) = mic_rx.try_recv() {
        let _ = cmd.reply.send(chronicle_ipc::MicState::Error);
    }
    // Drop the reply senders without sending — the handler's `recv_timeout`
    // returns Err and maps to `ok:false`, matching the mic drain semantics.
    capture_rx.close();
    while let Ok(cmd) = capture_rx.try_recv() {
        drop(cmd.reply);
    }
    held.drain();
    // Explicit `false` rather than a dropped sender: a model switch that
    // raced shutdown was genuinely not accepted, and saying so immediately
    // beats making the UI wait out the 20s timeout.
    model_rx.close();
    while let Ok(cmd) = model_rx.try_recv() {
        let _ = cmd.reply.send(false);
    }
    // Wait for an in-flight provision BEFORE closing its event channel. It
    // holds a `provision_evt_tx` clone, so closing first would turn a Ready
    // it is about to emit into a dropped persist: the model file landed, the
    // engine swapped, and the next boot still comes up on the old variant
    // with nothing user-visible. That is the AD-10 divergence arriving
    // through the back door.
    //
    // Bounded, because the alternative is waiting out a 1.5 GB download
    // inside launchd's exit window — but the right bound depends on which
    // phase we interrupt, and the two are not symmetric:
    //
    //   Downloading — abandoning costs a partial `.tmp`, which
    //     `cleanup_stale_tmps` sweeps at the next boot. Cheap. 2s.
    //   Verifying — the rename has NOT happened yet (`finalize_model` hashes
    //     first, renames after), so the `.tmp` is still there and abandoning
    //     costs exactly what it costs above. The longer grace is not about
    //     what is lost here — it is that finishing the hash *reaches* the
    //     expensive phase below, and re-downloading to get back to it is the
    //     waste worth avoiding.
    //   Loading — now the file has downloaded, verified, and landed. There is
    //     no `.tmp` left to sweep, and the ONLY thing abandoning costs is the
    //     setting: the model sits on disk unused and the next boot comes up on
    //     the old variant. That is the same silent divergence as above,
    //     reached through a narrower door. The remaining work is one bounded
    //     load whose blocking half we pay for regardless (see below), so give
    //     it the same grace as the transcription drain.
    //
    // The state is sampled once, so a download that completes just after the
    // read gets the short bound applied to a load. That is the original bug
    // with a ~2s window instead of an unbounded one — strictly better, and
    // not worth a re-check loop, but it is a window, not a guarantee.
    //
    // `abort()` does not stop a `spawn_blocking` load that has already
    // started — runtime drop waits for it either way. What abort buys is
    // OVERLAP: the load finishes alongside the rest of shutdown instead of
    // serializing ahead of it. That is the argument for aborting rather than
    // awaiting, and it is why the longer grace below costs little in practice.
    if let Some(mut task) = provision_task {
        const DOWNLOAD_GRACE: std::time::Duration = std::time::Duration::from_secs(2);
        let grace = match transcription_status.stats(storage.base_dir()).state {
            chronicle_ipc::TranscriptionState::Downloading => DOWNLOAD_GRACE,
            _ => LAND_GRACE,
        };
        match tokio::time::timeout(grace, &mut task).await {
            Ok(Ok(())) => {}
            Ok(Err(e)) => {
                // The provision panicked. Nothing was persisted either way,
                // but say so rather than counting it as a clean finish —
                // the transcription drain below treats this shape the same.
                shutdown_failed = true;
                log::error!("model provisioning task failed: {e}");
            }
            Err(_) => {
                task.abort();
                // Name the consequence the operator actually gets, which
                // differs by phase: a swept partial, or a model that landed
                // but whose setting never persisted.
                let cost = if grace == DOWNLOAD_GRACE {
                    "any partial download is swept at next start"
                } else {
                    "if the model had already landed, the setting did not \
                     persist and the next start will use the previous variant"
                };
                log::warn!(
                    "model provisioning still running after {}s at shutdown; \
                     abandoning it — {cost}",
                    grace.as_secs()
                );
            }
        }
    }
    // Now safe to close: anything the provision emitted is already buffered.
    provision_evt_rx.close();
    while let Ok(evt) = provision_evt_rx.try_recv() {
        handle_provision_event(storage.base_dir(), evt);
    }
    // Discard any power events that raced shutdown — no reply channel to
    // satisfy. The observer thread itself is not joined; process exit reaps
    // it via CFRunLoopRun().
    power_rx.close();
    while power_rx.try_recv().is_ok() {}
    // Same for pending start-retry nudges; their detached sleepers die with
    // the runtime.
    retry_rx.close();
    while retry_rx.try_recv().is_ok() {}
    stop_rx.close();
    while stop_rx.try_recv().is_ok() {}
    cancel.cancel();

    // Stop the IPC server before the capture engine: stop accepting
    // requests and await socket cleanup.
    ipc_server.shutdown().await;
    assist_socket.lock().await.shutdown().await;

    // Stop the capture runtime (if active) — stops SCStream and joins
    // the store loop for up to `STOP_JOIN_LIMIT`, detaching it if it is still
    // running (aborts it if the stop poisoned the engine). Must run before
    // `audio_pipeline.stop()` so the handler Retained ref is released and the
    // audio buffer channel can close. If no runtime is active (paused at
    // shutdown), this is a no-op.
    //
    // shutdown() returns true only when the engine is poisoned
    // (`engine_poisoned`) — escalates to exit(3) below. The poison-exit
    // watchdog is already armed by then, from inside the stop. Consumes the
    // supervisor, which releases the &audio_pipeline borrow so
    // audio_pipeline.stop() (which needs &mut self) can run next.
    let poisoned = supervisor.shutdown().await;

    // The OCR arm already took this handle's result, and a second await panics.
    if stopped != Some(OCR_STOPPED) && stop_ocr(ocr_handle).await {
        shutdown_failed = true;
    }

    // Stop audio pipeline — encoding thread sees EOF, flushes segments.
    if let Err(e) = audio_pipeline.stop() {
        log::error!("Audio pipeline stop failed: {e}");
    }
    log::info!("Audio pipeline stopped");

    // Drop reporter last: both producers have now stopped, so its final read
    // sees every drop including any from teardown. The counters are held in
    // `run`, so they outlive the pipeline and the supervisor.
    //
    // This runs on the poisoned path too. `supervisor.shutdown()` set
    // `poisoned` above, but exit(3) normally happens at the end of `run`, after
    // the drain (or from the poison-exit watchdog if teardown hangs) — so
    // suppressing the report here would only hide drops in the very run where
    // something went wrong enough to poison the engine.
    //
    // The await is unbounded, deliberately: the final read is seven relaxed
    // atomic loads, a format, and at most one log line. `tokio::time::timeout`
    // would consume the handle and detach the task, which is the trap
    // docs/development/tokio-shutdown.md documents.
    // `Err` here means the receiver is already gone, which today can only mean
    // the task panicked — the `await` on the next line reports that, so the
    // discard is deliberate rather than indifferent.
    let _ = drop_report_tx.send(());
    if let Err(e) = drop_reporter_handle.await {
        log::error!("drop reporter task panicked: {e}");
        shutdown_failed = true;
    }

    // Wait for bridge thread to finish
    // Deliberately not `?`. An early return here would skip `drop(transcription_sink)`
    // and the drain block below, detaching the transcription task and discarding an
    // in-flight transcript — the exact failure the drain path exists to prevent. This
    // is the last place that invariant could still be violated.
    // `shutdown_failed` still surfaces the panic in the exit code afterwards.
    if bridge_handle.join().is_err() {
        shutdown_failed = true;
        log::error!("audio bridge thread panicked; continuing shutdown");
    }

    // Wait for the audio store task (the capture store loop is owned by
    // `CaptureRuntime::stop()` above, which joins or detaches it).
    if let Err(e) = audio_store_handle.await {
        shutdown_failed = true;
        log::error!("Audio store task failed: {e}");
    }

    // `cancel.cancel()` above already told it to stop. Joined before the drain
    // so no backfill job is sent while the queue empties.
    if let Err(e) = backfill_handle.await {
        shutdown_failed = true;
        log::error!("Backfill task failed: {e}");
    }
    // It ended when `cancel` fired, and its OCR child with it.
    if let Err(e) = ocr_backfill_handle.await {
        shutdown_failed = true;
        log::error!("OCR backfill task failed: {e}");
    }

    // Transcription drains LAST, and that ordering is load-bearing.
    // `audio_pipeline.stop()` above flushed the session's final partial segments
    // and `audio_store_handle` just persisted and enqueued them, so the queue is
    // only now complete. Dropping our sink Arc closes the channel — the store
    // task released its clone by finishing — and that close is what tells
    // `transcribe_loop` to drain and exit.
    drop(transcription_sink);
    {
        // The loop always exists now (Task 13), so this is no longer an
        // `if let Some`. Every timing and borrow property below is unchanged.
        let mut handle = transcribe_handle;
        // Bounds how long we let the queue drain — NOT how long exit takes. Runtime
        // drop blocks until every blocking worker finishes its current task, so
        // worst-case exit is DRAIN_GRACE plus the in-flight whisper call either way;
        // the same delay precedes the `exit(3)` poison handoff. Kept short to leave
        // headroom inside the launch agent's 30s ExitTimeOut — which this was
        // never the sole consumer of, and is less so now that the provision
        // wait above can add up to 5s and the span wait below up to 2s. The other
        // steps between them (`ipc_server.shutdown`, `stop_ocr`, the bridge join,
        // the audio-store await, the two backfill joins) have no ceiling of their
        // own. In `supervisor.shutdown`, the engine stop waits up to 5 s for each
        // stream, and the store loop join stops at `STOP_JOIN_LIMIT`. The loop
        // watchdog ends the process if the whole shutdown outruns
        // `SIGNAL_DEADLINE` or `SHUTDOWN_LIMIT`.
        // The four graces (provision, drain, spans, cleanup) differ in what
        // expiry does. The provision and span waits abort their tasks, though not
        // a `spawn_blocking` call already running.
        // This one raises `stop_transcription`, so the loop abandons whatever
        // is still queued. CLEANUP_GRACE raises nothing at all — its signal
        // went up at `cancel.cancel()` long before — which makes it the only
        // one of the four that is purely a reporting threshold.
        // Borrow the handle — do NOT let `timeout` consume it. Dropping a JoinHandle
        // detaches the task, and runtime drop then destroys its future *without
        // polling it*, while the blocking pool separately waits out the whisper call
        // whose result now has nowhere to go. That discards a transcript we already
        // paid for. Borrowing lets us stop the drain and still await the write, which
        // costs no extra wall-clock because that wait was happening regardless.
        match tokio::time::timeout(DRAIN_GRACE, &mut handle).await {
            Ok(Ok(())) => {}
            Ok(Err(e)) => {
                shutdown_failed = true;
                log::error!("transcribe loop task failed: {e}");
            }
            Err(_) => {
                // Unbounded await, bounded in practice: the loop breaks after the one
                // segment it is already running, and reports how many it abandoned.
                stop_transcription.store(true, std::sync::atomic::Ordering::Relaxed);
                if let Err(e) = handle.await {
                    shutdown_failed = true;
                    log::error!("transcribe loop task failed: {e}");
                }
            }
        }
    }

    // `supervisor.shutdown()` sent the last spans and dropped the recorder. The
    // writer has had every step since then to store them, so this wait is normally
    // over already.
    if join_span_writer(span_writer, SPAN_GRACE).await {
        shutdown_failed = true;
    }

    // Last, deliberately. `cancel.cancel()` raised the stop predicate before
    // every unbounded teardown step, so the in-flight batch has been winding
    // down through all of them and this wait is normally already satisfied.
    // Not through the provision wait, which runs *before* the cancel and is
    // tied with DRAIN_GRACE for the longest grace at 5s (only the 10s
    // `STOP_JOIN_LIMIT` runs longer) — moving the cancel above it
    // would buy that time too, at the cost of stopping IPC and the storage
    // refresher earlier.
    if join_cleanup_task(cleanup_handle, CLEANUP_GRACE).await {
        shutdown_failed = true;
    }

    log::info!("chronicle-daemon stopped");
    if let Some(reason) = fresh_process_reason(poisoned || loop_poisoned, stopped) {
        logging::fatal(&format!("daemon exiting with code 3 ({reason})"));
        std::process::exit(3);
    }
    after_drain(loop_exit, shutdown_failed)
}

/// Why the daemon must exit with code 3 once the shutdown is done, if it must.
fn fresh_process_reason(poisoned: bool, stopped: Option<&'static str>) -> Option<&'static str> {
    if poisoned {
        Some("engine poisoned")
    } else {
        stopped
    }
}

const OCR_STOPPED: &str = "OCR loop stopped";

/// An `Unavailable` drop and the `Authorized` restart after it go through
/// `limit`, so a flapping helper can't flood the log (ADR-029). Any other
/// change logs its own line.
#[expect(
    clippy::disallowed_macros,
    reason = "one line per real mic permission change; an unavailable flap goes through the limiter"
)]
fn note_mic_tick(
    limit: &crate::limited_log::LimitedLog,
    dropped_unavailable: &mut bool,
    read: permissions::PermissionRead,
    before: chronicle_ipc::MicState,
    state: chronicle_ipc::MicState,
) {
    use permissions::PermissionRead;
    let changed = state != before;
    match read {
        PermissionRead::Unavailable => {
            if changed {
                *dropped_unavailable = true;
                limit.failed(
                    log::Level::Info,
                    format_args!("permission tick: mic read={read:?}, result={state:?}"),
                );
            }
        }
        PermissionRead::Authorized if *dropped_unavailable => {
            if changed {
                *dropped_unavailable = false;
                limit.recovered(format_args!(
                    "permission tick: mic read={read:?}, result={state:?}"
                ));
            }
        }
        _ => {
            *dropped_unavailable = false;
            if changed {
                log::info!("permission tick: mic read={read:?}, result={state:?}");
            }
        }
    }
}

/// Waits for `ocr_loop` to end. The supervisor holds the queue's sender until
/// shutdown, so ending while the event loop runs means it panicked.
#[allow(clippy::disallowed_macros, reason = "once, before the process exits")]
async fn ocr_loop_stopped(handle: &mut tokio::task::JoinHandle<()>) -> &'static str {
    // The panic hook has already logged the message.
    let panicked = handle.await.is_err_and(|e| e.is_panic());
    log::error!("{OCR_STOPPED} (panicked: {panicked}); shutting down for a fresh process");
    OCR_STOPPED
}

/// Ends `ocr_loop`, which kills the OCR worker and drops the queued jobs.
/// Returns true if the loop had panicked.
#[allow(clippy::disallowed_macros, reason = "once, at shutdown")]
async fn stop_ocr(handle: tokio::task::JoinHandle<()>) -> bool {
    handle.abort();
    match handle.await {
        Err(e) if e.is_panic() => {
            log::error!("OCR loop failed: {e}");
            true
        }
        _ => false,
    }
}

/// What `run` returns once the shutdown drain is done. A restart for fresh
/// permissions wins over a task failure, which is already in the log.
fn after_drain(loop_exit: Option<u8>, shutdown_failed: bool) -> Result<u8> {
    if let Some(code) = loop_exit {
        logging::fatal(&format!(
            "capture start after a Screen Recording grant failed; exiting with code {code} for a fresh process"
        ));
        return Ok(code);
    }
    if shutdown_failed {
        anyhow::bail!("shutdown completed with task failures (see log)");
    }
    Ok(0)
}

/// Failures to read the excluded list or save its seeded defaults. Retried on
/// each stall tick.
static EXCLUDED_LOAD_LOG: limited_log::LimitedLog = limited_log::LimitedLog::new(module_path!());

/// Reads the excluded list and seeds the defaults. On success the gate gets
/// the list and any settings hold ends. Until both the read and the seed's
/// write succeed, capture stays held as `settings_unreadable`. Returns
/// whether they did.
#[expect(
    clippy::disallowed_macros,
    reason = "the count of invalid stored ids, once when the list loads"
)]
fn load_excluded_apps(
    base_dir: &std::path::Path,
    exclusion: &chronicle_capture::exclusion::ExclusionState,
) -> bool {
    let dropped = match settings::read_excluded_apps(base_dir) {
        Ok(settings::ExcludedRead::Read { dropped, .. }) => dropped,
        Ok(settings::ExcludedRead::FirstRun) => 0,
        Err(e) => {
            exclusion.set_settings_unreadable(true);
            EXCLUDED_LOAD_LOG.failed(
                log::Level::Warn,
                format_args!("excluded app list unreadable, capture held: {}", e.kind()),
            );
            return false;
        }
    };
    match settings::seed_excluded_apps(base_dir) {
        Ok(list) => {
            if dropped > 0 {
                log::warn!("excluded app list: ignored {dropped} invalid stored ids");
            }
            exclusion.set_excluded(list);
            exclusion.set_settings_unreadable(false);
            EXCLUDED_LOAD_LOG.recovered(format_args!("excluded app list read"));
            true
        }
        Err(e) => {
            exclusion.set_settings_unreadable(true);
            EXCLUDED_LOAD_LOG.failed(
                log::Level::Warn,
                format_args!("excluded app list not saved, capture held: {}", e.kind()),
            );
            false
        }
    }
}

/// Write a new excluded list, swap it in, then call `on_change` to refresh
/// the filters. Returns whether it was stored and the list in effect. While
/// the settings file is flagged unreadable, nothing is written.
#[expect(
    clippy::disallowed_macros,
    reason = "at most one line per user list change"
)]
fn apply_exclusion_command(
    base_dir: &std::path::Path,
    exclusion: &chronicle_capture::exclusion::ExclusionState,
    ids: &[String],
    on_change: impl FnOnce(),
) -> (bool, Vec<String>) {
    if exclusion.settings_unreadable() {
        return (false, exclusion.excluded());
    }
    match settings::write_excluded_apps(base_dir, ids, true) {
        Ok(list) => {
            exclusion.set_excluded(list.clone());
            on_change();
            (true, list)
        }
        Err(e) => {
            log::warn!("excluded app list not saved: {}", e.kind());
            (false, exclusion.excluded())
        }
    }
}

/// Sleeps until `at`, or forever when there is none.
async fn due_at(at: Option<tokio::time::Instant>) {
    match at {
        Some(at) => tokio::time::sleep_until(at).await,
        None => std::future::pending().await,
    }
}

/// Takes the gate's refresh request before refreshing, so a frame dropped
/// during the refresh asks again.
async fn take_then_refresh<F, Fut>(
    exclusion: &chronicle_capture::exclusion::ExclusionState,
    refresh: F,
) where
    F: FnOnce() -> Fut,
    Fut: std::future::Future<Output = ()>,
{
    exclusion.take_refresh_request();
    refresh().await;
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_flapping_mic_helper_stores_at_most_two_lines_a_period() {
        use crate::permissions::PermissionRead as R;
        use chronicle_ipc::MicState as S;
        let limit = crate::limited_log::LimitedLog::new(module_path!());
        let mut dropped = false;
        let log = crate::test_log::start();
        for _ in 0..200 {
            super::note_mic_tick(&limit, &mut dropped, R::Unavailable, S::On, S::Off);
            super::note_mic_tick(&limit, &mut dropped, R::Authorized, S::Off, S::On);
        }
        let lines = log.take();
        let stored: Vec<_> = lines
            .iter()
            .filter(|l| l.level <= log::Level::Info && l.text.starts_with("permission tick"))
            .map(|l| l.text.as_str())
            .collect();
        assert_eq!(
            stored,
            [
                "permission tick: mic read=Unavailable, result=Off",
                "permission tick: mic read=Authorized, result=On after 1 failures",
            ],
            "{lines:#?}"
        );
    }

    #[test]
    fn real_mic_permission_changes_each_log_their_own_line() {
        use crate::permissions::PermissionRead as R;
        use chronicle_ipc::MicState as S;
        let limit = crate::limited_log::LimitedLog::new(module_path!());
        let mut dropped = false;
        let log = crate::test_log::start();
        for _ in 0..2 {
            super::note_mic_tick(&limit, &mut dropped, R::Denied, S::On, S::Off);
            super::note_mic_tick(&limit, &mut dropped, R::Authorized, S::Off, S::On);
        }
        let lines = log.take();
        let infos = crate::test_log::matching(&lines, log::Level::Info, "permission tick");
        let texts: Vec<_> = infos.iter().map(|l| l.text.as_str()).collect();
        assert_eq!(
            texts,
            [
                "permission tick: mic read=Denied, result=Off",
                "permission tick: mic read=Authorized, result=On",
                "permission tick: mic read=Denied, result=Off",
                "permission tick: mic read=Authorized, result=On",
            ]
        );
    }

    #[test]
    fn a_denied_read_after_an_unavailable_drop_makes_the_restart_a_real_change() {
        use crate::permissions::PermissionRead as R;
        use chronicle_ipc::MicState as S;
        let limit = crate::limited_log::LimitedLog::new(module_path!());
        let mut dropped = false;
        let log = crate::test_log::start();
        super::note_mic_tick(&limit, &mut dropped, R::Unavailable, S::On, S::Off);
        super::note_mic_tick(&limit, &mut dropped, R::Denied, S::Off, S::Off);
        super::note_mic_tick(&limit, &mut dropped, R::Authorized, S::Off, S::On);
        let lines = log.take();
        let infos = crate::test_log::matching(&lines, log::Level::Info, "permission tick");
        let texts: Vec<_> = infos.iter().map(|l| l.text.as_str()).collect();
        assert_eq!(
            texts,
            [
                "permission tick: mic read=Unavailable, result=Off",
                "permission tick: mic read=Authorized, result=On",
            ]
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_stuck_span_writer_costs_the_grace_and_no_more() {
        let started = tokio::time::Instant::now();
        let (held, dropped) = tokio::sync::oneshot::channel::<()>();
        let stuck = tokio::spawn(async move {
            let _held = held;
            std::future::pending::<()>().await
        });
        assert!(!super::join_span_writer(stuck, super::SPAN_GRACE).await);
        assert_eq!(started.elapsed(), super::SPAN_GRACE);
        let aborted = tokio::time::timeout(super::SPAN_GRACE, dropped).await;
        assert!(aborted.expect("the stuck writer is aborted").is_err());
        let panicked = tokio::spawn(async { panic!("forced") });
        assert!(super::join_span_writer(panicked, super::SPAN_GRACE).await);
    }

    #[tokio::test]
    async fn stop_ocr_kills_a_hung_worker_with_jobs_queued() {
        use std::time::{Duration, Instant};

        async fn wait_for(what: &str, mut done: impl FnMut() -> bool) {
            let deadline = Instant::now() + Duration::from_secs(30);
            while !done() {
                assert!(Instant::now() < deadline, "{what}");
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let config = chronicle_storage::StorageConfig {
            base_dir: dir.path().to_path_buf(),
            pool_size: 2,
        };
        let storage = super::Storage::open(config).await.unwrap();
        let pid_file = dir.path().join("pid");
        let hang = format!(
            "read -r len; dd bs=1 count=\"$len\" >/dev/null 2>&1; echo $$ > '{}'; exec sleep 600",
            pid_file.display()
        );
        let long = Duration::from_secs(600);
        let mut img = tempfile::NamedTempFile::new().unwrap();
        std::io::Write::write_all(&mut img, b"x").unwrap();
        use super::pipeline::sinks::{LiveOcr, OcrEnqueueResult, OcrJob, OcrSink, TokioOcrSink};
        let live = std::sync::Arc::new(LiveOcr::new());
        let (ocr_tx, ocr_rx) = tokio::sync::mpsc::channel(8);
        let sink = TokioOcrSink::new(ocr_tx, std::sync::Arc::clone(&live));
        for row_id in 1..=3 {
            let image_path = img.path().to_owned();
            assert!(matches!(
                sink.try_enqueue(OcrJob { row_id, image_path }),
                OcrEnqueueResult::Enqueued
            ));
        }
        let handle = tokio::spawn(super::pipeline::ocr_loop(
            std::sync::Arc::new(storage),
            ocr_rx,
            super::ocr_worker::scripted(&hang, long, long),
            std::sync::Arc::clone(&live),
        ));
        let pid = || {
            std::fs::read_to_string(&pid_file)
                .ok()?
                .trim()
                .parse::<i32>()
                .ok()
        };
        wait_for("the worker never took a job", || pid().is_some()).await;
        let pid = pid().unwrap();

        let panicked = tokio::time::timeout(Duration::from_secs(10), super::stop_ocr(handle))
            .await
            .expect("stop_ocr waited for the hung call");
        assert!(!panicked);
        // SAFETY: signal 0 sends nothing.
        let gone = || unsafe { libc::kill(pid, 0) } == -1;
        wait_for("the worker outlived stop_ocr", gone).await;
        assert!(!live.is_idle(), "the jobs it cut off still count");
        drop(sink);
    }

    /// A refresh publishes under the retention lock. With the lock held, only a
    /// sweep that runs before the first refresh can delete the file.
    #[tokio::test]
    async fn the_startup_sweep_runs_before_the_first_status_refresh() {
        use std::sync::Arc;

        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().join("audio/2020/01/01");
        std::fs::create_dir_all(&folder).unwrap();
        let orphan = folder.join("1_mic.opus");
        std::fs::write(&orphan, [0u8; 50]).unwrap();
        let config = chronicle_storage::StorageConfig {
            base_dir: dir.path().to_path_buf(),
            pool_size: 2,
        };
        let storage = Arc::new(super::Storage::open(config).await.unwrap());
        let snapshot = Arc::new(super::ArcSwap::from_pointee(
            super::ipc_handler::StorageStatusSnapshot::default(),
        ));
        let lock = Arc::new(tokio::sync::Mutex::new(()));
        let cancel = chronicle_ipc::CancellationToken::new();
        let held = lock.lock().await;
        let task = tokio::spawn(super::sweep_then_refresh_status(
            storage,
            Arc::clone(&snapshot),
            Arc::clone(&lock),
            cancel.clone(),
        ));
        let wait = std::time::Duration::from_millis(5);
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            while orphan.exists() {
                tokio::time::sleep(wait).await;
            }
        })
        .await
        .expect("the sweep must not wait for a refresh");

        drop(held);
        while snapshot.load().db_size_bytes == 0 {
            assert!(!task.is_finished());
            tokio::time::sleep(wait).await;
        }
        let status = snapshot.load();
        assert_eq!(status.total_disk_usage_bytes, status.db_size_bytes);
        cancel.cancel();
        task.await.unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn a_lasting_status_failure_logs_once_then_its_recovery() {
        let dir = tempfile::tempdir().unwrap();
        let config = chronicle_storage::StorageConfig {
            base_dir: dir.path().to_path_buf(),
            pool_size: 2,
        };
        let storage = super::Storage::open(config).await.unwrap();
        let snapshot =
            super::ArcSwap::from_pointee(super::ipc_handler::StorageStatusSnapshot::default());
        let lock = tokio::sync::Mutex::new(());
        let logs = StatusLogs::default();
        let db = rusqlite::Connection::open(dir.path().join("chronicle.db")).unwrap();
        db.execute_batch("ALTER TABLE screenshots RENAME TO hidden_shots")
            .unwrap();
        let log = crate::test_log::start();
        for _ in 0..200 {
            super::refresh_storage_status(&storage, &snapshot, &lock, &logs).await;
        }
        db.execute_batch("ALTER TABLE hidden_shots RENAME TO screenshots")
            .unwrap();
        super::refresh_storage_status(&storage, &snapshot, &lock, &logs).await;
        let lines = log.take();
        let warns =
            crate::test_log::matching(&lines, log::Level::Warn, "storage status refresh failed");
        assert_eq!(warns.len(), 1, "{lines:#?}");
        assert_eq!(warns[0].text, "storage status refresh failed: Unknown");
        let infos =
            crate::test_log::matching(&lines, log::Level::Info, "storage status refreshes again");
        assert_eq!(infos.len(), 1, "{lines:#?}");
        assert_eq!(
            infos[0].text,
            "storage status refreshes again after 200 failures"
        );
        crate::test_log::assert_no_path(&lines);
    }

    #[tokio::test(start_paused = true)]
    async fn a_lasting_retention_read_failure_keeps_the_known_value_and_logs_once() {
        let dir = tempfile::tempdir().unwrap();
        let config = chronicle_storage::StorageConfig {
            base_dir: dir.path().to_path_buf(),
            pool_size: 2,
        };
        let storage = super::Storage::open(config).await.unwrap();
        let db = rusqlite::Connection::open(dir.path().join("chronicle.db")).unwrap();
        db.execute_batch("ALTER TABLE config RENAME TO hidden_config")
            .unwrap();
        let known = chronicle_ipc::Retention::Days { value: 90 };
        let limit = crate::limited_log::LimitedLog::new(module_path!());
        let log = crate::test_log::start();
        for _ in 0..200 {
            let read = super::retention_for_snapshot(&storage, Some(known), &limit).await;
            assert_eq!(read, Some(known));
        }
        db.execute_batch("ALTER TABLE hidden_config RENAME TO config")
            .unwrap();
        super::retention_for_snapshot(&storage, Some(known), &limit).await;
        let lines = log.take();
        let warns =
            crate::test_log::matching(&lines, log::Level::Warn, "reading retention_days failed");
        assert_eq!(warns.len(), 1, "{lines:#?}");
        assert_eq!(
            warns[0].text,
            "status: reading retention_days failed, keeping the last known value \
             (Days { value: 90 }): Unknown"
        );
        let infos = crate::test_log::matching(
            &lines,
            log::Level::Info,
            "status: retention_days reads again",
        );
        assert_eq!(infos.len(), 1, "{lines:#?}");
        assert_eq!(
            infos[0].text,
            "status: retention_days reads again after 200 failures"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_lasting_retention_read_failure_logs_once_then_its_recovery() {
        let dir = tempfile::tempdir().unwrap();
        let config = chronicle_storage::StorageConfig {
            base_dir: dir.path().to_path_buf(),
            pool_size: 2,
        };
        let storage = super::Storage::open(config).await.unwrap();
        let db = rusqlite::Connection::open(dir.path().join("chronicle.db")).unwrap();
        db.execute_batch("ALTER TABLE config RENAME TO hidden_config")
            .unwrap();
        let limit = crate::limited_log::LimitedLog::new(module_path!());
        let log = crate::test_log::start();
        for _ in 0..200 {
            super::retention_for_snapshot(&storage, None, &limit).await;
        }
        db.execute_batch("ALTER TABLE hidden_config RENAME TO config")
            .unwrap();
        super::retention_for_snapshot(&storage, None, &limit).await;
        let lines = log.take();
        let warns =
            crate::test_log::matching(&lines, log::Level::Warn, "reading retention_days failed");
        assert_eq!(warns.len(), 1, "{lines:#?}");
        assert_eq!(
            warns[0].text,
            "status: reading retention_days failed with no previous value; \
             reporting it as unknown: Unknown"
        );
        let infos = crate::test_log::matching(
            &lines,
            log::Level::Info,
            "status: retention_days reads again",
        );
        assert_eq!(infos.len(), 1, "{lines:#?}");
        assert_eq!(
            infos[0].text,
            "status: retention_days reads again after 200 failures"
        );
        crate::test_log::assert_no_path(&lines);
    }

    #[tokio::test]
    async fn the_backlog_is_absent_after_a_failed_read_and_returns_after() {
        let dir = tempfile::tempdir().unwrap();
        let config = chronicle_storage::StorageConfig {
            base_dir: dir.path().to_path_buf(),
            pool_size: 2,
        };
        let storage = super::Storage::open(config).await.unwrap();
        let snapshot =
            super::ArcSwap::from_pointee(super::ipc_handler::StorageStatusSnapshot::default());
        let lock = tokio::sync::Mutex::new(());
        let logs = StatusLogs::default();
        let db = rusqlite::Connection::open(dir.path().join("chronicle.db")).unwrap();
        let zero = chronicle_storage::PendingAudio::default();

        super::refresh_storage_status(&storage, &snapshot, &lock, &logs).await;
        assert_eq!(snapshot.load().transcription_backlog, Some(zero));

        // status() still succeeds. Of the refresh's queries, only the backlog reads
        // this column.
        db.execute_batch(
            "ALTER TABLE audio_segments RENAME COLUMN transcribe_attempts TO hidden_attempts",
        )
        .unwrap();
        super::refresh_storage_status(&storage, &snapshot, &lock, &logs).await;
        assert_eq!(
            snapshot.load().transcription_backlog,
            None,
            "not the last value"
        );
        db.execute_batch(
            "ALTER TABLE audio_segments RENAME COLUMN hidden_attempts TO transcribe_attempts",
        )
        .unwrap();

        super::refresh_storage_status(&storage, &snapshot, &lock, &logs).await;
        assert_eq!(snapshot.load().transcription_backlog, Some(zero));
        // Both reads fail here.
        db.execute_batch("ALTER TABLE audio_segments RENAME TO hidden_audio")
            .unwrap();
        let mut seeded = (**snapshot.load()).clone();
        seeded.screenshot_count = 7;
        snapshot.store(Arc::new(seeded));
        super::refresh_storage_status(&storage, &snapshot, &lock, &logs).await;
        assert_eq!(snapshot.load().transcription_backlog, None);
        assert_eq!(
            snapshot.load().screenshot_count,
            7,
            "the rest stays as it was"
        );

        db.execute_batch("ALTER TABLE hidden_audio RENAME TO audio_segments")
            .unwrap();
        db.execute(
            "INSERT INTO audio_segments (start_timestamp, end_timestamp, source, audio_path)
             VALUES (1000, 31000, 'mic', '/a.opus')",
            [],
        )
        .unwrap();
        super::refresh_storage_status(&storage, &snapshot, &lock, &logs).await;
        assert_eq!(
            snapshot.load().transcription_backlog,
            Some(chronicle_storage::PendingAudio {
                segments: 1,
                audio_ms: 30_000
            })
        );
    }

    #[tokio::test]
    async fn the_boot_prime_leaves_the_backlog_to_the_refresher() {
        let dir = tempfile::tempdir().unwrap();
        let config = chronicle_storage::StorageConfig {
            base_dir: dir.path().to_path_buf(),
            pool_size: 2,
        };
        let storage = super::Storage::open(config).await.unwrap();
        rusqlite::Connection::open(dir.path().join("chronicle.db"))
            .unwrap()
            .execute(
                "INSERT INTO audio_segments (start_timestamp, end_timestamp, source, audio_path)
                 VALUES (1000, 31000, 'mic', '/a.opus')",
                [],
            )
            .unwrap();
        let primed = super::prime_storage_status(&storage).await;
        assert_eq!(primed.audio_segment_count, 1, "the prime read the status");
        assert_eq!(
            primed.transcription_backlog, None,
            "capture start must not wait on it"
        );

        let snapshot = super::ArcSwap::from_pointee(primed);
        let lock = tokio::sync::Mutex::new(());
        super::refresh_storage_status(&storage, &snapshot, &lock, &StatusLogs::default()).await;
        assert_eq!(
            snapshot.load().transcription_backlog,
            Some(chronicle_storage::PendingAudio {
                segments: 1,
                audio_ms: 30_000
            })
        );
    }

    #[tokio::test]
    async fn the_backlog_updates_when_only_the_status_read_fails() {
        let dir = tempfile::tempdir().unwrap();
        let config = chronicle_storage::StorageConfig {
            base_dir: dir.path().to_path_buf(),
            pool_size: 2,
        };
        let storage = super::Storage::open(config).await.unwrap();
        let snapshot = super::ArcSwap::from_pointee(super::ipc_handler::StorageStatusSnapshot {
            screenshot_count: 7,
            ..Default::default()
        });
        let lock = tokio::sync::Mutex::new(());
        let db = rusqlite::Connection::open(dir.path().join("chronicle.db")).unwrap();
        db.execute_batch("ALTER TABLE screenshots RENAME TO hidden_shots")
            .unwrap();
        super::refresh_storage_status(&storage, &snapshot, &lock, &StatusLogs::default()).await;
        let now = snapshot.load();
        assert_eq!(
            now.transcription_backlog,
            Some(chronicle_storage::PendingAudio::default())
        );
        assert_eq!(
            now.screenshot_count, 7,
            "a failed status leaves the rest as it was"
        );
    }

    #[tokio::test]
    async fn a_status_refresh_corrects_the_disk_use_after_a_cleanup() {
        let dir = tempfile::tempdir().unwrap();
        let config = chronicle_storage::StorageConfig {
            base_dir: dir.path().to_path_buf(),
            pool_size: 2,
        };
        let storage = super::Storage::open(config).await.unwrap();
        let snapshot =
            super::ArcSwap::from_pointee(super::ipc_handler::StorageStatusSnapshot::default());
        let lock = tokio::sync::Mutex::new(());
        let media_bytes = || {
            let s = snapshot.load();
            s.total_disk_usage_bytes - s.db_size_bytes
        };

        super::refresh_storage_status(&storage, &snapshot, &lock, &StatusLogs::default()).await;
        assert_eq!(media_bytes(), 0);
        let path = storage.allocate_screenshot_path(1_000, "1").await.unwrap();
        std::fs::write(path, [0u8; 50]).unwrap();
        super::refresh_storage_status(&storage, &snapshot, &lock, &StatusLogs::default()).await;
        assert_eq!(media_bytes(), 0, "nothing was stale");

        storage
            .run_cleanup(chronicle_storage::test_support::trusted_reading(&storage).await)
            .await
            .unwrap();
        super::refresh_storage_status(&storage, &snapshot, &lock, &StatusLogs::default()).await;
        assert_eq!(media_bytes(), 50);
    }

    /// Reading the setting before taking the lock would publish the old period
    /// over the change that held it.
    #[tokio::test]
    async fn a_status_refresh_waits_for_a_retention_change_and_then_reads_it() {
        use std::sync::Arc;

        let dir = tempfile::tempdir().unwrap();
        let config = chronicle_storage::StorageConfig {
            base_dir: dir.path().to_path_buf(),
            pool_size: 2,
        };
        let storage = Arc::new(super::Storage::open(config).await.unwrap());
        let snapshot = Arc::new(super::ArcSwap::from_pointee(
            super::ipc_handler::StorageStatusSnapshot::default(),
        ));
        let lock = Arc::new(tokio::sync::Mutex::new(()));

        let change = lock.lock().await;
        let status = storage.status().await.unwrap();
        let refresh = tokio::spawn({
            let (storage, snapshot, lock) = (
                Arc::clone(&storage),
                Arc::clone(&snapshot),
                Arc::clone(&lock),
            );
            async move {
                super::publish_storage_status(
                    &storage,
                    &snapshot,
                    &lock,
                    status,
                    None,
                    &crate::limited_log::LimitedLog::new(module_path!()),
                )
                .await
            }
        });
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        assert!(!refresh.is_finished(), "the refresh must wait for the lock");
        storage.set_config("retention_days", "90").await.unwrap();
        drop(change);

        refresh.await.unwrap();
        assert_eq!(
            snapshot.load().retention,
            Some(chronicle_ipc::Retention::Days { value: 90 })
        );
    }

    /// The fallback is what is published once the lock is free, not what was
    /// there before the change that held it.
    #[tokio::test]
    async fn a_refresh_that_cannot_read_the_period_keeps_the_published_one() {
        use std::sync::Arc;

        use chronicle_ipc::Retention;

        let with = |value| super::ipc_handler::StorageStatusSnapshot {
            retention: Some(Retention::Days { value }),
            ..Default::default()
        };
        let dir = tempfile::tempdir().unwrap();
        let config = chronicle_storage::StorageConfig {
            base_dir: dir.path().to_path_buf(),
            pool_size: 2,
        };
        let storage = Arc::new(super::Storage::open(config).await.unwrap());
        let snapshot = Arc::new(super::ArcSwap::from_pointee(with(45)));
        let lock = Arc::new(tokio::sync::Mutex::new(()));

        let change = lock.lock().await;
        let status = storage.status().await.unwrap();
        let refresh = tokio::spawn({
            let (storage, snapshot, lock) = (
                Arc::clone(&storage),
                Arc::clone(&snapshot),
                Arc::clone(&lock),
            );
            async move {
                super::publish_storage_status(
                    &storage,
                    &snapshot,
                    &lock,
                    status,
                    None,
                    &crate::limited_log::LimitedLog::new(module_path!()),
                )
                .await
            }
        });
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        snapshot.store(Arc::new(with(90)));
        rusqlite::Connection::open(dir.path().join("chronicle.db"))
            .unwrap()
            .execute_batch("DROP TABLE config")
            .unwrap();
        drop(change);

        refresh.await.unwrap();
        assert_eq!(
            snapshot.load().retention,
            Some(Retention::Days { value: 90 })
        );
    }

    #[tokio::test]
    async fn an_ocr_loop_that_ends_early_restarts_the_daemon() {
        let dir = tempfile::tempdir().unwrap();
        let config = chronicle_storage::StorageConfig {
            base_dir: dir.path().to_path_buf(),
            pool_size: 2,
        };
        let storage = std::sync::Arc::new(super::Storage::open(config).await.unwrap());
        let (ocr_tx, ocr_rx) = tokio::sync::mpsc::channel(1);
        drop(ocr_tx);
        let ended = super::pipeline::ocr_loop(
            storage,
            ocr_rx,
            super::ocr_worker::unlaunchable(),
            std::sync::Arc::new(super::pipeline::sinks::LiveOcr::new()),
        );
        let panicked = async { panic!("on purpose") };
        for mut handle in [tokio::spawn(ended), tokio::spawn(panicked)] {
            let stopped = super::ocr_loop_stopped(&mut handle).await;
            assert_eq!(stopped, super::OCR_STOPPED);
            let reason = super::fresh_process_reason(false, Some(stopped));
            assert_eq!(reason, Some("OCR loop stopped"));
        }
    }

    #[test]
    fn a_fresh_process_needs_a_poisoned_engine_or_a_stopped_task() {
        use super::fresh_process_reason;
        assert_eq!(fresh_process_reason(false, None), None);
        assert_eq!(fresh_process_reason(true, None), Some("engine poisoned"));
        assert_eq!(
            fresh_process_reason(true, Some(super::OCR_STOPPED)),
            Some("engine poisoned")
        );
    }

    #[tokio::test]
    async fn stop_ocr_reports_a_panic() {
        let handle = tokio::spawn(async { panic!("on purpose") });
        while !handle.is_finished() {
            tokio::task::yield_now().await;
        }
        assert!(super::stop_ocr(handle).await);
    }

    #[tokio::test]
    async fn the_boot_entry_lasts_until_the_boot_load_returns() {
        use crate::loop_watchdog::{LoopArm, LoopBeacon};
        let beacon = LoopBeacon::new();
        let entry = beacon.enter(LoopArm::Boot);
        let seen = super::finish_boot(&beacon, entry, async { beacon.snapshot() }).await;
        assert_eq!(seen.arm, Some(LoopArm::Boot));
        assert_ne!(seen.arm_since, 0, "Boot runs while the load is awaited");
        assert_eq!(seen.last_entry, 0, "the stall check is off during boot");
        let after = beacon.snapshot();
        assert_eq!(after.arm_since, 0, "Boot ends once the load returns");
        assert_ne!(after.last_entry, 0, "the stall check starts once boot ends");
    }

    const AGENT_PLIST: &str = include_str!("../../packaging/dev.heuss.chronicle.daemon.plist");

    #[test]
    fn the_launch_agent_runs_at_normal_priority() {
        let value = AGENT_PLIST
            .split("<key>ProcessType</key>")
            .nth(1)
            .expect("the plist sets ProcessType");
        assert!(
            value
                .trim_start()
                .starts_with("<string>Interactive</string>")
        );
    }

    #[test]
    fn exit_timeout_matches_the_launch_agent_plist() {
        let after_key = AGENT_PLIST
            .split("<key>ExitTimeOut</key>")
            .nth(1)
            .expect("the plist sets ExitTimeOut");
        let secs: u64 = after_key
            .split("<integer>")
            .nth(1)
            .and_then(|rest| rest.split("</integer>").next())
            .expect("ExitTimeOut is an integer")
            .trim()
            .parse()
            .expect("ExitTimeOut parses as seconds");
        assert_eq!(std::time::Duration::from_secs(secs), super::EXIT_TIMEOUT);
    }

    fn base_for_socket_len(total: usize) -> std::path::PathBuf {
        let name_len = 1 + SOCKET_NAME.len();
        let base = std::path::PathBuf::from(format!("/{}", "a".repeat(total - 1 - name_len)));
        assert_eq!(base.join(SOCKET_NAME).as_os_str().len(), total);
        base
    }

    #[test]
    fn a_stream_failure_tail_publishes_then_routes() {
        let gates = crate::capture_supervisor::Gates {
            sr_stale: true,
            idle_epoch: 1,
            ..Default::default()
        };
        let (mode_tx, mode_rx) =
            tokio::sync::watch::channel(crate::permission_gate::state_for(Default::default(), 0));
        let (retry_tx, _retry_rx) = tokio::sync::mpsc::channel(4);
        let mut start_retry = StartRetry::new();
        let disposition = finish_stream_failure(
            &ReconcileOutcome::StopPoisoned,
            gates,
            &mode_tx,
            3,
            &mut start_retry,
            &retry_tx,
            &crate::poison_exit_record::NoSink,
        );
        assert_eq!(disposition, BootDisposition::Exit);
        assert_eq!(
            *mode_rx.borrow(),
            crate::permission_gate::state_for(gates, 3)
        );
        let disposition = finish_stream_failure(
            &ReconcileOutcome::Stopped,
            gates,
            &mode_tx,
            3,
            &mut start_retry,
            &retry_tx,
            &crate::poison_exit_record::NoSink,
        );
        assert_eq!(disposition, BootDisposition::Continue);
    }

    #[test]
    fn first_status_takes_both_boot_reads() {
        let boot = crate::permissions::BootPermissions {
            screen: crate::permissions::ScreenRecordingStatus::Denied,
            mic: crate::permissions::PermissionRead::NotDetermined,
        };
        let snap = boot_permissions_snapshot(&boot, 42);
        assert_eq!(
            snap.screen_recording,
            chronicle_ipc::PermissionState::Denied
        );
        assert_eq!(
            snap.microphone,
            chronicle_ipc::PermissionState::NotDetermined
        );
        assert_eq!(snap.screen_recording_checked_at_ms, Some(42));
        assert_eq!(snap.microphone_checked_at_ms, Some(42));
    }

    #[test]
    fn forced_post_grant_start_failure_reaches_exit_with_4() {
        let failed = ReconcileOutcome::StartFailed {
            partial_teardown: false,
        };
        let loop_exit = crate::permission_gate::exit_after_grant(true, &failed);
        assert_eq!(loop_exit, Some(4));
        // The code `run` returns after the drain is the process exit status.
        assert_eq!(exit_code_for(after_drain(loop_exit, false)), 4);
    }

    #[test]
    fn a_loop_exit_arms_the_watchdog_with_its_code() {
        assert_eq!(exit_watchdog_code(false, None), None);
        assert_eq!(exit_watchdog_code(true, None), Some(3));
        // A post-grant start failure with no stream left exits through the
        // same graceful shutdown, under the same bound.
        assert_eq!(exit_watchdog_code(false, Some(4)), Some(4));
    }

    #[test]
    fn after_drain_codes() {
        assert_eq!(exit_code_for(after_drain(None, false)), 0);
        assert_eq!(exit_code_for(after_drain(None, true)), 1);
        assert_eq!(
            exit_code_for(after_drain(Some(4), true)),
            4,
            "a restart for permissions wins over a shutdown task failure"
        );
    }

    #[test]
    fn socket_path_of_103_bytes_is_accepted() {
        let base = base_for_socket_len(103);
        assert_eq!(checked_socket_path(&base).unwrap(), base.join(SOCKET_NAME));
    }

    #[test]
    fn socket_path_of_104_bytes_names_the_path_and_the_limit() {
        let base = base_for_socket_len(104);
        let err = checked_socket_path(&base).unwrap_err().to_string();
        assert!(
            err.contains(&base.join(SOCKET_NAME).display().to_string()),
            "{err}"
        );
        assert!(err.contains("is 104 bytes"), "{err}");
        assert!(err.contains("103-byte limit"), "{err}");
    }

    #[test]
    fn the_check_passes_a_root_too_long_only_for_assist_sock() {
        let base = base_for_socket_len(MAX_SOCKET_PATH_BYTES);
        assert!(
            base.join(crate::assist::socket::ASSIST_SOCKET_NAME)
                .as_os_str()
                .len()
                > MAX_SOCKET_PATH_BYTES,
            "assist.sock alone is too long"
        );
        assert_eq!(checked_socket_path(&base).unwrap(), base.join(SOCKET_NAME));
    }

    #[test]
    fn startup_maps_a_held_lock_to_a_clean_exit() {
        let dir = tempfile::tempdir().unwrap();
        let first = startup(instance_lock::acquire(dir.path())).unwrap();
        assert!(matches!(first, Startup::Run(_)));
        match startup(instance_lock::acquire(dir.path())).unwrap() {
            Startup::AlreadyRunning(path) => assert_eq!(path, dir.path()),
            other => panic!("expected AlreadyRunning, got {other:?}"),
        }
        drop(first);
    }

    #[test]
    fn exit_code_for_maps_ok_and_err() {
        assert_eq!(exit_code_for(Ok(0)), 0);
        assert_eq!(exit_code_for(Err(anyhow::anyhow!("boom"))), 1);
    }

    #[test]
    fn startup_propagates_an_io_lock_error() {
        let err = instance_lock::InstanceLockError::Io {
            path: std::path::PathBuf::from("/nonexistent"),
            source: std::io::Error::other("boom"),
        };
        let err = startup(Err(err)).unwrap_err();
        assert!(matches!(
            err.downcast_ref::<instance_lock::InstanceLockError>(),
            Some(instance_lock::InstanceLockError::Io { .. })
        ));
    }

    #[test]
    fn default_log_filter_admits_chronicle_info_but_not_dependency_info() {
        // The headline change of CHR-22. Built as a real Filter rather than a
        // string comparison, so this tests the behaviour rather than the spelling.
        let filter = env_filter::Builder::new().parse(DEFAULT_LOG_FILTER).build();

        // Our crates: info and above.
        for target in [
            "chronicle_daemon",
            "chronicle_daemon::permissions",
            "chronicle_audio::microphone",
            "chronicle_capture::handler",
            "chronicle_storage",
        ] {
            assert!(
                filter.enabled(&meta(log::Level::Info, target)),
                "{target} must emit at info — this is the ticket"
            );
        }

        // Dependencies: warn and above only. This is what the `chronicle`
        // prefix buys over a bare `info`.
        for target in ["reqwest::connect", "hyper::client", "rusqlite", "tokio"] {
            assert!(
                !filter.enabled(&meta(log::Level::Info, target)),
                "{target} must not emit at info"
            );
            assert!(
                filter.enabled(&meta(log::Level::Warn, target)),
                "{target} must still emit at warn"
            );
        }

        // And nothing is silenced below error anywhere.
        assert!(filter.enabled(&meta(log::Level::Error, "anything_at_all")));
    }

    /// A `log::Metadata` for one level/target pair, which is what
    /// `env_filter::Filter::enabled` takes.
    fn meta<'a>(level: log::Level, target: &'a str) -> log::Metadata<'a> {
        log::Metadata::builder().level(level).target(target).build()
    }
    use super::*;

    fn settings_mode(path: &std::path::Path, mode: u32) {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
    }

    fn gate() -> chronicle_capture::exclusion::ExclusionState {
        chronicle_capture::exclusion::ExclusionState::new(Arc::new(
            chronicle_capture::windows::MacWindows,
        ))
    }

    fn held_kind(
        state: &chronicle_capture::exclusion::ExclusionState,
    ) -> Option<chronicle_capture::exclusion::HoldKind> {
        state.hold().map(|h| h.kind)
    }

    #[test]
    fn settings_recovery_seeds_sets_the_list_and_clears_the_hold() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("settings");
        std::fs::write(&file, "capture_paused=false\n").unwrap();
        settings_mode(&file, 0o000);
        let state = gate();
        assert!(!load_excluded_apps(dir.path(), &state));
        assert_eq!(
            held_kind(&state),
            Some(chronicle_capture::exclusion::HoldKind::SettingsUnreadable)
        );
        assert!(state.excluded().is_empty());
        settings_mode(&file, 0o600);
        assert!(load_excluded_apps(dir.path(), &state));
        assert_eq!(held_kind(&state), None);
        let mut defaults: Vec<String> = settings::DEFAULT_EXCLUDED_APPS
            .iter()
            .map(|s| s.to_string())
            .collect();
        defaults.sort();
        assert_eq!(state.excluded(), defaults);
    }

    #[test]
    fn a_failed_seed_write_keeps_the_hold_until_read_and_seed_succeed() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("settings"), "capture_paused=false\n").unwrap();
        settings_mode(dir.path(), 0o500);
        let state = gate();
        let loaded = load_excluded_apps(dir.path(), &state);
        settings_mode(dir.path(), 0o700);
        assert!(!loaded, "the seed can't write into a read-only folder");
        assert_eq!(
            held_kind(&state),
            Some(chronicle_capture::exclusion::HoldKind::SettingsUnreadable)
        );
        assert!(load_excluded_apps(dir.path(), &state));
        assert_eq!(held_kind(&state), None);
        assert!(!state.excluded().is_empty());
    }

    #[tokio::test]
    async fn the_loop_takes_the_refresh_request_before_refreshing() {
        let state = chronicle_capture::exclusion::ExclusionState::new(Arc::new(
            chronicle_capture::windows::MacWindows,
        ));
        state.request_refresh();
        let seen_inside = std::cell::Cell::new(None);
        take_then_refresh(&state, || async {
            seen_inside.set(Some(state.take_refresh_request()));
            state.request_refresh();
        })
        .await;
        assert_eq!(
            seen_inside.get(),
            Some(false),
            "taken before the refresh ran"
        );
        assert!(
            state.take_refresh_request(),
            "a drop during the refresh still asks again"
        );
    }

    #[tokio::test]
    async fn ready_event_persists_variant() {
        let dir = tempfile::tempdir().unwrap();
        handle_provision_event(
            dir.path(),
            provisioning::ProvisionEvent::Ready {
                variant: chronicle_transcription::parse_variant("small").unwrap(),
            },
        );
        assert_eq!(settings::read_whisper_model(dir.path()).as_str(), "small");
    }

    #[tokio::test]
    async fn begin_model_switch_spawns_and_rejects_a_second_while_busy() {
        // Covers the event-loop arm, which no handler test can reach — the
        // handler tests supply their own fake loop.
        //
        // What makes the busy rejection deterministic is that `try_begin`'s
        // CAS runs synchronously BEFORE the spawn, so the slot is taken the
        // moment the first call returns — not the listener. The listener is
        // belt-and-braces for the day this gains `flavor = "multi_thread"`:
        // it accepts nothing, so a polled provision would park in the HTTP
        // read rather than failing fast and freeing the slot.
        let dir = tempfile::tempdir().unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let ctx = provisioning::ProvisionerContext::new_for_test_with_url(
            dir.path(),
            &format!("http://127.0.0.1:{port}/x"),
        );
        let (evt_tx, _evt_rx) = tokio::sync::mpsc::channel(4);

        let waiting = std::sync::atomic::AtomicBool::new(true);
        let (accepted, task) = begin_model_switch(
            &ctx,
            chronicle_transcription::parse_variant("small").unwrap(),
            &waiting,
            &evt_tx,
        );
        assert!(accepted, "the slot was free");
        let task = task.expect("an accepted switch starts a task");
        // Tautological on this current-thread runtime — nothing has polled
        // the task yet. Kept because it stops being free the moment someone
        // adds `flavor = "multi_thread"`, and it documents the shape.
        assert!(!task.is_finished(), "the task has not been polled yet");

        let (accepted2, task2) = begin_model_switch(
            &ctx,
            chronicle_transcription::parse_variant("base").unwrap(),
            &waiting,
            &evt_tx,
        );
        assert!(!accepted2, "one at a time — the slot is taken");
        assert!(task2.is_none(), "a rejected switch starts no task");

        task.abort();
    }

    // The handler's 20s timeout answers `ok: false` but leaves the command in
    // the channel. When a long pause/resume or power reconcile finally frees
    // the loop, it must NOT start the work: the UI was told the request was
    // rejected, so a multi-gigabyte download and an engine swap would run
    // with nobody watching and nobody informed — the silent-divergence shape
    // this branch spent three tasks closing, arriving through the one door
    // that bypasses the reply.
    #[tokio::test]
    async fn an_abandoned_model_command_starts_no_work() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = provisioning::ProvisionerContext::new_for_test(dir.path());
        let (evt_tx, _evt_rx) = tokio::sync::mpsc::channel(4);

        let abandoned = std::sync::atomic::AtomicBool::new(false);
        let (accepted, task) = begin_model_switch(
            &ctx,
            chronicle_transcription::parse_variant("small").unwrap(),
            &abandoned,
            &evt_tx,
        );
        assert!(!accepted, "nobody is waiting for this answer");
        assert!(task.is_none(), "and no download may start");

        // The slot must be left free, not consumed — otherwise one abandoned
        // command would wedge every later switch behind a phantom provision.
        let still_waiting = std::sync::atomic::AtomicBool::new(true);
        let (accepted2, task2) = begin_model_switch(
            &ctx,
            chronicle_transcription::parse_variant("base").unwrap(),
            &still_waiting,
            &evt_tx,
        );
        assert!(
            accepted2,
            "the abandoned command must not have taken the slot"
        );
        if let Some(t) = task2 {
            t.abort();
        }
    }

    #[tokio::test]
    async fn failed_provision_leaves_settings_untouched() {
        // A failing switch emits no event and must not move the persisted
        // variant — after a restart the daemon boots the last WORKING one
        // (AD-10). This drives the real provisioner rather than asserting on
        // the absence of a call, so a provision that wrongly emitted Ready on
        // failure would be caught here too.
        let dir = tempfile::tempdir().unwrap();
        settings::write_whisper_model(
            dir.path(),
            chronicle_transcription::parse_variant("base").unwrap(),
        )
        .unwrap();
        let ctx = provisioning::ProvisionerContext::new_for_test_with_url(
            dir.path(),
            "http://127.0.0.1:1/x", // refused connection → provision fails
        );
        let (evt_tx, mut evt_rx) = tokio::sync::mpsc::channel(4);
        let small = chronicle_transcription::parse_variant("small").unwrap();
        // provision() documents that the caller must already have won
        // try_begin; honour it so this test models the production pairing
        // rather than a shape no real call site uses.
        assert!(ctx.try_begin(small));
        ctx.provision(small, evt_tx).await;
        assert!(
            evt_rx.try_recv().is_err(),
            "no event from a failed provision"
        );
        assert_eq!(
            settings::read_whisper_model(dir.path()).as_str(),
            "base",
            "settings unchanged after a failed switch"
        );
    }

    #[test]
    fn only_the_notice_that_won_the_cas_acts() {
        use chronicle_capture::StopCause;
        assert_eq!(triage_stop_notice(false, true, -3817), StopTriage::Ignore);
        assert_eq!(triage_stop_notice(false, true, -3821), StopTriage::Ignore);
        assert_eq!(
            triage_stop_notice(true, true, -3817),
            StopTriage::Act(StopCause::UserStopped)
        );
        assert_eq!(
            triage_stop_notice(true, true, -3821),
            StopTriage::Act(StopCause::Other)
        );
        assert_eq!(
            triage_stop_notice(true, false, -3817),
            StopTriage::Act(StopCause::Other)
        );
    }

    fn failed() -> ReconcileOutcome {
        ReconcileOutcome::StartFailed {
            partial_teardown: false,
        }
    }

    #[tokio::test(start_paused = true)]
    async fn start_failed_arms_a_retry_nudge() {
        let (tx, mut rx) = tokio::sync::mpsc::channel::<u64>(4);
        let mut retry = StartRetry::new();

        note_reconcile_outcome(&failed(), &mut retry, &tx);

        assert_eq!(retry.attempt(), 1, "StartFailed must consume one attempt");
        // Paused-clock sleeps auto-advance to the earliest deadline, so these
        // bracket the 5 s backoff deterministically — and a never-spawned
        // sleeper fails the second assert instead of hanging a recv().await.
        tokio::time::sleep(Duration::from_secs(4)).await;
        assert!(
            rx.try_recv().is_err(),
            "nudge must not fire before the 5s backoff"
        );
        tokio::time::sleep(Duration::from_secs(2)).await;
        assert_eq!(
            rx.try_recv().ok(),
            Some(retry.generation()),
            "nudge must fire once the backoff elapses, carrying its generation"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn exhausted_budget_enters_the_fallback() {
        let (tx, mut rx) = tokio::sync::mpsc::channel::<u64>(4);
        let mut retry = StartRetry::new();
        for _ in 0..StartRetry::MAX_ATTEMPTS {
            let _ = retry.arm();
        }

        note_reconcile_outcome(&failed(), &mut retry, &tx);

        assert_eq!(
            retry.attempt(),
            StartRetry::MAX_ATTEMPTS,
            "the fallback doesn't count attempts"
        );
        // sleep(), not advance(): going idle auto-advances to the earliest
        // deadline, so a sleeper armed too early fires inside this sleep.
        tokio::time::sleep(Duration::from_secs(29)).await;
        assert!(rx.try_recv().is_err(), "the fallback waits 30 s");
        tokio::time::sleep(Duration::from_secs(2)).await;
        assert_eq!(rx.try_recv().ok(), Some(retry.generation()));

        note_reconcile_outcome(&failed(), &mut retry, &tx);
        tokio::time::sleep(Duration::from_secs(29)).await;
        assert!(rx.try_recv().is_err(), "each fallback tick is 30 s apart");
        tokio::time::sleep(Duration::from_secs(2)).await;
        assert!(rx.try_recv().is_ok());
    }

    #[tokio::test(start_paused = true)]
    async fn a_reset_makes_pending_retries_stale() {
        let (tx, mut rx) = tokio::sync::mpsc::channel::<u64>(4);
        let mut retry = StartRetry::new();
        for _ in 0..StartRetry::MAX_ATTEMPTS {
            let _ = retry.arm();
        }
        note_reconcile_outcome(&failed(), &mut retry, &tx);
        let stale = retry.generation();

        // A NoChange outcome ends the fallback, then a later start fails.
        note_reconcile_outcome(&ReconcileOutcome::NoChange, &mut retry, &tx);
        note_reconcile_outcome(&failed(), &mut retry, &tx);

        tokio::time::sleep(Duration::from_secs(31)).await;
        let mut got = Vec::new();
        while let Ok(g) = rx.try_recv() {
            got.push(g);
        }
        assert_eq!(got, vec![retry.generation(), stale]);
        assert!(retry_is_current(got[0], &retry));
        assert!(
            !retry_is_current(got[1], &retry),
            "the fallback tick from before the NoChange is stale"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn any_other_outcome_ends_the_fallback() {
        // A start that succeeds reconciles to Started. A pause, a sleep or a
        // lock stops a runtime (Stopped) or finds none to stop (NoChange).
        for outcome in [
            ReconcileOutcome::Started,
            ReconcileOutcome::Stopped,
            ReconcileOutcome::NoChange,
        ] {
            let (tx, mut rx) = tokio::sync::mpsc::channel::<u64>(4);
            let mut retry = StartRetry::new();
            for _ in 0..StartRetry::MAX_ATTEMPTS {
                let _ = retry.arm();
            }
            note_reconcile_outcome(&failed(), &mut retry, &tx);

            note_reconcile_outcome(&outcome, &mut retry, &tx);

            tokio::time::sleep(Duration::from_secs(31)).await;
            let tick = rx.try_recv().expect("the armed tick still fires");
            assert!(
                !retry_is_current(tick, &retry),
                "{outcome:?} must make the pending fallback tick stale"
            );
            assert_eq!(
                retry.arm(),
                RetryStep::Backoff(Duration::from_secs(5)),
                "{outcome:?} must end the fallback"
            );
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_second_failure_supersedes_the_pending_retry() {
        let (tx, mut rx) = tokio::sync::mpsc::channel::<u64>(4);
        let mut retry = StartRetry::new();

        // A retry is pending when an IPC resume fails again.
        note_reconcile_outcome(&failed(), &mut retry, &tx);
        let first = retry.generation();
        note_reconcile_outcome(&failed(), &mut retry, &tx);

        tokio::time::sleep(Duration::from_secs(11)).await;
        let mut got = Vec::new();
        while let Ok(g) = rx.try_recv() {
            got.push(g);
        }
        assert_eq!(got, vec![first, retry.generation()]);
        assert!(
            !retry_is_current(first, &retry),
            "only the latest retry acts"
        );
        assert!(retry_is_current(got[1], &retry));
    }

    #[tokio::test(start_paused = true)]
    async fn a_locked_screen_rechecks_every_60s() {
        let mut tick = lock_recheck_interval();
        let start = tokio::time::Instant::now();
        lock_recheck_due(true, &mut tick).await;
        assert_eq!(start.elapsed(), LOCK_RECHECK_PERIOD);
        lock_recheck_due(true, &mut tick).await;
        assert_eq!(start.elapsed(), 2 * LOCK_RECHECK_PERIOD);
    }

    #[tokio::test(start_paused = true)]
    async fn an_unlocked_screen_never_rechecks() {
        let mut tick = lock_recheck_interval();
        assert!(
            tokio::time::timeout(Duration::from_secs(120), lock_recheck_due(false, &mut tick))
                .await
                .is_err()
        );
    }

    #[tokio::test(start_paused = true)]
    async fn non_failure_outcomes_reset_the_budget() {
        let (tx, _rx) = tokio::sync::mpsc::channel::<u64>(4);

        for outcome in [
            ReconcileOutcome::Started,
            ReconcileOutcome::Stopped,
            ReconcileOutcome::NoChange,
        ] {
            let mut retry = StartRetry::new();
            let _ = retry.arm();
            let _ = retry.arm();
            assert_eq!(retry.attempt(), 2);

            note_reconcile_outcome(&outcome, &mut retry, &tx);

            assert_eq!(
                retry.attempt(),
                0,
                "{outcome:?} must end the incident and restore the budget"
            );
        }
    }

    fn poisoned() -> ReconcileOutcome {
        ReconcileOutcome::StartFailed {
            partial_teardown: true,
        }
    }

    #[tokio::test(start_paused = true)]
    async fn boot_recoverable_failure_continues_and_arms_a_retry() {
        let (tx, mut rx) = tokio::sync::mpsc::channel::<u64>(4);
        let mut retry = StartRetry::new();

        let d = route_reconcile_outcome(
            &failed(),
            &mut retry,
            &tx,
            &crate::poison_exit_record::NoSink,
        );

        assert_eq!(d, BootDisposition::Continue);
        assert_eq!(retry.attempt(), 1);
        tokio::time::sleep(Duration::from_secs(4)).await;
        assert!(
            rx.try_recv().is_err(),
            "nudge must not fire before the 5s backoff"
        );
        tokio::time::sleep(Duration::from_secs(2)).await;
        assert!(
            rx.try_recv().is_ok(),
            "nudge must fire once the backoff elapses"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn boot_poisoned_failure_exits_without_arming() {
        let (tx, mut rx) = tokio::sync::mpsc::channel::<u64>(4);
        let mut retry = StartRetry::new();

        let d = route_reconcile_outcome(
            &poisoned(),
            &mut retry,
            &tx,
            &crate::poison_exit_record::NoSink,
        );

        assert_eq!(d, BootDisposition::Exit);
        assert_eq!(retry.attempt(), 0);
        tokio::time::sleep(Duration::from_secs(120)).await;
        assert!(rx.try_recv().is_err(), "an exit must not arm a retry");
    }

    #[tokio::test(start_paused = true)]
    async fn non_failure_outcomes_continue_without_arming() {
        let (tx, mut rx) = tokio::sync::mpsc::channel::<u64>(4);
        for outcome in [
            ReconcileOutcome::Started,
            ReconcileOutcome::Stopped,
            ReconcileOutcome::NoChange,
        ] {
            let mut retry = StartRetry::new();

            let d = route_reconcile_outcome(
                &outcome,
                &mut retry,
                &tx,
                &crate::poison_exit_record::NoSink,
            );

            assert_eq!(d, BootDisposition::Continue, "{outcome:?}");
            assert_eq!(retry.attempt(), 0, "{outcome:?}");
        }
        tokio::time::sleep(Duration::from_secs(120)).await;
        assert!(rx.try_recv().is_err(), "no outcome here may arm a retry");
    }

    #[tokio::test(start_paused = true)]
    async fn poison_exits_after_the_budget_runs_out() {
        let (tx, _rx) = tokio::sync::mpsc::channel::<u64>(8);
        let mut retry = StartRetry::new();

        for _ in 0..=StartRetry::MAX_ATTEMPTS {
            let d = route_reconcile_outcome(
                &failed(),
                &mut retry,
                &tx,
                &crate::poison_exit_record::NoSink,
            );
            assert_eq!(d, BootDisposition::Continue);
        }
        let d = route_reconcile_outcome(
            &poisoned(),
            &mut retry,
            &tx,
            &crate::poison_exit_record::NoSink,
        );

        assert_eq!(d, BootDisposition::Exit);
    }

    #[tokio::test(start_paused = true)]
    async fn poison_after_a_no_change_exits() {
        let (tx, _rx) = tokio::sync::mpsc::channel::<u64>(4);
        let mut retry = StartRetry::new();

        let first = route_reconcile_outcome(
            &ReconcileOutcome::NoChange,
            &mut retry,
            &tx,
            &crate::poison_exit_record::NoSink,
        );
        let second = route_reconcile_outcome(
            &poisoned(),
            &mut retry,
            &tx,
            &crate::poison_exit_record::NoSink,
        );

        assert_eq!(first, BootDisposition::Continue);
        assert_eq!(second, BootDisposition::Exit);
        assert_eq!(retry.attempt(), 0, "the exit must not arm a retry");
    }

    #[tokio::test(start_paused = true)]
    async fn wake_incident_poisoned_outcome_exits() {
        let (tx, mut rx) = tokio::sync::mpsc::channel::<u64>(4);
        let mut retry = StartRetry::new();

        let started = route_reconcile_outcome(
            &ReconcileOutcome::Started,
            &mut retry,
            &tx,
            &crate::poison_exit_record::NoSink,
        );
        let d = route_reconcile_outcome(
            &poisoned(),
            &mut retry,
            &tx,
            &crate::poison_exit_record::NoSink,
        );

        assert_eq!(started, BootDisposition::Continue);
        assert_eq!(
            d,
            BootDisposition::Exit,
            "a poisoned start after a success exits"
        );
        assert_eq!(retry.attempt(), 0);
        tokio::time::sleep(Duration::from_secs(120)).await;
        assert!(rx.try_recv().is_err(), "an exit must not arm a retry");
    }

    #[tokio::test(start_paused = true)]
    async fn exit_records_before_returning() {
        use crate::poison_exit_record::{PoisonReason, SeenSink};
        let (tx, _rx) = tokio::sync::mpsc::channel::<u64>(8);
        for (outcome, expected) in [
            (
                ReconcileOutcome::StopPoisoned,
                Some(PoisonReason::StopPoisoned),
            ),
            (poisoned(), Some(PoisonReason::StartPoisoned)),
            (failed(), None),
            (ReconcileOutcome::Started, None),
            (ReconcileOutcome::Stopped, None),
            (ReconcileOutcome::NoChange, None),
        ] {
            let sink = SeenSink::default();
            let mut retry = StartRetry::new();
            let d = route_reconcile_outcome(&outcome, &mut retry, &tx, &sink);
            let seen = sink.0.lock().unwrap().clone();
            assert_eq!(
                seen,
                expected.into_iter().collect::<Vec<_>>(),
                "{outcome:?}"
            );
            let want = if expected.is_some() {
                BootDisposition::Exit
            } else {
                BootDisposition::Continue
            };
            assert_eq!(d, want, "{outcome:?}");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_poisoned_start_after_a_grant_exits_with_3_and_records() {
        use crate::poison_exit_record::{PoisonReason, SeenSink};
        let (tx, _rx) = tokio::sync::mpsc::channel::<u64>(4);
        let sink = SeenSink::default();
        let mut retry = StartRetry::new();

        assert_eq!(
            crate::permission_gate::exit_after_grant(true, &poisoned()),
            None
        );
        let d = route_reconcile_outcome(&poisoned(), &mut retry, &tx, &sink);

        assert_eq!(d, BootDisposition::Exit);
        assert_eq!(*sink.0.lock().unwrap(), vec![PoisonReason::StartPoisoned]);
        assert_eq!(exit_watchdog_code(true, None), Some(3));
        let clean = SeenSink::default();
        assert_eq!(
            crate::permission_gate::exit_after_grant(true, &failed()),
            Some(4),
            "a clean failure after a grant keeps code 4"
        );
        let _ = route_reconcile_outcome(&failed(), &mut StartRetry::new(), &tx, &clean);
        assert!(
            clean.0.lock().unwrap().is_empty(),
            "a clean failure records nothing"
        );
    }

    #[test]
    fn on_stop_poisoned_records_before_the_watchdog() {
        struct OrderSink(Arc<std::sync::Mutex<Vec<&'static str>>>);
        impl crate::poison_exit_record::PoisonExitSink for OrderSink {
            fn record(&self, _: crate::poison_exit_record::PoisonReason) {
                self.0.lock().unwrap().push("record");
            }
        }
        let order = Arc::new(std::sync::Mutex::new(Vec::new()));
        let spawned = Arc::clone(&order);
        let hook = stop_poisoned_hook(Arc::new(OrderSink(Arc::clone(&order))), move || {
            spawned.lock().unwrap().push("watchdog");
        });

        hook();

        assert_eq!(*order.lock().unwrap(), vec!["record", "watchdog"]);
    }

    #[tokio::test(start_paused = true)]
    async fn stop_hook_then_router_records_once() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(crate::poison_exit_record::RECORD_NAME);
        let file = Arc::new(crate::poison_exit_record::fixed_file(
            path.clone(),
            "B1",
            1_767_225_600_000,
        ));
        let hook = stop_poisoned_hook(
            Arc::clone(&file) as Arc<dyn crate::poison_exit_record::PoisonExitSink>,
            || {},
        );
        let (tx, _rx) = tokio::sync::mpsc::channel::<u64>(4);
        let mut retry = StartRetry::new();

        hook();
        let d = route_reconcile_outcome(&ReconcileOutcome::StopPoisoned, &mut retry, &tx, &*file);

        assert_eq!(d, BootDisposition::Exit);
        assert_eq!(crate::poison_exit_record::entries(&path), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn stop_poisoned_exits_at_any_time() {
        let (tx, mut rx) = tokio::sync::mpsc::channel::<u64>(4);
        for before in [None, Some(ReconcileOutcome::Started)] {
            let mut retry = StartRetry::new();
            if let Some(outcome) = &before {
                let _ = route_reconcile_outcome(
                    outcome,
                    &mut retry,
                    &tx,
                    &crate::poison_exit_record::NoSink,
                );
            }

            let d = route_reconcile_outcome(
                &ReconcileOutcome::StopPoisoned,
                &mut retry,
                &tx,
                &crate::poison_exit_record::NoSink,
            );

            assert_eq!(d, BootDisposition::Exit, "after {before:?}");
            assert_eq!(retry.attempt(), 0, "an exit must not consume an attempt");
        }
        tokio::time::sleep(Duration::from_secs(120)).await;
        assert!(
            rx.try_recv().is_err(),
            "an exit must not spawn a retry nudge"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_cleanup_task_that_finishes_inside_the_grace_is_not_a_failure() {
        let handle = tokio::spawn(async { Ok(()) });
        assert!(!join_cleanup_task(handle, std::time::Duration::from_secs(2)).await);
    }

    #[tokio::test(start_paused = true)]
    async fn a_panicking_cleanup_task_sets_shutdown_failed() {
        let handle = tokio::spawn(async { panic!("worker died") });
        assert!(join_cleanup_task(handle, std::time::Duration::from_secs(2)).await);
    }

    #[tokio::test(start_paused = true)]
    async fn a_cleanup_task_that_outlives_the_grace_is_still_awaited() {
        // A late `Err` still reaches the caller. This does NOT on its own
        // prove the handle is borrowed: an implementation that consumes it and
        // reports every timeout as a failure returns `true` here too. Its
        // companion below is the other half — together they bracket the detach.
        //
        // It is load-bearing on its own terms too: the only test of the
        // `Ok(Err(..))` classification arm. Delete it and that arm can return
        // `false`, so a cleanup that failed with a real StorageError exits 0.
        //
        // `tokio::time::sleep`, never `advance()` — going idle auto-advances to
        // the earliest deadline, which is what makes the timeout fire before
        // the task does.
        let handle = tokio::spawn(async {
            tokio::time::sleep(std::time::Duration::from_secs(10)).await;
            Err(chronicle_storage::StorageError::Other(
                "late failure".into(),
            ))
        });

        assert!(
            join_cleanup_task(handle, std::time::Duration::from_secs(2)).await,
            "the late Err must still reach the caller after the grace expires"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_late_but_successful_cleanup_is_not_reported_as_a_failure() {
        // The other half of the bracket. A consumed handle detaches
        // the task, so the caller never learns it succeeded and can only report
        // the timeout as a failure — which this catches and the test above,
        // asserting `true`, cannot.
        let handle = tokio::spawn(async {
            tokio::time::sleep(std::time::Duration::from_secs(10)).await;
            Ok(())
        });

        assert!(
            !join_cleanup_task(handle, std::time::Duration::from_secs(2)).await,
            "a task that finishes cleanly after the grace is not a failure"
        );
    }

    #[test]
    fn the_stop_signal_follows_its_token() {
        // Two asserts, because the predicate has exactly two states and an
        // inverted `is_cancelled()` passes either one alone. Nothing else in
        // the suite reads this predicate: `FakeOps` ignores it, so a flipped
        // sense would leave the whole workspace green and cleanup would refuse
        // to run at all while the daemon was healthy.
        let cancel = chronicle_ipc::CancellationToken::new();
        let stop = cancellation_stop_signal(&cancel);

        assert!(!stop(), "must not stop before cancellation");
        cancel.cancel();
        assert!(stop(), "must stop once cancelled");
    }

    #[test]
    fn exclusion_command_writes_then_swaps_then_requests_refresh() {
        let dir = tempfile::tempdir().unwrap();
        let state = gate();
        let refreshed = std::cell::Cell::new(false);
        let ids = vec!["com.example.b".to_string(), "com.example.a".to_string()];
        let (ok, list) = apply_exclusion_command(dir.path(), &state, &ids, || {
            assert_eq!(state.excluded(), ["com.example.a", "com.example.b"]);
            refreshed.set(true);
        });
        assert!(ok && refreshed.get());
        assert_eq!(list, ["com.example.a", "com.example.b"]);
        match settings::read_excluded_apps(dir.path()).unwrap() {
            settings::ExcludedRead::Read { ids, seeded, .. } => {
                assert_eq!(ids, list);
                assert!(seeded);
            }
            settings::ExcludedRead::FirstRun => panic!("nothing was written"),
        }
    }

    #[test]
    fn set_excluded_apps_is_refused_while_settings_are_unreadable() {
        let dir = tempfile::tempdir().unwrap();
        let state = gate();
        state.set_excluded(["com.example.a".to_string()]);
        state.set_settings_unreadable(true);
        let (ok, list) =
            apply_exclusion_command(dir.path(), &state, &["com.example.b".into()], || {
                panic!("no refresh")
            });
        assert!(!ok);
        assert_eq!(list, ["com.example.a"]);
        assert!(matches!(
            settings::read_excluded_apps(dir.path()).unwrap(),
            settings::ExcludedRead::FirstRun
        ));
    }

    #[test]
    fn a_failed_list_write_keeps_the_old_list_and_refreshes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("settings"), "capture_paused=false\n").unwrap();
        let state = gate();
        state.set_excluded(["com.example.a".to_string()]);
        settings_mode(dir.path(), 0o500);
        let (ok, list) =
            apply_exclusion_command(dir.path(), &state, &["com.example.b".into()], || {
                panic!("no refresh after a failed write")
            });
        settings_mode(dir.path(), 0o700);
        assert!(!ok);
        assert_eq!(list, ["com.example.a"]);
        assert_eq!(
            state.excluded(),
            ["com.example.a"],
            "swapped only after the write"
        );
    }
}
