# Agent runtime, agent loop, and compaction (v1)

Implements the v1 scope in [ADR 0017](../adr/0017-v1-bootstrap-scope.md) (amended by [ADR 0018](../adr/0018-v1-image-input.md)), the runtime decisions in [ADR 0003](../adr/0003-code-mode-runtime.md), and the reduced compaction policy in ADR 0017. RLM, teammates, named agent files, Handoff, and the advanced compaction cascade are post-v1 (ADR 0007) and are not implemented in v1.

## Default agent and prompt

V1 has one default agent configured in `config.toml`: `provider`, `model`, optional `reasoning` level, `system_prompt`, `output_limit_tokens`, and `max_steps_per_turn`. There are no per-agent or per-session agent files.

The system prompt is assembled in a stable order:

1. Harutal harness instructions: code mode, `run_code`, the generated SDK, block ids for compaction, and tool-use rules.
2. The configured agent `system_prompt`.
3. The `AGENTS.md` chain (user config root, then workspace root to cwd, plus optional `AGENTS.local.md`), wrapped with clear headings and marked as project guidance.
4. The generated Python SDK and runtime notes for the active tools.

Everything after the history boundary is volatile runtime content. `request/header` records the prompt and SDK digests; a `system/message` event is appended whenever the rendered system prompt changes. Tools are never listed as native function schemas except `run_code`.

## Session actor and step lifecycle

One session actor serializes commands for a session: send user message, Stop, approve/deny a pending call, change settings, and close. Only one turn runs at a time per session. A turn runs steps until completion, cancellation, a limit, or an error.

```text
idle
  user message → turn/start, user/message
  → compaction check on projection
  → request/header + request/attempt
  → stream model response
      → text/reasoning deltas → UI only
      → complete final text → assistant/message
      → final tool call (run_code) → tool/call
      → execute Python in Monty worker
           nested binding call → policy → approval? → host tool → tool/result
      → program/end, top-level tool/result
  → after-step context check (reminder or complete compaction)
  → tool call present? next step : assistant/message and turn/end(complete)
```

- **Streaming:** text and reasoning deltas update the GUI provisionally; only completed content is appended. Tool arguments are assembled at the stream's done event; malformed JSON is a typed error.
- **Tool loop:** after a `run_code` result the loop appends the result and starts the next step. The loop stops when the model returns no tool call, `max_steps_per_turn` is reached (`limit`), the user stops (`cancelled`), or a failure ends the turn (`error`).
- **Settings changes:** config changes apply to the next request; the in-flight request keeps its snapshot. Changing provider, model, protocol, system prompt, or tools invalidates cached prompt state and opaque provider reasoning items from earlier origins; the change is logged and the GUI warns.
- **Model selection:** the agent's configured model/reasoning is snapshotted at step start. There is no per-session agent/model override in v1.

## Cancellation (Stop)

Stop is always available while any work is active. It interrupts retry/backoff sleeps, the in-flight model stream, the running Monty program (kill its process tree), pending host tool calls and shell process groups, approval waits, compaction/summarization calls, and model discovery/fetch. It appends `turn/end` with reason `cancelled` (or the operation's cancelled/failed event), discards uncommitted partial output, and never auto-retries. Completed effects remain in the log. If the killed worker held prior program state, its replacement adds a `runtime/reset` event (reason `stop`) and the next request includes the reset notice.

## Runtime resets

Python worker state is never restored from the event log. Whenever a worker with prior program state is discarded or replaced — Stop, timeout, output/tool-call limit, worker crash/exit, idle eviction, or tool-set change — or when an app restart finds prior program state in the log since the last reset, the host appends one `runtime/reset { reason }` event (reasons: `stop`, `timeout`, `output_limit`, `tool_call_limit`, `worker_exit`, `idle_eviction`, `tool_set_change`, `app_restart`). A fresh worker with no prior program state and an already-recorded reset are not duplicated.

The projection injects a short host runtime message at the reset event's position in the next request (same runtime-content channel as compaction reminders; never a `user/message` or system-prompt edit). It names the reason and says variables, functions, and imports from earlier programs are gone while files and session history remain, so the model must re-read files or recreate state before continuing. The notice does not change files or history and is not compacted away as a block.

## Context measurement

Before each request the host estimates projected input tokens from the system prompt, SDK, projected history, and any injected reminders. Provider-reported usage anchors the estimate when available; otherwise a deterministic heuristic is used and the estimate is labelled approximate. Each projected image block counts as `image_token_estimate` tokens (default 1,024) until provider usage anchors the actual count; dropped-image placeholders count as their text only.

Let:

```text
W      = model context_window (user-set or discovered; fallback 128,000)
O      = agent output_limit_tokens (default 8,192; clamped to model max_output_tokens)
B      = compaction safety_margin_tokens (default 2,048)
E      = max(0, W - O - B)                  # effective input budget
```

Defaults: `reminder_ratio = 0.70`, `complete_ratio = 0.90`, `retain_ratio = 0.20`, `max_summary_tokens = 4096`. If a threshold is invalid for the model window, the GUI warns and the host clamps it to `E`. `context.stats` exposes the token meter and compactable block index, with per-block detail only for a requested range.

## Blocks

A **block** is one completed top-level step: the assistant message, its `run_code` call, the program run, and all nested tool calls/results produced in that step. Nested tool calls inside one program are not separate blocks. A completed step with no tool call (for example a final text answer) is also a block; it has zero tool results, so `drop_tool_results` leaves it unchanged and only `remove_block` can compact it.

Completed blocks get sequential ids `b1`, `b2`, ... in completion order; ids are stable for the session and recorded on events. A block in progress, the active user message, and the system prompt are protected and cannot be compacted. User messages are not blocks: their text stays in history in v1, while their image blocks can be replaced with placeholders via `drop_images_before` or complete compaction. Blocks are step-granular rather than per-user-message because a long single turn's tool loop is exactly where context grows; per-user-message blocks would leave the active turn uncompressible.

Ranges are inclusive intervals in block-number order: `from` and `to` are block ids whose numeric suffixes satisfy `from_n` ≤ `to_n`. A range selects the currently compactable blocks whose ids fall inside the interval; blocks already removed by an earlier compaction are skipped. A range that selects no blocks, has a malformed or reversed endpoint, or overlaps another range in the same call is rejected.

`context.stats(range=...)` returns the token/budget state plus an aggregate compactable index:

```json
{
  "estimated_tokens": 0,
  "context_window": 128000,
  "output_limit_tokens": 8192,
  "effective_input_tokens": 117760,
  "reminder_ratio": 0.70,
  "complete_ratio": 0.90,
  "images": { "count": 3, "bytes": 1830412 },
  "compactable": { "from": "b3", "to": "b87", "count": 85, "tokens": 60000, "tool_results": 140 }
}
```

With no `range`, no per-block rows are returned. With `range: { from, to }`, it adds `range: { from, to, tokens, tool_results, blocks: [{ id, tokens, tool_results }] }` for the currently compactable blocks in that interval. `images` counts projected user-message images that have not been replaced by placeholders and their total bytes; images are not block-scoped. This keeps reminder and default stats output bounded regardless of how many blocks exist.

## Agent-driven block-range compaction

- **Reminder.** After a completed step, if `auto = true`, `estimated_tokens >= reminder_ratio * E`, and the model has not already been reminded since the last compaction, the host appends a `compaction/reminder` event and injects its message into the next request. The reminder includes estimated tokens, the effective input budget, the complete-compaction ratio, projected image count/bytes, and the compactable block summary (`from`, `to`, `count`, `tokens`, `tool_results`) with a hint to use `context.stats` for a range or `context.compact` with ranges or `drop_images_before`. It does not enumerate every block. It is advisory.
- **Tool.** At any time the model may call `context.compact(ranges=[...], drop_images_before="bN")` from a program (at least one of `ranges` and `drop_images_before` is required).
  - Each range selects compactable blocks by inclusive ids `{ from, to }` and sets at least one action:
    - `drop_tool_results = true`: replace every tool result in every selected block with a recoverable placeholder naming the dropped call id/seq in the model projection; selected blocks without tool results are unchanged.
    - `remove_block = true` with `summary = "..."`: replace the selected blocks with one summary anchored at the first selected block's first seq, shadowing all their seqs. The summary is required when `remove_block` is true, forbidden otherwise, non-empty, at most `max_summary_tokens`, and must be estimated smaller than the total tokens of the selected blocks.
    - `drop_tool_results` and `remove_block` may be combined; `remove_block` takes precedence for projection.
  - `drop_images_before = "bN"` replaces every image block in user messages whose seq is strictly before block `bN`'s first seq with a recoverable text placeholder naming the attachment; text blocks are preserved. It never affects the active user message. The block id must exist and be completed.
- **Validation.** The host rejects malformed or reversed ranges, ranges selecting no compactable blocks, overlapping ranges in one batch, invalid action combinations, oversized/non-shrinking summaries, an unknown/incomplete `drop_images_before` block, a `drop_images_before` that matches no undropped images, or any attempt to affect the active user message, system prompt, or in-flight step. Rejection returns a typed `ToolError` and changes nothing.
- **Application.** Accepted batches apply atomically. The host appends one bracketed transaction: `compaction/start { trigger: "model_blocks" }`, then `compaction/prune` events (for dropped tool results, naming the result's seq and block id; for dropped images, naming the `user/message` seq and replacement content, with no `block_id`) and/or `compaction/summary` (for a removed range, with its `block_range` and shadowed seqs), then `compaction/end { status: "ok" }`. Originals remain in the log. Recompute tokens afterward; reset the reminder flag.
- **Uncompacted reminder state:** a reminder is logged at most once between compactions per threshold crossing. If the projected tokens drop below `reminder_ratio * E` after compaction, the reminder state resets; otherwise the next step may remind again.

## Complete compaction (fallback and manual)

Complete compaction is host-driven. It triggers when:

- after a completed step, `auto = true` and `estimated_tokens >= complete_ratio * E`;
- a model request returns a context-overflow error (one compaction retry per request); or
- the user invokes **Full compaction** from the GUI context meter.

Algorithm:

1. Select the oldest balanced complete blocks to summarize, leaving the most recent retained tail of complete blocks whose estimated tokens are at most `retain_ratio * E` (keep at least the newest complete block, never the active step, active user message, or system prompt). If no complete block is eligible, fail with a typed error; never truncate history silently. The retained-tail boundary is the first seq of the oldest retained complete block (or the end of history if none).
2. Build a bounded summarization request from the selected span plus the fixed template: Goal; Constraints & Preferences; Progress; Outstanding Work; Key Decisions; Next Steps; Critical Context. Preserve exact paths, commands, errors, identifiers, numbers, and user corrections. Image blocks in the span are represented only as short text placeholders naming the attachment, never as image bytes. The summarizer sees no tools and its output is capped at `max_summary_tokens`; Stop cancels it.
3. Append `compaction/start { trigger: "threshold" | "overflow" | "manual_complete" }`, then `compaction/prune` events with `reason: "images-dropped"` for images in user messages before the retained-tail boundary (excluding the active user message; text blocks are preserved), then `compaction/summary { compaction_id, anchor_seq, shadowed_seqs, content: [{ type: "summary", text }], tokens_freed, model }`, then `compaction/end { status: "ok" }`. If the summary is empty or fails, append `compaction/end { status: "failed", error }` and leave history unchanged; the turn ends with a typed error (or, for the overflow path, fails after the existing request error).
4. The projection emits the summary once at `anchor_seq`, skips shadowed events, and applies image prune replacements. Originals remain inspectable in the event log.
5. For overflow recovery, retry the failed request once after successful compaction. A second overflow or a failed compaction ends the turn with a typed error.

## Model history projection

The model sees the system prompt, projected history, and any active reminder. Projection rules:

- Walk events in `seq` order. A `compaction/summary` shadows its `shadowed_seqs` and emits its content at `anchor_seq`; a `compaction/prune` replaces `target_seq` content with its placeholder. Newest active replacement wins; originals are skipped.
- `user/message` becomes a user message, with image blocks resolved to session blobs and sent as inline image content parts. If any projected image is present and the current model's `image_input` capability is false, request assembly fails with typed `CAPABILITY_UNSUPPORTED`; images are never silently omitted. `assistant/message` becomes an assistant message; its `tool/call` and `tool/result` events become the protocol's function call and tool result. Only the outer `run_code` call/result is model-visible; nested host tool calls stay inside the program result and the session log.
- `compaction/reminder` is injected as a runtime message at its position. A `runtime/reset` event similarly injects its host runtime notice at its position; neither is a `user/message`. `system/message` is not part of history; the current rendered system prompt is sent separately at the start.
- `tool/call`, `tool/result`, and `assistant/message` carry opaque provider items tagged with origin `{provider, base_url, model, api, prefix_digest}`. They are replayed in order only when origin and prefix match; on provider/model/protocol/prefix change or when a compaction invalidates the prefix, they are dropped and a warning is logged. Never send a provider item across origins.
- The projection is deterministic for a given log and format. The GUI's read-only event view may show shadowed events.

## Errors and limits

- A failed model request is shown inline; the turn ends with `error` unless a retry is pending. Retries follow [llm.md](llm.md). A failed program is a `run_code` error result returned to the model when the worker remains healthy; a dead worker is restarted on the next step with a `runtime/reset` notice when it held prior state.
- `max_steps_per_turn` ends the turn with reason `limit`. Runtime/tool limits and their error codes are in [tools.md](tools.md).
- No skill suggestions, memory writes, RLM calls, teammates, or background jobs run in v1.

## Tests

- Turn/step lifecycle with a fake provider: text-only turn, user-image turn, multi-step tool loop, max-step limit, error, Stop during stream/retry/program/tool/approval/compaction.
- Image input: `image_input` capability gating (no silent drop), data-URL assembly, `image_token_estimate` accounting, missing/corrupt blob error, and replay.
- Compaction: reminder threshold crossing, aggregate block summary, image counts/bytes, stats range detail, block protection, range drops and removes, `drop_images_before` validation/protection/atomic prune, image placeholders and replays, single-block `from == to`, zero-tool-call blocks, removed-block gaps, malformed/reversed/empty/overlapping ranges, invalid summaries, atomic batch failure, complete summary threshold with old image pruning and text-only summarizer input, overflow retry once, projection shadowing, and replay after restart.
- Opaque provider item replay within origin/prefix and invalidation on model/protocol/change; system prompt change events.
- Runtime reset: Stop/timeout/crash/eviction/tool-set-change/app-restart produce one reset event with reason; notice injected at its position; first program and no-state resets do not emit notices; no duplicate reset for same lost state; files and history remain unchanged.
- Deterministic token-estimate tests and no state leakage between sessions.
