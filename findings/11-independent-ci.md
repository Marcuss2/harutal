# 11 · Keep behavioral CI visible when lint fails

**P1 · Confirmed pipeline dependency.** A red check currently hides the answer to a different question: did the tests pass?

## Evidence

The [CI workflow](../.github/workflows/ci.yml#L11-L46) schedules formatting, Clippy, tests and docs as sequential steps in one Rust job. In the [recorded run](https://github.com/Marcuss2/harutal/actions/runs/52416179132), Clippy failed and the Test and Doc steps were skipped. Supply-chain checks ran separately. The [milestone sign-off](../docs/plans/milestone-6-dogfood-and-hardening.md#L58-L74) describes a different revision. Neither a skipped suite nor an earlier green gate tells us whether the current behavior is sound.

## Work and acceptance

1. Inspect Linux build prerequisites, worker availability, caching and required check names before changing the workflow. Preserve permissions, lockfile enforcement and the existing supply-chain gate. Do not rely on artifacts from a lint job that may fail.
2. Give tests a result independent of formatting and Clippy. Decide between separate jobs and explicit failure-aware conditions; avoid doing expensive work after cancellation or failed setup. Keep failures blocking. Preserve coverage of docs and keep required status names compatible or describe migration.
3. Validate workflow syntax and the status matrix for lint-only failure, test-only failure, successful checks, setup failure and cancellation. Demonstrate that lint failure can coexist with a completed test result without publishing an intentionally broken change to main. Record runner-time and duplicated-build tradeoffs.

This task changes scheduling, not application code. A passing lint fix alone does not close it.

**Parallel Harutal sessions:** [coordinate first](README.md#parallel-harutal-sessions). Own the workflow file. Run alongside 10. Agree with 12 on how to build the worker and integrate any custom-target check here, so only one session edits CI.
