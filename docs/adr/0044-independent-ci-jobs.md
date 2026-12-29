# ADR-0044: Independent CI jobs for lint, tests, and docs

- **Status:** Accepted
- **Date:** 2026-12-29
- **Deciders:** Harutal maintainers
- **Related:** [findings/11-independent-ci.md](../../findings/11-independent-ci.md), [milestone-6-dogfood-and-hardening.md](../plans/milestone-6-dogfood-and-hardening.md), [agent-handbook.md](../agent-handbook.md)

## Context

CI scheduled formatting, Clippy, tests, and rustdoc as sequential steps in one `rust` job. In GitHub run `52416179132`, Clippy failed and the `Test` and `Doc` steps were skipped, so a red check hid whether the test suite passed. The workflow only exposed the check names `rust` and `supply-chain`; at the time of this decision `main` had no branch-protection rules or repository rulesets, so there were no required check names to migrate.

The Rust jobs need the Linux display and desktop-integration development packages (`libxkbcommon`, Wayland, XCB, GL, `libdbus-1`, `fontconfig`, `pkg-config`) because the workspace includes `harutal-app`: the keyring secret-service stack builds `libdbus-sys`, and `fontdb`'s fontconfig feature builds `yeslogic-fontconfig-sys`. A first run of the split workflow exposed that `libdbus-1-dev` was missing from CI and stopped `lint`, `test`, and `doc` at the same dependency build. Agent integration tests also need the built Monty worker binary (`harutal-monty-worker`) at `target/debug/harutal-monty-worker`; the default Cargo layout already produces it, and an explicit `cargo build -p harutal-runtime --locked` makes that prerequisite visible before tests start. Lockfile enforcement (`--locked`), `contents: read` permissions, the separate `supply-chain` `cargo deny` gate, and rustdoc coverage must stay intact.

## Decision

Split the Rust work into independent `lint`, `test`, and `doc` jobs that each perform their own checkout, Linux dependency install, toolchain setup, and `Swatinem/rust-cache` restore. No job consumes build artifacts from another job, so a lint failure cannot prevent tests from running.

- `lint`: `cargo fmt --all --check` and `cargo clippy --workspace --all-targets --locked -- -D warnings`.
- `test`: `cargo build -p harutal-runtime --locked`, then `cargo test --workspace --locked --no-fail-fast`.
- `doc`: `RUSTDOCFLAGS=-D warnings cargo doc --workspace --no-deps --locked`.
- `rust`: a lightweight aggregate job with `needs: [lint, test, doc]` and `if: ${{ !cancelled() }}` that asserts all three results are `success`. It keeps the existing `rust` check name compatible for any future required-check configuration and fails if any dependency failed or was skipped.
- `supply-chain`: unchanged, still runs `EmbarkStudios/cargo-deny-action@v2` with `command: check` and `arguments: --all-features`.

Every job keeps default success gating for its own setup and check steps, so a failed setup stops expensive work in that job. Cancellation cancels the independent jobs and skips the aggregate gate rather than running an `always()` job. Failures remain blocking because each job is red and the `rust` aggregate is red whenever any of its dependencies is not successful.

### Status matrix

| Scenario | `lint` | `test` | `doc` | `rust` aggregate | `supply-chain` | Workflow |
|---|---|---|---|---|---|---|
| Successful checks | success | success | success | success | success | success |
| Lint-only failure (fmt/Clippy) | failure | success | success | failure | success | failure |
| Test-only failure | success | failure | success | failure | success | failure |
| Doc-only failure | success | success | failure | failure | success | failure |
| Setup failure in one job (e.g. apt/checkout) | failure (later steps skipped) | success | success | failure | success | failure |
| Cancellation | cancelled | cancelled | cancelled | skipped | cancelled | cancelled |

The lint-only row is the behavior this decision fixes: `test` still completes with a visible success/failure result while `rust` and the workflow stay red.

### Runner-time and duplicated-build tradeoff

Separate jobs duplicate setup and dependency compilation. In recorded run `52416179132`, setup cost about 24 seconds per job (checkout ~2 s, apt ~9 s, toolchain ~10 s, cache restore ~3 s). `rust-cache` keys caches by job id, so `lint`, `test`, and `doc` keep separate dependency caches and may compile dependencies up to three times per workflow run, increasing total runner minutes and cache storage. In exchange, checks run in parallel (lower wall-clock time on a passing run), each check has an independently visible status, and no job depends on artifacts from a job that may fail. Sharing a build-artifact job or uploading/downloading `target/` was rejected: artifact size and coupling would make a setup or lint failure block behavioral results.

## Consequences

- A lint failure no longer hides whether tests or docs pass; all three checks report independently.
- The existing `rust` and `supply-chain` check names remain available; no branch-protection migration is required if they are later made required.
- CI consumes more total runner minutes and cache space than the single sequential job, and setup failures are repeated per job.
- Adding another independent check means adding a job and including it in the `rust` aggregate gate.

## Alternatives considered

| Alternative | Why not chosen |
|---|---|
| Keep one `rust` job and put `if: ${{ !cancelled() && steps.setup.outcome == 'success' }}` on `Test` and `Doc` | Avoids duplicated builds, but the PR check list still shows only one red `rust` check; behavioral results are buried in logs and steps run sequentially. |
| Separate jobs without a `rust` aggregate | Simpler graph, but removes the existing `rust` check name and would require branch-protection migration if it is later required. |
| Upload `target/` artifacts from `lint` or a build job for `test`/`doc` | Violates the rule not to rely on artifacts from a lint job that may fail and adds large artifact transfer/coupling. |
| Use `if: always()` on `Test`/`Doc` inside one job | Runs expensive work after cancellation or failed setup, which the workflow must not do. |

## Validation

- `actionlint` 1.7.12 accepts `.github/workflows/ci.yml`.
- The status matrix above was checked against GitHub Actions job/step semantics and the workflow's `needs`, `if`, and default success-gating conditions.
- GitHub run `52516399981` (commit `28f04a4`) exercised the split on `main`: `lint` failed and the `test` and `doc` jobs still ran instead of being skipped. That run exposed the missing `libdbus-1-dev` prerequisite, fixed in commit `3f749f5`.
- GitHub run `52517597051` (commit `3f749f5`) completed `lint`, `doc`, and `supply-chain` successfully and reported `test` independently: the test step completed with one failing `harutal-app` unit test, and the `rust` aggregate failed as required. No intentionally broken change was published to `main`.
