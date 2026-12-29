# 10 · Restore the desktop warnings-as-errors build

**P1 · Reproduced at the research revision.** The [public job](https://github.com/Marcuss2/harutal/actions/runs/52416179132) stopped at Clippy. A separate local workspace run with Rust 1.100.1 produced two desktop diagnostics. The public job establishes the failing stage, not the exact local diagnostics.

## Reproduce and resolve

1. Record the current Rust and Clippy versions. Run the exact lint command below on a configured Linux build machine. Distinguish missing system packages from source diagnostics and check whether either finding already landed.
2. Inspect [the tooltip match](../crates/harutal-app/src/paradox_tooltip.rs#L699-L706) for `clippy::collapsible_match`. Preserve the immediate-mode UI behavior: show Stop only in the correct state, draw it once per frame, and emit the action only on click. Check the non-click and no-action arms.
3. Inspect [retry-delay formatting](../crates/harutal-app/src/timeline/raw.rs#L186-L195) for `clippy::manual_is_multiple_of`. Preserve the millisecond, whole-second and fractional-second branches. Exercise 0, 999, 1,000, 1,500 and 2,000 ms.

```sh
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo test -p harutal-app --locked
```

## Done when

The two diagnostics are absent without suppressing lints, focused tests and UI checks preserve behavior, and the workspace lint result is reported. If other failures remain, identify them separately. Verify the next public run rather than inferring it from a local subset.

**Parallel Harutal sessions:** [coordinate first](README.md#parallel-harutal-sessions). Own only the two desktop locations and focused tests. Can run alongside 11 and 12. Avoid unrelated formatting changes to GUI files owned by other sessions.
