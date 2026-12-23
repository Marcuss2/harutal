# MCP integration

> **Post-v1 (not implemented in v1):** MCP (stdio and Streamable HTTP), OAuth, MRTR/elicitation, resources/prompts, subscriptions, caching, and the built-in memory MCP server are deferred by [ADR 0017](../adr/0017-v1-bootstrap-scope.md). OAuth is required post-v1. Client registration uses CIMD (one project-hosted static public HTTPS metadata document shared by all installs) and pre-registration; DCR is not implemented. Tasks, Sampling, Roots, Logging, Server Cards, Skills over MCP, and DCR are out of scope. This document is the target design for accepted [ADR 0006](../adr/0006-mcp-and-code-mode.md).

Implements [ADR 0006](../adr/0006-mcp-and-code-mode.md). Research: [mcp-integration.md](../research/mcp-integration.md).

## Protocol baseline

- Primary revision: **MCP `2026-07-28`** (stateless, `server/discover`, MRTR, `subscriptions/listen`, caching hints).
- Legacy floor: **`2025-11-25`** (`initialize` handshake). Detect era per server/origin and cache it. `2024-11-05` HTTP+SSE is out of scope.
- First MCP implementation covers tools, resources, prompts, `subscriptions/listen`, caching, MRTR, and elicitation. Not implemented: Tasks, Sampling, Roots, Logging, Server Cards, Skills over MCP, and Dynamic Client Registration. Decline server-initiated sampling.
- Client: official `rmcp` 3.16.x behind `harutal-mcp`'s own types/traits, `default-features = false`, with client, child-process, Streamable HTTP, OAuth, and elicitation features. Configure the cache so errors do not silently serve stale data.
- `server/discover` returns `supportedVersions`, `capabilities`, `instructions`, and caching hints. A missing required field is a `-32602` error. Absent `resultType` from older servers means `complete`.
- Statelessness: no `Mcp-Session-Id`; cross-call state is an explicit handle passed as a tool argument.

## Transports

| | stdio | Streamable HTTP |
|---|---|---|
| Wire | Newline-delimited JSON-RPC over child stdin/stdout; stderr is logging | One endpoint; each request is a POST; response is JSON or request-scoped SSE |
| Required headers | None | `MCP-Protocol-Version`, `Mcp-Method`, `Mcp-Name` (for `tools/call`, `resources/read`, `prompts/get`), `Accept: application/json, text/event-stream` |
| Cancellation | `notifications/cancelled` with request id | Close the SSE response stream |
| Shutdown | Close stdin, wait, SIGTERM, SIGKILL process group | Drop request; reopen subscription stream |
| Security | Client/server share one trust domain; transport is not a sandbox | Server validates Origin; prefer loopback for local; authenticate; host enforces SSRF policy |

- stdio servers are ordinary OS processes that run under Harutal's OS sandbox, with only configured env/credential values (no host env). If no sandbox is available, fail closed: do not start the server and report state `failed` with reason `sandbox_unavailable`.
- Streamable HTTP URLs are subject to network policy and SSRF checks (HTTPS except loopback; block private/link-local/metadata; validate redirects).

## Server lifecycle

One supervisor per configured server:

```text
disabled → starting → discovering → ready → backoff → failed
                                      └──── auth_required
```

- Connect lazily on first use or explicit enable. State and last error are GUI-visible events.
- A stdio server whose OS sandbox is unavailable fails closed with `failed` / `sandbox_unavailable`; it is never spawned unconfined.
- Startup: spawn/connect, then `server/discover` with a timeout (10 s default). On a modern result choose a mutually supported version; on a non-modern error/timeout fall back to legacy `initialize`. Cache the era per server.
- Shutdown: close stdin, wait briefly, SIGTERM, SIGKILL the process group (Windows: Job Object); use `process-wrap`-style supervision.
- Crash/reconnect: exponential backoff with jitter and a retry cap (default 500 ms → 30 s, 10 attempts). In-flight requests fail; retry only tools explicitly marked retry-safe, never based on untrusted `idempotentHint`. Re-open subscriptions after restart.
- Streamable HTTP: handle 401 (OAuth), 403 `insufficient_scope`, 400 `HeaderMismatch` (refresh tools), 400 `UnsupportedProtocolVersion` (switch version), 404 with JSON-RPC `-32601`, 429/5xx (bounded backoff honoring `Retry-After`). Per-server concurrency cap (4–8 default).
- Subscriptions: one `subscriptions/listen` per server with the relevant filter; verify the acknowledged filter; demultiplex on `io.modelcontextprotocol/subscriptionId`; on notification invalidate cache, refresh the list, recompute definition hashes, and re-prompt on changed definitions. Ignore SSE keep-alives.

## Built-in memory server

The built-in `memory` server is an in-process MCP server adapter over `harutal-memory` ([memory.md](memory.md), [ADR 0011](../adr/0011-builtin-memory-server.md)). It has no child process, stdio/HTTP transport, or network. Canonical ids are `mcp__memory__*` and code bindings are `tools.mcp.memory.*`; tools are `write`, `search`, `get`, `update`, `forget`, and `stats`. Its lifecycle follows the session's effective memory mode (`off` removes it from the catalog). Definitions are built-in and pinned; writes and deletes still follow policy, and `forget` is approval-gated for project/shared scopes. It never auto-injects resources; pinned-memory injection is host-controlled and placed in the user/input channel, never system instructions.

## Tools, resources, prompts

- **Tools:** `tools/list` (paginated, cacheable, deterministic order SHOULD), `tools/call`. Names 1–128 chars `[A-Za-z0-9_.-]`, case-sensitive, unique per server. Use `structuredContent` as the typed result when present; validate against `outputSchema` and warn on mismatch. Tool execution errors are `isError: true` results (catchable binding errors); protocol errors are distinct typed errors.
- **Annotations:** `readOnlyHint`, `destructiveHint`, `idempotentHint`, `openWorldHint`, `title`. Defaults are conservative (`destructiveHint` true, `openWorldHint` true). Treat annotations as untrusted display/filter hints; they never set or lower permission, and `readOnlyHint` never auto-approves.
- **Per-tool permissions:** each tool has a user-controlled permission `allow`, `ask`, or `deny`, inherited from the server default (`ask` by default). New or changed definition hashes require re-approval; `deny` wins. A server trust toggle is only a convenience for bulk-setting permissions and never overrides an explicit per-tool deny or host policy.
- **Resources:** `resources/list`, `resources/templates/list`, `resources/read`; expose through `tools.mcp.resources.list/read` with an allowlisted URI scheme per server; never auto-inject into context.
- **Prompts:** `prompts/list`, `prompts/get`; surface as GUI actions, not autonomous model tools.
- **MRTR/elicitation:** servers may answer `tools/call`, `prompts/get`, `resources/read` with `resultType: "input_required"`, `inputRequests`, and opaque `requestState`. The host broker drives the loop with a new JSON-RPC id per round (cap 10), shows form/URL elicitation in the GUI, and treats `requestState` as attacker-controlled. URL elicitation opens the system browser, never a webview; form mode never asks for secrets.
- **Caching:** respect `ttlMs` and `cacheScope`; partition `private` by auth context; never cache MRTR retries. Pagination: treat cursors as opaque, cap pages (64), invalid cursor → discard cache.
- **Progress:** forward `notifications/progress` to GUI activity; do not put progress in model context.

## Code-mode projection

Two layers:

1. **Authority broker (always present):**
   - `tools.mcp.servers()` — server names, status, tool counts.
   - `tools.mcp.search({ query, server?, limit? })` — search names/descriptions across enabled servers.
   - `tools.mcp.describe({ server, tool })` — live descriptor (input/output schema, annotations, definition hash).
   - `tools.mcp.call({ server, tool, args })` — validate, authorize, execute, normalize.
   - `tools.mcp.resources.list/read` — allowlisted resources.
2. **Ergonomics (advisory):** deterministic typed stubs and an index generated from the current catalog for enabled/allowlisted tools. Stubs are regenerated when the catalog changes; the host never trusts them. The SDK includes stubs only for allowlisted or recently used tools.

### Naming

- Canonical tool id: `mcp__<server>__<tool>` (server name `[A-Za-z0-9_-]{1,32}`, unique in scope).
- Code binding: `tools.mcp.<server>.<binding>` where `<binding>` is the raw tool name iff it is a safe Python identifier and not a reserved binding name (`call`, `search`, `describe`, `servers`, `resources`, `prompts`, `tasks`). Otherwise emit a subscript with the raw string: `tools["mcp"]["github"]["create-issue"](...)`. Do not mangle names; raw names are the MCP contract.
- A server whose config name is not a safe identifier uses `tools.mcp["my-server"].<binding>`.
- A tool whose name collides with a reserved binding is reachable through `tools.mcp.call`.
- Every descriptor carries the canonical id; the host logs the real tool regardless of code spelling.

### Definition pinning

- Hash each tool definition: name, description, inputSchema, outputSchema, annotations, title.
- The GUI shows the hash and description with an untrusted marker. A changed hash invalidates standing approvals for that tool and requires re-approval (rug-pull defense).
- Pin server versions/install commands; show exact command, args, cwd, and env names (not values) in the consent dialog.

## Auth and secrets

- Host holds all credentials; the code runtime has no network and never sees tokens.
- OAuth 2.1 for Streamable HTTP where required, with PRM/RFC 8707/RFC 9207 and `OAuthAddressPolicy` SSRF checks. Client registration uses pre-registered clients and CIMD: Harutal hosts one static public HTTPS metadata document shared by all installs (no per-user secret; exact `client_id` URL, `client_name`, and exact `redirect_uris`; ~5 KiB recommended; exact redirect URI match). Dynamic Client Registration is not implemented; revisit only if CIMD proves insufficient. Tokens are stored in the OS credential store, keyed by issuer/server.
- Never pass a token issued for one server to another server (no token passthrough/confused deputy).
- stdio env values use `credential:<name>` or `env:<VAR>` references, resolved host-side; redact resolved values from diagnostics and tool results.
- Custom headers may contain secrets; mark and mask them. Warn on raw key-looking values.

## Timeouts, cancellation, retries

| Operation | Default |
|---|---|
| stdio spawn + `server/discover` | 10 s |
| Single list page / describe | 15 s |
| Tool call | 60 s per server/tool, hard max 600 s |
| MRTR rounds | 10 |
| Approval/elicitation wait | Separate user-configurable budget; pauses program clock |

- Cancellation propagates: stdio `notifications/cancelled`; HTTP close SSE stream; ignore late responses; settle pending bindings as `MCP_CANCELLED`.
- Do not trust servers to stop promptly; the host stops waiting. The GUI **Stop** action triggers this cancellation for every in-flight MCP request and MRTR/elicitation wait; a stdio server that ignores cancellation may be terminated per policy.
- Retry only on transport failure before any response and only for explicitly retry-safe tools. Never auto-retry non-idempotent calls.
- Cap result bytes; validate inputs against `inputSchema` before dispatch and outputs against `outputSchema` (warn on mismatch). Bound schema size/depth; local `$ref` only; reject invalid `x-mcp-header` tools.

## Security

- All server strings (instructions, descriptions, schemas, annotations, results) are untrusted data; never system instructions.
- Default MCP tools use `ask`. Users set per-tool `allow`, `ask`, or `deny` (inheriting the server default); changed definitions require re-approval. Only explicit user permission grants lower `ask`. `readOnlyHint` alone never auto-approves.
- Server `instructions` are exposed as data via `mcp.describe`/`mcp.servers`; never injected into the system prompt.
- stdio servers run under the OS sandbox; if none is available the server fails closed. Per-server env allowlist; network follows the agent's network level (`none` by default), and per-server policy may only narrow it.
- Remote MCP URLs obey network policy/SSRF checks; URL elicitation opens the system browser; form elicitation cannot ask for secrets.
- Cross-server data flow is policy-evaluated per call and visible in the GUI; open-world tools may require approval.
- Small server roster warning; one server cannot auto-approve another's tools.

## Session events

- `mcp/server-status` (state, last error, backend/version), `mcp/catalog-changed` (server, tool count, hash), `mcp/definition-changed` (server, tool, old/new hash), `approval/requested`/`approval/decided`, and normal `tool/call`/`tool/result` events. Diagnostics never contain resolved secrets.
- GUI shows server cards with state, last error, reconnect action, tool/resource lists, definitions and hashes, annotations, a server-default permission control, and per-tool Allow/Ask/Deny controls. A server trust toggle, if shown, only bulk-sets permissions.

## Tests

- Era detection (modern `server/discover`, legacy `initialize` fallback).
- Tool list pagination, caching hints, invalid cursor.
- MRTR rounds (form + URL elicitation), round cap, cancellation.
- stdio crash/reconnect, HTTP 401/403/400/404/429/5xx.
- Definition hash change invalidates approval.
- SSRF address policy, redirect validation, loopback rules.
- Projection naming: raw names, reserved words, non-identifier server names, collisions.
- Result validation against `outputSchema`, oversized schema/result caps.
- No secrets in logs/results; env allowlist.
- Per-tool permissions: inherit server default, allow/ask/deny, deny wins, definition-hash change re-approval, server bulk-set does not override explicit denies, annotations never approve.
- CIMD metadata document validation and pre-registered client registration; no DCR.
- stdio fail-closed when the OS sandbox is unavailable.
