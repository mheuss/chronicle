# Domain: pipeline

**Status:** Decided 2026-09-17, revised 2026-09-18, revised 2026-09-21, revised 2026-10-05, revised 2026-11-06, revised 2026-12-08, revised 2026-12-09, revised 2026-12-10, revised 2026-12-24, revised 2026-12-26, revised 2026-12-30
**Owns:** The daemon binary itself — the stage loops that move a captured item to storage, the contracts they run on, the counters they report through, and the process that wires them together.
**Code:** `chronicle-daemon/src/pipeline.rs`, `chronicle-daemon/src/pipeline/`, `chronicle-daemon/src/main.rs`, `chronicle-daemon/src/instance_lock.rs`, `chronicle-daemon/src/logging.rs`, `chronicle-daemon/src/loop_watchdog.rs`, `chronicle-daemon/src/settings.rs`, `chronicle-daemon/src/drop_reporter.rs`, `chronicle-daemon/src/fault_hook.rs`, `chronicle-daemon/src/child_process.rs`, `chronicle-daemon/src/ocr_worker.rs`, `chronicle-daemon/src/qos.rs`, `chronicle-daemon/src/limited_log.rs`, `chronicle-daemon/src/test_log.rs`, `chronicle-daemon/build.rs`

## Boundary

- inside: moving a captured frame to storage and enqueueing the work that follows it — `chronicle-daemon/src/pipeline.rs` — `capture_store_loop`
- inside: the contracts a producer enqueues through, including the typed channel-full outcome — `chronicle-daemon/src/pipeline/sinks.rs` — `OcrEnqueueResult`
- inside: crossing from a synchronous producer thread to the async runtime — `chronicle-daemon/src/pipeline.rs` — `bridge_audio_segments`
- inside: counting what each stage dropped — `chronicle-daemon/src/pipeline/counters.rs` — `PipelineCounters`
- inside: turning the real-time callbacks' drop counters into at most one log line per period, off the threads that count — `chronicle-daemon/src/drop_reporter.rs` — `run_reporter`
- inside: limiting a log line that a failure can repeat for every item to one a minute, and logging its recovery — `chronicle-daemon/src/limited_log.rs` — `LimitedLog`
- inside: keeping each test thread's log lines, so tests assert what was logged — `chronicle-daemon/src/test_log.rs` — `start`
- inside: caching foreground-app lookups behind a clock so every frame does not pay for one — `chronicle-daemon/src/pipeline/metadata.rs` — `CachingAppMetadataProvider`
- inside: constructing every domain and ordering startup and shutdown between them — `chronicle-daemon/src/main.rs` — `run`
- inside: refusing to start while another daemon holds the data directory, and holding that claim until the runtime is gone — `chronicle-daemon/src/instance_lock.rs` — `run_holding`
- inside: choosing where the process logs, stderr or unified logging, and making sure a fatal error is never filtered out before exit — `chronicle-daemon/src/logging.rs` — `fatal`
- inside: ending the process when it stops making progress, so launchd starts a fresh one — `chronicle-daemon/src/loop_watchdog.rs` — `LoopBeacon`
- inside: debug-only hangs a VM run triggers once on purpose, to exercise the loop watchdog and the OCR worker — `chronicle-daemon/src/fault_hook.rs` — `take`
- inside: running OCR in a child process, and killing one that hangs — `chronicle-daemon/src/ocr_worker.rs` — `OcrClient`
- inside: running OCR on stored screenshots that never got it, on external power and while live OCR is idle — `chronicle-daemon/src/pipeline/ocr_backfill.rs` — `OcrBackfill`
- inside: sending untranscribed audio rows to the transcription worker, on external power and while live OCR is idle — `chronicle-daemon/src/pipeline/backfill.rs` — `BackfillGate`
- inside: launching every child process under one lock, so no child inherits another's pipe — `chronicle-daemon/src/child_process.rs` — `spawn`
- inside: holding heavy work at utility QoS, so it gives way to other apps — `chronicle-daemon/src/qos.rs` — `at_utility`
- inside: persisting the daemon's process-level settings, whichever domain each key belongs to — `chronicle-daemon/src/settings.rs` — `read_capture_paused`
- outside: producing the frames and segments these loops consume — `chronicle-daemon/src/capture_runtime.rs` — `CaptureRuntime`
- outside: the work a stage performs once scheduled — `chronicle-daemon/crates/ocr/src/lib.rs` — `extract_text_from_bytes`
- outside: where an item ends up — `chronicle-daemon/crates/storage/src/lib.rs` — `Storage`
- outside: deciding when recurring work is due — `chronicle-daemon/src/retention_task.rs` — `run_cleanup_loop`

**Placement test:** Does the file carry an item between two stages, define the contract a stage runs on, or start and stop the process? Doing a stage's actual work belongs to that stage's domain.
**Document comparison:** differs — `docs/use-cases/INDEX.md:7` gives this domain the Code Location `chronicle-daemon/src/`. That is the whole daemon source tree. It now spans seven domains. Six of the nine solutions in `docs/use-cases/pipeline.md` are located in files owned elsewhere.

## Owned Files

- chronicle-daemon/build.rs
- chronicle-daemon/src/child_process.rs
- chronicle-daemon/src/drop_reporter.rs
- chronicle-daemon/src/fault_hook.rs
- chronicle-daemon/src/instance_lock.rs
- chronicle-daemon/src/limited_log.rs
- chronicle-daemon/src/logging.rs
- chronicle-daemon/src/loop_watchdog.rs
- chronicle-daemon/src/main.rs
- chronicle-daemon/src/ocr_worker.rs
- chronicle-daemon/src/pipeline.rs
- chronicle-daemon/src/pipeline/backfill.rs
- chronicle-daemon/src/pipeline/counters.rs
- chronicle-daemon/src/pipeline/metadata.rs
- chronicle-daemon/src/pipeline/ocr_backfill.rs
- chronicle-daemon/src/pipeline/sinks.rs
- chronicle-daemon/src/qos.rs
- chronicle-daemon/src/settings.rs
- chronicle-daemon/src/test_log.rs

## Depends On

- storage — `chronicle-daemon/src/pipeline.rs` — `Storage`
- transcription — `chronicle-daemon/src/pipeline.rs` — `decode_opus_16k_mono`
- transcription — `chronicle-daemon/src/pipeline.rs` — `log_attached`
- transcription — `chronicle-daemon/src/main.rs` — `install_log_hook`
- transcription — `chronicle-daemon/src/logging.rs` — `WHISPER_TARGET`
- OCR — `chronicle-daemon/src/ocr_worker.rs` — `extract_text_from_bytes`
- capture — `chronicle-daemon/src/main.rs` — `CaptureSupervisor`
- audio — `chronicle-daemon/src/pipeline.rs` — `CompletedSegment`
- power — `chronicle-daemon/src/main.rs` — `spawn_power_observer`
- power — `chronicle-daemon/src/pipeline/ocr_backfill.rs` — `on_external_power`
- power — `chronicle-daemon/src/main.rs` — `on_external_power`
- permissions — `chronicle-daemon/src/main.rs` — `preflight`
- background-work — `chronicle-daemon/src/main.rs` — `run_cleanup_loop`
- IPC — `chronicle-daemon/src/main.rs` — `IpcServer`
- IPC — the backfill phase and the speed record use the wire types — `chronicle-daemon/src/pipeline/backfill.rs` — `BackfillState`
- IPC — `chronicle-daemon/src/pipeline/counters.rs` — `TranscriptionSpeed`

## Depended On By

- capture — `chronicle-daemon/src/capture_runtime.rs` — `OcrSink`
- capture — `chronicle-daemon/src/capture_supervisor.rs` — `AppMetadataProvider`
- IPC — `chronicle-daemon/src/ipc_handler.rs` — `PipelineCounters`
- IPC — `chronicle-daemon/src/ipc_handler.rs` — `BackfillStatus`
- permissions — `chronicle-daemon/src/permissions.rs` — `child_process`
- transcription — `chronicle-daemon/src/provisioning.rs` — `at_utility`

## Seams

- SEAM-stage-enqueue — capture — a producer holds an `Arc<dyn OcrSink>` and enqueues through a bounded channel whose full case is a typed result rather than a block or a panic; this domain decides the trait and the outcome vocabulary, the producer decides what it sends — owner: pipeline — `chronicle-daemon/src/pipeline/sinks.rs` — `OcrSink`
- SEAM-ocr-extraction — OCR — a blocking synchronous call taking image bytes and returning text, made only in the OCR worker process; OCR decides the signature and the error vocabulary; this domain decides the scheduling — owner: OCR — `chronicle-daemon/src/ocr_worker.rs` — `recognize`
- SEAM-power-event — power — power names the transition and this domain decides what it means. A two-variant `PowerEvent` is delivered fire-and-forget. `try_send` at `power.rs:185` logs at warn and discards its error. So an event is dropped, not queued, when the bounded `power_tx` channel in `main.rs` is full — owner: power — `chronicle-daemon/src/main.rs` — `power_rx`
- SEAM-lock-post — power — a post only prompts a read of the lock state. power's `SessionLockWatcher::changed` drains every queued post. This domain's lock arm then reads the state and reconciles only if the read is available and differs from the stored state, so a repeated post, or a lock and unlock drained together, runs no reconcile. A missed lock post can't start capture while locked as long as the next read is available. An Unavailable read keeps the stored state, so a screen stored as unlocked can still be captured while locked. The 60 s re-read catches a missed unlock only while the screen is stored as locked — owner: power — `chronicle-daemon/src/main.rs` — `next_lock_post`
- SEAM-whisper-log-target — transcription — this domain's unified-logging backend drops Debug and Trace records whose target is exactly transcription's `WHISPER_TARGET`, which keeps whisper's token lines out of the unified log; transcription decides the target and sends every whisper.cpp and ggml line under it — owner: transcription — `chronicle-daemon/src/logging.rs` — `whisper_debug`

## How The Existing Documents Saw This

| Document | Said | Verdict |
|---|---|---|
| `docs/use-cases/INDEX.md:7` | Code Location `chronicle-daemon/src/` | wrong — that path is the whole daemon source tree, which spans seven domains. Filed as CHR-151 |
| `docs/use-cases/pipeline.md:18, 89, 134` | Locates shutdown at `main.rs:run`, per-item log throttling at `pipeline.rs`, and channel bridging at `pipeline.rs:bridge_audio_segments` | accurate — these three are this domain |
| `docs/use-cases/pipeline.md:155, 187, 218, 241, 274, 298` | Locates six more solutions at `capture_runtime.rs`, `crates/capture/src/handler.rs` twice, `capture_supervisor.rs`, `power.rs`, and `provisioning.rs` | stale as a grouping — all six are owned by `capture`, `power` and `transcription`. The patterns are real; the catalogue grouped them by shape rather than by owner |
| `docs/use-cases/background-work.md:20` | Locates "Budgeted Start-Retry via Detached Nudges" at `main.rs:note_reconcile_outcome` plus `capture_supervisor.rs:StartRetry` | accurate, and evidence for CHR-58 — one behaviour split across this domain's file and `capture`'s |
| `docs/guides/chronicle-daemon.md`, "Startup Sequence" to "Shutdown" | Documents the Startup Sequence, Channel Topology and Shutdown as properties of the binary | accurate — and the closest existing description of why `main.rs` is one file |
| `docs/guides/chronicle-daemon.md`, "Adding a new pipeline stage" | Gives an "Adding a new pipeline stage" procedure | accurate |

`main.rs` holds two helpers that are other domains' logic rather than
composition. One is `note_reconcile_outcome` (`:232`), half of a
`background-work` solution. The other is `handle_provision_event` (`:156`) with
`begin_model_switch` (`:189`), the `transcription` model-switch path. Recorded
on CHR-58 rather than filed separately, since that ticket already names the file
as accumulating responsibilities. The map records who owns the file today, not who should.

## Offshoots Filed

- CHR-58 — `main.rs` carries two other domains' logic; labelled `needs-domain` with the measurement attached
