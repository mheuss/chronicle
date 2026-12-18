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
