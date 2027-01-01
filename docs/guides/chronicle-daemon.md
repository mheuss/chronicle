# Developer Guide — Chronicle Daemon

**Last updated:** 2026-08-22
**Component path:** chronicle-daemon/

## Overview

The daemon is Chronicle's background process. It captures screens, records
audio, runs OCR, and stores everything in SQLite with full-text search. It runs
headless, independent of the UI. The UI communicates with it over a
Unix socket. It asks for status and search results, screenshots and
transcripts, playable audio, capture and microphone changes, and the Whisper
model.

The daemon is a Cargo workspace with seven crates, each owning one concern. The
root binary (`chronicle-daemon`) orchestrates startup, wires crates into
pipelines, and handles shutdown.

## Architecture

```mermaid
flowchart TD
    subgraph Startup
        L[Instance Lock] --> P[Permission Preflight]
        P --> S[Storage]
        S --> IPC[IpcServer]
        IPC --> AP[AudioPipeline]
        AP --> CE[CaptureEngine]
    end

    subgraph Pipelines
        CE -->|frame_rx| CSL[capture_store_loop]
        CSL -->|ocr_tx| OCR[ocr_loop]
        OCR <-->|image bytes, text| W[OCR worker process]
        OBF[OCR backfill] <-->|image bytes, text| W2[Second OCR worker process]
        AP -->|segment_rx| BT[Bridge Thread]
        BT -->|audio_tx| ASL[audio_store_loop]
    end

    CSL --> DB[(SQLite + FTS5)]
    OCR --> DB
    DB <-->|screenshots with no OCR result| OBF
    ASL --> DB
```

**Key files:**

| File | Role |
|------|------|
| `src/main.rs` | Entry point, startup sequence, shutdown |
| `src/instance_lock.rs` | Single-instance lock on `chronicle.lock`, held until the runtime is dropped |
| `src/permissions.rs` | macOS TCC permission checks (Screen Recording, Microphone) |
| `src/pipeline.rs` | Async tasks: capture-to-store, OCR, audio-to-store, bridge thread |
| `src/pipeline/ocr_backfill.rs` | Runs OCR on stored screenshots that never got it |
| `src/ocr_worker.rs` | Both ends of the OCR worker process |
| `src/child_process.rs` | Launches every child process, under one lock |
| `src/qos.rs` | Holds a thread at utility QoS for one call |
| `src/span_recorder.rs` | Records when each display was being captured, and why it stopped |

### Startup Sequence

1. `logging::init(...)` — logging, defaulting to `warn,chronicle=info` when
   `RUST_LOG` is unset. It logs to stderr through env_logger, or to unified
   logging when `CHRONICLE_LOG_BACKEND=oslog`. On the unified-logging backend
   it also installs a panic hook that logs each panic's thread, location and
   message as a Fault before the default hook runs, because launchd discards
   stderr. `RUST_LOG` does not filter that line. Then `main` calls
   `chronicle_transcription::install_log_hook()`, so whisper.cpp and ggml log
   through the same logger under the `whisper_cpp` target. The unified-logging
   backend drops every `whisper_cpp` Debug and Trace line, whatever `RUST_LOG`
   says, because those lines can hold decoded speech.
2. `StorageConfig::from_env()` — resolves the data root: `CHRONICLE_DATA_DIR`
   when it is set, otherwise the app group container under `HOME`. A relative
   override stops the daemon here, before anything is created. So does an
   empty or relative `HOME` when there is no override.
3. `create_group_container()` — asks macOS to create the app group container.
   Only this call can create it, and the login agent may start before the UI
   has ever run. The daemon ignores the returned URL.
4. `instance_lock::acquire()` — takes an exclusive lock on `chronicle.lock` in
   the data directory, before the Tokio runtime exists. Exits with status 0 and
   "another chronicle-daemon is already running" if another daemon holds it.
5. `checked_socket_path()` — fails startup when `ipc.sock` under the data
   root would be longer than the 103 bytes a Unix socket address holds.
   `assist.sock` checks its own path when it starts. A path too long for it
   leaves only that socket closed, with one warning.
6. `permissions::preflight()` — reads Screen Recording and Microphone and
   logs both. `run` seeds the supervisor's `sr_denied` gate from that read.
   The daemon keeps running and serves search. Capture
   starts once a helper read says the grant is there (CHR-96).
7. `Storage::open()` — opens/migrates SQLite database, and logs how long that
   took. After it, `Registry::open()` loads the assistant list. A failed
   load logs a warning and leaves the list empty. The daemon then runs on
   without assistants.
8. `storage.status()` — primes the storage status snapshot so the first
   `Status` request doesn't see zeros. If the read fails, the snapshot keeps
   zero counters until a refresh succeeds. The disk use is the total an earlier
   run saved. With none saved, or a saved 0, this step walks the media folders
   once and logs how long that took. The task in step 14 corrects the total and
   refreshes the snapshot every 30 seconds. See "How disk use is counted" in
   [the storage guide](storage-engine.md). Then it takes a first clock
   assessment under any setting. It keeps it in memory when the clock read
   succeeds. With a retention
   period set and no usable clock state saved, it also saves it (ADR-032).
   This runs before capture starts. The newest stored row
   therefore predates any row stamped by this start's clock.
9. `IpcServer::start()` — starts the Unix-socket request server. After the
   bind and before it accepts connections, it writes `ipc.secret` next to the
   socket through the `PeerAuthenticator`. Startup fails if that write fails.
   The sleep and wake observer and the screen lock watcher start earlier in
   `run()`, before it. So does `AssistSocket::startup()`, right after the
   cancellation token is made. It opens `assist.sock` beside `ipc.sock` while
   the list holds an assistant. With an empty list, it removes a stale
   `assist.sock` file instead. A failed open logs a warning. The daemon then
   runs on without that socket.
10. `AudioPipeline::create()` — prepares the audio handler, dispatch queue, and
   encoding thread used by ScreenCaptureKit audio callbacks. The microphone tap
   is built later, when the mic is first turned on.
11. `CaptureSupervisor::reconcile()` — starts the capture runtime, unless
   capture is paused in settings or the screen is locked. A locked boot waits
   for the unlock. Capture also starts held after 3 poison exits in 10
   minutes for the same build and boot (ADR-034). `poison-exits.json` in the
   data root records them. A paused, locked or denied boot deletes the record
   and holds nothing. A pause, a sleep, a lock or a Screen Recording denial
   clears a hold. The runtime is `CaptureEngine` plus `capture_store_loop`
   (Task A), started and stopped as one unit. `ocr_loop`
   (Task B) and the span writer (`span_recorder::write_spans`) are spawned just
   before this step and run until shutdown. A failed start is retried five times
   (`StartRetry::MAX_ATTEMPTS`) on a 5 to 30 second schedule. After that it is
   retried every 30 seconds until a start succeeds or a stop reason holds.
   A failed start that may have left streams running exits the daemon with
   status 3 at any time.
12. Starts the audio bridge thread and spawns the drop reporter.
13. `provisioning::boot()` — loads the configured whisper model. This step is
    awaited, so a slow model load delays everything after it, including
    `audio_store_loop` and the event loop.
14. Spawns the rest of the background work: `transcribe_loop`, the
    transcription backfill, the OCR backfill, `audio_store_loop` (Task C) and the
    storage status task. It also spawns the hourly clock checkpoint
    refresh (ADR-032), then the retention cleanup loop. The storage status task
    first runs the startup orphan sweep, which deletes media files that have no
    database row. Capture doesn't wait for it. See "Startup orphan sweep" in
    [the storage guide](storage-engine.md).
15. Runs the event loop until the shutdown signal (`SIGINT` from Ctrl-C or
    `SIGTERM`). It serves mic toggles, pause and resume, sleep and wake, and
    screen lock and unlock. While the screen is locked, it re-reads the lock
    state every 60 seconds to catch a missed unlock.
    It also stops when the first capture start after a Screen Recording grant
    fails with no stream left. The daemon then runs the full teardown and exits
    with status 4. Under launchd, a fresh process starts and reads the grant at
    boot (CHR-96). It also stops if the permission monitor task or `ocr_loop`
    ends. The daemon then runs the full teardown and exits with status 3, and
    launchd starts a fresh process. A start or stop that may leave a stream
    running exits with status 3 at any time. Except at boot, the daemon runs the
    full teardown first. A daemon started from Terminal does not restart after
    any of these exits. Start it again by hand.

### Channel Topology

```text
CaptureEngine → [frame_rx: mpsc] → Task A (capture_store_loop)
                                        ↓ encode HEIF, insert DB
                                        ↓ try_send (lossy, best-effort)
                                   [ocr_tx: tokio::mpsc(1024)] → Task B (ocr_loop)
                                                                      ↓ OCR worker process
                                                                      ↓ update DB

AudioPipeline → [segment_rx: std::sync::mpsc] → Bridge Thread
                                                     ↓ blocking_send (lossless)
                                               [audio_tx: tokio::mpsc(64)] → Task C (audio_store_loop)
                                                                                 ↓ move file, insert DB
```

Capture-to-OCR drops a job when its queue is full (`try_send`). OCR is slow and
capture must not wait. The screenshot is already stored. The OCR backfill picks
it up later. Audio is lossless (`blocking_send`) because dropping a 30-second
segment means data loss.

### OCR Worker

`ocr_loop` reads each screenshot and sends its bytes to a child process. The
loop gets one line of JSON back (ADR-023). The child is the daemon binary, run with `--ocr-worker`.
Apple's Vision framework sometimes hangs forever. A hung call blocks every
later one in its process. A child can be killed.

- **Limits:** a worker gets 5 minutes per image until its first text reply, then
  60 s. The first Vision call after an install takes about 27 s. It took 38 to
  91 s when two workers started together, as live OCR and the OCR backfill can. A
  worker that misses its limit is killed. That counts as a failed attempt for the screenshot.
  So does a file read that takes over 10 s. While that read stays stuck, the next
  images fail without being read. Live OCR and the OCR backfill read separately.
- **Errors:** a worker that answers 3 images in a row with an error is killed.
  The next screenshot launches a new one. A text reply resets the count, even
  an empty one. Each error counts as a failed attempt for its screenshot.
- **Back-off:** if a worker ends without sending one text reply, the next
  launch waits 30 s. A failed launch gets the same wait. The wait doubles each
  time, up to 10 minutes. One text reply resets it. Jobs wait in the queue
  meanwhile.
- **Lifetime:** the live worker starts with the first screenshot. A worker exits
  when its stdin closes, so it can't outlive the daemon. It ignores Ctrl-C and
  leaves that to the daemon.
- **Finding it:** it shows up as a second `chronicle-daemon` process. Find it
  with `pgrep -f -- --ocr-worker`. The OCR backfill has one of its own, so there
  can be two.
- **Model cache:** Vision keeps its compiled models in
  `~/Library/Caches/<bundle identifier>/`. A different `HOME` doesn't move that
  folder. On 2026-12-23 a dev build with the installed app's identifier replaced
  the models. The app's OCR then failed on every image until a restart. The
  cause was inferred from the times, not reproduced. So a plain cargo build
  embeds `dev.heuss.chronicle.daemon.dev`. Only `scripts/make-app.sh` asks
  `build.rs` for the installed app's `dev.heuss.chronicle.daemon`, through
  `CHRONICLE_DAEMON_BUNDLE_ID`. A test in `tests/ocr_worker.rs` and a check in
  `make-app.sh` hold each side to its identifier.

### OCR Backfill

`OcrBackfill` runs OCR on stored screenshots that have no OCR result (CHR-214).
It has a worker process of its own. An image that hangs there can't hold up live
OCR.

- **When it runs:** one pass starts with the daemon. The next starts 10 minutes
  after a pass ends. From the second failed pass in a row, the wait doubles each
  time, up to an hour. A pass counts as failed when it completes no image and
  either had a failure or ended early.
- **What it waits for:** it starts an image only on external power, and only
  while live OCR has nothing queued or running. On battery or UPS power it ends
  its worker and reads the power source again every 60 s. A Mac that can't
  report its power source counts as plugged in.
- **An image that is already running:** it runs to its end, even if a live job
  arrives or the Mac is unplugged. If it hangs, its worker can stay for up to
  5 minutes. A shutdown kills its worker. A live job, an unplug or a shutdown
  doesn't count as a failed attempt.
- **Order:** screenshots with the fewest failed attempts first, then the newest.
- **When it stops trying:** 3 failures in a row end the pass. So does a missing
  `screenshots` folder, a worker that doesn't launch, or a failed database call.
  3 failed attempts on one screenshot give that screenshot up. See "OCR states of
  a screenshot" in [the storage guide](storage-engine.md) for the reset query.
- **If `taskpolicy` breaks:** the backfill never runs at normal priority. If
  `taskpolicy` doesn't launch, the pass ends and no attempt counts. If it launches
  but exits at once every time, each pass costs up to 3 screenshots an attempt. After it
  works again, the reset query makes the given-up ones pending.
- **After an app update:** it runs no image until the daemon restarts. A child of
  the new build could write over the model cache that live OCR is using. A
  binary that can't be read counts as an update.
- **Log:** each pass that did something logs one line when it ends. The line
  starts with `OCR backfill pass:`. A pass that a shutdown cuts off logs none.
  `OCR backfill is paused` means that the Mac is not on external power. Lines
  about "the OCR worker", and those that start with `OCR is paused for` or `OCR
  failed for screenshot`, don't say whether they are about live OCR or the
  backfill.
  `OCR backfill is off` means that the app was updated or can't be read.

### Shutdown

`SIGINT` (Ctrl-C) or `SIGTERM` triggers it. So does a poisoned stop, a
poisoned start after boot, or a first start after a grant that fails with no
stream left. The permission monitor or `ocr_loop` stopping also triggers it
(item 15). Each enters the same ordered teardown that cascades through the
system. After such a failed first start, an exit watchdog ends the process
with status 4 if the teardown takes longer than 15 s. After a poisoned start
or stop, the same 15 s watchdog ends the process with status 3. A poisoned
start at boot exits with status 3 at once, with no teardown.

The mic goes off first, before any shutdown wait (CHR-217). The saved mic
setting stays, so the next start applies it again. The main steps then run in
this order:

1. `supervisor.shutdown()` — closes the open capture spans with the reason
   `quit`, stops SCStream and joins `capture_store_loop`. The join waits up to
   `STOP_JOIN_LIMIT` (10 s). It then logs an error and detaches the task
2. `stop_ocr()` — aborts `ocr_loop`, which kills the live OCR worker. Queued
   screenshots stay pending for the OCR backfill
3. `audio_pipeline.stop()` — drops the audio handler and flushes the encoding thread
4. `bridge_handle.join()` — bridge thread drains and exits, closing `audio_tx`
5. `await` all other async tasks — they exit when their input channels close.
   The two backfill tasks stop on the cancellation token instead
6. `join_span_writer(span_writer, SPAN_GRACE)` — the task that stores the capture
   spans. It has worked since step 1. This wait is normally over already
7. `join_cleanup_task(cleanup_handle, CLEANUP_GRACE)` — the retention cleanup
   loop, joined last so it keeps winding down while steps 1-6 drain

Four of these tasks do not drain on a closing channel. `ocr_loop` (step 2) is
aborted. The two backfill tasks (step 5) and retention cleanup
(step 7) watch the cancellation token.
`capture_store_loop` in step 1 does drain on a closing channel, but only until
`STOP_JOIN_LIMIT` runs out.
The storage status task watches the same token. It is spawned detached. No
step joins it. An orphan sweep still in progress stops at its next row, file or
delete. Only its listing of the media folders runs to the end.
`cancel.cancel()` sets that token. It fires after the provisioning wait and the
channel closes, and before every unbounded step. The batch loop checks the
token before each batch and again after each commit. An in-flight run therefore
ends at the next batch boundary instead of running to completion.

`CLEANUP_GRACE` is not a deadline. When it expires the join logs that cleanup
is running long, then keeps waiting. Three other waits do force work to stop.
The provisioning wait, earlier in teardown, aborts its task. `DRAIN_GRACE` in
step 5 raises `stop_transcription`, and the transcribe loop then abandons what
is still queued. `SPAN_GRACE` (2 s) in step 6 aborts the span writer. Spans
that are still queued are lost. `CLEANUP_GRACE` is the only one whose expiry raises nothing,
because `cancel.cancel()` already raised its signal.

On a normal return, `instance_lock::run_holding` drops the Tokio runtime and
only then releases `chronicle.lock`. Dropping the runtime waits for every
running `spawn_blocking` task. Storage work still in flight finishes while the
lock is held. A new daemon cannot start until that work is done. The two
`exit(3)` paths in `run` skip this. The process ends with its blocking work
still running. The kernel releases the lock when the process exits.

### Loop Watchdog

`loop_watchdog` ends the process when the daemon stops making progress
(CHR-198). launchd then starts a fresh one. The event loop records each `select!`
arm it enters in a `LoopBeacon`. The `run` function also holds a `Boot` entry
from the boot reconcile through `provisioning::boot`. A std thread reads the
beacon every second. The thread writes a fatal line with
`logging::fatal_direct` and exits with code 5 in four cases:

- One arm, or `Boot`, has run longer than 120 s (`ARM_LIMIT`).
- No arm has started for 120 s since boot ended or since the last arm started.
  `StallTick` enters an arm every 5 s, so an idle event loop never trips this.
- The process is still running 28 s after `SIGTERM` or `SIGINT`
  (`SIGNAL_DEADLINE`). A separate listener task records the signal, so this
  works when the event loop is hung.
- The process is still running 24 s after the event loop exits with no signal
  (`SHUTDOWN_LIMIT`). An error return from `run` after the watchdog starts also
  starts this limit. A signal that arrives later turns this limit off and
  starts the 28 s one.

The beacon's clock stops while the Mac sleeps, so sleep never trips these
limits. It keeps running while a debugger holds the process. A debug daemon
paused at a breakpoint for more than 120 s can exit with code 5 when it
resumes.

The event loop's own `SIGTERM` and `SIGINT` streams are created before boot.
A signal that arrives during boot is held and starts the normal shutdown on
the loop's first pass.

Const assertions in `main.rs` keep both shutdown deadlines above the sum of
`LAND_GRACE`, `STOP_JOIN_LIMIT`, `DRAIN_GRACE`, `SPAN_GRACE` and
`CLEANUP_GRACE`. They also keep `SIGNAL_DEADLINE` plus one poll under launchd's
30 s `ExitTimeOut`. A unit test keeps `EXIT_TIMEOUT` equal to the plist.

Debug builds also compile `fault_hook`. Its trigger files go in
`~/Library/Caches/dev.heuss.chronicle/`. Create that directory first.
Creating `hang-arm` there hangs the `StallTick` arm once. That ends in a
code-5 exit after 120 s. Creating `hang-stop-join` makes `capture_store_loop`
hang once, at the next capture stop that closes its frame channel. The stop
join logs that loop and detaches it after `STOP_JOIN_LIMIT`. It causes no
code-5 exit. A poisoned stop aborts it instead. Creating `hang-ocr` makes one
OCR worker hang once, at its next image. The live worker or the backfill's can
take it. A worker has no log, so nothing
records that hang when it starts. Five more test the exclusion gate.
`hang-checker` parks its window checker for a minute, so frames hold as
`check_slow`. `exclusion-unlisted` hides listed apps from the capture filters
for a minute, so a refresh holds them as `not_listed`. `stick-filter-update`
makes the next filter update never complete, and `stick-filter-updates` does
so for every update in the next 5 minutes. `exclusion-downloads-fail` makes
the bundle lookup of any program under `~/Downloads` fail for a minute. It
also asks for one refresh right away. Create it again within the minute to
keep it on. Each file is deleted before its fault starts. Every debug daemon on the Mac reads the same directory. So does
`cargo test`, where a test that takes `hang-stop-join` fails or hangs. Remove a
trigger you no longer want.
`scripts/make-app.sh` fails a release build whose daemon binary contains
any of the names.

## Key Concepts

**Launching a process:** Launch a child process only through `child_process`
(ADR-023). Its lock keeps one child from inheriting another's pipe. Clippy
fails a launch that skips it.

**Priorities:** launchd runs the daemon as `Interactive`, so it and its
children run at normal priority. A throttled permission helper misses its 1 s
limit on a busy Mac. Three misses in a row stop capture. Run heavy work
through `qos::at_utility`, which lowers the calling thread for that call. GCD
work that the call starts is lowered too. Plain threads are not. That is why
whisper runs on one thread. `taskpolicy` lowers each whole OCR worker. If that
fails before any lowered live worker has replied, live OCR logs one warning and
runs its workers at normal priority until the daemon restarts. The OCR backfill
has no such fallback.

**Two-process architecture:** The daemon and UI are separate
processes. If the UI crashes, capture continues. The app registers the
daemon as a login agent; see Installing in the README. The daemon also runs a
child process for live OCR and one for the OCR backfill. See OCR Worker and OCR
Backfill.

**Async OCR (and future transcription):** Capture and storage are the
critical path. OCR already runs behind the main ingestion loop, and any future
transcription work should follow the same pattern.

**Permission preflight:** Screen Recording is required for all ScreenCaptureKit
functionality (both screen capture and audio). Without it the daemon runs with
capture off. The permission monitor (`permission_monitor.rs`) re-reads both
permissions through the `--permission-status` helper (ADR-022). It reads
every 2 s while Screen Recording is missing or unconfirmed. It reads every
5 s once Screen Recording is granted.
It does not read while the Mac is asleep, the screen is locked, or capture is
paused. Microphone is optional. Mic capture is off by default and is toggled
from the UI.

**Held Resume reply:** A Resume after a pause can't start capture until the
permission monitor's next Screen Recording read. The event loop holds the
Resume reply in a `HeldSlot` until it has handled that read. `HeldSlot` lives
in `permission_gate.rs`. Any arm that sets a capture stop gate must answer a
held Resume reply. A newer capture command answers the old held reply first.
An arm that ends the loop leaves the reply to `HeldSlot::drain`. Drain drops
it. If the read never comes, the `RESUME_READ_WAIT` deadline answers it.

### Reads on `assist.sock`

After its hello, an assistant sends one JSON line for each read. Both reads go
through the scope layer in `src/assist/layer.rs`. The layer narrows the
sources and sets the earliest time and the budget. It records a read that
succeeds in the read log before it answers. A refused read leaves no entry.
`src/assist/reads.rs` turns each request into its storage read.

```json
{"type":"search","query":"deploy failed","from_ms":1798150000000,"to_ms":1798236400000,"filter":"all","limit":20,"offset":0}
{"type":"read_text","from_ms":1798199550000,"to_ms":1798200450000,"at_ms":1798200000000,"filter":"all"}
```

- `search` needs `query`, `from_ms` and `to_ms`. `filter` is `all`, `screen`
  or `audio`. It defaults to `all`. `limit` defaults to 20. A limit over
  50 counts as 50. `offset` defaults to 0.
- `read_text` needs `from_ms`, `to_ms` and `at_ms`. `filter` defaults to `all`.
  The range is at most 4 hours.
- Both reads take an optional `max_tokens`, a smaller reply limit than the
  assistant's own. A value under 2,000 is refused as `bad_request` before the
  read takes the slot. It leaves no read-log entry. A value over 20,000 counts
  as 20,000. A `max_tokens` budget can be too small for even the first search
  match. It can also be too small for the first moment with text, even when cut.
  The read gets `internal` in both cases. It gets `daily_cap_reached` only when
  what is left today set the budget.
- A field that either request doesn't know is refused as `bad_request`. So
  is a missing or mistyped field. `whoami` keeps ignoring extra fields.
- The answer is one line whose `type` is `read`. Its `data` holds `items`,
  `covered`, `rest`, `not_ready` and `sources`. The storage guide's "How reads
  for assistants work" says what the first four mean. `sources` is the request's
  filter after the assistant's limits narrow it.
- A read that takes too long gets `read_timed_out`. A request out of bounds gets
  `bad_request`. Every asked-for source switched off gets `source_off`. A read
  can get other codes too, such as `busy` or `daily_cap_reached`.
  `AssistErrorCode` in `crates/ipc/src/assist.rs` lists them all.

A `read_text` answer looks like this, with made-up text:

```json
{"type":"read","ok":true,"data":{"items":[{"source":"screen","at_ms":1000,"captured_ms":900,"text":"Total\n150","app":"Mail","window_title":"Inbox","text_cut":true},{"source":"system","at_ms":2000,"text":"heard"}],"covered":{"from_ms":500,"to_ms":3000},"rest":{"kind":"text","before":true,"after":false},"not_ready":{"pictures":2,"sound":1},"sources":"all"}}
```

An item leaves out `captured_ms`, `app` and `window_title` when they have no
value. It leaves out `text_cut` when that is false. A `search` answer's `rest`
is `{"kind":"search"}`. It adds `next_offset` when more matches exist. The test
`encode_writes_the_documented_reply_line` in `src/assist/layer.rs` pins this
shape.

## The MCP Helper

`chronicle-mcp` is a small program inside `Chronicle.app/Contents/MacOS`. An AI
assistant starts it and talks MCP to it over stdin and stdout. It answers two
read-only tools by asking the daemon over `assist.sock`. The tools are `search`
and `read_around`. Its code is in `crates/mcp`.

- **The token.** The assistant's server config sets `CHRONICLE_ASSIST_TOKEN`.
  The helper reads it once and removes it from its environment before any
  thread starts. With no token, every call returns an error and nothing
  connects.
- **The socket.** The helper finds `assist.sock` in the data folder by the
  daemon's own rule, `chronicle_ipc::data_root`. It reads nothing else in that
  folder. For development, set `CHRONICLE_DATA_DIR` in the assistant's server
  config, next to the token. The assistant starts the helper. A value set
  only in your shell may not reach it. A helper and a daemon with the same
  setting meet.
- **One call at a time.** Each call opens a connection, sends the hello and one
  request, and reads one reply. A call waits for the one before it. The wait
  counts toward its 30-second deadline.
- **Times.** The tools take ISO 8601 times. A time without an offset is read in
  the Mac's zone at the moment of the call. Each result gives `now` and
  `time_zone`. The helper reads the zone's name from macOS. A named zone's
  offsets come from `chrono-tz` 0.10.4's own tz data until CHR-273 replaces
  it.
- **Results.** Each result is one text block of compact JSON. Captured text sits
  under `recorded`. An item's `time` is when Chronicle saw the text on screen or
  heard it, not when a message in it was sent. For a screen item, `recorded`
  also has `frontmost_app` and `window_title` when they're known. They name the
  app that was in front and its window. The item's text covers the whole
  display. It can include text from other apps. The helper asks for `max_tokens`
  4,500. With that, the largest reply fits in the 48,000 characters Claude Code
  keeps inline. That count includes the escaping inside its JSON-RPC response.
- **Recent speech.** A sound segment is stored only once it ends, about 30
  seconds in. So a `read_around` result that includes sound and ends within a
  minute of the call carries `recent_speech`. It says the last 30 seconds of
  speech may not be there yet.
- **Protocol versions.** rmcp serves MCP 2026-07-28 through `server/discover`
  and 2025-11-25 through `initialize`.
- **A screen larger than one reply.** One reply holds about 4,500 tokens. A
  screen with more text than that comes back marked `text_cut`. Asking again
  with fewer minutes returns the same cut text. The helper can't read such a
  screen in full.

The helper logs nothing. Its errors are fixed sentences, such as "Chronicle
isn't running, or no assistant is set up in it." That one covers both cases,
because `assist.sock` is gone once no assistant is on the list. An error result
is JSON with `now`, `time_zone` and `error`. When the daemon refused the read,
it also has the daemon's `code`, such as `locked`.

To test it, run `cargo test -p chronicle-mcp`. The `stdio_eras` test starts the
built helper against a stand-in socket in a temporary folder.

## Diagnosing a Microphone

Start here when a microphone records silence, near-silence, or empty
transcripts. The daemon logs the device's identity and native input format
when it installs the tap:

```text
[2026-08-22T22:02:06Z INFO  chronicle_audio::microphone] microphone tap installed (capture starts on mic-on): device_name="Yeti Stereo Microphone" device_uid="AppleUSBAudioEngine:Generic:Blue Microphones:<serial>:1", 2 ch, 48000 Hz, interleaved=false, format=f32
```

It reports the input device you selected — its name and CoreAudio UID — then
channel count, sample rate, whether samples are interleaved, and the sample
format.

A later install that prints the same line logs at `debug`. A normal run shows
the first install since the daemon started. It also shows each install whose
line changed.

**The two halves can describe different CoreAudio objects.** The device fields
name the input device you selected in System Settings. The format numbers come
from whatever `AVAudioEngine` bound, which is usually a private aggregate
wrapping the default route rather than the device itself.

For a plain microphone these agree. **For an aggregate you built in Audio MIDI
Setup they will not**, and that is expected rather than a symptom: CoreAudio
flattens your aggregate into its own, so the numbers come from one member while
the name is the aggregate. A channel count that disagrees with what Audio MIDI
Setup shows for the named device is this, not a fault.

**Redact the UID before you paste this line anywhere public.** A real
`AppleUSBAudioEngine:` UID carries the device's hardware serial in its
**second-to-last** segment — the trailing one is an interface index, not a
secret. Replace the serial with `<serial>` and say you did; a comparison still
holds with both sides redacted. `mheuss/chronicle` is a public repository.

**A `2 ch` mic is the usual reason audio comes back quiet.** The converter is
built with no `channelMap`, so a 2-to-1 conversion selects channel 0 and
discards channel 1 — it does not mix them. If the device puts most of its level
on channel 1, that level never reaches the recording. CHR-24 measured this on a
Blue Yeti: its channel 0 runs 7.7-7.9 dB below its channel 1, and the converter
output was bit-identical to channel 0. A mic that duplicates its channels, like
the EMEET SmartCam, is unaffected.

Both measured devices reported `interleaved=false, format=f32`, and that is the
layout the regression test pins. A stereo device reporting some other layout was
not measured, so read those two fields in the line above before assuming this is
your problem. Quiet audio from a `1 ch` device is a different problem, and this
is not it.

You will see the line in a normal run once the mic is turned on. The daemon
defaults to `warn,chronicle=info`, so no `RUST_LOG` is needed:

```bash
export CHRONICLE_DATA_DIR="$HOME/chronicle-dev"
cd chronicle-daemon
cargo run --bin chronicle-daemon
```

The variable is required here. macOS refuses a daemon started from Terminal in
the App Group container. See Data location in the README.

The `cargo run` command does not exit on its own. The shell waits on `cargo`.
Press Ctrl-C once you have the line.

The bundled UI can't reach this daemon's socket, so turn the mic on from a
second shell. Send the hello first, on the same connection, or the daemon
closes it:

```bash
SECRET=$(cat "$HOME/chronicle-dev/ipc.secret")
printf '{"type":"hello","secret":"%s"}\n{"type":"set_mic_enabled","enabled":true}\n' "$SECRET" \
  | nc -U -w 1 "$HOME/chronicle-dev/ipc.sock"
```

This command never asks for mic access. The daemon uses the grant of the
terminal that launched it, so that terminal must already have access. Without
it, the log shows `mic gate: refused start` and none of the lines below.

Watch for one of three lines, not just the first. With no input device
connected, the log shows
`microphone not started: no input device is connected`. When `MicrophoneCapture::new`
fails there is no tap install at all — `ipc_handler.rs` logs
`microphone toggle failed: {reason}` instead. Waiting only for `tap installed`
in that case looks identical to "the log is missing" while the actual
explanation scrolls past. When the engine builds but doesn't start, both
`tap installed` and `microphone toggle failed: {reason}` appear.

A `default input device read failed` warning means the daemon couldn't tell
whether an input device exists. It tries to start the mic anyway.

If you do set `RUST_LOG`, it replaces the default filter wholesale rather than
adding to it, and that catches people out. `RUST_LOG=chronicle_audio=debug` is
**not** additive: `env_filter` returns false for any target no directive
matches, whatever its level, so a lone crate directive silences every *other*
crate — `chronicle_daemon`'s own log lines included. A fatal startup error
still prints to stderr. Lead with a level for everything else, as in
`RUST_LOG=warn,chronicle_audio=debug`. To see whisper.cpp's INFO lines, add
its target: `RUST_LOG=warn,chronicle=info,whisper_cpp=info`.

Four things to know before you trust what you read:

- **A second daemon on the same data directory will not start.** The daemon
  locks `chronicle.lock` in its data directory before it opens the database. A
  newcomer that finds the lock held exits with "another chronicle-daemon is
  already running". It exits *before* it opens the database or reaches the tap
  install. You get no line at all, not an error about the microphone. The
  running daemon is another dev daemon on the same `CHRONICLE_DATA_DIR`. The
  login agent uses the group container, so it has its own lock and does not
  block a dev daemon. The lock is per data directory, so a different data
  directory has its own lock and its own daemon.
- **The system log hides the device.** Under the agent, log lines go to the
  unified log with the microphone's name and UID replaced by `redacted`. Run
  the daemon by hand to see them.
- **Restart between devices.** `MicrophoneCapture` and its converter are built
  when the mic is turned on. Turning the mic off drops them. Pausing capture
  keeps them. Changing the default input while the mic is on leaves the
  converter built for the previous device. So does changing it while capture is
  paused with the mic on.
- **The line appears before capture starts.** The tap is installed when the mic
  is turned on. This happens just before the engine starts. Seeing this line
  shows the engine was built. It does not show that audio was recorded.

Cross-check the numbers against **Audio MIDI Setup** (`open -a "Audio MIDI
Setup"`), which shows each device's format. System Settings → Sound → Input only
tells you which device is selected.

## How to Modify

### Adding a new pipeline stage

1. Define a channel in `main.rs` (decide bounded size and lossy vs lossless)
2. Write the async loop function in `pipeline.rs` following the existing pattern
3. Spawn it with `tokio::spawn` in `main.rs`
4. Add shutdown handling (tasks exit when their input channel closes)

### Adding a new permission check

1. Add a status enum and FFI call in `permissions.rs`
2. Add a `--permission-status` arm for it. Decisions after boot then use a fresh read (ADR-022)
3. Add a `PermissionName` for it and a `helper_reader` arm, and have `permission_monitor` read it on each tick and send it on its own channel
4. Add its state to `PermissionsStats` in `crates/ipc`, and decode it in the UI's `Permissions`
5. Seed it in `boot_permissions_snapshot`, and add an event-loop arm in `main.rs` that stores each read in `permissions_snapshot`
6. Decide whether it gates capture. A gate belongs in `CaptureSupervisor`, never in an exit from `preflight()`

### Adding a new crate to the workspace

1. Create the crate under `crates/`
2. Add it to `chronicle-daemon/Cargo.toml` workspace members and dependencies
3. Wire it into `main.rs` and/or `pipeline.rs`

## Dependencies

### Workspace Crates

| Crate | Purpose | Key External Deps |
|-------|---------|-------------------|
| `chronicle-capture` | Screen capture via ScreenCaptureKit | `objc2-screen-capture-kit`, `objc2-app-kit`, `core-graphics` |
| `chronicle-audio` | Audio capture + Opus encoding | `objc2-avf-audio`, `objc2-audio-toolbox`, `objc2-core-audio`, `objc2-screen-capture-kit`, `opus`, `ogg` |
| `chronicle-storage` | SQLite + FTS5 storage engine | `rusqlite` (bundled), `r2d2` |
| `chronicle-ocr` | Text extraction via Vision framework | `objc2-vision` |
| `chronicle-transcription` | Local speech-to-text via whisper.cpp | `whisper-rs`, `opus`, `ogg`, `sha1` |
| `chronicle-ipc` | JSON requests and replies over a Unix socket | `serde`, `serde_json` |
| `chronicle-mcp` | The MCP helper an AI assistant starts | `rmcp`, `chrono-tz`, `tokio` |

The daemon binary depends on every crate above except `chronicle-mcp`. That
includes `chronicle-transcription`. `provisioning.rs` loads and calls it, and
`transcription-metal` is a default feature. `chronicle-mcp` is a program of its
own. At runtime the crates are independent of each other with three exceptions.
`chronicle-capture` depends on `chronicle-audio`. `chronicle-storage` and
`chronicle-mcp` each depend on `chronicle-ipc`. Test builds add two more edges.
`chronicle-transcription` takes `chronicle-audio` as a dev-dependency for
`OggOpusEncoder`. It takes `chronicle-storage` as one for `data_root`. So
`cargo test -p chronicle-transcription` builds both.

### What depends on the daemon

The Swift UI (`chronicle-ui`) communicates with the daemon over a Unix socket.
It does not depend on the daemon as a library. It talks to it over the IPC
protocol. It also runs the bundled daemon binary for a fresh permission read:
`chronicle-daemon --permission-status microphone` for the microphone and
`chronicle-daemon --permission-status screen-recording` for Screen Recording.

## Building

```bash
cd chronicle-daemon
cargo build            # debug
cargo build --release  # release
```

The repo-root `.cargo/config.toml` carries four things the binary needs:

- the `/usr/lib/swift` rpath, without which any binary touching
  ScreenCaptureKit crashes at launch with "no LC_RPATH's found"
- `CMAKE_POLICY_VERSION_MINIMUM=3.5`, without which the vendored Opus build in
  `audiopus_sys` fails to configure under CMake 4
- `MACOSX_DEPLOYMENT_TARGET=27.0`, so the binary and its C and C++ dependencies
  all target macOS 27
- `CMAKE_SYSTEM_NAME=Darwin`, which turns off whisper.cpp's host-CPU tuning so
  the binary runs on every Apple Silicon chip, M1 included

Cargo finds that file by walking up from the directory it is invoked in, so it
applies from the repo root, `chronicle-daemon/`, and anywhere below. Building
from the root with `--manifest-path chronicle-daemon/Cargo.toml` works too.

The CMake builds in `whisper-rs-sys` and `audiopus_sys` don't rerun when the
last two settings change. A checkout that built before they existed keeps
linking the old objects. Clear them once per profile:

```bash
cargo clean -p whisper-rs-sys -p audiopus_sys            # debug
cargo clean -p whisper-rs-sys -p audiopus_sys --release  # release
```

## Testing

### Unit tests

```bash
cd chronicle-daemon && cargo test --workspace
```

All crates have unit tests. No special setup needed for this command. The SOP
`test_command` runs the Swift tests after it.

### Integration tests

Capture and audio integration tests require real macOS permissions and are
marked `#[ignore]`. Run them with:

```bash
cd chronicle-daemon && cargo test --workspace -- --ignored
```

Grant Screen Recording and Microphone permissions to your terminal app first.
The real-model transcription tests also need `CHRONICLE_DATA_DIR` set to an
absolute path. Its `models/` directory must hold `ggml-base.bin`. macOS refuses a terminal
process inside the App Group container, so the default root does not work here.

Some tests need text from Vision. They are in `chronicle-ocr` and
`tests/ocr_worker.rs`, and they are `#[ignore]`d too. They need no
permissions. Vision fails on GitHub's hosted runners and in a macOS VM, so
they only run with `--ignored`. `extract_text_from_bytes_never_panics` still runs in CI. There it only
covers Vision's error path. The `ocr_loop` tests use a shell script as the
worker, so they need no Vision.

### Continuous integration

`.github/workflows/ci.yml` runs on every pull request and every push to `main`.
It uses GitHub's `xcode-27` macOS runner. The `rust` job runs
`cargo fmt --all --check`, then clippy and `cargo test --workspace`, both with
`--locked`. The `swift` job runs `swift build` and `swift test` with
`--only-use-versions-from-resolved-file`.

The `#[ignore]`d tests do not run in CI. Before you merge a PR, run them
locally with `cargo test --workspace -- --ignored`, as shown above. CHR-175
tracks running them on a self-hosted runner instead.

### Linting

```bash
cd chronicle-daemon && cargo clippy --workspace --all-targets -- -D warnings
```

The SOP gate runs workspace clippy with `--all-targets -- -D warnings`.
