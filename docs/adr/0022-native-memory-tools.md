# ADR-0022: Built-in memory as native code-mode tools, not MCP

- **Status:** Reopened by [ADR 0042](0042-session-memory-dict.md)
- **Date:** 2026-12-23
- **Deciders:** Harutal maintainers
- **Amends:** [ADR 0011](0011-builtin-memory-server.md)
- **Related:** [design/memory.md](../design/memory.md), [design/mcp.md](../design/mcp.md)

## Context

ADR 0011 exposed the built-in memory service as an in-process MCP server named `memory` (canonical ids `mcp__memory__*`, bindings `tools.mcp.memory.*`). The user clarified that built-in memory is a native capability: it should not look like an MCP server or borrow MCP naming/protocol machinery. It is a regular programmatic host tool usable from code mode.

## Decision

- **Native code-mode tools.** Keep the host-owned `harutal-memory` service (storage, scopes, validation, redaction, audit, compaction hooks), but expose it as a built-in native tool namespace `memory` with canonical tool names `memory.write`, `memory.search`, `memory.get`, `memory.update`, `memory.forget`, and `memory.stats`. Generated SDK bindings are `tools.memory.write(...)`, `tools.memory.search(...)`, etc. using keyword arguments (ADR 0020).
- **No MCP identity for built-in memory.** It is not an MCP server, has no MCP server name, transport, initialize handshake, JSON-RPC envelope, MCP tool ids (`mcp__memory__*`), or `tools.mcp.memory.*` bindings, and does not appear in the MCP server list/catalog. It has no MCP resources, prompts, annotations, or lifecycle protocol.
- **Registration and lifecycle.** The native memory tools are registered in the generated SDK only when the effective memory mode is not `off`; definitions are built-in and pinned. Mode/scope resolution, write default, project/shared trust and approval behavior, session events, redaction, pinned-memory injection, and compaction interaction stay as specified in [design/memory.md](../design/memory.md). `forget` for project/shared scopes remains approval-gated.
- **Third-party MCP servers remain separate.** A user-configured MCP server may provide its own memory tools; those follow MCP rules and never share Harutal's store or scopes.

## Consequences

- The built-in memory surface is simpler and consistent with every other native host tool (`fs.*`, `shell.exec`, `context.*`) and the keyword-argument SDK.
- The MCP document no longer describes or reserves a built-in `memory` server; MCP-only surface and special cases are removed from memory design.
- ADR 0011 remains historical for scope/tool/injection decisions; the MCP adapter portion is replaced by this ADR.

## Alternatives considered

| Alternative | Why not chosen |
|---|---|
| Keep an in-process MCP adapter | Adds an unnecessary protocol/server identity and special cases for a built-in local service; user wants a native tool. |
| Expose both native tools and MCP ids | Duplicate catalogs and naming; no benefit. |
| Implement memory as an external MCP server only | Loses native scoping, injection, and session integration. |

## References

- [ADR 0011](0011-builtin-memory-server.md), [ADR 0012](0012-memory-storage-engine.md), [ADR 0006](0006-mcp-and-code-mode.md), [ADR 0020](0020-code-mode-runtime-refinements.md)
- [design/memory.md](../design/memory.md), [design/mcp.md](../design/mcp.md)
