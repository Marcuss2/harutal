# ADR 0059: Context Efficiency — Live `context.source` Warning, Live `fs.read` Deduplication, and Compact SDK/Prompt

- **Status:** Accepted
- **Date:** 2027-01-01
- **Amends:** ADR 0020 (SDK formatting), ADR 0024 (SelfCompact rubric placement), ADR 0046 (`context.source` live-message warning), ADR 0054 (`fs.read` `force` parameter)

## Context

Token attribution across the `lsm-wal` benchmark runs (`DeepSeek V4.1 Flash 1214`) showed that Harutal spent `+11.8M` to `+12.1M` more input tokens than vanilla `pi` on identical 5-turn workloads (all passing 9/9 + clippy). Three zero-cache-penalty drivers accounted for a large share of that avoidable overhead:

1. **Redundant live `context.source` calls and split edit/test round-trips:** In Turn 5, Harutal spent 6–7 steps calling `context.stats`, `context.source` (×5–8, costing `0.85M–1.73M` input tokens) to re-fetch Turn 1–4 user prompts that were already live in context, and issued 17–21 separate `shell.exec`-only steps immediately after writes/edits (`4.03M–5.44M` input tokens).
2. **Redundant turn-start `fs.read` stdout dumps:** Harutal repeatedly printed entire unchanged source files already live in uncompacted context (`1.27M` cumulative input tokens in `no-ast`, `3.14M` = `12.6%` in `--ast`).
3. **Verbose static system prompt and generated Python SDK:** Harutal's static prefix was `9,689` tokens (`32,198` chars, of which `21,931` chars were the SDK and `13,871` chars = `63.2%` of the SDK were `#` comments), plus `2,173` chars duplicating the full SelfCompact rubric that is already delivered in compaction reminders.

## Decision

Three targeted, zero-cache-penalty improvements apply:

1. **`context.source` live-source block warning + chaining guidance (#1):**
   - `ContextSourceOutput` gains an additive optional field `warning: Option<String>` (`#[serde(default, skip_serializing_if = "Option::is_none")]`).
   - When `state == SourceState::Live`, `context.source` still returns the requested `text` (preserving compatibility for both callers and the GUI source viewer), and populates `warning` naming where the live user message already resides (`in block N`, `immediately before block N`, or `in the current active turn`) and advising that `context.source` is unnecessary on live messages.
   - `Summarized` and `Archived` sources return `warning: None`.
   - The harness system prompt explicitly encourages chaining `fs.write`/`fs.edit` + `shell.exec` verification + `memory.session` updates inside a single `run_code` program instead of splitting them into separate round-trips.

2. **No outer `run_code` stdout censoring; fix the `<harutal-runtime>` reset notice wording (amended after benchmark):**
   - An initial implementation added `fs.read(force=...)` and replaced verbatim live `fs.read` substrings in outer `run_code` stdout with omission notices. In the first `max` `lsm-wal` run, the model responded in Turns 3–4 by passing `force=True` across its file-reading loops, and inspection of the session log revealed the real root cause: `runtime_notice_text_with_memory` literally instructed the model `"Re-read files or recreate state before continuing."` on every `app_restart` between turns.
   - Outer stdout deduplication and `FsReadArgs.force` are therefore removed so Harutal never censors or limits model `print()` output.
   - Instead, `runtime_notice_text_with_memory` (`crates/harutal-store/src/projection/mod.rs`) clarifies that only in-memory Python variables, functions, and imports reset while conversation history and workspace files remain intact, and that there is no need to re-read files already shown in the conversation. `prompt.rs` matches this guidance.

3. **Compact generated Python SDK and static system prompt (#4):**
   - `harutal_runtime::generate_sdk` omits verbose per-field `# ...` comments inside `TypedDict` declarations and replaces multi-line per-parameter `# param: ...` comment lists above each binding with a single `# tools.<name>: <description>` header line (or `# tools.<name>` when description is empty). All Python 3.12+ types, field names, `NotRequired[T | None]` nullability, keyword-only signatures, `TOOL_ERROR` envelope documentation, determinism, and `sha256` computation remain intact.
   - Concise tool `description` strings carry non-obvious constraints (e.g. 1-based inclusive `end_line`, `force=True`, `paths<=64`, `before/after_context<=100`, `dry_run=True`, `summarized`/`archived` intent) so nothing important is lost.
   - `prompt.rs` tightens `HARNESS_INSTRUCTIONS`, `sdk_runtime_notes`, and `RLM_SUBAGENT_INSTRUCTIONS` without dropping any behavioral rule, and replaces the full duplicated `SELF_COMPACT_RUBRIC` prose with a concise anchor summary (`(C1)–(C3)`, `(N1)–(N2)`, recall map) pointing to the full rubric delivered inside threshold reminders (`compaction/reminders.rs`).

## Consequences

- **Positive:** Substantially shrinks the static prefix sent on every step, fixes the misleading worker-reset wording that caused bulk turn-start re-reads without censoring or limiting model output, warns models off re-fetching live user messages via `context.source`, and nudges better batching — all without invalidating provider prompt caches.
- **Negative / trade-off:** `sdk_sha256` and `prompt_sha256` change relative to earlier sessions (expected on harness prompt/SDK updates).
- **Deferred:** Lowering/capping the default absolute compaction threshold on 1M-window models and provider-aware cross-turn reasoning replay are evaluated separately.

## Follow-up refinements (`adr0059_v2` audit)

After reviewing the `adr0059_v2` `lsm-wal` session (`01a2d2e2-6441-7d69-aeba-f48b3bb93dd1`) via Harutal itself (`01a2d2fc-e3fc-7e2a-bce5-41eb68df2175`), the following targeted refinements were added without censoring stdout, altering 1M compaction thresholds, changing `preserve` reasoning replay, or loosening the `memory` module contract:

1. **`memory.session` SDK contract and Monty builtin/import errors (`harutal-runtime`):**
   - `generate_sdk` now appends a static `MEMORY_BINDING` comment block documenting `memory` as a module with `memory.session: dict[str, Any]` mutated in place (no `memory.session = {...}`, no rebinding `memory`, no `del`).
   - Unknown top-level functions in `worker.rs` (including unsupported Python builtins such as `dir`, `vars`, and `help`) now raise synchronous `NameError` instead of falling through to `ResumeValue::Future` and returning a coroutine.
   - `ModuleNotFoundError` from Monty's import path now appends the available Monty stdlib module allowlist.
2. **Code-mode tool descriptions and prompt rules (`harutal-agent`):**
   - `context.source` keeps its additive `warning` field for GUI/CLI/JSON callers, while its SDK description and `prompt.rs` explicitly say not to call it for `state.kind == "live"` sources (since outer `run_code` stdout omits host `warning` fields unless printed).
   - `fs.edit` recommends atomic `edits=[...]` for multiple hunks in one file and `asyncio.gather(..., return_exceptions=True)` for concurrent edits across files.
   - `fs.read` recommends narrow ranges and printing `r["content"]` directly rather than `json.dumps`.
   - `shell.exec` recommends chaining related build/format/test/lint steps with `&&` and filtering verbose output (`| tail -N`, `| grep -E ...`).
   - `HARNESS_INSTRUCTIONS` advises against re-reading/grepping/`sed`-ing unchanged files written or edited in the current session for end-of-turn audits and against `json.dumps(..., indent=...)` output.
3. **Partial host-call summary on `program failed (...)` (`harutal-agent`):**
   - When a `run_code` program fails with `ToolError::Io`, `turn_loop.rs` appends a redacted, bounded summary of nested host calls that executed inside that program (counts plus `ok` and `err [CODE]` entries) so the model does not re-apply mutations that already landed before an exception aborted `asyncio.gather`.
