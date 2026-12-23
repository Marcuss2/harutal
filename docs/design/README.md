# Design specifications

Concrete behavior and schemas. If a behavior is not specified here (or in an accepted ADR), it is not ready to implement. [ADR 0017](../adr/0017-v1-bootstrap-scope.md) controls what is v1; files marked **Post-v1** are target designs, not v1 deliverables.

## V1 specifications

| Spec | Covers |
|---|---|
| [sessions.md](sessions.md) | Event envelope, v1 event types, append-only log, image blobs, runtime reset events, projections, compaction shadowing, recovery |
| [tools.md](tools.md) | Tool descriptors, generated keyword-argument SDK, code-mode runtime, limits, v1 policy/approvals, built-in tools |
| [llm.md](llm.md) | Canonical LLM types, own Chat Completions/Responses wire crate, streaming, reasoning replay, image parts, discovery, retries |
| [skills-and-config.md](skills-and-config.md) | XDG layout, v1 config schema, provenance, credential fallback, image limits, `AGENTS.md` instructions (skills are post-v1) |
| [agent-runtime.md](agent-runtime.md) | Default agent loop, Stop/cancellation, runtime reset notices, v1 block-range and complete compaction, image token accounting |
| [gui.md](gui.md) | Minimal egui layout, timeline, composer with image attachments/Stop, approvals, settings, states |
| [security.md](security.md) | V1 trust model, permission modes, path policy, image attachment safety, credential fallback, shell approvals, redaction |

## Post-v1 specifications (not in v1)

| Spec | Covers |
|---|---|
| [plugins.md](plugins.md) | Agent Plugins 1.1 packages, `.agents/plugins`, hooks, approvals, sandbox and audit |
| [mcp.md](mcp.md) | MCP transports, lifecycle, tool projection, security, OAuth (deferred) |
| [memory.md](memory.md) | Built-in memory tools: storage, scopes, native code-mode tool surface, injection, compaction, security |
