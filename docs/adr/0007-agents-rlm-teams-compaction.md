# ADR-0007: Named agents, RLM, teammates, and compaction

- **Status:** Proposed

> **V1 scope (ADR 0017):** only the simplified compaction subset is in v1 (agent-driven range-based per-block `context.compact` + complete-summary fallback, thresholds/ratios per ADR 0017). Named agent files, RLM, teammates, task board, Handoff, hard-push enforcement, archive/progressive tiers, and memory notes are post-v1.
- **Date:** 2026-12-21
- **Deciders:** Harutal maintainers
- **Supersedes:** none

## Context

Harutal must support named agents (model + prompt + policy), RLM-like recursive delegation, teammates that communicate with each other, and agent-driven context compaction. These features share budgets, session state, and the append-only event log. Research: [rlm-teams-compaction.md](../research/rlm-teams-compaction.md).

## Decision

### Named agents

- One TOML file per user-scope named agent in `$XDG_CONFIG_HOME/harutal/agents/<name>.toml` (default `~/.config/harutal/agents/<name>.toml`). There are no project-scoped named agents (ADR 0005/ADR 0014). Fields: display name, model, reasoning, prompt or prompt file, tools, skills, MCP servers, permission mode, limits, and model-specific capability overrides.
- Capability claims stay separate from run policy: `reasoning`, `output_limit`, and `context_budget` are policy; `context_window`, modalities, and reasoning support are capabilities.

### RLM

- **Prompt/context as variables.** The code runtime is persistent per agent (ADR 0003), so large inputs can live in variables behind a symbolic handle with only metadata in the model context. This is the RLM pattern from the paper and Prime Agent.
- **Recursive call.** `tools.agents.rlm({ prompt, context?, agent?, model?, reasoning?, max_steps?, timeout_ms? })` makes a bounded, fresh-context call and returns `{ result, usage, agent_id, stop_reason }`. The parent can fan out in code and aggregate.
- **Budgets.** Host-enforced `max_depth` (default 2), `max_children` (8), `max_steps` (100), shared tree `max_tokens`/`max_cost`/`max_wall_ms`, and parallel-call cap (10). A child cannot message teammates; it appears as an RLM node in the agent tree.
- **Observability.** `rlm/call` events record depth, model, usage, stop reason, and duration; the tree rolls up cost/tokens.

### Teammates and task board

- Teammates are persistent, named child agents. Root is `lead`; names are 1–32 lowercase letters/digits/hyphens, unique among siblings; full name is a slash path. Members of one tree may message each other; unrelated trees may not.
- `agents.spawn`, `agents.message`, `agents.list`, `agents.wait` (inbox-only), `agents.interrupt`. Completion notices are delivered to the parent.
- Shared task board in the root session log: `team/task` events with CAS revision, blockers, advisory write scopes, lead-only reassignment, and **renewable leases** (default 300 s) to prevent orphaned ownership. Max 256 active tasks.
- Team mode is a per-root-session toggle (default off), inherited by descendants. Task changes do not wake waiters; a member sends a message when action is needed.

### Compaction

- Layered pipeline: measure → reminders → per-block model-driven compaction → deterministic complete compaction (threshold, manual `/compact override`, overflow). All operations are append-only bracketed events (`compaction/start`, `summary`/`prune`, `end`) with checkpoint markers.
- **Block-range SelfCompact.** The model calls `context.compact({ ranges: [...] })`; each inclusive block-id range `{ from, to }` has booleans `drop_tool_results`, `drop_images`, `drop_audio`, `drop_video`, `remove_block`, plus `summary`; `summary` is required if and only if `remove_block` is true. Drops replace tool results, images, audio blocks, or video blocks with recoverable placeholders; `remove_block` replaces the range with one summary. The host validates range membership, protected blocks (system prompt, active user message, in-flight block), boolean combinations, summary size/shrink, overlap, and applies the batch atomically. The model may call this tool at any time.
- **Reminders.** After each tool-call step, a log-only `compaction/reminder` (plus an injected runtime message) appears at `reminder_start_tokens` (default 350,000), then every `reminder_step_tokens` (default 50,000). Below `soft_until_tokens` (default 500,000) it is soft; at or above it is a hard push. With `hard_push_enforcement` enabled (default off), a hard push restricts the next program's tool calls to `context.compact`, `context.stats`, and the built-in memory server's read/write tools until a valid block action commits; memory writes are allowed beforehand but do not satisfy the block-action requirement. A non-compliant step is logged as `compaction/violation`, gets one retry, then falls back to complete compaction. Reminder templates include a memory note when memory is enabled. `/compact` turns on the same enforcement for the next step regardless of the global toggle; `/compact override` (alias `/compact-hard`) runs complete compaction immediately.
- **Complete compaction (last resort).** At `complete_compact_tokens` (user-set; default derived from the model window using the requested output reservation), on `/compact override` (alias `/compact-hard`) or GUI "Full compaction", or on a context-overflow error, the host summarizes the oldest eligible balanced span, keeping the retained tail. Operational flow and decision graph: [agent-runtime.md](../design/agent-runtime.md#selfcompact-per-block-compaction-and-reminders).
- Fallback summaries use a fixed section template (Goal; Constraints & Preferences; Progress; Outstanding Work; Key Decisions; Next Steps; Critical Context) and preserve exact paths/commands/errors/user corrections. Truncated summaries are retried once with a shorter instruction and marked if still capped.
- Originals stay in the log; projections shadow them. The active user message, system prompt, and in-flight block are never shadowed; complete compaction retains the most recent tail verbatim. An unmatched `compaction/start` is treated as failed on recovery.
- Defaults: reminder start 350,000 tokens, step 50,000 tokens, soft until 500,000 tokens; `hard_push_enforcement = false`; complete compaction threshold derived from `threshold_ratio = 0.8` unless the user sets `complete_compact_tokens`; `retain_ratio = 0.16`, `headroom_tokens = 8192`, `output_reserve_tokens = 65536`, prune 8192/4096/1024 chars, image offload on. Budgeting uses the requested output reservation, not the model's advertised maximum output capability. Per-model overrides are supported.
- Provider usage anchors are preferred over heuristics for identical envelopes; uncertainty is shown. Replacing history invalidates the cached suffix, so compaction is not assumed to reduce cost.

**Update (2026-12-22):** A broader survey of modern compaction methods ([compaction-methods.md](../research/compaction-methods.md)) confirms the pipeline above and adds these decisions: (1) the pipeline is a cheap-first cascade — cache-disciplined request shape, tool-result clearing (keep last N, minimum freed tokens, excluded tools), recoverable offload to files, head/tail pruning, image offload, optional archive/snip tier with retrieval marker, optional progressive section summaries, per-block model compaction, deterministic complete compaction, one reactive overflow retry; (2) compaction is recoverable by default: offloaded payloads keep a path, summaries carry retrieval pointers, and a redacted transcript export is searchable; (3) compaction is Harutal-owned only — Harutal supports OpenAI-compatible Chat Completions and Responses and does not use provider-specific compaction features; (4) a user-triggered Handoff creates a new session draft from goal-relevant context; (5) background memory consolidation (dreaming) is deferred; (6) a compaction eval suite gates default changes. Defaults remain as stated until eval data exists.

## Consequences

- RLM is a real context-as-variable scaffold, not just a sub-LLM call; it requires a persistent runtime.
- Teammates and RLM share the root's budget; runaway recursion and fan-out are host-enforced, not prompt-enforced.
- Compaction is deterministic in replay and auditable; the model can choose what to drop, but the host validates.
- The GUI must show the agent tree, task board, budgets, compaction markers, shadowed-event viewer, and a full trajectory/audit view of reminders, enforcement violations, block actions, and complete compactions.
- Defaults may be tuned after evals; every budget/threshold is schema-defined and GUI-editable.

## Alternatives considered

| Alternative | Why not chosen |
|---|---|
| RLM as a simple sub-LLM tool over in-window context | The paper shows this is not an RLM and inherits context limits. |
| Fresh worker per call only | Loses variables needed for context-as-variable and RLM. |
| DSH-style task board without leases | Orphaned owners; leases fix a known limitation. |
| Task changes wake waiters | Causes spurious turns; use explicit messages. |
| Fixed-interval summarization only | Can wipe facts mid-reasoning; model-driven with rubric plus fallback is more reliable. |
| Rewrite history in place | Loses auditability and deterministic replay. |

## References

- [Recursive Language Models paper](https://arxiv.org/abs/2512.24601) — accessed 2026-12-21
- [Prime Agent](https://github.com/PrimeIntellect-ai/prime-agent) — accessed 2026-12-21
- [Prime Agent paper](https://arxiv.org/abs/2608.23552) — accessed 2026-12-21
- [SelfCompact](https://arxiv.org/abs/2606.23525) — accessed 2026-12-21
- [Infinite Context](https://github.com/mengwEX/infinite-context) — accessed 2026-12-21
- [RLM/teams/compaction research](../research/rlm-teams-compaction.md)
- [Modern compaction methods survey](../research/compaction-methods.md) — accessed 2026-12-22
