# Agent runtime, RLM, teammates, and compaction

## Named agents

An agent is a named configuration record. It is not a process; a live execution of an agent is an **agent run** with its own session and id.

```toml
[agents.default]
display_name = "Default"
model = "openai/gpt-5.2"
reasoning = "medium"
prompt = "You are a careful coding agent."
prompt_file = ""                 # mutually exclusive with prompt; relative to ~/.harutal/prompts or absolute
tools = ["*"]                    # canonical names or namespace patterns; "*" means all registered
skills = ["*"]                   # skill name patterns
mcp = ["*"]                      # MCP server names
permission_mode = "inherit"      # inherit | read-only | workspace-write | danger-full-access
max_steps = 100
max_depth = 2                    # teammate / RLM recursion depth
max_children = 8                 # live children per agent tree
```

- The root agent of a session is selected from `agents`. Changing it mid-session appends `session/agent-selected`.
- A child can select a different named agent when spawned or when making an RLM call, subject to an allowlist in its definition. Model and reasoning overrides are optional.
- The system prompt is assembled from stable sections: harness core instructions, agent prompt, `AGENTS.md` chain, skill catalog, generated SDK, runtime instructions, and compaction instructions. Stable sections come first for provider prompt caching. The rendered prompt digest is logged in `request/header`.

## Session actor and step lifecycle

Each live agent run is driven by a session actor. Commands (send message, cancel, change model/agent, approve) are serialized; events are appended in order and broadcast to the GUI.

```text
Idle
  └─ user/team input arrives → append user/message, turn/start
      → before step: measure context, compact if needed, render prompt + SDK
      → stream model response → append assistant/message
          ├─ no run_code call → turn/end
          └─ run_code call → append tool/call
              → start worker, run program, route nested calls through policy
              → append tool/result, program/end
              → next step (or turn/end on limit/cancel/error)
```

- **Queued input.** Messages that arrive while a turn is running are queued for the next step. The GUI can offer "send now" as a separate interrupt action.
- **Retries.** Transient network, rate-limit, and 5xx errors are retried with backoff before any content is emitted. After partial content, the attempt is aborted and reported; the session never contains a half-written assistant message as a durable fact.
- **Model selection snapshot.** The provider/model/reasoning choice is snapshotted at step start. A change applies to the next step.
- **Context overflow.** A confirmed context-length error triggers one compaction and retry when auto-compaction is enabled. A second failure ends the turn with a typed error.
- **Cancellation.** Cancelling aborts the model stream, kills the runtime process tree, cancels pending tool calls and approvals, and appends `turn/end` with reason `cancelled`. Completed effects remain.

## Recursive Language Models (RLM)

RLM has two layers: a **persistent code environment** that can hold large context as variables, and a **bounded recursive call** that gives a subproblem a fresh model context. The RLM paper requires the prompt/context to live outside the model context behind a symbolic handle (for example a Python variable), with code able to inspect, slice, and recursively query it. A scaffold that puts the whole context in the model window and adds a "sub-LLM" action is not a full RLM.

Harutal therefore supports:

- **Prompt/context as variables.** The runtime keeps state per agent (ADR 0003). Large inputs can be bound as variables (for example `context`, `files`) with only metadata in the model context; the model writes code to inspect and chunk them. This is the full RLM pattern from the paper and Prime Agent.
- **Recursive calls.** `tools.agents.rlm(...)` makes a bounded one-shot call with a fresh context; the parent can fan out with `Promise.all`/`asyncio.gather` and aggregate results. Prime Agent's `rlm.spawn` + `rlm.collect` show the async-handle alternative; Harutal's persistent teammates cover that role (below).

```python
result = await tools.agents.rlm({
    "prompt": "Find the security-relevant config keys in this chunk and return JSON.",
    "context": chunk_text,          # optional string or attachment ref
    "agent": "default",             # optional named agent
    "model": "openai/gpt-5.2",      # optional override
    "reasoning": "medium",
    "max_steps": 20,
    "timeout_ms": 300000,
})
# result: { "result": "...", "usage": {...}, "agent_id": "...", "stop_reason": "..." }
```

Rules:

- The child starts with a fresh message history, its own system prompt, the selected agent's tools/skills, and the provided context as a user message. It does not inherit the parent's conversation.
- The child returns only its final answer plus usage metadata. Its intermediate tool calls are visible in its own session (linked by `parent`), not in the parent's context.
- Recursion is allowed only while `depth < max_depth` (default 2, matching Prime Agent). The root's remaining token/cost/wall-clock budget is shared; a child cannot exceed it.
- An RLM child cannot message teammates and is not listed as a teammate. It appears in the agent tree as an RLM node; its own session is linked by `parent`.
- A durable `rlm/call` event records depth, agent, model, usage, stop reason, and duration so the tree can roll up cost and tokens. The prompt tells the model to chunk-and-query; the host enforces every limit.
- Failure returns a typed error to the parent program; the parent may catch it and adapt. Cancellation propagates to all descendants.
- The parent can write code to chunk a large file and call RLM on each chunk in parallel (within the parallel-call cap), then aggregate the JSON results. This is the primary RLM pattern.

## Teammates and the shared task board

Teammates are **persistent, named child agents** in the same agent tree. They can message their parent and siblings, work asynchronously, and claim tasks.

```python
await tools.agents.spawn({"name": "reviewer", "agent": "review", "prompt": "Review the current diff."})
await tools.agents.message({"to": "reviewer", "content": "Focus on the config migration."})
members = await tools.agents.list()
await tools.agents.wait({"timeout_ms": 30000})
```

### Names and tree

- The root is `lead`. A child name is 1–32 lowercase letters, digits, or hyphens, starting with a letter, and not `lead`. Names are unique among siblings; the full name is the slash-separated path (`reviewer/checker`).
- `agents.list` returns the root and all reachable members in stable pre-order with live status and description.
- `agents.message` accepts a full name or session id. A working target receives the message at its next step; an inactive target resumes a turn. Success means inbox acceptance, not a reply.
- `agents.wait` waits for the exact caller's inbox. Pending input returns immediately; task changes and status changes do not wake it. Use `agents.message` when another agent needs to act.
- `agents.interrupt` stops a descendant's current turn; queued messages stay parked and the child remains resumable.
- Siblings may message each other; unrelated trees may not. The tree root owns capacity and shared budget.
- Defaults: `max_depth = 2`, `max_children = 8` live children per tree. Exceeding a limit returns a typed error; it does not queue.

### Shared task board

- The root session log owns `team/task` events. Every mutation is compare-and-set on `revision`.
- Fields: `task_id` (`task-1`), `revision`, `title`, `description`, `status` (`pending` | `in_progress` | `completed`), `owner`, `blocked_by`, `write_scopes`, `created_by`.
- A task is claimable only when all blockers are complete. Any member can create, claim, complete, release, or reopen; the lead may reassign to itself or any reachable descendant.
- `write_scopes` are advisory path prefixes. Overlapping in-progress tasks produce a warning in the GUI; they never block.
- Claims carry a renewable lease (default 300 s). The owner renews while working; completion, failure, interrupt, or expiry releases the task and marks it stale in the GUI. The lead may reclaim or reassign. This fixes DSH's orphaned-owner limitation while keeping explicit release as the normal path.
- Task changes are durable facts but do not wake waiting agents; the GUI and agent tree reflect them immediately. A member that must act sends a message.
- Completed tasks stay in history. A deleted task is a tombstone event and disappears from the active list. The board is capped at 256 active tasks.
- Team mode is a per-root-session toggle (default off for ordinary sessions), inherited by descendants. RLM remains available independently.

### Budgets

| Budget | Default | Scope |
|---|---|---|
| `max_depth` | 2 | Agent tree / RLM recursion |
| `max_children` | 8 | Live children per tree |
| `max_tasks` | 256 | Active tasks on the shared board |
| `task_lease_s` | 300 | Claim lease TTL |
| `max_steps` | 100 | Per agent turn |
| `max_tokens` / `max_cost` | unset | Shared across the tree |
| `max_wall_ms` | unset | Shared across the tree |
| `max_tool_calls_per_program` | 2048 | Per program |
| `max_parallel_tool_calls` | 10 | Per program |

When a budget is exhausted, the affected agent stops with a typed reason. The parent receives an error or completion notice and can decide what to do. Budgets are visible in the agent tree and Settings.

## Compaction

### Measurement

Before each request, the token meter estimates input tokens from the projected history, system prompt, SDK, and skill catalog. The model's `context_window` and `max_output_tokens` are used when known; otherwise conservative defaults apply and the user can override them in the model editor.

```text
W = context_window
O = max_output_tokens
B = headroom_tokens
effective_input = W - O - B
trigger = min(floor(W * threshold_ratio), effective_input)
retain = retain_tokens, or floor((W - O) * retain_ratio)
```

Defaults: `threshold_ratio = 0.8`, `retain_ratio = 0.16`, `headroom_tokens = 8192`. Invalid combinations (retain ≥ trigger, non-positive effective input) fail validation with a clear message.

### Triggers

- **Auto (pressure).** At or above `trigger`, append `compaction/reminder` with current stats and a compact index of model-visible items. The model may call `context.compact` in its next program.
- **Model-driven.** `context.compact({ summary, shadow: { from_seq, to_seq } })` (or an explicit seq list). The host validates:
  - the shadowed set is contiguous in the current model projection;
  - it excludes the system prompt, the active user message, and the retained tail;
  - tool-call/result pairs are balanced;
  - the summary is non-empty and fits the remaining budget.
  On success, append `compaction/start`, `compaction/summary` (with `anchor_seq`, `shadowed_seqs`, summary content), and `compaction/end`.
- **Fallback.** If pressure remains and the model does not compact within one step, the host summarizes the oldest eligible span with the configured summarizer model (default: current model) and appends the same events. The summary prompt preserves decisions, file paths, commands, errors, user requirements, and open tasks. If summarization fails, the turn fails with a clear error rather than truncating silently.
- **Overflow recovery.** A provider context-length error triggers a fallback compaction and one retry.
- **Manual.** The GUI offers "Compact now", which runs the fallback on the oldest eligible span.
- **Cheap-first cascade.** Stages run in order and each is independently logged and reversible in the projection: measure → cache-disciplined request shape → tool-result clearing → offload/prune/image offload → optional archive tier → optional progressive section summaries → rubric-driven `context.compact` → deterministic fallback → one reactive overflow retry. Pruning or clearing may drop pressure below threshold and skip summarization with no model call. The full comparison behind this ordering is in [compaction-methods.md](../research/compaction-methods.md).
- **Cache discipline.** Keep a stable prefix, append-only history, and volatile content at the end. Mask tools instead of removing them from the tool list. Before a cache-invalidating edit, require a minimum number of tokens freed (a `clear_at_least`-style check) so the edit is worth the cache write; a summary call reuses the warm prefix.
- **Tool-result clearing.** Above a configurable threshold, clear the oldest tool results, keep the last N tool uses (default 3), exclude configured tools (memory, read), optionally clear tool inputs, and never clear a running async call. Record a `compaction/prune` event with shadowed seqs; originals stay in the log.
- **Offload and pruning.** Oversized tool results are pruned to head + marker + tail (defaults 8192/4096/1024 chars), huge outputs are written to a readable file with a preview and path (the agent can read the file back), and old images are offloaded to a placeholder naming the attachment path. Pruning events shadow only the affected items and keep originals in the log. Offloads are logged and restorable or explicitly marked permanent.
- **Archive tier (optional).** When pressure remains, the host may move the oldest eligible spans to an archive store and replace them with a lightweight marker plus a retrieval pointer, with no model call (Claude Code snip / OpenHands forgotten-ids pattern).
- **Progressive degradation (optional).** For large windows, logical sections can be summarized at staged thresholds (e.g. 0.75/0.85/0.9) instead of one cliff; behind a setting, off by default.
- **Recoverable by default.** Offloaded payloads keep a path; summaries include retrieval pointers for offloaded files, archived spans, subagents, background jobs, and goals. A redacted session-history export is searchable by the agent and the shadowed-event viewer shows originals in the GUI.
- **Harutal-owned only.** Harutal supports only OpenAI-compatible Chat Completions and Responses and does not use provider-side compaction features. Every compaction step is local, logged, and replayable; provider-emitted unknown items are never relied on.
- **Handoff (user action).** A user-triggered Handoff extracts goal-relevant context from the current session into a new session draft with relevant files, user-editable and linked to the parent. It complements compaction for task boundaries.
- **Summary template.** Fallback summaries use fixed sections: Goal; Constraints & Preferences; Progress (Done / In Progress / Blocked); Outstanding Work with recovery pointers for subagents, background jobs, and goals; Key Decisions; Next Steps; Critical Context. A short Codex-style handoff variant (progress and decisions; constraints/preferences; next steps; critical references) is allowed for short compactions. Preserve exact paths, commands, errors, identifiers, numbers, and user corrections. Do not inject the summarizer's analysis scratchpad; only the final summary enters history. A summary must shrink its source and fit the remaining budget. On an output-cap truncation, retry once with a shorter instruction; mark a twice-capped summary with a truncation disclosure.
- **Measurement anchors.** Prefer provider-reported usage for an identical request envelope; fall back to heuristics and show uncertainty (CJK and JSON schemas are under-priced by simple character ratios). Replacing history invalidates the cached suffix, so smaller context is not automatically cheaper; prefer head-anchored replacement and warm-prefix summarizer calls.

### SelfCompact (rubric-gated compaction)

SelfCompact ([arXiv:2606.23525](https://arxiv.org/abs/2606.23525)) hands the timing decision to the model: at probe intervals the host appends a short rubric to the current context, the same model answers `compress` or `continue` with verbatim evidence, and only a `compress` verdict triggers a summarizer call whose output replaces the old trajectory. Harutal implements it as follows (source: [selfcompact-decision-graph.puml](selfcompact-decision-graph.puml); rendered: [selfcompact-decision-graph.svg](selfcompact-decision-graph.svg)):

![SelfCompact decision graph](selfcompact-decision-graph.svg)

1. **Probe points.** At the end of each `run_code` step (after tool results are appended), the host checks `steps_since_probe >= probe_interval_steps` (default 8) or `pressure >= probe_ratio` (default 0.5 of the window). The hard `trigger` (0.8) and context-overflow recovery are independent backstops.
2. **Probe call.** The host makes a separate call to the same model on the same projected prefix with tools disabled and a strict JSON schema output: `{ "c1": bool, "c2": bool, "c3": bool, "n1": bool, "evidence": {...} }`. The rubric prompt is appended as the last user message and is not stored in the projected history; a log-only `compaction/probe` event records the verdict, evidence, model, and usage.
3. **Rubric (coding-agent adaptation).**
   - **C1 CLOSED-UNIT:** the latest step is a closed unit — the program finished and its tool results are visible, not mid-edit or mid-investigation.
   - **C2 SUMMARIZABLE:** 3–5 cite-able facts carry the state (paths, decisions, errors, next step). Answer N when the value is dispersed across many small steps and a summary would lose it.
   - **C3 PROGRESS:** a new concrete fact, decision, or file change appeared since the last compaction.
   - **N1 STUCK:** the last K steps added no new progress (repeated failures or retries). If yes, do not compact to mask it; change approach.
   - Every Y requires a verbatim quote from the trajectory; missing evidence counts as N. Fire iff `C1 ∧ C2 ∧ C3 ∧ ¬N1`.
4. **Summarize and commit.** On fire, the host appends the summarizer prompt to the same prefix (warm cache) and calls the same model (or the configured summarizer model), tools disabled, with `max_summary_tokens`. The summary is validated by the same host rules as `context.compact` (contiguous span, protected items, balanced pairs, non-empty, shrinks source, fits budget), then `compaction/start`, `compaction/summary`, and `compaction/end` are appended and the projection shows `<compacted-summary>` over the shadowed span. The next step resumes from system prompt + summary + retained tail. On truncation, retry once with a shorter instruction; on failure use the fallback summarizer or end the turn with a typed error.
5. **Continue.** On `continue` (or an invalid or evidence-free verdict) the probe is discarded, history is unchanged, and the agent proceeds. The next probe point is the next interval or the hard backstop.
6. **Backstop.** If pressure reaches `trigger` or a context-overflow error occurs, the cheap-first cascade runs (tool-result clearing, offload, prune, image offload); if pressure remains, the deterministic fallback summarizer runs regardless of the rubric, followed by one overflow retry.
7. **Model-initiated path.** The model may still call `context.compact({ summary, shadow })` at any step; the pressure reminder includes the same rubric and compact index. Both paths share host validation and the same events.
8. **Settings.** `selfcompact_enabled`, `probe_interval_steps`, `probe_ratio`, `rubric_prompt`, `summarizer_prompt`, `max_summary_tokens`, `summarizer_model`, plus the existing compaction settings. All are schema-defined, GUI-editable, and provenance-tagged.

Differences from the paper: Harutal answers the probe with a structured JSON call rather than a `<summarize>` stop token because code mode only exposes `run_code`; history is never rewritten, only shadowed in the append-only log; a host backstop and deterministic fallback remain for safety and overflow recovery.

### Invariants

- The original events are never deleted or rewritten.
- The active user message and system prompt are never shadowed.
- The most recent `retain` tokens remain verbatim.
- Compaction never runs concurrently with another compaction on the same session.
- A compaction failure leaves the log readable and the session usable.
- The GUI shows compaction markers; clicking one reveals the shadowed events and summary. The model sees only the summary and retained tail.

Exact event shapes are in [sessions.md](sessions.md#compaction).
