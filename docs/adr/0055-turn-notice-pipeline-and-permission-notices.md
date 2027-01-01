# ADR-0055: Universal Turn Notice Pipeline and Permission Mode Notices

- **Status:** Accepted
- **Date:** 2026-12-31
- **Deciders:** Harutal maintainers
- **Amends:** [ADR 0025](0025-block-scoped-reasoning-and-reminders.md) and [ADR 0027](0027-compaction-stateful-shell-credentials-corrections.md) (delivery mechanism only — cadence, tiers, and enforcement unchanged), [ADR 0049](0049-rlm-subagents-and-swarm.md) (durable `session/route` now also recorded on root sessions)
- **Related:** [ADR 0034](0034-reminder-cadence-and-compact-rows.md), [ADR 0042](0042-session-memory-dict.md), [design/agent-runtime.md](../design/agent-runtime.md), [design/security.md](../design/security.md), [design/llm.md](../design/llm.md)

## Context

Models previously learned their active `PermissionMode` only **reactively** — after a tool call failed with `PERMISSION_DENIED` or after an approval pause — or by guessing from tool schemas. `permission_mode` is deliberately absent from `PromptManager` and the system prompt so it is not part of `prompt_sha256`, yet nothing told the model at request time whether it was currently in `read-only`, `workspace-write`, or `danger-full-access`. This hurt both directions: models in `read-only` (including RLM children spawned with `permissions="read-only"`) wasted turns attempting writes or `shell.exec` before discovering the denial, and models whose mode was changed mid-session via `UpdateSettings` kept assuming the old mode until their next denial or surprise approval prompt.

At the same time, pre-request tail notices had accumulated ad hoc wiring in `crates/harutal-agent/src/turn_loop.rs`: one block called `evaluate_request_reminder` / threaded `pending_tail`, another evaluated `memory_reminders` and pushed its own `HistoryItem::RuntimeNotice`, and any new source had to be spliced into that imperative sequence by hand. When compaction and memory reminders fired on the same step, the model received two separate trailing `RuntimeNotice` items (and when `PermissionMode` is added naively, three), each producing its own `<harutal-runtime>` block instead of one coherent step-level notice.

Finally, durable route auditing via `SessionEvent::SessionRoute` (`session/route`) was written by `agents.rs` for RLM child sessions only. Root sessions never recorded `session/route` in their own log unless spawned as a child, leaving `UiProjection.route` and transcript/export route inspection dependent on child-only conventions.

## Decision

Harutal unifies **pre-request notice delivery and coalescing** in a closed, strongly typed Rust module `crates/harutal-agent/src/notices.rs` (`TurnNoticePipeline`) and adds typed `PermissionMode` tail notices, while preserving every existing session-log event type unchanged.

### Do / Don't boundaries

- **Do:** centralize pre-request notice evaluation, deterministic source ordering, durable audit event collection, and single-item tail coalescing in `notices.rs`. `turn_loop.rs` calls `TurnNoticePipeline::collect(...)` once per model request before `request/header`, appends `batch.events` through the normal redacting event sink, and pushes `batch.into_history_item()` (at most **one** `HistoryItem::RuntimeNotice`) onto the outgoing `GenerateRequest.history`.
- **Don't:** do **not** collapse typed session-log events into an untyped `Reminder { text: String }` event, and do **not** introduce a dynamic string-plugin registry of user/runtime notice scripts. The set of notice sources is a closed Rust enum evaluated in fixed code order with typed state.

### Strongly typed notices and coalescing

- `TurnNoticeKind` is a closed enum declaring the deterministic order:
  1. `PermissionMode`
  2. `Compaction`
  3. `SessionMemory`
  (`TurnNoticeKind` derives `Ord` with this declaration order; `collect` evaluates and pushes in exactly this order.)
- `TurnNotice { kind: TurnNoticeKind, text: String }` is one due ephemeral notice.
- `TurnNoticeBatch { notices: Vec<TurnNotice>, events: Vec<SessionEvent> }` carries both the ordered ephemeral notices and any durable typed audit events produced during evaluation (`SessionRoute`, `CompactionReminder`, `MemoryReminder`).
- `TurnNoticeBatch::into_history_item(self) -> Option<HistoryItem>` returns `None` when `notices` is empty; otherwise it joins `notice.text` in order separated by `"\n\n"` into **one** `HistoryItem::RuntimeNotice { text }`.
- `wire_mapper::prepare_history` (ADR 0028) already wraps each `HistoryItem::RuntimeNotice` once in `<harutal-runtime>...</harutal-runtime>` and suffixes it onto the trailing `ToolResult` right after its content and `[block N]` footer (or emits tagged user text when there is no trailing tool result). Because all due notices for a step are joined into **one** `HistoryItem::RuntimeNotice`, they arrive inside **one** `<harutal-runtime>` block in `ToolResult.suffix_notices`, never between an assistant `tool_calls` item and its tool results, and never as a custom wire role.

### Two lifetimes preserved explicitly

| Lifetime | Sources / types | Delivery and projection |
|---|---|---|
| **Ephemeral tail nudges** | Active `PermissionMode`, due compaction reminder / enforcement tail notice, due `memory.session` size reminder | Constructed per request as `TurnNotice` and delivered **only at the current request tail** via `HistoryItem::RuntimeNotice`. They are **never** appended to the log as `SessionEvent::RuntimeNotice`, **never** projected by `ProjectionEngine::derive_model_history` at historical event positions, and **never** emitted by `derive_ui_state` as `UiTimelineItem::RuntimeNotice` cards. Stateless mode re-evaluates them fresh each request; stateful Responses mode delivers only on the chain/transition rules below so stored chain input is not duplicated. |
| **Durable state/audit events** | `SessionEvent::SessionRoute`, `SessionEvent::RuntimeReset`, `SessionEvent::RuntimeNotice`, `SessionEvent::CompactionReminder`, `SessionEvent::MemoryReminder` (plus `CompactionViolation`, `ResponseChainReset`, etc.) | Remain **strongly typed** variants in the append-only session log with their existing schemas, redaction, compaction/shadowing, and audit semantics. `CompactionReminder` and `MemoryReminder` are log-only audit payloads and are still never projected at their historical positions (ADR 0025/0042). `RuntimeReset` and durable `RuntimeNotice` (e.g. inbound swarm/subagent messages) keep their existing projection rules unchanged. |

Permission mode notices intentionally write **no** per-request event to the log: their audit trail is the typed `SessionEvent::SessionRoute` change record plus the normal `request/header` stream, avoiding a new event type or log spam on every stateless step.

### `PermissionMode` notice wording

`PermissionNoticeState { announced: Option<PermissionMode> }` (with `Default` and `reset()`) lives alongside `reminders` and `memory_reminders` on `SessionActor` and `TurnContext` (`Arc<Mutex<PermissionNoticeState>>`). `format_permission_mode_notice(previous, current)` produces concise, exact text from `PermissionMode::as_str()` and a shared per-mode rules suffix:

- Steady / initial (`previous` is `None` or `previous == Some(current)`):
  - `ReadOnly`: `"Active permission mode: read-only — workspace writes and shell.exec are denied; fs.read/list/glob/grep and git.{status,diff,log,show} (in git repos) are allowed."`
  - `WorkspaceWrite`: `"Active permission mode: workspace-write — workspace fs.write/edit run directly; shell.exec and outside-workspace access wait for user approval; git.{status,diff,log,show} (in git repos) run without approval."`
  - `DangerFullAccess`: `"Active permission mode: danger-full-access — file tools, shell.exec, and git.{status,diff,log,show} (in git repos) run without approval prompts."`
- Transition (`previous == Some(prev)` and `prev != current`):
  - `"Permission mode changed: {prev} -> {current} — {rules}"` using `prev.as_str()`, `current.as_str()`, and the same rules suffix for `current`.

### Stateless vs stateful Responses delivery rules

- **Stateless (`stateful == false`, including Chat Completions and resolved stateless Responses):** emit a permission-mode notice on **every** request at the tail — transition wording when `announced == Some(prev)` with `prev != current`, steady wording otherwise — and update `announced = Some(current)`. Because each request sends the full projected history and the notice is ephemeral and tail-only, the model always sees one authoritative active mode right after tool outputs with zero conflicting historical mode notices and zero prefix-cache invalidation from the notice (it sits after all cached history/tool output).
- **Stateful Responses (`stateful == true`, `store: true` + `previous_response_id`):** prior input persists in the provider chain, so repeat-on-every-step would accumulate stale mode statements in stored history. Emit **once** when `starts_new_chain || announced.is_none()` (steady wording, or transition wording if `announced` held a different mode), and emit **once** on any mid-chain transition (`announced == Some(prev)` with `prev != current`). Emit **nothing** (no `TurnNotice`, 0 extra tokens) on unchanged subsequent steps in the same chain. Update `announced = Some(current)` whenever delivered.
- **Chain resets:** `permission_notices` is reset (`lock(&ctx.permission_notices).reset()`) alongside `lock(&ctx.reminders).reset()` wherever overflow recovery or complete compaction resets compaction reminder state (including manual Full compaction completion in `actor.rs`). A new chain therefore receives the active mode once on its first request. State migrations from stateful to stateless (autodetect fallback) naturally announce steady state on every subsequent stateless request; the ephemeral notice never enters durable model projection.

### Cache and stateful-chain invariants

- **`permission_mode` stays out of `PromptManager` and the system prompt.** Toggling `PermissionMode` mid-session via `UpdateSettings` (or applying a narrowed child `config.permissions.mode`) **never** changes `system_prompt`, **never** changes `prompt_sha256` or `OriginIdentity`, **never** invalidates provider KV/prefix caches or opaque `ProviderItem` replay, and **never** resets or abandons a stateful Responses chain. A mode transition changes only the next request's tail `HistoryItem::RuntimeNotice` input and (for auditing) appends `SessionRoute`; the next stateful request still carries `previous_response_id` pointing at the current chain tip and continues the same `ChainId` after `response.completed`.
- Tool policy enforcement is unchanged: `ToolPipeline` / `PolicyEngine` still enforce the live `PermissionMode` in the host. The notice is advisory context for the model, never a security boundary.

### Compaction and memory reminder preservation

`TurnNoticePipeline::collect` preserves exact ADR 0025/0027/0034/0042 cadence, enforcement, and reset semantics:

1. `PermissionMode` via `PermissionNoticeState` as specified above.
2. `Compaction`: when `first_request_of_turn || starts_new_chain`, runs existing `evaluate_request_reminder` against `ctx.reminders`, keeps its typed `SessionEvent::CompactionReminder` events in `batch.events`, and uses `decision.tail` (overriding any prior `pending_tail`, exactly as before). Otherwise consumes `turn_loop`'s after-step `pending_tail` from `evaluate_after_step` (enforcement violation notice or interval-due reminder tail). After-step reminder/violation audit events remain appended by `evaluate_after_step_decision` after `block/completed`, never duplicated. When `skills.agent_authoring = suggest`, reminder tails (request-start and pending-tail) include the cited `tools.skills.suggest` hint; suggestions never defer compaction.
3. `SessionMemory`: runs existing `MemoryReminderState::evaluate(...)` against `ctx.memory_reminders` with unchanged `settings_changed` usage-floor semantics and `compaction.reminder_interval_tokens` cadence; when due, keeps `SessionEvent::MemoryReminder(reminder)` in `batch.events` and adds its `message` as the `SessionMemory` notice.

All sources that fire for one step coalesce into one `HistoryItem::RuntimeNotice` in `PermissionMode` → `Compaction` → `SessionMemory` order. Complete compaction chain resets continue to clear `pending_tail` and reset `ReminderState` as before; `MemoryReminderState` is still not reset by compaction (ADR 0042).

### Durable route auditing on root sessions

In `TurnNoticePipeline::collect` (appended via `batch.events` before `SessionEvent::RequestHeader`), compare `(origin.provider, origin.model, reasoning, settings.permission_mode())` with `latest_session_route(&events)` (which expands checkpoints). When `None` or different in any of `provider`, `model`, `reasoning`, or `permission_mode`, emit one typed `SessionEvent::SessionRoute { provider, model, reasoning, permission_mode }`. When unchanged, emit nothing.

Root sessions therefore record their initial route on their first model request and every subsequent route/mode change once, matching `agents.rs` child spawn/resume auditing without duplicating child `SessionRoute` rows already written to the child log. `derive_model_history` and `derive_ui_state` continue to skip `session/route` in history and timeline cards; `UiProjection.route` simply becomes populated for root sessions too.

## Consequences

- The model always knows its active `PermissionMode` and its exact practical consequences (`read-only`, `workspace-write`, `danger-full-access`) without probing with a denied tool call or waiting for an approval dialog; mid-session `UpdateSettings` mode toggles and narrowed RLM child modes are announced immediately and unambiguously.
- Stateless Requests carry one fresh authoritative mode line per step; stateful Responses chains pay the mode notice cost only on chain start or mode transition and keep their `previous_response_id` chain and `prompt_sha256` intact across mode toggles.
- Coalescing permission mode + compaction + memory notices into one `HistoryItem::RuntimeNotice` yields one `<harutal-runtime>` suffix after `[block N]` instead of stacked tags, keeping wire history tidy and deterministic.
- Root sessions gain typed `session/route` audit records and a populated `UiProjection.route`; logs gain one small typed event per route/mode change (zero per-step route spam). Existing sessions without `session/route` simply record one on their next request.
- Adding a future notice source requires extending the closed `TurnNoticeKind` enum and `collect` in one module, with compiler-checked ordering and explicit lifetime choice — no string-plugin surface and no new untyped log event.

## Alternatives considered

| Alternative | Why not chosen |
|---|---|
| Put `permission_mode` in `PromptManager` / system prompt | Changes `prompt_sha256` and `OriginIdentity` on every mode toggle, busting provider KV caches, dropping `ProviderItem` replay compatibility, and resetting stateful Responses chains mid-session. |
| Tell the model about modes only via `PERMISSION_DENIED` and approval pauses (status quo) | Purely reactive: wastes failed tool steps, leaves `read-only` subagents guessing which inspection tools are allowed, and never proactively announces a quiet mode downgrade before the model tries to write. |
| Collapse audit and notice events into one untyped `Reminder { text: String }` session event | Destroys strong wire typing (`ReminderTier`, `MemoryReminder` metrics, `SessionRoute` fields), breaks event-schema consumers (`UiProjection.route`, context meter reminder rows, export/transcript types), and mixes durable audit with ephemeral nudges. |
| Dynamic string-plugin registry for notices | Non-deterministic ordering risk, stringly-typed state/cadence contracts, hidden coupling, and no compiler exhaustiveness when lifetimes or resets change. |
| Log `SessionEvent::RuntimeNotice` for every permission-mode notice and project it historically | Accumulates stale historical mode notices in stateless replay (`"Active mode: read-only"` followed later by `"Active mode: danger-full-access"`), pollutes GUI timeline cards with one row per step, and breaks `derive_model_history`/`derive_ui_state` replay parity. |
| Repeat `PermissionMode` notice on every stateful Responses step | Stored chain input persists server-side, so unchanged mode lines accumulate tokens on every turn for zero information gain. |
| Write `SessionRoute` unconditionally on every request | Log spam with no state change; comparing against `latest_session_route` keeps the log append-only and minimal. |

## References

- [ADR 0025](0025-block-scoped-reasoning-and-reminders.md), [ADR 0026](0026-stateful-responses.md), [ADR 0027](0027-compaction-stateful-shell-credentials-corrections.md), [ADR 0028](0028-compaction-spans-summary-recompaction-and-recovery.md)
- [ADR 0034](0034-reminder-cadence-and-compact-rows.md), [ADR 0042](0042-session-memory-dict.md), [ADR 0049](0049-rlm-subagents-and-swarm.md), [ADR 0054](0054-readonly-git-tools-and-fs-read-grep-ergonomics.md)
- [Agent runtime design spec](../design/agent-runtime.md), [LLM wire design spec](../design/llm.md), [Security design spec](../design/security.md)
