# Design specifications

Concrete behavior and schemas. If a behavior is not specified here (or in an accepted ADR), it is not ready to implement. [ADR 0017](../adr/0017-v1-bootstrap-scope.md) controls what is v1; files marked **Post-v1** are target designs, not v1 deliverables.

## V1 specifications

| Spec | Covers |
|---|---|
| [sessions.md](sessions.md) | Event envelope, v1 event types, append-only log, image blobs, block/completed and block footers, response chain events, runtime reset events, projections, tail-only reminders, compaction shadowing and violations, recovery |
| [tools.md](tools.md) | Tool descriptors, generated keyword-argument SDK, code-mode runtime, limits, v1 policy/approvals, built-in tools including block footers and `context.recall` |
| [llm.md](llm.md) | Canonical LLM types, own Chat Completions/Responses wire crate, stateless vs stateful Responses chains, streaming, block-scoped reasoning replay, image parts, 1M baseline discovery, retries |
| [skills-and-config.md](skills-and-config.md) | XDG layout, v1 config schema (compaction ratios, `response_state`, 1M context baseline), provenance, credential fallback, image limits, `AGENTS.md` instructions (skills are post-v1) |
| [agent-runtime.md](agent-runtime.md) | Default agent loop, Stop/cancellation, runtime reset notices, block-aware SelfCompact (footers, rubric, recall, soft/hard/enforcement tiers, 1M ratios), complete compaction fallback, image token accounting |
| [gui.md](gui.md) | Minimal egui layout, timeline, composer with image attachments/Stop, approvals, settings (including `response_state` and compaction tiers), states |
| [security.md](security.md) | V1 trust model, permission modes, path policy, image attachment safety, credential fallback, opt-in stateful Responses retention caveat, shell approvals, redaction |

## Post-v1 specifications (not in v1)

| Spec | Covers |
|---|---|
| [plugins.md](plugins.md) | Agent Plugins 1.1 packages, `.agents/plugins`, hooks, approvals, sandbox and audit |
| [mcp.md](mcp.md) | MCP transports, lifecycle, tool projection, security, OAuth (deferred) |
| [memory.md](memory.md) | Built-in memory tools: storage, scopes, native code-mode tool surface, injection, compaction, security |
