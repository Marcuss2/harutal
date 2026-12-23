# ADR-0017: V1 bootstrap scope — minimal self-hosting coding harness

- **Status:** Accepted
- **Date:** 2026-12-23
- **Deciders:** Harutal maintainers
- **Amended by:** [ADR 0018](0018-v1-image-input.md) (v1 image input), [ADR 0020](0020-code-mode-runtime-refinements.md) (runtime reset notice, kwargs SDK, asyncio.gather), [ADR 0021](0021-credential-fallback.md) (credential fallback)
- **Amends:** the v1 scope of [ADR 0002](0002-gui-framework.md)–[ADR 0005](0005-config-and-home-layout.md), [ADR 0007](0007-agents-rlm-teams-compaction.md), [ADR 0008](0008-security-and-sandboxing.md), [ADR 0010](0010-rig-as-llm-wire-layer.md), and [ADR 0012](0012-memory-storage-engine.md)–[ADR 0016](0016-web-search-provider-trait.md)
- **Defers:** all of [ADR 0006](0006-mcp-and-code-mode.md), [ADR 0011](0011-builtin-memory-server.md)–[ADR 0016](0016-web-search-provider-trait.md), and the post-v1 portions of the decisions above

## Context

The research and ADRs describe the full target harness: skills, MCP, memory, multimodal media, web search, Agent Plugins and hooks, RLM, teammates, and multi-platform sandboxing. Building that before having a working coding loop risks never reaching a usable product.

The first version must be a working agentic coding harness with context compaction. It will be used to develop Harutal itself (or bootstrap it by hand where needed), so it must be small enough to finish and dependable enough to edit, build, and test its own repository.

## Decision

V1 is a **single-agent, Linux desktop, code-mode coding harness with text and user-attached image input**. This ADR is the controlling scope for v1, amended by [ADR 0018](0018-v1-image-input.md) for images. Where another document describes more, that material remains the post-v1 target, not a v1 deliverable.

### Goal and dogfood test

Open a workspace, configure one OpenAI-compatible model endpoint, send a coding request, stream the model's response, run model-written Python through Monty against file and shell tools, record the session, and compact the context when it fills. V1 is done when Harutal can be used to read, modify, build, and test the Harutal repository itself within a session, including automatic context compaction.

### In scope

- **Platform:** Linux desktop (X11/Wayland), built from source with the workspace toolchain. No installers, signing, auto-update, or macOS/Windows support in v1.
- **GUI:** minimal native egui/eframe shell. Workspace picker, session list/new/resume, conversation timeline with image previews, streaming text, program/tool activity, context meter, composer with Send/Stop and user image attachments (picker, drag/drop, paste), approval cards, errors, and Settings for every v1 config field. No themes, docking, multi-window, skill browser, memory browser, analytics, or task board.
- **LLM:** OpenAI-compatible **Chat Completions** and **Responses** through Harutal's own wire crate `harutal-llm` (reqwest + serde_json, API handling only, no catalog; ADR 0019). The user selects the protocol per provider; default `responses`; no automatic protocol fallback. Requests are stateless (`store: false`, full projected history), keep a stable prefix, and expose only function tool `run_code`; all provider-hosted tools are disabled. Model reasoning output and opaque provider items are stored and replayed only on the same origin/model/protocol/prefix. Transient failures before output retry up to `max_retries` (default 3) with exponential backoff from 2 s and jitter, honoring `Retry-After`; Stop cancels every wait and stream; a context-overflow error triggers one compaction retry. User-attached images are sent as inline base64 image content in both protocols (ADR 0018). No raw wire capture, cost/pricing, model aliases, or Resume-after-exhaustion UI in v1.
- **Models and capabilities:** explicit `GET /models` discovery plus manual model entry. Recognized capability fields reported by `GET /models` prefill the editor; the user fills missing details. V1 capability fields are `context_window`, `max_output_tokens`, `tool_calling`, `image_input`, and reasoning (`supported`, ordered `levels`, `default`). Unknown models fall back conservatively (128,000 context, 16,384 output, reasoning off, tool calling on, image input off). There are no bundled model presets or catalog lookups, and no per-provider enrichment adapters in v1.
- **Agent:** one default agent configured in `config.toml` (provider/model, optional reasoning level, editable system prompt, output limit, max steps, permission mode). No named agent files, RLM, teammates, or task board in v1.
- **Code mode and tools:** Python via Pydantic Monty, executed in a persistent worker per session (ADR 0003), with a generated SDK and host-mediated bindings. V1 built-in tools: `fs.read`, `fs.list`, `fs.glob`, `fs.grep`, `fs.write`, `fs.edit`, `shell.exec`, `context.stats`, and `context.compact`. No web, skills, MCP, memory, background jobs, or task tools. Nested host calls execute sequentially in v1; Python `asyncio.gather` fan-out is accepted and serialized by the host. Python bindings use keyword arguments, and a `runtime/reset` event plus runtime notice tells the model whenever worker state was lost (ADR 0020).
- **Sessions:** append-only JSONL event logs per session under the XDG Data root, with deterministic projections for model history and the GUI, crash recovery, and events for turns, requests, programs, tools, approvals, usage, and compaction. User image bytes live in per-session content-addressed `blobs/<sha256>` referenced by events; no base64 in logs. No search index, analytics, or export in v1.
- **Compaction:** agent-driven block-range compaction with a complete-compaction fallback. A block is one completed top-level step (a completed text-only step with no tool call is also a block; nested tool calls stay in their step's block) and gets a stable id `bN`. After each step the host estimates projected context; at `reminder_ratio` (default 0.70) of effective input it injects a reminder carrying an aggregate compactable-block summary (oldest/newest id, count, tokens, tool results), not a full block listing. The model may call `context.compact(ranges=[...])` to drop tool results across inclusive ranges and/or replace a range with one smaller summary, plus `drop_images_before="bN"` to replace older user-message images with recoverable placeholders; `context.stats` returns aggregates (including image count and bytes) and per-block detail only for a requested range. Host validates and applies ranges atomically with append-only shadowing. At `complete_ratio` (default 0.90), on context overflow, or on the GUI's Full compaction action, the host summarizes the oldest span and keeps the recent tail. Defaults: `output_limit_tokens = 8192`, safety margin 2,048 tokens, `retain_ratio = 0.20`, `max_summary_tokens = 4096`. No hard-push enforcement, archive tiers, progressive summaries, Handoff, or memory notes in v1.
- **Instructions and config:** Linux XDG roots; Config `config.toml` and user `AGENTS.md`; Data sessions and `credentials.toml` fallback store; State logs; Cache `models.json`. Project integration is only `AGENTS.md` (and optional `AGENTS.local.md`) from workspace root to working directory. No skills, Agent Plugins, hooks, MCP config, trust ledger, or project config files in v1. Preferences are TOML with a mandatory `version`; GUI writes preserve comments with `toml_edit`. Credentials are `credential:<name>` references resolved from the OS keychain first, then a host-owned user-only fallback file (0600) with a visible warning, or explicit `env:<VAR>` references; a missing entry in both stores is a typed error (ADR 0021).
- **Permissions and security:** modes `read-only`, `workspace-write` (default), and `danger-full-access`; path-confined file tools with symlink-escape checks; `shell.exec` requires explicit approval in workspace-write (once, for session, or deny), denies in read-only, and runs in a minimal environment with output/time limits and process-group kill on Stop. Resolved secrets are redacted from logs, errors, and tool results. No OS process sandbox, network policy/proxy, audit stream, or supply-chain signing in v1; shell commands run with user privileges once approved.
- **Test gate:** deterministic unit/integration tests for event replay, config round-trips, permission decisions, runtime limits/cancellation, compaction projection, retry/Stop behavior, and state-to-view mapping, using recorded LLM fixtures or a fake provider; no test requires a live API key.

### Post-v1 (deferred, not v1 blockers)

- Named agents (GUI-configured, selectable by the model), resumable RLM recursive calls, teammates, and shared task board ([ADR 0007](0007-agents-rlm-teams-compaction.md)).
- MCP servers, stdio and Streamable HTTP/HTTPS, OAuth 2.1 with CIMD and pre-registered clients (no DCR), MRTR/elicitation, resources/prompts, subscriptions, and caching ([ADR 0006](0006-mcp-and-code-mode.md)). OAuth is required post-v1; CIMD uses one project-hosted static public HTTPS metadata document shared by all installs. Tasks, Sampling, Roots, Logging, Server Cards, and Skills over MCP are deferred.
- Skills (`.agents` format), bundled `writing-for-agents`, suggestions/authoring, skill browser/discovery providers (ADR 0013).
- Agent Plugins 1.1, hooks, project trust ledger (ADR 0014).
- Built-in memory tools (native code-mode tools, not MCP) and Turso storage (ADRs 0011, 0012, 0022).
- Audio and video (ADR 0015), other non-image attachments, image output/generation, and tool-produced images; web search and host `web.fetch` (ADR 0016).
- OS sandbox backends, network allowlist proxy, full security/audit hardening (ADR 0008), macOS/Windows targets, installers, accessibility/i18n/theme polish, cost analytics, raw wire capture, provider-specific discovery adapters, model aliases, session search/export, and multi-provider/session-override conveniences.

### Explicitly never in scope

Headless/CI mode (ADR 0009), web-based GUI, Anthropic APIs, and native JSON tool calling.

## Consequences

- The v1 workspace is small: core, config/instructions, store, LLM, runtime, agent, and app crates. Deferred feature crates remain post-v1 scaffolds and are not v1 dependencies.
- Many previously accepted ADRs remain valid as target architecture but do not block v1. Their deferred features must not leak into the v1 milestones.
- V1 is Linux-only, accepts text plus user-attached images, and has no OS process sandbox; these are explicit limitations, not implicit claims.
- Any new v1 feature requires a scope change here and in the roadmap before implementation.

## Alternatives considered

| Alternative | Why not chosen |
|---|---|
| Build the full design before dogfooding | Too large to reach a usable loop; many features can only be validated after basic coding use. |
| GUI plus CLI/headless first | Headless is dropped (ADR 0009) and a second interface duplicates work. |
| Include MCP/skills/memory in v1 | Useful extensions, but not required to read/edit/build/test the repository; they add protocol, UX, and security surface before the core loop works. |
| OS sandbox in v1 | Adds platform and toolchain friction; approval-gated shell and path-confined file tools are the v1 boundary, with sandboxing as the next hardening milestone. |
| Text-only v1 | Seeing the running UI while developing Harutal requires screenshot input; image input is small on top of the user-message and wire layers (ADR 0018). |

## References

- [Roadmap](../roadmap.md)
- [Architecture](../architecture.md)
- [V1 design specs](../design/README.md)
- [Open questions](../open-questions.md)
- [ADR 0001](0001-rust-desktop-and-mitnc.md), [ADR 0002](0002-gui-framework.md), [ADR 0003](0003-code-mode-runtime.md), [ADR 0004](0004-openai-wire-protocol.md), [ADR 0005](0005-config-and-home-layout.md), [ADR 0007](0007-agents-rlm-teams-compaction.md), [ADR 0018](0018-v1-image-input.md), [ADR 0019](0019-own-openai-wire-crate.md), [ADR 0020](0020-code-mode-runtime-refinements.md), [ADR 0021](0021-credential-fallback.md)
