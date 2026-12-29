# 12 · Make integration tests independent of Cargo’s target directory

**P1 · Reproduced build-layout failure.** On a clean Linux build the non-GUI suites failed to locate the Monty worker when Cargo wrote artifacts outside the repository. With the default layout the same revision produced 919 passes, zero failures and seven ignored tests. Do not count the missing-worker failures as agent regressions.

## Evidence

The [shared fixture](../crates/harutal-agent/tests/common/mod.rs#L180-L191) joins the manifest directory to a fixed debug target path. [M3](../crates/harutal-agent/tests/m3_integration.rs#L49-L58) considers an override; [behavioral tests](../crates/harutal-agent/tests/behavioral_cd.rs#L2522) and [recovery coverage](../crates/harutal-agent/tests/behavioral_missing_ce.rs#L1077) contain other lookups. A stale local default binary can mask the failure.

## Work and acceptance

Use a clean worktree with no pre-existing worker. With normal build prerequisites installed, run the following in one shell, then compare with a separate default-layout checkout:

```sh
export CARGO_TARGET_DIR="$(mktemp -d)"
cargo build -p harutal-runtime --locked
cargo test --workspace --exclude harutal-app --locked --no-fail-fast
```

1. Inventory all test helpers that select a worker. Centralize resolution for integration tests, including any documented explicit override. Confirm which binary Cargo actually builds; a binary environment variable from another package is not guaranteed.
2. Require both layouts to execute the intended worker. Test a path containing spaces, an invalid explicit override and a stale default binary. Give a clear setup error if the requested worker is missing. Document supported profiles rather than silently using debug for release tests.
3. Report exact commands and pass/ignore counts. Keep production worker discovery separate. No copying binaries into a shared checkout or depending on another session’s target directory.

**Parallel Harutal sessions:** [coordinate first](README.md#parallel-harutal-sessions). Own agent test helpers only. Give 11 the verified CI command. Coordinate shared fixtures with 06/07/09/17; use isolated build directories.
