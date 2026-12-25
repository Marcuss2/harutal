# Agent runtime, agent loop, and compaction (v1)

Implements the v1 scope in [ADR 0017](../adr/0017-v1-bootstrap-scope.md) (amended by [ADR 0018](../adr/0018-v1-image-input.md), [ADR 0020](../adr/0020-code-mode-runtime-refinements.md), [ADR 0024](../adr/0024-block-aware-selfcompact.md), [ADR 0025](../adr/0025-block-scoped-reasoning-and-reminders.md), [ADR 0026](../adr/0026-stateful-responses.md), [ADR 0027](../adr/0027-compaction-stateful-shell-credentials-corrections.md), and [ADR 0028](../adr/0028-compaction-spans-summary-recompaction-and-recovery.md)), the runtime decisions in [ADR 0003](../adr/0003-code-mode-runtime.md), and the v1 compaction policy. RLM, teammates, named agent files, Handoff, memory notes, and the advanced compaction cascade are post-v1 (ADR 0007) and are not implemented in v1.

## Default agent and prompt

V1 has one default agent configured in `config.toml`: `provider`, `model`, optional `reasoning` level, `system_prompt`, `output_limit_tokens`, and `max_steps_per_turn`. There are no per-agent or per-session agent files.

The system prompt is assembled in a stable order:

1. Harutal harness instructions: code mode, `run_code`, the generated SDK, block footer/summary tag syntax and ids for compaction, protected-prompt and head-absorption rules, and tool-use rules.
2. The configured agent `system_prompt`.
3. The generated Python SDK and runtime notes for the active tools, plus the coding SelfCompact rubric (below).

Immediately **after** the system prompt and tools (`run_code` + generated SDK), the host pins the `AGENTS.md` chain (user config root, then workspace root to cwd, plus optional `AGENTS.local.md`) as a leading `<project-instructions>...</project-instructions>` context block recorded by `instructions/snapshot` (omitted when no files exist). Once `b0` exists, `AGENTS.md` stays pinned across normal steps so editing `AGENTS.md` on disk does not gratuitously bust the KV cache or invalidate `ProviderItem`s; whenever a committed compaction replaces the **first compactable unit** (`b0` or the leading summary starting at `b0`), the host re-reads `AGENTS.md` from disk and appends a new `instructions/snapshot` if it changed.

Everything after the history boundary is volatile runtime content. `request/header` records the prompt and SDK digests (`prompt_sha256`, `sdk_sha256`); a `system/message` event is appended whenever the rendered system prompt changes. Tools are never listed as native function schemas except `run_code`.

## Session actor and step lifecycle

One session actor serializes commands for a session: send user message, Stop, approve/deny a pending call, change settings, full compaction, and close. Only one turn runs at a time per session. A turn runs steps until completion, cancellation, a limit, or an error.

```text
idle
  user message → turn/start, user/message
  → compaction/enforcement check on projection (tail reminder)
  → request/header + request/attempt
  → stream model response
      → text/reasoning deltas → UI only
      → complete final text → assistant/message
      → final tool call(s) (run_code) → tool/call per outer call
      → execute Python in Monty worker for each outer call in order
           nested binding call → policy → approval? → host tool → tool/result
      → program/end, top-level tool/result per outer call
  → block/completed for the step (always before after-step evaluation)
  → after-step context check (reminder/tier, enforcement, or complete compaction)
  → tool call present? next step : turn/end(complete)
```

The block is completed and recorded before any after-step context evaluation so complete compaction's retained-tail selection and reminder/compactable summaries include the just-finished step. A final-text step appends its `assistant/message` and `block/completed`, then `turn/end(complete)` without a forced compaction because there is no next request. A step that committed assistant content or any outer tool call before cancellation is settled and completed as described under Cancellation; it is a normal compactable block.

- **Streaming:** text and reasoning deltas update the GUI provisionally; only completed content is appended. Tool arguments are assembled at the stream's done event; malformed JSON is a typed error. A step's completed `assistant/message` and all of its outer `tool/call` events are committed in a single atomic write batch so a crash cannot split an assistant message from its tool calls.
- **Tool loop:** requests send `parallel_tool_calls: false`. If a provider returns multiple `run_code` calls in one assistant message, they belong to the same step and block: execute them in order, append one outer `tool/call`/`tool/result` per call, complete one block, and put the block footer only on the last outer result. The loop stops when the model returns no tool call, `max_steps_per_turn` is reached (`limit`), the user stops (`cancelled`), or a failure ends the turn (`error`).
- **Settings changes:** config changes apply to the next request; the in-flight request keeps its snapshot. Changing provider, model, protocol, system prompt, or tools invalidates the prompt cache and opaque provider reasoning items; changes also reset any stateful Responses chain (ADR 0026). The change is logged and the GUI warns.
- **Model selection:** the agent's configured model/reasoning is snapshotted at step start. There is no per-session agent/model override in v1.

## Cancellation (Stop)

Stop is always available while any work is active. It interrupts retry/backoff sleeps, the in-flight model stream, the running Monty program (kill its process tree), pending host tool calls and shell process groups, approval waits, compaction/summarization calls, and model discovery. It appends `turn/end` with reason `cancelled` (or the operation's cancelled/failed event), discards uncommitted partial output, and never auto-retries.

- **Committed work is never orphaned.** Once an `assistant/message` or any outer `tool/call` is committed, the step must settle before `turn/end`: every committed outer `run_code` call gets exactly one `tool/result` (completed calls keep their real result; aborted/unexecuted calls get `is_error: true`, `error_code: "CANCELLED"`), then `block/completed` is appended, then `turn/end { reason: "cancelled" }`. If Stop arrives while the model stream has not committed an assistant message or any tool call, no partial message, result, or block is created.
- **Partial effects are reported.** Cancellation text tells the model the operation was cancelled by the user and that files or other side effects may already have happened; it must inspect before retrying. Completed effects remain in the log.
- **Multiple outer calls.** Completed calls preserve their results; still-running or unstarted calls are settled as `CANCELLED`. One block covers the whole step.
- If the killed worker held prior program state, its replacement adds a `runtime/reset` event (reason `stop`) and the next request includes the reset notice.

## Runtime resets and crash recovery

Python worker state is never restored from the event log. Whenever a worker with prior program state is discarded or replaced — Stop, timeout, output/tool-call limit, worker crash/exit, idle eviction, or tool-set change — or when an app restart finds prior program state in the log since the last reset, the host appends one `runtime/reset { reason }` event (reasons: `stop`, `timeout`, `output_limit`, `tool_call_limit`, `worker_exit`, `idle_eviction`, `tool_set_change`, `app_restart`). A fresh worker with no prior program state and an already-recorded reset are not duplicated.

The projection renders a reset notice as `<harutal-runtime>…</harutal-runtime>` at the reset event's position in the next request (never as a stored `user/message` or system-prompt edit). It names the reason and says variables, functions, and imports from earlier programs are gone while files and session history remain, so the model must re-read files or recreate state before continuing. The notice does not change files or history. It is not independently selectable as a block, but a `runtime/reset` strictly inside a compacted summary span is shadowed with that span; outside a span it remains in projection. Wire placement is specified in [llm.md](llm.md).

**Crash recovery.** When the session writer opens an incomplete session or before accepting the next turn/request, it repairs the longest valid prefix deterministically and append-only:

- every unmatched outer `tool/call` gets a host recovery `tool/result` with `is_error: true`, `error_code: "INTERRUPTED"` and text explaining that the process died and effects may be partial;
- every persisted top-level step with an `assistant/message` or outer `tool/call` gets a missing `block/completed`;
- a turn without `turn/end` gets `turn/end { reason: "interrupted" }`;
- an unclosed compaction gets `compaction/end { status: "failed", error }`; partial prune/summary events from transactions without an `ok` end never affect projection;
- if prior program state was lost, `runtime/reset { reason: "app_restart" }` is appended as usual.

Recovery only appends and is idempotent on repeated opens. Nested program-only calls do not get synthetic results; only model-visible outer calls need wire balance. Crash-recovered blocks drop opaque `provider_items` (per ADR 0025), and if a partial tail ever leaves an `assistant/message` with empty content and zero committed outer `tool/call`s, projection omits that empty assistant wire item. Read-only viewers show the interrupted state without writing; the writer repairs before the next request.

## Context measurement

Harutal performs **zero approximate token estimation** in v1. All token counts use `u64` / `NonZeroU64` (future-proofed for massive windows and long-running sessions):

- **Exact provider usage drives tiers:** Chat Completions unconditionally sends `stream_options: {"include_usage": true}` and reads through `[DONE]` to capture the trailing usage chunk; Responses unconditionally captures `usage` from `response.completed`. The host tracks `last_input_tokens: Option<u64>` from the latest provider `usage` event and evaluates `0.40`/`0.50`/`0.60`/`0.80 * E` solely against it. Whenever a committed compaction (`compaction/end { status: "ok" }`) mutates projection, `last_input_tokens` is invalidated to `None` until the next provider response reports fresh exact usage (so stale pre-compaction counts never falsely trigger a tier). If a server ever omits `usage`, `last_input_tokens` remains `None` (GUI shows `—`; model-initiated `context.compact`, manual Full compaction, and `context_overflow` recovery remain active).
- **Exact projected characters drive local sizing:** `context.stats` block/summary sizes, shrink checks, `max_summary_chars`, and complete-compaction `retain_ratio` tail slicing use exact current projected Unicode character counts (`text.chars().count()`), reflecting prior `drop_tool_results`, image drops, and summary merges. Projected images are counted by exact `count` and `bytes` (no fake `image_token_estimate`). Optional per-block `measured_tokens: Option<u64>` may be populated lazily only when exact consecutive uncompacted provider `usage.input_tokens` deltas are available — never approximated.

Let (all `u64` / `NonZeroU64`):

```text
W      = model context_window (user-set or discovered; fallback 1,000,000)
O      = agent output_limit_tokens (default 128,000; clamped to model max_output_tokens, fallback 128,000)
B      = compaction safety_margin_tokens (default 2,048)
E      = max(0, W - O - B)                  # effective input budget
```

Defaults: `reminder_ratio = 0.40`, `hard_push_ratio = 0.50`, `enforce_ratio = 0.60`, `complete_ratio = 0.80`, `retain_ratio = 0.20` (of current projected characters), `max_summary_chars = 128_000`. Validation requires `0 < reminder_ratio < hard_push_ratio < enforce_ratio < complete_ratio < 1` and `0 < retain_ratio < 1`. On a 1M window (`E = 869,952`) these tier thresholds are about 348k, 435k, 522k, and 696k tokens. Configured/discovered windows below 1M are allowed with a visible warning and recomputed thresholds (if `O >= W - B`, validation warns and prompts the user to lower `output_limit_tokens` / model `max_output_tokens`); invalid thresholds are clamped and warned. `context.stats` exposes exact provider `last_input_tokens`, compactable block index, and live summary index, with per-block/per-summary detail only for a requested range.

## Blocks, summaries, footers, and ranges

A **block** is one completed top-level step: the assistant message, its outer `run_code` call(s), the program run(s), and all nested tool calls/results produced in that step. Nested tool calls inside one program are not separate blocks, and multiple outer calls returned in one assistant response are one block. A completed step with no tool call (for example a final-text answer) is also a block; it has zero tool results, so `drop_tool_results` leaves it unchanged and only `remove_block` can compact it. A step settled by Stop or crash recovery after committed content is also a block.

Completed blocks get 0-based sequential ids `b0`, `b1`, `b2`, ... in completion order; ids are stable for the session and recorded in a durable `block/completed` event with first/last seq, exact character count at completion (`chars: u64`), nested tool counts, and a bounded one-line preview. A block in progress, the protected current user message, and the system prompt are protected and cannot be compacted. The protected current user message is the active turn's `user/message`, or the most recent `user/message` during manual Full compaction while idle. User messages are not blocks: a non-active user message strictly inside a summary span is shadowed with the span, and images in it disappear with the message. The active/protected message is never shadowed and its images stay protected.

**Block footers.** For each outer `run_code` result, truncate tool result content to the model-visible 64 KiB limit first (1/3 head + 2/3 tail on UTF-8 line boundaries with exact omitted lines/bytes marker), then append one immutable bare block-id footer to the final outer result of the block: `[block b14]` (block id only — no approximate token counts). The footer is included before the result is ever sent, is never truncated, and never changes while the block remains visible. Final-text blocks have no `run_code` result and therefore no inline footer; their ids appear in `context.stats`/reminders. Footers are omitted once the block is shadowed/removed. When `drop_tool_results` replaces an outer result, the placeholder names the block id, call id, and original seq and points to `context.recall`; no separate footer is appended to a dropped result.

**Summaries.** `compaction/summary` events are re-compactable units with a required `block_range: { from, to }` covering every original block id folded into them, and exact character length `chars: u64`. The projection appends an immutable bare tag `[summary b0–b39]` at the summary position (no approximate token counts). A live summary is selected as a whole by a range whose endpoints contain its entire `block_range`; a partial overlap is rejected with a typed error that tells the model to start at the summary's start or after its end. A range may select only live summaries to consolidate them. When a new summary shadows old summaries, its `shadowed_seqs` includes each subsumed summary's own event `seq`, its `anchor_seq`, and the transitive closure of its shadowed seqs, and its `block_range` is the continuous union of covered original blocks. Complete compaction treats live summaries as indivisible units and never splits one across the retained boundary.

Ranges are inclusive intervals in block-number order: `from` and `to` are completed block ids whose numeric suffixes satisfy `from_n <= to_n`. A range selects currently live compactable blocks inside the interval and currently live summaries whose `block_range` lies wholly inside it; blocks already removed are represented through their live summary, and blocks/summaries already shadowed are skipped. Multiple non-overlapping ranges in one call may leave untouched blocks between them (gaps between separate ranges are allowed). A range with unknown or uncompleted endpoints (beyond the highest completed `block_id`, including the in-flight step) is rejected and never clamped; a range that selects no live block and no live summary, has a malformed or reversed endpoint, or overlaps another range in the same call is rejected. Partial overlap with a live summary is rejected as above.

**Head absorption (model `remove_block`) and `AGENTS.md` refresh.** Live blocks and live summaries form the ordered sequence of **compactable units**; the **first compactable unit** is always either live block `b0` or the unique live summary starting at `b0` (`block_range.from == "b0"`). If and only if a model-called `context.compact` range that performs `remove_block` selects the **first compactable unit** (equivalently, `from == "b0"`), the span is extended backward over the protected-free non-compactable prefix strictly before that first unit: all leading non-active `user/message`s and `runtime/reset`s at the head of projected history are absorbed into the same summary. Head absorption **never** silently swallows an unselected live summary — a range starting after a leading summary (e.g. `from == "b20"` after `[summary b0–b19]`) leaves the leading summary and anything before it untouched. The new summary is anchored at the earliest absorbed event and its `block_range` begins at `b0`. The backward extension stops at any protected message; protection always wins. The rule does not apply to `drop_tool_results`-only ranges, to ranges with `from != "b0"`, or to host complete compaction (which always summarizes from the prefix). Whenever any committed compaction (`compaction/end { status: "ok" }`) replaces the first compactable unit — model `remove_block` with `from == "b0"` or complete compaction covering `b0` — the host also re-reads the `AGENTS.md` chain from disk after commit (outside the shrink check) and appends a new `instructions/snapshot` event if its `sha256` changed since it was last placed into context; `instructions/snapshot` itself is never shadowed by head absorption.

`context.stats(range=...)` returns exact provider-reported token/budget state (when available) plus aggregate compactable block and live-summary character counts, with per-unit detail only for a requested range:

```json
{
  "last_input_tokens": 412800,
  "context_window": 1000000,
  "output_limit_tokens": 128000,
  "effective_input_tokens": 869952,
  "reminder_ratio": 0.40,
  "hard_push_ratio": 0.50,
  "enforce_ratio": 0.60,
  "complete_ratio": 0.80,
  "images": { "count": 3, "bytes": 1830412 },
  "compactable": { "from": "b3", "to": "b87", "count": 85, "chars": 240000, "tool_results": 140 },
  "summaries": { "count": 1, "chars": 7200 }
}
```

With no `range`, no per-block/per-summary rows are returned; `last_input_tokens` is `null` before the first provider `usage` or right after a committed compaction until the next response; `compactable` aggregates live blocks (`from` and `to` are `null` when `count == 0`, with exact current projected `chars`), and `summaries` aggregates live summaries (`count`, exact current `chars`). With `range: { from, to }`, it adds `range: { from, to, chars, tool_results, blocks: [{ id, chars, measured_tokens?, tool_results, tools, preview }], summaries: [{ block_range, chars }] }` for live blocks inside the interval and every live summary **intersecting** the interval (returning each summary's full `block_range` so the model can inspect exact boundaries without triggering partial-overlap errors); `preview` is the bounded one-line preview from `block/completed`, and `measured_tokens` is omitted/`null` unless an exact consecutive uncompacted provider `usage` delta exists. All `chars` values are exact current projected Unicode character counts. `images` counts projected user-message images that have not been replaced by placeholders or shadowed and their total bytes; images are not block-scoped. Default stats/reminder output stays bounded regardless of block count.

## Coding SelfCompact rubric

The harness prompt and reminder text include a short advisory rubric:

- **Compress (green light):** (C1) a subtask, exploration, or bug fix reached a closed unit; (C2) bulky tool outputs or dead ends reduce cleanly to exact facts — paths, symbols, commands, decisions, errors fixed; (C3) batch enough freed tokens (roughly 50k–100k) that one cache-prefix reset is worthwhile.
- **Suppress (red light):** (N1) mid-edit or mid-debug when recent exact lines, diffs, or stack traces are actively needed; (N2) stuck or looping — diagnose first and never summarize away an undiagnosed failure.

The rubric is advisory; mechanical thresholds still protect the window and it never overrides user instructions, protected-prompt rules, or required preservation of user corrections and instructions in summaries.

## Agent-driven block-range compaction

- **Reminders (soft/hard).** Reminder text is ephemeral: `compaction/reminder` events are log-only and are never projected at historical positions (ADR 0025/0027). A reminder event records `{ tier: "soft" | "hard" | "enforced", message, input_tokens, effective_input_tokens, images, compactable, summaries }` using the exact provider-reported `input_tokens: u64`. Soft tier starts at `>= reminder_ratio * E`; hard-push tier at `>= hard_push_ratio * E` uses harsher wording. In stateless mode the host appends the currently due reminder at the **request tail** on every request while due. In stateful Responses mode, input persists in the provider chain: send the reminder once when the tier first rises on the current chain (highest applicable tier only if a tier is skipped), or once on the first request of a new chain if the tier is still due; do not repeat an unchanged tier. Between transitions use `context.stats`/`context.recall` for fresh state. Reminders include the aggregate block and live-summary counts/chars, image counts, the coding rubric, and hints to use `context.stats`/`context.compact`/`context.recall`.
- **Tool.** At any time the model may call `context.compact(ranges=[...], drop_images_before="bN" | "active")` from a program (at least one of `ranges` and `drop_images_before` is required).
  - Each range selects live blocks and live summaries by inclusive ids `{ from, to }` and sets at least one action:
    - `drop_tool_results = true`: replace every currently un-dropped outer tool result in every selected block with a short recoverable placeholder naming the block id, dropped call id, original seq, and `context.recall(block_id=...)`, for example `[block b14 · tool result dropped (call call_..., seq 43); use context.recall(block_id="b14")]`. Selected blocks without live tool results and live summaries are unchanged by this action. A `drop_tool_results`-only range matching zero currently un-dropped outer tool results is rejected with `NOOP_COMPACTION`.
    - `remove_block = true` with `summary = "..."`: replace the selected span with one summary. The summary is required when `remove_block` is true, forbidden otherwise, non-empty, at most `max_summary_chars` (`128,000` Unicode chars), and must be strictly smaller in exact Unicode character count than everything the span removes (selected blocks, selected live summaries, and folded non-active user/reset content — when the span shadows one or more images, any non-empty summary `<= max_summary_chars` satisfies the shrink check). The span covers selected blocks/live summaries, every non-active user message and runtime reset inside it, and — by the head-absorption rule — the protected-free non-compactable leading prefix when the first compactable unit (`from == "b0"`) is selected (never silently swallowing an unselected live summary). Its anchor is the earliest shadowed seq. The new summary records `block_range` covering the continuous union of original blocks, and exact character length `chars: u64`. The summary may be a triple-quoted Python string. V1 uses inline summaries only; no host warm-KV summarization.
    - `drop_tool_results` and `remove_block` may be combined; removal shadows the whole span, so dropped-result placeholders are not separately projected for it. A combined range remains valid when removal changes history even if no live tool result remains.
    - A summary span may not bridge a protected message (active or idle-current user message). A range that would do so is rejected with a typed validation error; the model may send separate non-overlapping ranges on each side in the same batch.
  - `drop_images_before = "bN"` replaces every image block in user messages whose seq is strictly before block `bN`'s first seq with a recoverable text placeholder naming the attachment; text blocks are preserved. It never affects the active/protected user message. The block id must have a `block/completed` record, even if its content was later shadowed/removed by an earlier `remove_block`; the cutoff uses the immutable `first_seq` from `block/completed`.
  - `drop_images_before = "active"` resolves at call time to the active user message's seq and replaces image blocks in every user message with seq strictly before it; the active user message's own images stay protected. It covers a cancelled turn with images and no later completed block. When idle manual Full runs there is no active user message; no implicit image drop targets the latest user message.
  - `context.recall(block_id="b14", offset=0, limit=8000)` is a separate read-only host tool (see [tools.md](tools.md)) that reconstructs original block text from the append-only log, including compacted blocks and blocks inside merged summaries. Shadowed `user/message` events remain inspectable in the log/GUI and are not directly addressed by `context.recall(block_id=...)` in v1.
- **Validation and atomic application.** The host rejects malformed, reversed, unknown, or uncompleted range endpoints (beyond the highest completed `block_id`, never clamped), ranges selecting no compactable blocks or live summaries, overlapping ranges (non-overlapping ranges with untouched blocks between them are allowed), partial overlap with a live summary, invalid action combinations, oversized (`> max_summary_chars`) or non-shrinking summaries (against current projected Unicode characters), `NOOP_COMPACTION` batches/ranges, an unknown or never-completed `drop_images_before` block, a `drop_images_before` that matches no undropped image, an invalid cutoff value (anything other than `"bN"` or `"active"`), a range span crossing a protected message, or any attempt to affect the protected current user message, system prompt, or in-flight step. Rejected validation appends no events, resets no stateful chain, and does not satisfy enforcement. Accepted batches apply atomically: `compaction/start { trigger: "model_blocks" }`, then `compaction/prune` events (dropped tool results with block id; dropped user images with target `user/message` seq and no block id), and/or one or more `compaction/summary` events (`compaction_id`, required `block_range`, `anchor_seq`, `shadowed_seqs` including subsumed summaries' event seqs/closures and folded user/reset seqs, `text`, exact `chars: u64`, optional `chars_freed`/`model`), then `compaction/end { status: "ok" }`. Shadowed user messages need no separate image-prune event; their images are omitted with the message. Originals remain in the log. Invalidate cached `last_input_tokens` to `None` (pending the next provider `usage`), clear reminder/enforcement state, and reset any stateful Responses chain only on a committed `ok` transaction (ADR 0026/0028).

## Enforcement tier (v1)

At exact provider-reported `last_input_tokens >= enforce_ratio * E` (after a completed step and its `block/completed`), the next model step runs under enforcement, in addition to the hard-push reminder text at the tail:

- Tool calls run normally under policy, approvals, and limits (including `context.recall`); they are not blocked by enforcement.
- A completed step's output is never withheld or removed from projection. Disk, Monty worker, history, and any stateful Responses chain stay in sync with the model's visible output.
- A step satisfies enforcement only by committing a valid, effective `context.compact` (`compaction/end { status: "ok" }`) somewhere in that step. A rejected call or `NOOP_COMPACTION` does not count, does not clear violation state, and does not reset a stateful chain. On success, `last_input_tokens` is invalidated to `None` until the next provider response, and the step's output (including tool results and updated compaction state) is delivered to the model in the next request under the newly compacted projection; the in-flight step itself is never shadowed by that compaction.
- If the completed step ends without a valid committed compaction, append audit-only `compaction/violation { step_id, reason }` (e.g. `no_compaction`, `invalid_compaction`) and, before the next model request, append one enforced tail notice: the previous step did not commit `context.compact` and the next step must commit a valid compaction or complete compaction will run automatically.
- If that next non-final step also commits no valid compaction, the host runs complete compaction before the following request. A final-text answer ends the turn and does not trigger an extra summarization request. A valid compaction clears the violation state; enforcement reapplies only if fresh provider-reported `input_tokens` remain at or above the enforce threshold.
- `compaction/violation` is audit-only and never changes projection or history. Stop cancels pending compaction as usual; completed side effects and output remain consistent.

## Complete compaction (fallback and manual)

Complete compaction is host-driven. It triggers when:

- after a completed step (with `block/completed` already appended), `auto = true` and exact provider-reported `last_input_tokens >= complete_ratio * E`;
- a model request returns a context-overflow error (one compaction retry per request); or
- the user invokes **Full compaction** from the GUI context meter, including while idle.

Algorithm:

1. Select the retained suffix, always keeping at least the newest complete block and treating live summaries as indivisible (either wholly retained or wholly summarized). Retention depends on trigger:
   - `threshold` (`>= complete_ratio * E`) and `overflow`: keep the newest complete blocks and live summary units whose exact current projected Unicode characters are at most `retain_ratio * current_compactable_and_summary_chars` (unified exact formula that always compacts cleanly even when `W` was overestimated or fell back to 1M);
   - `manual_complete` ("Full compaction", including idle): retain only the newest complete block (plus the protected current prompt), regardless of `retain_ratio`.
   Never retain/compact the in-flight step or system prompt. The prefix is everything before the retained suffix.
2. Identify protected messages in the prefix: during a turn the active `user/message`; for manual Full while idle, the most recent `user/message` as the current prompt. Partition the prefix at those protected messages. Each protected-free segment that contains at least one selected complete block or live summary is summarized into its own span; non-active user messages and runtime resets in the segment are folded into that span (including the first message(s) of the session). A protected message itself is never shadowed. If no segment contains an eligible block or live summary, fail with a typed error and change nothing. Older turns' user messages, resets, images, and live summaries wholly in a span are shadowed; retained-message images remain.
3. Build one bounded summarization request per span from the currently projected span content (including live summary text and shadowed user/reset content) plus the fixed template: Goal; Constraints & Preferences; Progress; Outstanding Work; Key Decisions; Next Steps; Critical Context. Preserve exact paths, commands, errors, identifiers, numbers, user instructions, and user corrections. Image blocks in the span are represented only as short text placeholders naming the attachment, never image bytes. The summarizer sees no tools; the wire request uses `output_limit_tokens` clamped to model `max_output_tokens`, while `max_summary_chars` (`128,000`) caps the returned summary text itself; Stop cancels it.
4. Append `compaction/start { trigger: "threshold" | "overflow" | "manual_complete" }`, then for each span a `compaction/summary { compaction_id, block_range, anchor_seq, shadowed_seqs, text, chars, chars_freed, model }`, then `compaction/end { status: "ok" }`. Each summary must be at most `max_summary_chars` and strictly smaller in exact Unicode characters than the span current projected characters it removes (or any valid summary when the span shadows images). No automatic image-prune events are emitted for messages shadowed by the span; images in retained user messages stay unless explicitly dropped. If any span is empty, fails, or does not shrink, append `compaction/end { status: "failed", error }` and leave history unchanged; the turn ends with a typed error (or, for the overflow path, fails after the existing request error).
5. The projection emits each summary (with its bare `[summary bI–bJ]` tag) at its `anchor_seq`, shadows all span seqs, applies explicit prune replacements, and omits shadowed user messages/images. Originals remain inspectable in the event log. Cached `last_input_tokens` is invalidated to `None` until the next provider response, and any stateful Responses chain resets (ADR 0026).
6. For overflow recovery, retry the failed request once after successful compaction. A second overflow or a failed compaction ends the turn with a typed error.

**Manual Full while idle.** There is no active turn; the most recent user message is the protected current prompt. The host summarizes every eligible span before the retained suffix, folding older turns' user messages, runtime resets, and live summaries into one or more summaries while retaining at least the newest complete block and the current prompt. A blocks-only summary before the current prompt and a later summary after it are ordered around that prompt; no summary anchored before the prompt may contain work done after it. If no complete block is eligible, fail with a typed error and change nothing.

## Model history projection

The model sees the system prompt, projected history, and the active reminder at the tail when due. Projection rules:

- Walk events in `seq` order. Only transactions with `compaction/end { status: "ok" }` are active. Process committed `compaction/summary` events in chronological `event.seq` order: each `compaction/summary` shadows its `shadowed_seqs` (including any subsumed summary's own event `seq`, `anchor_seq`, and transitive shadowed seqs) and emits its content plus frozen tag at `anchor_seq`; any earlier active summary whose event `seq` or `anchor_seq` is shadowed becomes inactive, so a newer merge at the same `anchor_seq` deterministically supersedes it. `compaction/prune` replaces `target_seq` content with its placeholder. Newest active replacement wins; originals are skipped. `compaction/violation` is audit-only and never withholds or changes projection.
- `user/message` becomes a user message, with image blocks resolved to session blobs and sent as inline image content parts. A shadowed user message is skipped entirely, including its images. If any projected image is present and the current model's `image_input` capability is false, request assembly fails with typed `CAPABILITY_UNSUPPORTED`; images are never silently omitted.
- `assistant/message` becomes an assistant message; its `tool/call` and `tool/result` events become the protocol's function call and tool result. Only outer `run_code` calls/results are model-visible; nested host tool calls stay inside the program result and the session log. Multiple outer calls in one step are emitted in order with one result each.
- On first projection of an actual outer `run_code` result, truncate its content to 64 KiB (1/3 head + 2/3 tail on UTF-8 line boundaries), then append the block's bare `[block bN]` footer only to the final outer result (ADR 0024/0028). Dropped tool results emit the recoverable placeholder naming the block id instead of original content plus footer. Footers disappear when the block is shadowed/removed. No footer is synthesized for final-text blocks.
- Summaries are emitted as tagged user content (`<compacted-summary>...</compacted-summary>`) per the wire mapping in [llm.md](llm.md); they are never a custom role and carry no provider items.
- Reminder events are log-only; **no `compaction/reminder` is emitted at its historical position**. In stateless mode the host appends exactly one currently active reminder at the request tail when due. In stateful Responses mode the reminder is appended only on a tier transition or on the first request of a new chain when still due (ADR 0027). Wire placement follows [llm.md](llm.md).
- A `runtime/reset` event injects its host runtime notice at its position (unless shadowed by a span), rendered as `<harutal-runtime>...</harutal-runtime>` and attached per the wire mapping; it is never a `user/message` or system instruction. `system/message` is not part of history; the current rendered system prompt is sent separately at the start (and included per stateful request as required). Similarly, only the newest `instructions/snapshot` (the pinned `AGENTS.md` chain) is projected right after system prompt and tools as `<project-instructions>...</project-instructions>` (coalesced with any leading user-role item while preserving image parts, or omitted when empty); older snapshots are audit-only and never replayed historically.
- `tool/call`, `tool/result`, and `assistant/message` carry opaque provider items tagged with origin `{provider, base_url, model, api, prompt_sha256, sdk_sha256}` and anchored to their block. Replay in order only when origin/config matches and the containing block is untouched in projection. Drop only items belonging to blocks altered/removed by compaction, or all items on provider/base URL/model/protocol/instructions/tools/SDK changes; earlier-block compaction, earlier tool-result pruning, user-message shadowing, and image drops never invalidate untouched later/active-turn items (ADR 0025). Never send a provider item across origins.
- The projection is deterministic for a given log and `ok` transaction set. The GUI's read-only event view may show shadowed events and partial/failed compaction transactions.

## Errors and limits

- A failed model request is shown inline; the turn ends with `error` unless a retry is pending. Retries follow [llm.md](llm.md). A failed program is a `run_code` error result returned to the model when the worker remains healthy; a dead worker is restarted on the next step with a `runtime/reset` notice when it held prior state.
- `max_steps_per_turn` ends the turn with reason `limit`. Runtime/tool limits and their error codes are in [tools.md](tools.md).
- No skill suggestions, memory writes, RLM calls, teammates, or background jobs run in v1.

## Tests

Behavioral instructions and the full edge-case list are in [compaction-behavioral-tests.md](compaction-behavioral-tests.md). Required runtime coverage includes:

- Turn/step lifecycle with a mock LLM server: text-only turn, user-image turn, multi-step tool loop, multiple `run_code` calls in one response, max-step limit, error, Stop during stream/retry/program/tool/approval/compaction; `block/completed` precedes after-step evaluation and final-text blocks get no forced compaction; committed cancelled/crashed steps are settled, blocked, and compactable.
- Spans, head absorption, and `AGENTS.md` refresh: interior non-active user messages and runtime resets shadowed; if-and-only-if head absorption for `remove_block` ranges selecting the first compactable unit (`from == "b0"`, whether live `b0` or leading summary `[summary b0–bN]`, including first messages and leading final-text blocks, and never silently swallowing an unselected leading summary when starting at `bN+1`); protected-message boundaries; `AGENTS.md` pinned after system+tools across mid-session edits and refreshed via `instructions/snapshot` when the first compactable unit is replaced (without invalidating untouched later blocks' `ProviderItem`s); complete compaction and idle Full summary segmentation/retention.
- Summaries: required `block_range`/tags (`[summary bI–bJ]`), strict selection and partial-overlap rejection, merging summaries with blocks or other summaries, complete compaction subsuming whole summaries, stats summary rows/chars, recall through merged summaries.
- Footers and truncation: bare `[block bN]` footer after 64 KiB truncation, never clipped, dropped placeholders with block id/recall, multiple outer results and last-only footer.
- Cancellation/recovery: `CANCELLED` and `INTERRUPTED` result codes, missing block/turn repair, idempotent recovery, unclosed compaction transactions ignored and failed on recovery, wire-balanced next requests.
- Validation/enforcement: `NOOP_COMPACTION`, exact current-char shrink checks & `max_summary_chars`, exact provider `usage` (`u64`) cleared on committed compaction, rejected/no-op calls not counting for enforcement or chain resets, final-text exception, idle Full behavior.
- Wire mapping: summary as tagged user content; runtime/reminder suffix on trailing tool result or tagged user text; no new roles; coalescing; stateful/stateless reminder behavior; unconditional `stream_options.include_usage: true` on Chat Completions.
- Images and fs: image count/byte accounting, images removed with shadowed messages and retained in protected prompts, `fs.glob`/`fs.grep` ignore defaults, `fs.read` binary/UTF-8 rejection.
