# ADR-0049: RLM subagents, worktrees, structured data passing, and hybrid swarm board

- **Status:** Accepted
- **Date:** 2026-12-29
- **Deciders:** Harutal maintainers
- **Supersedes:** none (amends the RLM and teammate sections of [ADR 0007](0007-agents-rlm-teams-compaction.md))

## Context

[ADR 0007](0007-agents-rlm-teams-compaction.md) designed RLM subagents, teammates, named-agent TOML files, skills, and MCP permissions together before v1 existed. Real dogfooding of parallel Harutal agents and a fresh review of [alexzhang13/rlm](https://github.com/alexzhang13/rlm), Claude Code Agent Teams, DeepSeek Harness, Prime Agent, Codex CLI, and OpenCode surfaced five concrete gaps in ADR 0007:

1. **No lightweight leaf query primitive.** ADR 0007 only exposed full recursive child sessions (`tools.agents.rlm`), missing the tool-less single-pass `llm_query` primitive that makes code-mode Python map-reduce (`asyncio.gather`) fast and cheap.
2. **No `git worktree` isolation.** Advisory `write_scopes` on a single shared working tree do not prevent concurrent Rust agents from breaking each other's builds or clobbering uncommitted hunks.
3. **No structured Python data passing or blob-backed payloads.** ADR 0007 treated RLM results as text only and had no mechanism to pass arbitrary Python structures from parent to child as external REPL variables (the core RLM invariant) or return arbitrary Python structures child to parent without log bloat.
4. **No warm-prefix `fork` mode.** Forking a child from a parent's completed-turn prefix avoids re-explaining the codebase and reuses the provider's KV cache.
5. **Rigid split between RLM children and teammates, plus premature coupling to skills/MCP/TOML agent files.** Subagents are immediately useful without skills, MCP, or external memory servers, and a unified child model with an opt-out shared board is simpler and more observable in Mission Control than separate child species and hidden private mailboxes.

## Decision

Harutal adopts a **unified subagent and hybrid-board architecture** delivered in three incremental phases, decoupled from skills, MCP, and external memory:

### 1. Two execution primitives under `tools.agents.*`

- **Leaf single-shot query (`tools.agents.query`):**
  - Signature: `tools.agents.query(*, prompt, context=None, model=None, reasoning=None, max_output_tokens=None) -> dict`.
  - Runs a single OpenAI-compatible completion with **no Monty worker, no tools, no recursion, and no board membership**.
  - Accepts any JSON-compatible Python structure for `context` (formatted/serialized for the leaf call without ever printing into the parent's LLM prompt window).
  - Works natively with `asyncio.gather` in Monty for parallel map-reduce.
  - Returns `{ text, usage, model, duration_ms }` and logs an `agent/query` event in the caller's session log.
- **Resumable RLM child (`tools.agents.spawn_rlm`):**
  - Signature: `tools.agents.spawn_rlm(*, prompt, name=None, context=None, model=None, reasoning=None, workspace="inherit", fork=False, board=True, resume=None, max_steps=40, timeout_ms=None) -> dict`.
  - Spawns (or resumes via `resume=agent_id`) a durable child `SessionActor` linked to its parent (`lineage`), with its own Monty worker and segmented append-only session log.
  - Permission ceiling is always `<= caller/root` (children can never escalate permission mode or approval policy).
  - `fork=True` seeds the child's initial history from the parent's completed-turn prefix (warm KV cache) rather than starting blank.
  - Returns `{ agent_id, name, status, text, data, branch, diff_summary, usage, duration_ms }`.

### 2. Arbitrary JSON-compatible Python data passing + `BlobStore` offloading

- **Supported types:** Both parent to child `context` and child to parent `data` accept **any JSON-compatible Python structure** (`None`, `bool`, `int`, finite `float`, `str`, `list`, `dict` with `str` keys), validated via `harutal-runtime`'s depth, node-count, and byte-size guards (cycles, non-finite floats, non-string dict keys, and callables fail with a typed `ToolError::Validation`).
- **Parent to child delivery (true RLM context-as-variable):**
  - The host injects `context` directly into the child's Monty Python environment (persisted in the child's durable `memory.session["context"]` and exposed directly as `context` so it survives worker crash and cold resume).
  - The child's initial LLM prompt receives **only constant-size metadata** (Python type, byte length, item count or top-level keys, and a short bounded preview) — never dumping large structures into the child's LLM context window.
- **Child to parent structured return (`data`):**
  - A child can return any JSON-compatible Python structure by calling `tools.agents.set_result(value=...)`, avoiding brittle text/regex `FINAL_VAR` parsing.
  - The returned `data` arrives in the parent's Monty runtime as a native Python value (or `None` if the child returned text only).
- **BlobStore offloading (preventing JSONL log bloat):**
  - Serialized JSON payloads `<= 64 KiB` (`INLINE_DATA_LIMIT_BYTES`) are stored inline in the event log via `DataPayloadRef::Inline { value: serde_json::Value, bytes: u64, shape: DataShape }` (`serde_json::Value` is used strictly for the arbitrary JSON payload itself, matching `memory.session`).
  - Payloads `> 64 KiB` (up to a configurable cap, default `8 MiB`) are written once to the content-addressed `BlobStore` (`Sha256Digest`) and referenced in parent and child events via `DataPayloadRef::Blob { digest: Sha256Digest, bytes: NonZeroU64, shape: DataShape }`. `DataShape` is a structured tagged enum (`Null`, `Bool`, `Int`, `Float`, `Str { chars: u64 }`, `List { len: u64 }`, `Dict { len: u64, sample_keys: Vec<String> }`) rather than a free-form string. Secret redaction runs before persistence and before parent/child handoff.

### 3. Git worktree isolation with shared `CARGO_TARGET_DIR`

- `SubagentWorkspace` is a tagged enum (`#[serde(tag = "kind", rename_all = "snake_case")]`): `Inherit` (default, shares parent's working tree — best for read-only exploration, review, and verification) or `Worktree { branch: GitBranchName, base_commit: GitCommitOid }` (creates an isolated `git worktree` on branch `harutal/<root-short>/<child-name>`).
- **Shared `CARGO_TARGET_DIR` (`WorktreeCargoTarget::Shared | Isolated`, default `Shared`):** When spawning a `Worktree` child inside a Cargo workspace (detected by `Cargo.toml` at the root workspace) and `CARGO_TARGET_DIR` is not already explicitly overridden, Harutal injects `CARGO_TARGET_DIR=<root_workspace>/target` into the child's `ShellEnvironment`. This preserves fast incremental builds, avoids multiplying multi-GB `target/` directories across worktrees, and lets Cargo's file lock serialize heavy `rustc`/linker memory spikes while LLM turns and file edits remain fully parallel.
- Children never auto-merge into the root working tree; the parent (or user via Harutal's `Review` view) inspects and lands worktree branches explicitly, using typed `WorktreeDiffSummary { files_changed: u32, insertions: u64, deletions: u64, paths: Vec<PathBuf> }`.

### 4. Strong Rust domain model & lineage invariants

Following Harutal's type rules, invalid subagent states are made unrepresentable at construction:

- **Identifiers & counts:** `QueryId` (`TypedUuid` UUIDv7), existing `SessionId` / `ProviderId` / `ModelId` / `ReasoningLevel` / `Seq` / `Sha256Digest`, `SubagentName` (`nutype`: 1–32 lowercase `[a-z0-9-_]`, starting with `[a-z0-9]`, rejecting `"lead"` and `"all"`), `GitBranchName` (`nutype` rejecting whitespace, control chars, `..`, leading `-`), `GitCommitOid` (strict 40-char lowercase hex), and `SubagentDepth(NonZeroU32)` (children are always depth `>= 1`).
- **Grouped lineage on `SessionHeader`:** One additive `lineage: Option<SubagentLineage>` struct (`root_session_id`, `parent_session_id`, `depth`, `name`, `workspace: SubagentWorkspace`, `board: BoardParticipation`) instead of independent optional fields that could drift out of sync.
- **Enums for modes & outcomes:** `SubagentSeed` (`Fresh` | `Fork { parent_seq: Seq }` | `Resume { child_session_id: SessionId }` — making `fork=True` + `resume` unrepresentable in Rust), `BoardParticipation` (`Joined` | `Isolated`), `SubagentStatus` (`Completed` | `MaxStepsReached` | `TimedOut` | `Cancelled` | `Failed` | `BudgetExhausted`), and `WorktreeCargoTarget` (`Shared` | `Isolated`).
- **Durations & usage:** `std::time::Duration` (serialized via `crate::ids::duration_millis`) and `harutal_core::llm::UsageStats` (`u64` counts) — never bare `_ms` integers or untyped maps in Rust event payloads.

### 5. Hybrid root-session Swarm Board (`board=True` default, `board=False` opt-out)

- Every root session owns **one durable, append-only Swarm Board** stored as `swarm/post` events in the root session log (implemented in Phase 2; `board: BoardParticipation` is persisted on child lineage from Phase 1).
- All spawned children join that board **by default** (`board=True`), and the parent can explicitly isolate any child with `board=False` (for blind independent reviewers or noisy bulk map-reduce fan-outs). Leaf `agents.query` calls never join the board.
- **Zero-chatter / zero-cost idle behavior:**
  - While the board has no unread posts for a child, zero board tokens are injected into its prompt.
  - When a `board=True` child finishes its turn, it sleeps (`waiting`) at **0 token cost** and can be woken either by `@name` on the board (Phase 2 `tools.swarm.post`) or by `resume=agent_id` from an ancestor.
- **Safety, toggle, & budget invariants (host-enforced across the tree):**
  - **Optional toggle (`agent.subagents_enabled`, default `true`):** Schema-driven setting editable in `Settings → Agent`. When disabled (for example, when running controlled single-agent benchmarks such as FrontierHarness), Harutal omits `tools.agents.*` (and `tools.swarm.*`) from the generated Monty SDK, omits the subagent/RLM section from the harness system prompt, and rejects any direct call fail-closed in the host pipeline. Because toggling changes the SDK and prompt digest, mid-session toggles follow Harutal's existing mid-session confirmation flow.
  - Default caps (all schema-driven in `Settings → Limits`): `subagent_max_depth = 2`, `subagent_max_active = 8`, `subagent_max_parallel_queries = 16`, `subagent_max_data_bytes = 8 MiB`, `subagent_default_max_steps = 40`, and `worktree_cargo_target = "shared"`.
  - **Cascading Stop:** Stopping a parent immediately cancels all active descendants and terminates their shell process groups.

### 6. Model selection, per-model RLM eligibility, display-name routing, and permission narrowing

- **Default RLM model (`agent.subagent_provider`, `agent.subagent_model`, `agent.subagent_reasoning`):** Schema-driven setting in `Settings → Agent`. Defaults to `None` (`Same as main agent`), inheriting the caller's active model unless overridden. When explicitly configured, spawning fails explicitly (never silently falling back to an expensive main model) if that model is later removed or disabled for RLM use.
- **Per-model RLM eligibility (`providers.<p>.models.<m>.rlm_enabled: bool`, default `true`):** Schema-driven toggle in `Settings → Models` under Capabilities. Subagents always require `tool_calling = true`; models with `tool_calling = false` or `rlm_enabled = false` cannot be selected by `tools.agents.spawn_rlm` or `tools.agents.query`.
- **Display-name routing & discovery (`tools.agents.list_models`):**
  - `tools.agents.list_models()` is a read-only tool (keeping the static harness prompt cache-stable across Settings toggles) returning every RLM-enabled, tool-calling model with its `display_name`, disambiguated `ref` (`provider/display_name` when colliding), `provider`, `is_default`, `reasoning_levels`, `default_reasoning`, `context_window`, and `image_input`.
  - `spawn_rlm(model=...)` and `query(model=...)` accept a `display_name` (exact → case-insensitive → `provider/display_name` → wire `ModelId` fallback) so user prompts and provider migrations stay portable across endpoints. Duplicate display names across RLM-enabled models emit a non-blocking warning in Settings and return a typed disambiguation error listing `provider/display_name` handles.
  - Events (`subagent/spawned`, `agent/query`, `session/route`) still persist the exact resolved wire `(ProviderId, ModelId)` so `OriginIdentity` filtering, prompt caching, and replay remain deterministic.
- **Event-log-backed child route & inspection (`session/route` + `tools.agents.list_agents`):**
  - Every child session records its active `(provider, model, reasoning, permission_mode)` in its own append-only log via `SessionEvent::SessionRoute` (`session/route`) on spawn and on any model/permission update (also retained across segment compaction checkpoints).
  - `tools.agents.list_agents()` is a read-only tool returning child sessions in the root tree (derived from session logs + active status): `agent_id`, `name`, `depth`, `status`, `model` (`display_name`), `model_configured`, `reasoning`, `workspace`, `branch`, and `permission_mode`.
  - Resuming a child with `model=None` reuses the child's last recorded `(provider, model, reasoning)` from its event log; if that model is no longer configured or RLM-enabled, `spawn_rlm` returns a clear typed error instructing the caller to pick a replacement via `list_models()` and pass `model=...`.
- **Smart compaction on RLM model swap:**
  - Because Harutal never sends `AssistantPart::Reasoning` text on the wire and already origin-filters `ProviderItem`s (ADR 0025/0040) and resets stateful Responses chains (ADR 0026), swapping models (including provider swaps of the same model) uses origin-filtered replay by default without destructive forced compaction.
  - On a `resume` model swap, Harutal automatically runs `FullCompaction` on the child session **only** when: (1) the target model has `ReasoningReplayRequirement::ReasoningContent` and prior assistant turns lack matching-origin `reasoning_content`, (2) the child's last reported input tokens exceed the new model's compaction threshold, or (3) the caller explicitly sets `compact_handoff=True`. If the child's history already exceeds the target model's native context window `W_new`, swap fails cleanly with a budget error rather than overflowing compaction.
- **Least-privilege permission narrowing (`permissions`):** `spawn_rlm` accepts an optional `permissions` parameter (`read-only`, `workspace-write`, `danger-full-access`) that can narrow a child below the caller's active `permission_mode` (e.g. a `read-only` reviewer under a `workspace-write` parent) and rejects any attempt to escalate above the caller's mode.

### 7. Phased rollout

- **Phase 1:** `tools.agents.query`, `tools.agents.spawn_rlm`, `tools.agents.set_result` (`context`/`data` with `BlobStore` offloading `> 64 KiB`, `workspace="inherit"|"worktree"` + shared `CARGO_TARGET_DIR`, `fork=True|False`, `board=True|False` persisted on `SubagentLineage`, `resume`), `agent.subagents_enabled` toggle, cascading `Stop`, and Mission Control tree + approval triage.
- **Phase 2:** `tools.swarm.*` async peer-to-peer board (`swarm/post`, `@mention` sleep/wake, steering, deadlock/ping-pong guards, optional CAS task board with leases) and live Swarm Board panel in Mission Control.
- **Phase 3:** GUI-editable named-agent presets (`Explorer`, `Implementer`, `Reviewer`) built on `Settings → Models`.

## Consequences

- **Easier:** Parallel coding across isolated worktrees without broken shared builds; true RLM symbolic Python-to-Python recursion without regex parsing; immediate dogfooding of multi-agent workflows inside Harutal without waiting for skills, MCP, or external memory; clean single-agent benchmarking via `agent.subagents_enabled = false`.
- **Harder:** `harutal-store` supports generic JSON data blobs alongside images in `BlobStore`, and `harutal-agent` manages child `SessionActor` trees, git worktree lifecycle, and cascading cancellation.
- **Follow-up:** Phase 2 adds live Swarm Board messaging (`tools.swarm.*`) on top of the Phase 1 `SubagentLineage.board` flag and child session tree.

## Alternatives considered

| Alternative | Why not chosen |
|---|---|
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
