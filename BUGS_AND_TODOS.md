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
  CI still catches it, so the failure is local-pass, CI-fail. Fix: build the
  ignored set from `git ls-files -z -o -i --exclude-standard`, limited to the
  stray paths with `--literal-pathspecs`. It leaves out tracked files under
  any spelling. Its paths have no leading `./`, so normalize before comparing.
  Related, unproven: with `GIT_DIR` exported and no `GIT_WORK_TREE`, git
  treats the current directory as the checkout's top. The filter would then
  apply another repo's ignore rules to a tree that is not a checkout. No
  hook or `rebase --exec` run was seen to set it. The same rework could
  clear `GIT_DIR`, `GIT_WORK_TREE` and `GIT_INDEX_FILE` before calling git.
