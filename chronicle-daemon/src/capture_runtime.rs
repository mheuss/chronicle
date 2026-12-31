//! Lifecycle wrapper around CaptureEngine + the task that consumes its frames.
//!
//! Without this wrapper, naively cycling `CaptureEngine::start()` between
//! pauses orphans `capture_store_loop` — the old engine's `frame_rx`
//! channel closes when the engine drops, the loop exits, and the next
//! engine's frames have no consumer. `CaptureRuntime` keeps the engine and
//! the store loop's JoinHandle together. Pause stops them together. If the
//! loop is still running when `STOP_JOIN_LIMIT` runs out, `stop` detaches
//! it instead. Resume constructs a fresh set either way.
//!
//! OCR is not part of a runtime. The store loop only queues work for it, so a
//! stop never waits for OCR (CHR-212).
//!
//! Shutdown semantics:
//! - `stop().await`: explicit, deterministic. Stops the engine
//!   synchronously, then DROPS the engine (which closes its `_sender`
//!   field and lets the frame channel close), then awaits the store loop's
//!   join for up to `STOP_JOIN_LIMIT` and detaches the loop if it is still
//!   running. The store loop exits when its receiver sees the closed
//!   channel.
//!   Dropping the engine before awaiting is load-bearing: `engine.stop()`
//!   alone does NOT close the frame channel, because the engine keeps a
//!   `Sender` clone alive in `_sender` until the engine itself drops.
//!   A poisoned engine stop aborts the join instead, as a safeguard for a
//!   store loop that never sees the channel close.
//! - `drop` without `stop`: aborts the JoinHandle via `JoinHandle::abort`
//!   for best-effort cleanup. The engine's own `Drop` impl tears down
//!   SCStreams. Final state is not guaranteed clean — prefer `stop().await`.

#![allow(
    clippy::disallowed_macros,
    reason = "one line per runtime start or stop"
)]

use std::sync::Arc;

use chronicle_capture::{CaptureConfig, CaptureEngine, CaptureError};
use chronicle_storage::Storage;
use tokio::task::JoinHandle;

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

/// Owns the capture engine and the store loop that consumes its frames.
///
/// The engine and handle are wrapped in `Option` so `stop()` can `.take()`
/// them — `JoinHandle::await` consumes the handle by move, and dropping the
/// engine before awaiting is required to close its `_sender` field. Rust
/// forbids moving fields out of a `Drop` type, so `Option::take` is the
/// idiom. After a clean `stop()` the options are `None`, so the `Drop` impl
/// finds nothing to abort and the engine is already gone.
pub struct CaptureRuntime<'a, M: AppMetadataProvider + 'static + ?Sized> {
    engine: Option<CaptureEngine<'a>>,
    store_handle: Option<JoinHandle<()>>,
    /// Anchors the type parameter without holding a value.
    _meta_marker: std::marker::PhantomData<Arc<M>>,
}

impl<'a, M: AppMetadataProvider + 'static + ?Sized> CaptureRuntime<'a, M> {
    /// Construct the engine, take its frame_rx, and spawn the store loop.
    pub fn start(
        config: CaptureConfig<'a>,
        storage: Arc<Storage>,
        meta: Arc<M>,
        counters: Arc<PipelineCounters>,
        ocr_sink: Arc<dyn OcrSink>,
    ) -> Result<Self> {
        let exclusion = Arc::clone(&config.exclusion);
        let hides: Arc<dyn Fn(i32) -> bool + Send + Sync> =
            Arc::new(move |pid| exclusion.hides_process(pid));
        let (engine, frame_rx) = CaptureEngine::start(config)?;

        let store_handle = tokio::spawn(pipeline::capture_store_loop(
            storage, frame_rx, ocr_sink, meta, counters, hides,
        ));

        Ok(Self {
            engine: Some(engine),
            store_handle: Some(store_handle),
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

    /// Points every stream's filter at the ChronicleUI processes and listed
    /// apps running now. `None` when no refresh ran.
    pub fn refresh_exclusion(
        &mut self,
    ) -> std::result::Result<Option<chronicle_capture::engine::RefreshResult>, String> {
        match self.engine.as_mut() {
            Some(engine) => engine.refresh_exclusion(),
            None => Ok(None),
        }
    }

    /// Stop the engine, then await the store loop.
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
    /// `capture_store_loop` sees `recv()` return None and exits. We await it
    /// for up to `STOP_JOIN_LIMIT`, then detach it if it is still running.
    ///
    /// After a poisoned stop (`engine_poisoned`) the loop is aborted
    /// instead, as a safeguard for a loop that never sees the channel close.
    /// `on_poisoned` runs before that join,
    /// because abort cannot stop a task that is blocked without yielding.
    pub async fn stop(mut self, on_poisoned: impl FnOnce()) -> Result<()> {
        let store_handle = self
            .store_handle
            .take()
            .expect("loop present on first stop");

        // Take the engine, stop it, then explicitly drop it. The drop is
        // what closes `_sender` and lets the frame channel close.
        let stop_result = {
            let mut engine = self.engine.take().expect("engine present on first stop");
            let r = engine.stop();
            drop(engine);
            r
        };

        let poisoned = stop_result.as_ref().is_err_and(engine_poisoned);
        join_store_loop(
            store_handle,
            poisoned.then_some(on_poisoned),
            STOP_JOIN_LIMIT,
        )
        .await;
        stop_result.map_err(CaptureRuntimeError::Engine)
    }
}

/// How long a non-poisoned stop waits for `capture_store_loop` before it
/// detaches it.
pub(crate) const STOP_JOIN_LIMIT: std::time::Duration = std::time::Duration::from_secs(10);

/// True for a stop error that may leave a stream running.
pub(crate) fn engine_poisoned(e: &CaptureError) -> bool {
    matches!(
        e,
        CaptureError::PartialTeardown { .. } | CaptureError::Poisoned
    )
}

async fn join_store_loop(
    mut handle: JoinHandle<()>,
    on_poisoned: Option<impl FnOnce()>,
    limit: std::time::Duration,
) {
    if let Some(hook) = on_poisoned {
        hook();
        handle.abort();
        report_join(handle.await);
        return;
    }
    match tokio::time::timeout(limit, &mut handle).await {
        Ok(res) => report_join(res),
        Err(_) => log::error!(
            "capture_store_loop still running {}s after the capture stop began its join; detaching it",
            limit.as_secs()
        ),
    }
}

fn report_join(res: std::result::Result<(), tokio::task::JoinError>) {
    if let Err(e) = res
        && !e.is_cancelled()
    {
        log::error!("capture_store_loop join failed: {e}");
    }
}

impl<M: AppMetadataProvider + 'static + ?Sized> Drop for CaptureRuntime<'_, M> {
    fn drop(&mut self) {
        // Best-effort: abort the store loop on drop. The engine's own
        // Drop tears down SCStreams. Callers should prefer stop().await
        // for clean shutdown; this Drop path exists only so a panic
        // mid-pause doesn't strand the task indefinitely.
        //
        // After a clean stop() the option is None, so this does nothing.
        if let Some(h) = self.store_handle.take() {
            h.abort();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ocr_worker;
    use crate::pipeline::sinks::{LiveOcr, OcrJob, TokioOcrSink};
    use chronicle_capture::AppMetadata;
    use chronicle_storage::StorageConfig;
    use std::time::{Duration, Instant};
    use tokio::sync::mpsc;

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
    async fn join_store_loop_aborts_a_hung_task_when_poisoned() {
        let (tx, mut rx) = mpsc::channel::<()>(1);
        let hung = tokio::spawn(async move {
            let _ = rx.recv().await;
        });

        let joined = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            join_store_loop(hung, Some(|| {}), STOP_JOIN_LIMIT),
        )
        .await;

        assert!(
            joined.is_ok(),
            "a poisoned stop must not wait on a task whose sender survives"
        );
        drop(tx);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn join_store_loop_runs_poison_hook_before_awaiting_an_unabortable_task() {
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let (started_tx, started_rx) = tokio::sync::oneshot::channel::<()>();
        let stuck = tokio::task::spawn_blocking(move || {
            let _ = started_tx.send(());
            let _ = release_rx.recv();
        });
        started_rx.await.unwrap();
        let hook_ran = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let flag = std::sync::Arc::clone(&hook_ran);

        let join = tokio::spawn(join_store_loop(
            stuck,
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
    async fn join_store_loop_awaits_completion_when_not_poisoned() {
        let finished = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let flag = std::sync::Arc::clone(&finished);
        let task = tokio::spawn(async move {
            tokio::task::yield_now().await;
            flag.store(true, std::sync::atomic::Ordering::SeqCst);
        });

        join_store_loop(task, None::<fn()>, STOP_JOIN_LIMIT).await;

        assert!(
            finished.load(std::sync::atomic::Ordering::SeqCst),
            "a clean stop must let the task run to completion"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn join_store_loop_detaches_a_task_still_running_at_the_limit() {
        let stuck = tokio::spawn(std::future::pending::<()>());
        let watch = stuck.abort_handle();
        let started = tokio::time::Instant::now();

        join_store_loop(stuck, None::<fn()>, STOP_JOIN_LIMIT).await;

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
    async fn join_store_loop_lets_a_slow_task_finish_after_the_limit() {
        let finished = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let flag = std::sync::Arc::clone(&finished);
        let slow = tokio::spawn(async move {
            tokio::time::sleep(STOP_JOIN_LIMIT * 2).await;
            flag.store(true, std::sync::atomic::Ordering::SeqCst);
        });

        join_store_loop(slow, None::<fn()>, STOP_JOIN_LIMIT).await;
        assert!(!finished.load(std::sync::atomic::Ordering::SeqCst));

        tokio::time::sleep(STOP_JOIN_LIMIT * 2).await;
        assert!(
            finished.load(std::sync::atomic::Ordering::SeqCst),
            "a detached task that is still draining runs to completion"
        );
    }

    struct NoApp;
    impl AppMetadataProvider for NoApp {
        fn frontmost(&self) -> AppMetadata {
            unreachable!("no frame arrives")
        }
    }

    #[tokio::test]
    async fn a_stop_does_not_wait_for_a_hung_ocr_call() {
        let dir = tempfile::tempdir().unwrap();
        let config = StorageConfig {
            base_dir: dir.path().to_path_buf(),
            pool_size: 2,
        };
        let storage = Arc::new(Storage::open(config).await.unwrap());

        let taken = dir.path().join("taken");
        let hang = format!(
            "read -r len; dd bs=1 count=\"$len\" >/dev/null 2>&1; touch '{}'; exec sleep 600",
            taken.display()
        );
        let long = Duration::from_secs(600);
        let mut img = tempfile::NamedTempFile::new().unwrap();
        std::io::Write::write_all(&mut img, b"x").unwrap();
        let live = Arc::new(LiveOcr::new());
        let (ocr_tx, ocr_rx) = mpsc::channel(1);
        let sink = TokioOcrSink::new(ocr_tx, Arc::clone(&live));
        sink.try_enqueue(OcrJob {
            row_id: 1,
            image_path: img.path().to_owned(),
        });
        let ocr = tokio::spawn(pipeline::ocr_loop(
            Arc::clone(&storage),
            ocr_rx,
            ocr_worker::scripted(&hang, long, long),
            live,
        ));
        let deadline = Instant::now() + Duration::from_secs(30);
        while !taken.exists() {
            assert!(Instant::now() < deadline, "the worker never took the job");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }

        let (frame_tx, frame_rx) = mpsc::channel(1);
        let store = tokio::spawn(pipeline::capture_store_loop(
            storage,
            frame_rx,
            Arc::new(sink),
            Arc::new(NoApp),
            PipelineCounters::new(),
            Arc::new(|_| false),
        ));
        drop(frame_tx);
        let started = Instant::now();
        join_store_loop(store, None::<fn()>, STOP_JOIN_LIMIT).await;

        assert!(
            started.elapsed() < STOP_JOIN_LIMIT,
            "the stop waited for OCR"
        );
        assert!(!ocr.is_finished(), "the OCR call must still be running");
        ocr.abort();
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
