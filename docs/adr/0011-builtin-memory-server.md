# ADR-0011: Built-in local-first memory tools

- **Status:** Reopened by [ADR 0042](0042-session-memory-dict.md) (storage engine amended by [ADR 0012](0012-memory-storage-engine.md); native tool surface amended by [ADR 0022](0022-native-memory-tools.md))

> **Post-v1 (ADR 0017):** the built-in memory tools are not implemented in v1.
- **Date:** 2026-12-22
- **Deciders:** Harutal maintainers
- **Research:** [memory-server.md](../research/memory-server.md)

> **Update 2026-12-22:** The storage-engine portion of this decision (SQLite WAL + FTS5 via `rusqlite`) is amended by [ADR 0012](0012-memory-storage-engine.md), which adopts Turso Database with the native `turso` crate. The memory scope, tools, injection, compaction, security, and config decisions below still stand.
>
> **Update 2026-12-23:** The MCP exposure is amended by [ADR 0022](0022-native-memory-tools.md): built-in memory is a **native code-mode tool namespace** (`memory.*` / `tools.memory.*`), not an in-process MCP server. It has no `mcp__memory__*` ids or MCP lifecycle; scope, tools, injection, compaction, and storage decisions stand.

## Context

Harutal needs built-in memory tools so the model can preserve durable facts, preferences, decisions, and constraints across compaction and across sessions. The user requires modes `off`, `session`, `project`, and `shared` (shared memory between projects), with a per-session override, and requires that during enforced compaction the model may write memory before compacting. The memory service must work with OpenAI-compatible APIs only, code mode, the append-only session log, and MITNC-1.1; no Anthropic API/SDK and no provider-side memory.

Research compared the official MCP memory server, Mem0, Zep/Graphiti, Letta/MemGPT/MemFS, the Claude memory tool (ideas only), OpenAI/ChatGPT memory, Basic Memory, LangMem, Cognee, and SQLite FTS5/vector options. The high-recall systems are LLM-extraction pipelines with Python/Node services and external vector/graph stores; the official MCP memory server is a minimal JSONL graph without scopes, ranking, or provenance; Basic Memory is AGPL-3.0; SQLite FTS5 is the only fully offline, permissive, in-process retrieval stack that fits a Rust desktop app.

## Decision

- **Host-owned service plus native tools.** Add `harutal-memory` for storage, scope resolution, validation, redaction, search, export, deletion, and compaction hooks. Expose it as a built-in native code-mode tool namespace with canonical names `memory.write`, `memory.search`, `memory.get`, `memory.update`, `memory.forget`, and `memory.stats` and SDK bindings `tools.memory.write(...)`, etc. (ADR 0022). No MCP server, child process, stdio transport, or network. Policy, approvals, audit, and code-mode bindings are reused.
- **Storage (amended by [ADR 0012](0012-memory-storage-engine.md)).** Turso Database with the native `turso` crate at `$XDG_DATA_HOME/harutal/memory/memory.db` (default `~/.local/share/harutal/memory/memory.db`; never inside the repository); tables for entries, FTS index, append-only audit events, projects, and shared scopes. Turso FTS BM25 only in v1; no embeddings or automatic LLM extraction. Model writes are atomic, deduplicated by exact hash and near-duplicate warnings, versioned, and supersede rather than overwrite. See ADR 0012 for the engine, FTS limitations, build caveat, and fallbacks.
- **Modes and scopes.** `off`, `session` (default), `project`, `shared`. Precedence: built-in default < user config < per-session override (user action, logged as `session/memory-mode`). Session scope is keyed by the root session id and inherited by teammates/RLM children; project scope is keyed by canonical project id in the user-home store; shared namespaces are attached only from user config or session override, never project config. Project/shared scopes require a trusted workspace. The model cannot choose arbitrary scope ids or change the mode.
- **Tools.** `write`, `search`, `get`, `update`, `forget`, `stats`. Default write scope is the narrowest enabled scope (session); project writes require naming the scope; shared writes require a namespace, attachment grant, and approval or standing grant. `forget` is approval-gated for project/shared. Export, import, clear-store, scope changes, and shared attachment are user/GUI actions, not model tools.
- **Injection.** Only user-pinned memory is auto-injected, bounded (default 2,000 tokens), re-rendered per request outside the compacted span, and placed in a dedicated untrusted reference-data block in the user/input channel — never system or developer instructions. Search results enter only when the model calls `search`.
- **Compaction.** Memory is outside the compacted span. Both reminder templates include a memory note when memory is enabled: save durable facts before dropping or removing content, name writable scopes, allow memory writes before compaction, forbid secrets/raw tool output/transient state, and state that a memory write does not satisfy the required block action. Under compaction enforcement, all tools—including memory reads and writes—run under normal policy with the existing per-turn caps (default 10 writes, 2,000 chars per entry, 4,000 chars total); memory writes do not satisfy the compaction requirement. Complete compaction bypasses the model and does not write memory in v1.
- **Security and privacy.** Memory is untrusted evidence, never instructions. Redaction runs at one host choke point on write, update, search snippets, injection, export, and logs. Database file permissions 0600; OS disk encryption in v1. User-initiated export to Markdown + JSONL; deletion via tombstones and purge with configurable audit retention. Scope isolation is enforced by parameterized host-bound scope sets.
- **Config and GUI.** `[memory] mode = "session"`, `pinned_budget_tokens = 2000`, `default_write_scope = "session"`, `audit_retention_days = 30`, `shared_scopes = []` (user config only). Settings are schema-defined and GUI-editable. The GUI has a memory browser, scope/provenance badges, effective-scope display, clear-store actions, and a per-session mode selector.

## Consequences

- Memory works identically across all OpenAI-compatible providers and is fully local, auditable, and replayable.
- Model-driven writes avoid extra model calls and reduce memory poisoning, but require reminders and GUI review to keep memory useful.
- Turso FTS provides offline search; semantic retrieval, background consolidation, and encryption at rest remain deferred.
- The storage engine is isolated behind an internal trait so SQLite/`rusqlite` or `redb` + `tantivy` remain fallbacks; see [ADR 0012](0012-memory-storage-engine.md).
- The built-in service adds one crate and a small native-tool surface; third-party memory MCP servers remain supported as ordinary MCP servers and are unrelated to this store.
- Every memory write/update/forget and reminder interaction is visible in the append-only session log and trajectory.

## Alternatives considered

| Alternative | Why not chosen |
|---|---|
| Reuse the official MCP memory server as the built-in store | JSONL graph with no scopes, ranking, provenance, or history; cannot satisfy session/project/shared isolation or audit. |
| Bundle Mem0, Graphiti, Cognee, or LangMem | Python/Node services, external vector/graph stores, mandatory LLM extraction calls, cost/latency, and a larger poisoning surface; none is an embeddable Rust crate. |
| Basic Memory | AGPL-3.0 is not allowed in `deny.toml` and is incompatible with MITNC-1.1 bundling; borrow file-first ideas only. |
| Markdown files as the only store | Good for portability, but weak for transactional updates, FTS ranking, provenance, and scope isolation; export to Markdown instead. |
| Automatic LLM extraction in v1 | Extra model calls, non-determinism, and memory poisoning; defer until evals show model-driven writes are insufficient. |
| Provider embeddings / vector search in v1 | Sends memory content off-device or requires a local model download; `sqlite-vec` is pre-v1. Defer as opt-in. |
| Provider-side memory | Not portable across OpenAI-compatible providers; Harutal owns its context and compaction. |
| SQLite/`rusqlite` as the v1 engine | Mature FTS5, but SQLite is C; superseded by ADR 0012's Turso decision, kept as a fallback. |

## References

- [memory-server.md](../research/memory-server.md) — accessed 2026-12-22
- [design/memory.md](../design/memory.md)
- [ADR 0007](0007-agents-rlm-teams-compaction.md), [ADR 0008](0008-security-and-sandboxing.md), [ADR 0022](0022-native-memory-tools.md)
