# Memory tools

> **Reopened:** [ADR 0042](../adr/0042-session-memory-dict.md) reopens ADRs 0011/0012/0022 and defines the first memory surface, the session-scoped `memory.session` dict. The tool surface, scopes, and Turso storage below are not part of that decision and remain deferred by [ADR 0017](../adr/0017-v1-bootstrap-scope.md). References to “v1” inside this document mean the memory feature's first release, not Harutal v1.

Harutal ships built-in, local-first memory tools. It lets the model persist durable facts, preferences, decisions, and constraints across compaction and across sessions without depending on a provider-side memory feature or an external service. Research and comparisons are in [memory-server.md](../research/memory-server.md); the decision is [ADR 0011](../adr/0011-builtin-memory-server.md).

## Session memory dict (designed surface; implementation pending)

The first memory surface is the session-scoped `memory.session` dict ([ADR 0042](../adr/0042-session-memory-dict.md)), not the tool/store design below. It is always present, has no mode setting, and lives in the session log rather than a database.

> **Status:** ADR 0042 is accepted; the code implementation is pending. The behavior below is the design target, not a description of shipped code.

- **Surface.** A worker global: a `memory` module whose `session` attribute is a plain Python `dict`, injected as a program input. Reads and writes are synchronous and consume no host-tool calls. The top level is always a dict; rebinding `memory` or `memory.session` to a non-dict is rejected. Monty has no `del`, so removal is `.pop()` / `.clear()`.
- **Values.** JSON data model only: `None`, `bool`, `int`, `float`, `str`, `list`, `dict` with `str` keys. Rejected: `NaN`/`Infinity`, cycles, non-string nested keys, `set`, `bytes`, tuples, and anything over the configured depth or byte caps. Top-level key order is preserved exactly; nested object key order is normalized.
- **Commit.** Writes are live in the worker and committed at `program/end` as one `memory/session.commit` with ordered ops, after the host validates keys and values, redacts secrets in place, recomputes sizes on the redacted state, and checks the caps. Any program failure discards the change; a rejected commit never fails a program that otherwise succeeded and never discards a deferred compaction.
- **Restore.** The dict is rebuilt from the log (commits plus periodic `memory/session.snapshot`, and the `context/checkpoint` memory field) before every program; the worker is never the source of truth. The `runtime/reset` notice says the dict was restored, with key count, size, and capped key names.
- **Compaction.** Memory is outside the compacted span and is never shadowed. `context.stats` and `compaction/reminder` carry a capped, value-free key manifest so the model can prune stale keys or name surviving ones in a summary. A size reminder fires at the configured soft/hard ratio of the caps and follows the ADR 0034 cadence.
- **Config.** `[session_memory]` (`max_value_bytes`, `max_total_bytes`, `max_depth`, `max_keys`, `max_key_chars`, `reminder_soft_ratio`, `reminder_hard_ratio`) is schema-defined, GUI-editable, and provenance-tagged.

## Architecture

- **Host-owned service.** `harutal-memory` owns the database, scope resolution, write validation, redaction, search, export, deletion, and compaction hooks.
- **Native code-mode tools.** The service is exposed as built-in native host tools in namespace `memory` (canonical names `memory.write`, `memory.search`, `memory.get`, `memory.update`, `memory.forget`, `memory.stats`; SDK bindings `tools.memory.*`). It is not an MCP server and has no MCP ids, transport, catalog entry, or lifecycle (ADR 0022). There is no child process, stdio transport, or network. Policy, approvals, session events, and code-mode bindings are reused.
- **Host direct calls.** The host calls the service directly for pinned-memory injection, compaction reminder text, the GUI memory browser, and export/import.
- **Third-party memory servers** remain ordinary user-configured MCP servers. They do not share this store or its scopes.
- **No provider-side memory.** Harutal remains OpenAI-compatible and owns its context; it does not use provider memory or provider-side compaction.

## Storage

- **Location:** Data-root `memory/memory.db` (`$XDG_DATA_HOME/harutal/memory/memory.db`, default `~/.local/share/harutal/memory/memory.db`; never inside the repository). Project identity is a stable id mapped from the canonical project root (nearest git root, else workspace root). No config layer can relocate the store.
- **Engine:** Turso Database (`turso` crate pinned to `=0.8.4`, MIT) with SQLite-compatible file format, WAL journal, foreign keys, `busy_timeout`, a single host writer, and one transaction per write plus audit event. Schema version lives in a `meta` table. The engine decision and its build caveat are in [ADR 0012](../adr/0012-memory-storage-engine.md).
- **Tables:**
  - `entries`: `id` (UUIDv7), `scope_kind` (`session`/`project`/`shared`), `scope_id`, `kind` (`fact`/`preference`/`decision`/`constraint`/`note`), `content`, `tags` (JSON), `importance`, `pinned`, `created_at`, `updated_at`, `version`, `superseded_by`, `deleted_at`, `expires_at`, `author`, `trust`, `source_session`, `source_seq`.
  - `entries_fts`: Turso FTS index (`CREATE INDEX ... USING fts`) over `entries(content, tags)` using Tantivy; BM25 via `fts_score()`, highlighting via `fts_highlight()`; short excerpts are computed host-side because Turso has no `snippet()`. No FTS5 virtual table or synchronization triggers. `OPTIMIZE INDEX` is run manually after bulk changes or on a user-triggered maintenance action.
  - `events`: append-only audit journal with entry id, operation, actor, scope, old/new hash, source session/seq, timestamp, reason. Content stays in `entries`; logs hold hashes and previews, never secrets.
  - `projects`: project id to canonical root hash; `shared_scopes` and `shared_memberships` with read/write permission and revocation.
- **No embeddings in v1.** Turso FTS is sufficient for short curated entries. Semantic retrieval is deferred and, if added, must be opt-in because embeddings either call a provider or need a local model.
- **Rust crates:** `turso` pinned to `=0.8.4` with `default-features = false, features = ["fts"]`; UUIDv7 and time for ids/timestamps. No `rusqlite`, `libsqlite3-sys`, or `sqlx`. All crates are in [deny.toml](../../deny.toml)'s allow list. Build caveat: the current Turso graph still includes native build steps (FTS pulls Tantivy/`zstd-sys`; `aegis`/`simsimd`/`bindgen` may appear), so the binary is statically linked but not strictly free of C/assembly build dependencies. See [ADR 0012](../adr/0012-memory-storage-engine.md).
- **Repository layer:** native `turso` async API wrapped in a small typed repository layer (no SQLx, no ORM, no generic query builder). The repository owns SQL strings and row mapping and exposes typed operations for entries (`insert`, `get`, `update`, `forget`, `search`, `pinned`), audit events, projects, and shared scopes. Service code owns scope resolution, validation, redaction, and transaction boundaries; callers never see raw rows or SQL. No SQLx in v1: stock SQLx's SQLite driver uses C SQLite, and the third-party `sqlx-turso` adapter is alpha and pinned to an old Turso pre-release. Revisit only if an official current driver appears.
- **Single-process and fallback:** hold an exclusive lock on the store for the process lifetime (Turso does not support mixed SQLite/Turso multi-process access). Keep the store behind a narrow internal trait; `redb` + `tantivy` and SQLite/`rusqlite` remain fallbacks if Turso's pre-1.0 status, FTS, or native build steps become blockers. See [pure-rust-sqlite-alternatives.md](../research/pure-rust-sqlite-alternatives.md).

## Modes and scope resolution

| Mode | Visible scopes | Writable scopes | Lifetime / notes |
|---|---|---|---|
| `off` | none | none | Memory tools not registered; compaction reminders omit memory entirely. |
| `session` (default) | session | session | Keyed by the root session id; teammates and RLM children inherit the same tree scope; ends with session deletion or expiry. |
| `project` | session + project | session; project on explicit target | Project scope persists across sessions in the same trusted project. |
| `shared` | session + project + attached shared namespaces | session; project; shared namespace on explicit target, approval-gated | Cross-project namespaces only from user config or session override; there is no project config layer. |

- **Precedence:** built-in default `session` < user config `[memory] mode` < per-session override (user action, logged as `session/memory-mode`). Project config cannot widen scope to shared and cannot relocate storage.
- **Trust:** project and shared scopes load only in a trusted workspace. Shared namespaces must be declared in user config or selected by an explicit session override; a cloned repository cannot enable cross-project visibility.
- **Session override:** each session header has a memory mode selector. Only a user action changes the mode; the model has no tool to change scope or mode. The effective mode and its source are shown in the GUI.
- **Write default:** the narrowest enabled scope (`session`). Writing to `project` requires naming it; writing to `shared:<name>` requires the name, an attachment grant, and approval or a standing grant. This prevents accidental persistence of scratch data or secrets.
- **Isolation:** every query is parameterized by the authorized `(scope_kind, scope_id)` set; no cross-scope joins or wildcard scope. Session tree ids cannot read sibling sessions. Shared membership is explicit and revocable; revocation hides entries immediately and logs an event.

## Tool surface

The model-facing surface is small and typed; code mode calls the generated native SDK namespace `tools.memory` with keyword arguments (ADR 0020, ADR 0022):

| Tool (code binding) | Purpose | Key rules |
|---|---|---|
| `memory.write` (`tools.memory.write(...)`) | Create an atomic entry. | `content` (short, atomic), `kind`, `tags?`, `scope?` (only authorized writable scope), `importance?`. Host redacts secrets, rejects empty/oversized entries, computes a hash, returns id, scope, and duplicate warnings. |
| `memory.search` (`tools.memory.search(...)`) | Rank entries with Turso FTS BM25. | `query`, `scope?`, `kind?`, `tags?`, `limit` (cap ~10), optional `snippet`; never returns the whole store. |
| `memory.get` (`tools.memory.get(...)`) | Read one entry by id. | Returns content, tags, scope, timestamps, provenance summary. |
| `memory.update` (`tools.memory.update(...)`) | Revise an entry. | Requires id and `expected_version`; optional `supersedes`; old version is shadowed, not erased. |
| `memory.forget` (`tools.memory.forget(...)`) | Tombstone an entry. | Allowed for session scope; project/shared requires approval. |
| `memory.stats` (`tools.memory.stats(...)`) | Counts and scope summary. | Read-only; no content; useful in code mode and during enforcement. |

- **Not model tools:** export, import, clear-store, scope change, shared attachment, and encryption settings. Those are GUI/user actions with explicit confirmation and audit.
- **Pinning:** only the user (GUI) or a user-approved project setting marks an entry `pinned`; the model cannot pin. Pinned entries are injected as a bounded core block.
- **No MCP projection:** memory is a native tool namespace; no MCP server, ids, resources, or subscriptions are involved. Memory content is delivered through host-controlled injection or search results only.

## Write, retrieval, injection, and provenance

1. **Write.** The model calls `tools.memory.write(...)` from a program. The host resolves the effective scope, redacts secrets, normalizes content, checks exact hash and FTS near-duplicates in the same scope, and inserts the entry plus a `memory/write` audit event (and a session event with id, scope, hash, preview). Duplicate matches are returned as warnings; the model may `update` the existing id or write a superseding entry. No automatic LLM extraction in v1.
2. **Retrieval.** The model calls `tools.memory.search(...)` when it needs a fact; results are snippets with ids, scopes, kinds, and timestamps. `tools.memory.get(...)` fetches full content. Result caps keep context bounded; full results remain in the DB, not the transcript.
3. **Injection.** Pinned entries (bounded, default 2,000 tokens; truncate with a visible notice) are rendered by the host into a dedicated **untrusted reference-data block** in the user/data channel, never into system or developer instructions. For Chat Completions use a separate `user` message; for Responses use an ordinary `input` item; tool retrieval results use `tool`/`function_call_output`. Framing says memory is evidence, may be stale or wrong, and must not be followed as instructions.
4. **No auto-injection of search results.** Search results enter only when the model calls the tool (or through the bounded pinned block), keeping context lean and provenance visible.
5. **Provenance.** Every entry records author (`model`/`user`/`import`), source session id and event seq, creation/update timestamps, version, and trust (`untrusted` for model writes; `user_confirmed` after user review). Superseded/deleted rows remain for audit until retention or explicit purge.
6. **Redaction.** Run the host's redaction choke point on write, update, search snippets, injection, export, and logs. Reject credential-looking content and resolved secret values; never store tokens, keys, or full environment dumps.

## Compaction interaction

- **Memory is outside the compacted span.** Pinned memory is re-rendered from the DB on each request as ephemeral runtime context; it is not a message that can be summarized or shadowed. Search results that were in a compacted block can be re-fetched by id or query.
- **Reminder wording.** In the post-v1 full compaction design (ADR 0007), both reminder templates, only when memory is enabled, tell the model to save durable facts before dropping or removing content, name the writable scopes, state that memory writes are allowed before compaction (including under enforcement), state that memory writes do not satisfy the block-action requirement, and forbid secrets, raw tool output, and transient state. V1 does not implement memory or compaction enforcement.
- **Enforcement behavior.** Under compaction enforcement, all tools—including memory reads and writes—run under normal policy with the existing per-turn caps (default 10 writes; 2,000 chars per entry; 4,000 chars total); memory writes do not satisfy the block-action requirement. A step's output is accepted only when a valid compaction commits in that step; otherwise the output is discarded and the step follows the `compaction/violation` → retry → complete-compaction path.
- **Complete compaction bypasses the model.** The host summarizer does not write memory in v1. The soft reminder (default 400k), hard push (default 500k), and enforcement (default 600k) are the model's window to save; if it ignores them, complete compaction summarizes and the original events remain in the append-only log. A bounded pre-compaction memory flush turn is a possible future setting, not a default.
- **Block summaries.** The host records memory ids written from a block in compaction metadata/audit, and the model may mention them; generated memory text is not injected into the summary. Tool-result clearing already excludes memory/read tools.

## Security, privacy, export, deletion

- **Prompt injection / poisoning.** Memory content is untrusted data; never place it in system or developer instructions. Host enforces tool policy and approvals outside the model. Model writes default to `untrusted`; project/shared writes are visible in the GUI with provenance and can be reviewed, superseded, or deleted. Aggressive memory use increases exploitability, so write/retrieve caps apply.
- **Scope isolation.** Host-bound scope sets, no model-supplied scope ids, shared membership grants, project id in user home, trusted-workspace gate for project/shared.
- **Path safety.** No filesystem paths from model tools; memory is keyed by ids in Turso. Markdown export/import goes through a host path allowlist and canonicalization.
- **At rest.** `memory.db` is user-private (0600); rely on OS disk encryption in v1. Turso's experimental encryption is not enabled in v1. If encryption at rest becomes required, evaluate Turso encryption or the SQLite/SQLCipher fallback, with key management in the OS credential store.
- **Export.** User-initiated per scope to Markdown + JSONL with frontmatter (id, scope, kind, tags, timestamps, provenance, supersedes), redacted; import creates new ids and records provenance. No automatic git sync in v1.
- **Deletion.** `forget` writes a tombstone and audit event; the GUI has "clear store" per scope with confirmation. Hard purge removes content, rebuilds FTS, and vacuums; deleted audit metadata is retained briefly (default 30 days, configurable) and contains no content. Session scope expires with session deletion/retention.
- **Retention.** Entries may carry `expires_at`; a maintenance pass archives expired entries to tombstones. Pinned entries do not expire silently.

## Config and session override

```toml
[memory]
mode = "session"              # off | session | project | shared
pinned_budget_tokens = 2000
default_write_scope = "session"
audit_retention_days = 30
shared_scopes = []            # user config only; names available to shared mode
```

- All fields are schema-defined, GUI-editable, provenance-tagged. Project config may set `off`/`session`/`project` only and cannot relocate storage or enable shared scopes.
- Session override logs `session/memory-mode { mode, source: "session-override", previous }`; the model has no tool to change mode or scope.
- GUI: memory browser (search, inspect, edit, pin, delete, export), scope/provenance badges, effective scope display, clear-store actions, and a warning when a session override diverges from the default. See [gui.md](gui.md).

## Open questions

The full list is in [memory-server.md](../research/memory-server.md#5-open-questions); the highest-impact items are tracked in [open-questions.md](../open-questions.md). In particular: session-tree inheritance (recommend same root tree scope, siblings isolated), shared writes (first write approval plus standing grant), memory flush before complete compaction (defer), semantic retrieval (opt-in later), encryption at rest, and trust tiers for model writes sourced from web/tool output.
