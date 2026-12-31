# ADR-0049: RLM subagents, worktrees, structured data passing, and hybrid swarm board

- **Status:** Accepted
- **Date:** 2026-12-29
- **Amended:** 2026-12-30 (removed leaf `tools.agents.query` / `AgentQuery`, switched `spawn_rlm` to always-non-blocking reactive wakeup with `get_result(agent_id)` and `cancel(agent_id)`, removed `wait` / `tools.swarm.wait()`, raised `subagent_max_active` to `16`, added per-model `max_concurrent_requests`, refined Swarm Board + DX details, and delivered Phase 2b swarm ergonomics/cost visibility while raising `subagent_default_max_steps` default from `40` to `80`)
- **Deciders:** Harutal maintainers
- **Supersedes:** none (amends the RLM and teammate sections of [ADR 0007](0007-agents-rlm-teams-compaction.md))

## Context

[ADR 0007](0007-agents-rlm-teams-compaction.md) designed RLM subagents, teammates, named-agent TOML files, skills, and MCP permissions together before v1 existed. Real dogfooding of parallel Harutal agents and a fresh review of [alexzhang13/rlm](https://github.com/alexzhang13/rlm), Claude Code Agent Teams, DeepSeek Harness, Prime Agent, Codex CLI, and OpenCode surfaced five concrete gaps in ADR 0007:

1. **One code-mode-only child primitive instead of tool-less leaf queries.** Harutal's invariant is code mode only: every model operates with Monty Python and policy-checked tools. Tool-less single-shot leaf queries risk hallucinations on math or data-processing tasks, whereas a `workspace="inherit"`, `permissions="read-only"` child on the same model already sends the exact byte-identical harness + SDK + `AGENTS.md` prompt prefix as the parent for turn-1 prompt-cache reuse.
2. **No `git worktree` isolation.** Advisory `write_scopes` on a single shared working tree do not prevent concurrent Rust agents from breaking each other's builds or clobbering uncommitted hunks.
3. **No structured Python data passing or blob-backed payloads.** ADR 0007 treated RLM results as text only and had no mechanism to pass arbitrary Python structures from parent to child as external REPL variables (the core RLM invariant) or return arbitrary Python structures child to parent without log bloat.
4. **No warm-prefix `fork` mode.** Forking a child from a parent's completed-turn prefix avoids re-explaining the codebase and reuses the provider's KV cache.
5. **Rigid split between RLM children and teammates, plus premature coupling to skills/MCP/TOML agent files.** Subagents are immediately useful without skills, MCP, or external memory servers, and a unified reactive child model with an opt-out shared board is simpler and more observable in Mission Control than separate child species, blocking waits, and hidden private mailboxes.

## Decision

Harutal adopts a **unified reactive subagent and hybrid-board architecture** delivered incrementally, decoupled from skills, MCP, and external memory:

### 1. Single reactive execution primitive under `tools.agents.*`

The tool-less leaf `tools.agents.query` primitive is removed completely so every delegated task runs in code mode with Monty Python and policy-checked tools.

- **Non-blocking resumable RLM child (`tools.agents.spawn_rlm`):**
  - Signature: `tools.agents.spawn_rlm(*, prompt, name=None, role=None, context=None, model=None, reasoning=None, workspace="inherit", fork=False, board=True, resume=None, permissions=None, `compact_handoff=False, max_steps=80, timeout_ms=None) -> dict` (`max_steps` defaults to `limits.subagent_default_max_steps`, `80` by default).
  - Always **non-blocking** (no `wait` parameter): starts (or resumes via `resume=agent_id`) a durable child `SessionActor` linked to its parent (`lineage`), with its own Monty worker and segmented append-only session log, and immediately returns a handle `{ agent_id, name, role, status, model, reasoning, workspace, branch, permission_mode, board }`.
  - Optional `role` (`Option<SubagentRole>`, nutype custom sanitizer trims surrounding ASCII spaces only so newlines/tabs are never stripped before validation, trimmed non-empty single line of `<= 120` Unicode characters rejecting control characters and line/paragraph separators) describes what the worker owns so peers on the Swarm Board immediately know who to `@mention`. Persisted on `SubagentLineage.role` and returned in the handle; `role` is fixed at initial spawn and a subsequent `resume` keeps the child's persisted `role`.
  - To wait for child results, the caller finishes its turn and goes idle at 0 tokens; the host wakes it reactively when children settle or post `@mentions`.
  - Permission ceiling is always `<= caller/root` (children can never escalate permission mode or approval policy).
  - `fork=True` seeds the child's initial history from the parent's completed-turn prefix (warm KV cache) rather than starting blank.
- **Read settled result (`tools.agents.get_result`):**
  - Signature: `tools.agents.get_result(*, agent_id) -> dict`.
  - Reads a child session's latest settled turn result by exact `agent_id`: returns `{ agent_id, name, status, text, data, branch, diff_summary, usage, duration_ms }`, hydrating `data` as native Python from inline storage or `BlobStore`. If the child is currently running with no settled turn yet, returns `status: "running"`, `text: None`, `data: None`, `usage`, and `duration_ms`.
- **Scoped cancellation (`tools.agents.cancel`):**
  - Signature: `tools.agents.cancel(*, agent_id) -> dict`.
  - Cancels one child session and its descendants via its `CancelToken` (killing active child processes) without cancelling the caller or sibling workers.
- **Structured return (`tools.agents.set_result`):**
  - Signature: `tools.agents.set_result(*, value)`.
  - Retained unchanged so children return any JSON-compatible Python structure directly instead of prose/regex parsing.

### 2. Arbitrary JSON-compatible Python data passing + `BlobStore` offloading

- **Supported types:** Both parent to child `context` and child to parent `data` accept **any JSON-compatible Python structure** (`None`, `bool`, `int`, finite `float`, `str`, `list`, `dict` with `str` keys), validated via `harutal-runtime`'s depth, node-count, and byte-size guards (cycles, non-finite floats, non-string dict keys, bytes, tuples, sets, and callables fail with a typed `ToolError::Validation`).
- **Actionable validation paths:** `ToolError::Validation` for non-JSON values in `context=` or `set_result(value=...)` must include the exact failing path and runtime Python type (for example, `context.rows[3].data is bytes, expected a JSON type`).
- **Parent to child delivery (true RLM context-as-variable):**
  - The host injects `context` directly into the child's Monty Python environment (persisted in the child's durable `memory.session["context"]` and exposed directly as `context` so it survives worker crash and cold resume).
  - The child's initial LLM prompt receives **only constant-size metadata** (Python type, byte length, item count or top-level keys, and a short bounded preview) — never dumping large structures into the child's LLM context window.
- **Child to parent structured return (`data`):**
  - A child can return any JSON-compatible Python structure by calling `tools.agents.set_result(value=...)`, avoiding brittle text/regex `FINAL_VAR` parsing.
  - Calling `tools.agents.get_result(agent_id=...)` hydrates the returned `data` in the parent's Monty runtime as a native Python value (or `None` if the child returned text only).
- **BlobStore offloading (preventing JSONL log bloat):**
  - Serialized JSON payloads `<= 64 KiB` (`INLINE_DATA_LIMIT_BYTES`) are stored inline in the event log via `DataPayloadRef::Inline { value: serde_json::Value, bytes: u64, shape: DataShape }` (`serde_json::Value` is used strictly for the arbitrary JSON payload itself, matching `memory.session`).
  - Payloads `> 64 KiB` (up to a configurable cap, default `8 MiB`) are written once to the content-addressed `BlobStore` (`Sha256Digest`) and referenced in parent and child events via `DataPayloadRef::Blob { digest: Sha256Digest, bytes: NonZeroU64, shape: DataShape }`. `DataShape` is a structured tagged enum (`Null`, `Bool`, `Int`, `Float`, `Str { chars: u64 }`, `List { len: u64 }`, `Dict { len: u64, sample_keys: Vec<String> }`) rather than a free-form string. Secret redaction runs before persistence and before parent/child handoff.

### 3. Git worktree isolation with isolated `CARGO_TARGET_DIR` (and optional `sccache`)

- `SubagentWorkspace` is a tagged enum (`#[serde(tag = "kind", rename_all = "snake_case")]`): `Inherit` (default, shares parent's working tree — best for read-only exploration, review, and verification) or `Worktree { branch: GitBranchName, base_commit: GitCommitOid }` (creates an isolated `git worktree` on branch `harutal/<root-short>/<child-name>`).
- **Per-worktree `CARGO_TARGET_DIR` (`WorktreeCargoTarget::Isolated | Shared`, default `Isolated`):** When spawning or resuming a `Worktree` child inside a Cargo workspace (detected by `Cargo.toml` at the root workspace), Harutal injects `CARGO_TARGET_DIR=<worktree_path>/target` by default and automatically injects `RUSTC_WRAPPER=<sccache>` when `sccache` is found on `PATH`. This prevents cross-worktree `.rmeta`/`.rlib` clobbering (when parallel worktrees edit the same workspace crate) and stale `CARGO_MANIFEST_DIR` paths in cached test binaries after temporary worktrees are deleted, while still reusing compiled dependencies across worktrees via `sccache`. `Shared` (`CARGO_TARGET_DIR=<root_workspace>/target`) remains available as an explicit opt-in for non-overlapping crates or serial builds.
- Children never auto-merge into the root working tree; the parent (or user via Harutal's `Review` view) inspects and lands worktree branches explicitly, using typed `WorktreeDiffSummary { files_changed: u32, insertions: u64, deletions: u64, paths: Vec<PathBuf> }`.

### 4. Strong Rust domain model & lineage invariants

Following Harutal's type rules, invalid subagent states are made unrepresentable at construction:

- **Identifiers & counts:** `SwarmPostId` (`TypedUuid` UUIDv7), existing `SessionId` / `ProviderId` / `ModelId` / `ReasoningLevel` / `ToolName` / `Seq` / `Sha256Digest`, `SubagentName` (`nutype`: 1–32 lowercase `[a-z0-9-_]`, starting with `[a-z0-9]`, reserving `"lead"` and `"all"` for `@lead` / `@all` board addressing), `SubagentRole` (`nutype`: trimmed single-line non-empty string, `<= 120` chars), `GitBranchName` (`nutype` rejecting whitespace, control chars, `..`, leading `-`), `GitCommitOid` (strict 40-char lowercase hex), and `SubagentDepth(NonZeroU32)` (children are always depth `>= 1`).
- **No `AgentQuery` / `QueryId`:** `QueryId` and `SessionEvent::AgentQuery` (`agent/query`) are removed completely with no legacy replay shim; pre-release local sessions containing `agent/query` are deleted during implementation.
- **Name collision auto-deduplication:** When a spawn requests a `SubagentName` already used in the root tree, the host deterministically deduplicates it (`name`, `name-2`, `name-3`, …, truncating the stem as needed to stay within the 32-char limit) and returns the resolved `name` in the spawn handle so fixed-name fan-out loops work without retry errors and `@name` board addressing stays unambiguous.
- **Grouped lineage on `SessionHeader`:** One additive `lineage: Option<SubagentLineage>` struct (`root_session_id`, `parent_session_id`, `depth`, `name`, optional `role: Option<SubagentRole>`, `workspace: SubagentWorkspace`, `board: BoardParticipation`) instead of independent optional fields that could drift out of sync.
- **Enums for modes, board mentions, heartbeats, & outcomes:** `SubagentSeed` (`Fresh` | `Fork { parent_seq: Seq }` | `Resume { child_session_id: SessionId }` — making `fork=True` + `resume` unrepresentable in Rust), `BoardParticipation` (`Joined` | `Isolated`), `SwarmMention` (`Lead` | `All` | `Agent(SubagentName)`), `SubagentHeartbeat { steps: u32, elapsed: Duration, last_tool: Option<ToolName> }`, `SubagentStatus` (`Completed` | `MaxStepsReached` | `TimedOut` | `Cancelled` | `Failed` | `BudgetExhausted`), root session lifecycle state `WaitingForChildren`, and `WorktreeCargoTarget` (`Shared` | `Isolated`).
- **Durations & usage:** `std::time::Duration` (serialized via `crate::ids::duration_millis`) and `harutal_core::llm::UsageStats` (`u64` counts) — never bare `_ms` integers or untyped maps in Rust event payloads.

### 5. Hybrid root-session Swarm Board, reactive wakeup, and concurrency budgets

- Every root session owns **one durable, append-only Swarm Board** stored as `swarm/post` events in the root session log.
- All spawned children join that board **by default** (`board=True`), and the parent can explicitly isolate any child with `board=False` (for blind independent reviewers or noisy bulk fan-outs). Isolated children cannot read or post on the board, while still delivering settlement notices directly to their parent.
- **Board tools (`tools.swarm.*`) — no `tools.swarm.wait()`:**
  - `tools.swarm.post(*, body, reply_to=None)` — validates that `reply_to` (`Option<SwarmPostId>`) refers to an existing `swarm/post` `post_id` on the root board (failing with typed `ToolError::Validation`, wire `VALIDATION`, if unknown, without appending an event), appends the `swarm/post` event (`reply_to` omitted on wire when `None`, defaults to `None` when absent on decode) parsed for `@lead`, `@all`, and `@<name>` mentions (`SwarmMention`), and dispatches it to addressed `Joined` sessions.
  - `tools.swarm.read(*, since_seq=None, limit=50, for_me=False, reply_to=None)` — reads board history deterministically from the single root append-only log (full Mission Control visibility across all root log segments, zero hidden mailboxes; results ordered by ascending `seq`, capped at `limit` after filters, `since_seq` keeps `seq > since_seq`). `for_me=True` returns posts authored by the caller, mentioning the caller (`@lead` for root, `@<name>` for a child) or `@all`, or replying directly (`reply_to`) to a post authored by the caller. `reply_to=<post_id>` returns that root/target post plus its replies (transitive `reply_to` descendants) ordered by `seq`, returning an empty `posts` list when `<post_id>` is not on the board. Both tools deny isolated `board=False` children (`PERMISSION_DENIED`).
  - There is **no `tools.swarm.wait()`** and no blocking wait flag on `spawn_rlm`: waiting inside `run_code` collides with `program_timeout_ms`, risks deadlocks, and cannot reason without waking the LLM.
- **Peer roster discovery & two-mode orchestration (Letta swarm findings):**
  - `board=True` children receive a compact active peer roster (`name` + `role` of other non-cancelled `Joined` peers in the root tree, sorted deterministically by roster name, excluding the child itself) prepended to their initial prompt on join (never injected into `board=False` isolated children) and can refresh it via `tools.agents.list_agents()`, so teammates know immediately who owns each area without probing or funneling everything through `@lead`.
  - **Two-mode prompt guidance:** Coupled, exploratory, multi-file work (debugging, co-design, optimization) uses persistent `board=True` peers instructed to share dead ends, cross-file assumptions, and bug catches directly via `@<teammate>`. Decomposable fan-outs and independent blind reviews use ephemeral `board=False` workers orchestrated in Python via `context=` + `get_result(agent_id)` for tighter cost control and reviewer independence.
- **Live tree-wide token visibility & optional budget:**
  - Aggregate exact `UsageStats` across root + all descendants (`tree_usage` plus per-child cumulative `usage` in `list_agents()` and Mission Control) so Swarm Board spend is never invisible. Per-child `usage` sums top-level `usage` events from that child's full session log (across sealed and active segments, never double-counted from parent `subagent/settled` summaries); `tree_usage` sums root's `usage` plus each descendant's `usage` once.
  - Persistent `board=True` workers rely on Harutal's self-compaction + `memory.session` to prevent unbounded context growth across long runs.
  - Optional `limits.subagent_tree_max_tokens: Option<NonZeroU64>` (default `None` = unlimited) schema-driven in `Settings → Limits` with provenance (`SettingType::OptionalInteger`, empty = unlimited); once aggregate tree `input_tokens + output_tokens` **reaches or exceeds** the cap (`>=`), further `spawn_rlm` calls (including `resume`) fail with typed `ToolError::BudgetExceeded` (`BUDGET_EXCEEDED`, catchable) and autonomous board wakeups are suppressed/rejected without starting an LLM turn: board dispatch does not enqueue new board wake items, an idle child's inbound autonomous wake settles with `SubagentStatus::BudgetExhausted` (`budget_exhausted` on `subagent/settled` and `list_agents`), and a root session's `DeliverInbound` drains pending autonomous items and emits a warning plus idle/waiting status without starting a turn.
- **Reactive delivery & wakeup rules:**
  - **Busy session** (mid-`run_code` or mid-stream): inbound `@mention` board posts and child settlement notices are queued, coalesced, and injected as one batch right after the current `run_code` completes (before the next LLM step), never interrupting mid-program.
  - **Idle session** (`waiting` child, or `WaitingForChildren` / `Idle` root): pending unread posts and settlement notices are coalesced and wake the session immediately with a new turn carrying the batch.
  - **Settlement notices:** When a child turn finishes, the parent receives a compact notice carrying `agent_id`, `name`, `status`, `text_excerpt`, `has_data`, `data_shape`, `branch`, `diff_summary`, `usage`, and `duration_ms`, directing the parent to `tools.agents.get_result(agent_id=...)` to hydrate full `text`/`data` in Python.
- **Root `WaitingForChildren` vs `Idle`:**
  - If the root finishes a turn while `>= 1` descendants are actively `running`, the root enters `WaitingForChildren` (0 token cost; GUI displays the waiting status with an active cascading **Stop** button; `harutal-cli` remains alive; either a child event or a new user message wakes the root immediately).
  - Sleeping `waiting` children do **not** keep the root in `WaitingForChildren`; once no descendant is actively `running` and the root settles, the root transitions to `Idle`.
- **Zero-chatter idle behavior, worker eviction, & anti-ping-pong guards:**
  - While the board has no unread posts for a child, zero board tokens are injected into its prompt.
  - When a `board=True` child finishes its turn and sleeps (`waiting`), the host closes its Monty worker process after persisting `memory.session`/`context` so sleeping workers hold **0 tokens and 0 worker RAM** (transparently respawning the worker when woken by `@name` or `resume=agent_id`), and bounds total wakeable workers per tree.
  - Consecutive autonomous worker↔worker board wakeups without root/user intervention are capped by `limits.swarm_max_autonomous_hops` (default `12`) so teammates cannot loop indefinitely.
- **Safety, toggle, & budget invariants (host-enforced):**
  - **Optional toggle (`agent.subagents_enabled`, default `true`):** Schema-driven setting editable in `Settings → Agent`. When disabled (for example, when running controlled single-agent benchmarks such as FrontierHarness), Harutal omits `tools.agents.*` and `tools.swarm.*` from the generated Monty SDK, omits the subagent/RLM section from the harness system prompt, and rejects any direct call fail-closed in the host pipeline. Because toggling changes the SDK and prompt digest, mid-session toggles follow Harutal's existing mid-session confirmation flow.
  - Default caps (all schema-driven in `Settings → Limits`): `subagent_max_depth = 2`, `subagent_max_active = 16` (raised from `8` after removing leaf queries), `swarm_max_autonomous_hops = 12`, `subagent_tree_max_tokens = None` (optional tree-wide token cap), `subagent_max_data_bytes = 8 MiB`, `subagent_default_max_steps = 80` (raised from `40` in Phase 2b), and `worktree_cargo_target = "isolated"` (per-worktree `CARGO_TARGET_DIR=<worktree>/target` plus automatic `RUSTC_WRAPPER=<sccache>` when `sccache` is on `PATH`; `"shared"` is opt-in). (`subagent_max_parallel_queries` is removed.)
  - **Per-model concurrency cap (`providers.<p>.models.<m>.max_concurrent_requests: Option<NonZeroU32>`, default `None` = unlimited):** Schema-driven setting in `Settings → Models`, enforced per `(ProviderId, ModelId)` in the shared host/LLM layer across all root sessions and subagents (`InProcessHost` and `harutald`). Waiting for a semaphore slot is cooperatively cancellable via `CancelToken` and completes before provider HTTP request timeouts begin.
  - **Cascading Stop:** Stopping a parent immediately cancels all active descendants and terminates their shell process groups.

### 6. Model selection, per-model RLM eligibility, display-name routing, heartbeats, and permission narrowing

- **Default RLM model (`agent.subagent_provider`, `agent.subagent_model`, `agent.subagent_reasoning`):** Schema-driven setting in `Settings → Agent`. Defaults to `None` (`Same as main agent`), inheriting the caller's active model unless overridden. When explicitly configured, spawning fails explicitly (never silently falling back to an expensive main model) if that model is later removed or disabled for RLM use.
- **Per-model RLM eligibility (`providers.<p>.models.<m>.rlm_enabled: bool`, default `true`):** Schema-driven toggle in `Settings → Models` under Capabilities. Subagents always require `tool_calling = true`; models with `tool_calling = false` or `rlm_enabled = false` cannot be selected by `tools.agents.spawn_rlm`.
- **Display-name routing & discovery (`tools.agents.list_models`):**
  - `tools.agents.list_models()` is a read-only tool (keeping the static harness prompt cache-stable across Settings toggles) returning every RLM-enabled, tool-calling model with a **single unambiguous copyable `selector`** (the exact `display_name` when unique, or `provider/display_name` when colliding — no redundant separate `display_name` field), plus `provider`, `is_default`, `reasoning_levels`, `default_reasoning`, `context_window`, `image_input`, and `max_concurrent_requests`.
  - `spawn_rlm(model=...)` accepts a `selector` / `display_name` (exact → case-insensitive → `provider/display_name` → wire `ModelId` fallback) so user prompts and provider migrations stay portable across endpoints. Duplicate display names across RLM-enabled models emit a non-blocking warning in Settings and return a typed disambiguation error listing `provider/display_name` handles.
  - Events (`subagent/spawned`, `session/route`) still persist the exact resolved wire `(ProviderId, ModelId)` so `OriginIdentity` filtering, prompt caching, and replay remain deterministic.
- **Event-log-backed child route & live heartbeats (`session/route` + `tools.agents.list_agents`):**
  - Every child session records its active `(provider, model, reasoning, permission_mode)` in its own append-only log via `SessionEvent::SessionRoute` (`session/route`) on spawn and on any model/permission update (also retained across segment compaction checkpoints).
  - `tools.agents.list_agents()` is a read-only tool returning child sessions in the root tree (derived from session logs + live runtime state) plus aggregate `tree_usage`: each child includes `agent_id`, `name`, `role`, `depth`, `active`, `status`, `board`, `model` (`display_name`), `model_configured`, `reasoning`, `workspace`, `branch`, `permission_mode`, per-child cumulative `usage`, and cheap zero-transcript heartbeat fields (`steps`, `elapsed_ms`, `last_tool`), with top-level `tree_usage` holding exact `UsageStats` summed across root + all descendants. Mission Control's Context column and Inspector Context-usage row resolve each session's `context_window` from its own `session/route` `(provider, model)` plus configured capabilities rather than the root's `top_bar.context_window`.
  - Resuming a child with `model=None` reuses the child's last recorded `(provider, model, reasoning)` from its event log; if that model is no longer configured or RLM-enabled, `spawn_rlm` returns a clear typed error instructing the caller to pick a replacement via `list_models()` and pass `model=...`.
- **Smart compaction on RLM model swap:**
  - Because Harutal never sends `AssistantPart::Reasoning` text on the wire and already origin-filters `ProviderItem`s (ADR 0025/0040) and resets stateful Responses chains (ADR 0026), swapping models (including provider swaps of the same model) uses origin-filtered replay by default without destructive forced compaction.
  - On a `resume` model swap, Harutal automatically runs `FullCompaction` on the child session **only** when: (1) the target model has `ReasoningReplayRequirement::ReasoningContent` and prior assistant turns lack matching-origin `reasoning_content`, (2) the child's last reported input tokens exceed the new model's compaction threshold, or (3) the caller explicitly sets `compact_handoff=True`. If the child's history already exceeds the target model's native context window `W_new`, swap fails cleanly with a budget error rather than overflowing compaction.
- **Least-privilege permission narrowing (`permissions`):** `spawn_rlm` accepts an optional `permissions` parameter (`read-only`, `workspace-write`, `danger-full-access`) that can narrow a child below the caller's active `permission_mode` (e.g. a `read-only` reviewer under a `workspace-write` parent) and rejects any attempt to escalate above the caller's mode.

### 7. Phased rollout

- **Phase 1 (completed baseline, amended):** `tools.agents.spawn_rlm`, `tools.agents.set_result`, `tools.agents.list_models`, `tools.agents.list_agents` (`context`/`data` with `BlobStore` offloading `> 64 KiB`, `workspace="inherit"|"worktree"` + shared `CARGO_TARGET_DIR`, `fork=True|False`, `board=True|False` persisted on `SubagentLineage`, `resume`), `agent.subagents_enabled` toggle, cascading `Stop`, and Mission Control tree + approval triage.
- **Phase 2 (completed reactive swarm amendment):** Remove `tools.agents.query` / `QueryId` / `SessionEvent::AgentQuery` / `subagent_max_parallel_queries`; raise `subagent_max_active` to `16`; add per-model `max_concurrent_requests`; make `spawn_rlm` always non-blocking with `get_result(agent_id)` and `cancel(agent_id)`; add `tools.swarm.{post,read}` (`swarm/post`, reactive post-`run_code`/idle delivery, root `WaitingForChildren`, Monty worker eviction when `waiting`, `limits.swarm_max_autonomous_hops`, live heartbeats, name auto-deduplication, path+type JSON validation errors, and single-`selector` `list_models()`) so `board=True` is live rather than a no-op; add live Swarm Board panel in Mission Control.
- **Phase 2b (completed swarm ergonomics & cost visibility):** `SubagentRole` (`nutype` trimmed single-line `<= 120` chars, no control chars) on `SubagentLineage` + `spawn_rlm`/`list_agents` + compact active peer roster in `board=True` initial prompts; `swarm.post(reply_to=...)` existing-post validation and `swarm.read(for_me=..., reply_to=...)` filters on the single root append-only log; two-mode peer-first prompt guidance; live aggregate `tree_usage` + per-child `usage` in `list_agents()` and Mission Control; optional `limits.subagent_tree_max_tokens` enforced with typed `BUDGET_EXCEEDED` / `SubagentStatus::BudgetExhausted`; per-session context-window `%` from `session/route` + config in Mission Control; `limits.subagent_default_max_steps` default raised `40` -> `80`.
- **Phase 3 (personas & mixed-model presets):** GUI-editable named personas (`Explorer`, `Implementer`, `Reviewer`, etc.) built on `Settings → Models`, bundling `(model, reasoning, permissions, workspace_default, board_default, role_prompt)` and exposed via `list_personas()` + `spawn_rlm(persona=...)`. Once ad-hoc model-override ergonomics are settled, personas may replace raw `list_models()` as the primary model-visible subagent discovery surface.

## Consequences

- **Easier:** Every delegated task runs in code mode with real Python tools (no prose math hallucinations); parallel coding across isolated worktrees without broken shared builds; true RLM symbolic Python-to-Python recursion without regex parsing; zero `program_timeout_ms` resets from blocked parent waits; immediate per-model concurrency control for local/rate-limited models; clean single-agent benchmarking via `agent.subagents_enabled = false`.
- **Harder:** `harutal-store` supports generic JSON data blobs alongside images in `BlobStore`, `harutal-agent` manages reactive wakeup/coalescing, root `WaitingForChildren`, Monty worker eviction, git worktree lifecycle, and cascading cancellation, and the shared host/LLM layer enforces per-`(ProviderId, ModelId)` semaphores. Pre-release sessions containing `agent/query` are deleted during Phase 2 implementation.
- **Follow-up:** Implement the Phase 2 amendment above across `harutal-core`, `harutal-config`, `harutal-runtime`, `harutal-agent`, `harutal-host`, `harutal-cli`, and `harutal-app`.

## Alternatives considered

| Alternative | Why not chosen |
|---|---|
| Tool-less leaf `tools.agents.query` primitive | Violates code-mode-only invariant and risks hallucination on math/data-processing tasks; a `workspace="inherit"`, `permissions="read-only"` child on the same model already reuses the parent's byte-identical system prompt prefix for turn-1 prompt caching. |
| Blocking `spawn_rlm(..., wait=True)` or `tools.swarm.wait()` inside `run_code` | Collides with `program_timeout_ms`, risks deadlocks, and Python cannot reason about steering replies without waking the LLM; always-non-blocking spawns with reactive post-`run_code`/idle wakeups and `get_result(agent_id)` keep the model in the loop with 0 idle token cost. |
| Private per-agent mailboxes (Claude Code style) only | Hides peer context from other teammates and complicates human oversight in Mission Control. |
| Separate incompatible RLM child vs Teammate species (original ADR 0007) | Duplicates actor/session lifecycle; a unified child with `BoardParticipation` handles both collaborative teammates and isolated blind workers cleanly. |
| Isolated `CARGO_TARGET_DIR` per worktree | Multiplies multi-GB `target/` directories on disk and lets concurrent `rustc`/linkers exhaust RAM and stall the desktop. |
| Text-only `FINAL_VAR` return parsing (`alexzhang13/rlm`) | Brittle regex parsing and forces large structured results through LLM output tokens; native Monty/JSON `data` return with `BlobStore` offloading is exact and lossless. |
| Storing all `context`/`data` inline in JSONL | Causes severe write amplification and bloats session logs on large RLM structures. |

## References

- [ADR 0007: Named agents, RLM, teammates, and compaction](0007-agents-rlm-teams-compaction.md)
- [ADR 0042: Session memory dict (`memory.session`)](0042-session-memory-dict.md)
- [ADR 0048: Low-priority `shell.exec` execution](0048-shell-process-priority.md)
- [alexzhang13/rlm](https://github.com/alexzhang13/rlm) — accessed 2026-12-29
- [Recursive Language Models (arXiv:2512.24601)](https://arxiv.org/abs/2512.24601) — accessed 2026-12-29
- [RLM/teams/compaction research](../research/rlm-teams-compaction.md)
- [Studying Swarm Architectures (Letta)](https://www.letta.com/blog/studying-swarm-architectures/) — accessed 2026-12-30
