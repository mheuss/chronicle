# Screen Capture Engine

The `chronicle-capture` crate captures screenshots from every connected display
using Apple's ScreenCaptureKit framework. It delivers frames over a bounded
Tokio channel so the rest of the daemon can process them without worrying about
SCK threading details.

## How frames flow

```
SCK callback thread   CaptureOutputHandler   gate queue   gate thread       mpsc channel   daemon
     |                        |                   |             |                  |          |
     |-- stream:didOutput.. ->|                   |             |                  |          |
     |                        |-- try_send ------>|             |                  |          |
     |                        |                   |-- recv ---->|                  |          |
     |                        |                   |             |-- try_send ----->|          |
     |                        |                   |             |                  |-- recv ->|
```

1. ScreenCaptureKit calls the handler on its own thread, once per frame
   interval per display.
2. `CaptureOutputHandler` wraps the raw `CMSampleBuffer` into a
   `CapturedFrame` with metadata (display ID, dimensions, scale factor,
   timestamp). It also puts the frame's presentation time on the host clock.
3. The handler calls `try_send` on the gate queue. This never blocks the SCK
   thread. Each stream may have 2 frames waiting. A frame past that is dropped
   and counted as `gate_queue_full`.
4. The gate thread checks each frame against the user's excluded apps. While
   the list is empty, every frame passes. The exception is a settings file
   that can't be read. A frame that could show an excluded
   app is dropped and counted as `excluded`.
   ScreenCaptureKit's content filter hides a listed app's windows and sound.
   It leaves a process out when the bundle ids on its executable path name a
   listed app. It also does so when ScreenCaptureKit's bundle id for the
   process is listed. The gate judges by path lookup and by what the filters
   cover.
5. The gate thread calls `try_send` on the bounded frame channel with each
   frame that passed. If the channel is full, the frame is dropped and the
   drop counter increments.
6. The daemon reads frames from the `mpsc::Receiver` at its own pace.

## Module structure

```
crates/capture/src/
  lib.rs        Public types: CaptureConfig, CapturedFrame, CaptureStatus.
                Module declarations and re-exports.
  engine.rs     CaptureEngine: display enumeration, SCStream setup, start/stop/status.
  handler.rs    CaptureOutputHandler: the SCStreamOutput impl, try_send to the
                gate queue, atomic counters.
  exclusion.rs  ExclusionState: the excluded app list, coverage per stream, the
                window checker and holds.
  windows.rs    SystemWindows: the window-list and bundle-id system calls.
  error.rs      CaptureError enum (ScreenCaptureKit, NoDisplays, ChannelClosed).
```

- **`lib.rs`** defines the three public data types and re-exports
  `CaptureEngine`, `CaptureError`, and `Result`. The `handler` module is
  `pub(crate)` so it stays internal.
- **`engine.rs`** does the heavy lifting. `CaptureEngine::start` calls
  `SCShareableContent::get()` to enumerate displays, builds one `SCStream`
  per display with a `CaptureOutputHandler`, and starts capture. `stop()`
  tears them all down. `status()` reads the shared atomic counters.
- **`handler.rs`** implements the `SCStreamOutputTrait` callback. It extracts
  actual pixel dimensions from the sample buffer when available and falls
  back to the configured dimensions otherwise.
- **`error.rs`** uses `thiserror` to define three error variants. The `Result`
  type alias keeps call sites clean.

## Running integration tests

The integration tests are `#[ignore]`'d by default because they need a real
display and Screen Recording permission.

```bash
# Grant Screen Recording permission to your terminal first.
# System Settings > Privacy & Security > Screen Recording

cd chronicle-daemon
DYLD_LIBRARY_PATH="/Library/Developer/CommandLineTools/usr/lib/swift-5.5/macosx" \
  cargo test -p chronicle-capture --test integration -- --ignored
```

The `DYLD_LIBRARY_PATH` is needed because the `screencapturekit` crate links
against Swift concurrency libraries that aren't on the default search path.

Regular unit tests (no permission needed, no `DYLD_LIBRARY_PATH` required):

```bash
cd chronicle-daemon
cargo test -p chronicle-capture
```

Note: The `swift-5.5` path may vary depending on your Command Line Tools
version. If the library isn't found, check what's available under
`/Library/Developer/CommandLineTools/usr/lib/`.

## Channel backpressure

The frame channel is bounded. The default buffer size is 32 frames (set in
`CaptureConfig::default()`). When the consumer can't keep up:

1. The gate thread's `try_send` returns `TrySendError::Full`.
2. The frame is silently discarded. No retry, no blocking.
3. The `frames_dropped` atomic counter increments — that one is per-engine and
   is what `CaptureStats` reports over IPC.
4. A second counter increments, split by cause (`full` vs `closed`). The drop
   path does not log: the daemon's drop reporter reads those counters off-thread
   and emits at most one summary line per 30 s. See ADR-013. These are only
   process-lifetime when the caller supplies them — `CaptureConfig::default()`
   allocates a fresh set per config, so the daemon owns one set and passes it
   into every `CaptureConfig` it builds, which is what survives an engine
   rebuild.

You can check drop rates at any time with `engine.status()`, which returns a
`CaptureStatus` snapshot containing `total_frames_captured` and
`total_frames_dropped`. Frames the exclusion gate drops are not in either.
The drop reporter logs them as `frames_excluded`.

This design keeps the SCK callback thread non-blocking. If you see high drop
rates, increase `channel_buffer_size` or make the consumer faster.

## Changing the capture interval

Set `CaptureConfig::frame_interval_secs` before calling `CaptureEngine::start`.
The value is converted to a `CMTime` with millisecond precision (timescale =
1000) via the `seconds_to_cmtime` helper in `engine.rs`.

```rust
let config = CaptureConfig {
    frame_interval_secs: 0.5,  // 2 fps
    channel_buffer_size: 16,
    ..Default::default()       // audio: None, plus process-lifetime drop counters
};
let (engine, receiver) = CaptureEngine::start(config)?;
```

The default is 2.0 seconds. Lower values mean more frames and higher CPU usage.

## Adding new frame metadata

To add a new field to captured frames:

1. Add the field to the `CapturedFrame` struct in `lib.rs`. Give it a doc
   comment.
2. Populate it in `CaptureOutputHandler::stream_did_output_sample_buffer_of_type`
   in `handler.rs`.
   You can extract data from the `CMSampleBuffer`, or compute it from existing
   fields.
3. If the value needs to come from display enumeration (like `scale_factor`),
   pass it through `CaptureOutputHandler::for_display`, which `engine.rs`
   calls.
4. Run `cargo doc` with `-D missing_docs` to make sure you documented the field.
