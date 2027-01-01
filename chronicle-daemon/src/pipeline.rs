pub mod backfill;
pub mod counters;
pub mod metadata;
pub(crate) mod ocr_backfill;
pub mod sinks;

use std::path::{Path, PathBuf};
use std::sync::Arc;

use chronicle_audio::CompletedSegment;
use chronicle_capture::{CapturedFrame, encode_heif};
use chronicle_storage::{AudioSegmentMetadata, ScreenshotMetadata, Storage};
use tokio::sync::mpsc;

use crate::limited_log::LimitedLog;
use crate::ocr_worker::{OcrClient, OcrFailure, Reply};
use crate::pipeline::sinks::LiveOcr;

const HEIF_QUALITY: f64 = 0.65;

/// Limiters for the capture path's per-frame and per-segment lines (ADR-029).
pub struct PipelineLogs {
    frame: LimitedLog,
    staged_delete: LimitedLog,
    ocr_full: LimitedLog,
    ocr_closed: LimitedLog,
    audio_store: LimitedLog,
    transcription_full: LimitedLog,
}

impl Default for PipelineLogs {
    fn default() -> Self {
        Self {
            frame: LimitedLog::new(module_path!()),
            staged_delete: LimitedLog::new(module_path!()),
            ocr_full: LimitedLog::new(module_path!()),
            ocr_closed: LimitedLog::new(module_path!()),
            audio_store: LimitedLog::new(module_path!()),
            transcription_full: LimitedLog::new(module_path!()),
        }
    }
}

/// A failure's cause for a log line. A storage error's own text can hold a path.
fn cause(e: &anyhow::Error) -> String {
    match e.downcast_ref::<chronicle_storage::StorageError>() {
        Some(storage) => storage.for_log(),
        None => e.to_string(),
    }
}

/// Logs one frame's outcome through the frame limiter.
fn note_frame(logs: &PipelineLogs, display_id: u32, timestamp: i64, result: &anyhow::Result<()>) {
    match result {
        Ok(()) => logs
            .frame
            .recovered(format_args!("frames are stored again")),
        Err(e) => logs.frame.failed(
            log::Level::Error,
            format_args!(
                "Failed to process frame (display={display_id}, ts={timestamp}): {}",
                cause(e)
            ),
        ),
    }
}

/// Receive captured frames, encode to HEIF, store metadata in the database,
/// and forward (row_id, image_path) to the OCR task.
///
/// Runs until the frame channel closes (capture engine stopped).
pub async fn capture_store_loop<M>(
    storage: Arc<Storage>,
    mut frame_rx: mpsc::Receiver<CapturedFrame>,
    ocr: Arc<dyn crate::pipeline::sinks::OcrSink>,
    meta: Arc<M>,
    counters: Arc<crate::pipeline::counters::PipelineCounters>,
    hides: Arc<dyn Fn(i32) -> bool + Send + Sync>,
) where
    M: crate::pipeline::sinks::AppMetadataProvider + ?Sized + 'static,
{
    use std::sync::atomic::Ordering;

    while let Some(frame) = frame_rx.recv().await {
        let result = process_frame(
            &storage,
            &frame,
            ocr.as_ref(),
            meta.as_ref(),
            counters.as_ref(),
            hides.as_ref(),
        )
        .await;
        if result.is_err() {
            // Counted here so every `process_frame` failure edge
            // (allocate_path, encode_heif, harden_file, DB insert) is
            // reflected in `capture.frames_failed`, not just the DB path.
            counters.frames_failed.fetch_add(1, Ordering::Relaxed);
        }
        note_frame(&counters.logs, frame.display_id, frame.timestamp, &result);
    }
    #[cfg(debug_assertions)]
    if crate::fault_hook::take(crate::fault_hook::HANG_STOP_JOIN) {
        std::future::pending::<()>().await;
    }
    #[expect(clippy::disallowed_macros, reason = "once per loop end")]
    {
        log::info!("Capture→store loop exiting (frame channel closed)");
    }
}

async fn process_frame<M>(
    storage: &Arc<Storage>,
    frame: &CapturedFrame,
    ocr: &dyn crate::pipeline::sinks::OcrSink,
    meta: &M,
    counters: &crate::pipeline::counters::PipelineCounters,
    hides: &(dyn Fn(i32) -> bool + Send + Sync),
) -> anyhow::Result<()>
where
    M: crate::pipeline::sinks::AppMetadataProvider + ?Sized,
{
    let metadata = meta.frontmost();
    let resolution = format!("{}x{}", frame.width, frame.height);
    let display_id = frame.display_id.to_string();

    let image_path = storage
        .allocate_screenshot_path(frame.timestamp, &display_id)
        .await?;

    // encode_heif takes references that aren't Send, so we call it directly.
    // The capture loop is the only consumer and frames arrive at ~0.5 fps,
    // so blocking the task is acceptable.
    write_screenshot(storage, counters, &image_path, || {
        crate::qos::at_utility(|| {
            encode_heif(frame.sample_buffer.inner(), &image_path, HEIF_QUALITY)
        })
        .map_err(Into::into)
    })?;

    let record = screenshot_record(
        frame.timestamp,
        display_id,
        image_path.to_string_lossy().into_owned(),
        resolution,
        metadata,
        hides,
    );

    insert_and_enqueue(record, image_path, storage.as_ref(), ocr, counters).await
}

/// Write a new screenshot to `path` with `encode`, then harden it, since the
/// encoder bypasses MediaManager. The allocation created the file empty, so a
/// failed write or harden deletes it.
fn write_screenshot(
    storage: &Storage,
    counters: &crate::pipeline::counters::PipelineCounters,
    path: &Path,
    encode: impl FnOnce() -> anyhow::Result<()>,
) -> anyhow::Result<()> {
    let written = encode().and_then(|()| Ok(storage.media_manager().harden_file(path)?));
    if let Err(e) = written {
        match storage.media_manager().delete_file(path) {
            Ok(_) => counters
                .logs
                .staged_delete
                .recovered(format_args!("staged screenshots are deleted again")),
            Err(del_err) => counters.logs.staged_delete.failed(
                log::Level::Error,
                format_args!(
                    "failed to write a new screenshot, and failed to delete it: {}",
                    del_err.for_log()
                ),
            ),
        }
        return Err(e);
    }
    Ok(())
}

/// The row to store for one frame. The app fields are judged here, at store
/// time, so metadata cached before a list change is judged against the list
/// as it is now.
pub(crate) fn screenshot_record(
    timestamp: i64,
    display_id: String,
    image_path: String,
    resolution: String,
    metadata: chronicle_capture::metadata::AppMetadata,
    hides: impl Fn(i32) -> bool,
) -> ScreenshotMetadata {
    let metadata = without_excluded(metadata, hides);
    ScreenshotMetadata {
        timestamp,
        display_id,
        app_name: metadata.app_name,
        app_bundle_id: metadata.app_bundle_id,
        window_title: metadata.window_title,
        image_path,
        ocr_text: None,
        phash: None,
        resolution: Some(resolution),
        media_offset_ms: None,
        ocr_still_path: None,
        ocr_skipped: false,
    }
}

/// The frontmost app's fields, or none of them when `hides` says its process
/// is excluded or unknown, or when there is no pid to judge.
pub(crate) fn without_excluded(
    meta: chronicle_capture::metadata::AppMetadata,
    hides: impl Fn(i32) -> bool,
) -> chronicle_capture::metadata::AppMetadata {
    match meta.pid {
        Some(pid) if !hides(pid) => meta,
        _ => chronicle_capture::metadata::AppMetadata {
            pid: meta.pid,
            ..Default::default()
        },
    }
}

/// Insert a screenshot record, enqueue an OCR job, and update counters.
///
/// Separated from `process_frame` so it can be unit-tested with fake sinks
/// — no filesystem, no database, no SCK.
pub(crate) async fn insert_and_enqueue<S>(
    record: ScreenshotMetadata,
    image_path: PathBuf,
    sink: &S,
    ocr: &dyn crate::pipeline::sinks::OcrSink,
    counters: &crate::pipeline::counters::PipelineCounters,
) -> anyhow::Result<()>
where
    S: crate::pipeline::sinks::ScreenshotSink + ?Sized,
{
    use crate::pipeline::sinks::{OcrEnqueueResult, OcrJob};
    use std::sync::atomic::Ordering;

    let row_id = match sink.insert(record).await {
        Ok(id) => id,
        Err(e) => {
            match sink.delete_file(&image_path) {
                Ok(()) => counters
                    .logs
                    .staged_delete
                    .recovered(format_args!("staged screenshots are deleted again")),
                Err(del) => counters.logs.staged_delete.failed(
                    log::Level::Warn,
                    format_args!("failed to delete a staged screenshot: {}", del.for_log()),
                ),
            }
            // `frames_failed` is incremented in the caller
            // (`capture_store_loop`) so that earlier failures (encode,
            // harden, path allocation) are counted on the same edge.
            return Err(e);
        }
    };

    counters.frames_processed.fetch_add(1, Ordering::Relaxed);

    match ocr.try_enqueue(OcrJob { row_id, image_path }) {
        OcrEnqueueResult::Enqueued => {
            counters.ocr_enqueued.fetch_add(1, Ordering::Relaxed);
            counters
                .logs
                .ocr_full
                .recovered(format_args!("the OCR queue takes jobs again"));
        }
        OcrEnqueueResult::ChannelFull => {
            let n = counters.ocr_dropped.fetch_add(1, Ordering::Relaxed) + 1;
            counters.logs.ocr_full.failed(
                log::Level::Warn,
                format_args!("OCR channel full; shedding load (total drops: {n})"),
            );
        }
        OcrEnqueueResult::ChannelClosed => {
            let n = counters.ocr_dropped.fetch_add(1, Ordering::Relaxed) + 1;
            counters.logs.ocr_closed.failed(
                log::Level::Warn,
                format_args!("OCR channel closed; enqueue dropped (total drops: {n})"),
            );
        }
    }
    Ok(())
}

/// What `record_ocr` did with one result. A row that was deleted or replaced
/// meanwhile stays as it is, whatever the outcome.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum OcrOutcome {
    /// OCR finished and the write did not fail. The row may have kept an
    /// earlier result.
    Completed,
    /// Counted as a failed attempt.
    Failed,
    /// The image file is gone, so the row is given up.
    GaveUp,
    /// The row's path is outside the screenshots folder. Nothing changed.
    Skipped,
    /// Nothing changed, and other rows would end the same way: the screenshots
    /// folder is missing, the worker didn't launch, or the write failed.
    Stop,
}

/// Limiters for `record_ocr`'s lines. Live OCR and the backfill each own one.
pub(crate) struct OcrLogs {
    failed: LimitedLog,
    store: LimitedLog,
    still: LimitedLog,
}

impl Default for OcrLogs {
    fn default() -> Self {
        Self {
            failed: LimitedLog::new(module_path!()),
            store: LimitedLog::new(module_path!()),
            still: LimitedLog::new(module_path!()),
        }
    }
}

/// Turn one OCR result into a change to the row at `row_id`. An attempt is
/// counted after it fails, so a job that shutdown cancels costs none.
/// `ocr_path` is the file OCR read: the row's temporary still, or its image.
pub(crate) async fn record_ocr(
    storage: &Storage,
    logs: &OcrLogs,
    row_id: i64,
    ocr_path: &Path,
    result: Result<Reply, OcrFailure>,
) -> OcrOutcome {
    let media = storage.media_manager();
    let failed = |why: &dyn std::fmt::Display| {
        logs.failed.failed(
            log::Level::Warn,
            format_args!("OCR failed for screenshot {row_id}: {why}"),
        )
    };
    let (written, outcome) = match result {
        Ok(Reply::Text(text)) => (
            storage
                .complete_ocr(row_id, ocr_path, text)
                .await
                .map(|w| (w.changed(), w.into_cleared_still())),
            OcrOutcome::Completed,
        ),
        Err(e @ OcrFailure::Launch(_)) => {
            failed(&e);
            return OcrOutcome::Stop;
        }
        _ if !media.is_screenshot_path(ocr_path) => {
            log::debug!("screenshot {row_id} is outside the screenshots folder");
            return OcrOutcome::Skipped;
        }
        Err(OcrFailure::ReadImage(e)) if e.kind() == std::io::ErrorKind::NotFound => {
            if !media.screenshots_dir_exists() {
                failed(&"the screenshots folder is missing");
                return OcrOutcome::Stop;
            }
            log::debug!("screenshot {row_id} has no image file; giving up on its text");
            (
                storage
                    .give_up_ocr(row_id, ocr_path)
                    .await
                    .map(|w| (w.changed(), w.into_cleared_still())),
                OcrOutcome::GaveUp,
            )
        }
        failure => {
            let why = match failure {
                Ok(Reply::Error(e)) => e,
                Ok(Reply::Text(_)) => String::new(),
                Err(e) => e.to_string(),
            };
            failed(&why);
            (
                storage
                    .record_failed_ocr(row_id, ocr_path)
                    .await
                    .map(|f| (f.changed(), f.into_cleared_still())),
                OcrOutcome::Failed,
            )
        }
    };
    match written {
        Ok((stored, cleared_still)) => {
            logs.store
                .recovered(format_args!("OCR outcomes are stored again"));
            if outcome == OcrOutcome::Completed {
                logs.failed.recovered(format_args!("OCR works again"));
            }
            if !stored {
                log::debug!("OCR outcome for screenshot {row_id} not stored: the row has changed");
            }
            // After the write's commit, so a crash leaves an orphan for the sweep.
            if let Some(still) = cleared_still {
                match storage.delete_ocr_still(&still).await {
                    Ok(_) => logs
                        .still
                        .recovered(format_args!("temporary OCR stills are deleted again")),
                    Err(e) => logs.still.failed(
                        log::Level::Warn,
                        format_args!("a temporary OCR still was not deleted: {}", e.for_log()),
                    ),
                }
            }
            outcome
        }
        Err(e) => {
            logs.store.failed(
                log::Level::Error,
                format_args!(
                    "Failed to store the OCR outcome for screenshot {row_id}: {}",
                    e.for_log()
                ),
            );
            OcrOutcome::Stop
        }
    }
}

/// Run OCR on stored screenshots and index the extracted text.
///
/// Runs until the OCR channel closes. Each screenshot gets one try here. Jobs
/// must come from the `TokioOcrSink` that shares `live`.
pub async fn ocr_loop(
    storage: Arc<Storage>,
    mut ocr_rx: mpsc::Receiver<(i64, PathBuf)>,
    mut ocr: OcrClient,
    live: Arc<LiveOcr>,
) {
    let logs = OcrLogs::default();
    live.finish();
    loop {
        ocr.ready().await;
        let Some((row_id, image_path)) = ocr_rx.recv().await else {
            break;
        };
        let result = ocr.extract(&image_path).await;
        record_ocr(&storage, &logs, row_id, &image_path, result).await;
        live.finish();
    }
    #[expect(clippy::disallowed_macros, reason = "once per loop end")]
    {
        log::info!("OCR loop exiting (channel closed)");
    }
}

/// Warning for a shutdown that gives up on queued segments. Shared by both of
/// `transcribe_loop`'s `stop_after_current` breaks so the two cannot drift.
fn warn_abandoned_queue(abandoned: usize) {
    #[expect(clippy::disallowed_macros, reason = "once per shutdown")]
    {
        log::warn!(
            "shutdown grace expired; stopping after the current segment — \
             {abandoned} queued segment(s) left untranscribed \
             (transcript = NULL, recoverable by backfill)"
        );
    }
}

/// Limiters for the transcription lines. One per operation (ADR-029).
pub(crate) struct TranscribeLogs {
    attempt_write: LimitedLog,
    result_write: LimitedLog,
    engine: LimitedLog,
    check: LimitedLog,
}

impl Default for TranscribeLogs {
    fn default() -> Self {
        Self {
            attempt_write: LimitedLog::new(module_path!()),
            result_write: LimitedLog::new(module_path!()),
            engine: LimitedLog::new(module_path!()),
            check: LimitedLog::new(module_path!()),
        }
    }
}

/// Decode, transcribe and write one segment with `engine`. A backfill job
/// passes its token, and nothing starts once it has fired.
async fn process_job(
    engine: Arc<dyn chronicle_transcription::Transcriber>,
    storage: &Storage,
    logs: &TranscribeLogs,
    speed: &crate::pipeline::counters::TranscribeSpeed,
    row_id: i64,
    audio_path: PathBuf,
    cancel: Option<&chronicle_ipc::CancellationToken>,
) -> crate::pipeline::sinks::BackfillOutcome {
    use crate::pipeline::sinks::BackfillOutcome;

    // Counted before decode and whisper run, not after they fail: a call that
    // kills the process never returns, and the row would otherwise be retried
    // on every start. A successful write then stamps the row anyway.
    match storage
        .record_transcription_attempt(row_id, &audio_path)
        .await
    {
        Ok(()) => logs
            .attempt_write
            .recovered(format_args!("transcription attempts are recorded again")),
        Err(e) => logs.attempt_write.failed(
            log::Level::Error,
            format_args!(
                "failed to record transcription attempt for segment {row_id}: {}",
                e.for_log()
            ),
        ),
    }
    // The write above can wait on the database, and cancel can fire meanwhile.
    // The row keeps that attempt, which the cap absorbs.
    if cancel.is_some_and(|c| c.is_cancelled()) {
        return BackfillOutcome::Skipped;
    }

    // Clone a separate Arc for the blocking closure; `engine` stays owned so
    // `engine.variant()` is usable after the await.
    let engine_for_blocking = Arc::clone(&engine);
    let path = audio_path.clone();
    let started = std::time::Instant::now();
    let result = tokio::task::spawn_blocking(move || {
        crate::qos::at_utility(|| {
            let pcm = chronicle_transcription::decode_opus_16k_mono(&path)?;
            let samples = pcm.len();
            engine_for_blocking
                .transcribe(&pcm)
                .map(|transcript| (transcript, samples))
        })
    })
    .await;
    let took = started.elapsed();

    match result {
        Ok(Ok((transcript, samples))) => {
            // 16 samples per ms at 16 kHz mono. Timed before the write, so a
            // job whose write fails still counts (CHR-73).
            speed.record(took, u64::try_from(samples / 16).unwrap_or(u64::MAX));
            logs.engine
                .recovered(format_args!("transcription works again"));
            // Whitespace normalization only, and deliberately only that: trim
            // once and use it for both the check and the write, so a sloppy
            // impl returning "  hi  " can land neither a padded nor a
            // whitespace-only row in `audio_fts` (BR-4). Content-level
            // filtering — dropping engine markers like `[BLANK_AUDIO]` — is
            // the implementation's contract, documented on `Transcriber`,
            // and is NOT re-derived here: the marker rule is whisper-specific,
            // so applying it to every impl would corrupt the others' output.
            let text = transcript.text.trim();
            // Empty means no speech was found: whisper ran, or the PCM was
            // too short to run it. Record the attempt with a NULL transcript
            // rather than skipping the write: skipping also discards the
            // fact that we tried, leaving the row indistinguishable from one
            // that was never transcribed, which makes backfill re-queue it
            // forever (CHR-38).
            let (stored, language) = if text.is_empty() {
                log::debug!(
                    "no usable speech in segment {} — recording the attempt",
                    row_id
                );
                // Language goes NULL too. whisper reports a detection even
                // for silence, derived from noise: of the live database's
                // 169 no-speech rows, 166 carry `en` and 3 carry `nn`, and
                // neither means anything — `en` is the more misleading of
                // the two precisely because it looks plausible. `search.rs`
                // reads this column back out to callers, so keeping it would
                // leave one fabricated value in a row whose whole purpose is
                // to say truthfully what happened.
                (None, None)
            } else {
                (Some(text.to_string()), transcript.language)
            };
            let outcome = if stored.is_some() {
                BackfillOutcome::Transcribed
            } else {
                BackfillOutcome::NoSpeech
            };
            // Never log `text` itself: transcripts are recordings of speech
            // near the user and are treated as PII.
            match storage
                .update_transcript_full(
                    row_id,
                    &audio_path,
                    stored,
                    engine.variant().to_string(),
                    language,
                )
                .await
            {
                Ok(()) => {
                    logs.result_write
                        .recovered(format_args!("transcription results are stored again"));
                    outcome
                }
                // No cap here: this run already counted, so on a row's last
                // attempt the capped check would read a failed write as a skip.
                Err(e) => match storage
                    .needs_transcription(row_id, &audio_path, u32::MAX)
                    .await
                {
                    // Retention can delete the row while whisper runs, or a new
                    // recording can reuse its id, and the guarded write then
                    // fails "not found". That is not an engine fault.
                    Ok(false) => {
                        log::debug!("segment {row_id} is no longer pending after transcription");
                        BackfillOutcome::Skipped
                    }
                    _ => {
                        logs.result_write.failed(
                            log::Level::Error,
                            format_args!(
                                "failed to record transcription result for segment {row_id}: {}",
                                e.for_log()
                            ),
                        );
                        BackfillOutcome::EngineFailed
                    }
                },
            }
        }
        Ok(Err(e)) => {
            let admitted = logs.engine.failed_admitted(
                log::Level::Warn,
                format_args!("transcription failed for segment {row_id}: {e}"),
            );
            chronicle_transcription::log_attached(e.whisper_lines(), log::Level::Warn, admitted);
            if matches!(e, chronicle_transcription::TranscriptionError::Decode(_)) {
                BackfillOutcome::DecodeFailed
            } else {
                BackfillOutcome::EngineFailed
            }
        }
        // A panic's message can hold a path, so the line names only the kind.
        // The process panic hook already logged the full panic.
        Err(e) => {
            let why = if e.is_panic() {
                "panicked"
            } else {
                "was cancelled"
            };
            logs.engine.failed(
                log::Level::Error,
                format_args!("transcription task failed for segment {row_id}: it {why}"),
            );
            BackfillOutcome::EngineFailed
        }
    }
}

/// Which channel the next job came from.
enum Next {
    Live(crate::pipeline::sinks::TranscriptionJob),
    Backfill(crate::pipeline::sinks::BackfillJob),
}

/// What a backfill job must still pass when the worker starts it.
struct StartChecks<'a> {
    cancel: &'a chronicle_ipc::CancellationToken,
    ready: &'a (dyn Fn() -> bool + Send + Sync),
}

/// Run one backfill job if it is still worth running.
async fn run_backfill(
    handle: &crate::provisioning::EngineHandle,
    storage: &Storage,
    logs: &TranscribeLogs,
    speed: &crate::pipeline::counters::TranscribeSpeed,
    checks: StartChecks<'_>,
    row_id: i64,
    audio_path: PathBuf,
) -> crate::pipeline::sinks::BackfillOutcome {
    use crate::pipeline::sinks::BackfillOutcome;
    use chronicle_storage::MAX_TRANSCRIBE_ATTEMPTS;
    let StartChecks { cancel, ready } = checks;

    let Some(engine) = handle.get() else {
        return BackfillOutcome::Skipped;
    };
    match storage
        .needs_transcription(row_id, &audio_path, MAX_TRANSCRIBE_ATTEMPTS)
        .await
    {
        // Cancel can fire during the check above. Nothing starts after it.
        Ok(true) if cancel.is_cancelled() => {
            logs.check
                .recovered(format_args!("segments can be checked again"));
            BackfillOutcome::Skipped
        }
        // The check above can wait on the pool, so the rule is read again. The
        // attempt write in process_job can wait too, but a check after it
        // would count an attempt for a row that never ran, so that window stays.
        Ok(true) if !ready() => {
            logs.check
                .recovered(format_args!("segments can be checked again"));
            BackfillOutcome::NotNow
        }
        Ok(true) => {
            logs.check
                .recovered(format_args!("segments can be checked again"));
            process_job(
                engine,
                storage,
                logs,
                speed,
                row_id,
                audio_path,
                Some(cancel),
            )
            .await
        }
        Ok(false) => {
            logs.check
                .recovered(format_args!("segments can be checked again"));
            BackfillOutcome::Skipped
        }
        Err(e) => {
            logs.check.failed(
                log::Level::Warn,
                format_args!("backfill could not check segment {row_id}: {}", e.for_log()),
            );
            BackfillOutcome::Skipped
        }
    }
}

/// Transcribe persisted audio segments off the tokio runtime and store the text.
///
/// Heavy work (Opus decode + whisper) runs inside `spawn_blocking` so it never
/// starves tokio workers (cf. CHR-66). Each pulled job is processed to
/// completion before the next job is taken, so at most one whisper call is in
/// flight (sequential). An empty result is **recorded as an attempt** —
/// `whisper_model` set, `transcript` and `language` NULL — so blank text still
/// never reaches `audio_fts` while the row stays distinguishable from one that
/// was never transcribed (CHR-38). It is deliberately not skipped; see the
/// comment on the empty branch in `process_job`.
///
/// Every job that runs increments the row's `transcribe_attempts` before decode
/// and whisper start. A failure (decode error, engine error, or panic) leaves
/// `whisper_model` NULL, so the row stays pending until it reaches
/// `MAX_TRANSCRIBE_ATTEMPTS` (CHR-15). Each job is first checked with
/// `Storage::needs_transcription`, so a row already stamped or at the cap is
/// skipped without an attempt.
///
/// **Shutdown contract — this loop must outlive `audio_store_loop`.** It exits
/// when the channel closes (every `TranscriptionSink` clone dropped) or when
/// `stop_after_current` is set, and in the latter case only *after* finishing
/// and persisting the segment already in flight.
///
/// It deliberately does *not* watch the global cancellation token.
/// `audio_pipeline.stop()` flushes the session's final partial segments, and
/// those get persisted and enqueued *after* cancel fires. A loop that broke on
/// cancel would drop that tail un-transcribed, log a spurious "channel closed",
/// and inflate `transcription_dropped` on every clean exit.
///
/// **Two channels, live first.** Backfill jobs arrive on `backfill_rx` and run
/// only when no live job is waiting (`biased` select), so a live segment waits
/// behind at most one backfill job. A closed backfill channel disables only its
/// branch: the loop still ends only on a closed live channel or
/// `stop_after_current`, so backfill holds shutdown open no longer than the one
/// backfill job already running, if any. A backfill job whose requester has
/// gone (`reply` closed) or whose token has fired is discarded unrun. The
/// abandoned count stays live-only, because a backfill row left behind is still
/// pending in the database.
///
/// `stop_after_current` is checked *after* the current segment is persisted,
/// never before it — and again on the empty-handle skip path, which has
/// nothing to persist and `continue`s past the bottom check. It exists so
/// `run` never has to drop our `JoinHandle` to stop waiting.
/// Dropping it would detach this task, and runtime drop destroys a detached
/// future without polling it — discarding a transcript whose whisper call the
/// blocking pool is still, separately, being waited on. Do not swap this flag
/// for the global token, and do not let `run`'s timeout consume the handle.
///
/// The engine is resolved from the handle **once per job** and held for that
/// whole job, so a model swap takes effect on the next segment and the
/// transcript is produced and stamped by the same engine (CHR-47). A job
/// that arrives while the handle is empty is skipped as idle — matching the
/// sink's `Disabled` semantics — not treated as a failure.
///
/// Each job that returns a transcript is timed into `speed` (CHR-73).
pub async fn transcribe_loop(
    engine: Arc<crate::provisioning::EngineHandle>,
    storage: Arc<Storage>,
    mut rx: mpsc::Receiver<crate::pipeline::sinks::TranscriptionJob>,
    mut backfill_rx: mpsc::Receiver<crate::pipeline::sinks::BackfillJob>,
    speed: Arc<crate::pipeline::counters::TranscribeSpeed>,
    stop_after_current: Arc<std::sync::atomic::AtomicBool>,
) {
    use chronicle_storage::MAX_TRANSCRIBE_ATTEMPTS;
    use std::sync::atomic::Ordering;

    let logs = TranscribeLogs::default();
    loop {
        let next = tokio::select! {
            biased;
            job = rx.recv() => match job {
                Some(job) => Next::Live(job),
                None => break,
            },
            Some(job) = backfill_rx.recv() => Next::Backfill(job),
        };
        match next {
            Next::Live(job) => {
                // Resolve per job and hold for the whole job: the transcript is
                // produced AND stamped by the engine that ran it — a swap mid-queue
                // affects the next job, never the current one (CHR-47).
                let Some(engine) = engine.get() else {
                    // Benign race with the sink's is_loaded gate: idle, not failing —
                    // same "Disabled" semantics, no counter.
                    log::debug!(
                        "transcription skipped (no engine) for segment {}",
                        job.row_id
                    );
                    // NOT redundant with the check at the bottom of the body: the
                    // `continue` below returns straight to the `select!`, so the bottom
                    // check never runs on this path. Every iteration must observe the
                    // flag, so it is repeated here. Deleting this reintroduces a
                    // shutdown hang when the handle is empty.
                    if stop_after_current.load(Ordering::Relaxed) {
                        // Same warning as the bottom break. Unreachable before Task
                        // 13, which spawned the loop only after a successful load —
                        // now the loop always runs, so an operator whose grace
                        // expires with an empty handle would otherwise get no signal
                        // that a queue was abandoned.
                        //
                        // `+ 1`, unlike the bottom break. There the current segment
                        // has been handled (attempted, or skipped because its row no
                        // longer needed one), so `rx.len()` is the exact abandoned
                        // count. Here the job never reached an engine at all, so it is
                        // abandoned alongside the queue and its row stays pending
                        // for backfill.
                        warn_abandoned_queue(rx.len() + 1);
                        break;
                    }
                    continue;
                };
                let pending = storage
                    .needs_transcription(job.row_id, &job.audio_path, MAX_TRANSCRIBE_ATTEMPTS)
                    .await;
                match &pending {
                    Ok(_) => logs
                        .check
                        .recovered(format_args!("segments can be checked again")),
                    // A failed read must not cost live work, so transcribe anyway.
                    Err(e) => logs.check.failed(
                        log::Level::Warn,
                        format_args!(
                            "could not check segment {} before transcribing: {}",
                            job.row_id,
                            e.for_log()
                        ),
                    ),
                }
                if matches!(pending, Ok(false)) {
                    log::debug!("segment {} is no longer pending; skipping", job.row_id);
                } else {
                    process_job(
                        engine,
                        &storage,
                        &logs,
                        &speed,
                        job.row_id,
                        job.audio_path,
                        None,
                    )
                    .await;
                }
            }
            Next::Backfill(job) => {
                if job.reply.is_closed() || job.cancel.is_cancelled() {
                    log::debug!(
                        "backfill for segment {} was discarded before it ran",
                        job.row_id
                    );
                } else if !(job.ready)() {
                    // Also checked inside run_backfill. This one answers before
                    // any storage read, and without a loaded engine.
                    log::debug!("backfill for segment {} waits for its gate", job.row_id);
                    let _ = job
                        .reply
                        .send(crate::pipeline::sinks::BackfillOutcome::NotNow);
                } else {
                    let outcome = run_backfill(
                        &engine,
                        &storage,
                        &logs,
                        &speed,
                        StartChecks {
                            cancel: &job.cancel,
                            ready: &*job.ready,
                        },
                        job.row_id,
                        job.audio_path,
                    )
                    .await;
                    let _ = job.reply.send(outcome);
                }
            }
        }

        // Checked *after* the write, never before it: `run` sets this when the
        // shutdown grace expires, and the whole point is that the segment already
        // in flight still gets persisted. Breaking here (rather than `run`
        // dropping our JoinHandle) is what keeps that write from being discarded.
        // The not-pending skip above has no write but must still fall through to here.
        if stop_after_current.load(Ordering::Relaxed) {
            warn_abandoned_queue(rx.len());
            break;
        }
    }
    #[expect(clippy::disallowed_macros, reason = "once per loop end")]
    {
        log::info!("Transcribe loop exiting");
    }
}

/// Bridge std::sync::mpsc to tokio::mpsc for audio segments.
///
/// Runs on a dedicated OS thread. Reads from the sync receiver and
/// forwards to the tokio sender via `blocking_send`. Uses blocking_send
/// (not try_send) because audio segments are 30-second recordings —
/// dropping one means a gap in recorded audio.
///
/// Exits when the sync channel closes (audio engine stopped).
///
/// # Panics
///
/// Must be called from a dedicated OS thread, not from within a tokio
/// runtime. `blocking_send` panics if called inside an async context.
pub fn bridge_audio_segments(
    sync_rx: std::sync::mpsc::Receiver<CompletedSegment>,
    async_tx: mpsc::Sender<CompletedSegment>,
) {
    while let Ok(segment) = sync_rx.recv() {
        if async_tx.blocking_send(segment).is_err() {
            #[expect(clippy::disallowed_macros, reason = "once per bridge end")]
            {
                log::info!("Audio bridge: tokio channel closed, stopping");
            }
            break;
        }
    }
    #[expect(clippy::disallowed_macros, reason = "once per bridge end")]
    {
        log::info!("Audio bridge thread exiting (sync channel closed)");
    }
}

/// Receive completed audio segments, move files from staging to permanent
/// storage, and insert database records.
///
/// Runs until the audio channel closes (bridge thread exited).
pub async fn audio_store_loop(
    storage: Arc<Storage>,
    mut segment_rx: mpsc::Receiver<CompletedSegment>,
    transcription: Arc<dyn crate::pipeline::sinks::TranscriptionSink>,
    counters: Arc<crate::pipeline::counters::PipelineCounters>,
) {
    use crate::pipeline::sinks::{TranscriptionEnqueueResult, TranscriptionJob};
    use std::sync::atomic::Ordering;

    // Latches the "worker is gone" ERROR — the condition is permanent once it
    // happens, so it is worth exactly one line, not one per segment.
    let mut worker_gone_reported = false;

    while let Some(segment) = segment_rx.recv().await {
        match process_audio_segment(&storage, &segment).await {
            Ok((row_id, dest_path)) => {
                counters
                    .logs
                    .audio_store
                    .recovered(format_args!("audio segments are stored again"));
                counters
                    .audio_segments_persisted
                    .fetch_add(1, Ordering::Relaxed);
                match transcription.try_enqueue(TranscriptionJob {
                    row_id,
                    audio_path: dest_path,
                }) {
                    TranscriptionEnqueueResult::Enqueued => {
                        counters
                            .transcription_enqueued
                            .fetch_add(1, Ordering::Relaxed);
                        counters
                            .logs
                            .transcription_full
                            .recovered(format_args!("the transcription queue takes jobs again"));
                    }
                    TranscriptionEnqueueResult::ChannelFull => {
                        let n = counters
                            .transcription_dropped
                            .fetch_add(1, Ordering::Relaxed)
                            + 1;
                        counters.logs.transcription_full.failed(
                            log::Level::Warn,
                            format_args!("transcription channel full; shedding (total drops: {n})"),
                        );
                    }
                    TranscriptionEnqueueResult::ChannelClosed => {
                        counters
                            .transcription_dropped
                            .fetch_add(1, Ordering::Relaxed);
                        // `run` holds the only other sink handle and drops it last
                        // during shutdown, so a closed channel here means
                        // `transcribe_loop` itself died. Nothing gets transcribed for
                        // the rest of the process lifetime — not a benign race. That
                        // also makes the condition permanent, so latch the log: at
                        // ~4 segments/min this would otherwise emit thousands of
                        // identical ERROR lines a day.
                        if !worker_gone_reported {
                            worker_gone_reported = true;
                            #[expect(
                                clippy::disallowed_macros,
                                reason = "latched, once per process"
                            )]
                            {
                                log::error!(
                                    "transcription worker is gone; segment {row_id} and every \
                                     later segment will go untranscribed (logged once)"
                                );
                            }
                        }
                    }
                    TranscriptionEnqueueResult::Disabled => {} // no model — idle, not a drop
                }
            }
            Err(e) => {
                counters.logs.audio_store.failed(
                    log::Level::Error,
                    format_args!(
                        "Failed to store audio segment (source={}, ts={}): {}",
                        segment.source.as_str(),
                        segment.start_timestamp,
                        cause(&e)
                    ),
                );
            }
        }
    }
    #[expect(clippy::disallowed_macros, reason = "once per loop end")]
    {
        log::info!("Audio store loop exiting (channel closed)");
    }
}

async fn process_audio_segment(
    storage: &Storage,
    segment: &CompletedSegment,
) -> anyhow::Result<(i64, PathBuf)> {
    // 1. Allocate permanent path via storage (sanitizes source identifier)
    let dest_path = storage
        .allocate_audio_path(segment.start_timestamp, segment.source.as_str())
        .await?;

    // 2. Move from staging to permanent location (atomic rename, same filesystem).
    //    rename(2) on the same filesystem is a metadata-only operation (microseconds).
    //    Both directories are under the Chronicle data dir, so no cross-mount copy.
    //    The rename replaces the empty file the allocation created. A failed
    //    move deletes that file.
    if let Err(e) = storage.media_manager().move_file(&segment.path, &dest_path) {
        let _ = storage.media_manager().delete_file(&dest_path);
        return Err(e.into());
    }

    // 3. Insert DB record — clean up dest file if insert fails
    match storage
        .insert_audio_segment(AudioSegmentMetadata {
            start_timestamp: segment.start_timestamp,
            end_timestamp: segment.end_timestamp,
            source: segment.source.as_str().to_string(),
            audio_path: dest_path.to_string_lossy().into_owned(),
            transcript: None,
            whisper_model: None,
            language: None,
        })
        .await
    {
        Ok(row_id) => {
            log::debug!(
                "Stored audio segment {row_id} (source={}, ts={})",
                segment.source.as_str(),
                segment.start_timestamp
            );
            Ok((row_id, dest_path))
        }
        Err(e) => {
            let _ = storage.media_manager().delete_file(&dest_path);
            Err(e.into())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ocr_worker;
    use chronicle_storage::{MAX_OCR_ATTEMPTS, StorageConfig};
    use std::time::{Duration, Instant};
    use tempfile::tempdir;

    #[tokio::test]
    async fn a_failed_screenshot_write_deletes_the_empty_file() {
        use crate::pipeline::counters::PipelineCounters;
        let (storage, _dir) = temp_storage().await;
        let counters = PipelineCounters::new();
        let path = storage
            .allocate_screenshot_path(1_700_000_000_000, "display1")
            .await
            .unwrap();
        assert!(path.exists());
        let written = write_screenshot(&storage, &counters, &path, || {
            Err(anyhow::anyhow!("no encoder"))
        });
        assert!(written.is_err());
        assert!(!path.exists());

        let path = storage
            .allocate_screenshot_path(1_700_000_001_000, "display1")
            .await
            .unwrap();
        let written = write_screenshot(&storage, &counters, &path, || {
            std::fs::write(&path, b"made-up picture")?;
            Ok(())
        });
        assert!(written.is_ok());
        assert_eq!(std::fs::read(&path).unwrap(), b"made-up picture");
    }

    /// Every file under `dir`, in any folder.
    fn walkdir_files(dir: &Path) -> Vec<PathBuf> {
        let mut files = Vec::new();
        let mut dirs = vec![dir.to_path_buf()];
        while let Some(d) = dirs.pop() {
            for entry in std::fs::read_dir(&d).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    dirs.push(path);
                } else {
                    files.push(path);
                }
            }
        }
        files
    }

    #[tokio::test(start_paused = true)]
    async fn a_lasting_audio_store_failure_logs_once_without_a_path() {
        use crate::pipeline::counters::PipelineCounters;
        use chronicle_audio::{AudioSource, CompletedSegment};
        let (storage, dir) = temp_storage().await;
        let staging = dir.path().join("audio-staging");
        std::fs::create_dir_all(&staging).unwrap();
        let good = staging.join("good.opus");
        std::fs::write(&good, b"good data").unwrap();
        let (tx, rx) = mpsc::channel(256);
        for i in 0..200 {
            tx.send(CompletedSegment {
                source: AudioSource::System,
                path: PathBuf::from("/nonexistent/bad.opus"),
                start_timestamp: 1_700_000_000_000 + i * 30_000,
                end_timestamp: 1_700_000_030_000 + i * 30_000,
            })
            .await
            .unwrap();
        }
        tx.send(CompletedSegment {
            source: AudioSource::Microphone,
            path: good,
            start_timestamp: 1_800_000_000_000,
            end_timestamp: 1_800_000_030_000,
        })
        .await
        .unwrap();
        drop(tx);
        let log = crate::test_log::start();
        audio_store_loop(storage, rx, disabled_sink(), PipelineCounters::new()).await;
        let lines = log.take();
        let errors =
            crate::test_log::matching(&lines, log::Level::Error, "Failed to store audio segment");
        assert_eq!(errors.len(), 1, "{lines:#?}");
        assert_eq!(
            errors[0].text,
            "Failed to store audio segment (source=system, ts=1700000000000): NotFound"
        );
        let infos =
            crate::test_log::matching(&lines, log::Level::Info, "audio segments are stored again");
        assert_eq!(infos.len(), 1, "{lines:#?}");
        assert_eq!(
            infos[0].text,
            "audio segments are stored again after 200 failures"
        );
        crate::test_log::assert_no_path(&lines);
        let stored: Vec<_> = walkdir_files(&dir.path().join("audio"));
        assert_eq!(
            stored.len(),
            1,
            "a failed move leaves no empty file: {stored:?}"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn transcription_shedding_logs_its_first_drop() {
        use crate::pipeline::counters::PipelineCounters;
        struct FullFor(std::sync::atomic::AtomicUsize);
        impl sinks::TranscriptionSink for FullFor {
            fn try_enqueue(&self, _: sinks::TranscriptionJob) -> sinks::TranscriptionEnqueueResult {
                if self.0.fetch_add(1, std::sync::atomic::Ordering::Relaxed) < 200 {
                    sinks::TranscriptionEnqueueResult::ChannelFull
                } else {
                    sinks::TranscriptionEnqueueResult::Enqueued
                }
            }
        }
        let (storage, dir) = temp_storage().await;
        let staging = dir.path().join("audio-staging");
        std::fs::create_dir_all(&staging).unwrap();
        let (tx, rx) = mpsc::channel(256);
        for i in 0..201 {
            let file = staging.join(format!("{i}.opus"));
            std::fs::write(&file, b"data").unwrap();
            tx.send(chronicle_audio::CompletedSegment {
                source: chronicle_audio::AudioSource::System,
                path: file,
                start_timestamp: 1_700_000_000_000 + i * 30_000,
                end_timestamp: 1_700_000_030_000 + i * 30_000,
            })
            .await
            .unwrap();
        }
        drop(tx);
        let log = crate::test_log::start();
        let sink = Arc::new(FullFor(std::sync::atomic::AtomicUsize::new(0)));
        audio_store_loop(storage, rx, sink, PipelineCounters::new()).await;
        let lines = log.take();
        let warns =
            crate::test_log::matching(&lines, log::Level::Warn, "transcription channel full");
        assert_eq!(warns.len(), 1, "{lines:#?}");
        assert_eq!(
            warns[0].text,
            "transcription channel full; shedding (total drops: 1)"
        );
        let infos = crate::test_log::matching(
            &lines,
            log::Level::Info,
            "the transcription queue takes jobs again",
        );
        assert_eq!(infos.len(), 1, "{lines:#?}");
        assert_eq!(
            infos[0].text,
            "the transcription queue takes jobs again after 200 failures"
        );
        crate::test_log::assert_no_path(&lines);
    }

    /// A transcription sink that reports `Disabled` for every job, which is
    /// what these tests want: they exercise the audio-store path, not
    /// transcription. Replaces the old `NoopTranscriptionSink` — a gated
    /// `TokioTranscriptionSink` over an empty `EngineHandle` has the same
    /// behavior, because the gate short-circuits before the channel is
    /// touched. The receiver is dropped immediately for the same reason.
    fn disabled_sink() -> Arc<dyn sinks::TranscriptionSink> {
        let (tx, _rx) = mpsc::channel(1);
        Arc::new(sinks::TokioTranscriptionSink {
            tx,
            engine: Arc::new(crate::provisioning::EngineHandle::new()),
        })
    }

    // Shared helpers for the two metadata-cache tests below. Put these
    // at the top of the test module so both tests import from them.
    use std::sync::Mutex as StdMutex;

    struct ManualClock {
        at: StdMutex<Instant>,
    }
    impl ManualClock {
        fn new(initial: Instant) -> Self {
            Self {
                at: StdMutex::new(initial),
            }
        }
        fn set(&self, instant: Instant) {
            *self.at.lock().unwrap() = instant;
        }
    }
    struct ClockHandle(Arc<ManualClock>);
    impl crate::pipeline::metadata::Clock for ClockHandle {
        fn now(&self) -> Instant {
            *self.0.at.lock().unwrap()
        }
    }

    use crate::pipeline::sinks::TokioOcrSink;

    /// Helper: open a Storage backed by a temp directory.
    pub(crate) async fn temp_storage() -> (Arc<Storage>, tempfile::TempDir) {
        let dir = tempdir().unwrap();
        let config = StorageConfig {
            base_dir: dir.path().to_path_buf(),
            pool_size: 2,
        };
        let storage = Arc::new(Storage::open(config).await.unwrap());
        (storage, dir)
    }

    /// Helper: insert a screenshot record so we have a valid row_id.
    pub(crate) async fn insert_test_screenshot(
        storage: &Storage,
        image_path: &str,
        timestamp: i64,
    ) -> i64 {
        storage
            .insert_screenshot(ScreenshotMetadata {
                timestamp,
                display_id: "display1".into(),
                app_name: None,
                app_bundle_id: None,
                window_title: None,
                image_path: image_path.into(),
                ocr_text: None,
                phash: None,
                resolution: None,
                media_offset_ms: None,
                ocr_still_path: None,
                ocr_skipped: false,
            })
            .await
            .unwrap()
    }

    const OCR_LIMIT: Duration = Duration::from_secs(30);

    /// Writes `contents` as an image in the screenshots folder, and inserts a
    /// row for it with no text.
    pub(crate) async fn store_image(
        storage: &Storage,
        timestamp: i64,
        contents: &[u8],
    ) -> (i64, PathBuf) {
        let path = storage
            .allocate_screenshot_path(timestamp, "display1")
            .await
            .unwrap();
        std::fs::write(&path, contents).unwrap();
        let row_id = insert_test_screenshot(storage, path.to_str().unwrap(), timestamp).await;
        (row_id, path)
    }

    /// One video named by 4 rows, 500 ms apart from `timestamp`. The first row
    /// has a temporary still holding `still`, and the others are skipped.
    /// Returns the rows, the still and the video.
    pub(crate) async fn store_video(
        storage: &Storage,
        timestamp: i64,
        still: &[u8],
    ) -> (Vec<i64>, PathBuf, PathBuf) {
        let video = storage
            .media_manager()
            .allocate_path("screenshots", timestamp, "display1", "mov")
            .unwrap();
        std::fs::write(&video, b"made-up video").unwrap();
        let still_path = storage
            .allocate_screenshot_path(timestamp, "display1")
            .await
            .unwrap();
        std::fs::write(&still_path, still).unwrap();
        let mut rows = Vec::new();
        for i in 0..4i64 {
            let meta = ScreenshotMetadata {
                timestamp: timestamp + i * 500,
                display_id: "display1".into(),
                app_name: None,
                app_bundle_id: None,
                window_title: None,
                image_path: video.to_string_lossy().into_owned(),
                ocr_text: None,
                phash: None,
                resolution: None,
                media_offset_ms: Some(i * 500),
                ocr_still_path: (i == 0).then(|| still_path.to_string_lossy().into_owned()),
                ocr_skipped: i != 0,
            };
            rows.push(storage.insert_screenshot(meta).await.unwrap());
        }
        (rows, still_path, video)
    }

    /// Whether OCR completed, the stored text, and the failed attempts.
    pub(crate) type OcrState = (bool, Option<String>, i64);

    pub(crate) fn ocr_state(storage: &Storage, row_id: i64) -> OcrState {
        rusqlite::Connection::open(storage.base_dir().join("chronicle.db"))
            .unwrap()
            .query_row(
                "SELECT ocr_completed_at IS NOT NULL, ocr_text, ocr_attempts
                 FROM screenshots WHERE id = ?1",
                [row_id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap()
    }

    /// Runs `ocr_loop` over one screenshot per item of `contents`, with a
    /// worker that runs `script`. `later_limit` is the time limit after a
    /// worker's first text. Returns each row's state afterwards.
    async fn ocr_states(script: &str, contents: &[&[u8]], later_limit: Duration) -> Vec<OcrState> {
        let (storage, _dir) = temp_storage().await;
        use crate::pipeline::sinks::OcrSink;
        let live = Arc::new(LiveOcr::new());
        let (ocr_tx, ocr_rx) = mpsc::channel(32);
        let sink = TokioOcrSink::new(ocr_tx, Arc::clone(&live));
        let mut rows = Vec::new();
        for (i, bytes) in contents.iter().enumerate() {
            let (row_id, path) = store_image(&storage, 1_700_000_000_000 + i as i64, bytes).await;
            sink.try_enqueue(ocr_job(row_id, &path));
            rows.push(row_id);
        }
        drop(sink); // close channel so loop exits after processing

        let ocr = ocr_worker::scripted(script, OCR_LIMIT, later_limit);
        ocr_loop(storage.clone(), ocr_rx, ocr, live).await;

        rows.into_iter().map(|id| ocr_state(&storage, id)).collect()
    }

    #[tokio::test]
    async fn ocr_loop_stores_extracted_text() {
        let states = ocr_states(ocr_worker::HANGS_ON_HANG, &[b"a.heif"], OCR_LIMIT).await;
        assert_eq!(states, [(true, Some("saw a.heif".into()), 0)]);
    }

    #[tokio::test]
    async fn ocr_loop_completes_an_image_with_no_text() {
        let script = r#"while read -r len; do dd bs=1 count="$len" >/dev/null 2>&1; printf '{"text":""}\n'; done"#;
        let states = ocr_states(script, &[b"a.heif"], OCR_LIMIT).await;
        assert_eq!(states, [(true, None, 0)]);
    }

    #[tokio::test]
    async fn ocr_loop_continues_after_an_error_reply() {
        let script = r#"
read -r len; dd bs=1 count="$len" >/dev/null 2>&1; printf '{"error":"image not found"}\n'
read -r len; dd bs=1 count="$len" >/dev/null 2>&1; printf '{"text":"found"}\n'
read -r len; dd bs=1 count="$len" >/dev/null 2>&1"#;
        let states = ocr_states(script, &[b"missing.heif", b"b.heif"], OCR_LIMIT).await;
        assert_eq!(states, [(false, None, 1), (true, Some("found".into()), 0)]);
    }

    #[tokio::test]
    async fn ocr_loop_stores_text_after_a_hung_call() {
        let contents: [&[u8]; 3] = [b"a.heif", b"hang.heif", b"b.heif"];
        let limit = Duration::from_millis(500);
        let states = ocr_states(ocr_worker::HANGS_ON_HANG, &contents, limit).await;
        assert_eq!(
            states,
            [
                (true, Some("saw a.heif".into()), 0),
                (false, None, 1),
                (true, Some("saw b.heif".into()), 0),
            ]
        );
    }

    /// The first worker sends one text and then only errors. Every later one
    /// sends text.
    #[tokio::test]
    async fn ocr_loop_stores_text_after_a_worker_that_returns_only_errors() {
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("launched");
        let script = format!(
            r#"
marker='{}'
if [ -e "$marker" ]; then broken=; else broken=1; : > "$marker"; fi
n=0
while read -r len; do
    data=$(dd bs=1 count="$len" 2>/dev/null)
    n=$((n + 1))
    if [ -n "$broken" ] && [ "$n" -gt 1 ]; then
        printf '{{"error":"x"}}\n'
    else
        printf '{{"text":"saw %s"}}\n' "$data"
    fi
done"#,
            marker.display()
        );
        let contents: [&[u8]; 6] = [b"a", b"b", b"c", b"d", b"e", b"f"];
        let states = ocr_states(&script, &contents, OCR_LIMIT).await;
        let saw = |name: &str| (true, Some(format!("saw {name}")), 0);
        let failed = || (false, None, 1);
        assert_eq!(
            states,
            [saw("a"), failed(), failed(), failed(), saw("e"), saw("f")]
        );
    }

    fn not_found() -> Result<Reply, OcrFailure> {
        Err(OcrFailure::ReadImage(std::io::ErrorKind::NotFound.into()))
    }

    #[tokio::test]
    async fn a_missing_image_is_given_up_only_while_the_folder_exists() {
        let (storage, _dir) = temp_storage().await;
        let (row, path) = store_image(&storage, 1_700_000_000_000, b"x").await;
        let screenshots = storage.base_dir().join("screenshots");
        let away = storage.base_dir().join("away");

        std::fs::rename(&screenshots, &away).unwrap();
        let outcome = record_ocr(&storage, &OcrLogs::default(), row, &path, not_found()).await;
        assert_eq!(outcome, OcrOutcome::Stop);
        assert_eq!(ocr_state(&storage, row), (false, None, 0));

        std::fs::rename(&away, &screenshots).unwrap();
        let outcome = record_ocr(&storage, &OcrLogs::default(), row, &path, not_found()).await;
        assert_eq!(outcome, OcrOutcome::GaveUp);
        assert_eq!(ocr_state(&storage, row), (false, None, 3));
    }

    #[tokio::test]
    async fn another_read_error_costs_one_attempt() {
        let (storage, _dir) = temp_storage().await;
        let (row, path) = store_image(&storage, 1_700_000_000_000, b"x").await;
        let result = Err(OcrFailure::ReadImage(std::io::ErrorKind::TimedOut.into()));
        let outcome = record_ocr(&storage, &OcrLogs::default(), row, &path, result).await;
        assert_eq!(outcome, OcrOutcome::Failed);
        assert_eq!(ocr_state(&storage, row), (false, None, 1));
    }

    #[tokio::test]
    async fn live_text_lands_on_the_still_row_and_the_still_goes() {
        let (storage, _dir) = temp_storage().await;
        let (rows, still, video) = store_video(&storage, 1_700_000_000_000, b"x").await;
        let text = Ok(Reply::Text("kettle".into()));
        let outcome = record_ocr(&storage, &OcrLogs::default(), rows[0], &still, text).await;
        assert_eq!(outcome, OcrOutcome::Completed);
        assert_eq!(
            ocr_state(&storage, rows[0]),
            (true, Some("kettle".into()), 0)
        );
        for &row in &rows[1..] {
            assert_eq!(ocr_state(&storage, row), (true, None, 0));
        }
        assert!(!still.exists());
        assert!(video.exists());
    }

    #[tokio::test]
    async fn the_last_failed_attempt_deletes_the_still() {
        let (storage, _dir) = temp_storage().await;
        let (rows, still, _video) = store_video(&storage, 1_700_000_000_000, b"x").await;
        for left in (0..MAX_OCR_ATTEMPTS).rev() {
            let result = Ok(Reply::Error("no".into()));
            let outcome = record_ocr(&storage, &OcrLogs::default(), rows[0], &still, result).await;
            assert_eq!(outcome, OcrOutcome::Failed);
            assert_eq!(still.exists(), left > 0, "{left}");
        }
    }

    #[tokio::test]
    async fn a_still_rows_image_stays_after_its_text() {
        let (storage, _dir) = temp_storage().await;
        let (row, path) = store_image(&storage, 1_700_000_000_000, b"x").await;
        let text = Ok(Reply::Text("t".into()));
        record_ocr(&storage, &OcrLogs::default(), row, &path, text).await;
        assert!(path.exists());
    }

    #[tokio::test]
    async fn outside_the_folder_only_text_changes_a_row() {
        let (storage, _dir) = temp_storage().await;
        store_image(&storage, 1_700_000_000_000, b"x").await;
        let path = Path::new("/elsewhere/a.heif");
        let row = insert_test_screenshot(&storage, "/elsewhere/a.heif", 1).await;
        for result in [not_found(), Ok(Reply::Error("no".into()))] {
            let outcome = record_ocr(&storage, &OcrLogs::default(), row, path, result).await;
            assert_eq!(outcome, OcrOutcome::Skipped);
        }
        let launch = Err(OcrFailure::Launch(std::io::Error::other("gone")));
        let outcome = record_ocr(&storage, &OcrLogs::default(), row, path, launch).await;
        assert_eq!(outcome, OcrOutcome::Stop);
        assert_eq!(ocr_state(&storage, row), (false, None, 0));

        let outcome = record_ocr(
            &storage,
            &OcrLogs::default(),
            row,
            path,
            Ok(Reply::Text("t".into())),
        )
        .await;
        assert_eq!(outcome, OcrOutcome::Completed);
        assert_eq!(ocr_state(&storage, row), (true, Some("t".into()), 0));
    }

    #[tokio::test(start_paused = true)]
    async fn a_lasting_ocr_failure_logs_once_then_its_recovery() {
        let (storage, _dir) = temp_storage().await;
        let (row, path) = store_image(&storage, 1_700_000_000_000, b"x").await;
        let logs = OcrLogs::default();
        let log = crate::test_log::start();
        for _ in 0..200 {
            let result = Err(OcrFailure::ReadImage(std::io::ErrorKind::TimedOut.into()));
            record_ocr(&storage, &logs, row, &path, result).await;
        }
        record_ocr(&storage, &logs, row, &path, Ok(Reply::Text("t".into()))).await;
        let lines = log.take();
        let warns =
            crate::test_log::matching(&lines, log::Level::Warn, "OCR failed for screenshot");
        assert_eq!(warns.len(), 1, "{lines:#?}");
        assert!(!warns[0].text.contains('/'), "{}", warns[0].text);
        let infos = crate::test_log::matching(&lines, log::Level::Info, "OCR works again");
        assert_eq!(infos.len(), 1, "{lines:#?}");
        assert_eq!(infos[0].text, "OCR works again after 200 failures");
    }

    #[tokio::test(start_paused = true)]
    async fn ocr_failure_lines_hold_no_path() {
        let (storage, _dir) = temp_storage().await;
        let (row, path) = store_image(&storage, 1_700_000_000_000, b"x").await;
        let log = crate::test_log::start();
        let results = [
            Err(OcrFailure::Launch(std::io::Error::other("gone"))),
            Err(OcrFailure::Pipe(std::io::ErrorKind::BrokenPipe.into())),
            Err(OcrFailure::Exited),
            Ok(Reply::Error("vision failed".into())),
        ];
        for result in results {
            record_ocr(&storage, &OcrLogs::default(), row, &path, result).await;
        }
        let lines = log.take();
        let warns = crate::test_log::matching(&lines, log::Level::Warn, "OCR failed");
        assert_eq!(warns.len(), 4, "{lines:#?}");
        crate::test_log::assert_no_path(&lines);
    }

    #[tokio::test(start_paused = true)]
    async fn a_lasting_ocr_store_failure_logs_once_then_its_recovery() {
        let (storage, dir) = temp_storage().await;
        let (row, path) = store_image(&storage, 1_700_000_000_000, b"x").await;
        let logs = OcrLogs::default();
        let log = crate::test_log::start();
        // Two OCR failures first, so `logs.failed` owes a recovery line.
        for _ in 0..2 {
            let result = Err(OcrFailure::ReadImage(std::io::ErrorKind::TimedOut.into()));
            record_ocr(&storage, &logs, row, &path, result).await;
        }
        let db = raw_connection(&dir);
        db.execute_batch(
            "CREATE TRIGGER no_writes BEFORE UPDATE ON screenshots
             BEGIN SELECT RAISE(ABORT, 'no writes'); END",
        )
        .unwrap();
        for _ in 0..200 {
            record_ocr(&storage, &logs, row, &path, Ok(Reply::Text("t".into()))).await;
        }
        let while_failing = log.take();
        assert!(
            crate::test_log::matching(&while_failing, log::Level::Info, "OCR works again")
                .is_empty(),
            "{while_failing:#?}"
        );
        db.execute_batch("DROP TRIGGER no_writes").unwrap();
        record_ocr(&storage, &logs, row, &path, Ok(Reply::Text("t".into()))).await;
        let mut lines = while_failing;
        lines.extend(log.take());
        let errors =
            crate::test_log::matching(&lines, log::Level::Error, "Failed to store the OCR outcome");
        assert_eq!(errors.len(), 1, "{lines:#?}");
        assert!(!errors[0].text.contains('/'), "{}", errors[0].text);
        assert_eq!(
            errors[0].text,
            format!("Failed to store the OCR outcome for screenshot {row}: ConstraintViolation")
        );
        let infos =
            crate::test_log::matching(&lines, log::Level::Info, "OCR outcomes are stored again");
        assert_eq!(infos.len(), 1, "{lines:#?}");
        assert_eq!(
            infos[0].text,
            "OCR outcomes are stored again after 200 failures"
        );
        let works = crate::test_log::matching(&lines, log::Level::Info, "OCR works again");
        assert_eq!(works.len(), 1, "{lines:#?}");
        assert_eq!(works[0].text, "OCR works again after 2 failures");
    }

    #[tokio::test]
    async fn a_failed_launch_costs_no_attempt() {
        let (storage, _dir) = temp_storage().await;
        let (row, path) = store_image(&storage, 1_700_000_000_000, b"x").await;
        let result = Err(OcrFailure::Launch(std::io::Error::other("gone")));
        let outcome = record_ocr(&storage, &OcrLogs::default(), row, &path, result).await;
        assert_eq!(outcome, OcrOutcome::Stop);
        assert_eq!(ocr_state(&storage, row), (false, None, 0));
    }

    #[tokio::test]
    async fn a_result_for_a_deleted_or_replaced_row_changes_nothing() {
        let (storage, dir) = temp_storage().await;
        let (row, path) = store_image(&storage, 1_700_000_000_000, b"x").await;
        raw_connection(&dir)
            .execute("DELETE FROM screenshots", [])
            .unwrap();
        let text = || Ok(Reply::Text("stale".into()));
        let outcome = record_ocr(&storage, &OcrLogs::default(), row, &path, text()).await;
        assert_eq!(outcome, OcrOutcome::Completed);

        let (reused, _) = store_image(&storage, 1_700_000_000_001, b"y").await;
        assert_eq!(reused, row, "SQLite reuses the id");
        record_ocr(&storage, &OcrLogs::default(), row, &path, text()).await;
        record_ocr(
            &storage,
            &OcrLogs::default(),
            row,
            &path,
            Ok(Reply::Error("no".into())),
        )
        .await;
        assert_eq!(ocr_state(&storage, row), (false, None, 0));
    }

    #[tokio::test]
    async fn a_failed_write_stops_and_leaves_the_row_pending() {
        let (storage, dir) = temp_storage().await;
        let (row, path) = store_image(&storage, 1_700_000_000_000, b"x").await;
        raw_connection(&dir)
            .execute_batch(
                "CREATE TRIGGER no_writes BEFORE UPDATE ON screenshots
                 BEGIN SELECT RAISE(ABORT, 'no writes'); END",
            )
            .unwrap();
        for result in [Ok(Reply::Text("t".into())), Ok(Reply::Error("no".into()))] {
            let outcome = record_ocr(&storage, &OcrLogs::default(), row, &path, result).await;
            assert_eq!(outcome, OcrOutcome::Stop);
        }
        assert_eq!(ocr_state(&storage, row), (false, None, 0));
    }

    #[tokio::test]
    async fn a_shed_queued_or_cancelled_job_leaves_its_row_pending() {
        use crate::pipeline::counters::PipelineCounters;
        let (storage, dir) = temp_storage().await;
        let (tx, ocr_rx) = mpsc::channel(1);
        let live = Arc::new(LiveOcr::new());
        let sink = TokioOcrSink::new(tx, Arc::clone(&live));
        let counters = PipelineCounters::new();
        let enqueue = async |timestamp: i64| {
            let path = storage
                .allocate_screenshot_path(timestamp, "d")
                .await
                .unwrap();
            std::fs::write(&path, b"hang").unwrap();
            let record = ScreenshotMetadata {
                timestamp,
                image_path: path.to_str().unwrap().into(),
                ..sample_metadata()
            };
            insert_and_enqueue(record, path, storage.as_ref(), &sink, &counters)
                .await
                .unwrap();
        };

        enqueue(1).await;
        let long = Duration::from_secs(600);
        let received = dir.path().join("received");
        let script = format!(
            "read -r len; dd bs=1 count=\"$len\" >/dev/null 2>&1; touch '{}'; exec sleep 600",
            received.display()
        );
        let ocr = ocr_worker::scripted(&script, long, long);
        let looping = tokio::spawn(ocr_loop(storage.clone(), ocr_rx, ocr, live));
        wait_for_file(&received).await;
        enqueue(2).await; // stays in the queue
        enqueue(3).await; // the queue is full
        looping.abort();
        assert!(looping.await.unwrap_err().is_cancelled());
        enqueue(4).await; // the queue is closed

        let s = counters.snapshot();
        assert_eq!((s.ocr_enqueued, s.ocr_dropped), (2, 2));
        for row in 1..=4 {
            assert_eq!(ocr_state(&storage, row), (false, None, 0), "row {row}");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn ocr_loop_takes_no_jobs_during_the_back_off() {
        use crate::pipeline::sinks::OcrSink;
        let (storage, _dir) = temp_storage().await;
        let live = Arc::new(LiveOcr::new());
        let (ocr_tx, ocr_rx) = mpsc::channel(2);
        let queue = ocr_tx.clone();
        let sink = TokioOcrSink::new(ocr_tx, Arc::clone(&live));
        let mut keep = Vec::new();
        for row_id in 1..=2 {
            let mut f = tempfile::NamedTempFile::new().unwrap();
            std::io::Write::write_all(&mut f, b"x").unwrap();
            sink.try_enqueue(ocr_job(row_id, f.path()));
            keep.push(f);
        }
        let looping = tokio::spawn(ocr_loop(
            storage,
            ocr_rx,
            ocr_worker::unlaunchable().read_in_process(),
            Arc::clone(&live),
        ));

        tokio::time::sleep(Duration::from_secs(29)).await;
        assert_eq!(queue.capacity(), 1, "the second job must wait in the queue");
        assert!(!live.is_idle(), "a job held by the back-off still counts");
        tokio::time::sleep(Duration::from_secs(2)).await;
        assert_eq!(queue.capacity(), 2, "the back-off must end");
        looping.abort();
    }

    #[tokio::test]
    async fn ocr_loop_exits_on_empty_channel() {
        let (storage, _dir) = temp_storage().await;
        let (_ocr_tx, ocr_rx) = mpsc::channel(32);
        drop(_ocr_tx); // close immediately

        // Should return promptly without hanging
        let live = Arc::new(LiveOcr::new());
        ocr_loop(storage, ocr_rx, OcrClient::new(), live).await;
    }

    /// Waits for the file that a scripted worker writes once it has a job.
    async fn wait_for_file(path: &Path) {
        let there = async {
            while !path.exists() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        };
        tokio::time::timeout(Duration::from_secs(30), there)
            .await
            .expect("the worker never took the job");
    }

    async fn wait_until_idle(live: &LiveOcr) {
        tokio::time::timeout(Duration::from_secs(30), live.idle())
            .await
            .expect("live OCR never went idle");
    }

    fn ocr_job(row_id: i64, image_path: &Path) -> crate::pipeline::sinks::OcrJob {
        crate::pipeline::sinks::OcrJob {
            row_id,
            image_path: image_path.to_owned(),
        }
    }

    #[tokio::test]
    async fn live_ocr_is_idle_only_once_the_loop_waits_and_no_job_is_left() {
        use crate::pipeline::sinks::{OcrEnqueueResult, OcrSink};
        let (storage, dir) = temp_storage().await;
        let (received, go) = (dir.path().join("received"), dir.path().join("go"));
        let script = format!(
            r#"while read -r len; do dd bs=1 count="$len" >/dev/null 2>&1; touch '{}'; while [ ! -e '{}' ]; do sleep 0.02; done; printf '{{"text":"t"}}\n'; done"#,
            received.display(),
            go.display()
        );
        let long = Duration::from_secs(30);
        let live = Arc::new(LiveOcr::new());
        let (tx, ocr_rx) = mpsc::channel(8);
        let sink = TokioOcrSink::new(tx, Arc::clone(&live));
        assert!(!live.is_idle(), "the loop has not started");

        let looping = tokio::spawn(ocr_loop(
            storage.clone(),
            ocr_rx,
            ocr_worker::scripted(&script, long, long),
            Arc::clone(&live),
        ));
        wait_until_idle(&live).await;

        let (first, first_path) = store_image(&storage, 1, b"a").await;
        let (second, second_path) = store_image(&storage, 2, b"b").await;
        for (row, path) in [(first, &first_path), (second, &second_path)] {
            assert!(matches!(
                sink.try_enqueue(ocr_job(row, path)),
                OcrEnqueueResult::Enqueued
            ));
            assert!(!live.is_idle(), "the job counts before the loop takes it");
        }
        wait_for_file(&received).await;
        assert!(!live.is_idle(), "one job runs and one is queued");

        std::fs::write(&go, b"").unwrap();
        wait_until_idle(&live).await;
        for row in [first, second] {
            assert_eq!(ocr_state(&storage, row), (true, Some("t".into()), 0));
        }
        looping.abort();
    }

    /// Until it is written, the row still reads as pending.
    #[tokio::test]
    async fn a_job_counts_until_its_row_is_written() {
        use crate::pipeline::sinks::OcrSink;
        let (storage, dir) = temp_storage().await;
        let (row, path) = store_image(&storage, 1, b"a").await;
        let answered = dir.path().join("answered");
        let script = format!(
            r#"read -r len; dd bs=1 count="$len" >/dev/null 2>&1; printf '{{"text":"t"}}\n'; touch '{}'; read -r len"#,
            answered.display()
        );
        let live = Arc::new(LiveOcr::new());
        let (tx, ocr_rx) = mpsc::channel(8);
        let sink = TokioOcrSink::new(tx, Arc::clone(&live));
        let long = Duration::from_secs(30);

        let writer = raw_connection(&dir);
        writer.execute_batch("BEGIN IMMEDIATE").unwrap();
        sink.try_enqueue(ocr_job(row, &path));
        let looping = tokio::spawn(ocr_loop(
            storage.clone(),
            ocr_rx,
            ocr_worker::scripted(&script, long, long),
            Arc::clone(&live),
        ));
        wait_for_file(&answered).await;
        let early = tokio::time::timeout(Duration::from_millis(500), live.idle()).await;
        assert!(early.is_err(), "idle before the row was written");

        writer.execute_batch("COMMIT").unwrap();
        wait_until_idle(&live).await;
        assert_eq!(ocr_state(&storage, row), (true, Some("t".into()), 0));
        looping.abort();
    }

    #[tokio::test]
    async fn a_job_whose_row_does_not_change_still_finishes() {
        use crate::pipeline::sinks::OcrSink;
        for writes_fail in [false, true] {
            let (storage, dir) = temp_storage().await;
            let (_, path) = store_image(&storage, 1, b"a").await;
            if writes_fail {
                rusqlite::Connection::open(dir.path().join("chronicle.db"))
                    .unwrap()
                    .execute_batch("ALTER TABLE screenshots RENAME TO moved")
                    .unwrap();
            }
            let live = Arc::new(LiveOcr::new());
            let (tx, ocr_rx) = mpsc::channel(8);
            let sink = TokioOcrSink::new(tx, Arc::clone(&live));
            sink.try_enqueue(ocr_job(99, &path)); // no row has this id
            sink.try_enqueue(ocr_job(99, Path::new("/no/such.heif")));
            drop(sink);
            let long = Duration::from_secs(30);
            let ocr = ocr_worker::scripted(ocr_worker::HANGS_ON_HANG, long, long);
            ocr_loop(storage, ocr_rx, ocr, Arc::clone(&live)).await;
            assert!(live.is_idle(), "writes fail: {writes_fail}");
        }
    }

    #[test]
    fn a_refused_job_does_not_count() {
        use crate::pipeline::sinks::{OcrEnqueueResult, OcrSink};
        let live = Arc::new(LiveOcr::new());
        live.finish();
        let (tx, mut rx) = mpsc::channel(1);
        let sink = TokioOcrSink::new(tx, Arc::clone(&live));
        let path = Path::new("/a.heif");
        sink.try_enqueue(ocr_job(1, path));
        assert!(matches!(
            sink.try_enqueue(ocr_job(2, path)),
            OcrEnqueueResult::ChannelFull
        ));
        rx.try_recv().unwrap();
        live.finish();
        assert!(live.is_idle(), "only the first job counted");

        drop(rx);
        assert!(matches!(
            sink.try_enqueue(ocr_job(3, path)),
            OcrEnqueueResult::ChannelClosed
        ));
        assert!(live.is_idle());
    }

    #[tokio::test]
    async fn audio_store_loop_stores_segment() {
        use crate::pipeline::counters::PipelineCounters;
        use chronicle_audio::{AudioSource, CompletedSegment};

        let (storage, dir) = temp_storage().await;

        let staging_dir = dir.path().join("audio-staging");
        std::fs::create_dir_all(&staging_dir).unwrap();
        let staging_file = staging_dir.join("test_segment.opus");
        std::fs::write(&staging_file, b"fake opus data").unwrap();

        let segment = CompletedSegment {
            source: AudioSource::Microphone,
            path: staging_file.clone(),
            start_timestamp: 1_700_000_000_000,
            end_timestamp: 1_700_000_030_000,
        };

        let (tx, rx) = mpsc::channel(16);
        tx.send(segment).await.unwrap();
        drop(tx);

        audio_store_loop(
            storage.clone(),
            rx,
            disabled_sink(),
            PipelineCounters::new(),
        )
        .await;

        assert!(
            !staging_file.exists(),
            "staging file should have been moved"
        );

        let audio = storage.get_audio_segment(1).await.unwrap();
        assert_eq!(audio.start_timestamp, 1_700_000_000_000);
        assert_eq!(audio.end_timestamp, 1_700_000_030_000);
        assert_eq!(audio.source, "mic");
        assert!(audio.transcript.is_none());

        let perm_path = std::path::Path::new(&audio.audio_path);
        assert!(perm_path.exists(), "permanent audio file should exist");
        assert_eq!(std::fs::read(perm_path).unwrap(), b"fake opus data");
    }

    #[derive(Default)]
    struct RecordingTranscriptionSink {
        jobs: std::sync::Mutex<Vec<crate::pipeline::sinks::TranscriptionJob>>,
    }
    impl crate::pipeline::sinks::TranscriptionSink for RecordingTranscriptionSink {
        fn try_enqueue(
            &self,
            job: crate::pipeline::sinks::TranscriptionJob,
        ) -> crate::pipeline::sinks::TranscriptionEnqueueResult {
            self.jobs.lock().unwrap().push(job);
            crate::pipeline::sinks::TranscriptionEnqueueResult::Enqueued
        }
    }

    #[tokio::test]
    async fn audio_store_loop_enqueues_permanent_path() {
        use crate::pipeline::counters::PipelineCounters;
        use chronicle_audio::{AudioSource, CompletedSegment};
        use std::sync::atomic::Ordering;

        let (storage, dir) = temp_storage().await;
        let staging_dir = dir.path().join("audio-staging");
        std::fs::create_dir_all(&staging_dir).unwrap();
        let staging_file = staging_dir.join("enqueue_test.opus");
        std::fs::write(&staging_file, b"fake opus data").unwrap();

        let segment = CompletedSegment {
            source: AudioSource::Microphone,
            path: staging_file,
            start_timestamp: 1_700_000_000_000,
            end_timestamp: 1_700_000_030_000,
        };

        let counters = PipelineCounters::new();
        let sink = Arc::new(RecordingTranscriptionSink::default());
        let (tx, rx) = mpsc::channel(4);
        tx.send(segment).await.unwrap();
        drop(tx);
        audio_store_loop(storage.clone(), rx, sink.clone(), Arc::clone(&counters)).await;

        // Copy out of the guard before awaiting so we don't hold the lock
        // across the DB call (clippy::await_holding_lock).
        let (job_count, enqueued_row_id, enqueued_path) = {
            let jobs = sink.jobs.lock().unwrap();
            (jobs.len(), jobs[0].row_id, jobs[0].audio_path.clone())
        };
        assert_eq!(job_count, 1);
        // The enqueued path is the persisted (permanent) path, and it exists.
        let seg = storage.get_audio_segment(enqueued_row_id).await.unwrap();
        assert_eq!(enqueued_path.to_string_lossy(), seg.audio_path);
        assert!(enqueued_path.exists());
        assert_eq!(counters.transcription_enqueued.load(Ordering::Relaxed), 1);
    }

    #[tokio::test]
    async fn audio_store_loop_continues_on_missing_file() {
        use crate::pipeline::counters::PipelineCounters;
        use chronicle_audio::{AudioSource, CompletedSegment};

        let (storage, dir) = temp_storage().await;

        let staging_dir = dir.path().join("audio-staging");
        std::fs::create_dir_all(&staging_dir).unwrap();
        let good_file = staging_dir.join("good.opus");
        std::fs::write(&good_file, b"good data").unwrap();

        let bad_segment = CompletedSegment {
            source: AudioSource::System,
            path: PathBuf::from("/nonexistent/bad.opus"),
            start_timestamp: 1_700_000_000_000,
            end_timestamp: 1_700_000_030_000,
        };
        let good_segment = CompletedSegment {
            source: AudioSource::Microphone,
            path: good_file,
            start_timestamp: 1_700_000_060_000,
            end_timestamp: 1_700_000_090_000,
        };

        let (tx, rx) = mpsc::channel(16);
        tx.send(bad_segment).await.unwrap();
        tx.send(good_segment).await.unwrap();
        drop(tx);

        audio_store_loop(
            storage.clone(),
            rx,
            disabled_sink(),
            PipelineCounters::new(),
        )
        .await;

        let audio = storage.get_audio_segment(1).await.unwrap();
        assert_eq!(audio.source, "mic");
        assert_eq!(audio.start_timestamp, 1_700_000_060_000);
    }

    #[tokio::test]
    async fn audio_store_loop_exits_on_empty_channel() {
        use crate::pipeline::counters::PipelineCounters;
        use chronicle_audio::CompletedSegment;

        let (storage, _dir) = temp_storage().await;
        let (_tx, rx) = mpsc::channel::<CompletedSegment>(16);
        drop(_tx);
        audio_store_loop(storage, rx, disabled_sink(), PipelineCounters::new()).await;
    }

    #[tokio::test]
    async fn audio_store_loop_increments_counter() {
        use crate::pipeline::counters::PipelineCounters;
        use chronicle_audio::{AudioSource, CompletedSegment};

        let (storage, dir) = temp_storage().await;
        let staging_dir = dir.path().join("audio-staging");
        std::fs::create_dir_all(&staging_dir).unwrap();
        let staging_file = staging_dir.join("counter_test.opus");
        std::fs::write(&staging_file, b"data").unwrap();

        let (tx, rx) = mpsc::channel(16);
        tx.send(CompletedSegment {
            source: AudioSource::System,
            path: staging_file,
            start_timestamp: 1_700_000_000_000,
            end_timestamp: 1_700_000_030_000,
        })
        .await
        .unwrap();
        drop(tx);

        let counters = PipelineCounters::new();
        audio_store_loop(storage.clone(), rx, disabled_sink(), Arc::clone(&counters)).await;

        assert_eq!(counters.snapshot().audio_segments_persisted, 1);
    }

    #[tokio::test]
    async fn audio_store_loop_hardens_file_permissions() {
        use crate::pipeline::counters::PipelineCounters;
        use chronicle_audio::{AudioSource, CompletedSegment};
        use std::os::unix::fs::PermissionsExt;

        let (storage, dir) = temp_storage().await;

        let staging_dir = dir.path().join("audio-staging");
        std::fs::create_dir_all(&staging_dir).unwrap();
        let staging_file = staging_dir.join("perm_test.opus");
        // Write with permissive mode so we can verify the move tightens it
        std::fs::write(&staging_file, b"perm test data").unwrap();
        std::fs::set_permissions(&staging_file, std::fs::Permissions::from_mode(0o644)).unwrap();

        let segment = CompletedSegment {
            source: AudioSource::Microphone,
            path: staging_file.clone(),
            start_timestamp: 1_700_000_100_000,
            end_timestamp: 1_700_000_130_000,
        };

        let (tx, rx) = mpsc::channel(16);
        tx.send(segment).await.unwrap();
        drop(tx);

        audio_store_loop(
            storage.clone(),
            rx,
            disabled_sink(),
            PipelineCounters::new(),
        )
        .await;

        let audio = storage.get_audio_segment(1).await.unwrap();
        let perm_path = std::path::Path::new(&audio.audio_path);
        assert!(perm_path.exists(), "permanent audio file should exist");

        let mode = std::fs::metadata(perm_path).unwrap().permissions().mode() & 0o777;
        assert_eq!(
            mode, 0o600,
            "audio file should be owner-only (0o600), got {:#o}",
            mode
        );
    }

    #[test]
    fn ocr_enqueue_result_variants_compile() {
        use crate::pipeline::sinks::OcrEnqueueResult;
        let _ = OcrEnqueueResult::Enqueued;
        let _ = OcrEnqueueResult::ChannelFull;
        let _ = OcrEnqueueResult::ChannelClosed;
    }

    #[test]
    fn pipeline_counters_start_at_zero_and_increment() {
        use crate::pipeline::counters::PipelineCounters;
        use std::sync::atomic::Ordering;

        let counters = PipelineCounters::new();
        let s = counters.snapshot();
        assert_eq!(s.frames_processed, 0);
        assert_eq!(s.frames_failed, 0);
        assert_eq!(s.ocr_enqueued, 0);
        assert_eq!(s.ocr_dropped, 0);
        assert_eq!(s.audio_segments_persisted, 0);

        counters.frames_processed.fetch_add(3, Ordering::Relaxed);
        counters.ocr_dropped.fetch_add(7, Ordering::Relaxed);
        let s2 = counters.snapshot();
        assert_eq!(s2.frames_processed, 3);
        assert_eq!(s2.ocr_dropped, 7);
    }

    #[tokio::test]
    async fn bridge_audio_segments_forwards_to_tokio_channel() {
        use chronicle_audio::AudioSource;

        let (sync_tx, sync_rx) = std::sync::mpsc::channel::<CompletedSegment>();
        let (async_tx, mut async_rx) = mpsc::channel::<CompletedSegment>(16);

        let bridge = std::thread::Builder::new()
            .name("test-bridge".into())
            .spawn(move || bridge_audio_segments(sync_rx, async_tx))
            .unwrap();

        sync_tx
            .send(CompletedSegment {
                source: AudioSource::Microphone,
                path: PathBuf::from("/tmp/test.opus"),
                start_timestamp: 1_700_000_000_000,
                end_timestamp: 1_700_000_030_000,
            })
            .unwrap();

        let received = async_rx.recv().await.unwrap();
        assert_eq!(received.source, AudioSource::Microphone);
        assert_eq!(received.start_timestamp, 1_700_000_000_000);
        assert_eq!(received.end_timestamp, 1_700_000_030_000);
        assert_eq!(received.path, PathBuf::from("/tmp/test.opus"));

        drop(sync_tx);
        bridge.join().unwrap();
        assert!(async_rx.recv().await.is_none());
    }

    #[test]
    fn metadata_cache_hits_within_ttl() {
        use crate::pipeline::metadata::CachingAppMetadataProvider;
        use crate::pipeline::sinks::AppMetadataProvider;
        use chronicle_capture::AppMetadata;
        use std::sync::Arc;
        use std::sync::atomic::{AtomicU32, Ordering};
        use std::time::{Duration, Instant};

        let calls = Arc::new(AtomicU32::new(0));
        let calls_clone = Arc::clone(&calls);
        let lookup = move || {
            calls_clone.fetch_add(1, Ordering::SeqCst);
            AppMetadata::default()
        };
        let start = Instant::now();
        let clock = Arc::new(ManualClock::new(start));
        let provider = CachingAppMetadataProvider::new(
            lookup,
            Duration::from_millis(250),
            ClockHandle(Arc::clone(&clock)),
        );

        // First call populates the cache; second call within TTL must reuse it.
        let _ = provider.frontmost();
        let _ = provider.frontmost();
        assert_eq!(
            calls.load(Ordering::SeqCst),
            1,
            "second call within TTL should hit cache"
        );
    }

    #[test]
    fn metadata_cache_misses_after_ttl() {
        use crate::pipeline::metadata::CachingAppMetadataProvider;
        use crate::pipeline::sinks::AppMetadataProvider;
        use chronicle_capture::AppMetadata;
        use std::sync::Arc;
        use std::sync::atomic::{AtomicU32, Ordering};
        use std::time::{Duration, Instant};

        let calls = Arc::new(AtomicU32::new(0));
        let calls_clone = Arc::clone(&calls);
        let lookup = move || {
            calls_clone.fetch_add(1, Ordering::SeqCst);
            AppMetadata::default()
        };
        let start = Instant::now();
        let clock = Arc::new(ManualClock::new(start));
        let provider = CachingAppMetadataProvider::new(
            lookup,
            Duration::from_millis(250),
            ClockHandle(Arc::clone(&clock)),
        );

        // Prime the cache.
        let _ = provider.frontmost();
        assert_eq!(
            calls.load(Ordering::SeqCst),
            1,
            "first call must populate cache"
        );

        // Advance the clock past the TTL → next call must re-fetch.
        clock.set(start + Duration::from_millis(300));
        let _ = provider.frontmost();
        assert_eq!(
            calls.load(Ordering::SeqCst),
            2,
            "call after TTL must re-run the lookup"
        );
    }

    #[tokio::test]
    async fn storage_as_sink_inserts_record() {
        use crate::pipeline::sinks::ScreenshotSink;
        let (storage, _dir) = temp_storage().await;
        let record = chronicle_storage::ScreenshotMetadata {
            timestamp: 1_700_000_000_000,
            display_id: "d1".into(),
            app_name: None,
            app_bundle_id: None,
            window_title: None,
            image_path: "/tmp/nonexistent.heif".into(),
            ocr_text: None,
            phash: None,
            resolution: None,
            media_offset_ms: None,
            ocr_still_path: None,
            ocr_skipped: false,
        };
        let id: i64 = storage.as_ref().insert(record).await.unwrap();
        assert!(id > 0);
    }

    // --- `insert_and_enqueue` unit tests (Task 20) ---

    struct FakeSink {
        insert_returns: std::sync::Mutex<Option<anyhow::Result<i64>>>,
        deletes: std::sync::Mutex<Vec<PathBuf>>,
        delete_fails: bool,
    }
    impl FakeSink {
        fn ok(id: i64) -> Self {
            Self {
                insert_returns: std::sync::Mutex::new(Some(Ok(id))),
                deletes: std::sync::Mutex::new(Vec::new()),
                delete_fails: false,
            }
        }
        fn failing() -> Self {
            Self {
                insert_returns: std::sync::Mutex::new(Some(Err(anyhow::anyhow!("db down")))),
                deletes: std::sync::Mutex::new(Vec::new()),
                delete_fails: false,
            }
        }
        fn failing_with_undeletable_file() -> Self {
            Self {
                delete_fails: true,
                ..Self::failing()
            }
        }
        fn deletes(&self) -> Vec<PathBuf> {
            self.deletes.lock().unwrap().clone()
        }
    }
    #[async_trait::async_trait]
    impl crate::pipeline::sinks::ScreenshotSink for FakeSink {
        async fn insert(
            &self,
            _meta: chronicle_storage::ScreenshotMetadata,
        ) -> anyhow::Result<i64> {
            self.insert_returns
                .lock()
                .unwrap()
                .take()
                .unwrap_or_else(|| Err(anyhow::anyhow!("no prepared result")))
        }
        fn delete_file(&self, path: &std::path::Path) -> chronicle_storage::Result<()> {
            self.deletes.lock().unwrap().push(path.to_path_buf());
            if self.delete_fails {
                let e =
                    std::io::Error::new(std::io::ErrorKind::PermissionDenied, "/staging/a.heif");
                return Err(chronicle_storage::StorageError::Io(e));
            }
            Ok(())
        }
    }

    struct FakeOcr(pub crate::pipeline::sinks::OcrEnqueueResult);
    impl crate::pipeline::sinks::OcrSink for FakeOcr {
        fn try_enqueue(
            &self,
            _job: crate::pipeline::sinks::OcrJob,
        ) -> crate::pipeline::sinks::OcrEnqueueResult {
            match &self.0 {
                crate::pipeline::sinks::OcrEnqueueResult::Enqueued => {
                    crate::pipeline::sinks::OcrEnqueueResult::Enqueued
                }
                crate::pipeline::sinks::OcrEnqueueResult::ChannelFull => {
                    crate::pipeline::sinks::OcrEnqueueResult::ChannelFull
                }
                crate::pipeline::sinks::OcrEnqueueResult::ChannelClosed => {
                    crate::pipeline::sinks::OcrEnqueueResult::ChannelClosed
                }
            }
        }
    }

    fn sample_metadata() -> chronicle_storage::ScreenshotMetadata {
        chronicle_storage::ScreenshotMetadata {
            timestamp: 1_700_000_000_000,
            display_id: "d1".into(),
            app_name: None,
            app_bundle_id: None,
            window_title: None,
            image_path: "/tmp/x.heif".into(),
            ocr_text: None,
            phash: None,
            resolution: None,
            media_offset_ms: None,
            ocr_still_path: None,
            ocr_skipped: false,
        }
    }

    fn path_error() -> anyhow::Error {
        let e = std::io::Error::new(std::io::ErrorKind::PermissionDenied, "/Users/x/a.heif");
        chronicle_storage::StorageError::Io(e).into()
    }

    #[tokio::test(start_paused = true)]
    async fn a_lasting_frame_failure_logs_once_then_its_recovery() {
        let logs = PipelineLogs::default();
        let log = crate::test_log::start();
        for i in 0..200 {
            note_frame(&logs, 1, i, &Err(path_error()));
        }
        note_frame(&logs, 1, 200, &Ok(()));
        let lines = log.take();
        let errors =
            crate::test_log::matching(&lines, log::Level::Error, "Failed to process frame");
        assert_eq!(errors.len(), 1, "{lines:#?}");
        assert!(!errors[0].text.contains('/'), "{}", errors[0].text);
        assert_eq!(
            errors[0].text,
            "Failed to process frame (display=1, ts=0): PermissionDenied"
        );
        assert_eq!(errors[0].target, "chronicle_daemon::pipeline");
        let infos = crate::test_log::matching(&lines, log::Level::Info, "frames are stored again");
        assert_eq!(infos.len(), 1, "{lines:#?}");
        assert_eq!(infos[0].text, "frames are stored again after 200 failures");
    }

    #[tokio::test(start_paused = true)]
    async fn a_lasting_staged_delete_failure_logs_once_without_a_path() {
        use crate::pipeline::counters::PipelineCounters;
        let counters = PipelineCounters::new();
        let sink = FakeSink::failing_with_undeletable_file();
        let ocr = FakeOcr(crate::pipeline::sinks::OcrEnqueueResult::Enqueued);
        let log = crate::test_log::start();
        for _ in 0..200 {
            let _ = insert_and_enqueue(
                sample_metadata(),
                "/staging/a.heif".into(),
                &sink,
                &ocr,
                &counters,
            )
            .await;
        }
        let ok = FakeSink::failing();
        let _ = insert_and_enqueue(
            sample_metadata(),
            "/staging/a.heif".into(),
            &ok,
            &ocr,
            &counters,
        )
        .await;
        let lines = log.take();
        let warns = crate::test_log::matching(&lines, log::Level::Warn, "staged screenshot");
        assert_eq!(warns.len(), 1, "{lines:#?}");
        assert!(!warns[0].text.contains('/'), "{}", warns[0].text);
        assert_eq!(
            warns[0].text,
            "failed to delete a staged screenshot: PermissionDenied"
        );
        let infos = crate::test_log::matching(
            &lines,
            log::Level::Info,
            "staged screenshots are deleted again",
        );
        assert_eq!(infos.len(), 1, "{lines:#?}");
        assert_eq!(
            infos[0].text,
            "staged screenshots are deleted again after 200 failures"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn ocr_shedding_logs_its_first_drop_then_once_a_period() {
        use crate::pipeline::counters::PipelineCounters;
        use crate::pipeline::sinks::OcrEnqueueResult;
        let counters = PipelineCounters::new();
        let full = FakeOcr(OcrEnqueueResult::ChannelFull);
        let log = crate::test_log::start();
        for _ in 0..250 {
            insert_and_enqueue(
                sample_metadata(),
                "/s/a.heif".into(),
                &FakeSink::ok(1),
                &full,
                &counters,
            )
            .await
            .unwrap();
        }
        tokio::time::advance(crate::limited_log::PERIOD).await;
        insert_and_enqueue(
            sample_metadata(),
            "/s/a.heif".into(),
            &FakeSink::ok(1),
            &full,
            &counters,
        )
        .await
        .unwrap();
        let open = FakeOcr(OcrEnqueueResult::Enqueued);
        insert_and_enqueue(
            sample_metadata(),
            "/s/a.heif".into(),
            &FakeSink::ok(1),
            &open,
            &counters,
        )
        .await
        .unwrap();
        let lines = log.take();
        let warns = crate::test_log::matching(&lines, log::Level::Warn, "OCR channel full");
        assert_eq!(warns.len(), 2, "{lines:#?}");
        assert!(
            warns[0].text.contains("total drops: 1"),
            "{}",
            warns[0].text
        );
        assert!(
            warns[1].text.contains("249 more since the last line"),
            "{}",
            warns[1].text
        );
        let infos =
            crate::test_log::matching(&lines, log::Level::Info, "the OCR queue takes jobs again");
        assert_eq!(infos.len(), 1, "{lines:#?}");
        assert_eq!(
            infos[0].text,
            "the OCR queue takes jobs again after 251 failures"
        );
        crate::test_log::assert_no_path(&lines);
    }

    #[tokio::test(start_paused = true)]
    async fn a_closed_ocr_channel_logs_once() {
        use crate::pipeline::counters::PipelineCounters;
        let counters = PipelineCounters::new();
        let closed = FakeOcr(crate::pipeline::sinks::OcrEnqueueResult::ChannelClosed);
        let log = crate::test_log::start();
        for _ in 0..200 {
            insert_and_enqueue(
                sample_metadata(),
                "/s/a.heif".into(),
                &FakeSink::ok(1),
                &closed,
                &counters,
            )
            .await
            .unwrap();
        }
        let lines = log.take();
        assert_eq!(
            crate::test_log::matching(&lines, log::Level::Warn, "OCR channel closed").len(),
            1,
            "{lines:#?}"
        );
        crate::test_log::assert_no_path(&lines);
    }

    #[tokio::test]
    async fn insert_and_enqueue_happy_path() {
        use crate::pipeline::counters::PipelineCounters;
        let sink = FakeSink::ok(42);
        let ocr = FakeOcr(crate::pipeline::sinks::OcrEnqueueResult::Enqueued);
        let counters = PipelineCounters::new();
        crate::pipeline::insert_and_enqueue(
            sample_metadata(),
            PathBuf::from("/tmp/x.heif"),
            &sink,
            &ocr,
            &counters,
        )
        .await
        .unwrap();
        let s = counters.snapshot();
        assert_eq!(s.frames_processed, 1);
        assert_eq!(s.ocr_enqueued, 1);
        assert_eq!(s.frames_failed, 0);
        assert_eq!(s.ocr_dropped, 0);
        assert!(sink.deletes().is_empty());
    }

    #[tokio::test]
    async fn insert_and_enqueue_insert_failure_cleans_file() {
        use crate::pipeline::counters::PipelineCounters;
        let sink = FakeSink::failing();
        let ocr = FakeOcr(crate::pipeline::sinks::OcrEnqueueResult::Enqueued);
        let counters = PipelineCounters::new();
        let path = PathBuf::from("/tmp/failing.heif");
        // Insert failure must propagate so the caller can count the frame
        // as failed and log the underlying error.
        let err = crate::pipeline::insert_and_enqueue(
            sample_metadata(),
            path.clone(),
            &sink,
            &ocr,
            &counters,
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("db down"));
        assert_eq!(sink.deletes(), vec![path]);
        // `frames_failed` is incremented by `capture_store_loop` — not here.
        // Tests for that counter live at the loop level.
        let s = counters.snapshot();
        assert_eq!(s.frames_processed, 0);
        assert_eq!(s.ocr_enqueued, 0);
    }

    // Note: there is no unit test that directly exercises the loop-level
    // `frames_failed` increment for encode/harden/allocate_path failures,
    // because those paths need real `SCSampleBuffer` frames to drive
    // `process_frame`. The increment's correctness is covered by code review
    // — the single `fetch_add(1)` call is on the only error edge in
    // `capture_store_loop`, and `insert_and_enqueue` no longer increments
    // the counter itself (verified by `insert_and_enqueue_insert_failure_cleans_file`
    // above, which no longer asserts `frames_failed`).

    #[tokio::test]
    async fn insert_and_enqueue_ocr_full_increments_drop_counter() {
        use crate::pipeline::counters::PipelineCounters;
        let sink = FakeSink::ok(7);
        let ocr = FakeOcr(crate::pipeline::sinks::OcrEnqueueResult::ChannelFull);
        let counters = PipelineCounters::new();
        crate::pipeline::insert_and_enqueue(
            sample_metadata(),
            PathBuf::from("/tmp/full.heif"),
            &sink,
            &ocr,
            &counters,
        )
        .await
        .unwrap();
        let s = counters.snapshot();
        assert_eq!(s.frames_processed, 1);
        assert_eq!(s.ocr_dropped, 1);
        assert_eq!(s.ocr_enqueued, 0);
    }

    #[tokio::test]
    async fn insert_and_enqueue_ocr_closed_increments_drop_counter() {
        use crate::pipeline::counters::PipelineCounters;
        let sink = FakeSink::ok(8);
        let ocr = FakeOcr(crate::pipeline::sinks::OcrEnqueueResult::ChannelClosed);
        let counters = PipelineCounters::new();
        crate::pipeline::insert_and_enqueue(
            sample_metadata(),
            PathBuf::from("/tmp/closed.heif"),
            &sink,
            &ocr,
            &counters,
        )
        .await
        .unwrap();
        let s = counters.snapshot();
        assert_eq!(s.ocr_dropped, 1);
    }

    // --- `transcribe_loop` tests (Task 9) ---

    /// A `stop_after_current` flag that is never set — the normal case for tests
    /// that only care about draining to channel close.
    fn never_stop() -> Arc<std::sync::atomic::AtomicBool> {
        Arc::new(std::sync::atomic::AtomicBool::new(false))
    }

    /// A `ready` check that always says yes.
    fn always_ready() -> Arc<dyn Fn() -> bool + Send + Sync> {
        Arc::new(|| true)
    }

    /// Await `f`, failing after 10 s instead of hanging the suite.
    async fn bounded<F: std::future::Future>(f: F) -> F::Output {
        tokio::time::timeout(std::time::Duration::from_secs(10), f)
            .await
            .expect("timed out after 10 s")
    }

    /// A speed record a test doesn't read.
    fn no_speed() -> Arc<crate::pipeline::counters::TranscribeSpeed> {
        Arc::default()
    }

    /// A gate that is always open: external power, live OCR idle.
    fn open_gate() -> backfill::BackfillGate {
        let live = crate::pipeline::sinks::LiveOcr::new();
        live.finish();
        backfill::BackfillGate::new(|| true, Arc::new(live))
    }

    fn gate_with_power(
        power: &Arc<std::sync::atomic::AtomicBool>,
        live: &Arc<crate::pipeline::sinks::LiveOcr>,
    ) -> backfill::BackfillGate {
        let power = Arc::clone(power);
        backfill::BackfillGate::new(
            move || power.load(std::sync::atomic::Ordering::Relaxed),
            Arc::clone(live),
        )
    }

    fn idle_live_ocr() -> Arc<crate::pipeline::sinks::LiveOcr> {
        let live = crate::pipeline::sinks::LiveOcr::new();
        live.finish();
        Arc::new(live)
    }

    /// Wait, under paused time, until something waits on `live`. Fails after
    /// 1,000 polls instead of hanging.
    async fn wait_for_ocr_waiter(live: &crate::pipeline::sinks::LiveOcr) {
        for _ in 0..1_000 {
            if live.has_waiter() {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
        panic!("nothing waited on live OCR");
    }

    /// A backfill receiver whose sender is already gone. A closed backfill
    /// channel only disables its branch, so the loop behaves as before.
    fn no_backfill() -> mpsc::Receiver<crate::pipeline::sinks::BackfillJob> {
        mpsc::channel(1).1
    }

    /// Run one backfill job through a fresh loop and return its outcome.
    async fn run_one_backfill(
        handle: Arc<crate::provisioning::EngineHandle>,
        storage: Arc<Storage>,
        row_id: i64,
        audio_path: PathBuf,
    ) -> crate::pipeline::sinks::BackfillOutcome {
        let (live_tx, live_rx) = mpsc::channel(1);
        let (backfill_tx, backfill_rx) = mpsc::channel(1);
        let loop_handle = tokio::spawn(transcribe_loop(
            handle,
            storage,
            live_rx,
            backfill_rx,
            no_speed(),
            never_stop(),
        ));
        let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
        backfill_tx
            .send(crate::pipeline::sinks::BackfillJob {
                row_id,
                audio_path,
                reply: reply_tx,
                cancel: chronicle_ipc::CancellationToken::new(),
                ready: always_ready(),
            })
            .await
            .unwrap();
        let outcome = reply_rx.await.expect("worker dropped the reply");
        drop(live_tx);
        loop_handle.await.unwrap();
        outcome
    }

    /// A running `transcribe_loop` and `backfill_loop`, wired as `run` wires them,
    /// apart from a smaller live channel, an always-open gate and a speed record
    /// of its own.
    struct Worker {
        live_tx: mpsc::Sender<crate::pipeline::sinks::TranscriptionJob>,
        cancel: chronicle_ipc::CancellationToken,
        loop_handle: tokio::task::JoinHandle<()>,
        backfill_handle: tokio::task::JoinHandle<()>,
    }

    fn start_worker(
        handle: Arc<crate::provisioning::EngineHandle>,
        storage: Arc<Storage>,
    ) -> Worker {
        let (live_tx, live_rx) = mpsc::channel(4);
        let (backfill_tx, backfill_rx) = mpsc::channel(1);
        let cancel = chronicle_ipc::CancellationToken::new();
        let loop_handle = tokio::spawn(transcribe_loop(
            Arc::clone(&handle),
            Arc::clone(&storage),
            live_rx,
            backfill_rx,
            no_speed(),
            never_stop(),
        ));
        let backfill_handle = tokio::spawn(backfill::backfill_loop(
            handle,
            storage,
            backfill_tx,
            open_gate(),
            Arc::new(backfill::BackfillStatus::default()),
            cancel.clone(),
        ));
        Worker {
            live_tx,
            cancel,
            loop_handle,
            backfill_handle,
        }
    }

    impl Worker {
        async fn stop(self) {
            self.cancel.cancel();
            self.backfill_handle.await.unwrap();
            drop(self.live_tx);
            self.loop_handle.await.unwrap();
        }
    }

    /// Poll `check` every 100 ms until it holds, failing after 120 s. The
    /// budget exceeds `IDLE_POLL`, so a model load is always noticed in time.
    async fn wait_until<F, Fut>(mut check: F)
    where
        F: FnMut() -> Fut,
        Fut: std::future::Future<Output = bool>,
    {
        for _ in 0..1_200 {
            if check().await {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
        panic!("condition not reached");
    }

    /// Lets a test park a job *inside* `transcribe` — signalling when it has
    /// entered, then blocking until released. `transcribe` runs on a
    /// `spawn_blocking` thread, so the release side is a std channel (blocking
    /// there is correct); the entered side is a oneshot so the async test can
    /// await it without occupying a runtime worker.
    struct TranscribeGate {
        entered: std::sync::Mutex<Option<tokio::sync::oneshot::Sender<()>>>,
        release: std::sync::Mutex<Option<std::sync::mpsc::Receiver<()>>>,
    }

    impl TranscribeGate {
        /// Signal entry, then block until released.
        fn pass(&self) {
            if let Some(tx) = self.entered.lock().unwrap().take() {
                let _ = tx.send(());
            }
            // take() first so the guard is released before we block.
            let rx = self.release.lock().unwrap().take();
            if let Some(rx) = rx {
                let _ = rx.recv();
            }
        }
    }

    struct FakeTranscriber {
        text: String,
        variant: String,
        gate: Option<TranscribeGate>,
    }
    impl chronicle_transcription::Transcriber for FakeTranscriber {
        fn transcribe(
            &self,
            _pcm: &[f32],
        ) -> Result<chronicle_transcription::Transcript, chronicle_transcription::TranscriptionError>
        {
            if let Some(gate) = &self.gate {
                gate.pass();
            }
            Ok(chronicle_transcription::Transcript {
                text: self.text.clone(),
                language: Some("en".into()),
            })
        }
        fn variant(&self) -> &str {
            &self.variant
        }
    }

    #[tokio::test(start_paused = true)]
    async fn the_transcribe_loop_limits_lines_across_jobs() {
        let (storage, good_row, good_path, dir) = persist_segment_with_opus().await;
        let storage = Arc::new(storage);
        let mut missing = Vec::new();
        for i in 0..200 {
            let path = dir.path().join(format!("missing-{i}.opus"));
            missing.push((insert_pending_row(&storage, &path).await, path));
        }
        let handle = handle_with(base_engine("hi"));
        let (tx, rx) = mpsc::channel(256);
        let log = crate::test_log::start();
        let loop_handle = tokio::spawn(transcribe_loop(
            Arc::clone(&handle),
            Arc::clone(&storage),
            rx,
            no_backfill(),
            no_speed(),
            never_stop(),
        ));
        for (row_id, audio_path) in missing {
            tx.send(crate::pipeline::sinks::TranscriptionJob { row_id, audio_path })
                .await
                .unwrap();
        }
        tx.send(crate::pipeline::sinks::TranscriptionJob {
            row_id: good_row,
            audio_path: good_path,
        })
        .await
        .unwrap();
        drop(tx);
        loop_handle.await.unwrap();
        let lines = log.take();
        let warns =
            crate::test_log::matching(&lines, log::Level::Warn, "transcription failed for segment");
        assert_eq!(warns.len(), 1, "{lines:#?}");
        exact_info(
            &lines,
            "transcription works again",
            "transcription works again after 200 failures",
        );
        crate::test_log::assert_no_path(&lines);
    }

    #[tokio::test(start_paused = true)]
    async fn a_failed_live_check_logs_once_and_recovers_on_the_next_check() {
        let (storage, row, path, dir) = persist_segment_with_opus().await;
        let storage = Arc::new(storage);
        let handle = handle_with(base_engine("hi"));
        let db = raw_connection(&dir);
        db.execute_batch("ALTER TABLE audio_segments RENAME TO hidden_segments")
            .unwrap();
        let (tx, rx) = mpsc::channel(256);
        let (backfill_tx, backfill_rx) = mpsc::channel(1);
        let log = crate::test_log::start();
        let loop_handle = tokio::spawn(transcribe_loop(
            Arc::clone(&handle),
            Arc::clone(&storage),
            rx,
            backfill_rx,
            no_speed(),
            never_stop(),
        ));
        for _ in 0..200 {
            tx.send(crate::pipeline::sinks::TranscriptionJob {
                row_id: row,
                audio_path: path.clone(),
            })
            .await
            .unwrap();
        }
        // The loop takes a backfill job only once no live job waits and the
        // current one is done. This one is cancelled, so the loop drops it
        // without a check, and its reply closes after the 200th live job.
        let (reply, done) = tokio::sync::oneshot::channel();
        let cancel = chronicle_ipc::CancellationToken::new();
        cancel.cancel();
        backfill_tx
            .send(crate::pipeline::sinks::BackfillJob {
                row_id: row,
                audio_path: path.clone(),
                reply,
                cancel,
                ready: always_ready(),
            })
            .await
            .unwrap();
        assert!(done.await.is_err());
        let while_failing = log.take();
        db.execute_batch("ALTER TABLE hidden_segments RENAME TO audio_segments")
            .unwrap();
        tx.send(crate::pipeline::sinks::TranscriptionJob {
            row_id: row,
            audio_path: path.clone(),
        })
        .await
        .unwrap();
        drop(tx);
        loop_handle.await.unwrap();
        let mut lines = while_failing;
        lines.extend(log.take());
        let warns = crate::test_log::matching(&lines, log::Level::Warn, "before transcribing");
        assert_eq!(warns.len(), 1, "{lines:#?}");
        assert_eq!(
            warns[0].text,
            format!("could not check segment {row} before transcribing: Unknown")
        );
        exact_info(
            &lines,
            "segments can be checked again",
            "segments can be checked again after 200 failures",
        );
    }

    fn exact_info(lines: &[crate::test_log::Line], needle: &str, text: &str) {
        let infos = crate::test_log::matching(lines, log::Level::Info, needle);
        assert_eq!(infos.len(), 1, "{lines:#?}");
        assert_eq!(infos[0].text, text);
    }

    #[tokio::test(start_paused = true)]
    async fn a_lasting_engine_failure_logs_once_then_its_recovery() {
        let (storage, good_row, good_path, dir) = persist_segment_with_opus().await;
        let missing = dir.path().join("missing.opus");
        let row = insert_pending_row(&storage, &missing).await;
        let engine: Arc<dyn chronicle_transcription::Transcriber> = Arc::new(base_engine("hi"));
        let logs = TranscribeLogs::default();
        let log = crate::test_log::start();
        for _ in 0..200 {
            process_job(
                Arc::clone(&engine),
                &storage,
                &logs,
                &no_speed(),
                row,
                missing.clone(),
                None,
            )
            .await;
        }
        process_job(
            Arc::clone(&engine),
            &storage,
            &logs,
            &no_speed(),
            good_row,
            good_path,
            None,
        )
        .await;
        let lines = log.take();
        let warns =
            crate::test_log::matching(&lines, log::Level::Warn, "transcription failed for segment");
        assert_eq!(warns.len(), 1, "{lines:#?}");
        assert!(!warns[0].text.contains('/'), "{}", warns[0].text);
        exact_info(
            &lines,
            "transcription works again",
            "transcription works again after 200 failures",
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_panic_with_a_path_in_it_is_logged_without_the_path() {
        struct PanicsWithAPath;
        impl chronicle_transcription::Transcriber for PanicsWithAPath {
            fn transcribe(
                &self,
                _pcm: &[f32],
            ) -> Result<
                chronicle_transcription::Transcript,
                chronicle_transcription::TranscriptionError,
            > {
                panic!("cannot read /Users/someone/secret.opus");
            }
            fn variant(&self) -> &str {
                "panics"
            }
        }
        let (storage, row, path, _dir) = persist_segment_with_opus().await;
        let engine: Arc<dyn chronicle_transcription::Transcriber> = Arc::new(PanicsWithAPath);
        let logs = TranscribeLogs::default();
        let log = crate::test_log::start();
        process_job(
            engine,
            &storage,
            &logs,
            &no_speed(),
            row,
            path.clone(),
            None,
        )
        .await;
        let good: Arc<dyn chronicle_transcription::Transcriber> = Arc::new(base_engine("hi"));
        process_job(good, &storage, &logs, &no_speed(), row, path, None).await;
        let lines = log.take();
        let errors =
            crate::test_log::matching(&lines, log::Level::Error, "transcription task failed");
        assert_eq!(errors.len(), 1, "{lines:#?}");
        assert_eq!(
            errors[0].text,
            format!("transcription task failed for segment {row}: it panicked")
        );
        exact_info(
            &lines,
            "transcription works again",
            "transcription works again after 1 failures",
        );
        crate::test_log::assert_no_path(&lines);
    }

    #[tokio::test(start_paused = true)]
    async fn a_lasting_attempt_write_failure_logs_once() {
        let (storage, dir) = temp_storage().await;
        let missing = dir.path().join("audio/missing.opus");
        let row = insert_pending_row(&storage, &missing).await;
        raw_connection(&dir)
            .execute_batch(
                "CREATE TRIGGER no_attempts BEFORE UPDATE OF transcribe_attempts ON audio_segments
                 BEGIN SELECT RAISE(ABORT, 'forced write failure'); END;",
            )
            .unwrap();
        let engine: Arc<dyn chronicle_transcription::Transcriber> = Arc::new(base_engine("hi"));
        let logs = TranscribeLogs::default();
        let log = crate::test_log::start();
        for _ in 0..200 {
            process_job(
                Arc::clone(&engine),
                &storage,
                &logs,
                &no_speed(),
                row,
                missing.clone(),
                None,
            )
            .await;
        }
        raw_connection(&dir)
            .execute_batch("DROP TRIGGER no_attempts")
            .unwrap();
        process_job(
            Arc::clone(&engine),
            &storage,
            &logs,
            &no_speed(),
            row,
            missing.clone(),
            None,
        )
        .await;
        let lines = log.take();
        let errors = crate::test_log::matching(
            &lines,
            log::Level::Error,
            "failed to record transcription attempt",
        );
        assert_eq!(errors.len(), 1, "{lines:#?}");
        assert!(!errors[0].text.contains('/'), "{}", errors[0].text);
        assert_eq!(
            errors[0].text,
            format!(
                "failed to record transcription attempt for segment {row}: ConstraintViolation"
            )
        );
        exact_info(
            &lines,
            "transcription attempts are recorded again",
            "transcription attempts are recorded again after 200 failures",
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_lasting_result_write_failure_logs_once() {
        let (storage, row, path, dir) = persist_segment_with_opus().await;
        raw_connection(&dir)
            .execute_batch(
                "CREATE TRIGGER fail_result BEFORE UPDATE OF transcript ON audio_segments
                 BEGIN SELECT RAISE(ABORT, 'forced write failure'); END;",
            )
            .unwrap();
        let engine: Arc<dyn chronicle_transcription::Transcriber> = Arc::new(base_engine("hi"));
        let logs = TranscribeLogs::default();
        let log = crate::test_log::start();
        for _ in 0..200 {
            process_job(
                Arc::clone(&engine),
                &storage,
                &logs,
                &no_speed(),
                row,
                path.clone(),
                None,
            )
            .await;
        }
        raw_connection(&dir)
            .execute_batch("DROP TRIGGER fail_result")
            .unwrap();
        process_job(
            Arc::clone(&engine),
            &storage,
            &logs,
            &no_speed(),
            row,
            path.clone(),
            None,
        )
        .await;
        let lines = log.take();
        let errors = crate::test_log::matching(
            &lines,
            log::Level::Error,
            "failed to record transcription result",
        );
        assert_eq!(errors.len(), 1, "{lines:#?}");
        assert!(!errors[0].text.contains('/'), "{}", errors[0].text);
        assert_eq!(
            errors[0].text,
            format!("failed to record transcription result for segment {row}: ConstraintViolation")
        );
        exact_info(
            &lines,
            "transcription results are stored again",
            "transcription results are stored again after 200 failures",
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_lasting_check_failure_logs_once_then_its_recovery() {
        let (storage, row, path, dir) = persist_segment_with_opus().await;
        let handle = handle_with(base_engine("hi"));
        let cancel = chronicle_ipc::CancellationToken::new();
        let db = raw_connection(&dir);
        db.execute_batch("ALTER TABLE audio_segments RENAME TO hidden_segments")
            .unwrap();
        let logs = TranscribeLogs::default();
        let log = crate::test_log::start();
        for _ in 0..200 {
            run_backfill(
                &handle,
                &storage,
                &logs,
                &no_speed(),
                StartChecks {
                    cancel: &cancel,
                    ready: &|| true,
                },
                row,
                path.clone(),
            )
            .await;
        }
        db.execute_batch("ALTER TABLE hidden_segments RENAME TO audio_segments")
            .unwrap();
        run_backfill(
            &handle,
            &storage,
            &logs,
            &no_speed(),
            StartChecks {
                cancel: &cancel,
                ready: &|| true,
            },
            row,
            path.clone(),
        )
        .await;
        let lines = log.take();
        let warns = crate::test_log::matching(&lines, log::Level::Warn, "could not check segment");
        assert_eq!(warns.len(), 1, "{lines:#?}");
        assert!(!warns[0].text.contains('/'), "{}", warns[0].text);
        assert_eq!(
            warns[0].text,
            format!("backfill could not check segment {row}: Unknown")
        );
        exact_info(
            &lines,
            "segments can be checked again",
            "segments can be checked again after 200 failures",
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_check_failure_recovers_on_a_skip_and_on_cancel() {
        for cancelled in [false, true] {
            let (storage, row, path, dir) = persist_segment_with_opus().await;
            let handle = handle_with(base_engine("hi"));
            let cancel = chronicle_ipc::CancellationToken::new();
            let db = raw_connection(&dir);
            db.execute_batch("ALTER TABLE audio_segments RENAME TO hidden_segments")
                .unwrap();
            let logs = TranscribeLogs::default();
            let log = crate::test_log::start();
            for _ in 0..3 {
                run_backfill(
                    &handle,
                    &storage,
                    &logs,
                    &no_speed(),
                    StartChecks {
                        cancel: &cancel,
                        ready: &|| true,
                    },
                    row,
                    path.clone(),
                )
                .await;
            }
            db.execute_batch("ALTER TABLE hidden_segments RENAME TO audio_segments")
                .unwrap();
            // A cancelled check skips a row that needs work. A missing row
            // needs none.
            let target = if cancelled {
                cancel.cancel();
                row
            } else {
                row + 1_000
            };
            let outcome = run_backfill(
                &handle,
                &storage,
                &logs,
                &no_speed(),
                StartChecks {
                    cancel: &cancel,
                    ready: &|| true,
                },
                target,
                path.clone(),
            )
            .await;
            assert!(
                matches!(outcome, crate::pipeline::sinks::BackfillOutcome::Skipped),
                "cancelled={cancelled}"
            );
            let lines = log.take();
            exact_info(
                &lines,
                "segments can be checked again",
                "segments can be checked again after 3 failures",
            );
        }
    }

    /// A `FakeTranscriber` already installed in an `EngineHandle` — the shape
    /// `transcribe_loop` takes now that it resolves per segment.
    fn handle_with(engine: FakeTranscriber) -> Arc<crate::provisioning::EngineHandle> {
        let handle = Arc::new(crate::provisioning::EngineHandle::new());
        handle.set(Arc::new(engine));
        handle
    }

    /// The common case: a fake engine reporting variant "base", no gate.
    fn base_engine(text: &str) -> FakeTranscriber {
        FakeTranscriber {
            text: text.into(),
            variant: "base".into(),
            gate: None,
        }
    }

    /// A fake engine reporting an arbitrary variant, no gate.
    fn engine_variant(text: &str, variant: &str) -> FakeTranscriber {
        FakeTranscriber {
            text: text.into(),
            variant: variant.into(),
            gate: None,
        }
    }

    /// What a `ScriptedTranscriber` does on every call.
    enum Script {
        Text(&'static str),
        /// "speech" when the PCM carries signal, "" when it is silence.
        BySignal,
        WhisperErr,
        WhisperErrWithLines,
        Panic,
    }

    /// Whether decoded PCM carries signal rather than silence.
    fn has_signal(pcm: &[f32]) -> bool {
        pcm.iter().any(|s| s.abs() > 0.01)
    }

    /// A fake that follows a script, counts its calls, and records whether
    /// each call's PCM carried signal, in call order.
    struct ScriptedTranscriber {
        script: Script,
        calls: std::sync::atomic::AtomicUsize,
        signals: std::sync::Mutex<Vec<bool>>,
        gate: Option<TranscribeGate>,
    }
    impl ScriptedTranscriber {
        fn new(script: Script) -> Arc<Self> {
            Arc::new(Self {
                script,
                calls: std::sync::atomic::AtomicUsize::new(0),
                signals: std::sync::Mutex::new(Vec::new()),
                gate: None,
            })
        }
        fn calls(&self) -> usize {
            self.calls.load(std::sync::atomic::Ordering::Relaxed)
        }
        fn signals(&self) -> Vec<bool> {
            self.signals.lock().unwrap().clone()
        }
    }
    impl chronicle_transcription::Transcriber for ScriptedTranscriber {
        fn transcribe(
            &self,
            pcm: &[f32],
        ) -> Result<chronicle_transcription::Transcript, chronicle_transcription::TranscriptionError>
        {
            self.calls
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            self.signals.lock().unwrap().push(has_signal(pcm));
            if let Some(gate) = &self.gate {
                gate.pass();
            }
            let text = match self.script {
                Script::Text(text) => text,
                Script::BySignal if has_signal(pcm) => "speech",
                Script::BySignal => "",
                Script::WhisperErr => {
                    return Err(chronicle_transcription::TranscriptionError::whisper(
                        "scripted failure",
                    ));
                }
                Script::WhisperErrWithLines => {
                    return Err(chronicle_transcription::TranscriptionError::whisper(
                        "scripted failure",
                    )
                    .with_whisper_lines(
                        chronicle_transcription::WhisperLines {
                            lines: vec![
                                chronicle_transcription::WhisperLine {
                                    level: log::Level::Info,
                                    text: "cause".into(),
                                },
                                chronicle_transcription::WhisperLine {
                                    level: log::Level::Error,
                                    text: "boom".into(),
                                },
                            ],
                            more: 0,
                        },
                    ));
                }
                Script::Panic => panic!("scripted panic"),
            };
            Ok(chronicle_transcription::Transcript {
                text: text.into(),
                language: Some("en".into()),
            })
        }
        fn variant(&self) -> &str {
            "base"
        }
    }

    /// An `EngineHandle` holding `engine`, which the caller keeps to read `calls`.
    fn handle_with_scripted(
        engine: &Arc<ScriptedTranscriber>,
    ) -> Arc<crate::provisioning::EngineHandle> {
        let handle = Arc::new(crate::provisioning::EngineHandle::new());
        handle.set(Arc::clone(engine) as Arc<dyn chronicle_transcription::Transcriber>);
        handle
    }

    /// One second of a 220 Hz tone at `amplitude`; 0.0 writes silence.
    fn write_opus(path: &std::path::Path, amplitude: f32) {
        use chronicle_audio::OggOpusEncoder;
        let samples: Vec<f32> = (0..48_000)
            .map(|i| (i as f32 * 220.0 * std::f32::consts::TAU / 48_000.0).sin() * amplitude)
            .collect();
        OggOpusEncoder::new(24_000, opus::Application::Voip)
            .encode_to_file(&samples, path)
            .unwrap();
    }

    /// Insert an untranscribed row pointing at `audio_path`.
    async fn insert_pending_row(storage: &Storage, audio_path: &std::path::Path) -> i64 {
        storage
            .insert_audio_segment(chronicle_storage::AudioSegmentMetadata {
                start_timestamp: 1_700_000_000_000,
                end_timestamp: 1_700_000_030_000,
                source: "mic".into(),
                audio_path: audio_path.to_string_lossy().into_owned(),
                transcript: None,
                whisper_model: None,
                language: None,
            })
            .await
            .unwrap()
    }

    /// Attempts recorded on a row with no stamp and no text. `AudioSegment` does
    /// not carry the column, so this reads it through `needs_transcription`.
    async fn attempts(storage: &Storage, row_id: i64) -> u32 {
        let path = PathBuf::from(storage.get_audio_segment(row_id).await.unwrap().audio_path);
        for n in 0..=10 {
            if storage
                .needs_transcription(row_id, &path, n + 1)
                .await
                .unwrap()
            {
                return n;
            }
        }
        panic!("row {row_id} is stamped, has text, or has more than 10 attempts");
    }

    // Persist a row whose audio_path points at a real .opus file. Returns the
    // TempDir so the caller keeps it (and the file) alive for the test's duration.
    async fn persist_segment_with_opus()
    -> (Arc<Storage>, i64, std::path::PathBuf, tempfile::TempDir) {
        let (storage, dir) = temp_storage().await;
        let path = dir.path().join("seg.opus");
        write_opus(&path, 0.2);
        let row_id = storage
            .insert_audio_segment(chronicle_storage::AudioSegmentMetadata {
                start_timestamp: 1_700_000_000_000,
                end_timestamp: 1_700_000_030_000,
                source: "mic".into(),
                audio_path: path.to_string_lossy().into_owned(),
                transcript: None,
                whisper_model: None,
                language: None,
            })
            .await
            .unwrap();
        (storage, row_id, path, dir)
    }

    /// The point of resolving per segment: a swap mid-queue must affect the
    /// NEXT job, never the one already in flight, and each transcript must be
    /// stamped by the engine that actually produced it (design §3.3).
    #[tokio::test]
    async fn transcribe_loop_swap_mid_queue_stamps_each_engine() {
        let (storage, row_a, opus_path, _dir) = persist_segment_with_opus().await;
        let row_b = storage
            .insert_audio_segment(chronicle_storage::AudioSegmentMetadata {
                start_timestamp: 1_700_000_030_000,
                end_timestamp: 1_700_000_060_000,
                source: "mic".into(),
                audio_path: opus_path.to_string_lossy().into_owned(),
                transcript: None,
                whisper_model: None,
                language: None,
            })
            .await
            .unwrap();

        let handle = handle_with(base_engine("first"));
        let (tx, rx) = mpsc::channel(4);
        let loop_handle = tokio::spawn(transcribe_loop(
            Arc::clone(&handle),
            storage.clone(),
            rx,
            no_backfill(),
            no_speed(),
            never_stop(),
        ));
        tokio::task::yield_now().await;

        tx.send(crate::pipeline::sinks::TranscriptionJob {
            row_id: row_a,
            audio_path: opus_path.clone(),
        })
        .await
        .unwrap();
        // Wait until job A is persisted, then swap engines and send job B.
        let mut persisted = false;
        for _ in 0..200 {
            if storage
                .get_audio_segment(row_a)
                .await
                .unwrap()
                .transcript
                .is_some()
            {
                persisted = true;
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        // Distinguishes a slow machine from a real swap-hit-the-wrong-job bug:
        // without this, a timeout falls through and surfaces as row A stamped
        // "small", which reads like a product defect.
        assert!(persisted, "timed out waiting for row A to persist");
        handle.set(Arc::new(engine_variant("second", "small")));
        tx.send(crate::pipeline::sinks::TranscriptionJob {
            row_id: row_b,
            audio_path: opus_path.clone(),
        })
        .await
        .unwrap();
        drop(tx);
        loop_handle.await.unwrap();

        let a = storage.get_audio_segment(row_a).await.unwrap();
        let b = storage.get_audio_segment(row_b).await.unwrap();
        assert_eq!(a.whisper_model.as_deref(), Some("base"));
        assert_eq!(b.whisper_model.as_deref(), Some("small"));
        assert_eq!(a.transcript.as_deref(), Some("first"));
        assert_eq!(b.transcript.as_deref(), Some("second"));
    }

    /// The other half of design §3.3, which the between-jobs swap test above
    /// cannot reach: a job already INSIDE `transcribe` must be stamped by the
    /// engine that ran it, even if the handle is swapped while it is in
    /// flight. Without this, an implementation that resolved twice — once for
    /// `transcribe`, once fresh at the `variant()` write site — passes the
    /// test above and still mis-stamps in production, where segments arrive
    /// every ~30s and a large-model whisper call can span a Settings change.
    #[tokio::test]
    async fn transcribe_loop_swap_while_in_flight_stamps_the_running_engine() {
        let (storage, row_id, opus_path, _dir) = persist_segment_with_opus().await;
        let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();

        let handle = handle_with(FakeTranscriber {
            text: "first".into(),
            variant: "base".into(),
            gate: Some(TranscribeGate {
                entered: std::sync::Mutex::new(Some(entered_tx)),
                release: std::sync::Mutex::new(Some(release_rx)),
            }),
        });
        let (tx, rx) = mpsc::channel(4);
        let loop_handle = tokio::spawn(transcribe_loop(
            Arc::clone(&handle),
            storage.clone(),
            rx,
            no_backfill(),
            no_speed(),
            never_stop(),
        ));
        tokio::task::yield_now().await;

        tx.send(crate::pipeline::sinks::TranscriptionJob {
            row_id,
            audio_path: opus_path,
        })
        .await
        .unwrap();

        // Block until the job is parked inside `transcribe`, then swap.
        // Bounded on purpose: the oneshot sender lives in the gate, inside the
        // engine Arc this test still holds, so nothing drops it if `transcribe`
        // is never reached (a decode failure returns before it). A bare await
        // would wedge the suite instead of reporting.
        tokio::time::timeout(std::time::Duration::from_secs(10), entered_rx)
            .await
            .expect("timed out waiting for the job to enter transcribe")
            .expect("job never entered transcribe");
        handle.set(Arc::new(engine_variant("second", "small")));
        // Self-contained: without this, a no-op `set` would leave the row
        // reading "base" and the test would pass having proven nothing.
        assert_eq!(handle.get().unwrap().variant(), "small");
        release_tx.send(()).expect("release channel closed");

        drop(tx);
        loop_handle.await.unwrap();

        let seg = storage.get_audio_segment(row_id).await.unwrap();
        assert_eq!(
            seg.whisper_model.as_deref(),
            Some("base"),
            "in-flight job must keep the engine that ran it, not the swapped-in one"
        );
        assert_eq!(seg.transcript.as_deref(), Some("first"));
    }

    /// Benign race with the sink's `is_loaded` gate: a job can reach the loop
    /// with the handle empty. That is idle, not failing — skip it, do not
    /// error and do not write a row.
    #[tokio::test]
    async fn transcribe_loop_skips_job_when_handle_empty() {
        let (storage, row_id, opus_path, _dir) = persist_segment_with_opus().await;
        let handle = Arc::new(crate::provisioning::EngineHandle::new());
        let (tx, rx) = mpsc::channel(4);
        tx.send(crate::pipeline::sinks::TranscriptionJob {
            row_id,
            audio_path: opus_path,
        })
        .await
        .unwrap();
        drop(tx);
        transcribe_loop(
            handle,
            storage.clone(),
            rx,
            no_backfill(),
            no_speed(),
            never_stop(),
        )
        .await;
        let seg = storage.get_audio_segment(row_id).await.unwrap();
        assert!(seg.transcript.is_none(), "no engine → skipped, not errored");
    }

    #[tokio::test]
    async fn transcribe_loop_writes_transcript() {
        let (storage, row_id, opus_path, _dir) = persist_segment_with_opus().await;
        let engine = handle_with(base_engine("the quick brown fox"));
        let (tx, rx) = mpsc::channel(4);
        tx.send(crate::pipeline::sinks::TranscriptionJob {
            row_id,
            audio_path: opus_path,
        })
        .await
        .unwrap();
        drop(tx);
        transcribe_loop(
            engine,
            storage.clone(),
            rx,
            no_backfill(),
            no_speed(),
            never_stop(),
        )
        .await;

        let seg = storage.get_audio_segment(row_id).await.unwrap();
        assert_eq!(seg.transcript.as_deref(), Some("the quick brown fox"));
        assert_eq!(seg.whisper_model.as_deref(), Some("base"));
        assert_eq!(seg.language.as_deref(), Some("en"));
    }

    #[tokio::test]
    async fn transcribe_loop_records_attempt_when_no_speech() {
        let (storage, row_id, opus_path, _dir) = persist_segment_with_opus().await;
        let engine = handle_with(base_engine(""));
        let (tx, rx) = mpsc::channel(4);
        tx.send(crate::pipeline::sinks::TranscriptionJob {
            row_id,
            audio_path: opus_path,
        })
        .await
        .unwrap();
        drop(tx);
        transcribe_loop(
            engine,
            storage.clone(),
            rx,
            no_backfill(),
            no_speed(),
            never_stop(),
        )
        .await;

        let seg = storage.get_audio_segment(row_id).await.unwrap();
        assert!(
            seg.transcript.is_none(),
            "no speech means no transcript text — a blank row must never reach audio_fts"
        );
        assert_eq!(
            seg.whisper_model.as_deref(),
            Some("base"),
            "but the attempt IS recorded; without this backfill \
             re-queues silent segments forever (CHR-38)"
        );
        assert!(
            seg.language.is_none(),
            "whisper detects a language even on silence, from noise — the row \
             must not carry a fabricated one"
        );
    }

    #[tokio::test]
    async fn transcribe_loop_continues_on_missing_file() {
        let (storage, dir) = temp_storage().await;
        let missing = dir.path().join("missing.opus");
        let row_id = insert_pending_row(&storage, &missing).await;
        let engine = handle_with(base_engine("x"));
        let (tx, rx) = mpsc::channel(4);
        tx.send(crate::pipeline::sinks::TranscriptionJob {
            row_id,
            audio_path: missing,
        })
        .await
        .unwrap();
        drop(tx);
        transcribe_loop(
            engine,
            storage.clone(),
            rx,
            no_backfill(),
            no_speed(),
            never_stop(),
        )
        .await;

        let seg = storage.get_audio_segment(row_id).await.unwrap();
        assert!(seg.transcript.is_none());
        assert!(seg.whisper_model.is_none());
        assert_eq!(
            attempts(&storage, row_id).await,
            1,
            "a live job on a missing file fails decode and counts"
        );
    }

    #[tokio::test]
    async fn transcription_runs_at_utility() {
        struct SaysItsQos;
        impl chronicle_transcription::Transcriber for SaysItsQos {
            fn transcribe(
                &self,
                _: &[f32],
            ) -> Result<
                chronicle_transcription::Transcript,
                chronicle_transcription::TranscriptionError,
            > {
                Ok(chronicle_transcription::Transcript {
                    text: (crate::qos::current() as u32).to_string(),
                    language: None,
                })
            }
            fn variant(&self) -> &str {
                "base"
            }
        }

        let (storage, row_id, opus_path, _dir) = persist_segment_with_opus().await;
        process_job(
            Arc::new(SaysItsQos),
            &storage,
            &TranscribeLogs::default(),
            &no_speed(),
            row_id,
            opus_path,
            None,
        )
        .await;

        let seg = storage.get_audio_segment(row_id).await.unwrap();
        let utility = libc::qos_class_t::QOS_CLASS_UTILITY as u32;
        assert_eq!(seg.transcript, Some(utility.to_string()));
    }

    #[tokio::test]
    async fn a_whisper_failure_logs_its_lines_once_per_period() {
        let (storage, first, opus_path, _dir) = persist_segment_with_opus().await;
        let second = insert_pending_row(&storage, &opus_path).await;
        let engine = ScriptedTranscriber::new(Script::WhisperErrWithLines);
        let (tx, rx) = mpsc::channel(4);
        for row_id in [first, second] {
            tx.send(crate::pipeline::sinks::TranscriptionJob {
                row_id,
                audio_path: opus_path.clone(),
            })
            .await
            .unwrap();
        }
        drop(tx);
        let log = crate::test_log::start();
        transcribe_loop(
            handle_with_scripted(&engine),
            storage.clone(),
            rx,
            no_backfill(),
            no_speed(),
            never_stop(),
        )
        .await;
        let lines = log.take();
        let whisper: Vec<_> = lines
            .iter()
            .filter(|l| l.target == chronicle_transcription::WHISPER_TARGET)
            .map(|l| (l.level, l.text.as_str()))
            .collect();
        assert_eq!(
            whisper,
            [
                (log::Level::Warn, "whisper.cpp INFO: cause"),
                (log::Level::Error, "whisper.cpp ERROR: boom"),
                (log::Level::Debug, "whisper.cpp INFO: cause"),
                (log::Level::Debug, "whisper.cpp ERROR: boom"),
            ],
            "{lines:#?}"
        );
        crate::test_log::assert_no_path(&lines);
    }

    /// Make the row pending again, so a second job runs it.
    fn reset_transcription(storage: &Storage, row_id: i64) {
        rusqlite::Connection::open(storage.base_dir().join("chronicle.db"))
            .unwrap()
            .execute(
                "UPDATE audio_segments SET transcript = NULL, whisper_model = NULL,
                 language = NULL, transcribe_attempts = 0 WHERE id = ?1",
                [row_id],
            )
            .unwrap();
    }

    /// Delete the row, as retention does.
    fn delete_audio_row(storage: &Storage, row_id: i64) {
        rusqlite::Connection::open(storage.base_dir().join("chronicle.db"))
            .unwrap()
            .execute("DELETE FROM audio_segments WHERE id = ?1", [row_id])
            .unwrap();
    }

    #[tokio::test]
    async fn transcribe_loop_times_a_transcript_and_an_empty_one() {
        let (storage, row_id, opus_path, _dir) = persist_segment_with_opus().await;
        let samples = chronicle_transcription::decode_opus_16k_mono(&opus_path)
            .unwrap()
            .len() as u64;
        let speed = Arc::new(crate::pipeline::counters::TranscribeSpeed::default());
        for text in ["hello", ""] {
            let (tx, rx) = mpsc::channel(1);
            tx.send(crate::pipeline::sinks::TranscriptionJob {
                row_id,
                audio_path: opus_path.clone(),
            })
            .await
            .unwrap();
            drop(tx);
            bounded(transcribe_loop(
                handle_with(base_engine(text)),
                Arc::clone(&storage),
                rx,
                no_backfill(),
                Arc::clone(&speed),
                never_stop(),
            ))
            .await;
            reset_transcription(&storage, row_id);
        }
        let snap = speed.snapshot();
        assert_eq!(snap.segments_timed, 2);
        assert_eq!(snap.audio_ms_total, 2 * (samples / 16));
        assert!(snap.decode_whisper_ms_max <= snap.decode_whisper_ms_total);
    }

    #[tokio::test]
    async fn transcribe_loop_times_a_job_whose_write_fails() {
        let (storage, row_id, opus_path, _dir) = persist_segment_with_opus().await;
        let (entered_tx, entered) = tokio::sync::oneshot::channel();
        let (release, release_rx) = std::sync::mpsc::channel();
        let engine = FakeTranscriber {
            text: "hello".into(),
            variant: "base".into(),
            gate: Some(TranscribeGate {
                entered: std::sync::Mutex::new(Some(entered_tx)),
                release: std::sync::Mutex::new(Some(release_rx)),
            }),
        };
        let speed = Arc::new(crate::pipeline::counters::TranscribeSpeed::default());
        let (tx, rx) = mpsc::channel(1);
        let loop_handle = tokio::spawn(transcribe_loop(
            handle_with(engine),
            Arc::clone(&storage),
            rx,
            no_backfill(),
            Arc::clone(&speed),
            never_stop(),
        ));
        tx.send(crate::pipeline::sinks::TranscriptionJob {
            row_id,
            audio_path: opus_path,
        })
        .await
        .unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(10), entered)
            .await
            .expect("timed out waiting for the job to enter transcribe")
            .expect("job never entered transcribe");
        // Retention deletes the row while whisper runs, so the write fails.
        delete_audio_row(&storage, row_id);
        release.send(()).unwrap();
        drop(tx);
        tokio::time::timeout(std::time::Duration::from_secs(10), loop_handle)
            .await
            .expect("the loop ends once the live channel closes")
            .unwrap();
        assert!(
            storage
                .get_audio_segment_opt(row_id)
                .await
                .unwrap()
                .is_none(),
            "the row is gone, so the write had nothing to update"
        );
        assert_eq!(speed.snapshot().segments_timed, 1);
    }

    #[tokio::test]
    async fn transcribe_loop_times_a_backfill_job() {
        let (storage, row_id, opus_path, _dir) = persist_segment_with_opus().await;
        let speed = Arc::new(crate::pipeline::counters::TranscribeSpeed::default());
        let (live_tx, live_rx) = mpsc::channel(1);
        let (backfill_tx, backfill_rx) = mpsc::channel(1);
        let loop_handle = tokio::spawn(transcribe_loop(
            handle_with(base_engine("hello")),
            Arc::clone(&storage),
            live_rx,
            backfill_rx,
            Arc::clone(&speed),
            never_stop(),
        ));
        let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
        backfill_tx
            .send(crate::pipeline::sinks::BackfillJob {
                row_id,
                audio_path: opus_path,
                reply: reply_tx,
                cancel: chronicle_ipc::CancellationToken::new(),
                ready: always_ready(),
            })
            .await
            .unwrap();
        bounded(reply_rx).await.unwrap();
        drop(live_tx);
        bounded(loop_handle).await.unwrap();
        assert_eq!(speed.snapshot().segments_timed, 1);
    }

    #[tokio::test]
    async fn transcribe_loop_does_not_time_a_decode_error() {
        let (storage, dir) = temp_storage().await;
        let missing = dir.path().join("missing.opus");
        let row_id = insert_pending_row(&storage, &missing).await;
        let speed = Arc::new(crate::pipeline::counters::TranscribeSpeed::default());
        let (tx, rx) = mpsc::channel(1);
        tx.send(crate::pipeline::sinks::TranscriptionJob {
            row_id,
            audio_path: missing,
        })
        .await
        .unwrap();
        drop(tx);
        bounded(transcribe_loop(
            handle_with(base_engine("x")),
            Arc::clone(&storage),
            rx,
            no_backfill(),
            Arc::clone(&speed),
            never_stop(),
        ))
        .await;
        assert_eq!(
            attempts(&storage, row_id).await,
            1,
            "the job reached process_job"
        );
        assert_eq!(speed.snapshot().segments_timed, 0);
    }

    #[tokio::test]
    async fn transcribe_loop_does_not_time_an_engine_error() {
        let (storage, row_id, opus_path, _dir) = persist_segment_with_opus().await;
        let engine = ScriptedTranscriber::new(Script::WhisperErr);
        let speed = Arc::new(crate::pipeline::counters::TranscribeSpeed::default());
        let (tx, rx) = mpsc::channel(1);
        tx.send(crate::pipeline::sinks::TranscriptionJob {
            row_id,
            audio_path: opus_path,
        })
        .await
        .unwrap();
        drop(tx);
        bounded(transcribe_loop(
            handle_with_scripted(&engine),
            Arc::clone(&storage),
            rx,
            no_backfill(),
            Arc::clone(&speed),
            never_stop(),
        ))
        .await;
        assert_eq!(engine.calls(), 1);
        assert_eq!(speed.snapshot().segments_timed, 0);
    }

    #[tokio::test]
    async fn transcribe_loop_records_attempt_on_engine_error() {
        let (storage, row_id, opus_path, _dir) = persist_segment_with_opus().await;
        let engine = ScriptedTranscriber::new(Script::WhisperErr);
        let (tx, rx) = mpsc::channel(4);
        tx.send(crate::pipeline::sinks::TranscriptionJob {
            row_id,
            audio_path: opus_path,
        })
        .await
        .unwrap();
        drop(tx);
        transcribe_loop(
            handle_with_scripted(&engine),
            storage.clone(),
            rx,
            no_backfill(),
            no_speed(),
            never_stop(),
        )
        .await;

        let seg = storage.get_audio_segment(row_id).await.unwrap();
        assert!(seg.whisper_model.is_none(), "a failure is not a stamp");
        assert_eq!(attempts(&storage, row_id).await, 1);
        assert_eq!(
            engine.signals(),
            vec![true],
            "the engine saw the fixture's tone"
        );
    }

    #[tokio::test]
    async fn transcribe_loop_records_attempt_on_panic() {
        let (storage, row_id, opus_path, _dir) = persist_segment_with_opus().await;
        let engine = ScriptedTranscriber::new(Script::Panic);
        let (tx, rx) = mpsc::channel(4);
        tx.send(crate::pipeline::sinks::TranscriptionJob {
            row_id,
            audio_path: opus_path,
        })
        .await
        .unwrap();
        drop(tx);
        transcribe_loop(
            handle_with_scripted(&engine),
            storage.clone(),
            rx,
            no_backfill(),
            no_speed(),
            never_stop(),
        )
        .await;

        let seg = storage.get_audio_segment(row_id).await.unwrap();
        assert!(seg.whisper_model.is_none());
        assert_eq!(attempts(&storage, row_id).await, 1);
        assert_eq!(
            engine.calls(),
            1,
            "the panic came from the engine, not decode"
        );
    }

    #[tokio::test]
    async fn transcribe_loop_records_attempt_before_the_engine_runs() {
        let (storage, row_id, opus_path, _dir) = persist_segment_with_opus().await;
        let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let engine = Arc::new(ScriptedTranscriber {
            script: Script::Text("words"),
            calls: std::sync::atomic::AtomicUsize::new(0),
            signals: std::sync::Mutex::new(Vec::new()),
            gate: Some(TranscribeGate {
                entered: std::sync::Mutex::new(Some(entered_tx)),
                release: std::sync::Mutex::new(Some(release_rx)),
            }),
        });
        let (tx, rx) = mpsc::channel(4);
        tx.send(crate::pipeline::sinks::TranscriptionJob {
            row_id,
            audio_path: opus_path,
        })
        .await
        .unwrap();
        drop(tx);
        let loop_handle = tokio::spawn(transcribe_loop(
            handle_with_scripted(&engine),
            storage.clone(),
            rx,
            no_backfill(),
            no_speed(),
            never_stop(),
        ));

        // A call that kills the process never returns, so the attempt must
        // already be on the row while the engine runs.
        tokio::time::timeout(std::time::Duration::from_secs(10), entered_rx)
            .await
            .expect("timed out waiting for the job to enter transcribe")
            .expect("job never entered transcribe");
        assert_eq!(attempts(&storage, row_id).await, 1);
        release_tx.send(()).unwrap();
        loop_handle.await.unwrap();

        let seg = storage.get_audio_segment(row_id).await.unwrap();
        assert_eq!(seg.transcript.as_deref(), Some("words"));
    }

    #[tokio::test]
    async fn transcribe_loop_skips_live_job_for_capped_row() {
        use chronicle_storage::MAX_TRANSCRIBE_ATTEMPTS;
        let (storage, row_id, opus_path, _dir) = persist_segment_with_opus().await;
        for _ in 0..MAX_TRANSCRIBE_ATTEMPTS {
            storage
                .record_transcription_attempt(row_id, &opus_path)
                .await
                .unwrap();
        }
        let engine = ScriptedTranscriber::new(Script::Text("late"));
        let (tx, rx) = mpsc::channel(4);
        tx.send(crate::pipeline::sinks::TranscriptionJob {
            row_id,
            audio_path: opus_path,
        })
        .await
        .unwrap();
        drop(tx);
        transcribe_loop(
            handle_with_scripted(&engine),
            storage.clone(),
            rx,
            no_backfill(),
            no_speed(),
            never_stop(),
        )
        .await;

        assert_eq!(engine.calls(), 0, "a capped row never reaches the engine");
        assert_eq!(attempts(&storage, row_id).await, MAX_TRANSCRIBE_ATTEMPTS);
    }

    #[tokio::test]
    async fn transcribe_loop_stops_after_skipped_job() {
        let (storage, stamped, opus_path, _dir) = persist_segment_with_opus().await;
        storage
            .update_transcript_full(stamped, &opus_path, None, "base".into(), None)
            .await
            .unwrap();
        let queued = insert_pending_row(&storage, &opus_path).await;
        let engine = ScriptedTranscriber::new(Script::Text("x"));
        let (tx, rx) = mpsc::channel(4);
        for id in [stamped, queued] {
            tx.send(crate::pipeline::sinks::TranscriptionJob {
                row_id: id,
                audio_path: opus_path.clone(),
            })
            .await
            .unwrap();
        }
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(true));
        // Sender stays alive, so the flag is the only way out. A `continue` on
        // the skip path would bypass the bottom check and run the queued job.
        tokio::time::timeout(
            std::time::Duration::from_secs(10),
            transcribe_loop(
                handle_with_scripted(&engine),
                storage.clone(),
                rx,
                no_backfill(),
                no_speed(),
                stop,
            ),
        )
        .await
        .expect("a skipped job must not bypass stop_after_current");

        assert_eq!(
            engine.calls(),
            0,
            "the skipped job ran nothing and the loop stopped"
        );
        assert_eq!(
            attempts(&storage, queued).await,
            0,
            "the queued row is still pending"
        );
        drop(tx);
    }

    #[tokio::test]
    async fn backfill_job_reports_each_outcome() {
        use crate::pipeline::sinks::BackfillOutcome;
        let (storage, row_id, opus_path, dir) = persist_segment_with_opus().await;

        let outcome = run_one_backfill(
            handle_with(base_engine("words")),
            storage.clone(),
            row_id,
            opus_path.clone(),
        )
        .await;
        assert_eq!(outcome, BackfillOutcome::Transcribed);

        let silent = insert_pending_row(&storage, &opus_path).await;
        let outcome = run_one_backfill(
            handle_with(base_engine("")),
            storage.clone(),
            silent,
            opus_path.clone(),
        )
        .await;
        assert_eq!(outcome, BackfillOutcome::NoSpeech);

        let corrupt_path = dir.path().join("corrupt.opus");
        std::fs::write(&corrupt_path, b"not an ogg stream").unwrap();
        let corrupt = insert_pending_row(&storage, &corrupt_path).await;
        let outcome = run_one_backfill(
            handle_with(base_engine("x")),
            storage.clone(),
            corrupt,
            corrupt_path,
        )
        .await;
        assert_eq!(outcome, BackfillOutcome::DecodeFailed);
        assert_eq!(attempts(&storage, corrupt).await, 1);

        let missing_path = dir.path().join("missing.opus");
        let missing = insert_pending_row(&storage, &missing_path).await;
        let outcome = run_one_backfill(
            handle_with(base_engine("x")),
            storage.clone(),
            missing,
            missing_path,
        )
        .await;
        assert_eq!(
            outcome,
            BackfillOutcome::DecodeFailed,
            "a missing file counts (BR-6)"
        );
        assert_eq!(attempts(&storage, missing).await, 1);

        for script in [Script::WhisperErr, Script::Panic] {
            let row = insert_pending_row(&storage, &opus_path).await;
            let engine = ScriptedTranscriber::new(script);
            let outcome = run_one_backfill(
                handle_with_scripted(&engine),
                storage.clone(),
                row,
                opus_path.clone(),
            )
            .await;
            assert_eq!(outcome, BackfillOutcome::EngineFailed);
            assert_eq!(attempts(&storage, row).await, 1);
        }
    }

    #[tokio::test]
    async fn backfill_job_skips_without_an_attempt() {
        use crate::pipeline::sinks::BackfillOutcome;
        let (storage, row_id, opus_path, _dir) = persist_segment_with_opus().await;

        let empty = Arc::new(crate::provisioning::EngineHandle::new());
        let outcome = run_one_backfill(empty, storage.clone(), row_id, opus_path.clone()).await;
        assert_eq!(outcome, BackfillOutcome::Skipped, "no engine");
        assert_eq!(attempts(&storage, row_id).await, 0);

        storage
            .update_transcript_full(row_id, &opus_path, None, "base".into(), None)
            .await
            .unwrap();
        let engine = ScriptedTranscriber::new(Script::Text("again"));
        let outcome = run_one_backfill(
            handle_with_scripted(&engine),
            storage.clone(),
            row_id,
            opus_path,
        )
        .await;
        assert_eq!(outcome, BackfillOutcome::Skipped, "already stamped");
        assert_eq!(
            engine.calls(),
            0,
            "never reached process_job, the only place an attempt is recorded, \
             so attempts are unchanged"
        );
    }

    #[tokio::test]
    async fn run_backfill_starts_nothing_once_cancel_has_fired() {
        use crate::pipeline::sinks::BackfillOutcome;
        // The worker checks the token before calling `run_backfill`, but
        // cancel can fire during its pending check. This calls it directly
        // with a fired token to pin the second check.
        let (storage, row_id, opus_path, _dir) = persist_segment_with_opus().await;
        let engine = ScriptedTranscriber::new(Script::Text("x"));
        let handle = handle_with_scripted(&engine);
        let fired = chronicle_ipc::CancellationToken::new();
        fired.cancel();

        let outcome = run_backfill(
            &handle,
            &storage,
            &TranscribeLogs::default(),
            &no_speed(),
            StartChecks {
                cancel: &fired,
                ready: &|| true,
            },
            row_id,
            opus_path,
        )
        .await;

        assert_eq!(outcome, BackfillOutcome::Skipped);
        assert_eq!(engine.calls(), 0);
        assert_eq!(attempts(&storage, row_id).await, 0);
    }

    /// A second connection to the test database at `dir`.
    fn raw_connection(dir: &tempfile::TempDir) -> rusqlite::Connection {
        rusqlite::Connection::open(dir.path().join("chronicle.db")).unwrap()
    }

    #[tokio::test]
    async fn backfill_job_reports_a_failed_write_on_the_last_attempt() {
        use crate::pipeline::sinks::BackfillOutcome;
        use chronicle_storage::MAX_TRANSCRIBE_ATTEMPTS;
        let (storage, row_id, opus_path, dir) = persist_segment_with_opus().await;
        for _ in 1..MAX_TRANSCRIBE_ATTEMPTS {
            storage
                .record_transcription_attempt(row_id, &opus_path)
                .await
                .unwrap();
        }
        raw_connection(&dir)
            .execute_batch(
                "CREATE TRIGGER fail_result BEFORE UPDATE OF transcript ON audio_segments
                 BEGIN SELECT RAISE(ABORT, 'forced write failure'); END;",
            )
            .unwrap();
        let engine = ScriptedTranscriber::new(Script::Text("words"));

        let outcome = run_one_backfill(
            handle_with_scripted(&engine),
            storage.clone(),
            row_id,
            opus_path,
        )
        .await;

        assert_eq!(
            outcome,
            BackfillOutcome::EngineFailed,
            "a failed write on a row that is still there is not a skip"
        );
        assert_eq!(engine.calls(), 1);
        assert_eq!(attempts(&storage, row_id).await, MAX_TRANSCRIBE_ATTEMPTS);
    }

    #[tokio::test]
    async fn run_backfill_starts_nothing_if_cancel_fires_during_the_attempt_write() {
        use crate::pipeline::sinks::BackfillOutcome;
        let (storage, row_id, opus_path, dir) = persist_segment_with_opus().await;
        let engine = ScriptedTranscriber::new(Script::Text("x"));
        let handle = handle_with_scripted(&engine);
        let cancel = chronicle_ipc::CancellationToken::new();
        // Hold the write lock so the attempt write waits on `busy_timeout`.
        let blocker = raw_connection(&dir);
        blocker.execute_batch("BEGIN IMMEDIATE").unwrap();
        let task = tokio::spawn({
            let storage = Arc::clone(&storage);
            let cancel = cancel.clone();
            async move {
                run_backfill(
                    &handle,
                    &storage,
                    &TranscribeLogs::default(),
                    &no_speed(),
                    StartChecks {
                        cancel: &cancel,
                        ready: &|| true,
                    },
                    row_id,
                    opus_path,
                )
                .await
            }
        });
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        cancel.cancel();
        blocker.execute_batch("COMMIT").unwrap();

        let outcome = tokio::time::timeout(std::time::Duration::from_secs(10), task)
            .await
            .expect("run_backfill hung")
            .unwrap();
        assert_eq!(outcome, BackfillOutcome::Skipped);
        assert_eq!(engine.calls(), 0, "nothing starts after cancel");
        assert_eq!(
            attempts(&storage, row_id).await,
            1,
            "the job got past the pre-check and kept its attempt"
        );
    }

    #[tokio::test]
    async fn transcribe_loop_runs_waiting_live_job_before_backfill() {
        use crate::pipeline::sinks::{BackfillJob, BackfillOutcome, TranscriptionJob};
        // Tone for the live jobs, silence for the backfill job, so the
        // engine's recorded signals give the order they actually ran in. Ten
        // live jobs, because an unbiased select would still run the backfill
        // job last with probability 2^-10.
        const LIVE_JOBS: usize = 10;
        let (storage, first_live, tone_path, dir) = persist_segment_with_opus().await;
        let silent_path = dir.path().join("silent.opus");
        write_opus(&silent_path, 0.0);
        let backfill_row = insert_pending_row(&storage, &silent_path).await;
        let mut live_rows = vec![first_live];
        for _ in 1..LIVE_JOBS {
            live_rows.push(insert_pending_row(&storage, &tone_path).await);
        }
        let engine = ScriptedTranscriber::new(Script::Text("x"));
        let (live_tx, live_rx) = mpsc::channel(LIVE_JOBS);
        let (backfill_tx, backfill_rx) = mpsc::channel(1);
        let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
        backfill_tx
            .send(BackfillJob {
                row_id: backfill_row,
                audio_path: silent_path,
                reply: reply_tx,
                cancel: chronicle_ipc::CancellationToken::new(),
                ready: always_ready(),
            })
            .await
            .unwrap();
        for row_id in live_rows {
            live_tx
                .send(TranscriptionJob {
                    row_id,
                    audio_path: tone_path.clone(),
                })
                .await
                .unwrap();
        }
        let loop_handle = tokio::spawn(transcribe_loop(
            handle_with_scripted(&engine),
            storage.clone(),
            live_rx,
            backfill_rx,
            no_speed(),
            never_stop(),
        ));

        assert_eq!(reply_rx.await.unwrap(), BackfillOutcome::Transcribed);
        drop(live_tx);
        loop_handle.await.unwrap();
        let mut expected = vec![true; LIVE_JOBS];
        expected.push(false);
        assert_eq!(
            engine.signals(),
            expected,
            "every live job, queued after the backfill job, must run first"
        );
    }

    #[tokio::test]
    async fn transcribe_loop_discards_backfill_job_after_cancel() {
        use crate::pipeline::sinks::{BackfillJob, BackfillOutcome};
        // The reply is still open, as when cancel fires before the backfill
        // task is scheduled to drop its receiver.
        let (storage, cancelled_row, opus_path, _dir) = persist_segment_with_opus().await;
        let next_row = insert_pending_row(&storage, &opus_path).await;
        let engine = ScriptedTranscriber::new(Script::Text("x"));
        let (live_tx, live_rx) = mpsc::channel::<crate::pipeline::sinks::TranscriptionJob>(1);
        let (backfill_tx, backfill_rx) = mpsc::channel(2);
        let fired = chronicle_ipc::CancellationToken::new();
        fired.cancel();
        let (cancelled_tx, cancelled_rx) = tokio::sync::oneshot::channel();
        backfill_tx
            .send(BackfillJob {
                row_id: cancelled_row,
                audio_path: opus_path.clone(),
                reply: cancelled_tx,
                cancel: fired,
                ready: always_ready(),
            })
            .await
            .unwrap();
        let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
        backfill_tx
            .send(BackfillJob {
                row_id: next_row,
                audio_path: opus_path,
                reply: reply_tx,
                cancel: chronicle_ipc::CancellationToken::new(),
                ready: always_ready(),
            })
            .await
            .unwrap();
        let loop_handle = tokio::spawn(transcribe_loop(
            handle_with_scripted(&engine),
            storage.clone(),
            live_rx,
            backfill_rx,
            no_speed(),
            never_stop(),
        ));

        assert_eq!(reply_rx.await.unwrap(), BackfillOutcome::Transcribed);
        assert!(
            cancelled_rx.await.is_err(),
            "the cancelled job gets no reply"
        );
        assert_eq!(engine.calls(), 1, "only the second job ran");
        assert_eq!(attempts(&storage, cancelled_row).await, 0);
        drop(live_tx);
        loop_handle.await.unwrap();
    }

    #[tokio::test]
    async fn transcribe_loop_exits_on_live_close_with_backfill_waiting() {
        let (storage, row_id, opus_path, _dir) = persist_segment_with_opus().await;
        let engine = ScriptedTranscriber::new(Script::Text("x"));
        let (live_tx, live_rx) = mpsc::channel::<crate::pipeline::sinks::TranscriptionJob>(1);
        let (backfill_tx, backfill_rx) = mpsc::channel(1);
        let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
        backfill_tx
            .send(crate::pipeline::sinks::BackfillJob {
                row_id,
                audio_path: opus_path,
                reply: reply_tx,
                cancel: chronicle_ipc::CancellationToken::new(),
                ready: always_ready(),
            })
            .await
            .unwrap();
        drop(live_tx);

        transcribe_loop(
            handle_with_scripted(&engine),
            storage.clone(),
            live_rx,
            backfill_rx,
            no_speed(),
            never_stop(),
        )
        .await;

        assert!(
            reply_rx.await.is_err(),
            "the waiting job's reply is dropped"
        );
        assert_eq!(engine.calls(), 0);
        assert_eq!(attempts(&storage, row_id).await, 0);
    }

    #[tokio::test]
    async fn transcribe_loop_stops_after_backfill_job() {
        use crate::pipeline::sinks::{BackfillJob, BackfillOutcome, TranscriptionJob};
        let (storage, backfill_row, opus_path, _dir) = persist_segment_with_opus().await;
        let live_row = insert_pending_row(&storage, &opus_path).await;
        let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let engine = Arc::new(ScriptedTranscriber {
            script: Script::Text("x"),
            calls: std::sync::atomic::AtomicUsize::new(0),
            signals: std::sync::Mutex::new(Vec::new()),
            gate: Some(TranscribeGate {
                entered: std::sync::Mutex::new(Some(entered_tx)),
                release: std::sync::Mutex::new(Some(release_rx)),
            }),
        });
        let (live_tx, live_rx) = mpsc::channel(1);
        let (backfill_tx, backfill_rx) = mpsc::channel(1);
        let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
        backfill_tx
            .send(BackfillJob {
                row_id: backfill_row,
                audio_path: opus_path.clone(),
                reply: reply_tx,
                cancel: chronicle_ipc::CancellationToken::new(),
                ready: always_ready(),
            })
            .await
            .unwrap();
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let loop_handle = tokio::spawn(transcribe_loop(
            handle_with_scripted(&engine),
            storage.clone(),
            live_rx,
            backfill_rx,
            no_speed(),
            Arc::clone(&stop),
        ));

        // The grace expires while the backfill job is inside whisper, with a
        // live job waiting. The sender stays alive, so the flag is the only
        // way out, and a `continue` on the backfill arm would run the live job.
        tokio::time::timeout(std::time::Duration::from_secs(10), entered_rx)
            .await
            .expect("timed out waiting for the backfill job to enter transcribe")
            .expect("backfill job never entered transcribe");
        live_tx
            .send(TranscriptionJob {
                row_id: live_row,
                audio_path: opus_path,
            })
            .await
            .unwrap();
        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        release_tx.send(()).unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(10), loop_handle)
            .await
            .expect("the loop hung after the backfill job")
            .unwrap();

        assert_eq!(reply_rx.await.unwrap(), BackfillOutcome::Transcribed);
        assert_eq!(
            engine.calls(),
            1,
            "a backfill job must not bypass stop_after_current: the waiting live job ran"
        );
        assert_eq!(attempts(&storage, live_row).await, 0);
        drop(live_tx);
    }

    #[tokio::test]
    async fn transcribe_loop_stops_after_discarding_backfill_job() {
        let (storage, row_id, opus_path, _dir) = persist_segment_with_opus().await;
        let engine = ScriptedTranscriber::new(Script::Text("x"));
        let (live_tx, live_rx) = mpsc::channel::<crate::pipeline::sinks::TranscriptionJob>(1);
        let (backfill_tx, backfill_rx) = mpsc::channel(1);
        let fired = chronicle_ipc::CancellationToken::new();
        fired.cancel();
        let (reply_tx, _reply_rx) = tokio::sync::oneshot::channel();
        backfill_tx
            .send(crate::pipeline::sinks::BackfillJob {
                row_id,
                audio_path: opus_path,
                reply: reply_tx,
                cancel: fired,
                ready: always_ready(),
            })
            .await
            .unwrap();
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(true));
        // Both senders stay alive, so only the bottom check can end the loop
        // after the discard.
        tokio::time::timeout(
            std::time::Duration::from_secs(10),
            transcribe_loop(
                handle_with_scripted(&engine),
                storage.clone(),
                live_rx,
                backfill_rx,
                no_speed(),
                stop,
            ),
        )
        .await
        .expect("a discarded backfill job must not bypass stop_after_current");

        assert_eq!(engine.calls(), 0);
        drop((live_tx, backfill_tx));
    }

    #[tokio::test]
    async fn transcribe_loop_discards_backfill_job_whose_requester_left() {
        use crate::pipeline::sinks::{BackfillJob, BackfillOutcome};
        let (storage, abandoned_row, opus_path, _dir) = persist_segment_with_opus().await;
        let next_row = insert_pending_row(&storage, &opus_path).await;
        let engine = ScriptedTranscriber::new(Script::Text("x"));
        let (live_tx, live_rx) = mpsc::channel::<crate::pipeline::sinks::TranscriptionJob>(1);
        let (backfill_tx, backfill_rx) = mpsc::channel(2);
        let (gone_tx, gone_rx) = tokio::sync::oneshot::channel();
        drop(gone_rx);
        backfill_tx
            .send(BackfillJob {
                row_id: abandoned_row,
                audio_path: opus_path.clone(),
                reply: gone_tx,
                cancel: chronicle_ipc::CancellationToken::new(),
                ready: always_ready(),
            })
            .await
            .unwrap();
        let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
        backfill_tx
            .send(BackfillJob {
                row_id: next_row,
                audio_path: opus_path,
                reply: reply_tx,
                cancel: chronicle_ipc::CancellationToken::new(),
                ready: always_ready(),
            })
            .await
            .unwrap();
        let loop_handle = tokio::spawn(transcribe_loop(
            handle_with_scripted(&engine),
            storage.clone(),
            live_rx,
            backfill_rx,
            no_speed(),
            never_stop(),
        ));

        // FIFO: the second reply proves the first job was pulled and discarded.
        assert_eq!(reply_rx.await.unwrap(), BackfillOutcome::Transcribed);
        assert_eq!(engine.calls(), 1, "only the second job ran");
        assert_eq!(attempts(&storage, abandoned_row).await, 0);
        drop(live_tx);
        loop_handle.await.unwrap();
    }

    #[tokio::test]
    async fn same_row_runs_whisper_once_in_either_order() {
        use crate::pipeline::sinks::{BackfillJob, BackfillOutcome, TranscriptionJob};

        // Live, then backfill.
        let (storage, row_id, opus_path, _dir) = persist_segment_with_opus().await;
        let engine = ScriptedTranscriber::new(Script::Text("once"));
        let (live_tx, live_rx) = mpsc::channel(1);
        let (backfill_tx, backfill_rx) = mpsc::channel(1);
        live_tx
            .send(TranscriptionJob {
                row_id,
                audio_path: opus_path.clone(),
            })
            .await
            .unwrap();
        let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
        backfill_tx
            .send(BackfillJob {
                row_id,
                audio_path: opus_path.clone(),
                reply: reply_tx,
                cancel: chronicle_ipc::CancellationToken::new(),
                ready: always_ready(),
            })
            .await
            .unwrap();
        let loop_handle = tokio::spawn(transcribe_loop(
            handle_with_scripted(&engine),
            storage.clone(),
            live_rx,
            backfill_rx,
            no_speed(),
            never_stop(),
        ));
        assert_eq!(reply_rx.await.unwrap(), BackfillOutcome::Skipped);
        drop(live_tx);
        loop_handle.await.unwrap();
        assert_eq!(engine.calls(), 1);

        // Backfill, then live.
        let row_id = insert_pending_row(&storage, &opus_path).await;
        let engine = ScriptedTranscriber::new(Script::Text("once"));
        let (live_tx, live_rx) = mpsc::channel(1);
        let (backfill_tx, backfill_rx) = mpsc::channel(1);
        let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
        backfill_tx
            .send(BackfillJob {
                row_id,
                audio_path: opus_path.clone(),
                reply: reply_tx,
                cancel: chronicle_ipc::CancellationToken::new(),
                ready: always_ready(),
            })
            .await
            .unwrap();
        let loop_handle = tokio::spawn(transcribe_loop(
            handle_with_scripted(&engine),
            storage.clone(),
            live_rx,
            backfill_rx,
            no_speed(),
            never_stop(),
        ));
        assert_eq!(reply_rx.await.unwrap(), BackfillOutcome::Transcribed);
        live_tx
            .send(TranscriptionJob {
                row_id,
                audio_path: opus_path,
            })
            .await
            .unwrap();
        drop(live_tx);
        loop_handle.await.unwrap();
        assert_eq!(engine.calls(), 1);
    }

    #[tokio::test]
    async fn backfill_job_for_row_deleted_mid_transcription_is_skipped() {
        use crate::pipeline::sinks::{BackfillJob, BackfillOutcome};
        // `persist_segment_with_opus` dates the row 2023, so a 1-day
        // retention expires it. The second row is dated now, so it survives.
        let (storage, row_id, opus_path, dir) = persist_segment_with_opus().await;
        let next_path = dir.path().join("next.opus");
        write_opus(&next_path, 0.2);
        let now = chrono::Utc::now().timestamp_millis();
        let next_row = storage
            .insert_audio_segment(chronicle_storage::AudioSegmentMetadata {
                start_timestamp: now,
                end_timestamp: now + 30_000,
                source: "mic".into(),
                audio_path: next_path.to_string_lossy().into_owned(),
                transcript: None,
                whisper_model: None,
                language: None,
            })
            .await
            .unwrap();
        storage.set_config("retention_days", "1").await.unwrap();
        let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        // The gate is taken on first use, so only the first job parks.
        let engine = Arc::new(ScriptedTranscriber {
            script: Script::Text("words"),
            calls: std::sync::atomic::AtomicUsize::new(0),
            signals: std::sync::Mutex::new(Vec::new()),
            gate: Some(TranscribeGate {
                entered: std::sync::Mutex::new(Some(entered_tx)),
                release: std::sync::Mutex::new(Some(release_rx)),
            }),
        });
        let (live_tx, live_rx) = mpsc::channel::<crate::pipeline::sinks::TranscriptionJob>(1);
        let (backfill_tx, backfill_rx) = mpsc::channel(2);
        let (first_tx, first_rx) = tokio::sync::oneshot::channel();
        backfill_tx
            .send(BackfillJob {
                row_id,
                audio_path: opus_path,
                reply: first_tx,
                cancel: chronicle_ipc::CancellationToken::new(),
                ready: always_ready(),
            })
            .await
            .unwrap();
        let (next_tx, next_rx) = tokio::sync::oneshot::channel();
        backfill_tx
            .send(BackfillJob {
                row_id: next_row,
                audio_path: next_path,
                reply: next_tx,
                cancel: chronicle_ipc::CancellationToken::new(),
                ready: always_ready(),
            })
            .await
            .unwrap();
        let loop_handle = tokio::spawn(transcribe_loop(
            handle_with_scripted(&engine),
            storage.clone(),
            live_rx,
            backfill_rx,
            no_speed(),
            never_stop(),
        ));

        tokio::time::timeout(std::time::Duration::from_secs(10), entered_rx)
            .await
            .expect("timed out waiting for the job to enter transcribe")
            .expect("job never entered transcribe");
        let stats = storage
            .run_cleanup(chronicle_storage::test_support::trusted_reading(&storage).await)
            .await
            .unwrap();
        assert_eq!(
            stats.audio_segments_deleted, 1,
            "fixture must delete only the old row"
        );
        release_tx.send(()).unwrap();

        assert_eq!(first_rx.await.unwrap(), BackfillOutcome::Skipped);
        assert_eq!(
            next_rx.await.unwrap(),
            BackfillOutcome::Transcribed,
            "the same loop runs the next backfill job"
        );
        drop(live_tx);
        loop_handle.await.unwrap();
    }

    #[tokio::test]
    async fn backfill_job_never_writes_onto_a_reused_row_id() {
        use crate::pipeline::sinks::BackfillOutcome;
        // The fixture's row is the only one, dated 2023. Retention empties the
        // table, so SQLite gives the next insert the same id.
        let (storage, row_id, opus_path, dir) = persist_segment_with_opus().await;
        storage.set_config("retention_days", "1").await.unwrap();
        let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let engine = Arc::new(ScriptedTranscriber {
            script: Script::Text("old recording"),
            calls: std::sync::atomic::AtomicUsize::new(0),
            signals: std::sync::Mutex::new(Vec::new()),
            gate: Some(TranscribeGate {
                entered: std::sync::Mutex::new(Some(entered_tx)),
                release: std::sync::Mutex::new(Some(release_rx)),
            }),
        });
        let outcome = tokio::spawn(run_one_backfill(
            handle_with_scripted(&engine),
            storage.clone(),
            row_id,
            opus_path,
        ));

        tokio::time::timeout(std::time::Duration::from_secs(10), entered_rx)
            .await
            .expect("timed out waiting for the job to enter transcribe")
            .expect("job never entered transcribe");
        assert_eq!(
            storage
                .run_cleanup(chronicle_storage::test_support::trusted_reading(&storage).await)
                .await
                .unwrap()
                .audio_segments_deleted,
            1
        );
        let new_path = dir.path().join("new.opus");
        let reused = insert_pending_row(&storage, &new_path).await;
        assert_eq!(reused, row_id, "fixture must reuse the id");
        release_tx.send(()).unwrap();

        assert_eq!(outcome.await.unwrap(), BackfillOutcome::Skipped);
        let row = storage.get_audio_segment(reused).await.unwrap();
        assert!(
            row.transcript.is_none(),
            "the old transcript never lands here"
        );
        assert!(row.whisper_model.is_none());
        assert_eq!(attempts(&storage, reused).await, 0);
    }

    #[tokio::test(start_paused = true)]
    async fn backfill_transcribes_audio_captured_before_a_model_loads() {
        use chronicle_audio::{AudioSource, CompletedSegment};
        let (storage, dir) = temp_storage().await;
        let staging = dir.path().join("audio-staging");
        std::fs::create_dir_all(&staging).unwrap();
        let staged = staging.join("seg.opus");
        write_opus(&staged, 0.2);
        let handle = Arc::new(crate::provisioning::EngineHandle::new());
        let worker = start_worker(Arc::clone(&handle), Arc::clone(&storage));

        // The real sink over the empty handle: the segment is stored and
        // reported `Disabled`, never enqueued.
        let sink: Arc<dyn sinks::TranscriptionSink> = Arc::new(sinks::TokioTranscriptionSink {
            tx: worker.live_tx.clone(),
            engine: Arc::clone(&handle),
        });
        let (seg_tx, seg_rx) = mpsc::channel(1);
        seg_tx
            .send(CompletedSegment {
                source: AudioSource::Microphone,
                path: staged,
                start_timestamp: 1_700_000_000_000,
                end_timestamp: 1_700_000_030_000,
            })
            .await
            .unwrap();
        drop(seg_tx);
        audio_store_loop(
            Arc::clone(&storage),
            seg_rx,
            sink,
            crate::pipeline::counters::PipelineCounters::new(),
        )
        .await;
        let row_id = storage
            .pending_transcriptions(0, chronicle_storage::MAX_TRANSCRIBE_ATTEMPTS, 1)
            .await
            .unwrap()[0]
            .id;

        // Offset by one second so neither check shares an instant with a
        // poll, which would make the order of the two timers a tie.
        tokio::time::sleep(backfill::IDLE_POLL + std::time::Duration::from_secs(1)).await;
        assert!(
            storage
                .get_audio_segment(row_id)
                .await
                .unwrap()
                .whisper_model
                .is_none(),
            "nothing runs while no model is loaded"
        );

        handle.set(Arc::new(base_engine("after load")));
        tokio::time::sleep(backfill::IDLE_POLL).await;
        assert_eq!(
            storage
                .get_audio_segment(row_id)
                .await
                .unwrap()
                .transcript
                .as_deref(),
            Some("after load"),
            "transcribed within one more IDLE_POLL, without a restart"
        );
        worker.stop().await;
    }

    #[tokio::test(start_paused = true)]
    async fn backfill_recovers_rows_abandoned_at_shutdown() {
        let (storage, row_id, opus_path, dir) = persist_segment_with_opus().await;
        let abandoned = insert_pending_row(&storage, &opus_path).await;
        let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let handle = handle_with(FakeTranscriber {
            text: "before".into(),
            variant: "base".into(),
            gate: Some(TranscribeGate {
                entered: std::sync::Mutex::new(Some(entered_tx)),
                release: std::sync::Mutex::new(Some(release_rx)),
            }),
        });
        let (tx, rx) = mpsc::channel(4);
        for id in [row_id, abandoned] {
            tx.send(crate::pipeline::sinks::TranscriptionJob {
                row_id: id,
                audio_path: opus_path.clone(),
            })
            .await
            .unwrap();
        }
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let loop_handle = tokio::spawn(transcribe_loop(
            handle,
            Arc::clone(&storage),
            rx,
            no_backfill(),
            no_speed(),
            Arc::clone(&stop),
        ));
        // The grace expires while the first job is inside whisper, as in `run`.
        entered_rx
            .await
            .expect("first job never entered transcribe");
        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        release_tx.send(()).unwrap();
        loop_handle.await.unwrap();
        drop(tx);
        drop(storage);

        let storage = Arc::new(
            Storage::open(StorageConfig {
                base_dir: dir.path().to_path_buf(),
                pool_size: 2,
            })
            .await
            .unwrap(),
        );
        assert_eq!(
            attempts(&storage, abandoned).await,
            0,
            "abandoned, not failed"
        );
        let worker = start_worker(handle_with(base_engine("after")), Arc::clone(&storage));
        wait_until(|| {
            let storage = Arc::clone(&storage);
            async move {
                storage
                    .get_audio_segment(abandoned)
                    .await
                    .unwrap()
                    .transcript
                    .as_deref()
                    == Some("after")
            }
        })
        .await;
        worker.stop().await;
        assert_eq!(
            storage
                .get_audio_segment(row_id)
                .await
                .unwrap()
                .transcript
                .as_deref(),
            Some("before"),
            "the row written before shutdown is not redone"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn backfill_pass_ends_at_first_engine_failure() {
        let (storage, first, opus_path, _dir) = persist_segment_with_opus().await;
        let second = insert_pending_row(&storage, &opus_path).await;
        let engine = ScriptedTranscriber::new(Script::WhisperErr);
        let worker = start_worker(handle_with_scripted(&engine), Arc::clone(&storage));

        wait_until(|| {
            let engine = Arc::clone(&engine);
            async move { engine.calls() == 1 }
        })
        .await;
        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
        assert_eq!(
            engine.calls(),
            1,
            "the pass stopped after one engine failure"
        );
        assert_eq!(attempts(&storage, first).await, 1);
        assert_eq!(
            attempts(&storage, second).await,
            0,
            "an outage costs one attempt per pass"
        );
        worker.stop().await;
    }

    #[tokio::test(start_paused = true)]
    async fn backfill_pass_continues_past_decode_failures() {
        let (storage, fixture_row, opus_path, dir) = persist_segment_with_opus().await;
        // Stamp the fixture's row so it is not pending. Id order is pass
        // order, and the failing rows must come before the good one.
        storage
            .update_transcript_full(fixture_row, &opus_path, None, "base".into(), None)
            .await
            .unwrap();
        let corrupt_path = dir.path().join("corrupt.opus");
        std::fs::write(&corrupt_path, b"not an ogg stream").unwrap();
        let corrupt = insert_pending_row(&storage, &corrupt_path).await;
        let missing = insert_pending_row(&storage, &dir.path().join("missing.opus")).await;
        let good = insert_pending_row(&storage, &opus_path).await;
        let engine = ScriptedTranscriber::new(Script::Text("speech"));
        let start = tokio::time::Instant::now();
        let worker = start_worker(handle_with_scripted(&engine), Arc::clone(&storage));

        wait_until(|| {
            let storage = Arc::clone(&storage);
            async move {
                storage
                    .get_audio_segment(good)
                    .await
                    .unwrap()
                    .transcript
                    .is_some()
            }
        })
        .await;
        assert!(
            start.elapsed() < backfill::PASS_INTERVAL,
            "all three rows ran in the first pass"
        );
        assert_eq!(attempts(&storage, corrupt).await, 1);
        assert_eq!(attempts(&storage, missing).await, 1);
        assert_eq!(engine.calls(), 1, "only the good row reached the engine");
        worker.stop().await;
    }

    #[tokio::test(start_paused = true)]
    async fn backfill_pages_past_one_batch() {
        // `BATCH` corrupt rows, then one good row. The corrupt rows stay
        // pending, so without the cursor advance they would re-run until
        // capped and each would show more than one attempt.
        let (storage, fixture_row, opus_path, dir) = persist_segment_with_opus().await;
        storage
            .update_transcript_full(fixture_row, &opus_path, None, "base".into(), None)
            .await
            .unwrap();
        let corrupt_path = dir.path().join("corrupt.opus");
        std::fs::write(&corrupt_path, b"not an ogg stream").unwrap();
        let mut corrupt = Vec::new();
        for _ in 0..32 {
            corrupt.push(insert_pending_row(&storage, &corrupt_path).await);
        }
        let last = insert_pending_row(&storage, &opus_path).await;
        let engine = ScriptedTranscriber::new(Script::Text("paged"));
        let start = tokio::time::Instant::now();
        let worker = start_worker(handle_with_scripted(&engine), Arc::clone(&storage));

        wait_until(|| {
            let storage = Arc::clone(&storage);
            async move {
                storage
                    .get_audio_segment(last)
                    .await
                    .unwrap()
                    .transcript
                    .is_some()
            }
        })
        .await;
        assert!(
            start.elapsed() < backfill::PASS_INTERVAL,
            "all 33 rows ran in the first pass"
        );
        worker.stop().await;
        for row in corrupt {
            assert_eq!(attempts(&storage, row).await, 1, "row {row} ran once");
        }
        assert_eq!(engine.calls(), 1, "only the good row reached the engine");
    }

    #[tokio::test(start_paused = true)]
    async fn backfill_gives_up_at_the_attempt_cap() {
        use crate::pipeline::backfill::PASS_INTERVAL;
        use chronicle_storage::MAX_TRANSCRIBE_ATTEMPTS;
        let (storage, row_id, _opus_path, _dir) = persist_segment_with_opus().await;
        let engine = ScriptedTranscriber::new(Script::WhisperErr);
        let worker = start_worker(handle_with_scripted(&engine), Arc::clone(&storage));

        tokio::time::sleep(PASS_INTERVAL * (MAX_TRANSCRIBE_ATTEMPTS + 2)).await;
        assert_eq!(engine.calls(), MAX_TRANSCRIBE_ATTEMPTS as usize);
        assert_eq!(attempts(&storage, row_id).await, MAX_TRANSCRIBE_ATTEMPTS);
        worker.stop().await;
    }

    #[tokio::test(start_paused = true)]
    async fn backfill_brings_every_pending_row_to_a_final_state() {
        use crate::pipeline::backfill::PASS_INTERVAL;
        use chronicle_storage::MAX_TRANSCRIBE_ATTEMPTS;
        let (storage, speech, _opus_path, dir) = persist_segment_with_opus().await;
        let silent_path = dir.path().join("silent.opus");
        write_opus(&silent_path, 0.0);
        let silent = insert_pending_row(&storage, &silent_path).await;
        let corrupt_path = dir.path().join("corrupt.opus");
        std::fs::write(&corrupt_path, b"not an ogg stream").unwrap();
        let corrupt = insert_pending_row(&storage, &corrupt_path).await;
        let missing = insert_pending_row(&storage, &dir.path().join("missing.opus")).await;
        let engine = ScriptedTranscriber::new(Script::BySignal);
        let worker = start_worker(handle_with_scripted(&engine), Arc::clone(&storage));

        tokio::time::sleep(PASS_INTERVAL * (MAX_TRANSCRIBE_ATTEMPTS + 1)).await;
        worker.stop().await;

        let speech = storage.get_audio_segment(speech).await.unwrap();
        assert_eq!(speech.transcript.as_deref(), Some("speech"));
        let silent = storage.get_audio_segment(silent).await.unwrap();
        assert_eq!(silent.whisper_model.as_deref(), Some("base"));
        assert!(
            silent.transcript.is_none(),
            "silence is recorded as no speech"
        );
        assert_eq!(attempts(&storage, corrupt).await, MAX_TRANSCRIBE_ATTEMPTS);
        assert_eq!(attempts(&storage, missing).await, MAX_TRANSCRIBE_ATTEMPTS);
        assert!(
            storage
                .pending_transcriptions(0, MAX_TRANSCRIBE_ATTEMPTS, 10)
                .await
                .unwrap()
                .is_empty(),
            "nothing is left pending"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn backfill_loop_returns_promptly_on_cancel() {
        use crate::pipeline::sinks::BackfillJob;
        let in_time = std::time::Duration::from_secs(1);
        let (storage, row_id, opus_path, _dir) = persist_segment_with_opus().await;

        // Idle: no model loaded.
        let (tx, _rx) = mpsc::channel(1);
        let cancel = chronicle_ipc::CancellationToken::new();
        let task = tokio::spawn(backfill::backfill_loop(
            Arc::new(crate::provisioning::EngineHandle::new()),
            Arc::clone(&storage),
            tx,
            open_gate(),
            Arc::new(backfill::BackfillStatus::default()),
            cancel.clone(),
        ));
        tokio::time::sleep(in_time).await;
        cancel.cancel();
        tokio::time::timeout(in_time, task)
            .await
            .expect("idle")
            .unwrap();

        // Sending: the channel is already full.
        let (tx, _rx) = mpsc::channel(1);
        let (filler_reply, _filler_rx) = tokio::sync::oneshot::channel();
        tx.send(BackfillJob {
            row_id,
            audio_path: opus_path.clone(),
            reply: filler_reply,
            cancel: chronicle_ipc::CancellationToken::new(),
            ready: always_ready(),
        })
        .await
        .unwrap();
        let cancel = chronicle_ipc::CancellationToken::new();
        let task = tokio::spawn(backfill::backfill_loop(
            handle_with(base_engine("x")),
            Arc::clone(&storage),
            tx,
            open_gate(),
            Arc::new(backfill::BackfillStatus::default()),
            cancel.clone(),
        ));
        tokio::time::sleep(in_time).await;
        cancel.cancel();
        tokio::time::timeout(in_time, task)
            .await
            .expect("sending")
            .unwrap();

        // Awaiting a reply that never comes.
        let (tx, mut rx) = mpsc::channel(1);
        let cancel = chronicle_ipc::CancellationToken::new();
        let task = tokio::spawn(backfill::backfill_loop(
            handle_with(base_engine("x")),
            Arc::clone(&storage),
            tx,
            open_gate(),
            Arc::new(backfill::BackfillStatus::default()),
            cancel.clone(),
        ));
        let job = rx.recv().await.expect("a pending row is sent");
        cancel.cancel();
        tokio::time::timeout(in_time, task)
            .await
            .expect("awaiting reply")
            .unwrap();
        assert!(
            job.reply.is_closed(),
            "the worker will discard this job unrun"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn backfill_sends_no_row_on_battery_and_resumes_on_power() {
        let (storage, row_id, _opus_path, _dir) = persist_segment_with_opus().await;
        let power = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (tx, mut rx) = mpsc::channel(1);
        let cancel = chronicle_ipc::CancellationToken::new();
        let task = tokio::spawn(backfill::backfill_loop(
            handle_with(base_engine("x")),
            Arc::clone(&storage),
            tx,
            gate_with_power(&power, &idle_live_ocr()),
            Arc::new(backfill::BackfillStatus::default()),
            cancel.clone(),
        ));
        let waited = tokio::time::timeout(backfill::PASS_INTERVAL, rx.recv()).await;
        assert!(waited.is_err(), "no row is sent on battery");
        assert_eq!(
            attempts(&storage, row_id).await,
            0,
            "waiting adds no attempt"
        );

        power.store(true, std::sync::atomic::Ordering::Relaxed);
        let job = tokio::time::timeout(
            backfill::POWER_RECHECK + std::time::Duration::from_secs(1),
            rx.recv(),
        )
        .await
        .expect("the row is sent within one recheck of power returning")
        .unwrap();
        assert_eq!(job.row_id, row_id);
        cancel.cancel();
        tokio::time::timeout(std::time::Duration::from_secs(1), task)
            .await
            .expect("cancel ends the backfill loop")
            .unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn backfill_sends_no_row_while_live_ocr_is_busy() {
        let (storage, row_id, _opus_path, _dir) = persist_segment_with_opus().await;
        let power = Arc::new(std::sync::atomic::AtomicBool::new(true));
        // A new LiveOcr counts one job until `finish`.
        let live = Arc::new(crate::pipeline::sinks::LiveOcr::new());
        let (tx, mut rx) = mpsc::channel(1);
        let cancel = chronicle_ipc::CancellationToken::new();
        let task = tokio::spawn(backfill::backfill_loop(
            handle_with(base_engine("x")),
            Arc::clone(&storage),
            tx,
            gate_with_power(&power, &live),
            Arc::new(backfill::BackfillStatus::default()),
            cancel.clone(),
        ));
        let waited = tokio::time::timeout(backfill::PASS_INTERVAL, rx.recv()).await;
        assert!(waited.is_err(), "no row is sent while live OCR is busy");

        live.finish();
        let job = tokio::time::timeout(std::time::Duration::from_secs(1), rx.recv())
            .await
            .expect("the row is sent once live OCR goes idle")
            .unwrap();
        assert_eq!(job.row_id, row_id);
        cancel.cancel();
        tokio::time::timeout(std::time::Duration::from_secs(1), task)
            .await
            .expect("cancel ends the backfill loop")
            .unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn backfill_rechecks_power_after_live_ocr_goes_idle() {
        let (storage, row_id, _opus_path, _dir) = persist_segment_with_opus().await;
        let power = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let live = Arc::new(crate::pipeline::sinks::LiveOcr::new());
        let (tx, mut rx) = mpsc::channel(1);
        let cancel = chronicle_ipc::CancellationToken::new();
        let task = tokio::spawn(backfill::backfill_loop(
            handle_with(base_engine("x")),
            Arc::clone(&storage),
            tx,
            gate_with_power(&power, &live),
            Arc::new(backfill::BackfillStatus::default()),
            cancel.clone(),
        ));
        wait_for_ocr_waiter(&live).await;
        // The switch lands while the gate waits on live OCR.
        power.store(false, std::sync::atomic::Ordering::Relaxed);
        live.finish();
        let waited = tokio::time::timeout(backfill::PASS_INTERVAL, rx.recv()).await;
        assert!(waited.is_err(), "the final check stops the send on battery");

        power.store(true, std::sync::atomic::Ordering::Relaxed);
        let job = tokio::time::timeout(
            backfill::POWER_RECHECK + std::time::Duration::from_secs(1),
            rx.recv(),
        )
        .await
        .expect("the row is sent once power returns")
        .unwrap();
        assert_eq!(job.row_id, row_id);
        cancel.cancel();
        tokio::time::timeout(std::time::Duration::from_secs(1), task)
            .await
            .expect("cancel ends the backfill loop")
            .unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn backfill_stops_on_cancel_while_waiting_for_live_ocr() {
        let (storage, _row, _opus_path, _dir) = persist_segment_with_opus().await;
        let live = Arc::new(crate::pipeline::sinks::LiveOcr::new());
        let power = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let (tx, _rx) = mpsc::channel(1);
        let cancel = chronicle_ipc::CancellationToken::new();
        let task = tokio::spawn(backfill::backfill_loop(
            handle_with(base_engine("x")),
            Arc::clone(&storage),
            tx,
            gate_with_power(&power, &live),
            Arc::new(backfill::BackfillStatus::default()),
            cancel.clone(),
        ));
        wait_for_ocr_waiter(&live).await;
        cancel.cancel();
        tokio::time::timeout(std::time::Duration::from_secs(1), task)
            .await
            .expect("cancel ends the wait on live OCR")
            .unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn backfill_sends_no_second_row_after_a_switch_to_battery() {
        let (storage, first, _opus_path, dir) = persist_segment_with_opus().await;
        let second = insert_pending_row(&storage, &dir.path().join("second.opus")).await;
        let power = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let (tx, mut rx) = mpsc::channel(1);
        let cancel = chronicle_ipc::CancellationToken::new();
        let task = tokio::spawn(backfill::backfill_loop(
            handle_with(base_engine("x")),
            Arc::clone(&storage),
            tx,
            gate_with_power(&power, &idle_live_ocr()),
            Arc::new(backfill::BackfillStatus::default()),
            cancel.clone(),
        ));
        let job = tokio::time::timeout(std::time::Duration::from_secs(10), rx.recv())
            .await
            .expect("the first row is sent on power")
            .unwrap();
        assert_eq!(job.row_id, first);

        // The first row's reply comes back. The next one waits at the gate.
        power.store(false, std::sync::atomic::Ordering::Relaxed);
        job.reply
            .send(crate::pipeline::sinks::BackfillOutcome::Transcribed)
            .unwrap();
        let waited = tokio::time::timeout(backfill::PASS_INTERVAL, rx.recv()).await;
        assert!(waited.is_err(), "row {second} is not sent on battery");
        cancel.cancel();
        tokio::time::timeout(std::time::Duration::from_secs(1), task)
            .await
            .expect("cancel ends the backfill loop")
            .unwrap();
    }

    /// Poll `status` until it reads `want`, under paused time. Fails after
    /// 1,000 polls instead of hanging.
    async fn wait_for_phase(status: &backfill::BackfillStatus, want: chronicle_ipc::BackfillState) {
        for _ in 0..1_000 {
            if status.get() == want {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
        panic!("phase stayed {:?}, wanted {want:?}", status.get());
    }

    #[tokio::test(start_paused = true)]
    async fn backfill_status_follows_the_loop() {
        use chronicle_ipc::BackfillState;
        let (storage, _row, _opus_path, _dir) = persist_segment_with_opus().await;
        let power = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let live = Arc::new(crate::pipeline::sinks::LiveOcr::new());
        let status = Arc::new(backfill::BackfillStatus::default());
        let (tx, mut rx) = mpsc::channel(1);
        let cancel = chronicle_ipc::CancellationToken::new();
        let task = tokio::spawn(backfill::backfill_loop(
            handle_with(base_engine("x")),
            Arc::clone(&storage),
            tx,
            gate_with_power(&power, &live),
            Arc::clone(&status),
            cancel.clone(),
        ));
        wait_for_phase(&status, BackfillState::WaitingForPower).await;
        power.store(true, std::sync::atomic::Ordering::Relaxed);
        wait_for_phase(&status, BackfillState::WaitingForLiveOcr).await;
        live.finish();
        let job = tokio::time::timeout(std::time::Duration::from_secs(10), rx.recv())
            .await
            .expect("the row is sent once the gate opens")
            .unwrap();
        assert_eq!(status.get(), BackfillState::Working);

        // A switch to battery during the reply wait leaves the phase as it is.
        power.store(false, std::sync::atomic::Ordering::Relaxed);
        tokio::time::sleep(backfill::POWER_RECHECK * 2).await;
        assert_eq!(status.get(), BackfillState::Working);

        power.store(true, std::sync::atomic::Ordering::Relaxed);
        job.reply
            .send(crate::pipeline::sinks::BackfillOutcome::Transcribed)
            .unwrap();
        wait_for_phase(&status, BackfillState::Idle).await;
        // A switch during the wait between passes leaves `Idle` until the next
        // pass reaches the gate, up to PASS_INTERVAL later.
        power.store(false, std::sync::atomic::Ordering::Relaxed);
        tokio::time::sleep(backfill::POWER_RECHECK).await;
        assert_eq!(status.get(), BackfillState::Idle);
        // The row is still pending, since the reply was faked, so the next pass
        // reaches the gate.
        tokio::time::sleep(backfill::PASS_INTERVAL).await;
        wait_for_phase(&status, BackfillState::WaitingForPower).await;
        cancel.cancel();
        tokio::time::timeout(std::time::Duration::from_secs(1), task)
            .await
            .expect("cancel ends the backfill loop")
            .unwrap();
    }

    #[tokio::test]
    async fn transcribe_loop_starts_no_backfill_job_whose_rule_fails() {
        use crate::pipeline::sinks::BackfillOutcome;
        let (storage, row_id, opus_path, _dir) = persist_segment_with_opus().await;
        let engine = ScriptedTranscriber::new(Script::Text("x"));
        let speed = Arc::new(crate::pipeline::counters::TranscribeSpeed::default());
        let (live_tx, live_rx) = mpsc::channel(1);
        let (backfill_tx, backfill_rx) = mpsc::channel(1);
        let loop_handle = tokio::spawn(transcribe_loop(
            handle_with_scripted(&engine),
            Arc::clone(&storage),
            live_rx,
            backfill_rx,
            Arc::clone(&speed),
            never_stop(),
        ));
        let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
        backfill_tx
            .send(crate::pipeline::sinks::BackfillJob {
                row_id,
                audio_path: opus_path,
                reply: reply_tx,
                cancel: chronicle_ipc::CancellationToken::new(),
                ready: Arc::new(|| false),
            })
            .await
            .unwrap();
        assert_eq!(bounded(reply_rx).await.unwrap(), BackfillOutcome::NotNow);
        drop(live_tx);
        bounded(loop_handle).await.unwrap();
        assert_eq!(engine.calls(), 0, "nothing decoded");
        assert_eq!(attempts(&storage, row_id).await, 0, "no attempt counted");
        assert_eq!(speed.snapshot().segments_timed, 0);
    }

    #[tokio::test]
    async fn run_backfill_starts_nothing_when_its_rule_fails() {
        use crate::pipeline::sinks::BackfillOutcome;
        let (storage, row_id, opus_path, _dir) = persist_segment_with_opus().await;
        let engine = ScriptedTranscriber::new(Script::Text("x"));
        let outcome = run_backfill(
            &handle_with_scripted(&engine),
            &storage,
            &TranscribeLogs::default(),
            &no_speed(),
            StartChecks {
                cancel: &chronicle_ipc::CancellationToken::new(),
                ready: &|| false,
            },
            row_id,
            opus_path,
        )
        .await;
        assert_eq!(outcome, BackfillOutcome::NotNow);
        assert_eq!(engine.calls(), 0, "nothing decoded");
        assert_eq!(attempts(&storage, row_id).await, 0, "no attempt counted");
    }

    #[tokio::test(start_paused = true)]
    async fn a_queued_backfill_row_waits_while_live_ocr_is_busy() {
        use chronicle_ipc::BackfillState;
        // The backfill sends rows in id order, so its row comes first.
        let (storage, backfill_row, opus_path, dir) = persist_segment_with_opus().await;
        let live_path = dir.path().join("live.opus");
        std::fs::copy(&opus_path, &live_path).unwrap();
        // Pending too, so the pass also sends it once its live job has run. It
        // then comes back Skipped.
        let live_row = insert_pending_row(&storage, &live_path).await;

        let live = idle_live_ocr();
        let (ocr_tx, _ocr_rx) = mpsc::channel(1);
        let ocr_sink = crate::pipeline::sinks::TokioOcrSink::new(ocr_tx, Arc::clone(&live));
        let status = Arc::new(backfill::BackfillStatus::default());
        let (backfill_tx, backfill_rx) = mpsc::channel(1);
        let cancel = chronicle_ipc::CancellationToken::new();
        let backfill_task = tokio::spawn(backfill::backfill_loop(
            handle_with(base_engine("hello")),
            Arc::clone(&storage),
            backfill_tx,
            backfill::BackfillGate::new(|| true, Arc::clone(&live)),
            Arc::clone(&status),
            cancel.clone(),
        ));
        wait_for_phase(&status, BackfillState::Working).await;
        // A live OCR job arrives while the row waits for a worker.
        assert!(matches!(
            crate::pipeline::sinks::OcrSink::try_enqueue(
                &ocr_sink,
                crate::pipeline::sinks::OcrJob {
                    row_id: 1,
                    image_path: dir.path().join("frame.png"),
                },
            ),
            crate::pipeline::sinks::OcrEnqueueResult::Enqueued
        ));
        assert!(!live.is_idle());

        let (live_tx, live_rx) = mpsc::channel(1);
        live_tx
            .send(crate::pipeline::sinks::TranscriptionJob {
                row_id: live_row,
                audio_path: live_path,
            })
            .await
            .unwrap();
        let speed = Arc::new(crate::pipeline::counters::TranscribeSpeed::default());
        let worker = tokio::spawn(transcribe_loop(
            handle_with(base_engine("hello")),
            Arc::clone(&storage),
            live_rx,
            backfill_rx,
            Arc::clone(&speed),
            never_stop(),
        ));
        wait_for_phase(&status, BackfillState::WaitingForLiveOcr).await;
        assert_eq!(speed.snapshot().segments_timed, 1, "only the live job ran");
        assert_eq!(attempts(&storage, backfill_row).await, 0);

        live.finish();
        tokio::time::timeout(backfill::POWER_RECHECK * 2, async {
            while storage
                .get_audio_segment(backfill_row)
                .await
                .unwrap()
                .whisper_model
                .is_none()
            {
                tokio::time::sleep(std::time::Duration::from_secs(1)).await;
            }
        })
        .await
        .expect("the row runs once live OCR is idle");
        cancel.cancel();
        bounded(backfill_task).await.unwrap();
        drop(live_tx);
        bounded(worker).await.unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn a_queued_backfill_row_waits_at_the_gate_after_a_switch_to_battery() {
        use chronicle_ipc::BackfillState;
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
        // The backfill sends rows in id order, so its row comes first.
        let (storage, backfill_row, opus_path, dir) = persist_segment_with_opus().await;
        let live_path = dir.path().join("live.opus");
        std::fs::copy(&opus_path, &live_path).unwrap();
        // Pending too, so the pass also sends it once its live job has run. It
        // then comes back Skipped.
        let live_row = insert_pending_row(&storage, &live_path).await;

        let power = Arc::new(AtomicBool::new(true));
        let power_reads = Arc::new(AtomicUsize::new(0));
        let gate = {
            let power = Arc::clone(&power);
            let reads = Arc::clone(&power_reads);
            backfill::BackfillGate::new(
                move || {
                    reads.fetch_add(1, Ordering::Relaxed);
                    power.load(Ordering::Relaxed)
                },
                idle_live_ocr(),
            )
        };
        let status = Arc::new(backfill::BackfillStatus::default());
        let (backfill_tx, backfill_rx) = mpsc::channel(1);
        let cancel = chronicle_ipc::CancellationToken::new();
        let backfill_task = tokio::spawn(backfill::backfill_loop(
            handle_with(base_engine("hello")),
            Arc::clone(&storage),
            backfill_tx,
            gate,
            Arc::clone(&status),
            cancel.clone(),
        ));
        // The gate is open, so the first row is sent. No worker takes it yet,
        // which is how it waits behind live work.
        wait_for_phase(&status, BackfillState::Working).await;
        power.store(false, Ordering::Relaxed);

        // A live job sits ahead of it, so the worker runs that first.
        let (live_tx, live_rx) = mpsc::channel(1);
        live_tx
            .send(crate::pipeline::sinks::TranscriptionJob {
                row_id: live_row,
                audio_path: live_path,
            })
            .await
            .unwrap();
        let speed = Arc::new(crate::pipeline::counters::TranscribeSpeed::default());
        let worker = tokio::spawn(transcribe_loop(
            handle_with(base_engine("hello")),
            Arc::clone(&storage),
            live_rx,
            backfill_rx,
            Arc::clone(&speed),
            never_stop(),
        ));
        wait_for_phase(&status, BackfillState::WaitingForPower).await;
        let reads_before = power_reads.load(Ordering::Relaxed);
        tokio::time::sleep(backfill::POWER_RECHECK * 5).await;
        assert_eq!(status.get(), BackfillState::WaitingForPower);
        assert!(
            power_reads.load(Ordering::Relaxed) - reads_before <= 6,
            "one power read per recheck, no spin"
        );
        assert_eq!(speed.snapshot().segments_timed, 1, "only the live job ran");
        assert_eq!(attempts(&storage, backfill_row).await, 0);

        power.store(true, Ordering::Relaxed);
        tokio::time::timeout(backfill::POWER_RECHECK * 2, async {
            while storage
                .get_audio_segment(backfill_row)
                .await
                .unwrap()
                .whisper_model
                .is_none()
            {
                tokio::time::sleep(std::time::Duration::from_secs(1)).await;
            }
        })
        .await
        .expect("the row runs within a recheck of power returning");
        cancel.cancel();
        bounded(backfill_task).await.unwrap();
        drop(live_tx);
        bounded(worker).await.unwrap();
    }

    #[test]
    fn backfill_status_round_trips_every_phase() {
        use chronicle_ipc::BackfillState;
        let status = backfill::BackfillStatus::default();
        for phase in [
            BackfillState::Idle,
            BackfillState::Working,
            BackfillState::WaitingForPower,
            BackfillState::WaitingForLiveOcr,
            BackfillState::NoModel,
        ] {
            status.set(phase);
            assert_eq!(status.get(), phase);
        }
        status.set(BackfillState::Unknown);
        assert_eq!(status.get(), BackfillState::Idle);
    }

    #[tokio::test(start_paused = true)]
    async fn backfill_status_reads_idle_after_the_loop_stops() {
        let (storage, _row, _opus_path, _dir) = persist_segment_with_opus().await;
        let status = Arc::new(backfill::BackfillStatus::default());
        // No transcribe_loop takes the job, so the send fails and the pass stops.
        let (tx, rx) = mpsc::channel(1);
        drop(rx);
        let task = tokio::spawn(backfill::backfill_loop(
            handle_with(base_engine("x")),
            Arc::clone(&storage),
            tx,
            open_gate(),
            Arc::clone(&status),
            chronicle_ipc::CancellationToken::new(),
        ));
        tokio::time::timeout(std::time::Duration::from_secs(10), task)
            .await
            .expect("the loop ends when its send fails")
            .unwrap();
        assert_eq!(status.get(), chronicle_ipc::BackfillState::Idle);
    }

    #[tokio::test(start_paused = true)]
    async fn backfill_status_reads_no_model_before_power() {
        let (storage, _row, _opus_path, _dir) = persist_segment_with_opus().await;
        let power = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let status = Arc::new(backfill::BackfillStatus::default());
        let (tx, _rx) = mpsc::channel(1);
        let cancel = chronicle_ipc::CancellationToken::new();
        let task = tokio::spawn(backfill::backfill_loop(
            Arc::new(crate::provisioning::EngineHandle::new()),
            Arc::clone(&storage),
            tx,
            gate_with_power(&power, &idle_live_ocr()),
            Arc::clone(&status),
            cancel.clone(),
        ));
        wait_for_phase(&status, chronicle_ipc::BackfillState::NoModel).await;
        tokio::time::sleep(backfill::IDLE_POLL * 2).await;
        assert_eq!(status.get(), chronicle_ipc::BackfillState::NoModel);
        cancel.cancel();
        tokio::time::timeout(std::time::Duration::from_secs(1), task)
            .await
            .expect("cancel ends the backfill loop")
            .unwrap();
    }

    /// `audio_pipeline.stop()` flushes the session's final partial segments, so they
    /// are enqueued *after* shutdown has begun. Jobs handed to an already-running
    /// loop must therefore all be transcribed, with only the channel close ending it.
    ///
    /// Scope, stated honestly: this pins the loop-side contract only. The `run`-side
    /// ordering it exists to protect — sink Arc dropped after `audio_store_handle`
    /// resolves — is not exercised here and is carried by `transcribe_loop`'s doc
    /// comment plus `docs/use-cases/pipeline.md`. Reintroducing an early-break would
    /// change this signature and break compilation, which is the real backstop.
    #[tokio::test]
    async fn transcribe_loop_drains_all_queued_before_exit() {
        let (storage, row_id, opus_path, _dir) = persist_segment_with_opus().await;
        // A second row over the same audio file stands in for the tail segment
        // that the shutdown flush persists last.
        let tail_id = storage
            .insert_audio_segment(chronicle_storage::AudioSegmentMetadata {
                start_timestamp: 1_700_000_030_000,
                end_timestamp: 1_700_000_060_000,
                source: "system".into(),
                audio_path: opus_path.to_string_lossy().into_owned(),
                transcript: None,
                whisper_model: None,
                language: None,
            })
            .await
            .unwrap();
        let engine = handle_with(base_engine("drained"));
        let (tx, rx) = mpsc::channel(4);
        let loop_handle = tokio::spawn(transcribe_loop(
            engine,
            storage.clone(),
            rx,
            no_backfill(),
            no_speed(),
            never_stop(),
        ));
        // `tokio::spawn` only queues the task, and a `send` into a channel with free
        // capacity completes without yielding — so without this the loop would never
        // be polled before the sends land, and the test would silently degrade into
        // "tokio buffers items across close". Yielding hands the current-thread
        // scheduler to the loop so it is genuinely parked on `recv` first.
        tokio::task::yield_now().await;
        for id in [row_id, tail_id] {
            tx.send(crate::pipeline::sinks::TranscriptionJob {
                row_id: id,
                audio_path: opus_path.clone(),
            })
            .await
            .unwrap();
            // Let the loop pick the job up, so the next one is enqueued into a loop
            // that is already mid-drain.
            tokio::task::yield_now().await;
        }
        // Closing the channel is what ends the loop — mirrors `run` dropping its
        // sink Arc once `audio_store_handle` has finished.
        drop(tx);
        loop_handle.await.unwrap();

        for id in [row_id, tail_id] {
            let seg = storage.get_audio_segment(id).await.unwrap();
            assert_eq!(
                seg.transcript.as_deref(),
                Some("drained"),
                "every queued job must be transcribed before the loop exits (segment {id})"
            );
        }
    }

    /// When the shutdown grace expires, `run` sets `stop_after_current` instead of
    /// dropping our `JoinHandle`. The segment already in flight must still be
    /// **persisted** — discarding a transcript the process already waited for is the
    /// bug this flag exists to prevent — and the loop must then exit rather than
    /// drain the rest.
    #[tokio::test]
    async fn transcribe_loop_persists_current_job_then_stops() {
        let (storage, row_id, opus_path, _dir) = persist_segment_with_opus().await;
        let abandoned_id = storage
            .insert_audio_segment(chronicle_storage::AudioSegmentMetadata {
                start_timestamp: 1_700_000_030_000,
                end_timestamp: 1_700_000_060_000,
                source: "system".into(),
                audio_path: opus_path.to_string_lossy().into_owned(),
                transcript: None,
                whisper_model: None,
                language: None,
            })
            .await
            .unwrap();
        let engine = handle_with(base_engine("persisted"));
        let (tx, rx) = mpsc::channel(4);
        for id in [row_id, abandoned_id] {
            tx.send(crate::pipeline::sinks::TranscriptionJob {
                row_id: id,
                audio_path: opus_path.clone(),
            })
            .await
            .unwrap();
        }
        // Already set when the loop starts: it must still finish and write job one.
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(true));
        // Sender stays alive, so only the flag can end this loop. If the flag were
        // checked before the write (or the loop broke on it immediately), the first
        // assert fails; if it were ignored the loop never returns — the timeout turns
        // that regression into a clean failure instead of a wedged test suite.
        tokio::time::timeout(
            std::time::Duration::from_secs(10),
            transcribe_loop(engine, storage.clone(), rx, no_backfill(), no_speed(), stop),
        )
        .await
        .expect("loop ignored stop_after_current");

        let done = storage.get_audio_segment(row_id).await.unwrap();
        assert_eq!(
            done.transcript.as_deref(),
            Some("persisted"),
            "the in-flight segment must be persisted before stopping"
        );
        let skipped = storage.get_audio_segment(abandoned_id).await.unwrap();
        assert!(
            skipped.transcript.is_none(),
            "queued segments past the stop point stay NULL for backfill"
        );
    }

    /// The no-speech path must not bypass the stop check: end-of-session tails
    /// are frequently silent, so a realistic shutdown yields a *run* of
    /// no-speech results, and a `continue` there would jump straight back to
    /// `recv` past the flag — defeating the grace bound in precisely the case
    /// it exists for. Since CHR-38 that path writes a NULL transcript rather
    /// than skipping, which is what the per-segment assertions below pin.
    #[tokio::test]
    async fn transcribe_loop_stops_after_empty_transcript() {
        let (storage, row_id, opus_path, _dir) = persist_segment_with_opus().await;
        let queued_id = storage
            .insert_audio_segment(chronicle_storage::AudioSegmentMetadata {
                start_timestamp: 1_700_000_030_000,
                end_timestamp: 1_700_000_060_000,
                source: "system".into(),
                audio_path: opus_path.to_string_lossy().into_owned(),
                transcript: None,
                whisper_model: None,
                language: None,
            })
            .await
            .unwrap();
        // Whitespace only — trims to empty, so every job takes the no-speech
        // path (a NULL-transcript write since CHR-38, not a skip).
        let engine = handle_with(base_engine("   "));
        let (tx, rx) = mpsc::channel(4);
        for id in [row_id, queued_id] {
            tx.send(crate::pipeline::sinks::TranscriptionJob {
                row_id: id,
                audio_path: opus_path.clone(),
            })
            .await
            .unwrap();
        }
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(true));
        // Sender stays alive, so the flag is the only way out. Restore `continue` on
        // the empty path and this times out.
        tokio::time::timeout(
            std::time::Duration::from_secs(10),
            transcribe_loop(engine, storage.clone(), rx, no_backfill(), no_speed(), stop),
        )
        .await
        .expect("empty transcript must not bypass stop_after_current");

        // `stop` is true from the start, so iteration 1 records `row_id` and
        // breaks, leaving `queued_id` untouched. Asserting the two SEPARATELY is
        // what pins the ordering at the bottom of the loop ("checked *after* the
        // write, never before it"). A shared `transcript.is_none()` assertion
        // would hold for both and could no longer tell "wrote, then stopped"
        // from "skipped, then stopped".
        let done = storage.get_audio_segment(row_id).await.unwrap();
        assert!(
            done.transcript.is_none(),
            "no speech, so no transcript text"
        );
        assert_eq!(
            done.whisper_model.as_deref(),
            Some("base"),
            "the in-flight silent segment is recorded before the stop check"
        );

        let abandoned = storage.get_audio_segment(queued_id).await.unwrap();
        assert!(
            abandoned.whisper_model.is_none(),
            "jobs past the stop point stay untranscribed, so backfill still picks them up"
        );
    }

    fn front(pid: Option<i32>) -> chronicle_capture::metadata::AppMetadata {
        chronicle_capture::metadata::AppMetadata {
            pid,
            app_name: Some("Zephyrly".into()),
            app_bundle_id: Some("com.example.zephyrly".into()),
            window_title: Some("draft".into()),
        }
    }

    fn has_no_app_fields(meta: &chronicle_capture::metadata::AppMetadata) -> bool {
        meta.app_name.is_none() && meta.app_bundle_id.is_none() && meta.window_title.is_none()
    }

    #[test]
    fn excluded_frontmost_app_stores_no_app_fields() {
        let meta = without_excluded(front(Some(42)), |pid| pid == 42);
        assert!(has_no_app_fields(&meta));
        assert_eq!(meta.pid, Some(42));
    }

    #[test]
    fn lookup_failed_frontmost_app_stores_no_app_fields() {
        // `hides_process` hides a process whose bundle lookup failed.
        let meta = without_excluded(front(Some(7)), |_| true);
        assert!(has_no_app_fields(&meta));
    }

    #[test]
    fn metadata_cached_before_an_add_is_cleared_at_store() {
        use crate::pipeline::metadata::CachingAppMetadataProvider;
        use crate::pipeline::sinks::AppMetadataProvider;
        use std::sync::atomic::{AtomicBool, Ordering};
        let provider = CachingAppMetadataProvider::new(
            || front(Some(42)),
            std::time::Duration::from_secs(60),
            crate::pipeline::metadata::SystemClock,
        );
        let listed = AtomicBool::new(false);
        let hides = |pid| pid == 42 && listed.load(Ordering::SeqCst);
        let before = without_excluded(provider.frontmost(), hides);
        assert_eq!(before.app_name.as_deref(), Some("Zephyrly"));
        // The add comes after the lookup. The cached metadata is judged again
        // at the next store.
        listed.store(true, Ordering::SeqCst);
        assert!(has_no_app_fields(&without_excluded(
            provider.frontmost(),
            hides
        )));
    }

    #[test]
    fn an_unlisted_frontmost_app_keeps_its_fields() {
        let meta = without_excluded(front(Some(42)), |_| false);
        assert_eq!(meta.app_name.as_deref(), Some("Zephyrly"));
        assert_eq!(meta.window_title.as_deref(), Some("draft"));
    }

    #[test]
    fn a_stored_row_for_an_excluded_front_app_has_no_app_fields() {
        let row = |hides: bool| {
            screenshot_record(
                1_700_000_000_000,
                "1".into(),
                "/p".into(),
                "10x10".into(),
                front(Some(42)),
                move |_| hides,
            )
        };
        let hidden = row(true);
        assert_eq!(
            (hidden.app_name, hidden.app_bundle_id, hidden.window_title),
            (None, None, None)
        );
        let kept = row(false);
        assert_eq!(kept.app_name.as_deref(), Some("Zephyrly"));
        assert_eq!(kept.app_bundle_id.as_deref(), Some("com.example.zephyrly"));
        assert_eq!(kept.window_title.as_deref(), Some("draft"));
        assert_eq!(
            (kept.timestamp, kept.resolution.as_deref()),
            (1_700_000_000_000, Some("10x10"))
        );
    }

    #[test]
    fn no_front_pid_stores_no_app_fields() {
        let meta = without_excluded(front(None), |_| false);
        assert!(has_no_app_fields(&meta));
    }
}
