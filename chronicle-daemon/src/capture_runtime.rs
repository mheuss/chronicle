//! Lifecycle wrapper around CaptureEngine + its downstream consumer tasks.
//!
//! Without this wrapper, naively cycling `CaptureEngine::start()` between
//! pauses orphans `capture_store_loop` — the old engine's `frame_rx`
//! channel closes when the engine drops, the loop exits, and the next
//! engine's frames have no consumer. `CaptureRuntime` keeps the engine,
//! the store loop's JoinHandle, and the OCR loop's JoinHandle together.
//! Pause stops them together. If a loop is still running when
//! `STOP_JOIN_LIMIT` runs out, `stop` detaches that loop instead. Resume
//! constructs a fresh set either way.
//!
//! Shutdown semantics:
//! - `stop().await`: explicit, deterministic. Stops the engine
//!   synchronously, then DROPS the engine (which closes its `_sender`
//!   field and lets the frame channel close), then awaits both downstream
//!   joins for up to `STOP_JOIN_LIMIT` and detaches either loop still
//!   running. The store loop exits when its receiver sees the closed
//!   channel; the OCR loop exits when the store loop drops its sender.
//!   Dropping the engine before awaiting is load-bearing: `engine.stop()`
//!   alone does NOT close the frame channel, because the engine keeps a
//!   `Sender` clone alive in `_sender` until the engine itself drops.
//!   A poisoned engine stop aborts the joins instead, because a surviving
//!   stream can keep the channel open.
//! - `drop` without `stop`: aborts both JoinHandles via `JoinHandle::abort`
//!   for best-effort cleanup. The engine's own `Drop` impl tears down
//!   SCStreams. Final state is not guaranteed clean — prefer `stop().await`.

use std::path::PathBuf;
use std::sync::Arc;

use chronicle_capture::{CaptureConfig, CaptureEngine, CaptureError};
use chronicle_storage::Storage;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

use crate::ocr_worker::OcrClient;
use crate::pipeline;
use crate::pipeline::counters::PipelineCounters;
use crate::pipeline::sinks::{AppMetadataProvider, OcrSink};

/// Errors a `CaptureRuntime` can produce.
#[derive(Debug, thiserror::Error)]
pub enum CaptureRuntimeError {
    #[error("capture engine: {0}")]
    Engine(#[from] CaptureError),
}

pub type Result<T> = std::result::Result<T, CaptureRuntimeError>;

/// Owns the capture engine and the downstream tasks that consume its frames.
///
/// The engine and handles are wrapped in `Option` so `stop()` can `.take()`
/// them — `JoinHandle::await` consumes the handle by move, and dropping the
/// engine before awaiting is required to close its `_sender` field. Rust
/// forbids moving fields out of a `Drop` type, so `Option::take` is the
/// idiom. After a clean `stop()` the options are `None`, so the `Drop` impl
/// finds nothing to abort and the engine is already gone.
pub struct CaptureRuntime<'a, M: AppMetadataProvider + 'static + ?Sized> {
    engine: Option<CaptureEngine<'a>>,
    store_handle: Option<JoinHandle<()>>,
    ocr_handle: Option<JoinHandle<()>>,
    /// Anchors the type parameter without holding a value.
    _meta_marker: std::marker::PhantomData<Arc<M>>,
}

impl<'a, M: AppMetadataProvider + 'static + ?Sized> CaptureRuntime<'a, M> {
    /// Construct the engine, take its frame_rx, and spawn the store + OCR loops.
    pub fn start(
        config: CaptureConfig<'a>,
        storage: Arc<Storage>,
        meta: Arc<M>,
        counters: Arc<PipelineCounters>,
        ocr_channel_capacity: usize,
    ) -> Result<Self> {
        let (engine, frame_rx) = CaptureEngine::start(config)?;

        let (ocr_tx, ocr_rx) = mpsc::channel::<(i64, PathBuf)>(ocr_channel_capacity);
        let ocr_sink: Arc<dyn OcrSink> = Arc::new(pipeline::sinks::TokioOcrSink(ocr_tx));

        let store_storage = Arc::clone(&storage);
        let store_meta = Arc::clone(&meta);
        let store_counters = Arc::clone(&counters);
        let store_handle = tokio::spawn(pipeline::capture_store_loop(
            store_storage,
            frame_rx,
            ocr_sink,
            store_meta,
            store_counters,
        ));

        let ocr_storage = Arc::clone(&storage);
        let ocr_handle = tokio::spawn(pipeline::ocr_loop(ocr_storage, ocr_rx, OcrClient::new()));

        Ok(Self {
            engine: Some(engine),
            store_handle: Some(store_handle),
            ocr_handle: Some(ocr_handle),
            _meta_marker: std::marker::PhantomData,
        })
    }

    /// Status probe — survives engine drop because it holds `Arc`s into
    /// the engine's atomic counters. The supervisor stores it in the probe
    /// holder, and the IPC `Status` handler reads it from there.
    pub fn status_probe(&self) -> chronicle_capture::EngineStatusProbe {
        // Always Some until stop() consumes self.
        self.engine
            .as_ref()
            .expect("engine present until stop() consumes self")
            .status_probe()
    }

    /// Points every stream's filter at the ChronicleUI processes running now.
    pub fn refresh_ui_exclusion(&mut self) {
        if let Some(engine) = self.engine.as_mut() {
            engine.refresh_ui_exclusion();
        }
    }

    /// Stop the engine, then await the downstream task joins.
    ///
    /// Order matters in two ways:
    ///
    /// 1. `engine.stop()` synchronously tears down SCStreams but only
    ///    clears the engine's `streams`/`handlers`/`display_ids`. The
    ///    engine's `_sender` field (a clone of the frame channel sender)
    ///    is NOT dropped by `stop()`. The channel only closes when every
    ///    `Sender` clone — including `_sender` — is dropped.
    ///
    /// 2. We must therefore drop the engine BEFORE awaiting the store
    ///    handle. If we await first, `frame_rx.recv()` stays Pending
    ///    forever (the engine's `_sender` keeps the channel open) and
    ///    the store handle never resolves — deadlock.
    ///
    /// Once the engine is dropped and the channel closes,
    /// `capture_store_loop` sees `recv()` return None and exits. When
    /// the store loop returns, its `ocr_sink` (holding the OCR sender)
    /// drops, which signals `ocr_loop` to exit. We await both joins for
    /// up to `STOP_JOIN_LIMIT`, then detach a loop that is still running.
    ///
    /// After a poisoned stop (`engine_poisoned`) the joins are aborted
    /// instead: a surviving stream can keep its handler's frame sender alive,
    /// so the channel may never close. `on_poisoned` runs before those joins,
    /// because abort cannot stop a task that is blocked without yielding.
    pub async fn stop(mut self, on_poisoned: impl FnOnce()) -> Result<()> {
        let store_handle = self.store_handle.take();
        let ocr_handle = self.ocr_handle.take();

        // Take the engine, stop it, then explicitly drop it. The drop is
        // what closes `_sender` and lets the frame channel close.
        let stop_result = {
            let mut engine = self.engine.take().expect("engine present on first stop");
            let r = engine.stop();
            drop(engine);
            r
        };

        let poisoned = stop_result.as_ref().is_err_and(engine_poisoned);
        join_downstream(
            [
                ("capture_store_loop", store_handle),
                ("ocr_loop", ocr_handle),
            ],
            poisoned.then_some(on_poisoned),
            STOP_JOIN_LIMIT,
        )
        .await;
        stop_result.map_err(CaptureRuntimeError::Engine)
    }
}

/// How long a non-poisoned stop waits for `capture_store_loop` and `ocr_loop`
/// before it detaches whichever is still running.
pub(crate) const STOP_JOIN_LIMIT: std::time::Duration = std::time::Duration::from_secs(10);

/// True for a stop error that may leave a stream running.
pub(crate) fn engine_poisoned(e: &CaptureError) -> bool {
    matches!(
        e,
        CaptureError::PartialTeardown { .. } | CaptureError::Poisoned
    )
}

async fn join_downstream(
    handles: [(&str, Option<JoinHandle<()>>); 2],
    on_poisoned: Option<impl FnOnce()>,
    limit: std::time::Duration,
) {
    let poisoned = on_poisoned.is_some();
    if let Some(hook) = on_poisoned {
        hook();
    }
    let deadline = tokio::time::Instant::now() + limit;
    for (name, handle) in handles {
        let Some(mut handle) = handle else { continue };
        if poisoned {
            handle.abort();
            report_join(name, handle.await);
            continue;
        }
        match tokio::time::timeout_at(deadline, &mut handle).await {
            Ok(res) => report_join(name, res),
            Err(_) => log::error!(
                "{name} still running {}s after the capture stop began its join; detaching it",
                limit.as_secs()
            ),
        }
    }
}

fn report_join(name: &str, res: std::result::Result<(), tokio::task::JoinError>) {
    if let Err(e) = res
        && !e.is_cancelled()
    {
        log::error!("{name} join failed: {e}");
    }
}

impl<M: AppMetadataProvider + 'static + ?Sized> Drop for CaptureRuntime<'_, M> {
    fn drop(&mut self) {
        // Best-effort: abort downstream tasks on drop. The engine's own
        // Drop tears down SCStreams. Callers should prefer stop().await
        // for clean shutdown; this Drop path exists only so a panic
        // mid-pause doesn't strand the tasks indefinitely.
        //
        // After a clean stop() the options are None and these abort()
        // calls are no-ops.
        if let Some(h) = self.store_handle.take() {
            h.abort();
        }
        if let Some(h) = self.ocr_handle.take() {
            h.abort();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn engine_poisoned_only_for_errors_that_may_leave_streams_running() {
        let partial = CaptureError::PartialTeardown {
            survivors: vec![1],
            stop_errors: vec![(1, "hung".into())],
            original: Box::new(CaptureError::ScreenCaptureKit("boom".into())),
        };
        assert!(engine_poisoned(&partial));
        assert!(engine_poisoned(&CaptureError::Poisoned));
        assert!(!engine_poisoned(&CaptureError::ScreenCaptureKit(
            "boom".into()
        )));
        assert!(!engine_poisoned(&CaptureError::NoDisplays));
    }

    #[tokio::test]
    async fn join_downstream_aborts_a_hung_task_when_poisoned() {
        let (tx, mut rx) = mpsc::channel::<()>(1);
        let hung = tokio::spawn(async move {
            let _ = rx.recv().await;
        });

        let joined = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            join_downstream(
                [("hung", Some(hung)), ("absent", None)],
                Some(|| {}),
                STOP_JOIN_LIMIT,
            ),
        )
        .await;

        assert!(
            joined.is_ok(),
            "a poisoned stop must not wait on a task whose sender survives"
        );
        drop(tx);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn join_downstream_runs_poison_hook_before_awaiting_an_unabortable_task() {
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let (started_tx, started_rx) = tokio::sync::oneshot::channel::<()>();
        let stuck = tokio::task::spawn_blocking(move || {
            let _ = started_tx.send(());
            let _ = release_rx.recv();
        });
        started_rx.await.unwrap();
        let hook_ran = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let flag = std::sync::Arc::clone(&hook_ran);

        let join = tokio::spawn(join_downstream(
            [("stuck", Some(stuck)), ("absent", None)],
            Some(move || flag.store(true, std::sync::atomic::Ordering::SeqCst)),
            STOP_JOIN_LIMIT,
        ));

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while !hook_ran.load(std::sync::atomic::Ordering::SeqCst)
            && std::time::Instant::now() < deadline
        {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        let ran_while_stuck = hook_ran.load(std::sync::atomic::Ordering::SeqCst);
        release_tx.send(()).unwrap();
        join.await.unwrap();

        assert!(
            ran_while_stuck,
            "the poison hook must run before the join waits on a task abort cannot stop"
        );
    }

    #[tokio::test]
    async fn join_downstream_awaits_completion_when_not_poisoned() {
        let finished = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let flag = std::sync::Arc::clone(&finished);
        let task = tokio::spawn(async move {
            tokio::task::yield_now().await;
            flag.store(true, std::sync::atomic::Ordering::SeqCst);
        });

        join_downstream(
            [("task", Some(task)), ("absent", None)],
            None::<fn()>,
            STOP_JOIN_LIMIT,
        )
        .await;

        assert!(
            finished.load(std::sync::atomic::Ordering::SeqCst),
            "a clean stop must let the task run to completion"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn join_downstream_detaches_a_task_still_running_at_the_limit() {
        let stuck = tokio::spawn(std::future::pending::<()>());
        let watch = stuck.abort_handle();
        let started = tokio::time::Instant::now();

        join_downstream(
            [("capture_store_loop", Some(stuck)), ("absent", None)],
            None::<fn()>,
            STOP_JOIN_LIMIT,
        )
        .await;

        assert!(started.elapsed() >= STOP_JOIN_LIMIT);
        assert!(started.elapsed() < STOP_JOIN_LIMIT + std::time::Duration::from_secs(1));
        tokio::task::yield_now().await;
        assert!(
            !watch.is_finished(),
            "a stuck task is detached, not aborted"
        );
        watch.abort();
    }

    #[tokio::test(start_paused = true)]
    async fn join_downstream_shares_one_limit_across_both_handles() {
        let quick = tokio::spawn(tokio::time::sleep(std::time::Duration::from_secs(6)));
        let stuck = tokio::spawn(std::future::pending::<()>());
        let watch = stuck.abort_handle();
        let started = tokio::time::Instant::now();

        join_downstream(
            [
                ("capture_store_loop", Some(quick)),
                ("ocr_loop", Some(stuck)),
            ],
            None::<fn()>,
            STOP_JOIN_LIMIT,
        )
        .await;

        assert!(started.elapsed() >= STOP_JOIN_LIMIT);
        assert!(
            started.elapsed() < STOP_JOIN_LIMIT + std::time::Duration::from_secs(1),
            "both handles share one budget"
        );
        tokio::task::yield_now().await;
        assert!(
            !watch.is_finished(),
            "a stuck task is detached, not aborted"
        );
        watch.abort();
    }

    #[tokio::test(start_paused = true)]
    async fn join_downstream_lets_a_slow_task_finish_after_the_limit() {
        let finished = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let flag = std::sync::Arc::clone(&finished);
        let slow = tokio::spawn(async move {
            tokio::time::sleep(STOP_JOIN_LIMIT * 2).await;
            flag.store(true, std::sync::atomic::Ordering::SeqCst);
        });

        join_downstream(
            [("ocr_loop", Some(slow)), ("absent", None)],
            None::<fn()>,
            STOP_JOIN_LIMIT,
        )
        .await;
        assert!(!finished.load(std::sync::atomic::Ordering::SeqCst));

        tokio::time::sleep(STOP_JOIN_LIMIT * 2).await;
        assert!(
            finished.load(std::sync::atomic::Ordering::SeqCst),
            "a detached task that is still draining runs to completion"
        );
    }

    #[test]
    fn capture_runtime_error_renders_human_readable() {
        let e = CaptureRuntimeError::Engine(CaptureError::NoDisplays);
        assert!(e.to_string().contains("no displays"));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn stop_does_not_deadlock_when_owner_holds_sender_until_drop() {
        // This test simulates CaptureEngine's `_sender` lifecycle: a single
        // sender clone is held inside an "owner" struct and only drops when
        // the owner drops, NOT when an explicit `stop()` method runs on the
        // owner. CaptureRuntime::stop must drop its engine BEFORE awaiting
        // the store handle, or the receiver-side task hangs forever.
        use tokio::sync::mpsc;
        let (tx, mut rx) = mpsc::channel::<()>(8);

        struct Owner {
            _sender: mpsc::Sender<()>,
        }
        impl Owner {
            fn stop(&mut self) { /* clears streams etc but NOT _sender */
            }
        }
        let mut owner = Some(Owner { _sender: tx });

        let recv_task = tokio::spawn(async move {
            while rx.recv().await.is_some() {}
            // Returns when channel closes (= all senders dropped).
        });

        // Mirror CaptureRuntime::stop: pull owner out of Option, stop it,
        // drop it (which drops _sender), then await the receiver task.
        let mut owned = owner.take().unwrap();
        owned.stop();
        drop(owned);

        // Use a timeout to fail loudly instead of hanging the test runner.
        let res = tokio::time::timeout(std::time::Duration::from_secs(2), recv_task).await;
        assert!(res.is_ok(), "stop deadlocked or recv_task never completed");
    }
}
