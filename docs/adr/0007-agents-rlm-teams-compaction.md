# ADR-0007: Named agents, RLM, teammates, and compaction

- **Status:** Proposed
- **Date:** 2026-12-21
- **Deciders:** Harutal maintainers
- **Supersedes:** none

## Context

Harutal must support named agents (model + prompt + policy), RLM-like recursive delegation, teammates that communicate with each other, and agent-driven context compaction. These features share budgets, session state, and the append-only event log. Research: [rlm-teams-compaction.md](../research/rlm-teams-compaction.md).

## Decision

### Named agents

- One TOML file per agent in `~/.harutal/agents/<name>.toml` (and `<project>/.harutal/agents/` in trusted workspaces). Fields: display name, model, reasoning, prompt or prompt file, tools, skills, MCP servers, permission mode, limits, and model-specific capability overrides.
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

- Layered pipeline: measure → deterministic prune/spill/image-offload → reminder + model-driven `context.compact` with a rubric → deterministic summarizer fallback. All operations are append-only bracketed events (`compaction/start`, `summary`/`prune`, `end`) with checkpoint markers.
- `context.compact({ summary, shadow })` shadows a contiguous span of the current model projection; the host validates protected items, balanced tool pairs, retention, and that the summary shrinks its source and fits the budget.
- Fallback summaries use a fixed section template (Goal; Constraints & Preferences; Progress; Outstanding Work; Key Decisions; Next Steps; Critical Context) and preserve exact paths/commands/errors/user corrections. Truncated summaries are retried once with a shorter instruction and marked if still capped.
- Originals stay in the log; projections shadow them. The active user message, system prompt, and retained tail are never shadowed. An unmatched `compaction/start` is treated as failed on recovery.
- Defaults: `threshold_ratio = 0.8`, `retain_ratio = 0.16`, `headroom_tokens = 8192`, prune 8192/4096/1024 chars, image offload on. Per-model overrides are supported.
- Provider usage anchors are preferred over heuristics for identical envelopes; uncertainty is shown. Replacing history invalidates the cached suffix, so compaction is not assumed to reduce cost.

## Consequences

- RLM is a real context-as-variable scaffold, not just a sub-LLM call; it requires a persistent runtime.
- Teammates and RLM share the root's budget; runaway recursion and fan-out are host-enforced, not prompt-enforced.
- Compaction is deterministic in replay and auditable; the model can choose what to drop, but the host validates.
- The GUI must show the agent tree, task board, budgets, compaction markers, and shadowed-event viewer.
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
