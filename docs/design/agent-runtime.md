# Agent runtime, RLM, teammates, and compaction

## Named agents

An agent is a named configuration record. It is not a process; a live execution of an agent is an **agent run** with its own session and id.

```toml
[agents.default]
display_name = "Default"
model = "openai/gpt-5.2"
reasoning = "medium"
prompt = "You are a careful coding agent."
prompt_file = ""                 # mutually exclusive with prompt; relative to $XDG_CONFIG_HOME/harutal/prompts or absolute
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
- **Internal skill-author subagent.** Accepting a skill suggestion spawns a host-owned internal subagent that is not a named teammate or task-board member. It is not messageable and cannot spawn agents; it receives the suggestion-time context snapshot, read-only session/workspace skills access, the approved name/description, and the pinned bundled `writing-for-agents` skill, and may write only its staging bundle. Its token use counts against the session budget. See [skills-and-config.md](skills-and-config.md#skill-authoring). Separately, the GUI's **Write AGENTS.md** / **Rewrite AGENTS.md** offers start normal visible user sessions (not hidden agents) with the same bundled skill pinned; those sessions edit only the target file under normal permissions and user approval.
- **Plugins and hooks.** Agent Plugins packages contribute skills, MCP servers, and opt-in hooks per [plugins.md](plugins.md). Project packages are trust-gated; hook approvals are separate and hash-pinned. Hook `additional_context` enters the model request as capped, untrusted user-role runtime context; hook `PreToolUse` denies block calls; hook `Stop` continuations are bounded steps; none of these modify agent definitions.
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
- **Retries.** Transient network/timeout, 408, 429, and 5xx errors are retried before any content or tool call is emitted. The default is **10 retries (11 attempts)** per request, configurable per provider; delay for retry `n` is `2s × n²` plus random jitter, with `Retry-After` taking precedence. The waiting attempt is visible inline (attempt, delay, failure reason, Cancel) and Stop interrupts the wait. Never retry auth, not-found, invalid-request, policy, refusal, partial-output, or tool-call failures. After exhaustion, append `request/failed` and show the failure with a safe **Resume** action. The session never contains a half-written assistant message as a durable fact. After partial content, the attempt is aborted and reported; Resume discards or shadows provisional text and starts a fresh attempt with a fresh budget and no new user message.
- **Model selection snapshot.** The provider/model/reasoning choice is snapshotted at step start and applies to the next model request; in-flight requests keep their snapshot. Mid-conversation changes are allowed: prefix-affecting changes (model, protocol, instructions, tools, skills, reasoning) warn that the prompt cache is invalidated and are logged. A model change shows a confirmation recommending compaction, warns about reasoning-replay incompatibility and the destination context limit, and offers Compact and switch / Switch anyway / Cancel.
- **Context overflow.** A confirmed context-length error triggers one compaction and retry when auto-compaction is enabled. A second failure ends the turn with a typed error.
- **Cancellation.** The GUI Stop action is available whenever any work is active and cancels the focused session's active work at any moment: it interrupts retry/backoff sleeps and protocol fallback, aborts the model stream, kills the runtime process tree, cancels pending tool and MCP calls, approval waits, compaction, skill authoring, owned child work, and model discovery/fetch, then appends `turn/end` with reason `cancelled`. Completed effects remain; uncommitted partial output is discarded; cancelled work is never auto-retried. The same cancellation contract is enforceable in tests via controlled clocks and gates.

## Recursive Language Models (RLM)

RLM has two layers: a **persistent code environment** that can hold large context as variables, and a **bounded recursive call** that gives a subproblem a fresh model context. The RLM paper requires the prompt/context to live outside the model context behind a symbolic handle (for example a Python variable), with code able to inspect, slice, and recursively query it. A scaffold that puts the whole context in the model window and adds a "sub-LLM" action is not a full RLM.

Harutal therefore supports:

- **Prompt/context as variables.** The runtime keeps state per agent (ADR 0003). Large inputs can be bound as variables (for example `context`, `files`) with only metadata in the model context; the model writes code to inspect and chunk them. This is the full RLM pattern from the paper and Prime Agent.
- **Recursive calls.** `tools.agents.rlm(...)` makes a bounded one-shot call with a fresh context; the parent can fan out with `asyncio.gather` and aggregate results. Prime Agent's `rlm.spawn` + `rlm.collect` show the async-handle alternative; Harutal's persistent teammates cover that role (below).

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

Before each request, the token meter estimates input tokens from the projected history, system prompt, SDK, and skill catalog. The model's `context_window` and advertised maximum output capability are known from live discovery or user override; the user fills unknown details, otherwise conservative fallbacks apply.

```text
W     = context_window
O_cap = advertised max output capability (a ceiling, not a reservation)
O_req = max_output_tokens requested for this call
        (or the configured output_reserve_tokens default), bounded by O_cap
B     = headroom_tokens
effective_input = W - O_req - B
complete_compact_tokens = min(floor(W * threshold_ratio), effective_input)
retain = retain_tokens, or floor((W - O_req) * retain_ratio)
```

Do not subtract the advertised output capability directly. A model with a 1,000,000-token window and a 512,000-token advertised output maximum still has roughly 926,000 tokens of effective input when the call requests the 64,000-token output reserve; the 350k/500k reminders and the derived complete-compact threshold remain valid. If a call genuinely requests 512,000 output tokens, effective input is about 480,000 tokens, and the resolver warns and clamps reminder and complete-compact thresholds to the effective input. The model editor shows both the output capability and the output reservation separately.

Defaults: `threshold_ratio = 0.8`, `retain_ratio = 0.16`, `headroom_tokens = 8192`, `output_reserve_tokens = 65536`. Invalid combinations (retain ≥ complete threshold, non-positive effective input, reminder thresholds above effective input without an override) fail validation or warn with a clear message.

### Triggers and schedule

- **Reminders (SelfCompact).** After each tool-call step, the token meter measures the projected context. A reminder is due at `reminder_start_tokens` (default 350,000), then at each multiple of `reminder_step_tokens` (default 50,000). `tokens < soft_until_tokens` (default 500,000) uses the soft template; `tokens >= soft_until_tokens` uses the hard-push template. Reminder thresholds are absolute token counts, configurable per agent and per model, and validated against the model's effective input budget. The reminder is log-only (`compaction/reminder`) and injected into the next request's projection; it is not stored as a user message.
- **Suggestions never alter compaction.** A pending skill suggestion is a small durable record with a frozen `snapshot_seq`/context snapshot; no authoring subagent runs until the user clicks Add as project or Add as global. Reminders, hard-push enforcement, complete compaction at `complete_compact_tokens`, overflow recovery, and manual `/compact` / `/compact override` all proceed normally whether a suggestion is pending or an accepted skill is being authored. An accepted authoring subagent holds its own snapshot, so compaction in the main session cannot disturb it. There is no compaction deferral. If the next request would exceed `effective_input`, the host compacts or ends the turn with a typed error rather than sending an oversized request.
- **Model-driven per-block compaction.** In its next program the model may call `context.compact({ blocks: [...] })`. Each entry selects a named block and booleans: `drop_tool_results`, `drop_images`, `drop_audio`, `drop_video`, `remove_block`; `summary` is required if and only if `remove_block` is true. Host validation and effects are in SelfCompact below. The model may also call this tool without a reminder.
- **Complete compaction (last resort).** At `complete_compact_tokens` (user-set; default derived as `min(floor(W * threshold_ratio), W - O_req - B)`), on `/compact override` (alias `/compact-hard`) or GUI "Full compaction", or after a context-overflow error, the host runs complete compaction without waiting for the model: it summarizes the oldest eligible balanced span with the configured summarizer (default current model), keeping the retained tail, using the fixed summary template; it retries once on truncation and fails with a typed error rather than truncating silently. Overflow recovery allows one compaction and retry. Complete compaction may run cheap pruning/offload first.
- **Cheap-first cascade.** For complete compaction and oversized outputs, stages run in order: cache-disciplined request shape → tool-result clearing/pruning → offload → image offload → optional archive tier → optional progressive section summaries → summary. Per-block drop actions are the model's cheap path; complete compaction is the host's backstop.
- **Cache discipline.** Keep a stable prefix, append-only history, and volatile content at the end. Mask tools instead of removing them from the tool list. Before a cache-invalidating edit, require a minimum number of tokens freed (a `clear_at_least`-style check) so the edit is worth the cache write; a summary call reuses the warm prefix.
- **Tool-result clearing.** Above a configurable threshold, clear the oldest tool results, keep the last N tool uses (default 3), exclude configured tools (memory, read), optionally clear tool inputs, and never clear a running async call. Record a `compaction/prune` event with shadowed seqs; originals stay in the log.
- **Offload and pruning.** Oversized tool results are pruned to head + marker + tail (defaults 8192/4096/1024 chars), huge outputs are written to a readable file with a preview and path (the agent can read the file back), and old images/audio/video are offloaded to placeholders naming the attachment path. Pruning events shadow only the affected items and keep originals in the log. Offloads are logged and restorable or explicitly marked permanent.
- **Archive tier (optional).** When pressure remains, the host may move the oldest eligible spans to an archive store and replace them with a lightweight marker plus a retrieval pointer, with no model call (Claude Code snip / OpenHands forgotten-ids pattern).
- **Progressive degradation (optional).** For large windows, logical sections can be summarized at staged thresholds (e.g. 0.75/0.85/0.9) instead of one cliff; behind a setting, off by default.
- **Recoverable by default.** Offloaded payloads keep a path; summaries include retrieval pointers for offloaded files, archived spans, subagents, background jobs, and goals. A redacted session-history export is searchable by the agent and the shadowed-event viewer shows originals in the GUI.
- **Harutal-owned only.** Harutal supports only OpenAI-compatible Chat Completions and Responses and does not use provider-side compaction features. Every compaction step is local, logged, and replayable; provider-emitted unknown items are never relied on.
- **Handoff (user action).** A user-triggered Handoff extracts goal-relevant context from the current session into a new session draft with relevant files, user-editable and linked to the parent. It complements compaction for task boundaries.
- **Summary template.** Fallback summaries use fixed sections: Goal; Constraints & Preferences; Progress (Done / In Progress / Blocked); Outstanding Work with recovery pointers for subagents, background jobs, and goals; Key Decisions; Next Steps; Critical Context. A short Codex-style handoff variant (progress and decisions; constraints/preferences; next steps; critical references) is allowed for short compactions. Preserve exact paths, commands, errors, identifiers, numbers, and user corrections. Do not inject the summarizer's analysis scratchpad; only the final summary enters history. A summary must shrink its source and fit the remaining budget. On an output-cap truncation, retry once with a shorter instruction; mark a twice-capped summary with a truncation disclosure.
- **Measurement anchors.** Prefer provider-reported usage for an identical request envelope; fall back to heuristics and show uncertainty (CJK and JSON schemas are under-priced by simple character ratios). Replacing history invalidates the cached suffix, so smaller context is not automatically cheaper; prefer head-anchored replacement and warm-prefix summarizer calls.

### SelfCompact (per-block compaction and reminders)

SelfCompact is the model-driven path. Instead of summarizing the whole conversation, the model acts on named blocks. A **named block** is the complete assistant message produced by one top-level `run_code` call plus all of its tool results and attachments; the block id comes from the call description `[block: <ids>] <goal>`.

#### Block action schema

```json
context.compact({
  blocks: [
    {
      "id": "b12",
      "drop_tool_results": true,
      "drop_images": false,
      "drop_audio": false,
      "drop_video": false,
      "remove_block": false,
      "summary": null
    },
    {
      "id": "b07",
      "drop_tool_results": false,
      "drop_images": true,
      "drop_audio": false,
      "drop_video": false,
      "remove_block": true,
      "summary": "..."
    }
  ]
})
```

- `id`: a named block in the current projection. Unknown ids, protected blocks (system prompt, active user message, in-flight/current block), and non-block seqs are rejected.
- `drop_tool_results`: boolean. Replace every tool result in the block with a placeholder naming the block id, original seq, and tool call id; the tool call message stays so pairs remain balanced.
- `drop_images`: boolean. Replace every image part in the block (including sampled video frames) with a placeholder naming the attachment id and path.
- `drop_audio`: boolean. Replace every audio block/part in the block with a placeholder naming the attachment id and path.
- `drop_video`: boolean. Replace every video block in the block and its derived frame images with a placeholder naming the attachment id and path.
- `remove_block`: boolean. Replace the whole block with `summary`: a compaction summary anchored at the block's first seq; all block seqs are shadowed.
- `summary`: required non-empty string if and only if `remove_block` is true; forbidden otherwise. It must fit `max_summary_tokens` and the remaining budget; by default it must also be smaller than the block it replaces.
- At least one boolean must be true. `remove_block: true` combined with any drop boolean (`drop_tool_results`, `drop_images`, `drop_audio`, `drop_video`) is rejected as ambiguous. A drop flag on a block with nothing to drop is reported as a no-op.
- Multiple blocks are validated and applied atomically. Originals stay in the append-only log; placeholders and summaries are projection replacements. The host appends one bracketed transaction (`compaction/start { trigger: "model_blocks" }` → per-block `compaction/prune` for drops or `compaction/summary` for removals → `compaction/end`); each event carries `block_id` and the shadowed seqs.

#### Reminder behavior

- Check at each tool-call boundary after results are appended. Token occupancy is the projected context size; it is not reset by tool calls.
- First reminder at `reminder_start_tokens` (default 350,000), then every `reminder_step_tokens` (default 50,000). If a single step jumps across several boundaries, emit one reminder at the current occupancy and schedule the next boundary above it.
- Message class by current occupancy: **soft** while `tokens < soft_until_tokens` (default 500,000); **hard push** from `soft_until_tokens` onward. Templates are configurable and include current tokens, the next reminder point, the complete-compact threshold, and a block index (id, token estimate, tool-result count, image count).
- Soft reminder: advisory; it lists the per-block options. Hard push: an explicit instruction to compact at least one block now and names the complete-compact threshold that will fire if ignored. When the built-in memory server is enabled for the session, both templates include a memory note: save durable facts, decisions, constraints, paths, or user preferences that are not already in memory before dropping or removing content; name the writable scopes; state that memory writes are allowed before compaction (including under hard enforcement); forbid secrets, raw tool output, and transient task state; and state that a memory write does not replace the required `context.compact` block action. Default per-turn caps: 10 writes, 2,000 chars per entry, 4,000 chars total. Pinned memory is re-rendered per request outside the compacted span as untrusted reference data in the user/input channel (see [memory.md](memory.md)). With `hard_push_enforcement = false` (default), the host does not block a turn for ignoring a hard push; it keeps reminding and complete compaction at the threshold is the enforcement.
- **Hard enforcement (`hard_push_enforcement`, default off).** When enabled, a hard push puts the next program in compaction-required mode: nested tool calls other than `context.compact`, read-only `context.stats`, and the built-in memory server's read/write tools are denied with a typed `compaction_required` error, and the program must still commit at least one valid block action. Memory writes are explicitly allowed beforehand — the model may save durable facts or decisions before compacting — but a memory write does not satisfy the block-action requirement. If the program ends without a valid block action, the host appends `compaction/violation`, returns a typed error to the model, and allows one retry; if the next program still has no valid block action, the host runs complete compaction (or ends the turn with a typed error if complete compaction is disabled or fails). Every violation is in the append-only trajectory.
- **User commands.** `/compact` appends a hard-push reminder with enforcement for the next step (even when `hard_push_enforcement` is off globally), so the model performs per-block compaction. `/compact override` (alias `/compact-hard`) bypasses the model and runs complete compaction immediately. The GUI "Compact" action mirrors `/compact`; "Full compaction" mirrors `/compact override`.
- After any successful block compaction, recompute tokens. If below `reminder_start_tokens`, reset the schedule; otherwise schedule the next 50k boundary above the new occupancy.
- The reminder is a log-only `compaction/reminder` event plus an injected runtime message in the next request projection; it never becomes a user message.

#### Complete compaction vs per-block compaction

| | Per-block (SelfCompact) | Complete compaction |
|---|---|---|
| Trigger | Reminder, `/compact`, or model calls `context.compact` | `complete_compact_tokens`, `/compact override` (alias `/compact-hard`), GUI "Full compaction", overflow |
| Who acts | Model chooses blocks and options | Host summarizer over the oldest eligible span |
| Summary | Only for `remove_block`, written by the model | Fixed template, written by the summarizer model |
| Granularity | Named block; tool results/images can be dropped without a summary | Oldest balanced span; retained tail kept verbatim |
| Result | Cheap cleanup or block replacement | Backstop that guarantees room under the threshold |

#### Settings

`selfcompact_enabled`, `reminder_start_tokens`, `reminder_step_tokens`, `soft_until_tokens`, `reminder_soft_template`, `reminder_hard_template`, `hard_push_enforcement` (default false), `complete_compact_tokens` (0 = derive from the model window), `threshold_ratio`, `retain_ratio`, `headroom_tokens`, `output_reserve_tokens`, `max_summary_tokens`, `summarizer_provider`, `summarizer_model`, plus the prune/offload settings. All are schema-defined, GUI-editable, and provenance-tagged. Per-model overrides are supported; if `reminder_start_tokens` is at or above the model's effective input budget, the host warns and either clamps it or falls back to the derived complete-compact threshold.

### Invariants

- The original events are never deleted or rewritten.
- The active user message and system prompt are never shadowed.
- The most recent `retain` tokens remain verbatim.
- Compaction never runs concurrently with another compaction on the same session.
- Stop cancels an in-flight compaction (marking it failed/cancelled without shadowing further events) or skill authoring; a later compaction or authoring run starts fresh.
- Skill suggestions never suspend or modify compaction; they rely on durable pending records and the authoring subagent's snapshot.
- A compaction failure leaves the log readable and the session usable.
- The GUI shows compaction markers; clicking one reveals the shadowed events and summary. The model sees only the summary and retained tail.
- Every reminder, enforcement violation, block action, placeholder, summary, and complete compaction is part of the append-only trajectory and audit log (see [gui.md](gui.md#trajectory-and-audit-view) and [sessions.md](sessions.md#compaction)).

Exact event shapes are in [sessions.md](sessions.md#compaction).
