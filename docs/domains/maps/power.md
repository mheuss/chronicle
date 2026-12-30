# Domain: power

**Status:** Decided 2026-09-16, revised 2026-09-21, revised 2026-10-05, revised 2026-11-21, revised 2026-11-29, revised 2026-12-24, revised 2026-12-30
**Owns:** Hearing the operating system report sleep, wake, a screen lock or an unlock, and saying so in one word. Also reading whether the Mac is on external power.
**Code:** `chronicle-daemon/src/power.rs`, `chronicle-daemon/src/session_lock.rs`

## Boundary

- inside: registering with IOKit and holding the kernel port that acks a sleep message — `chronicle-daemon/src/power.rs` — `spawn_power_observer`
- inside: the two-word vocabulary the rest of the daemon reacts to — `chronicle-daemon/src/power.rs` — `PowerEvent`
- inside: reading whether the Mac is on external power — `chronicle-daemon/src/power.rs` — `on_external_power`
- outside: deciding what waits for external power — `chronicle-daemon/src/pipeline/ocr_backfill.rs` — `external_power`
- outside: deciding what waits for external power — `chronicle-daemon/src/pipeline/backfill.rs` — `BackfillGate`
- inside: reading the screen lock state loginwindow publishes through notify(3) — `chronicle-daemon/src/session_lock.rs` — `read`
- inside: turning loginwindow's lock and unlock posts into a readable descriptor — `chronicle-daemon/src/session_lock.rs` — `SessionLockWatcher`
- outside: deciding what a sleep event means for recording — `chronicle-daemon/src/capture_supervisor.rs` — `mark_system_asleep`
- outside: deciding what a lock means for recording — `chronicle-daemon/src/capture_supervisor.rs` — `refresh_lock`
- outside: routing an event to whoever acts on it — `chronicle-daemon/src/main.rs` — `power_rx`
- outside: keeping the timeline correct across a gap the event describes — `chronicle-daemon/crates/audio/src/accumulator.rs` — `SegmentAccumulator`

**Placement test:** Does the file listen to the operating system for a power or screen-lock transition, or read its power source? Deciding what to do about one belongs to whoever is running at the time.
**Document comparison:** differs — no document describes this module. `docs/use-cases/pipeline.md` treats system sleep as an input to its reconcile pattern. That is the reaction rather than the observation. No ADR mentions sleep or wake. `docs/guides/chronicle-daemon.md` mentions both as event-loop inputs, and sleep as a time the permission monitor idles.

## Owned Files

- chronicle-daemon/src/power.rs
- chronicle-daemon/src/session_lock.rs

## Depends On

- None

## Depended On By

- pipeline — `chronicle-daemon/src/main.rs` — `spawn_power_observer`
- pipeline — `chronicle-daemon/src/pipeline/ocr_backfill.rs` — `on_external_power`
- pipeline — `chronicle-daemon/src/main.rs` — `on_external_power`
- capture — `chronicle-daemon/src/capture_supervisor.rs` — `LockReading`
- ipc — `chronicle-daemon/src/assist/protocol.rs` — `LockReading`
- pipeline — `chronicle-daemon/src/main.rs` — `SessionLockWatcher`

## Seams

- SEAM-power-event — pipeline — power names the transition and pipeline decides what it means. A two-variant `PowerEvent` is delivered fire-and-forget. `try_send` at `power.rs:185` logs at warn and discards its error. So an event is dropped, not queued, when the bounded `power_tx` channel in `main.rs` is full — owner: power — `chronicle-daemon/src/power.rs` — `PowerEvent`
- SEAM-lock-post — pipeline — a post only prompts a read of the lock state. `SessionLockWatcher::changed` drains every queued post. The event loop's lock arm then reads the state and reconciles only if the read is available and differs from the stored state. A missed lock post can't start capture while locked as long as the next read is available. An Unavailable read keeps the stored state, and boot treats an Unavailable read as unlocked. The 60 s re-read catches a missed unlock only while the screen is stored as locked — owner: power — `chronicle-daemon/src/session_lock.rs` — `SessionLockWatcher`

## How The Existing Documents Saw This

| Document | Said | Verdict |
|---|---|---|
| `docs/use-cases/pipeline.md` | Treats "pause, system sleep, etc." as changes to a desired state that a runtime state must reconcile against, and lists "race between pause and sleep events" among its indicators | accurate about the reaction; it describes what consumes `PowerEvent`, not what produces it |
| `docs/use-cases/INDEX.md` | Does not name `power`. Its only sleep reference is `audio-encoding`, for "sleep-gap detection" | stale by omission |
| `docs/guides/` | `chronicle-daemon.md` lists sleep, wake, lock and unlock among the event loop's inputs, and says the permission monitor idles while asleep or locked | accurate about the reaction; no guide describes the observation |
| `docs/decisions/` | Nothing — no ADR mentions power, sleep or wake | accurate, in that no decision was needed here |
| `chronicle-daemon/src/power.rs:136` | A code comment justifies fire-and-forget delivery by citing "`SegmentAccumulator` gap-detection (design §5.2)" | wrong — `design §5.2` does not exist in the corpus, and `SegmentAccumulator` has since moved to `audio`. Counted in CHR-36 |

## Offshoots Filed

- CHR-36 — a dangling `design §5.2` citation at `power.rs:136`; the existing issue already counts this file, so it was labeled rather than duplicated
