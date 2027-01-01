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

2. **Outer-output deduplication of unchanged live `fs.read` dumps + `force=True` (#3):**
   - `FsReadArgs` gains an additive optional field `force: Option<bool>` (`#[serde(default, skip_serializing_if = "Option::is_none")]`, default `false`).
   - Inside Python, `tools.fs.read` **always** returns full raw UTF-8 `content` so parsing, regexes, and edit-hunk construction never break.
   - When finalizing an outer `run_code` result (`ToolResultPayload::RunCode { text }`), the host checks whether the program executed any non-forced `fs.read` returning `>= 512` bytes whose exact `(sha256, content)` is already present verbatim in a live (uncompacted, non-dropped) earlier `block N` — either printed verbatim in that block's outer `run_code` result or written verbatim in that block's `fs.write` source.
   - Matching verbatim substrings in the new outer `text` are replaced with:
     `[fs.read omitted: <path> lines <start>..=<end> unchanged since <block> (sha256 <short>); already live in context — pass force=True to tools.fs.read or recall <block> if needed]`
   - If unchanged live files were read non-verbatim (e.g. sliced/reformatted) and the outer `text` is large (`>= 4,096` bytes), the host leaves `text` intact and appends a single `[note: unchanged live file(s) already in context: ...]` line.
   - Passing `force=True` to `tools.fs.read` bypasses deduplication completely.

3. **Compact generated Python SDK and static system prompt (#4):**
   - `harutal_runtime::generate_sdk` omits verbose per-field `# ...` comments inside `TypedDict` declarations and replaces multi-line per-parameter `# param: ...` comment lists above each binding with a single `# tools.<name>: <description>` header line (or `# tools.<name>` when description is empty). All Python 3.12+ types, field names, `NotRequired[T | None]` nullability, keyword-only signatures, `TOOL_ERROR` envelope documentation, determinism, and `sha256` computation remain intact.
   - Concise tool `description` strings carry non-obvious constraints (e.g. 1-based inclusive `end_line`, `force=True`, `paths<=64`, `before/after_context<=100`, `dry_run=True`, `summarized`/`archived` intent) so nothing important is lost.
   - `prompt.rs` tightens `HARNESS_INSTRUCTIONS`, `sdk_runtime_notes`, and `RLM_SUBAGENT_INSTRUCTIONS` without dropping any behavioral rule, and replaces the full duplicated `SELF_COMPACT_RUBRIC` prose with a concise anchor summary (`(C1)–(C3)`, `(N1)–(N2)`, recall map) pointing to the full rubric delivered inside threshold reminders (`compaction/reminders.rs`).

## Consequences

- **Positive:** Substantially shrinks the static prefix sent on every step, removes redundant verbatim file re-prints without breaking Python code that consumes `r["content"]`, warns models off re-fetching live user messages via `context.source`, and nudges better batching — all without invalidating provider prompt caches.
- **Negative / trade-off:** `sdk_sha256` and `prompt_sha256` change relative to earlier sessions (expected on harness prompt/SDK updates). If a model genuinely needs an already-live file re-printed verbatim after a long span, it passes `force=True` or calls `tools.context.recall(block_id=...)`.
- **Deferred:** Lowering/capping the default absolute compaction threshold on 1M-window models and provider-aware cross-turn reasoning replay are evaluated separately.
