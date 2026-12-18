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

## Onboarding

- **`turnOnMic()` can show the onboarding window early during a new wait.**
  Review ledger row 38, branch
  `mrheuss/chr-186-onboarding-mic-step-keyboard-focus-lands-on`.
  `OnboardingWindowController.turnOnMic()` presents when `isOpen` is true, and
  `model.stop()` doesn't cancel it. Say a turn-on is in flight when the user
  closes the window, and a resume then starts a new wait at the mic step. When
  the turn-on returns, it presents during that wait, so the window shows
  before the mic step is ready. The wait presents again later, which only
  brings the window forward. The race is narrow and the cost is one early
  show. Fix: present in `turnOnMic()` only when `pendingOpen == nil`.
