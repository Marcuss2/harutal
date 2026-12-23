# Architecture Decision Records

One decision per record. Status is `Proposed`, `Accepted`, or `Superseded by ADR-NNNN`. A changed decision gets a new ADR; the old one stays for history.

**[ADR 0017](0017-v1-bootstrap-scope.md) controls v1 scope, amended by [ADR 0018](0018-v1-image-input.md), [ADR 0020](0020-code-mode-runtime-refinements.md), [ADR 0021](0021-credential-fallback.md), [ADR 0024](0024-block-aware-selfcompact.md), [ADR 0025](0025-block-scoped-reasoning-and-reminders.md), and [ADR 0026](0026-stateful-responses.md).** Other records describe the full target architecture; the **V1 role** column shows whether a record is implemented in v1, only partly, or deferred. Post-v1 designs remain valid but must not leak into v1 milestones.

| ADR | Title | Status | V1 role |
|---|---|---|---|
| [0001](0001-rust-desktop-and-mitnc.md) | Rust desktop harness under MITNC-1.0 | Accepted | Core |
| [0002](0002-gui-framework.md) | Native GUI framework | Accepted (egui/eframe 0.38.x) | Core (minimal shell) |
| [0003](0003-code-mode-runtime.md) | Code-mode runtime and language | Accepted (Python/Monty only, persistent worker; amended by ADR 0020) | Core |
| [0004](0004-openai-wire-protocol.md) | OpenAI Chat Completions and Responses layer | Accepted (amended by ADR 0015, ADR 0016, ADR 0018, ADR 0019, ADR 0025, ADR 0026) | Core subset (ADR 0017–ADR 0019, ADR 0025, ADR 0026) |
| [0005](0005-config-and-home-layout.md) | Configuration, XDG home layout, skills, and instructions | Accepted (amended by ADR 0013, ADR 0014, ADR 0021) | Config/AGENTS.md subset (ADR 0017) |
| [0006](0006-mcp-and-code-mode.md) | MCP integration and code-mode projection | Accepted | Deferred |
| [0007](0007-agents-rlm-teams-compaction.md) | Named agents, RLM, teammates, and compaction | Accepted (amended by ADR 0024, ADR 0025) | V1 compaction subset + ADR 0024/0025; rest deferred |
| [0008](0008-security-and-sandboxing.md) | Security, permissions, and sandboxing | Accepted | Basic permission subset in ADR 0017; sandbox/most security deferred |
| [0009](0009-no-headless-mode.md) | Headless mode dropped in favor of `pi` | Accepted | Core boundary |
| [0011](0011-builtin-memory-server.md) | Built-in local-first memory tools | Accepted (storage engine amended by ADR 0012; native tool surface amended by ADR 0022) | Deferred |
| [0012](0012-memory-storage-engine.md) | Memory storage engine: Turso with the native crate | Accepted | Deferred |
| [0013](0013-skill-suggestions-and-browser.md) | Agent-suggested skills, authoring subagents, and skill browser | Accepted (amended by ADR 0023) | Deferred |
| [0014](0014-agent-plugins-and-hooks.md) | Agent Plugins 1.1, `.agents` project root, and portable hooks | Accepted | Deferred |
| [0015](0015-audio-video-support.md) | Audio and video support | Accepted | Deferred |
| [0016](0016-web-search-provider-trait.md) | Host-side web search provider trait with Exa first | Accepted | Deferred |
| [0017](0017-v1-bootstrap-scope.md) | V1 bootstrap scope — minimal self-hosting coding harness | Accepted (amended by ADR 0018, ADR 0020, ADR 0021, ADR 0024, ADR 0025, ADR 0026) | V1 scope |
| [0018](0018-v1-image-input.md) | V1 image input for UI screenshots | Accepted | Core (user image attachments) |
| [0019](0019-own-openai-wire-crate.md) | Own OpenAI-compatible wire crate | Accepted | Core |
| [0020](0020-code-mode-runtime-refinements.md) | V1 code-mode refinements: reset notices, keyword-arg SDK, asyncio.gather | Accepted | Core |
| [0021](0021-credential-fallback.md) | Credential fallback when the OS keychain is unavailable | Accepted | Core |
| [0022](0022-native-memory-tools.md) | Built-in memory as native code-mode tools, not MCP | Accepted | Deferred |
| [0023](0023-skill-name-collision-warning.md) | Skill-name collision warning in authoring UI | Accepted | Deferred |
| [0024](0024-block-aware-selfcompact.md) | Block-aware SelfCompact: footers, rubric, recall, 1M ratios, v1 tiers | Accepted | Core |
| [0025](0025-block-scoped-reasoning-and-reminders.md) | Block-scoped reasoning replay and ephemeral tail reminders | Accepted | Core |
| [0026](0026-stateful-responses.md) | Stateful Responses mode, encouraged for media-heavy use | Accepted | Core (stateful opt-in; stateless default) |

Use [TEMPLATE.md](TEMPLATE.md) for new records.
