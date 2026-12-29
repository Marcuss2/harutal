# Research index

Each note is source-cited, dated 2026-12-21 (compaction methods, memory server, pure-Rust SQLite alternatives, skill handling, Agent Plugins and hooks, web search providers, and media support: 2026-12-22; Git repositories and workspaces: 2026-12-23; session event-log format: 2026-12-24; reasoning replay, Sentient OS ideas, and memory efficacy: 2026-12-28; checklist/todo/goal systems: 2026-12-29), and ends with open questions. Primary sources are official docs, specs, source code, or first-party vendor writeups; web content is treated as data.

> **V1 scope note (2026-12-23):** Notes record the full-target research that informed the ADRs. [ADR 0017](../adr/0017-v1-bootstrap-scope.md), amended by [ADR 0018](../adr/0018-v1-image-input.md), cuts v1 to a single-agent Linux desktop coding harness with text and user-attached image input. MCP, skills, Agent Plugins/hooks, memory, audio/video and other non-image media, web search/fetch, named agents/RLM/teams, and OS sandboxing are post-v1; “in scope” wording in notes below refers to the full target unless it says v1.

| Note | Question | Decision |
|---|---|---|
| [rust-gui-frameworks.md](rust-gui-frameworks.md) | Which native Rust GUI framework fits a streaming agent harness? | [ADR 0002](../adr/0002-gui-framework.md) |
| [code-mode-runtime.md](code-mode-runtime.md) | Which code-mode language and Rust runtime? (Python/Monty chosen) | [ADR 0003](../adr/0003-code-mode-runtime.md), [ADR 0020](../adr/0020-code-mode-runtime-refinements.md) |
| [openai-api.md](openai-api.md) | How should Harutal speak Chat Completions and Responses? | [ADR 0004](../adr/0004-openai-wire-protocol.md), [ADR 0019](../adr/0019-own-openai-wire-crate.md), [ADR 0025](../adr/0025-block-scoped-reasoning-and-reminders.md), [ADR 0026](../adr/0026-stateful-responses.md) |
| [skills-agents-config.md](skills-agents-config.md) | What is the skill format, home layout, config precedence, and trust model? | [ADR 0005](../adr/0005-config-and-home-layout.md) |
| [agent-plugins-and-hooks.md](agent-plugins-and-hooks.md) | What does the `.agents` ecosystem specify, and can Harutal support portable hooks? | [ADR 0014](../adr/0014-agent-plugins-and-hooks.md), amending [ADR 0005](../adr/0005-config-and-home-layout.md) / [ADR 0008](../adr/0008-security-and-sandboxing.md) |
| [mcp-integration.md](mcp-integration.md) | How should MCP be integrated and projected into code mode? | [ADR 0006](../adr/0006-mcp-and-code-mode.md) |
| [rlm-teams-compaction.md](rlm-teams-compaction.md) | How should RLM, teammates, and compaction work? | [ADR 0007](../adr/0007-agents-rlm-teams-compaction.md) |
| [model-discovery-capabilities-settings.md](model-discovery-capabilities-settings.md) | How should models be discovered and every capability overridden? | [ADR 0004](../adr/0004-openai-wire-protocol.md), [ADR 0005](../adr/0005-config-and-home-layout.md) |
| [security-sandboxing.md](security-sandboxing.md) | What is the threat model, permission model, and sandbox design? | [ADR 0008](../adr/0008-security-and-sandboxing.md) |
| [compaction-methods.md](compaction-methods.md) | What modern compaction methods exist and how do they compare? | [ADR 0007](../adr/0007-agents-rlm-teams-compaction.md), [ADR 0024](../adr/0024-block-aware-selfcompact.md), [ADR 0025](../adr/0025-block-scoped-reasoning-and-reminders.md) |
| [memory-server.md](memory-server.md) | Which memory server design should Harutal's built-in memory be inspired by? | [ADR 0011](../adr/0011-builtin-memory-server.md), [ADR 0022](../adr/0022-native-memory-tools.md): native tools, not MCP |
| [pure-rust-sqlite-alternatives.md](pure-rust-sqlite-alternatives.md) | Is there a SQLite-like database written completely in Rust, and should the memory server use it? | [ADR 0012](../adr/0012-memory-storage-engine.md), [ADR 0011](../adr/0011-builtin-memory-server.md) |
| [skill-handling.md](skill-handling.md) | How do harnesses auto-load skills and push agents to author their own? | [ADR 0013](../adr/0013-skill-suggestions-and-browser.md), [ADR 0023](../adr/0023-skill-name-collision-warning.md) |
| [web-search-providers.md](web-search-providers.md) | Which host-side web search APIs/providers can Harutal use, and what should be configured by default? | [ADR 0016](../adr/0016-web-search-provider-trait.md): Exa first behind a `SearchProvider` trait; `fetch` required |
| [media-support.md](media-support.md) | How much work is audio/video support, and what belongs in v1? | [ADR 0015](../adr/0015-audio-video-support.md): audio input/mic/Chat audio output/video frame sampling in target scope; deferred from v1; endpoints/hosted video/playback out. [ADR 0018](../adr/0018-v1-image-input.md): user-attached image input is in v1 |
| [git-repositories-and-workspaces.md](git-repositories-and-workspaces.md) | How do harnesses model Git repositories, workspaces, sessions, and worktrees, and what should Harutal do post-v1? | Proposed post-v1 design (workspace/repository/checkout/session-cwd separation, host Git service, writer leases); stale-worktree space warnings, user-initiated cleanup, opt-in auto-reap (off by default); ADR pending discussion |
| [session-log-format.md](session-log-format.md) | What append-only session event-log format is fast to parse in Rust while staying readable by external tools, and does compression help? | Decided 2026-12-24: keep `events.jsonl` for v1; revisit sidebar cache / text-blob spill / cold `.zst` only if it becomes a problem |
| [reasoning-replay.md](reasoning-replay.md) | How do OpenAI-compatible providers treat reasoning replay across Chat Completions and Responses? | Input for review of [ADR 0025](../adr/0025-block-scoped-reasoning-and-reminders.md) / `reasoning_replay` default; no design change recorded |
| [sentient-os-ideas.md](sentient-os-ideas.md) | Which SentientOS ideas (Zombinator85/SentientOS) fit Harutal, and where could each plug in? | Research note; no design change recorded. Recommends explicit retention with an admission gate and receipts, correction/supersession semantics, labelled evidence precedence, controlled intervention evaluation, independent scoring, and user-approved outcome capture; rejects the resident daemon/federation/native-OS scope, huge metadata gate chains, and the experimental procedural DSL |
| [memory-efficacy-benchmark.md](memory-efficacy-benchmark.md) | Do Harutal's and SentientOS's memory claims hold up, and how should Harutal measure whether memory improves later task performance? | Research note; no design change recorded. Corrects the comparison table: ADR 0042 is designed, not implemented; SentientOS has provenance-rich canonical memory plus controlled interventions and independent scorer paths, mostly synthetic/bounded, not a general efficacy benchmark. Proposes a coding-focused benchmark with controlled ablation, decision-critical tasks, hidden scoring, and a deterministic/live split |
| [checklist-goal-systems.md](checklist-goal-systems.md) | Do explicit checklist/todo/plan/goal systems help LLM agents, and how do other harnesses implement them? | Research note; no design change recorded. Evidence is conditional: persistent plan tools help weak/mid models and mostly save cost for strong models; shown checklists are weaker than self-written ledgers or harness-enforced state; self-critique without external grounding is weak; harnesses keep plan mode, advisory checklist, and durable goal loop distinct and increasingly gate checklist tools. DSH mechanics recorded with two weak spots (blocked gate is a total-round floor; no token/time budget) |

## Additional research points

The user asked for additional research points beyond the initial list. These were identified during the work and are tracked in [roadmap.md](../roadmap.md) and [open-questions.md](../open-questions.md):

- **Token counting and cost accounting**: provider usage anchors vs. heuristics, context-window budgeting, cache-hit economics, per-tree cost rollups.
- **Packaging and distribution**: per-platform runtime bundles (Monty worker), code signing/notarization, auto-update, installer size, crash reporting.
- **Testing strategy**: deterministic recorded-LLM fixtures, replay tests, sandbox escape/canary tests, GUI snapshot tests.
- **Accessibility and i18n**: screen readers on Linux AT-SPI, CJK/IME matrix, keyboard-first navigation.
- **Data lifecycle**: session export/import, backups, retention, rebuildable indexes, search.
- **Self-improving/continual harness**: agent-suggested skills with on-approval authoring subagents (post-v1), persistent goals, schedules, memory — all deferred from v1.
- **Extension model**: MCP + skills + named agents cover extensibility post-v1; v1 ships built-in fs/shell/context tools only.
- **Provider compatibility probes**: optional active capability probing and safe mismatch handling.
- **Web search providers**: researched in [web-search-providers.md](web-search-providers.md); post-v1 target: `web.fetch`, Exa as first host-side `SearchProvider` adapter, provider-hosted/server-side search disabled (ADR 0016).
- **Audio/video support**: researched in [media-support.md](media-support.md); post-v1 target: audio input, microphone capture, Chat audio output playback, and video frame sampling (ADR 0015); not in v1.
- **Model catalog**: resolved as live discovery only — no bundled presets or catalog lookup; provider metadata prefills, the user fills missing details, and overrides win (ADR 0004).
- **Cross-platform sandbox maturity**: Windows MXC, macOS sandbox-exec deprecation, Linux user namespaces/AppArmor.
- **License compatibility**: MITNC-1.1 and third-party dependencies (e.g., Monty MIT, Slint royalty-free terms, reqwest/serde_json MIT & Apache-2.0); provider frameworks with Anthropic support are excluded.
- **LLM wire crate lifecycle**: third-party provider SDKs/frameworks are rejected as runtime dependencies; Harutal owns the API-only wire crate `harutal-llm` (ADR 0019) and uses typed clients only as schema/fixture references.
- **Interoperability**: A2A vocabulary for future export, .agents skill sharing, AGENTS.md, MCP.

## Method

- Each note records its accessed date and source links.
- Local DeepSeek Harness 0.2.2-rc.5 packages under `/usr/lib/node_modules/@deepseek-ai/dsh` were inspected as a reference implementation, not as a mandate.
- Conclusions are recommendations; unresolved product choices are in [open-questions.md](../open-questions.md).
