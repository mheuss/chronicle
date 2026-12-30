//! Re-feeds audio rows that were never transcribed through `transcribe_loop`.
//!
//! A row is pending while `Storage::pending_transcriptions` returns it: no
//! `whisper_model`, no transcript, and fewer than `MAX_TRANSCRIBE_ATTEMPTS`
//! attempts. That predicate is the checkpoint, so a restart resumes
//! with nothing extra stored.

use std::sync::Arc;
use std::sync::atomic::{AtomicU8, Ordering};
use std::time::Duration;

use chronicle_ipc::{BackfillState, CancellationToken};
use chronicle_storage::{MAX_TRANSCRIBE_ATTEMPTS, Storage};
use tokio::sync::{mpsc, oneshot};

use crate::pipeline::sinks::{BackfillJob, BackfillOutcome, LiveOcr};
use crate::provisioning::EngineHandle;

/// How often to look for a loaded model while none is loaded.
pub const IDLE_POLL: Duration = Duration::from_secs(30);
/// Wait between passes. A pass tries each row at most once, so this also
/// spaces retries.
pub const PASS_INTERVAL: Duration = Duration::from_secs(600);
/// How often to read the power source again while waiting at the gate. Matches
/// the OCR backfill.
pub const POWER_RECHECK: Duration = Duration::from_secs(60);
/// Rows read per query.
const BATCH: u32 = 32;

/// What the backfill waits for before it sends each row (CHR-73): external
/// power and an idle live OCR, the same rule as the OCR backfill. On external
/// power, the backfill runs even while the screen is locked or capture is
/// paused.
pub struct BackfillGate {
    on_external_power: Arc<dyn Fn() -> bool + Send + Sync>,
    live: Arc<LiveOcr>,
}

impl BackfillGate {
    pub fn new(
        on_external_power: impl Fn() -> bool + Send + Sync + 'static,
        live: Arc<LiveOcr>,
    ) -> Self {
        Self {
            on_external_power: Arc::new(on_external_power),
            live,
        }
    }

    /// The same rule as a check the worker can run without waiting.
    fn ready(&self) -> Arc<dyn Fn() -> bool + Send + Sync> {
        let power = Arc::clone(&self.on_external_power);
        let live = Arc::clone(&self.live);
        Arc::new(move || power() && live.is_idle())
    }

    /// Returns `true` once the Mac is on external power and live OCR is idle,
    /// or `false` when `cancel` fires first. The worker checks `ready` again
    /// before it starts the row it sends.
    async fn wait(&self, status: &BackfillStatus, cancel: &CancellationToken) -> bool {
        loop {
            if !(self.on_external_power)() {
                status.set(BackfillState::WaitingForPower);
                #[expect(clippy::disallowed_macros, reason = "once per power change")]
                {
                    log::info!("transcription backfill is paused until external power is back");
                }
                while !(self.on_external_power)() {
                    tokio::select! {
                        biased;
                        _ = cancel.cancelled() => return false,
                        _ = tokio::time::sleep(POWER_RECHECK) => {}
                    }
                }
                #[expect(clippy::disallowed_macros, reason = "once per power change")]
                {
                    log::info!("transcription backfill resumes on external power");
                }
            }
            status.set(BackfillState::WaitingForLiveOcr);
            // Wait for live OCR's notification. Time out to read the power source again.
            let idle = tokio::select! {
                biased;
                _ = cancel.cancelled() => return false,
                idle = tokio::time::timeout(POWER_RECHECK, self.live.idle()) => idle.is_ok(),
            };
            if idle && (self.on_external_power)() && self.live.is_idle() {
                return true;
            }
        }
    }
}

/// The backfill loop's current phase (CHR-73). The loop sets it on entering
/// each phase. It is not a live reading of power or live OCR.
#[derive(Default)]
pub struct BackfillStatus(AtomicU8);

const PHASES: [BackfillState; 5] = [
    BackfillState::Idle,
    BackfillState::Working,
    BackfillState::WaitingForPower,
    BackfillState::WaitingForLiveOcr,
    BackfillState::NoModel,
];

impl BackfillStatus {
    pub fn get(&self) -> BackfillState {
        PHASES
            .get(usize::from(self.0.load(Ordering::Relaxed)))
            .copied()
            .unwrap_or(BackfillState::Idle)
    }

    /// `Unknown` is not a phase the loop enters, so it stores as `Idle`.
    pub(crate) fn set(&self, state: BackfillState) {
        let raw = PHASES.iter().position(|p| *p == state).unwrap_or(0);
        self.0
            .store(u8::try_from(raw).unwrap_or(0), Ordering::Relaxed);
    }
}

/// How a pass ended.
enum PassEnd {
    /// Out of rows, stopped at an engine failure, or the query failed.
    Done,
    /// Cancelled, or the worker is gone.
    Stopped,
}

/// Send pending rows to `transcribe_loop` one at a time while a model is
/// loaded, each after `gate` opens, until `cancel` fires.
pub async fn backfill_loop(
    engine: Arc<EngineHandle>,
    storage: Arc<Storage>,
    tx: mpsc::Sender<BackfillJob>,
    gate: BackfillGate,
    status: Arc<BackfillStatus>,
    cancel: CancellationToken,
) {
    loop {
        // The pass decides the wait, so a model that loads between two checks
        // still gets `IDLE_POLL`, not a full `PASS_INTERVAL`.
        let wait = if engine.is_loaded() {
            match run_pass(&storage, &tx, &gate, &status, &cancel).await {
                PassEnd::Stopped => break,
                PassEnd::Done => {
                    status.set(BackfillState::Idle);
                    PASS_INTERVAL
                }
            }
        } else {
            status.set(BackfillState::NoModel);
            IDLE_POLL
        };
        tokio::select! {
            biased;
            _ = cancel.cancelled() => break,
            _ = tokio::time::sleep(wait) => {}
        }
    }
    status.set(BackfillState::Idle);
    #[expect(clippy::disallowed_macros, reason = "once per loop end")]
    {
        log::info!("Backfill loop exiting");
    }
}

/// One walk over the pending rows in id order. A row is sent again only after
/// a `NotNow` reply.
async fn run_pass(
    storage: &Storage,
    tx: &mpsc::Sender<BackfillJob>,
    gate: &BackfillGate,
    status: &BackfillStatus,
    cancel: &CancellationToken,
) -> PassEnd {
    let mut cursor = 0;
    let mut sent = 0usize;
    let mut skipped = 0usize;
    let end = 'pass: loop {
        // Cancel-aware: the query waits on the connection pool. A dropped
        // query finishes on its blocking thread and changes nothing.
        let listed = tokio::select! {
            biased;
            _ = cancel.cancelled() => break 'pass PassEnd::Stopped,
            listed = storage.pending_transcriptions(cursor, MAX_TRANSCRIBE_ATTEMPTS, BATCH) => listed,
        };
        let rows = match listed {
            Ok(rows) => rows,
            Err(e) => {
                #[expect(clippy::disallowed_macros, reason = "ends the pass, once per pass")]
                {
                    log::warn!("backfill could not list pending segments: {e}");
                }
                break PassEnd::Done;
            }
        };
        if rows.is_empty() {
            break PassEnd::Done;
        }
        for row in rows {
            cursor = row.id;
            // A NotNow reply sends the same row back through the gate.
            let outcome = loop {
                if !gate.wait(status, cancel).await {
                    break 'pass PassEnd::Stopped;
                }
                status.set(BackfillState::Working);
                let (reply_tx, reply_rx) = oneshot::channel();
                let job = BackfillJob {
                    row_id: row.id,
                    audio_path: row.audio_path.clone(),
                    reply: reply_tx,
                    cancel: cancel.clone(),
                    ready: gate.ready(),
                };
                let delivered = tokio::select! {
                    biased;
                    _ = cancel.cancelled() => false,
                    result = tx.send(job) => result.is_ok(),
                };
                if !delivered {
                    break 'pass PassEnd::Stopped;
                }
                let outcome = tokio::select! {
                    biased;
                    _ = cancel.cancelled() => None,
                    reply = reply_rx => reply.ok(),
                };
                if !matches!(outcome, Some(BackfillOutcome::NotNow)) {
                    break outcome;
                }
            };
            sent += 1;
            match outcome {
                None => break 'pass PassEnd::Stopped,
                Some(BackfillOutcome::EngineFailed) => {
                    #[expect(clippy::disallowed_macros, reason = "ends the pass, once per pass")]
                    {
                        log::warn!(
                            "backfill pass stopped at segment {} after an engine failure",
                            row.id
                        );
                    }
                    break 'pass PassEnd::Done;
                }
                Some(BackfillOutcome::Skipped) => skipped += 1,
                Some(_) => {}
            }
        }
    };
    if sent > 0 {
        #[expect(clippy::disallowed_macros, reason = "once per pass")]
        {
            log::info!("backfill pass sent {sent} segment(s), {skipped} skipped");
        }
    }
    end
}
