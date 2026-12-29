# Code-mode batching: matched experiment protocol and deterministic harness

> **Date:** 2026-12-29
> **Status:** Research protocol, test-only deterministic harness, and one approved live trial (2026-12-29, N = 1 per cell). The live trial found no quality difference and no prompt/runtime change is proposed.
> **Finding:** [15 · Measure whether batching host calls improves coding outcomes](../../findings/15-code-mode-batching.md)
> **Harness:** [`crates/harutal-agent/tests/code_mode_batching.rs`](../../crates/harutal-agent/tests/code_mode_batching.rs)

## Question and decision boundary

One Python program can make several host tool calls between model requests, and the Harutal harness prompt encourages batching independent calls. That does not prove better coding outcomes, concurrent host execution, or lower total cost: nested host calls are serialized by the runtime ([`m3_integration.rs`](../../crates/harutal-agent/tests/m3_integration.rs)), and batching can trade fewer model round trips for larger programs and larger tool outputs.

This experiment tests **batching versus one-host-call-per-program**, not Python versus JSON tool calling. It must not add a second production execution surface, a public CLI, or a native tool mode. Live trials require explicit approval and a budget; without them the deliverable is the deterministic harness and this protocol, with no efficacy claim. Coordinate task/scoring choices with findings 14, 18, and 20 and do not change runtime scheduling while measuring it. Pin the tested revision.

## Deterministic harness

Run:

```sh
cargo test -p harutal-agent --test code_mode_batching
```

The harness uses the shared Wave 0 environment (`tests/common/mod.rs`): a fresh temporary XDG root and workspace per run, the real session actor, append-only store, generated SDK, persistent Monty worker, and a strict loopback mock provider. It is test-only code; production behavior and configuration are unchanged.

### Conditions

Both arms use the same model/provider settings, SDK, worker persistence, authority (`workspace-write`), initial checkout, response mode (`responses` + `stateless`), context strategy (default block-aware SelfCompact thresholds and rubric), and task budget (`max_steps_per_turn`, `output_limit_tokens`, `max_retries = 0`). The only intended difference is the configured agent system prompt:

- **`ordinary_batching`** — the default agent prompt (`DEFAULT_SYSTEM_PROMPT`), with the fixed harness instructions that encourage batching.
- **`one_host_call_per_program`** — the same prompt plus this explicit control instruction:

  > Evaluation control instruction: call at most one host tool (`tools.*`) per Python program. If a task needs several host calls, use one `run_code` program for each host call. Do not batch host calls in one program.

### Tasks and hidden tests

Each task starts from an isolated initial tree. Hidden tests are compiled into the test binary, outside the agent workspace, and inspect the final tree (and for the repair task run the build script) only after the session closes.

| Task | Complexity | Prompt (abridged) | Hidden test |
|---|---|---|---|
| `one_line_edit` | single-step | Change `answer()` in `src/lib.rs` from `41` to `42`. | Exact `src/lib.rs` content and exact file set. |
| `search_filter` | single-step | Search `src/` for `TODO:` lines and write sorted `path:line:text` to `report.txt`. | Exact `report.txt` content and exact file set. |
| `multi_file_migration` | multi-step | Rename `LEGACY_LIMIT` to `MAX_ITEMS` in every file under `src/`, including comments and strings. | Exact contents of all three files and exact file set. |
| `failed_build_repair` | multi-step | Fix `src/lib.rs` so `sh build.sh` succeeds. | Exact files plus running `sh build.sh` outside the agent workspace. |

The repair fixture deliberately includes a completed `fs.edit` followed by a Python program error (`1 / 0`) in both arms. The hidden test requires the edit to persist and the later build to succeed, verifying that a failed program does not imply rollback. Its scripted shell calls also exercise approval accounting (two `shell.exec` approvals per repair run).

### Scripted fixture behavior

The deterministic provider returns fixed scripted `run_code` programs per task and condition: the ordinary arm batches independent reads/edits/greps into one program, while the control arm uses one program per host call. Usage values in the scripted SSE responses are synthetic fixed numbers. Therefore the deterministic suite verifies:

- both conditions run against identical checkouts and fixed settings;
- the control prompt carries the control instruction and the ordinary prompt does not;
- the generated SDK digest is identical across arms;
- metric extraction from the session log is correct;
- control compliance (`<= 1` nested host call per program) is measured and violations are reported;
- hidden-test failures and compliance violations are counted in denominators, not silently excluded;
- paired outcomes, single-step/multi-step aggregates, token totals, and cost-per-success arithmetic are reported;
- the post-edit program error leaves the edit in the final tree.

It does **not** measure model adherence or task efficacy: the scripts are fixtures, not model behavior.

## Report schema and metric definitions

`ExperimentReport` serializes to JSON with `manifest`, `runs`, `aggregates`, `pairs`, and `paired_counts`. Each `RunReport` contains `task_id`, `complexity`, `condition`, `success` (hidden tests pass **and** turn ended `complete`), `hidden_failures`, `turn_end_reason`, prompt/SDK digests, `control_instruction_present`, `initial_tree_sha256`, fixed `settings`, `compliance`, and `metrics`.

| Report field | Definition |
|---|---|
| `model_round_trips` | Count of `request/header` events (one per provider request; retries are separate). |
| `outer_run_code_calls` / `programs` | Count of outer `run_code` tool calls / `program/start` events. |
| `nested_host_calls` | Count of nested `tool/call` events with a host-tool payload. |
| `max_host_calls_per_program` | Largest nested host-call count for any single `program/start` call id. |
| `programs_over_one_host_call` | Programs with more than one nested host call. |
| `compliance.compliant` | `true`/`false` for the control arm (no program over one host call); `null` for the ordinary arm, which has no single-call requirement. `violations` names offending program call ids. |
| `python_source_chars` / `python_tokens_est` | Exact Unicode chars of `program/start.code`, and the repository's approximate 4-chars-per-token estimate summed per program (`ceil(chars / 4)`). Provider usage remains authoritative for billing tokens. |
| `provider_input_tokens` / `provider_output_tokens` / `provider_cached_input_tokens` | Sum of provider-reported `usage` events. |
| `bytes_returned_to_model` | UTF-8 bytes of outer `tool/result` text returned to the model: `RunCode.text`, or the rendered `tool_error_content` for errors. Excludes runtime notices and history resend. |
| `provider_request_bytes` | Sum of captured HTTP request body bytes, exposing stateless full-history retransmission. |
| `approvals_requested` / `approvals_decided` | Counts of approval events. |
| `retries` / `request_failures` | Counts of `request/retry` / `request/failed` events. |
| `worker_resets` | Count of `runtime/reset` events. |
| `program_failures` / `program_errors_after_completed_edit` | Non-`Ok` `program/end` outcomes; subset where the program had a successful `fs.edit` result before ending in `Error`. |
| `latency_ms` | Wall-clock duration from sending the user message through approval waits to turn settlement. |
| `cost_micros` | Optional cost from a supplied `PriceTable` (micro-USD per million input/output/cached tokens); `null` when no price table is supplied. Production has no pricing table, so live trials must supply an approved price table or report token totals only. |

Aggregates are split by condition and complexity (`single_step` vs `multi_step`) and report run/success/failure counts, compliance violations, metric totals, `tokens_per_success`, and `cost_micros_per_success`. Paired rows compare each task across arms with outcomes `both_pass`, `both_fail`, `control_regression` (ordinary passes, control fails), and `control_gain` (ordinary fails, control passes); `paired_counts` totals them. Failed runs stay in all denominators.

## Live trial protocol (opt-in, explicit approval required)

1. **Pin the revision and record provenance.** Record the Git commit, build the owned Monty worker, and fix provider, base URL, model, protocol (`responses`), response state, permission mode, context strategy, max steps, output limit, retry policy, and task budget. Do not edit runtime scheduling while measuring.
2. **Use the same fixtures and hidden tests.** Copy the initial fixture per task into a fresh disposable workspace; keep hidden tests/scorer outside the agent workspace; create a fresh session and XDG root per run; never let one task's state leak into another. Rotate task order.
3. **Run both arms per task.** The only configured difference is the agent system prompt (ordinary default versus the control instruction above). Use the same user prompt and budget. No scripted responses: the real provider produces model turns. Repeat runs as budget allows and record seeds/temperature/provider defaults; count cancelled, failed, and non-compliant runs.
4. **Collect the report from real traces.** Compute the same fields from the session log and captured provider usage. Use the same hidden tests outside the workspace after the session ends. Include every run in the report; do not drop failures or compliance violations. Keep deterministic fixture results separate from live results.
5. **Analyze without over-claiming.** Report paired successes/regressions and all metrics separately for single-step and multi-step tasks, including null/negative/unstable results. Because host calls serialize, do not attribute gains to concurrency; if gains appear only alongside fewer bytes returned or fewer round trips, attribute them to those reductions. Report cost per successful patch using an approved price table or exact token totals.
6. **Stop at evidence.** A measurement alone does not change the harness prompt or runtime. Any production prompt/runtime change follows the owning design/ADR process; a live trial requires explicit approval and a budget.


## Live trial run (2026-12-29, approved, N = 1 per cell)

The user approved one live trial with a fixed budget of eight turns (four tasks x two arms x one
run). The full machine-readable report is
[`code-mode-batching-live-2026-12-29.json`](code-mode-batching-live-2026-12-29.json); the run was
started with `cargo test -p harutal-agent --test code_mode_batching -- --ignored --nocapture`
using the opt-in `live_matched_batching_trial` test and the user's existing Harutal configuration
and OS-keychain credential (`credential:fireworks-nexus`; no secret is recorded in the report).

**Fixed settings (identical in both arms).** Baseline commit `48224ed9`; provider
`fireworks-nexus` (`https://api.fireworks.ai/inference/v1`); model
`accounts/fireworks/models/deepseek-v4p1-flash-1214`; `responses` protocol, `stateless` response
state; `reasoning = high`; permission mode `workspace-write` with each approval auto-decided
`Once` (approvals counted); `max_steps_per_turn = 12`; `output_limit_tokens = 8192`;
`max_retries = 1`; request timeout 120 s; one run per task and arm. Each run used a fresh
temporary XDG root, workspace, session log, and Monty worker; the only configured difference
between arms was the agent system prompt (ordinary default versus the one-host-call control
instruction above). No price table was supplied, so `cost_micros` is `null` and only exact
provider token totals are reported.

### Per-run results

| Task | Complexity | Arm | Success | Round trips | Programs | Nested | Max/program | Input tokens | Cached input | Output tokens | Result bytes | Python chars | Approvals | Compliance |
|---|---|---|---|---|---|---|---|---|---|---|---|---|---|---|
| `one_line_edit` | single | ordinary | pass | 3 | 2 | 2 | 1 | 17,730 | 11,380 | 140 | 448 | 136 | 0 | n/a |
| `one_line_edit` | single | control | pass | 3 | 2 | 2 | 1 | 17,654 | 12,454 | 154 | 141 | 167 | 0 | compliant |
| `search_filter` | single | ordinary | pass | 4 | 3 | 8 | 5 | 25,001 | 18,856 | 660 | 1,022 | 829 | 0 | n/a |
| `search_filter` | single | control | pass | 3 | 2 | 2 | 1 | 18,067 | 12,622 | 333 | 416 | 383 | 0 | compliant |
| `multi_file_migration` | multi | ordinary | pass | 4 | 3 | 10 | 5 | 25,035 | 18,750 | 710 | 1,375 | 932 | 0 | n/a |
| `multi_file_migration` | multi | control | pass | 7 | 6 | 10 | 4 | 45,381 | 38,522 | 918 | 1,240 | 1,057 | 0 | **violated** (2 programs) |
| `failed_build_repair` | multi | ordinary | pass | 3 | 2 | 5 | 3 | 17,987 | 12,450 | 437 | 356 | 396 | 1 | n/a |
| `failed_build_repair` | multi | control | pass | 5 | 4 | 5 | 2 | 30,968 | 24,924 | 644 | 450 | 474 | 1 | **violated** (1 program) |

All eight runs ended `complete` with zero retries, zero request failures, zero program failures,
zero worker resets, and zero post-edit program errors. Latency ranged from 6.1 s to 32.2 s per
turn (ordinary 23.6/26.9/8.6/6.5 s; control 6.8/6.1/32.2/29.0 s); with N = 1 this reflects
provider variance and is not an estimate.

### Aggregates and paired outcomes

| Condition | Complexity | Runs | Successes | Round trips | Nested calls | Tokens (in+out) | Tokens / success | Compliance violations |
|---|---|---|---|---|---|---|---|---|
| ordinary | single-step | 2 | 2 | 7 | 10 | 43,531 | 21,765 | 0 |
| ordinary | multi-step | 2 | 2 | 7 | 15 | 44,169 | 22,084 | 0 |
| control | single-step | 2 | 2 | 6 | 4 | 36,208 | 18,104 | 0 |
| control | multi-step | 2 | 2 | 12 | 15 | 77,911 | 38,955 | 3 |

Paired outcomes: **4 both-pass, 0 both-fail, 0 control regression, 0 control gain.**

### What this single run shows

- **No quality difference at N = 1.** Both arms passed all four hidden tests; no regression or
  gain was observed.
- **Batching used fewer model round trips and fewer tokens on multi-step tasks.** The ordinary
  arm took 7 round trips and 44,169 tokens versus 12 round trips and 77,911 tokens for the
  control arm. In stateless mode every round trip resends the projected history, so fewer round
  trips mechanically reduces input tokens; this is a round-trip effect, not evidence of
  concurrency (host calls are serialized by the runtime).
- **The control instruction was not fully obeyed.** In the two multi-step control runs the model
  still batched 2-4 host calls into a single program (three violating programs), while it
  complied on both single-step control runs. The control arm is therefore an intent-to-treat arm,
  and compliance reporting is essential; excluding violating runs would have overstated the
  control's round-trip cost.
- **Most input tokens were cached.** The provider config enables `prompt_cache_key`, and 64-85% of
  input tokens reported as cached in every run, so the currency-cost gap between arms would be
  smaller than the raw token gap; without a price table the report carries tokens only.
- **Result bytes are not the explanation.** The ordinary arm returned more bytes on
  `multi_file_migration` (1,375 vs 1,240) and fewer on `search_filter` (1,022 vs 416), while the
  control arm's extra round trips were dominated by history resend. Token totals track round
  trips, not returned text alone.
- **The deterministic fixture's post-edit error path was not hit live.** No live run ended in a
  program error after a completed edit (`program_errors_after_completed_edit = 0`), so the
  no-rollback behavior rests on the deterministic harness.
- **Cost per successful patch is unknown.** No price table was supplied (v1 has no pricing), so
  the report records exact tokens only; `cost_micros` is `null`.
- **Live runs record `provider_request_bytes = 0`.** v1 has no raw wire capture, so the report
  uses provider tokens, returned result bytes, and program counts as the measurable proxies.

**No prompt or runtime change is proposed from this run.** A single run per cell cannot separate
model variance from the treatment; repeated runs per cell, a second route or model, and an
approved price table would be needed before changing the harness prompt or runtime.


### Running the live test

```sh
DBUS_SESSION_BUS_ADDRESS=unix:path=/run/user/$(id -u)/bus \
HARUTAL_LIVE_RUNS=1 HARUTAL_LIVE_MAX_STEPS=12 HARUTAL_LIVE_OUTPUT_LIMIT=8192 HARUTAL_LIVE_MAX_RETRIES=1 \
HARUTAL_LIVE_REPORT=target/code-mode-batching/live-report.json \
cargo test -p harutal-agent --test code_mode_batching -- --ignored --nocapture
```

The test reads the user's `$HOME/.config/harutal/config.toml` (override with
`HARUTAL_LIVE_CONFIG`), resolves the provider credential through the real credential store (OS
keychain first, then the 0600 fallback file), and never prints or records the secret. Optional
knobs: `HARUTAL_LIVE_RUNS` (runs per task/arm, default 1), `HARUTAL_LIVE_MAX_STEPS` (default 12),
`HARUTAL_LIVE_OUTPUT_LIMIT` (default 8192), `HARUTAL_LIVE_MAX_RETRIES` (default 1),
`HARUTAL_LIVE_REQUEST_TIMEOUT_MS` (default 120000), `HARUTAL_LIVE_REPORT` (JSON report path), and
`HARUTAL_LIVE_PRICE_INPUT_MICROS` / `HARUTAL_LIVE_PRICE_OUTPUT_MICROS` /
`HARUTAL_LIVE_PRICE_CACHED_MICROS` (micro-USD per million tokens; omit to leave cost `null`).
The trial aborts if a run makes failed provider requests with zero reported usage, so a broken
route does not silently burn the budget.

## Open questions and limitations

- Deterministic scripts cannot establish model compliance rates or task efficacy; only approved live trials can.
- The four fixtures are small and synthetic. Hidden tests cover exact files and one shell build; broader repository tasks and held-out tasks are needed for general claims.
- `python_tokens_est` is a 4-characters-per-token heuristic, not a tokenizer; provider `usage` is the billing authority.
- Latency in the deterministic harness includes mock HTTP and local worker overhead and is not comparable to live provider latency.
- Live cost requires an explicit price table because Harutal records tokens, not pricing (ADR 0017/0033).
- `model_round_trips` counts requests; stateful vs stateless response mode changes retransmission and token cost, so live trials must keep the mode fixed and report it.
- The 2026-12-29 live run is a single model on a single route with one run per cell; it cannot separate treatment effects from model variance, and its control arm had three compliance violations.
- Live runs have no raw wire capture (`provider_request_bytes = 0`) and no pricing, so cost per successful patch requires an approved price table; the report carries exact token totals.
