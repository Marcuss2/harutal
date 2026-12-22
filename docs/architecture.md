# Architecture

This document describes the shape of Harutal before implementation. Decisions are recorded in [docs/adr](adr/README.md); choices that still need the user are tracked in [docs/open-questions.md](open-questions.md).

## System context

```text
┌──────────────────────────── Harutal desktop process ────────────────────────────┐
│                                                                                 │
│  GUI thread(s)  ──commands──▶  Session actors / Agent runtime  ──▶  LLM client   │
│       ▲                               │                            │             │
│       └─────────events────────────────┤                            ▼             │
│                                       ├──▶  Tool pipeline ──▶  policy/approval   │
│                                       │          │                               │
│                                       │          ▼                               │
│                                       │     Code runtime worker (child process)  │
│                                       │          │  bindings over control channel │
│                                       │          └───────────────────────────────┤
│                                       ├──▶  MCP manager ──▶ MCP server processes │
│                                       │                     or Streamable HTTP  │
│                                       └──▶  Session store (JSONL + search index) │
└─────────────────────────────────────────────────────────────────────────────────┘
        │                                       │
        ▼                                       ▼
  XDG roots (config, data, state, cache)    OpenAI-compatible provider
  project/ (AGENTS.md, .agents/skills,      MCP servers (stdio / HTTP), plugin hooks
            .agents/plugins)                 optional system FFmpeg/media helpers
```

Harutal is a single desktop process. It does not run a web server or expose a network API for its own UI. The GUI and the core communicate in-process through typed commands and events. Child processes are the code runtime worker, stdio MCP servers, approved plugin hook handlers, and bounded media helpers (optional system FFmpeg); all run under Harutal policy/sandbox.

## Design rules

1. **The event log is the authority.** The GUI, model history, search index, and agent tree are projections.
2. **The host process owns trust.** Credentials, policy decisions, and session writes live in the host. The code runtime and MCP servers are untrusted peers.
3. **One tool surface.** Host tools and MCP tools are functions in the generated SDK. The model sees one top-level tool, `run_code`.
4. **Settings are data.** Every user-facing setting is described by the config schema and rendered from it. Code does not keep a second list of settings.
5. **Bound everything.** Every request, program, tool call, agent, and message has a limit and a cancellation path.
6. **Stop always works.** One Stop command interrupts every wait and in-flight operation in the focused session: retry cooldowns, protocol fallback, streams, programs, tool and MCP calls, approvals, compaction, skill authoring, plugin hook handlers, media capture/decode/playback, and network fetches. Cancellation never auto-retries.

## Crates and ownership

| Crate | Owns | Does not own |
|---|---|---|
| `harutal-core` | IDs, messages, content blocks, session events, tool schemas, capability records, permission types, errors | I/O, policy, UI |
| `harutal-config` | Typed config, defaults, precedence, validation, migrations, credential references, format-preserving writes | Secret storage, skill parsing |
| `harutal-store` | Session JSONL framing, projections, crash recovery, attachments, rebuildable search index | Agent logic, model calls |
| `harutal-skills` | Agent Skills discovery/validation, Agent Plugins package manifest/skill discovery, `AGENTS.md` chain, file watching, skill rendering, bundled `writing-for-agents` asset, suggestion staging | Tool execution |
| `harutal-web` | Host-side `web.fetch`, canonical search types, `SearchProvider` trait, Exa adapter (first provider), SSRF/network/caps | Policy/approval, UI, session history |
| `harutal-llm` | Provider trait, `rig-core` boundary, Chat Completions and Responses clients, streaming normalization, model discovery, retries | Session history, policy |
| `harutal-runtime` | Code runtime trait, SDK generation, worker lifecycle, IPC protocol, limits, sandbox launch | Tool implementations, approvals |
| `harutal-mcp` | MCP client lifecycle, transports, tool/resource discovery, reconnection, descriptors, plugin `mcp.json` mapping | Policy, credential storage |
| `harutal-memory` | Built-in memory service: Turso/FTS store, scope resolution, write validation, redaction, search, export, deletion, compaction hooks | Agent loop, MCP transport |
| `harutal-agent` | Session actor, agent loop, tool pipeline, policy, named agents, RLM, teammates, compaction, Agent Plugins orchestration and hook policy | Wire protocols, UI rendering |
| `harutal-app` | Native GUI, view models, settings forms, approval UI, command dispatch | Domain logic, persistence |

Dependency direction is acyclic: `core` at the bottom, `app` at the top, and `agent` orchestrating the middle crates. See [agent-handbook.md](agent-handbook.md#dependency-direction).

## Session event flow

A **turn** opens when the session accepts input and closes when no more work is owed. A **step** is one model request plus the program it produces.

```text
user sends message
  → append user/message, turn/start
  → compaction check (reminder, model-driven compact, or fallback)
  → build request: agent prompt + AGENTS.md + skills catalog + SDK + projected history + pinned memory (untrusted user block)
  → append request/header (model, agent, capabilities)
  → stream model response (assistant/message with a run_code call)
  → append tool/call (run_code)
  → launch code runtime worker with generated bindings
      → nested binding call: policy → approval? → tool → tool/result
      → worker returns value/logs/error
  → append tool/result, program/end
  → if the model has more work: next step
  → else: turn/end
```

Streaming text, reasoning deltas, and program output are live UI events. Durable facts are appended once at their boundary (completed message, completed call, completed result). The UI can show in-flight progress without writing a partial event for every token.

### Event categories

| Category | Examples |
|---|---|
| Session | `session/created`, `session/title`, `session/model-selected`, `session/agent-selected` |
| Turn | `turn/start`, `turn/end` |
| Message | `user/message`, `assistant/message`, `system/message`, `runtime/reminder`, `compaction/summary` |
| Request | `request/header`, `request/context` |
| Tool | `tool/call`, `tool/result`, `approval/requested`, `approval/decided` |
| Program | `program/start`, `program/output`, `program/end` |
| Compaction | `compaction/reminder`, `compaction/start`, `compaction/prune`, `compaction/summary`, `compaction/violation`, `compaction/end` |
| Memory | `session/memory-mode`, `memory/write`, `memory/update`, `memory/forget` |
| Team | `team/member`, `team/message`, `team/task` |
| Plugins/hooks | `plugin/approval-decided`, `hook/event` |
| Diagnostic | `error`, `warning`, `usage` |

Exact shapes and replay rules are in [design/sessions.md](design/sessions.md).

## Agent loop

The session actor owns one live agent run. It serializes commands (send, cancel, change model, approve), builds requests from the projection, and executes tool calls through the pipeline.

- **Model request.** The LLM client receives a stateless history (Harutal owns conversation state), the agent's system prompt, a compact skill catalog, and the generated SDK for the active tool set. The only function tool advertised to the provider is `run_code`.
- **Program execution.** A model `run_code` call runs the program in the agent's persistent Monty worker with host bindings, and returns a lossless JSON value, captured logs, or a structured error. Nested calls are logged with the parent program id.
- **Continuation.** After a program result, the loop appends the result and starts the next step. It stops when the model answers without a call, a limit is reached, or the user cancels.
- **Stop.** Stop is always available while work is active. It preempts retry/cooldown sleeps, aborts the in-flight HTTP stream, kills the worker process tree, cancels pending tool, MCP, and approval waits, aborts owned child work, and records a cancelled turn. Completed effects remain in the log; cancelled work is never auto-retried.
- **Parallelism.** Nested tool calls may run concurrently when their tools declare parallel safety, up to a configurable cap. Top-level programs run serially per session.

See [design/agent-runtime.md](design/agent-runtime.md).

## Code mode

The runtime executes model-written Python through a host-mediated binding seam: a program, named async bindings, a deadline, output/memory limits, and a sandbox policy. The runtime knows nothing about tools or policy; it sends binding calls to the host and returns results.

- **Language and runtime.** Python is the only supported code-mode language. Pydantic Monty (`monty` + `monty-pool`) is the only runtime: a language-level sandbox in crash-isolated worker subprocesses under the OS sandbox. There is no fallback runtime and no other language; see [ADR 0003](adr/0003-code-mode-runtime.md).
- **SDK.** The host generates typed Python declarations from tool schemas. The SDK is the model's source of truth for names, arguments, required fields, and result shapes; native tool schemas are not sent for host tools.
- **Bindings.** Every binding call carries a call id, tool name, and JSON arguments. The host applies policy, approval, timeouts, logging, and result normalization before returning.
- **Worker isolation.** The worker runs in a child process under the configured sandbox. User stdout/stderr are captured as logs; Monty uses its `TurnEvent` suspend/resume protocol and typed host-call transport, which are separate from program output.
- **State.** A persistent worker per agent is the only state model, so variables and RLM context survive across steps. It is idle-evicted and discarded on cancellation, sandbox change, tool-set change, worker failure, or session end.
- **Limits.** Wall-clock deadline (including nested tool waits), output bytes, heap/address-space limit, tool-call count, parallel-call cap, and message size. Cancellation kills the process tree and settles active bindings as cancelled.
- **Attachments.** A tool may return an attachment reference (image, file). The host decides whether to surface it to the model based on the model's capability record and the session's attachment policy.

See [design/tools.md](design/tools.md).

## LLM layer

`harutal-llm` exposes one normalized interface over two wire protocols:

- **Chat Completions** — `/chat/completions`, SSE chunks, `tools`/`tool_calls`.
- **Responses** — `/responses`, typed SSE events, `function` tools, reasoning items.

Both are driven statelessly: Harutal sends the projected history and does not depend on provider-side conversation state. The user selects the protocol (`responses`, the default, or `chat_completions`) per provider or model; Chat Completions is the fallback when Responses is not supported. Requests keep a stable prompt prefix, append only, and send `prompt_cache_key` only where supported; cached-input tokens are recorded. Transient failures retry up to 10 times by default with quadratic backoff and jitter, while cancellation interrupts the wait. The wire layer wraps `rig-core` behind `harutal-llm`'s canonical event stream, with raw traffic recorded through a custom HTTP transport; only function tools are exposed, all provider-hosted tools (including provider web search) are disabled, and host-side web search/fetch is exposed through code mode because hosted tools bypass Harutal's policy. **ADR 0004** ([0004](adr/0004-openai-wire-protocol.md)), **ADR 0010** ([0010](adr/0010-rig-as-llm-wire-layer.md)).

The normalized stream event set is: text delta, reasoning delta, audio delta/done, tool-call start/arguments/end, item done, usage, finish reason, incomplete/failed, and error. Media scope is [ADR 0015](adr/0015-audio-video-support.md): audio input via Chat `input_audio` (Responses when wired), microphone capture, Chat audio output playback via raw SSE (rig gap handled in `harutal-llm`), and video input via sampled frames to images with optional system FFmpeg. Hosted `video_read`, speech/transcription endpoints, and provider-native video parts are not used. Raw provider JSON is retained for the session log. Provider-specific fields (for example Responses reasoning items with `encrypted_content`, assistant `phase`, or Chat `reasoning_content`) are autodetected from the provider response, stored as opaque records tagged with provider/base URL/protocol/model/prefix digest, and replayed in order only on the same origin and unchanged prefix; they are invalidated on model-family/protocol switch or history edit. Replayed items are never sent across providers or models.

### Model capabilities

A model record is built from **live discovery metadata and user entries only**. Harutal ships no bundled model presets/catalog and does not use `rig-core`'s bundled catalog:

```text
provider-reported metadata (when discovered)  <  user override in config
```

Provider-reported metadata only prefills fields the endpoint actually reports; the user fills missing details such as context window, maximum output tokens, and reasoning levels. Unset fields stay unknown and use only clearly labelled conservative resolver fallbacks for budgeting. Fields: context window, max output tokens, API protocol, reasoning support and levels, input/output modalities, tool calling, structured outputs, tokenizer/estimation, pricing/cost metadata, and provider compatibility switches. Live fetch adapters (for example llama.cpp, LiteLLM, LM Studio, Ollama, OpenRouter, and DeepSeek) prefill capabilities with provenance and never overwrite user overrides. Every field is user-editable; harness-level modality defaults remain images on, audio/video off until enabled, while harness support exists for audio input/output and video frame sampling (ADR 0015). Each model can carry a local display alias that is independent of the wire model ID. Provenance is stored with each resolved value so the GUI can show where it came from. See [ADR 0004](adr/0004-openai-wire-protocol.md) and [ADR 0005](adr/0005-config-and-home-layout.md).

## Skills and instructions

- **Skills** are discovered from project `.agents/skills`, project Agent Plugins (`<project>/.agents/plugins/<plugin>/skills`), custom paths, user-native Data-root `skills/`, `~/.agents/skills`, `~/.skills`, user Agent Plugins, and bundled skills, with deterministic precedence (ADR 0005, ADR 0014). Discovery reads frontmatter only; the body loads on demand through a skill tool. Changes are watched and announced as a catalog delta; the full catalog updates at the next turn or compaction.
- **`AGENTS.md`** is loaded as a chain from `$XDG_CONFIG_HOME/harutal/AGENTS.md` then `~/.agents/AGENTS.md`, then the project root down to the working directory. It is injected as durable context with a byte budget; deeper files become relevant when the working directory or file operations reach them. No fallback files are read; `CLAUDE.md` is never read, loaded, or touched except an explicit user-confirmed move offer when `AGENTS.md` is missing. Missing, large (default >16 KiB), and `CLAUDE.md` conditions produce warnings and new-session `writing-for-agents` offers (ADR 0005).
- **Skill authoring.** Unsolicited knowledge goes through `tools.skills.suggest({ name, description })`; the suggestion appears in a composer bottom-bar widget with editable name/description and exactly **Reject**, **Add as project skill** (grayed with a hover explanation when unavailable), and **Add as global skill**. No subagent runs before the user clicks Add. The click chooses the destination and spawns an internal, host-owned authoring subagent with the suggestion-time context snapshot, read-only session and workspace access, the approved name/description, and the pinned bundled `writing-for-agents` skill. The subagent writes only to a staging bundle; the host validates/scans and atomically promotes it to the chosen user or trusted-project native store, with prior versions kept in Trash/backups. Compaction continues normally — there is no compaction deferral. An explicit user request to write or edit a skill may use direct writes under the normal permission, approval, and sandbox rules. A skill browser covers Global, Project, Discover, Trash, and the pending queue. See [ADR 0013](adr/0013-skill-suggestions-and-browser.md).
- **Bundled skills.** `writing-for-agents` is required: embedded, read-only, versioned with the app at lowest precedence (rank 600), and pinned as the authoring subagent's guide together with the approved name and description; it also guides the `AGENTS.md` write/rewrite sessions with progressive-disclosure emphasis. The rest of the bundled set is deferred.

See [design/skills-and-config.md](design/skills-and-config.md).

## Agent Plugins, hooks, and media

- **Agent Plugins 1.1.0** are read from `<project>/.agents/plugins/<plugin>/` (trusted workspace only) and `~/.agents/plugins/<plugin>/`; packages supply skills, `mcp.json`, and `hooks.json`. Manifests are validated first, package paths contained, component failures isolated, and unsupported versions/extensions rejected or ignored as the spec requires. There is no `.harutal/` project directory or `.harutal.toml`. See [ADR 0014](adr/0014-agent-plugins-and-hooks.md), [design/plugins.md](design/plugins.md).
- **Hooks** (`SessionStart`, `UserPromptSubmit`, `PreToolUse`, `PostToolUse`, `Stop`) are disabled globally by default (`plugins.enable_hooks = false`), require per-plugin hash-pinned approval and a trusted project workspace, and run each handler as a fresh sandboxed subprocess (network off, read-only plugin/workspace, only `PLUGIN_DATA` writable, no credentials). Hook deny wins; allow is advisory in v1; context is untrusted user-role text; Stop continuations are capped and interruptible; hooks fail closed when no sandbox is available. They are not code-mode tools.
- **Media** (ADR 0015): audio input, microphone capture, Chat audio output playback, and video frame sampling are in scope with bounded parsers/processes, capability/settings gates, and Stop cancellation. Settings and GUI details are in [design/llm.md](design/llm.md), [design/gui.md](design/gui.md), [design/sessions.md](design/sessions.md), [design/skills-and-config.md](design/skills-and-config.md).
- **Web** (ADR 0016): `tools.web.fetch` is required and always registered; `tools.web.search` is host-side only and backed by the `SearchProvider` trait in `harutal-web`, with Exa as the first adapter. No provider-hosted/server-side search tools.

## MCP

The MCP manager owns connections and discovery. Each server is configured with a transport (stdio or Streamable HTTP), auth, timeout, reconnect policy, and tool allow/deny rules. The protocol baseline is the stateless `2026-07-28` revision with dual-era fallback to `2025-11-25`; the official `rmcp` crate is the client implementation behind `harutal-mcp`'s own types. Discovered tools become descriptors with canonical names `mcp__<server>__<tool>`.

- **Hybrid projection.** The generic broker (`mcp.servers/search/describe/call`) is the authority and always works; typed stubs and an index are advisory ergonomics. The host re-validates and re-authorizes every call against the live descriptor.
- Server instructions, tool descriptions, schemas, and annotations are **untrusted external text**. They are available to the model as data, never as system instructions. Annotations never auto-approve; a changed tool definition requires re-approval.
- Large catalogs are disclosed lazily: list server summaries, search tools, fetch one schema, then call. Server instructions are not injected into the system prompt.
- stdio servers do not inherit the host environment; only configured values and credential references are passed. The code runtime has no network; it talks only to the host broker.
- Sampling, Roots, Logging, and Dynamic Client Registration are not implemented (deprecated in the target revision). Form/URL elicitation and resources/prompts are supported through host-mediated UI; URL elicitation opens the system browser.

See [design/mcp.md](design/mcp.md).

## Named agents, RLM, and teammates

- **Agent definition.** A named agent is a config record: model route, reasoning effort, prompt (inline or file), tools, skills, MCP servers, permission mode, runtime overrides, and limits.
- **Root agent.** Each session selects one agent. Changing it mid-session is a logged selection change.
- **Teammates.** Persistent child agents with names. They can message their parent and siblings, wait on their inbox, and claim tasks from a shared, revisioned task board. The tree is rooted in the session that created it.
- **RLM.** A persistent code environment can hold large context as variables behind a symbolic handle; the model writes code to inspect and chunk it, then calls `agents.rlm` for bounded, fresh-context recursive calls. A recursive child returns only a final answer and usage; it cannot chat with siblings. Depth, agent count, token/cost, and wall-clock budgets are enforced by the host. This is the RLM pattern from the paper and Prime Agent, not merely a "sub-LLM" tool over in-window context.
- **Compaction.** The host measures context pressure before each request and emits a reminder when a threshold is crossed. The model can call a compaction tool to choose what to shadow and supply a summary; a deterministic fallback summarizes or prunes if the model does not act. Originals stay in the log.

See [design/agent-runtime.md](design/agent-runtime.md).

## GUI

The GUI is a projection of session and app state. It sends commands and renders events; it holds no authority over policy or session history.

- **Main window.** Workspace/session sidebar, conversation timeline, composer, right inspector (files, previews, changes, agent tree, task board, memory).
- **Settings.** Generated from the config schema: providers and credentials, models and capability overrides, agents, MCP servers, skills, runtime, permissions, compaction, appearance, data. Every value shows its provenance and can be reset.
- **Approvals.** A modal card shows the tool, program, arguments, path/command, sandbox mode, and risk; choices are allow once, allow for session, always, or deny. A denied call returns a binding error.
- **Streaming.** Virtualized timeline; incremental Markdown and syntax highlighting; in-flight reasoning and program output.
- **Accessibility and i18n.** Keyboard-first navigation, screen-reader labels where the framework supports them, IME/CJK input, high-DPI, and theme tokens.

[ADR 0002](adr/0002-gui-framework.md) selects **egui / eframe 0.38.x** with **egui-wgpu / wgpu** (accepted). The view-model boundary is framework-independent so the UI can be replaced without moving domain logic.

See [design/gui.md](design/gui.md).

## Security architecture

Trust boundaries:

```text
trusted:      host process (config, credentials, policy, session store, LLM client)
untrusted:    code runtime worker, stdio MCP servers, remote MCP servers, plugin hook handlers,
              model output, workspace files, web content, skill/plugin bodies, MCP tool metadata, media
external:     model provider API, configured web search provider, media/FFmpeg helper inputs
```

Enforcement points:

1. **Runtime launch** — OS sandbox, working directory, environment, memory/time limits.
2. **Binding call** — policy, approval, path/command validation, timeout, logging.
3. **MCP launch/connect** — restricted environment, network policy, auth, reconnect limits, plugin `mcp.json` mapping with per-server approval.
4. **Hook launch** (ADR 0014) — hash-pinned approval plus global hook enable gate; fresh sandboxed process per event with no network/credentials, read-only plugin root/workspace, only `PLUGIN_DATA` writable, timeout/output caps. Hook `deny` wins; `allow` never overrides Harutal approval in v1; hooks fail closed without a sandbox.
5. **Credential resolution** — only the host resolves secrets; OS keychain only (unavailable keychain is an error; no plaintext fallback); explicit `env:` refs allowed; values redacted from diagnostics.
6. **Model context** — untrusted tool output, plugin/hook context, media metadata, and skill bodies are labeled and never treated as instructions; approvals show raw content.

See [ADR 0008](adr/0008-security-and-sandboxing.md) and [design/security.md](design/security.md).

## Persistence layout

```text
$XDG_CONFIG_HOME/harutal/      # default ~/.config/harutal
├── config.toml                # user configuration (TOML, versioned)
├── AGENTS.md                  # user-global instructions
├── agents/<name>.toml         # user-scope named agent records
├── prompts/                   # prompt files referenced by agents
└── mcp.toml                   # MCP server definitions

$XDG_DATA_HOME/harutal/        # default ~/.local/share/harutal
├── skills/                    # Harutal-native user skills
├── pending/skills/            # suggestions and, after approval, staging bundles
├── sessions/<session-id>/     # meta.json, events.jsonl, blobs/ (append-only authority)
├── memory/memory.db           # built-in memory store
├── projects/trusted-workspaces.toml
├── plugin-data/<plugin-key>/  # PLUGIN_DATA for approved plugins
└── backups/

$XDG_STATE_HOME/harutal/       # default ~/.local/state/harutal
├── gui.toml
├── skill-approvals.jsonl
├── skill-installs.jsonl
├── plugin-approvals.jsonl
└── logs/

$XDG_CACHE_HOME/harutal/       # default ~/.cache/harutal
├── models.json                # discovery cache
├── search.sqlite              # rebuildable session search index
└── temp/

project/                       # project integration is trust-gated; no Harutal-specific project files
├── AGENTS.md                  # project instructions
├── AGENTS.local.md            # optional local overlay
└── .agents/
    ├── skills/<name>/SKILL.md # standalone project skills
    └── plugins/<plugin>/      # Agent Plugins 1.1 packages (plugin.json, skills/, mcp.json, hooks.json)
```

Persistent credentials live only in the OS keychain, referenced from config as `credential:<name>` or explicit `env:<VAR>`; a missing keychain is an error (ADR 0005). The search index, model cache, and blob index are rebuildable; JSONL, TOML, and Markdown are the sources of truth. Project instructions, skills, and Agent Plugins packages are trust-gated; MCP servers still need approval and hooks require explicit hash-pinned approval (ADR 0014).

## Related documents

- [Vision and vocabulary](vision.md)
- [Agent handbook](agent-handbook.md)
- [ADR index](adr/README.md)
- [Research index](research/README.md)
- [Design specs](design/README.md)
