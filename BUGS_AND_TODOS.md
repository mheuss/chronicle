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

## Playback timeline

- **The walk's `<=` edge rule is pinned only with 5 s of slack.** Review
  ledger row 9, branch `mrheuss/chr-227-daemon-range-api`. Mutation that
  survives: change `hi - end <= GAP_MS` to `<` in `walk_run` (or the matching
  `start - lo` line). Fix: add a case where a row ends exactly `GAP_MS` before
  the window edge and the next row starts at the edge, such as rows
  `[-30_000, 3_590_000)` and `[3_600_000, 3_630_000)` from `at = 0`, with the
  mirror case below.

- **The lookahead test builds a run the join rule would split.** Review
  ledger row 10, branch `mrheuss/chr-227-daemon-range-api`.
  `lookahead_excludes_a_row_that_crosses_planned_to` has a 15 s gap inside its
  hand-built `Run`. Fix: start its second row at 40_000, so the fixture is a
  run `joined_runs` could produce.

- **`joined_runs` trusts `start <= end`.** Review ledger row 6, branch
  `mrheuss/chr-227-daemon-range-api`. `audio_segments` has no CHECK that
  `end_timestamp >= start_timestamp`. A zero-length row past a run's end
  stretches the run by up to 10 s, so a later row can join across a gap of up
  to 20 s. Capture never writes such a row. Fix if one ever appears: skip rows
  with `end <= start` in `joined_runs`.

- **A few small timeline paths have no test.** Review ledger row 8, branch
  `mrheuss/chr-227-daemon-range-api`. `Source::from_column`, an error from
  `walk_run`'s `rows_in`, and a walk capped on one side only. Mutations that
  survive: return `None` for `"mic"` in `from_column`, or swap
  `start_capped` and `end_capped` in a one-sided case.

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
