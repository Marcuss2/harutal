# ADR-0006: MCP integration and code-mode projection

- **Status:** Proposed

> **Post-v1 (ADR 0017):** MCP is not implemented in v1. Remote Streamable HTTP/HTTPS and OAuth 2.1 are required later, not v1; CIMD vs pre-registration vs deprecated DCR fallback remains a future decision.
- **Date:** 2026-12-21
- **Deciders:** Harutal maintainers
- **Supersedes:** none

## Context

Harutal supports MCP servers in code mode. Servers may be local stdio processes or remote Streamable HTTP services; their tools, resources, prompts, and metadata are untrusted. The model must be able to discover and call them without loading every schema into context, and every call must pass through Harutal's policy/approval/logging pipeline. Research: [mcp-integration.md](../research/mcp-integration.md).

## Decision

- **Protocol baseline:** MCP `2026-07-28` (stateless, `server/discover`, MRTR, `subscriptions/listen`, caching) with dual-era fallback to `2025-11-25`. Do not implement deprecated Sampling, Roots, Logging, or Dynamic Client Registration. `2024-11-05` HTTP+SSE is out of scope.
- **Client:** official `rmcp` 3.16.x behind `harutal-mcp`'s own types/traits, `default-features = false`, with client, child-process, Streamable HTTP, OAuth, and elicitation features. Configure caching so errors do not silently serve stale data.
- **Projection:** hybrid. Generic broker bindings `tools.mcp.servers/search/describe/call` (and `resources.list/read`) are the authority and always work. Deterministic typed stubs and an index are advisory ergonomics for enabled/allowlisted tools. The host re-validates and re-authorizes every call against the live descriptor.
- **Naming:** canonical `mcp__<server>__<tool>`; binding `tools.mcp.<server>.<tool>` with subscript fallback for non-identifiers/reserved words. No lossy name mangling.
- **Lifecycle:** one supervisor per server with states `disabled → starting → discovering → ready → backoff → failed/auth_required`. Connect lazily or on enable; bounded startup/list/tool timeouts; exponential backoff with jitter; cancellation propagated to in-flight requests; one `subscriptions/listen` stream per server; definition hashes pinned and re-approved on change.
- **Security:** all server strings/annotations are untrusted; annotations never auto-approve; default MCP tools require approval unless the user trusts the server/tool; stdio servers get only configured env/credential values and run under the OS sandbox where available; HTTP URLs obey network policy and SSRF protections; URL elicitation opens the system browser, never a webview; OAuth tokens stay in the host credential store.
- **Resources and prompts:** resources are read through host-mediated helpers with allowlisted URI schemes; prompts surface as GUI actions, not autonomous model tools. MRTR/elicitation is host-driven with a round cap (default 10) and explicit user consent.
- **No model access to server instructions as system text:** server instructions are exposed as data on demand, never injected into the system prompt.

## Consequences

- Large MCP catalogs do not bloat the model context; the model can search, describe, and call.
- A server cannot gain authority from a `readOnlyHint`; trust is a user decision.
- Changing a tool definition invalidates its approval; the GUI shows the diff and asks again.
- `harutal-mcp` isolates the SDK choice; swapping to `rust-mcp-sdk` remains possible.
- stdio MCP servers are ordinary child processes; sandboxing them is best-effort and user-visible. They are never treated as trusted.

## Alternatives considered

| Alternative | Why not chosen |
|---|---|
| Generated typed bindings only | A large or changing catalog cannot fit in context; new tools require regeneration. The generic broker is the reliable fallback. |
| Generic proxy only | Poor ergonomics for the model; typed stubs improve first-call success while remaining advisory. |
| Auto-approve read-only tools | Annotations are attacker-controlled and can be stale; default approval is safer. |
| Sampling/roots support | Deprecated in the target revision and expands authority. |
| 2024-11-05 HTTP+SSE | Deprecated and unsupported by the official Rust SDK. |

## References

- [MCP 2026-07-28 changelog](https://modelcontextprotocol.io/specification/2026-07-28/changelog) — accessed 2026-12-21
- [MCP client best practices](https://modelcontextprotocol.io/docs/2026-07-28/develop/clients/client-best-practices) — accessed 2026-12-21
- [MCP security best practices](https://modelcontextprotocol.io/docs/2026-07-28/tutorials/security/security_best_practices) — accessed 2026-12-21
- [Official Rust SDK (`rmcp`)](https://github.com/modelcontextprotocol/rust-sdk) — accessed 2026-12-21
- [MCP integration research](../research/mcp-integration.md)
