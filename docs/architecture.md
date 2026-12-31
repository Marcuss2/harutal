# Architecture

This document describes the **v1** architecture of Harutal. Scope is fixed by [ADR 0017](adr/0017-v1-bootstrap-scope.md) and amended by [ADR 0018](adr/0018-v1-image-input.md), [ADR 0019](adr/0019-own-openai-wire-crate.md), [ADR 0020](adr/0020-code-mode-runtime-refinements.md), [ADR 0021](adr/0021-credential-fallback.md), [ADR 0024](adr/0024-block-aware-selfcompact.md), [ADR 0025](adr/0025-block-scoped-reasoning-and-reminders.md), [ADR 0026](adr/0026-stateful-responses.md), [ADR 0027](adr/0027-compaction-stateful-shell-credentials-corrections.md), and [ADR 0028](adr/0028-compaction-spans-summary-recompaction-and-recovery.md); post-v1 designs are linked at the end and are not part of the v1 build.

## System context

```text
┌────────────────────────────── Harutal desktop process (Linux) ──────────────────────────────┐
│                                                                                             │
│  GUI (egui/eframe) ──commands──▶  Session actor / agent loop  ──▶  harutal-llm ──▶ provider  │
│        ▲                                 │                         (Chat Completions or      │
│        └──────────events─────────────────┤                          Responses)               │
│                                          ├──▶ tool pipeline & policy/approval               │
│                                          │          │                                       │
│                                          │          ▼                                       │
│                                          │     Monty runtime worker (child process)         │
│                                          │          │ generated SDK / binding calls          │
│                                          │          ▼                                       │
│                                          │     host tools: fs.*, shell.exec, context.*      │
│                                          │                                                  │
│                                          └──▶ session store (append-only JSONL)              │
└─────────────────────────────────────────────────────────────────────────────────────────────┘
        │                                    │
        ▼                                    ▼
  XDG roots (config/data/state/cache)    workspace AGENTS.md + files
```

Harutal defaults to a single desktop process with `InProcessHost` (no daemon, no sockets). An opt-in local single-user daemon (`harutald`, default off) over a Unix domain socket using bounded NDJSON JSON-RPC 2.0 is specified in [ADR 0051](adr/0051-local-harutald-daemon.md) and [design/host.md](design/host.md), and an official thin local CLI client (`harutal-cli`) over `HostClient` is specified in [ADR 0052](adr/0052-thin-cli-client.md); no internet-facing server or ACP endpoint exists. The only required child process in v1 is the Monty runtime worker. `shell.exec` runs a short-lived process tree under user-visible approval.

## Design rules

1. **The event log is the authority.** The GUI, model history, and token accounting are derived from append-only session events.
2. **The host owns trust.** Credentials, permissions, approvals, and session writes stay in the host. Monty and model output are untrusted.
3. **One tool surface.** The model sees one top-level function tool, `run_code`; host tools are functions in the generated Python SDK.
4. **Settings are data.** Every v1 user-facing setting is described by the config schema and rendered from it.
5. **Bound everything.** Requests, programs, tools, retries, outputs, and compaction have limits and cancellation paths.
6. **Stop always works.** Stop interrupts any active wait or operation in the session; cancelled work never auto-retries.

## Crates and ownership (v1)

| Crate | Owns | Does not own |
|---|---|---|
| `harutal-core` | IDs, messages/content blocks (including image references), events, tool descriptors, capability records, permission types, errors | I/O, policy, UI |
| `harutal-config` | XDG roots, typed `config.toml`, defaults/provenance, validation, `toml_edit` writes, credential resolution (OS keychain + 0600 fallback file), `AGENTS.md` chain loader | Session state |
| `harutal-store` | JSONL framing, session logs, per-session image blobs, replay/projections, locking, crash recovery | Agent logic, model calls |
| `harutal-llm` | Own OpenAI-compatible wire crate (`reqwest` + `serde_json`, SSE parser), Chat Completions/Responses adapters, streaming normalization, reasoning replay, retries, explicit model discovery | Session history, policy, cost, model catalog |
| `harutal-runtime` | Python/Monty worker lifecycle, generated SDK, binding protocol, limits, cancellation | Tool implementations, approvals |
| `harutal-agent` | Session actor, agent loop, built-in tool implementations, policy/approvals, image validation/capability gating, compaction | Wire protocols, UI rendering |
| `harutal-app` | egui GUI, view models, settings forms, image attach/paste/preview controls, approval UI, command dispatch | Domain logic, persistence |

Dependency direction is acyclic: `core` at the bottom; `config`, `store`, `llm`, and `runtime` depend on `core`; `agent` orchestrates them; `app` sits on top. `harutal-skills`, `harutal-mcp`, `harutal-memory`, and `harutal-web` remain post-v1 scaffolds and must not be pulled into the v1 build.

## Session event flow

A **turn** starts when a user message is accepted and ends when no work remains. A **step** is one model request plus the program/tool work it produces.

```text
user sends message (text + optional images; images validated and written as blobs)
  → append user/message, turn/start
  → projection + threshold tier (soft/hard reminder, enforcement, complete fallback)
  → build request: harness prompt + agent prompt + generated SDK + run_code tool
      + pinned AGENTS.md (<project-instructions>) + projected history
      + at most one active reminder at the request tail when due (stateful: transition-only)
  → append request/header, request/attempt (response_state; previous_response_id if chaining)
  → stream model response
  → append assistant/message and tool/call (run_code)
  → run Python in Monty worker
      → nested binding call: policy → approval? → host tool → tool/result
      → worker returns value/logs/error
  → append program/end and outer tool/result(s) (64 KiB truncation, then frozen block footer on final outer result at first projection)
  → append block/completed (always before after-step evaluation)
  → after-step threshold/tier/enforcement/complete evaluation (final-text step ends turn without forced compaction)
  → more work? next step : turn/end
```

Streaming deltas are live UI events; durable facts are appended at boundaries (completed message, tool call/result, compaction event, usage).

### Event categories

| Category | Examples |
|---|---|
| Session/turn | `session/title`, `turn/start`, `turn/end` |
| Messages | `user/message`, `assistant/message`, `system/message`, `instructions/snapshot` |
| Requests | `model/switch`, `request/header`, `request/attempt`, `request/retry`, `request/failed`, `usage`, `response/chain`, `response/chain-reset` |
| Programs/tools | `program/start`, `program/output`, `program/end`, `tool/call`, `tool/result`, `approval/requested`, `approval/decided`, `block/completed` |
| Runtime | `runtime/reset` (worker state loss notice source) |
| Compaction | `compaction/reminder`, `compaction/start`, `compaction/prune`, `compaction/summary`, `compaction/violation`, `compaction/end` |
| Diagnostics | `error`, `warning` |

Exact shapes are in [design/sessions.md](design/sessions.md).

## Agent loop

One session actor owns one live agent run for one default agent. It serializes commands (send, stop, approve/deny, settings changes), builds requests from the projection, and executes tool calls through the pipeline.

- **Request:** `harutal-llm` receives the default agent's system prompt + generated SDK, only the `run_code` function tool, the pinned `AGENTS.md` snapshot right after system+tools, and the projected history. Requests send `parallel_tool_calls: false`; multiple outer calls returned by a provider stay in one step/block (ADR 0028). Tool schemas for host tools live in the generated SDK, not as provider tools.
- **Program execution:** `run_code` runs in the session's persistent Monty worker. Host bindings are policy-checked; results return as JSON and logs.
- **Continuation:** after a program result, append it, append `block/completed`, evaluate after-step context state (which thereby sees the completed block), and start the next step, until the model answers without a call, a limit is reached, or the user stops.
- **Stop:** available whenever work is active; cancels retry waits, streams, the program worker/process tree, shell processes, approval waits, compaction, and discovery/fetch; a step that committed assistant/tool-call content settles every outer call (`CANCELLED`) and completes its block before `turn/end`; never auto-retries. Crash recovery appends host `INTERRUPTED` results, missing blocks, and an interrupted turn (ADR 0028).

See [design/agent-runtime.md](design/agent-runtime.md).

## Code mode

The runtime executes model-written Python through a host-mediated binding seam. Monty has no ambient host filesystem, process, or network access; the only host effects are through generated tool bindings.

- **Language/runtime:** Python via Pydantic Monty (`monty`/`monty-pool`) in a crash-isolated worker, persistent per session, no fallback runtime and no other language (ADR 0003).
- **SDK:** typed Python declarations generated deterministically from active tool descriptors; bindings take keyword-only arguments matching schema properties (ADR 0020); the SDK is the model's source of truth for names, arguments, and result shapes.
- **Bindings:** every call carries a call id, canonical tool name, and JSON arguments; the host validates, applies policy/approval, executes, logs, and returns bounded JSON or a typed error. Nested calls are host-serialized in v1; Python may fan out with `asyncio.gather`/tasks and the host queues them in initiation order (ADR 0020).
- **Tools (v1):** `fs.read`, `fs.list`, `fs.glob`, `fs.grep`, `fs.write`, `fs.edit`, `shell.exec`, `context.stats`, `context.compact`, `context.recall`. `fs.glob`/`fs.grep` skip `.git/` and respect `.gitignore` by default (`include_ignored` opts out); `fs.read` rejects binary/non-UTF-8 files with a typed error (ADR 0028).
- **Limits:** wall-clock deadline, output bytes, memory, tool-call count, per-call timeout; cancellation kills the worker process tree and settles calls as cancelled.
- **Runtime resets:** worker Python state is never restored from logs; when a worker with prior state is lost or an app restart finds prior program state, `runtime/reset` is logged and a short runtime notice is injected into the next request (ADR 0020). A reset inside a compacted span is folded with that span; wire mapping attaches notices to tool results or tagged user text (ADR 0028).

See [design/tools.md](design/tools.md).

## LLM layer

`harutal-llm` is Harutal's own separate OpenAI-compatible wire crate ([ADR 0019](adr/0019-own-openai-wire-crate.md)), implemented with `reqwest` + `serde_json` and a hand-rolled SSE parser behind Harutal's canonical request/event types. It exposes two explicit protocols: **Chat Completions** and **Responses** (default `responses`). There is no automatic protocol fallback in v1. Each provider also selects `response_state`: `autodetect` (default since ADR 0031; starts stateful, sends one minimal synthetic preflight probe before the first stateful request when no positive cache entry exists, and falls back to stateless when the provider rejects or ignores stateful continuation, caching the resolved mode per provider), explicit `stateless` (`store: false`, full projected history, never a probe or `previous_response_id`), or explicit `stateful` Responses (`store: true` + `previous_response_id`, sending only new input items; `harutal-llm` keeps the local append-only log as source of truth, advances the chain tip only on completed accepted responses, resets chains on compaction/history/config changes, and performs one logged full-history recovery retry on chain expiry; ADR 0026/0027/0031/0037/0038). Chat Completions is always stateless and never probes. Requests keep a stable prefix, use only function tools (`run_code`), and send no provider-hosted tools. Streaming normalizes text/reasoning/tool-call events, detects missing terminal events, and supports Stop. Opaque provider reasoning items are stored block-anchored and replayed only under the same origin/config identity while their block is untouched; earlier-block compaction does not drop untouched later items (ADR 0025). Active reminders are never replayed historically; in stateless mode they are appended at the request tail when due, and in stateful mode only on tier transitions or first request of a new chain (ADR 0027). Summaries are rendered as tagged user text and runtime/reminder notices as tagged suffixes on a trailing tool result or user text, never as new wire roles; requests send `parallel_tool_calls: false` (ADR 0028). Transient failures before output retry up to a configurable limit; context overflow triggers one compaction retry. See [design/llm.md](design/llm.md) and ADRs [0004](adr/0004-openai-wire-protocol.md)/[0019](adr/0019-own-openai-wire-crate.md)/[0025](adr/0025-block-scoped-reasoning-and-reminders.md)/[0026](adr/0026-stateful-responses.md)/[0027](adr/0027-compaction-stateful-shell-credentials-corrections.md)/[0028](adr/0028-compaction-spans-summary-recompaction-and-recovery.md).

## Model capabilities

A model record combines explicit `GET /models` metadata (when the endpoint reports capability fields), manual user entries, and documented fallbacks. There is no bundled preset catalog and no catalog dependency. V1 fields are `context_window`, `max_output_tokens`, `tool_calling`, `image_input`, and reasoning (`supported`, ordered `levels`, `default`). User overrides win; every resolved field carries provenance. Unknown models use a 1,000,000 context baseline (the Dec 2026 target model class), 128,000 max output, reasoning off, tool calling on (code mode requires it), and image input off; windows below 1,000,000 trigger a visible warning and recomputed compaction thresholds (ADR 0024). With `image_input` enabled, user-message images are sent as inline base64 image content in stateless requests (or as new input under a stateful Responses chain); no image tools or remote URLs exist in v1. See [design/llm.md](design/llm.md), [ADR 0018](adr/0018-v1-image-input.md), and [ADR 0024](adr/0024-block-aware-selfcompact.md).

## Instructions

`AGENTS.md` is loaded from the user config root and from the workspace root down to the working directory; an optional `AGENTS.local.md` beside a project file is included. Content is size-capped, recorded as `instructions/snapshot`, and placed immediately after the system prompt and tools as `<project-instructions>` project guidance; once `b0` exists it stays pinned across normal steps and refreshes to the newer on-disk version whenever a committed compaction replaces the first compactable unit (`b0` or leading `[summary b0–bN]`). Harutal never creates a `.harutal/` directory or project config file. Skills, plugins, and trust-ledger loading do not exist in v1. See [design/skills-and-config.md](design/skills-and-config.md).

## GUI

The native egui/eframe GUI renders projections of session state and sends typed commands. V1 is a single-window interface for text and user-attached images: workspace/session sidebar, conversation timeline with program/tool/approval/compaction cards and image previews, composer with image attach/paste/drop and Stop, context meter, errors, and schema-generated Settings. It does not own policy, credentials, or session history. See [design/gui.md](design/gui.md).

## Security (v1 boundary)

- `read-only`, `workspace-write` (default), and `danger-full-access` modes; denies win.
- File tools refuse paths outside the workspace unless the mode/approval allows them; canonicalization blocks symlink escapes; `.git` internals are write-protected by default.
- `shell.exec` requires explicit approval by default, runs `/bin/bash --noprofile --norc -c <command>` in a minimal environment with output/time limits, and is killed on Stop/timeout. A session grant matches only the exact command and cwd and never bypasses hard denials. V1 has no OS process sandbox and shell commands run with user privileges once approved; OS sandboxing is post-v1 (ADR 0008).
- Credentials are references resolved only in the host: `credential:<name>` uses the OS keychain, or a host-owned 0600 fallback file created 0600 at open when the keychain is unavailable/unsupported or has no entry, or explicit `env:<VAR>` references; the latest explicit save wins, a keychain save removes a stale fallback entry, and missing in both stores is a typed error. Resolved secrets are redacted from logs, errors, and tool results (ADR 0021/0027).
- Monty has no direct host filesystem/network/process access; only generated bindings reach host tools. Model output and tool output are untrusted data and cannot change policy.
- User images are validated host-side (PNG/JPEG/WebP magic bytes, dimensions, size/count limits), stored as session blobs referenced by events, never executed or fetched from URLs, and sent to the configured provider only when the user sends. Redaction does not inspect pixels.
- Responses state defaults to `autodetect` (starts stateful with a synthetic one-token preflight probe and falls back to stateless on rejection/ignore, cached per provider): provider-side stored response state is retained under provider policy while stateful (documented caveat/indicator), local history remains authoritative, chain ids stay origin-bound, and the chain tip advances only on completed accepted responses. Explicit `stateless` sends `store: false` and never probes or sends `previous_response_id`; provider storage, prompt caching, and the provider's wider retention policy are distinct; stateless remains available for ZDR/privacy-sensitive work (ADR 0026/0027/0031/0037/0038).
- See [design/security.md](design/security.md).

## Persistence layout (v1)

```text
$XDG_CONFIG_HOME/harutal/   # default ~/.config/harutal
├── config.toml             # all v1 settings; version = 1; no secrets
└── AGENTS.md               # optional user-global instructions

$XDG_DATA_HOME/harutal/     # default ~/.local/share/harutal
├── credentials.toml        # fallback credential file (mode 0600)
└── sessions/<session-id>/
    ├── events.jsonl        # active segment: header + append-only events
    ├── segments/           # immutable zstd-compressed sealed segments after compaction splits
    ├── session.lock        # single-writer lock
    └── blobs/<sha256>      # immutable user-image bytes

$XDG_STATE_HOME/harutal/    # default ~/.local/state/harutal
└── logs/                   # redacted local diagnostics

$XDG_CACHE_HOME/harutal/    # default ~/.cache/harutal
└── models.json             # rebuildable discovery cache
```

Config values and session IDs are source-of-truth data; caches are rebuildable. XDG environment variables choose roots; there is no `--home`/`HARUTAL_HOME` override in v1.

## Post-v1 architecture

These components/specs remain in the repository as target architecture and are not v1 builds: MVU GUI + `HostClient` seam via `harutal-host-proto` and `harutal-host` ([design/host.md](design/host.md), [ADR 0050](adr/0050-mvu-gui-and-host-seam.md)); opt-in local `harutald` daemon over bounded NDJSON JSON-RPC 2.0 Unix socket, default off ([design/host.md](design/host.md), [ADR 0051](adr/0051-local-harutald-daemon.md)); MCP servers and code-mode projection ([design/mcp.md](design/mcp.md), ADR 0006); named agent TOML files, shared task board, and advanced compaction cascade ([design/agent-runtime.md](design/agent-runtime.md) history, ADR 0007); RLM subagents and Swarm Board peers are implemented under [ADR 0049](adr/0049-rlm-subagents-and-swarm.md) ([design/tools.md](design/tools.md)); OS sandbox and full security hardening ([design/security.md](design/security.md), ADR 0008); memory tools ([design/memory.md](design/memory.md), ADRs 0011/0012/0022); skills/authoring ([design/skills-and-config.md](design/skills-and-config.md), ADR 0013); Agent Plugins/hooks ([design/plugins.md](design/plugins.md), ADR 0014); audio/video media (ADR 0015); web search/fetch (ADR 0016).

## Related documents

- [ADR 0017](adr/0017-v1-bootstrap-scope.md) — v1 scope
- [Roadmap](roadmap.md) — v1 milestones
- [Design specs](design/README.md)
- [PlantUML architecture & core diagrams](design/diagrams/README.md) — module, class, sequence, and state-machine diagrams
- [Glossary](glossary.md) — canonical terminology
- [Agent handbook](agent-handbook.md)
