# Agent runtime, agent loop, and compaction (v1)

Implements the v1 scope in [ADR 0017](../adr/0017-v1-bootstrap-scope.md) (amended by [ADR 0018](../adr/0018-v1-image-input.md), [ADR 0020](../adr/0020-code-mode-runtime-refinements.md), [ADR 0024](../adr/0024-block-aware-selfcompact.md), [ADR 0025](../adr/0025-block-scoped-reasoning-and-reminders.md), [ADR 0026](../adr/0026-stateful-responses.md), and [ADR 0027](../adr/0027-compaction-stateful-shell-credentials-corrections.md)), the runtime decisions in [ADR 0003](../adr/0003-code-mode-runtime.md), and the v1 compaction policy. RLM, teammates, named agent files, Handoff, memory notes, and the advanced compaction cascade are post-v1 (ADR 0007) and are not implemented in v1.

## Default agent and prompt

V1 has one default agent configured in `config.toml`: `provider`, `model`, optional `reasoning` level, `system_prompt`, `output_limit_tokens`, and `max_steps_per_turn`. There are no per-agent or per-session agent files.

The system prompt is assembled in a stable order:

1. Harutal harness instructions: code mode, `run_code`, the generated SDK, block footer syntax and ids for compaction, and tool-use rules.
2. The configured agent `system_prompt`.
3. The `AGENTS.md` chain (user config root, then workspace root to cwd, plus optional `AGENTS.local.md`), wrapped with clear headings and marked as project guidance.
4. The generated Python SDK and runtime notes for the active tools, plus the coding SelfCompact rubric (below).

Everything after the history boundary is volatile runtime content. `request/header` records the prompt and SDK digests; a `system/message` event is appended whenever the rendered system prompt changes. Tools are never listed as native function schemas except `run_code`.

## Session actor and step lifecycle

One session actor serializes commands for a session: send user message, Stop, approve/deny a pending call, change settings, and close. Only one turn runs at a time per session. A turn runs steps until completion, cancellation, a limit, or an error.

```text
idle
  user message → turn/start, user/message
  → compaction/enforcement check on projection (tail reminder)
  → request/header + request/attempt
  → stream model response
      → text/reasoning deltas → UI only
      → complete final text → assistant/message
      → final tool call (run_code) → tool/call
      → execute Python in Monty worker
           nested binding call → policy → approval? → host tool → tool/result
      → program/end, top-level tool/result
  → block/completed for the step (always before after-step evaluation)
  → after-step context check (reminder/tier, enforcement, or complete compaction)
  → tool call present? next step : turn/end(complete)
```

The block is completed and recorded before any after-step context evaluation so complete compaction's retained-tail selection and reminder/compactable summaries include the just-finished step. A final-text step appends its `assistant/message` and `block/completed`, then `turn/end(complete)` without a forced compaction because there is no next request.

- **Streaming:** text and reasoning deltas update the GUI provisionally; only completed content is appended. Tool arguments are assembled at the stream's done event; malformed JSON is a typed error.
- **Tool loop:** after a `run_code` result the loop appends the result, completes the block, evaluates after-step context state, and starts the next step. The loop stops when the model returns no tool call, `max_steps_per_turn` is reached (`limit`), the user stops (`cancelled`), or a failure ends the turn (`error`).
- **Settings changes:** config changes apply to the next request; the in-flight request keeps its snapshot. Changing provider, model, protocol, system prompt, or tools invalidates the prompt cache and opaque provider reasoning items; changes also reset any stateful Responses chain (ADR 0026). The change is logged and the GUI warns.
- **Model selection:** the agent's configured model/reasoning is snapshotted at step start. There is no per-session agent/model override in v1.

## Cancellation (Stop)

Stop is always available while any work is active. It interrupts retry/backoff sleeps, the in-flight model stream, the running Monty program (kill its process tree), pending host tool calls and shell process groups, approval waits, compaction/summarization calls, and model discovery. It appends `turn/end` with reason `cancelled` (or the operation's cancelled/failed event), discards uncommitted partial output, and never auto-retries. Completed effects remain in the log. If the killed worker held prior program state, its replacement adds a `runtime/reset` event (reason `stop`) and the next request includes the reset notice.

## Runtime resets

Python worker state is never restored from the event log. Whenever a worker with prior program state is discarded or replaced — Stop, timeout, output/tool-call limit, worker crash/exit, idle eviction, or tool-set change — or when an app restart finds prior program state in the log since the last reset, the host appends one `runtime/reset { reason }` event (reasons: `stop`, `timeout`, `output_limit`, `tool_call_limit`, `worker_exit`, `idle_eviction`, `tool_set_change`, `app_restart`). A fresh worker with no prior program state and an already-recorded reset are not duplicated.

The projection injects a short host runtime message at the reset event's position in the next request (never a `user/message` or system-prompt edit). It names the reason and says variables, functions, and imports from earlier programs are gone while files and session history remain, so the model must re-read files or recreate state before continuing. The notice does not change files or history and is not compacted away as a block.

## Context measurement

Before each request the host estimates projected input tokens from the system prompt, SDK, projected history, and any injected active reminder. Provider-reported usage anchors the estimate when available; otherwise a deterministic heuristic is used and the estimate is labelled approximate. Each projected image block counts as `image_token_estimate` tokens (default 1,024) until provider usage anchors the actual count; dropped-image placeholders count as their text only.

Let:

```text
W      = model context_window (user-set or discovered; fallback 1,000,000)
O      = agent output_limit_tokens (default 8,192; clamped to model max_output_tokens)
B      = compaction safety_margin_tokens (default 2,048)
E      = max(0, W - O - B)                  # effective input budget
```

Defaults: `reminder_ratio = 0.40`, `hard_push_ratio = 0.50`, `enforce_ratio = 0.60`, `complete_ratio = 0.80`, `retain_ratio = 0.20`, `max_summary_tokens = 4096`. Validation requires `0 < reminder_ratio < hard_push_ratio < enforce_ratio < complete_ratio < 1` and `0 < retain_ratio < 1`. On a 1M window these thresholds are about 396k, 495k, 594k, and 792k tokens. Configured/discovered windows below 1M are allowed with a visible warning and recomputed thresholds; invalid thresholds are clamped and warned. `context.stats` exposes the token meter and compactable block index, with per-block detail only for a requested range.

## Blocks

A **block** is one completed top-level step: the assistant message, its `run_code` call, the program run, and all nested tool calls/results produced in that step. Nested tool calls inside one program are not separate blocks. A completed step with no tool call (for example a final text answer) is also a block; it has zero tool results, so `drop_tool_results` leaves it unchanged and only `remove_block` can compact it.

Completed blocks get sequential ids `b1`, `b2`, ... in completion order; ids are stable for the session and recorded in a durable `block/completed` event with first/last seq, frozen approximate tokens, nested tool counts, and a bounded one-line preview. A block in progress, the active user message, and the system prompt are protected and cannot be compacted. User messages are not blocks: their text stays in history in v1, while their image blocks can be replaced with placeholders via `drop_images_before` or complete compaction.

**Block footers.** When a tool-step block's outer `run_code` result is first projected to the model, append one host footer, e.g. `[block b14 · ~12.4k tok · fs.read×3 · shell.exec×1]`. The tokens are frozen at completion and explicitly approximate; later estimates never rewrite the footer. It is included before that result is ever sent and never changes afterward (KV-cache safe). Final-text blocks have no `run_code` result and therefore no inline footer; their ids appear in `context.stats`/reminders. Footers are omitted once the block is shadowed/removed.

Ranges are inclusive intervals in block-number order: `from` and `to` are block ids whose numeric suffixes satisfy `from_n` ≤ `to_n`. A range selects the currently compactable blocks whose ids fall inside the interval; blocks already removed by an earlier compaction are skipped. A range that selects no blocks, has a malformed or reversed endpoint, or overlaps another range in the same call is rejected.

`context.stats(range=...)` returns the token/budget state plus an aggregate compactable index and projected image counts:

```json
{
  "estimated_tokens": 0,
  "context_window": 1000000,
  "output_limit_tokens": 8192,
  "effective_input_tokens": 989760,
  "reminder_ratio": 0.40,
  "hard_push_ratio": 0.50,
  "enforce_ratio": 0.60,
  "complete_ratio": 0.80,
  "images": { "count": 3, "bytes": 1830412 },
  "compactable": { "from": "b3", "to": "b87", "count": 85, "tokens": 60000, "tool_results": 140 }
}
```

With no `range`, no per-block rows are returned. With `range: { from, to }`, it adds `range: { from, to, tokens, tool_results, blocks: [{ id, tokens, tool_results, tools, preview }] }` for the currently compactable blocks in that interval; `preview` is the bounded one-line preview from `block/completed`. `images` counts projected user-message images that have not been replaced by placeholders and their total bytes; images are not block-scoped. This keeps reminder and default stats output bounded regardless of how many blocks exist.

## Coding SelfCompact rubric

The harness prompt and reminder text include a short advisory rubric:

- **Compress (green light):** (C1) a subtask, exploration, or bug fix reached a closed unit; (C2) bulky tool outputs or dead ends reduce cleanly to exact facts — paths, symbols, commands, decisions, errors fixed; (C3) batch enough freed tokens (roughly 50k–100k) that one cache-prefix reset is worthwhile.
- **Suppress (red light):** (N1) mid-edit or mid-debug when recent exact lines, diffs, or stack traces are actively needed; (N2) stuck or looping — diagnose first and never summarize away an undiagnosed failure.

The rubric is advisory; mechanical thresholds still protect the window and it never overrides user instructions or protected-content rules.

## Agent-driven block-range compaction

- **Reminders (soft/hard).** Reminder text is ephemeral: `compaction/reminder` events are log-only and are never projected at historical positions (ADR 0025/0027). A reminder event records `{ tier: "soft" | "hard" | "enforced", message, estimated_tokens, effective_input_tokens, images, compactable }`. Soft tier starts at `>= reminder_ratio * E`; hard-push tier at `>= hard_push_ratio * E` uses harsher wording. In stateless mode the host appends the currently due reminder at the **request tail** on every request while due. In stateful Responses mode, input persists in the provider chain: send the reminder once when the tier first rises on the current chain (highest applicable tier only if a tier is skipped), or once on the first request of a new chain if the tier is still due; do not repeat an unchanged tier. Between transitions use `context.stats`/`context.recall` for fresh state. Reminders include the aggregate block summary, image counts, the coding rubric, and hints to use `context.stats`/`context.compact`/`context.recall`.
- **Tool.** At any time the model may call `context.compact(ranges=[...], drop_images_before="bN" | "active")` from a program (at least one of `ranges` and `drop_images_before` is required).
  - Each range selects compactable blocks by inclusive ids `{ from, to }` and sets at least one action:
    - `drop_tool_results = true`: replace every tool result in every selected block with a recoverable placeholder naming the dropped call id/seq in the model projection; selected blocks without tool results are unchanged.
    - `remove_block = true` with `summary = "..."`: replace the selected blocks with one summary anchored at the first selected block's first seq, shadowing all their seqs. The summary is required when `remove_block` is true, forbidden otherwise, non-empty, at most `max_summary_tokens`, and must be estimated smaller than the total tokens of the selected blocks. V1 uses inline summaries only; no host warm-KV summarization. The summary may be a triple-quoted Python string.
    - `drop_tool_results` and `remove_block` may be combined; `remove_block` takes precedence for projection.
  - `drop_images_before = "bN"` replaces every image block in user messages whose seq is strictly before block `bN`'s first seq with a recoverable text placeholder naming the attachment; text blocks are preserved. It never affects the active user message. The block id must have a `block/completed` record, even if its content was later shadowed/removed by an earlier `remove_block`; the cutoff uses the immutable `first_seq` from `block/completed`.
  - `drop_images_before = "active"` resolves at call time to the active user message's seq and replaces image blocks in every user message with seq strictly before it; the active user message's own images stay protected. It covers a cancelled turn with images and no later completed block.
  - `context.recall(block_id="b14", offset=0, limit=8000)` is a separate read-only host tool (see [tools.md](tools.md)) that reconstructs original text from the append-only log, including compacted blocks.
- **Validation and atomic application.** The host rejects malformed or reversed ranges, ranges selecting no compactable blocks, overlapping ranges, invalid action combinations, oversized/non-shrinking summaries, an unknown or never-completed `drop_images_before` block, a `drop_images_before` that matches no undropped images, an invalid cutoff value (anything other than `"bN"` or `"active"`), or any attempt to affect the active user message, system prompt, or in-flight step. Accepted batches apply atomically: `compaction/start { trigger: "model_blocks" }`, then `compaction/prune` events (dropped tool results with block id; dropped user images with target `user/message` seq and no block id) and/or `compaction/summary` (removed range with its `block_range` and shadowed seqs), then `compaction/end { status: "ok" }`. Originals remain in the log. Recompute tokens afterward; reset reminder/enforcement state as appropriate. Compaction always resets any stateful Responses chain (ADR 0026).

## Enforcement tier (v1)

At projected tokens `>= enforce_ratio * E` (after a completed step and its `block/completed`), the next model step runs under enforcement, in addition to the hard-push reminder text at the tail:

- Tool calls run normally under policy, approvals, and limits (including `context.recall`); they are not blocked by enforcement.
- A completed step's output is never withheld or removed from projection. Disk, Monty worker, history, and any stateful Responses chain stay in sync with the model's visible output.
- A step satisfies enforcement if a valid `context.compact` commits anywhere in that step. On success, the step's output (including tool results and updated compaction state) is delivered to the model in the next request under the newly compacted projection; the in-flight step itself is never shadowed by that compaction.
- If the completed step ends without a valid compaction, append audit-only `compaction/violation { step_id, reason }` (e.g. `no_compaction`, `invalid_compaction`) and, before the next model request, append one enforced tail notice: the previous step did not commit `context.compact` and the next step must commit a valid compaction or complete compaction will run automatically.
- If that next non-final step also commits no valid `context.compact`, the host runs complete compaction before the following request. A final-text answer ends the turn and does not trigger an extra summarization request. A valid `context.compact` clears the violation state; enforcement reapplies only if projected tokens remain at or above the enforce threshold.
- `compaction/violation` is audit-only and never changes projection or history. Stop cancels pending compaction as usual; completed side effects and output remain consistent.

## Complete compaction (fallback and manual)

Complete compaction is host-driven. It triggers when:

- after a completed step (with `block/completed` already appended), `auto = true` and `estimated_tokens >= complete_ratio * E`;
- a model request returns a context-overflow error (one compaction retry per request); or
- the user invokes **Full compaction** from the GUI context meter.

Algorithm:

1. Select the oldest balanced complete blocks to summarize, leaving the most recent retained tail of complete blocks whose estimated tokens are at most `retain_ratio * E` (keep at least the newest complete block, never the active step, active user message, or system prompt). If no complete block is eligible, fail with a typed error; never truncate history silently. The retained-tail boundary is the first seq of the oldest retained complete block (or the end of history if none).
2. Build a bounded summarization request from the selected span plus the fixed template: Goal; Constraints & Preferences; Progress; Outstanding Work; Key Decisions; Next Steps; Critical Context. Preserve exact paths, commands, errors, identifiers, numbers, and user corrections. Image blocks in the span are represented only as short text placeholders naming the attachment, never as image bytes. The summarizer sees no tools and its output is capped at `max_summary_tokens`; Stop cancels it.
3. Append `compaction/start { trigger: "threshold" | "overflow" | "manual_complete" }`, then `compaction/prune` events with `reason: "images-dropped"` for images in user messages before the retained-tail boundary (excluding the active user message; text blocks are preserved), then `compaction/summary { compaction_id, anchor_seq, shadowed_seqs, content: [{ type: "summary", text }], tokens_freed, model }`, then `compaction/end { status: "ok" }`. If the summary is empty or fails, append `compaction/end { status: "failed", error }` and leave history unchanged; the turn ends with a typed error (or, for the overflow path, fails after the existing request error).
4. The projection emits the summary once at `anchor_seq`, skips shadowed events, and applies image prune replacements. Originals remain inspectable in the event log. Any stateful Responses chain is reset (ADR 0026).
5. For overflow recovery, retry the failed request once after successful compaction. A second overflow or a failed compaction ends the turn with a typed error.

## Model history projection

The model sees the system prompt, projected history, and the active reminder at the tail when due. Projection rules:

- Walk events in `seq` order. A `compaction/summary` shadows its `shadowed_seqs` and emits its content at `anchor_seq`; a `compaction/prune` replaces `target_seq` content with its placeholder. Newest active replacement wins; originals are skipped. `compaction/violation` is audit-only and never withholds or changes projection.
- `user/message` becomes a user message, with image blocks resolved to session blobs and sent as inline image content parts. If any projected image is present and the current model's `image_input` capability is false, request assembly fails with typed `CAPABILITY_UNSUPPORTED`; images are never silently omitted. `assistant/message` becomes an assistant message; its `tool/call` and `tool/result` events become the protocol's function call and tool result. Only the outer `run_code` call/result is model-visible; nested host tool calls stay inside the program result and the session log.
- On the first projection of a completed tool-step block, append its frozen footer to the outer `run_code` result (ADR 0024). The footer never changes while the block remains visible and disappears when the block is shadowed/removed. No footer is synthesized for final-text blocks.
- Reminder events are log-only; **no `compaction/reminder` is emitted at its historical position**. In stateless mode the host appends exactly one currently active reminder at the request tail when due. In stateful Responses mode the reminder is appended only on a tier transition or on the first request of a new chain when still due (ADR 0027).
- A `runtime/reset` event injects its host runtime notice at its position; neither reminder nor reset is a `user/message`. `system/message` is not part of history; the current rendered system prompt is sent separately at the start (and included per stateful request as required).
- `tool/call`, `tool/result`, and `assistant/message` carry opaque provider items tagged with origin `{provider, base_url, model, api, prompt_sha256, sdk_sha256}` and anchored to their block. Replay in order only when origin/config matches and the containing block is untouched in projection. Drop only items belonging to blocks altered/removed by compaction, or all items on provider/base URL/model/protocol/instructions/tools/SDK changes; earlier-block compaction, earlier tool-result pruning, and image drops never invalidate untouched later/active-turn items (ADR 0025). Never send a provider item across origins.
- The projection is deterministic for a given log and format. The GUI's read-only event view may show shadowed events.

## Errors and limits

- A failed model request is shown inline; the turn ends with `error` unless a retry is pending. Retries follow [llm.md](llm.md). A failed program is a `run_code` error result returned to the model when the worker remains healthy; a dead worker is restarted on the next step with a `runtime/reset` notice when it held prior state.
- `max_steps_per_turn` ends the turn with reason `limit`. Runtime/tool limits and their error codes are in [tools.md](tools.md).
- No skill suggestions, memory writes, RLM calls, teammates, or background jobs run in v1.

## Tests

- Turn/step lifecycle with a fake provider: text-only turn, user-image turn, multi-step tool loop, max-step limit, error, Stop during stream/retry/program/tool/approval/compaction; `block/completed` precedes after-step evaluation and final-text blocks get no forced compaction.
- Image input: `image_input` capability gating (no silent drop), data-URL assembly, `image_token_estimate` accounting, missing/corrupt blob error, and replay.
- Compaction footers/previews: block/completed metadata, frozen footer first projection, no footer recomputation, final-text blocks only via stats, stats range preview/tool rows.
- Thresholds/tiers: ratio ordering validation, 1M fallback and sub-1M warning, soft/hard/enforced reminders at tail, no historical reminder replay, stateful transition-only reminder delivery (no repeated tier, resend on new chain when due), enforcement keeps output and side effects visible, audit-only `compaction/violation { step_id, reason }`, enforced notice once, forced complete compaction after a second failing non-final step, final-text exception, active-step protection.
- Context tools: range validation, summaries, `drop_images_before` including previously removed block ids and `"active"` with cancelled turns/no-match rejection, `context.recall` paging/unknown-block/redacted originals, recall of removed blocks.
- Step ordering: `block/completed` before after-step context evaluation, including final-text blocks (no forced compaction after final answer).
- Reasoning replay: keep untouched later/active items across earlier-block compaction and dropped tool results/images; invalidate on provider/base URL/model/protocol/instructions/tools change; DeepSeek reasoning_content with tools and Responses reasoning fixtures.
- Complete compaction threshold/overflow/manual, image pruning, text-only summarizer input, overflow retry once, stateful chain reset, runtime reset notices, deterministic token estimates, replay after restart, no state leakage between sessions.
