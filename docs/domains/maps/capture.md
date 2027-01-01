# Domain: capture

**Status:** Decided 2026-09-16, revised 2026-09-18, revised 2026-11-21
**Owns:** Turning connected displays into encoded frames, and deciding when that should be happening.
**Code:** `chronicle-daemon/crates/capture/src/`, plus `src/capture_runtime.rs`, `src/capture_supervisor.rs`, `src/mic_gate.rs`, `src/permission_gate.rs`, `src/permission_monitor.rs`, `src/poison_exit_record.rs`, `src/span_recorder.rs` and `src/stall_watch.rs`

## Boundary

- inside: the ScreenCaptureKit stream and its frame callback — `chronicle-daemon/crates/capture/src/engine.rs` — `CaptureEngine`
- inside: deciding whether a frame may show an excluded app — `chronicle-daemon/crates/capture/src/exclusion.rs` — `ExclusionState`
- inside: encoding a captured frame to HEIF — `chronicle-daemon/crates/capture/src/encoder.rs` — `encode_heif`
- inside: the foreground-app metadata attached to a frame — `chronicle-daemon/crates/capture/src/metadata.rs` — `get_frontmost_app`
- inside: binding an engine's lifetime to the task that consumes its frames — `chronicle-daemon/src/capture_runtime.rs` — `CaptureRuntime`
- inside: deciding whether capture should be running, and retrying a failed start — `chronicle-daemon/src/capture_supervisor.rs` — `CaptureSupervisor`
- inside: counting poison exits across relaunches, so a Mac that keeps poisoning capture comes up held — `chronicle-daemon/src/poison_exit_record.rs` — `PoisonExitFile`
- inside: deciding whether a microphone start may go ahead on a fresh permission read — `chronicle-daemon/src/mic_gate.rs` — `apply_mic_intent`
- inside: clearing the saved intent when a start is refused for a missing grant — `chronicle-daemon/src/mic_gate.rs` — `apply_mic_intent`
- inside: clearing the saved intent when a user toggle finds no input device and the mic state was not already `no_device` — `chronicle-daemon/src/mic_gate.rs` — `toggle_mic`
- inside: deciding the Screen Recording gate from each read — `chronicle-daemon/src/permission_gate.rs` — `SrGate`
- inside: reading both permissions on a timer, at a pace set by the gates — `chronicle-daemon/src/permission_monitor.rs` — `run`
- inside: recording when each display was being captured, and why it stopped — `chronicle-daemon/src/span_recorder.rs` — `SpanRecorder`
- outside: what happens to a frame after it leaves the channel — `chronicle-daemon/src/pipeline/sinks.rs` — `AppMetadata`
- outside: reporting engine state over the wire — `chronicle-daemon/src/ipc_handler.rs` — `EngineState`
- outside: the audio pipeline the supervisor reconciles alongside capture — `chronicle-daemon/crates/audio/src/lib.rs` — `AudioPipeline`

**Placement test:** Does the file decide whether a display is being captured, or turn a captured buffer into a frame? If it only reads a frame that already exists, it belongs to whoever consumes it.
**Document comparison:** differs — no existing document draws this boundary. `docs/use-cases/INDEX.md` assigns all of `chronicle-daemon/src/` to `pipeline`. That would place two of these files elsewhere.

## Owned Files

- chronicle-daemon/crates/capture/src/delegate.rs
- chronicle-daemon/crates/capture/src/deps.rs
- chronicle-daemon/crates/capture/src/drops.rs
- chronicle-daemon/crates/capture/src/encoder.rs
- chronicle-daemon/crates/capture/src/engine.rs
- chronicle-daemon/crates/capture/src/error.rs
- chronicle-daemon/crates/capture/src/exclusion.rs
- chronicle-daemon/crates/capture/src/handler.rs
- chronicle-daemon/crates/capture/src/lib.rs
- chronicle-daemon/crates/capture/src/metadata.rs
- chronicle-daemon/crates/capture/src/pixel_buffer.rs
- chronicle-daemon/crates/capture/src/windows.rs
- chronicle-daemon/src/capture_runtime.rs
- chronicle-daemon/src/capture_supervisor.rs
- chronicle-daemon/src/mic_gate.rs
- chronicle-daemon/src/permission_gate.rs
- chronicle-daemon/src/permission_monitor.rs
- chronicle-daemon/src/poison_exit_record.rs
- chronicle-daemon/src/span_recorder.rs
- chronicle-daemon/src/stall_watch.rs

## Depends On

- audio — `chronicle-daemon/crates/capture/src/lib.rs` — `AudioHandlerToken`
- audio — `chronicle-daemon/src/capture_supervisor.rs` — `AudioPipeline`
- pipeline — `chronicle-daemon/src/capture_runtime.rs` — `OcrSink`
- pipeline — `chronicle-daemon/src/capture_supervisor.rs` — `PipelineCounters`
- storage — `chronicle-daemon/src/capture_runtime.rs` — `Storage`
- storage — `chronicle-daemon/src/span_recorder.rs` — `EndReason`
- permissions — `chronicle-daemon/src/capture_supervisor.rs` — `fresh_microphone_status`
- permissions — `chronicle-daemon/src/mic_gate.rs` — `PermissionRead`
- permissions — `chronicle-daemon/src/permission_gate.rs` — `PermissionRead`
- permissions — `chronicle-daemon/src/permission_monitor.rs` — `fresh_screen_recording_status`
- IPC — `chronicle-daemon/src/mic_gate.rs` — `map_outcome`
- IPC — `chronicle-daemon/src/permission_gate.rs` — `MicState`
- IPC — through this crate's re-export of `tokio_util`'s type at `crates/ipc/src/lib.rs:960`, not the wire — `chronicle-daemon/src/permission_monitor.rs` — `CancellationToken`
- power — `chronicle-daemon/src/capture_supervisor.rs` — `LockReading`

## Depended On By

- pipeline — `chronicle-daemon/src/pipeline/sinks.rs` — `AppMetadata`
- pipeline — `chronicle-daemon/src/pipeline.rs` — `encode_heif`
- IPC — `chronicle-daemon/src/ipc_handler.rs` — `EngineState`
- pipeline — `chronicle-daemon/src/main.rs` — `toggle_mic`

## Seams

- SEAM-capture-audio-lifecycle — audio — the supervisor reconciles both pipelines against one desired state and owns microphone enable and disable — owner: capture — `chronicle-daemon/src/capture_supervisor.rs` — `CaptureSupervisor`
- SEAM-stage-enqueue — pipeline — this domain holds an `Arc<dyn OcrSink>` and enqueues through a bounded channel whose full case is a typed result rather than a block or a panic; pipeline decides the trait and the outcome vocabulary, this domain decides what it sends — owner: pipeline — `chronicle-daemon/src/capture_runtime.rs` — `OcrSink`

## How The Existing Documents Saw This

| Document | Said | Verdict |
|---|---|---|
| `docs/guides/screen-capture.md` | "The `chronicle-capture` crate captures screenshots from every connected display using Apple's ScreenCaptureKit framework. It delivers frames over a bounded Tokio channel" | accurate, but scoped to the crate only — silent on the two daemon modules |
| `docs/project-description.md` | Lists "Screen Capture Engine" as component 1, "Continuous screen capture using `ScreenCaptureKit`" | accurate |
| `docs/use-cases/INDEX.md` | Assigns `chronicle-daemon/src/` to `pipeline`, describing "capture-runtime drop order" as a pipeline concern | wrong — filed as CHR-151 |
| `docs/use-cases/pipeline.md` | Documents "CaptureRuntime Lifecycle — Drop Engine Before Joining Tasks" as a pipeline pattern | stale — the lifecycle rule is real, but the file it governs belongs here |
| `docs/decisions/008-raw-objc2-for-screencapturekit.md` | "Use raw `objc2-screen-capture-kit` bindings for all ScreenCaptureKit interaction across the project" | accurate |
| `docs/decisions/009-typed-lifecycle-for-capture-and-audio.md` | A borrow-based `AudioHandlerToken` ties the audio handler's lifetime to the pipeline, and `CaptureEngine` gets a state machine | accurate — this decision is why the seam below exists |

## Offshoots Filed

- CHR-151 — the use-case index gives `pipeline` a code location spanning two domains
