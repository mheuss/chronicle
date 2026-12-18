# Bugs and TODOs

Small findings deferred from review. Each one names the trigger or the
mutation that shows it.

## Domain-map checks

- **Check 8 drops every stray when REPO_ROOT sits inside a parent repo that
  ignores it.** Review ledger row 4, branch `mrheuss/check8-skip-ignored`.
  The ignored-path filter runs when REPO_ROOT is anywhere inside a git work
  tree. It doesn't check that REPO_ROOT is the work tree's top. Trigger: run
  falsify.sh with TMPDIR pointing into an ignored directory of a repo, such as
  a `.sop-tmp/` holding a `*` ignore file. The fixtures then sit in an ignored
  path, every stray is filtered out, and the two non-git stray cases report
  DID NOT BITE. Real runs use `REPO_ROOT=.` at the repo top, so today nothing
  hits it. Fix: run the filter only when `git rev-parse --show-toplevel`
  equals REPO_ROOT.

- **Falsify's mixed stray case doesn't prove the ignored path was dropped.**
  Review ledger row 5, branch `mrheuss/check8-skip-ignored`. The case "an
  unignored stray beside an ignored one" checks only that `extra/stray.rs` is
  reported. Mutation that survives: make check 8 filter only when every stray
  is ignored, for example by skipping the filter when check-ignore's output
  has fewer lines than the stray list. All three git cases still pass.
  `run_synth` has no "must not contain" option. Fix: add one, and assert that
  `scratch/probe.rs` is absent from that case's output.

- **Two environment variables still reach falsify's git fixture.** Review
  ledger row 11, branch `mrheuss/check8-skip-ignored`. `run_synth_git` shuts
  out the user's git config files and ignore files, but not
  `GIT_CONFIG_PARAMETERS` or `GIT_TEMPLATE_DIR`. Trigger: run falsify.sh with
  `GIT_CONFIG_PARAMETERS="'core.excludesfile'='<file holding extra/>'"`, as
  `git -c` sets it. Or run it with `GIT_TEMPLATE_DIR` pointing at a template
  whose `info/exclude` holds `extra/`. Either way, "an unignored stray beside
  an ignored one" and "a stray in a git repo that ignores nothing" report DID
  NOT BITE. The failure is loud, and CI sets neither. Fix: add
  `GIT_CONFIG_PARAMETERS= GIT_TEMPLATE_DIR=` to the wrapper's prefix.
