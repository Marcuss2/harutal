# ADR-0034: Compaction reminder cadence and compact timeline rows

- **Status:** Accepted
- **Date:** 2026-12-26
- **Deciders:** Harutal maintainers
- **Amends:** [ADR 0025](0025-block-scoped-reasoning-and-reminders.md), [ADR 0027](0027-compaction-stateful-shell-credentials-corrections.md), [ADR 0024](0024-block-aware-selfcompact.md)
- **Related:** [design/agent-runtime.md](../design/agent-runtime.md), [design/gui.md](../design/gui.md), [design/skills-and-config.md](../design/skills-and-config.md), [design/llm.md](../design/llm.md)

## Context

ADR 0025/0027 made reminders transition-only in stateful Responses mode but let stateless requests repeat the currently due reminder at the request tail **on every request while due**. On a provider that is effectively always stateless — Fireworks Nexus is zero-data-retention, so `response_state = "autodetect"` settles on stateless there (ADR 0031) — a long turn at the soft tier therefore appended the same reminder to every single request after each tool call. The model saw the identical reminder again and again, each repetition added tail tokens that invalidated the cached prefix, and the session log filled with one `compaction/reminder` row per step.

Two UI problems came from the same dogfooding session: the timeline rendered every reasoning block, program card, and nested tool call as a large grouped card with an extra "Details" row, so a turn occupied a lot of vertical space compared to the DeepSeek harness's one-line entries; and the reminder audit entry was a bare weak text label rather than a real block.

## Decision

- **Per-tier token interval for repeated reminders.** New setting `compaction.reminder_interval_tokens` (integer, default `50_000`, `0` = repeat on every due request, live, validated `>= 0`). In stateless mode a reminder is delivered when no reminder has been delivered yet, when the tier rises (soft → hard → enforced), or when the exact provider-reported `input_tokens` has grown by at least `reminder_interval_tokens` since the last delivered reminder. Stateful Responses keeps its transition-only rule (ADR 0027) and is unaffected.
- **Tracked by exact provider tokens.** `ReminderState` records the `input_tokens` of the last delivered reminder; a committed compaction resets the state, so the first reminder after compaction is delivered as soon as the tier is due again. Enforcement is unchanged: `enforce_ratio` still arms enforcement on the step where the tier is reached, and violations still log and escalate independently of reminder delivery.
- **Reminder audit rows are blocks.** The `compaction/reminder` timeline item renders as its own compact block (tier, exact input/effective tokens and percent, compactable blocks/chars/tool results, live summaries) that expands to the full audit detail instead of an inline weak label.
- **Compact timeline rows.** Reasoning, `run_code` program cards, nested host-tool calls, and reminders render as single-line collapsible rows (`Think · …`, `run_code · ok · 1.5 s · block b0 · 2 tool calls`, `Read file · src/path · ok · 20 ms`, `Context reminder · soft · 400000/869952 tokens (45%) · 2 blocks / 1200 chars · 0 summaries`) truncated to one line with a one-line preview; expanding shows the full body. The header carries status/duration/block/tool counts as small atoms instead of a multi-row heading plus a separate "Details" row. Details stay collapsed by default, and the follow-mode auto-open rule is unchanged.
- **Minimap "latest" bar.** The turn minimap gains a bar at the bottom that jumps to the newest message and resumes following; turn markers keep jumping to their turn start. Jumps use a non-animated scroll target so the scroll area clamps them to the real content size and drops the stuck-to-bottom state.

## Consequences

- A stateless turn at the soft tier sends the reminder about every 50k tokens of new input instead of every step: fewer repeated tails, less cache-prefix churn, and a readable log.
- The model still gets a reminder soon after crossing a threshold (the first delivery is immediate) and immediately on a tier rise; `0` restores the previous per-request behavior for anyone who wants it.
- Timeline rows are much shorter; more of a turn fits on screen, and the minimap's bottom bar reliably returns to the newest message.
- Tests that asserted per-request stateless reminders were updated to the interval rule; the settings schema, GUI compaction tab, and docs list the new setting.

## Alternatives considered

| Alternative | Why not chosen |
|---|---|
| Keep per-request repetition | Wastes tail tokens on every step and spams the log on always-stateless providers. |
| Suppress repeats entirely after the first delivery | The model would never be reminded again until the tier rose; a growing context could sit just under the next threshold unnoticed. |
| Ratio-of-effective-input interval | Ties cadence to window size; a token interval is what the user asked for and is easy to reason about. |
| Count steps instead of tokens | Tool-call steps vary wildly in token cost. |
| Put the interval in `limits` | It is compaction behavior, so it lives in `[compaction]` next to the ratios. |
