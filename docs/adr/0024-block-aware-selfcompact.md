# ADR-0024: Block-aware SelfCompact refinements and v1 thresholds

- **Status:** Accepted
- **Date:** 2026-12-23
- **Deciders:** Harutal maintainers
- **Amends:** [ADR 0007](0007-agents-rlm-teams-compaction.md), [ADR 0017](0017-v1-bootstrap-scope.md)
- **Amended by:** [ADR 0027](0027-compaction-stateful-shell-credentials-corrections.md) — enforcement no longer withholds step output; violation is audit-only; [ADR 0028](0028-compaction-spans-summary-recompaction-and-recovery.md) — summary selection/tags/re-compaction, current-token stats, no-op rejection, head absorption, footers after truncation, multi-call blocks; [ADR 0035](0035-block-id-spelling.md) — block ids are written `block N` (`bN` accepted as an alias)
- **Related:** [ADR 0025](0025-block-scoped-reasoning-and-reminders.md), [design/agent-runtime.md](../design/agent-runtime.md), [design/tools.md](../design/tools.md), [design/sessions.md](../design/sessions.md)

## Context

Review of v1 compaction found that the model could not reliably map block ids (`b0`, `b1`, …) to transcript content, lacked guidance on when block-range compaction is worthwhile, could not retrieve content after dropping it, and used thresholds calibrated for smaller context windows. Block-range SelfCompact is the right v1 mechanism, but it needs observability, a compact coding rubric, recall, and thresholds suited to the current 1M-context model class.

The user confirmed that as of December 2026, the target model class (DeepSeek V4.1 Flash-class and 30B–100B SOTA models) supports 1M context; smaller local models are expected to catch up within six to twelve months. V1 therefore treats 1,000,000 context as the documented baseline/fallback while still allowing smaller windows with an explicit warning.

## Decision

### Block footers and stats previews

- Record one durable `block/completed` event when a top-level step completes: `block_id` (`bN`), first/last seq, exact character count at completion (`chars: u64`), counts of nested host tools by canonical name, and a one-line preview.
- When a block's outer `run_code` result is first shown to the model, truncate the result to the 64 KiB model-visible cap first, then append a tiny host-owned footer naming only the block id to the final outer result (multiple outer calls in one step form one block): `[block b14]`. The footer is included before the block is ever sent, never clipped or updated afterward, so it is KV-cache-safe, and carries no approximate token counts.
- A completed step with no tool call (a final-text block) has no `run_code` result to footer. Its id and preview appear in `context.stats` and reminders; no synthetic message is inserted after the final answer.
- `context.stats(range=...)` rows include `id`, current exact projected `chars`, optional lazy exact `measured_tokens` (derived strictly from consecutive uncompacted provider `usage` deltas when available, never approximated), tool counts, image counts/bytes where relevant, and a bounded one-line preview. Stats also expose live summaries (`summaries: {count, chars}` aggregate and range rows by `block_range`), and summaries carry an immutable tag `[summary b0–b39]`; default aggregate/reminder summaries remain bounded and do not enumerate every block (ADR 0028).

### Coding SelfCompact rubric

The harness prompt and reminders include a compact advisory rubric:

- **Compress (green light):** (C1) a subtask, exploration, or bug fix is a closed unit; (C2) bulky tool outputs or dead ends reduce cleanly to exact facts — paths, symbols, commands, decisions, errors fixed; (C3) the freed content clearly outweighs the retained suffix it invalidates for the remaining work: any committed edit (`remove_block`, `drop_tool_results`, `drop_images_before`) resets the provider prompt cache from the earliest changed content, so the next request re-reads the suffix after that point uncached once. Use `context.stats` (`last_cached_input_tokens`, `chars_freed`, range `chars`) to compare freed content with the retained suffix and remaining steps; when cache hits are high and few steps remain, defer unless forced, and when many steps remain or freed content greatly exceeds the retained suffix, compact. Do not apply a cache penalty when cache telemetry is absent or zero (**amended 2026-12-26** from the original 50k–100k freed *tokens* wording after live measurement — see [dogfood-findings.md](../plans/dogfood-findings.md); **further amended 2026-12-29** to replace the absolute 100k–200k character heuristic with earliest-changed-position, cache-telemetry, and remaining-work guidance — see [cache-aware-compaction.md](../research/cache-aware-compaction.md)).
- **Suppress (red light):** (N1) mid-edit or mid-debug when recent exact lines, diffs, or stack traces are actively needed; (N2) stuck or looping — diagnose first and do not summarize away an undiagnosed failure.
- **How to compact:** compact the blocks least relevant to the current task (bulky material already distilled into facts, dead ends, superseded explorations), keep the blocks the current work still depends on live, prefer `drop_tool_results` when only tool output is bulky (no summary output, user messages preserved) and `remove_block` when assistant text or code also needs compressing, and note that late edits only invalidate the suffix after them; never let cache cost block enforcement, complete-threshold, overflow, or manual Full compaction. Keep a **recall map** in the summary naming the block ids that still hold material (`b14: …`) since `context.recall(block_id=...)` returns any block's original text, compacted or not (**amended 2026-12-27**: the model picks blocks by relevance, not recency — the oldest blocks are not privileged; any live block range may be compacted; **amended 2026-12-29**: mask-vs-summarize and cache-safety guidance added — see [cache-aware-compaction.md](../research/cache-aware-compaction.md)).

The rubric is advisory; mechanical threshold rules still enforce memory bounds. It never overrides user instructions or active-step protection.

### Lossless recall

- Add a read-only native context tool `context.recall(block_id, offset?, limit?)`, generated in the SDK as keyword arguments (`tools.context.recall(block_id="b14", offset=0, limit=8000)`).
- It reconstructs a deterministic text rendering of the block's original model-visible content from the append-only session log, including tool results and blocks already dropped or removed by compaction. It includes assistant text, tool call names/arguments, and tool results; it does not recall provider-hidden reasoning items or inline image bytes (images render as placeholders).
- Offsets and limits are Unicode character counts; default limit 8,000 chars, max 16,000 chars per call. Result: `{block_id, text, offset, total_chars, truncated}`. Unknown/uncompleted block ids return typed `UNKNOWN_BLOCK`; offset past end returns empty text and metadata.
- Original content is redacted and treated as untrusted tool output; recall has no side effects, is bounded by normal tool-call/output limits, and counts as a tool call. It works for compacted blocks because originals remain in the append-only log.

### Thresholds, baseline, and three tiers in v1

- Effective input budget remains `E = max(0, W - O - B)` with all token counts stored as `u64` / `NonZeroU64`: `W` context window, `O` agent output limit (default `128,000`; clamped to model `max_output_tokens`), and `B` safety margin (default `2,048`). There is no approximate token estimator; thresholds are evaluated solely from exact provider-reported `usage.input_tokens` (cleared on committed compaction until the next response reports fresh usage).
- **Context window baseline/fallback:** `W = 1,000,000` (and unknown-model `max_output_tokens` fallback `128,000`) for unknown/unconfigured models. Smaller configured/discovered windows are allowed; the GUI shows a visible warning when `W < 1,000,000` (and when `O >= W - B`, prompting the user to lower `output_limit_tokens` / `max_output_tokens`) and recomputes/clamps thresholds. (User correction 2026-12-23: SOTA 30B–100B models target 1M; 128k should not be the baseline.)
- **Thresholds (amended 2026-12-27 — native-window accounting and exact-token overrides):**
  - Context usage and percentage thresholds count toward the model's total native context window `W` (default `1,000,000`), while live available input budget `E = max(0, W - O - B)` and remaining live context (`E.saturating_sub(input_tokens)`) remain explicitly surfaced alongside `W`.
  - Default escalation thresholds remain `reminder_ratio = 0.40`, `hard_push_ratio = 0.50`, `enforce_ratio = 0.60`, `complete_ratio = 0.80`; `retain_ratio = 0.20` (of current projected characters); `max_summary_chars = 128_000` (exact Unicode characters).
  - Each of the four escalation thresholds accepts either a finite ratio in `(0, 1)` (entered as `%` or decimal in the GUI, serialized as a TOML float) **or** an exact positive `u64` token count (entered as a plain integer in the GUI, serialized as a TOML integer).
  - Resolved token thresholds evaluate `ceil(W * ratio)` for ratios or the exact token count directly, and cap against live input budget `E` (`complete = min(raw_complete, E)`, cascading monotonically downward) so compaction still triggers before exhausting `E`. On a 1M window (`E = 869,952`) the default tiers are exact `400,000`, `500,000`, `600,000`, and `800,000` tokens. Whenever any configured threshold exceeds `E`, the GUI displays a visible warning. Validation enforces strict ascending order across configured thresholds (and against the active model's `W` when mixing ratios and exact tokens); all are GUI-editable.
- **Three-tier escalation is in v1:**
  - **Soft reminder (`>= reminder`):** advisory reminder with aggregate blocks/images and rubric.
  - **Hard push (`>= hard_push`):** harsher reminder text; tool calls still run normally.
  - **Enforced (`>= enforce`):** tools still run under normal policy. A step satisfies enforcement by committing a valid `context.compact` somewhere in that step; its output otherwise remains visible and is never withheld (raw events and side effects stay in sync). If the step ends without a valid compaction, a `compaction/violation { step_id, reason }` is logged and one enforced tail notice is appended before the next request; if that next non-final step also commits no valid compaction, the host runs complete compaction before the following request. A final-text answer ends the turn without an extra summarization request. Enforcement reapplies only if fresh provider-reported `input_tokens` remain at or above the enforce threshold (ADR 0027).
  - **Complete compaction (`>= complete`), overflow, or manual Full:** host-owned complete summary as already specified.
- Inline model-written summaries remain required for `remove_block`; summary spans fold non-active user messages/resets, a range selecting the first compactable unit (`from == "b0"`) absorbs the protected-free non-compactable head prefix (never silently swallowing unselected summaries) and refreshes `AGENTS.md` if changed on disk, live summaries are re-compactable by `block_range`, partial overlap/no-op calls are rejected, and the shrink check uses exact current projected character counts (ADR 0028). The coding rubric guides selection.

### Deferred

- `summary=None` with `focus=...` warm-KV host summarization inside `context.compact` is **deferred to post-v1**. V1 uses inline summaries, complete compaction fallback, and recall; adding a re-entrant model call inside a tool binding is not needed to validate the loop.

## Consequences

- Block footers add roughly 10–20 tokens per tool-step block in exchange for reliable ids and far fewer blind-compaction errors.
- `context.recall` restores access to compacted detail at the cost of explicit tool calls and context tokens; callers must page with offset/limit.
- Ratio thresholds keep behavior coherent from 1M down to smaller windows, with explicit warnings for sub-baseline windows.
- Enforcement adds complexity and is implemented after soft/hard reminders and complete fallback pass their tests; it never withholds output, so projection, side effects, Monty state, and stateful chains stay in sync; it remains v1 scope.

## Alternatives considered

| Alternative | Why not chosen |
|---|---|
| Fixed token thresholds (400k/500k/600k/800k) | Only make sense at 1M; ratios scale automatically and produce those values on 1M. |
| Keep 128k fallback | Underestimates the target model class as of Dec 2026; conservative fallback caused premature compaction. Smaller windows remain supported with warning. |
| No per-block footer | Model must blindly count or guess block ids, making block-range compaction unreliable. |
| Recompute footers later | Rewrites model-visible history and breaks KV-cache stability. |
| Warm-KV host summarization in v1 | Re-entrant model call/retry/Stop/cost/prefix complexity; inline summaries + complete fallback + recall cover v1. |
| Return full block text from recall | Unbounded context growth; paged offset/limit keeps usage explicit and bounded. |
| Footer on final-text steps via fake messages | Adds role confusion after the final answer; stats/reminders expose those ids. |

## References

- [ADR 0007](0007-agents-rlm-teams-compaction.md), [ADR 0017](0017-v1-bootstrap-scope.md), [ADR 0025](0025-block-scoped-reasoning-and-reminders.md), [ADR 0027](0027-compaction-stateful-shell-credentials-corrections.md)
- [design/agent-runtime.md](../design/agent-runtime.md), [design/tools.md](../design/tools.md), [design/sessions.md](../design/sessions.md)
