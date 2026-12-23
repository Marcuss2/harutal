# Design specifications

Concrete behavior and schemas. If a behavior is not specified here (or in an accepted ADR), it is not ready to implement. [ADR 0017](../adr/0017-v1-bootstrap-scope.md) controls what is v1; files marked **Post-v1** are target designs, not v1 deliverables.

## V1 specifications

| Spec | Covers |
|---|---|
| [sessions.md](sessions.md) | Event envelope, v1 event types, append-only log, image blobs, projections, compaction shadowing, recovery |
| [tools.md](tools.md) | Tool descriptors, generated SDK, code-mode runtime, limits, v1 policy/approvals, built-in tools |
| [llm.md](llm.md) | Canonical LLM types, Chat Completions/Responses adapters, streaming, reasoning replay, image parts, discovery, retries |
| [skills-and-config.md](skills-and-config.md) | XDG layout, v1 config schema, provenance, credentials, image limits, `AGENTS.md` instructions (skills are post-v1) |
| [agent-runtime.md](agent-runtime.md) | Default agent loop, Stop/cancellation, v1 block-range and complete compaction, image token accounting |
| [gui.md](gui.md) | Minimal egui layout, timeline, composer with image attachments/Stop, approvals, settings, states |
| [security.md](security.md) | V1 trust model, permission modes, path policy, image attachment safety, shell approvals, credentials/redaction |

## Post-v1 specifications (not in v1)

| Spec | Covers |
|---|---|
| [plugins.md](plugins.md) | Agent Plugins 1.1 packages, `.agents/plugins`, hooks, approvals, sandbox and audit |
| [mcp.md](mcp.md) | MCP transports, lifecycle, tool projection, security, OAuth (deferred) |
| [memory.md](memory.md) | Built-in memory server: storage, scopes, tools, injection, compaction, security |
