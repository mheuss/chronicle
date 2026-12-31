# Bugs and TODOs

Small findings deferred from review. Each one names the trigger or the
mutation that shows it.

## Domain-map checks

- **Falsify's mixed stray case doesn't prove the ignored path was dropped.**
  Review ledger row 5, branch `mrheuss/check8-skip-ignored`. The case "an
  unignored stray beside an ignored one" checks only that `extra/stray.rs` is
  reported. Mutation that survives: make check 8 filter only when every stray
  is ignored, for example by skipping the filter when check-ignore's output
  has fewer lines than the stray list. All the git cases still pass.
  `run_synth` has no "must not contain" option. Fix: add one, and assert that
  `scratch/probe.rs` is absent from that case's output.

- **Check 8 can drop a tracked stray after a case-only rename.** Review
  ledger row 17, branch `mrheuss/check8-skip-ignored`. Repro on a
  case-insensitive Mac volume, where git sets `core.ignorecase=true`:
  1. Commit `scratch/Probe.rs`, then add `scratch/` to `.gitignore`.
  2. Rename it with a plain `mv` to `scratch/probe.rs`. The index still says
     `Probe.rs`, and `git status` shows nothing.
  3. find reports `./scratch/probe.rs`. `git check-ignore` calls that
     spelling ignored, because it doesn't match the index entry.
  4. Check 8 passes locally. CI checks out `Probe.rs` and fails.
  CI still catches it, so the failure is local-pass, CI-fail. Possible fix:
  keep `git check-ignore` for each stray path, then put back any path that
  matches a tracked file case-insensitively (`git ls-files -z`, compared
  case-folded). A swap to `git ls-files -z -o -i --exclude-standard` alone
  doesn't work. It lists a nested checkout, such as one under
  `.claude/worktrees/`, as one directory entry, so the files inside it would
  no longer match and would be reported as strays (PR #95 review).

## Storage

- **Migration 008 has parts no test pins.** Review ledger row 4, branch
  `mrheuss/CHR-315-live-video-storage`. Each of these mutations of
  `008_live_video.sql` leaves every test green:
  - drop `WHERE ocr_still_path IS NOT NULL` from `idx_screenshots_ocr_still`
  - swap `idx_screenshots_path_time` to `(timestamp, image_path)`
  - remove `CHECK (ocr_skipped IN (0, 1))`
  - weaken the `NOT NULL` columns or the `path` primary key of `video_files`
  The column order backs the comment that the leading column serves every
  lookup by path. Fix: assert the index columns with `PRAGMA index_info`, and
  plan a `WHERE image_path = ?` lookup and a `video_files` insert in a test.

- **Migration 008 drops its old index without `IF EXISTS`.** Review ledger
  row 5, branch `mrheuss/CHR-315-live-video-storage`. A store whose
  `idx_screenshots_image_path` was removed by hand fails 008 and stays at
  version 7. Migration 002 creates the index on every real store, so this is
  a deliberate loud failure. Decide whether a hand-edited store should pass.

- **Storage accepts a skip mark that contradicts the row.** Review ledger
  row 11, branch `mrheuss/CHR-315-live-video-storage`. `screenshots::insert`
  stores `ocr_skipped: true` together with `ocr_text: Some(..)`, which reads
  as both skipped and completed with text. It also stores the mark on a still
  row (`media_offset_ms: None`), which then never gets OCR. `complete_ocr`
  still writes text to a skipped row. No caller writes these shapes yet. Fix,
  for the ticket that first writes skipped rows: refuse `ocr_skipped = 1 AND
  (media_offset_ms IS NULL OR ocr_text IS NOT NULL)` at insert.

## Playback timeline

- **The walk's `<=` edge rule is pinned only with 5 s of slack.** Review
  ledger row 9, branch `mrheuss/chr-227-daemon-range-api`. Mutation that
  survives: change `hi - end <= GAP_MS` to `<` in `walk_run` (or the matching
  `start - lo` line). Fix: add a case where a row ends exactly `GAP_MS` before
  the window edge and the next row starts at the edge. For example, use rows
  `[-30_000, 3_590_000)` and `[3_600_000, 3_630_000)` from `at = 0`. Add the
  mirror case on the lower edge.

- **The lookahead test builds a run the join rule would split.** Review
  ledger row 10, branch `mrheuss/chr-227-daemon-range-api`.
  `lookahead_excludes_a_row_that_crosses_planned_to` has a 15 s gap inside its
  hand-built `Run`. Fix: start its second row at 40_000, so the fixture is a
  run `joined_runs` could produce.

- **A few small timeline paths have no test.** Review ledger row 8, branch
  `mrheuss/chr-227-daemon-range-api`. `Source::from_column`, an error from
  `walk_run`'s `rows_in`, and a walk capped on one side only. Mutations that
  survive: return `None` for `"mic"` in `from_column`, or swap
  `start_capped` and `end_capped` in a one-sided case.

- **`Track.source` is never read.** Review ledger row 16, branch
  `mrheuss/chr-227-daemon-range-api`. Each `Track` is one source, and
  `window_levels` only iterates them, so the label is never consulted. Fix:
  drop the field and the `source` argument of the test helper `track`. Or read
  it in a per-source log line, if one is ever added.

- **The `synth` fixtures ship in the storage crate's public API.** Review
  ledger row 18, branch `mrheuss/chr-227-daemon-range-api`. The daemon's
  handler tests import them, and the crate has no `test-support` feature.
  Fix: gate `pub mod synth` behind `#[cfg(any(test, feature = "test-support"))]`
  and enable that feature from the daemon's dev-dependencies.

- **A row that covers part of a window has its level diluted.** Review ledger
  row 19, branch `mrheuss/chr-227-daemon-range-api`. `window_levels` takes the
  RMS over the whole second. So 200 ms of speech at -50 dBFS in an otherwise
  empty window measures about -57 dBFS. It reads `Silent`. It only affects row
  edges, since gaps of 10 s or less join a run. Fix if it shows up: take the
  RMS over the covered part only.

- **`Level::Uncovered`'s doc says "shorter than 1 s".** Review ledger row 21,
  branch `mrheuss/chr-227-daemon-range-api`. A window cut only by the run end
  still reads a full second of samples. Fix: "a quiet window cut short by the
  scan end or the run's end", as the `window_levels` doc says.

- **`place_track`'s sort has no unit test.** Review ledger row 23, branch
  `mrheuss/chr-227-daemon-range-api`. Mutation that survives: delete the
  `sort_by_key` in `place_track`. The range prepare passes its lookbehind row
  after the planned rows, so without the sort a range boundary would click.
  Only the Opus handoff test in the handler covers it. Fix: pass
  `[(b, …), (a_short, …)]` with `from = 1_000` and assert `out[0] == 0.0`.

- **The fade-in's adjacency check has no test.** Review ledger row 24, branch
  `mrheuss/chr-227-daemon-range-api`. Mutation that survives:
  `short_end == Some(row.start)` to `short_end.is_some()`. The effect is an
  extra fade-in after a gap. Fix: a short segment followed by a segment that
  starts later, asserting the follower's first sample is untouched.

- **The fade guards for very short decodes have no test.** Review ledger row
  25, branch `mrheuss/chr-227-daemon-range-api`. Mutation that survives:
  drop either `.min(samples.len())` in `place_track`. A decode under 96
  samples, such as a short final flush, would then panic. Fix: a 10-sample
  decode followed by an adjacent segment.

- **The clamp test can't tell a clamp from a saturating cast.** Review ledger
  row 26, branch `mrheuss/chr-227-daemon-range-api`. `f32 as i16` saturates,
  so `+1.8` writes 32767 either way. Fix: add a `-1.8` case, which writes
  -32767 with the clamp and -32768 without it.

- **`FADE_SAMPLES` is the literal 96.** Review ledger row 27, branch
  `mrheuss/chr-227-daemon-range-api`. Fix: `2 * SAMPLES_PER_MS as usize`, so
  the "2 ms" doc stays true if the rate changes.

- **`place_track` copies each whole decode.** Review ledger row 28, branch
  `mrheuss/chr-227-daemon-range-api`. About 5.8 MB per 30 s segment, a few per
  range. Fix if it shows in a profile: copy only the clipped, in-buffer part.

- **A range miss copies decoded audio more than it needs to.** Review ledger
  row 53, branch `mrheuss/chr-227-daemon-range-api`. `tracks_of` clones each
  decoded sample vector before `place_track` copies it again. A miss then holds
  about twice the decoded audio. It fits ADR-026's time budget. Fix if a
  profile shows it: pass references into `tracks_of`.

- **A range miss decodes the scan's first rows twice.** Review ledger row 84,
  branch `mrheuss/chr-227-daemon-range-api`. Range prep decodes `[from,
  planned_to + SILENCE_MS)`. The resume scan then starts at `to` and decodes
  its first chunk again. That is about 8 rows on the worst-case timing test, or
  roughly 150 to 250 ms. A hit skips range prep. The worst case still lands
  about 250 ms under the 1.5 s target. Fix if that headroom shrinks: hand range
  prep's decoded rows to the scan.

- **A range-prepare warning says slightly the wrong thing.** Review ledger
  row 63, branch `mrheuss/chr-227-daemon-range-api`. The lookbehind warn reads
  "segment {id} fades in unseen", but the failed segment is the one before the
  range. Its failure only means the range's first segment faded in without it.
  Suggested text: "segment {id} before the range failed to decode, so the
  fade-in skipped it".

- **Nothing pins that the range bounds check runs before the exclusion
  wait.** Review ledger row 72, branch `mrheuss/chr-227-daemon-range-api`.
  Mutation that survives: move the `CLOCK_MS` check below
  `wait_for_ui_exclusion()` in the `PreparePlaybackRange` arm. A bad request
  would then ask for a refresh and wait up to 500 ms. Fix: with a refresh
  pending and no runner, assert an out-of-clock request returns in under
  100 ms.

- **`write_tone` repeats `write_samples`.** Review ledger row 73, branch
  `mrheuss/chr-227-daemon-range-api`. Both test helpers in `ipc_handler.rs`
  create the folder and run the encoder. Fix: build the tone's samples and
  call `write_samples`.

- **Rows the stop queries filter are skipped without a log line.** Review
  ledger row 132, branch `mrheuss/chr-227-daemon-range-api`. `stop_after` and
  the growth check in `stop_after_run` filter invalid rows in SQL and never
  call `log_invalid_row`. Repro: no run at `from`, an empty row 2 h later, and
  a valid row 3 h later. The `Gap` skips the empty row with no debug line. No
  audio is lost. Fix if it matters: select the skipped ids and log them.

## UI tests

- **`runHelperGivesUpAtTheTimeout` can't tell whether the child was killed.**
  Review ledger row 24, branch `mrheuss/chr-211-socket-test-waits`. Mutation
  that survives: delete `kill(process.processIdentifier, SIGKILL)` in
  `MicrophonePermission.runHelper`. The call still returns nil at the 0.1 s
  timeout, and the test passes while a `/bin/sleep 30` runs on. The gap
  predates that branch. Fix: run `sh -c 'echo $$ > <file>; exec sleep 30'`,
  so the pid in the file is the child's. Then wait with `waitUntil` for
  `kill(pid, 0)` to fail with `ESRCH`. Don't check once right after
  `runHelper` returns: a killed child stays a zombie until `Process` reaps it,
  and `kill(pid, 0)` still succeeds on a zombie.

## UI playback client

- **`preparePlaybackRange` repeats the Duration-to-ms math.** Review ledger row
  4, branch `mrheuss/chr-228-ui-continuous-player`. The `took_ms` line in
  `DaemonConnection.preparePlaybackRange` copies the conversion in
  `remainingMillis(until:)`. Fix: one small helper both call.

- **An unknown stop kind fails the whole range reply.** Review ledger row 5,
  branch `mrheuss/chr-228-ui-continuous-player`. `PlaybackStopKind` has no
  fallback case. A daemon that adds a fourth kind turns the reply into
  `malformedResponse`, and the range is lost with it. The UI and daemon ship in
  one bundle today. Fix if they ever ship apart: degrade an unknown kind, as
  ipc-compat's "Wire Enums Degrade Unknown Values Instead of Throwing" does.

- **No test pins the position after an advance.** Review ledger row 28, branch
  `mrheuss/chr-228-ui-continuous-player`. `itemEnded` takes the new item's
  `from_ms`. The harness ranges touch, so `ended.range.toMs` gives the same
  number. Mutation that survives: set `positionMs = ended.range.toMs`. Fix:
  queue a next range that starts 5 s after the current one ends, and assert
  `positionMs == next.fromMs` right after `.ended`.

- **A queued re-fetch assumes a two-item queue.** Review ledger row 30, branch
  `mrheuss/chr-228-ui-continuous-player`. `queuedItemFailed(at:)` asks again
  from `items[0].range.toMs` and appends. That is right only while
  `prefetchIfDue` keeps the queue at two items. Fix if that limit changes: ask
  from `items[index - 1].range.toMs` and insert at `index`.

- **No test for a queued retry coming back.** Review ledger row 31, branch
  `mrheuss/chr-228-ui-continuous-player`. Mutation that survives: set
  `lastFailureAtMs = Int64.max - 1000` in `queuedItemFailed`. Fix: fail a
  queued item and end the current one. Send `.progressed(1.0)` on the
  re-fetched item. Then fail the next queued item and expect another ask.

- **Two end re-ask cases have no test.** Review ledger row 43, branch
  `mrheuss/chr-228-ui-continuous-player`. Both work by trace. One: a re-ask
  reply that brings a range plus its own end stop. That new held stop should
  get its own re-ask when the range ends. Two: on the late path, an end stop
  arrives after the last item ended. If its re-ask also ends, the notice should
  show with no third ask. Fix: one test for each in `PlaybackControllerTests`.

- **VoiceOver doesn't announce a stop notice.** Review ledger row 59, branch
  `mrheuss/chr-228-ui-continuous-player`. When playback stops at a gap, silence
  or end, the notice row appears. VoiceOver says nothing until focus moves
  there. Fix: post an accessibility announcement with `StopNotice.text(kind)`
  when the player's state becomes `.stopped`.
