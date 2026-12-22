# Roadmap

Phase 0 is complete when this document and the research/ADRs exist. Implementation begins with Phase 1. Each phase ends with a demoable or testable result; no phase starts with an unresolved ADR that blocks it.

## Phase 0 — Research and scaffolding (current)

**Deliverables:** source-cited research notes, ADRs, architecture, design specs, repository scaffold, license, AGENTS.md, examples.

**Exit criteria:** the framework, runtime, config, MCP, agent/RLM/compaction, and security decisions are recorded; the workspace builds; open questions are visible.

## Phase 1 — Foundations

**Goal:** a typed, testable core with no GUI dependency.

- `harutal-core`: IDs, messages, content blocks, session events, tool descriptors, capability records, errors.
- `harutal-config`: schema, defaults, TOML load/merge/validate, `toml_edit` writes, migrations, provenance.
- `harutal-store`: JSONL framing, crash recovery, projections, blobs.
- `harutal-skills`: Agent Skills discovery/validation, AGENTS.md chain, watcher, suggestion staging/validation (no live-root agent writes).
- `harutal-llm`: provider trait, `rig-core` 0.47.2 boundary, model capability merge, Chat Completions and Responses wire adapters, streaming normalization, recording HTTP transport, model discovery, retry/backoff with cancellation, cache-token usage.
- `rig-core` integration spike: wrap `OpenAIConfig` / `CompletionRequest` / stream events, record raw SSE through a custom transport, pin the exact version, and map `ErrorReport` to Harutal's taxonomy.
- `harutal-runtime`: generated Python SDK, Monty persistent-worker integration, limits/cancellation.
- `harutal-mcp`: `rmcp` wrapper, server supervisor skeleton, descriptor types.
- `harutal-memory`: Turso/FTS schema, scope resolution, write validation/redaction, in-process MCP adapter.

**Exit criteria:** `cargo test --workspace` covers config round-trips/migrations, event replay/compaction shadowing, skill discovery precedence, SDK generation, model capability resolution, session-log version conversions, and retry/Stop behavior with controlled clocks. A recorded LLM fixture drives a tool-call loop with a fake runtime.

## Phase 2 — Minimal vertical slice (basics running)

**Goal:** a user can open the GUI, configure a provider, send a message, and watch an agent run Python against files.

- egui shell: workspace/session sidebar, conversation, composer, streaming text, approval card, settings.
- Provider setup: base URL, API key (keychain), model discovery, capability editor, rig-core Chat/Responses route working end-to-end.
- Agent loop: turn/step, `run_code` only, Monty runtime with fs tools (read/write/edit/list/glob/grep), session log, cancel.
- Permission engine v1: `read-only`/`workspace-write`/`danger-full-access`, ask/deny/allow, path policy.
- Session persistence and crash recovery; versioned log format and conversion fixtures (exports deferred).
- Inline retry/failure entries with Stop/Cancel, Resume after retry exhaustion, DSH-style error copy, optional cost/pricing analytics, and local model aliases.

**Exit criteria:** an end-to-end scripted test and a manual demo: user message → model writes Python → `tools.fs.read` → result → final answer, with the session log replaying exactly and cancellation working for streaming, retry waits, programs, tools, and approvals.

## Phase 3 — Code-mode completeness

**Goal:** Harutal is useful on real repositories.

- Monty compatibility hardening: typed unsupported-feature errors (no fallback runtime), persistent-worker lifecycle edge cases, and OS-sandbox launch verification.
- Shell tool with process supervision, background jobs, output limits, sandbox launch (Linux bubblewrap+seccomp first).
- Host-side web: required `tools.web.fetch` (SSRF/network/caps/redaction) and `harutal-web` `SearchProvider` trait with Exa first (ADR 0016); search registers only when enabled with a resolved keychain credential; no provider-hosted/server-side search. Attachments and capability gating for images, audio, and video frames (ADR 0015).
- MCP hybrid projection: stdio + Streamable HTTP, server supervisor, tool search/describe/call, definition pinning, approvals.
- XDG config/data/state/cache roots and no project-specific config files (ADR 0005). Skills catalog/load, AGENTS.md chain with missing/large/`CLAUDE.md` warning offers (new-session `writing-for-agents`), agent skill suggestions (name/description widget with editable fields, Reject / Add as project / Add as global, authoring subagent only after acceptance, approval ledger), explicit direct writes under normal permissions, skill browser (Global / Project / Discover / Trash, pending queue, plugin badges), bundled `writing-for-agents` covering AGENTS.md and skill bundles with progressive-disclosure emphasis (ADR 0013, ADR 0005).
- Agent Plugins 1.1 loader: `.agents/plugins` (project, trusted only) and `~/.agents/plugins`; manifest/schema validation, skills, `mcp.json` mapping, package hash pinning and component isolation; optional hooks (all five events, global opt-in default off, per-plugin hash-pinned approval, sandboxed handlers, Stop cancellation/caps, audit events) (ADR 0014).
- Media: audio input (WAV/MP3 inline Chat; Responses when wired), microphone capture, Chat audio output playback from raw SSE, and video input via sampled frames with optional system FFmpeg (no bundling); capability/settings gating, blob/raw-capture elision, bounded workers, Stop cancellation (ADR 0015).
- Compaction v1: pruner/image offload, per-block `context.compact`, 350k/50k reminders with soft/hard messages, complete-compaction threshold, fallback summarizer, trajectory audit view.
- Memory server v1: Turso/FTS store, `off`/`session`/`project`/`shared` modes, session override, `mcp__memory__*` tools, pinned untrusted injection, memory notes in compaction reminders, memory writes allowed under hard enforcement.
- Model capability editor with provenance, fetch adapters, search, and local aliases; per-agent overrides; credential redaction.

**Exit criteria:** a real coding task in a test repo with MCP and a skill; sandbox escape tests pass on Linux; compaction replay test passes; no secrets in logs/session.

## Phase 4 — Agents, RLM, and teammates

**Goal:** multi-agent work is first-class and bounded.

- Named agent files and selection; per-agent limits/policy.
- RLM: persistent context variables, `agents.rlm`, fan-out, `rlm/call` telemetry, tree budgets.
- Teammates: spawn/message/list/wait/interrupt, inbox, shared task board with CAS + leases, agent tree GUI.
- Budgets and observability: tokens/cost/wall-clock, cache-hit rates, stop reasons, tree rollups.
- Team mode toggle, task board view, compaction for child sessions.

**Exit criteria:** a demo where a lead spawns two teammates, they coordinate on tasks, one uses RLM over a large file, and the tree stays within budget and cancels cleanly.

## Phase 5 — Hardening and release

**Goal:** safe, accessible, installable.

- macOS Seatbelt profile + canaries; Windows Job Objects + MXC/legacy/WSL2 plan; Linux AppArmor/user-namespace diagnostics.
- Network allowlist proxy; deny-read/protected paths; audit stream; redaction canaries.
- Full settings coverage (every schema field reachable), accessibility (AccessKit/Linux AT-SPI), CJK/IME matrix, themes.
- Packaging: per-platform installers, Monty worker binaries, code signing/notarization, update check.
- CI: fmt, clippy, tests, cargo deny/audit, SBOM, license checks, GUI snapshots.
- Documentation: user guide, security guide, troubleshooting, migration notes.

**Exit criteria:** signed installers on target platforms; security checklist and accessibility smoke tests pass; no P0/P1 bugs; docs match behavior.

## Phase 6 — Future research (not v1)

- Windows MXC maturity / VM fallback; macOS post-sandbox-exec path.
- Continual harness: persistent goals, schedules, heartbeats, background memory consolidation/dreaming (Prime Agent/Letta-style), with rollback and least privilege.
- Audio/video follow-ups out of v1: speech/transcription endpoints and Realtime need a separate endpoint ADR exception; provider-native video content parts, in-app video playback, and bundled FFmpeg remain later slices (ADR 0015).
- Plugin extension namespaces, marketplace/discovery UX updates, and A2A export/interop; more search/MCP/model providers behind existing traits/catalogs.
- Evals: Monty subset failure rates, compaction quality, RLM depth/cost.

## Sequencing notes

- Linux is the first sandbox target; macOS/Windows can ship with a documented fail-closed or explicit unsandboxed choice.
- The GUI can be developed against a fake backend from Phase 1; do not couple domain logic to egui.
- Every phase updates the relevant spec/ADR and adds tests; a feature without a spec is not done.
