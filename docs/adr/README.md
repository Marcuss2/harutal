# Architecture Decision Records

One decision per record. Status is `Proposed`, `Accepted`, or `Superseded by ADR-NNNN`. A changed decision gets a new ADR; the old one stays for history.

| ADR | Title | Status |
|---|---|---|
| [0001](0001-rust-desktop-and-mitnc.md) | Rust desktop harness under MITNC-1.0 | Accepted |
| [0002](0002-gui-framework.md) | Native GUI framework | Accepted (egui/eframe 0.38.x) |
| [0003](0003-code-mode-runtime.md) | Code-mode runtime and language | Accepted (Python/Monty only, persistent worker) |
| [0004](0004-openai-wire-protocol.md) | OpenAI Chat Completions and Responses layer | Accepted (amended by ADR 0010, ADR 0015, ADR 0016) |
| [0005](0005-config-and-home-layout.md) | Configuration, XDG home layout, skills, and instructions | Accepted (amended by ADR 0013, ADR 0014) |
| [0006](0006-mcp-and-code-mode.md) | MCP integration and code-mode projection | Proposed |
| [0007](0007-agents-rlm-teams-compaction.md) | Named agents, RLM, teammates, and compaction | Proposed |
| [0008](0008-security-and-sandboxing.md) | Security, permissions, and sandboxing | Proposed |
| [0009](0009-no-headless-mode.md) | Headless mode dropped in favor of `pi` | Accepted |
| [0010](0010-rig-as-llm-wire-layer.md) | `rig-core` as the LLM wire layer behind `harutal-llm` | Accepted |
| [0011](0011-builtin-memory-server.md) | Built-in local-first memory server | Accepted (storage engine amended by ADR 0012) |
| [0012](0012-memory-storage-engine.md) | Memory storage engine: Turso with the native crate | Accepted |
| [0013](0013-skill-suggestions-and-browser.md) | Agent-suggested skills, authoring subagents, and skill browser | Accepted (amends ADR 0005; compaction timing unchanged; project root updated by ADR 0014) |
| [0014](0014-agent-plugins-and-hooks.md) | Agent Plugins 1.1, `.agents` project root, and portable hooks | Accepted (amends ADR 0005/0008) |
| [0015](0015-audio-video-support.md) | Audio and video support | Accepted (amends multimodal scope of ADR 0004) |
| [0016](0016-web-search-provider-trait.md) | Host-side web search provider trait with Exa first | Accepted (amends web-search portion of ADR 0004) |

Use [TEMPLATE.md](TEMPLATE.md) for new records.
