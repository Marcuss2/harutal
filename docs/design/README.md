# Design specifications

Concrete behavior and schemas. If a behavior is not specified here (or in an accepted ADR), it is not ready to implement.

| Spec | Covers |
|---|---|
| [sessions.md](sessions.md) | Event envelope, event types, append-only log, projections, compaction shadowing, recovery |
| [tools.md](tools.md) | Tool descriptors, generated SDK, code-mode bindings, limits, policy, built-in tools |
| [llm.md](llm.md) | Canonical LLM types, Chat Completions/Responses adapters, streaming, replay, discovery |
| [skills-and-config.md](skills-and-config.md) | XDG home/config/data/state/cache layout, config schema, precedence, credentials, skills, `AGENTS.md` |
| [plugins.md](plugins.md) | Agent Plugins 1.1 packages, `.agents/plugins`, hooks, approvals, sandbox and audit |
| [agent-runtime.md](agent-runtime.md) | Agent loop, named agents, RLM, teammates, task board, compaction |
| [mcp.md](mcp.md) | MCP transports, lifecycle, tool projection, security |
| [memory.md](memory.md) | Built-in memory server: storage, scopes, tools, injection, compaction, security |
| [gui.md](gui.md) | Views, settings forms, approvals, streaming, accessibility |
| [security.md](security.md) | Threat model, permission modes, sandbox, secrets, audit |
