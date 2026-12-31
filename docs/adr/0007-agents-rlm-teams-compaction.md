# ADR-0007: Named agents, RLM, teammates, and compaction

- **Status:** Accepted

> **V1 scope (ADR 0017, amended by ADR 0024 and ADR 0025):** the compaction subset in v1 now includes block footers, stats previews, the coding rubric, `context.recall`, ratio tiers 0.40/0.50/0.60/0.80, 1M baseline, block-scoped reasoning replay, and tail-only reminders. Named agents, RLM, teammates, task board, Handoff, memory notes, and other advanced cascade features were post-v1 at v1 freeze; reactive RLM subagents and the Swarm Board have since shipped under ADR 0049, while named agent TOML files and a shared task board remain unimplemented.
- **Date:** 2026-12-21
- **Decided:** 2026-12-23
- **Deciders:** Harutal maintainers
- **Supersedes:** none
- **Amended by:** [ADR 0024](0024-block-aware-selfcompact.md), [ADR 0025](0025-block-scoped-reasoning-and-reminders.md), [ADR 0049](0049-rlm-subagents-and-swarm.md) (amends the RLM and teammate sections; drops subagent personas)

## Context

Harutal must support named agents (model + prompt + policy), RLM-like recursive delegation, teammates that communicate with each other, and agent-driven context compaction. These features share budgets, session state, and the append-only event log. Research: [rlm-teams-compaction.md](../research/rlm-teams-compaction.md).

## Decision

### Named agents

- One TOML file per user-scope named agent in `$XDG_CONFIG_HOME/harutal/agents/<name>.toml` (default `~/.config/harutal/agents/<name>.toml`). There are no project-scoped named agents (ADR 0005/ADR 0014). Fields: display name, default model, reasoning, prompt or prompt file, tools, skills, MCP servers, permission policy, limits, and model-specific capability overrides.
- Every field is schema-defined and editable in the GUI with provenance; GUI writes preserve comments and unknown keys. The user configures each agent's permissions and default model. A delegated call's effective policy is always a subset of its caller/root policy, so a named agent cannot escalate tools, skills, MCP servers, permission mode, approvals, or sandbox.
- The model chooses a named agent by name for a task: `tools.agents.spawn(agent=..., ...)` for teammates and `tools.agents.rlm(agent=..., ...)` for RLM children. Omitting `agent` uses the default agent. Only user-enabled agents are callable.
- For quick setup, the GUI recommends editable starter configurations built from discovered models: (a) one cheap model/agent combo for the lead and its subagents, or (b) a large, smart lead agent at the top with cheap subagents. These are recommendations/templates, not bundled model presets or hidden defaults.
- Capability claims stay separate from run policy: `reasoning`, `output_limit`, and `context_budget` are policy; `context_window`, modalities, and reasoning support are capabilities.

### RLM

- **Prompt/context as variables.** The code runtime is persistent per agent (ADR 0003), so large inputs can live in variables behind a symbolic handle with only metadata in the model context. This is the RLM pattern from the paper and Prime Agent.
- **Recursive call.** `tools.agents.rlm(prompt=..., context=..., agent=..., model=..., reasoning=..., max_steps=..., timeout_ms=..., resume=...)` makes a bounded, fresh-context call and returns `{ agent_id, result, usage, stop_reason }`. `result` is text. `agent` selects a named agent (the default agent if omitted); `model`/`reasoning` overrides remain subject to the caller's permitted configuration. The parent can fan out in code and aggregate.
- **Resumable children.** Every RLM child has a stable `agent_id` and durable session history. A parent or ancestor in the same tree can resume that child with `resume: agent_id` and an optional new `prompt`, after normal completion or interruption; resume appends to the child's conversation and returns a new result. Resume obeys the same depth, permission-ceiling, and budget rules; the child remains an RLM node and cannot message teammates. Worker process state follows ADR 0003: while the worker is alive, variables survive; if it was evicted or lost, resume restores the persisted conversation with fresh Python state.
- **Result and visibility.** RLM children are recorded as RLM nodes in the root tree with `rlm/call` events carrying `agent_id`, depth, model, usage, stop reason, and duration; the tree rolls up cost/tokens. Structured JSON-schema results are a later extension. RLM children have no teammate inbox and cannot be messaged directly.
- **Budgets.** Host-enforced `max_depth` (default 2), `max_children` (8), `max_steps` (100), and parallel-call cap (10). Shared tree `max_tokens`/`max_cost`/`max_wall_ms` default unset and are user-configurable. Exhausting a budget rejects new subcalls/spawns with a typed `BUDGET_EXHAUSTED` error and preserves completed results; wall-clock expiry also cancels active calls.

### Teammates and task board

- Teammates are persistent, named child agents chosen from the user's named agents. Root is `lead`; names are 1–32 lowercase letters/digits/hyphens, unique among siblings; full name is a slash path. Teammates in one tree may message each other; unrelated trees may not; RLM children cannot send or receive teammate messages.
- `tools.agents.spawn(agent=..., name=..., prompt=..., ...)`, `agents.message`, `agents.list`, `agents.wait` (inbox-only), `agents.interrupt`. Completion notices are delivered to the parent. A teammate's effective policy is the intersection of its named-agent config and the caller/root policy.
- Shared task board in the root session log: `team/task` events with CAS revision, blockers, advisory write scopes, lead-only reassignment, and **renewable leases** (default 300 s) to prevent orphaned ownership. Max 256 active tasks, `max_children` 8 live per tree, `max_steps` 100, parallel cap 10, and shared tree budgets as in RLM (default unset). On lease expiry, the task becomes unowned and claimable again; an event is logged and the Lead is notified on the board without waking any agent.
- Team mode is a per-root-session toggle (default off), inherited by descendants. Task changes do not wake waiters; a member sends a message when action is needed.

### Compaction

- Layered pipeline: measure → reminders → per-block model-driven compaction → deterministic complete compaction (threshold, manual `/compact override`, overflow). All operations are append-only bracketed events (`compaction/start`, `summary`/`prune`, `end`) with checkpoint markers.
- **Block-range SelfCompact.** The model calls `context.compact(ranges=[...])`; each inclusive block-id range `{ from, to }` has booleans `drop_tool_results`, `drop_images`, `drop_audio`, `drop_video`, `remove_block`, plus `summary`; `summary` is required if and only if `remove_block` is true. Drops replace tool results, images, audio blocks, or video blocks with recoverable placeholders; `remove_block` replaces the range with one summary. The host validates range membership, protected blocks (system prompt, active user message, in-flight block), boolean combinations, summary size/shrink, overlap, and applies the batch atomically. The model may call this tool at any time.
- **Reminders and enforcement.** After each tool-call step, a log-only `compaction/reminder` (plus an injected runtime message) appears at `reminder_start_tokens` (default 400,000), then every `reminder_step_tokens` (default 50,000). Three levels apply:
  - **Soft** (`>= reminder_start_tokens` and `< hard_push_tokens`): the normal advisory reminder.
  - **Harder push** (`>= hard_push_tokens`, default 500,000): a harsher reminder message is injected; tool calls still run normally.
  - **Enforced** (`>= enforcement_tokens`, default 600,000): the hard-push message repeats with enforcement. Tool calls are not failed or blocked automatically; they run under normal policy, including memory reads/writes under the existing caps, and memory writes still do not satisfy the compaction requirement. A step satisfies enforcement when a valid `context.compact` commits anywhere in that step. On success, the step's output (including tool results and the updated compaction state) is accepted and delivered to the model in the next request under the newly compacted context; the in-flight step itself is never shadowed by the compaction. If the step ends without a valid compaction, its output is discarded, it is logged as `compaction/violation`, gets one retry, then falls back to complete compaction. Enforcement reapplies on the next step only if projected tokens are still at or above `enforcement_tokens`.
- **Compaction controls.** Reminder templates include a memory note when memory is enabled. `/compact` turns on enforcement for the next step regardless of the current threshold; `/compact override` (alias `/compact-hard`) runs complete compaction immediately. All thresholds are configurable. These thresholds replace the earlier `hard_push_enforcement` boolean.
- **Complete compaction (last resort).** At `complete_compact_tokens` (user-set; default derived from the model window using the requested output reservation), on `/compact override` (alias `/compact-hard`) or GUI "Full compaction", or on a context-overflow error, the host summarizes the oldest eligible balanced span, keeping the retained tail. The v1 subset is specified in [agent-runtime.md](../design/agent-runtime.md); this ADR and [compaction-methods.md](../research/compaction-methods.md) define the post-v1 flow.
- Fallback summaries use a fixed section template (Goal; Constraints & Preferences; Progress; Outstanding Work; Key Decisions; Next Steps; Critical Context) and preserve exact paths/commands/errors/user corrections. Truncated summaries are retried once with a shorter instruction and marked if still capped.
- Originals stay in the log; projections shadow them. The active user message, system prompt, and in-flight block are never shadowed; complete compaction retains the most recent tail verbatim. An unmatched `compaction/start` is treated as failed on recovery.
- Defaults: reminder start 400,000 tokens, reminder step 50,000 tokens, hard push 500,000 tokens, enforcement 600,000 tokens; complete compaction threshold derived from `threshold_ratio = 0.8` unless the user sets `complete_compact_tokens`; `retain_ratio = 0.16`, `headroom_tokens = 8192`, `output_reserve_tokens = 65536`, prune 8192/4096/1024 chars, image offload on. Budgeting uses the requested output reservation, not the model's advertised maximum output capability. Per-model overrides are supported. All thresholds and defaults are configurable. Complete-compaction summarization defaults to the session's routed model with a user override.
- Provider usage anchors are preferred over heuristics for identical envelopes; uncertainty is shown. Replacing history invalidates the cached suffix, so compaction is not assumed to reduce cost.

**Update (2026-12-22):** A broader survey of modern compaction methods ([compaction-methods.md](../research/compaction-methods.md)) confirms the pipeline above and adds these decisions: (1) the pipeline is a cheap-first cascade — cache-disciplined request shape, tool-result clearing (keep last N, minimum freed tokens, excluded tools), recoverable offload to files, head/tail pruning, image offload, optional archive/snip tier with retrieval marker, optional progressive section summaries, per-block model compaction, deterministic complete compaction, one reactive overflow retry; (2) compaction is recoverable by default: offloaded payloads keep a path, summaries carry retrieval pointers, and a redacted transcript export is searchable; (3) compaction is Harutal-owned only — Harutal supports OpenAI-compatible Chat Completions and Responses and does not use provider-specific compaction features; (4) a user-triggered Handoff creates a new session draft from goal-relevant context; (5) background memory consolidation (dreaming) is deferred; (6) a compaction eval suite gates default changes. Defaults remain as stated until eval data exists.

## Consequences

- RLM is a real context-as-variable scaffold, not just a sub-LLM call; it requires a persistent runtime. RLM children are durable and resumable by ancestors while remaining non-teammates.
- Named agents are user-configured in the GUI, selectable by the model by name, and constrained by the caller/root permission ceiling; starter recommendations are editable templates.
- Teammates and RLM share the root's budget; runaway recursion and fan-out are host-enforced, not prompt-enforced. Shared tree token/cost/wall-clock budgets are unset by default and configurable.
- Compaction is deterministic in replay and auditable; the model can choose what to drop, but the host validates.
- The GUI must show the named-agent editor and starter recommendations, agent tree, task board, budgets, compaction markers, shadowed-event viewer, and a full trajectory/audit view of reminders, enforcement violations, block actions, and complete compactions.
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
| Ephemeral RLM children | A parent could not resume an interrupted or completed subagent; durable child sessions preserve context across calls. |
| Named agents editable only as files | The user needs to create/edit agents, set default models and permissions in the GUI; files remain the persistence layer. |

## References

- [Recursive Language Models paper](https://arxiv.org/abs/2512.24601) — accessed 2026-12-21
- [Prime Agent](https://github.com/PrimeIntellect-ai/prime-agent) — accessed 2026-12-21
- [Prime Agent paper](https://arxiv.org/abs/2608.23552) — accessed 2026-12-21
- [SelfCompact](https://arxiv.org/abs/2606.23525) — accessed 2026-12-21
- [Infinite Context](https://github.com/mengwEX/infinite-context) — accessed 2026-12-21
- [RLM/teams/compaction research](../research/rlm-teams-compaction.md)
- [Modern compaction methods survey](../research/compaction-methods.md) — accessed 2026-12-22
