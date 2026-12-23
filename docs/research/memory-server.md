# Built-in memory server: designs, comparison, and recommendation

> **Update 2026-12-22:** The storage-engine recommendation in this note (SQLite WAL + FTS5) was superseded by [ADR 0012](../adr/0012-memory-storage-engine.md), which adopts Turso Database with the native `turso` crate. The memory-server design, scopes, tools, and comparisons remain the basis for ADR 0011. See [pure-rust-sqlite-alternatives.md](pure-rust-sqlite-alternatives.md). **Path update (2026-12-22):** ADR 0005 moves the store to `$XDG_DATA_HOME/harutal/memory/memory.db` (default `~/.local/share/harutal/memory/memory.db`); memory content and session records are in the Data root.

> **Memory-surface update (2026-12-23):** [ADR 0022](../adr/0022-native-memory-tools.md) makes built-in memory native code-mode tools (`memory.*`, `tools.memory.*`), not an MCP server. The storage, scope, retrieval, and safety research below still applies.

- **Date:** 2026-12-22
- **Status:** Research note. Feeds [open-questions.md](../open-questions.md) #20 and #23–30, [ADR 0007](../adr/0007-agents-rlm-teams-compaction.md), [design/agent-runtime.md](../design/agent-runtime.md), [design/sessions.md](../design/sessions.md), [design/skills-and-config.md](../design/skills-and-config.md), and [design/gui.md](../design/gui.md).
- **Scope:** A built-in memory server for Harutal with modes `off`, `session`, `project`, and `shared`; per-session override; memory writes before enforced compaction. Compares the official MCP memory server, Mem0, Zep/Graphiti, Letta/MemGPT/MemFS, the Claude memory tool (ideas only; Anthropic API/SDK is not supported), OpenAI/ChatGPT memory, Basic Memory, LangMem, Cognee, and local-first SQLite FTS5/vector options.
- **Access date:** All web sources were retrieved on **2026-12-22**. Source URLs and archive copies are listed in [Sources](#sources); archived copies were used where the live vendor page blocked automated fetching (OpenAI Help Center).
- **Method:** Primary sources only: vendor documentation, repository READMEs and source/build files, license files, crates.io metadata, and papers. Web content was treated as data. License conclusions compare against [deny.toml](../../deny.toml) and MITNC-1.0 (MIT plus an Anthropic exclusion; permissive for non-excluded parties).

## 1. Key findings

1. **The official MCP memory server is a minimal baseline, not a memory design.** It is one JSONL knowledge graph of entities, relations, and atomic string observations, served over MCP with nine CRUD/search tools and one resource. It has atomic whole-file saves and a cross-process lock, but no ranking, scope model, conflict handling, provenance, encryption, or automatic retention. It is Apache-2.0 (transitioning from MIT) and easy to reimplement in Rust. [MCP memory server][mcp-memory] [MCP license][mcp-license]
2. **The high-recall systems are LLM-extraction pipelines, not embedded stores.** Mem0, Zep/Graphiti, Cognee, and LangMem all extract or consolidate facts with an LLM, require vector/graph storage, and are Python/Node services. Their recall and consolidation are attractive, but they add model calls, non-determinism, network/cost, and a large memory-poisoning surface. None is a Rust crate to link into the desktop app. [Mem0 docs][mem0-how] [Graphiti][graphiti] [Cognee docs][cognee] [LangMem concepts][langmem-guide]
3. **Mem0 Open Source is not a local-first store by default.** The library defaults to OpenAI `gpt-5-mini` plus `text-embedding-3-small`, a local Qdrant path, and SQLite history; it calls the model on every `add`. Its graph memory is Platform-only; OSS retrieval has no graph memory. [Mem0 OSS docs][mem0-oss] [Mem0 docs][mem0-how]
4. **Graphiti/Zep has the best temporal/provenance model but the heaviest stack.** Facts are graph edges with validity windows; contradictions invalidate rather than delete; episodes are the source of truth for derived facts; retrieval fuses semantic, BM25, and graph traversal. Graphiti requires a graph database (Neo4j, FalkorDB, Neptune, or embedded Relate) plus an LLM and embedder; its reference MCP server explicitly has no auth, authorization, or prompt-injection protection. [Graphiti][graphiti] [Zep graph docs][zep-graph]
5. **Letta contributes the clearest tier vocabulary.** MemGPT's original design framed this as virtual context management: paging between fast and slow memory tiers with interrupts. Letta now adds always-in-context memory blocks, on-demand searchable archival memory, and git-backed MemFS files; root memory files load every turn while directories stay lazy; every edit is a git commit; background "dreaming" consolidates after a number of steps or when the context window is compacted. [MemGPT paper][memgpt] [Letta memory blocks][letta-blocks] [Letta archival memory][letta-archival] [Letta MemFS][letta-memfs] [Letta dreaming][letta-memory]
6. **The Claude memory tool is a good client-side contract, not an API to depend on.** The model requests file operations (`view`, `create`, `str_replace`, `insert`, `delete`, `rename`) under `/memories`; the client executes them against storage it controls and must enforce path-traversal protection, sensitive-data stripping, size caps, and expiration. It is explicitly designed to pair with compaction so memory preserves what must survive summarization. [Claude memory tool][claude-memory]
7. **ChatGPT memory demonstrates the two-tier scope model users expect.** "Reference saved memories" are always considered (like auto-maintained custom instructions, with the model updating/combining/removing them); "Reference chat history" is a separate toggle that uses past chats; projects add project-scoped memory and instructions. Deletion is per-memory and does not erase mentions in past chats, and deleted saved memories may be logged for up to 30 days. [ChatGPT memory FAQ][openai-memory] [ChatGPT Projects][openai-projects]
8. **Basic Memory has the right file-first ergonomics but the wrong license for bundling.** It parses Markdown into entities/observations/relations with a SQLite index, a file watcher, checksum-guarded MCP writes, and project routing — but it is AGPL-3.0, which is not in [deny.toml](../../deny.toml)'s allow list and is not compatible with embedding in MITNC-1.0. Ideas only. [Basic Memory][basic-memory] [Basic Memory technical info][basic-tech] [Basic Memory MCP tools][basic-tools] [Basic Memory license][basic-license]
9. **SQLite FTS5 is the only fully offline, in-process, permissively licensed retrieval primitive that fits Harutal.** SQLite is public domain; `rusqlite` is MIT and its bundled build compiles SQLite with `SQLITE_ENABLE_FTS5`; FTS5 provides BM25 ranking, snippets, tokenizers, and external-content/contentless tables. `sqlite-vec` is MIT/Apache-2.0 but still pre-v1 (0.1.10-alpha.4) and performs brute-force KNN; semantic search should be optional. [SQLite FTS5][fts5] [SQLite copyright][sqlite-copyright] [rusqlite][rusqlite] [sqlite-vec][sqlite-vec]
10. **Model-driven writes should be the v1 write path; automatic extraction should be deferred.** Deterministic, auditable, local writes avoid extra model calls and reduce the poisoning surface; the poisoning study reports that agents that write and retrieve more aggressively are more exploitable, and existing prompt-injection defenses do not cover memory poisoning. Dedup can be exact-hash plus near-duplicate search; superseding should shadow old versions, not overwrite them. [memory poisoning study][poisoning] [Zep memory security][zep-security]
11. **Memory must be evidence, never instructions.** Zep's security guidance is the clearest: retrieved memory is untrusted data, must not enter system/developer instructions, and tool permissions must be enforced outside the model. For OpenAI APIs, preloaded context goes in an ordinary `user`/`input` message and retrieval results in `function_call_output`/`tool` messages. [Zep memory security][zep-security]
12. **Compaction and memory are complementary, and enforcement must allow memory writes.** The host already re-renders runtime context per request; memory should be injected outside the compacted span so compaction cannot lose it. Under hard-push enforcement, the model may write memory before compacting, but a memory write does not satisfy the required `context.compact` block action. [agent-runtime.md](../design/agent-runtime.md) [sessions.md](../design/sessions.md) [Claude memory tool][claude-memory]

## 2. Comparison

All links accessed 2026-12-22. "Rust" means implementable in-process in a Rust desktop app without an external service; "Fit" means fit with MCP and Harutal's code-mode-only tool model.

### 2.1 Storage, scope, write, retrieval, conflict, provenance

| System | Storage model | Scope model | Write path | Retrieval / injection | Conflict, dedup, consolidation | Provenance / audit |
|---|---|---|---|---|---|---|
| **MCP memory server** | One JSONL file; entities, directed relations, string observations; atomic temp+rename, lock file, optional size/count caps. [MCP memory server][mcp-memory] | One graph per file; no built-in user/session/project scopes. | Model MCP tool calls (`create_entities`, `add_observations`, `create_relations`, deletes). [MCP memory server][mcp-memory] | `search_nodes` over names/types/observations; `open_nodes`; `read_graph`; resource `memory://knowledge-graph`. [MCP memory server][mcp-memory] | Exact string/relation dedup; existing entities ignored; no semantic dedup or consolidation. [MCP memory server][mcp-memory] | None beyond stored entities/observations; no source session or history. |
| **Mem0** | SQL facts + vector store + entity store; OSS defaults local Qdrant and SQLite history; server uses Postgres/pgvector. [Mem0 OSS docs][mem0-oss] [Mem0 docs][mem0-how] | `user_id`, `agent_id`, `app_id`, `run_id`, metadata filters; Platform adds entity-scoped memory and graph. [Mem0 docs][mem0-how] [Mem0 add][mem0-add] | LLM extraction on `add` (default `infer=True`); raw storage with `infer=False`; explicit update/delete. [Mem0 add][mem0-add] [Mem0 update][mem0-update] | Hybrid semantic/keyword/entity/temporal on Platform; OSS vector + optional reranker, no graph. [Mem0 docs][mem0-how] | Additive extraction with dedup; does not silently rewrite; explicit update/delete; expiry date. [Mem0 docs][mem0-how] [Mem0 add][mem0-add] [Mem0 delete][mem0-delete] | History API records input messages, `old_memory`, `new_memory`, event ADD/UPDATE/DELETE. [Mem0 history][mem0-history] |
| **Zep / Graphiti** | Temporal graph DB: entities, fact edges with validity windows, episodes, custom types; requires graph DB + LLM + embedder. [Graphiti][graphiti] [Zep graph docs][zep-graph] | `group_id` in Graphiti; Zep user graph per user, threads, shared graphs by `graph_uuid`. [Graphiti][graphiti] [Zep graph docs][zep-graph] [Zep agent memory][zep-agent] | Episode ingestion; LLM extracts entities/facts and invalidates contradictions. [Graphiti][graphiti] | Hybrid semantic + BM25 + graph traversal; Zep `thread.get_context` returns a Context Block. [Graphiti][graphiti] [Zep agent memory][zep-agent] | Automatic fact invalidation with temporal history; dedupe support in Graphiti; episodes preserved. [Graphiti][graphiti] [Zep concepts][zep-concepts] | Episodes are source-of-truth provenance for derived facts; every node lists episode UUIDs; audit/API logs in Zep. [Zep graph docs][zep-graph] [Zep concepts][zep-concepts] |
| **Letta / MemGPT / MemFS** | Memory blocks in prompt; archival passages in vector DB; git-backed Markdown files (MemFS) with frontmatter; conversation history DB. [Letta memory blocks][letta-blocks] [Letta archival memory][letta-archival] [Letta MemFS][letta-memfs] | Per-agent MemFS; legacy shared blocks; cloud shared memory repositories. [Letta shared memory][letta-shared] [Letta MemFS][letta-memfs] | Agent memory tools (`memory_insert/replace/rethink`, `archival_memory_insert`); file edits in MemFS; background dreaming. [Letta context hierarchy][letta-context] [Letta dreaming][letta-memory] | Blocks always in context; archival searched on demand; root MemFS files always in system prompt, directories lazy; optional search mod. [Letta memory blocks][letta-blocks] [Letta MemFS][letta-memfs] | Agent-managed rewriting; archival agent-immutable (insert/search only); dreaming consolidates; git history for memory edits. [Letta archival memory][letta-archival] [Letta dreaming][letta-memory] | Git commit history/diffs; background reviews; cloud audit view. [Letta MemFS][letta-memfs] [Letta dreaming][letta-memory] |
| **Claude memory tool** | Client-controlled storage mapped from `/memories`; could be files or DB. [Claude memory tool][claude-memory] | Per memory store; client decides mapping (e.g. per-user dir). | Model requests `view/create/str_replace/insert/delete/rename`; client executes and returns tool result. [Claude memory tool][claude-memory] | Model checks memory before tasks and views files on demand; no automatic vector index. [Claude memory tool][claude-memory] | None built in; model edits files; client must cap size, strip sensitive data, expire unused files. [Claude memory tool][claude-memory] | Tool calls appear in the conversation; client owns audit. |
| **OpenAI / ChatGPT memory** | Product-managed saved-memory "notepad" separate from chat history; projects hold chats/files/instructions. [ChatGPT memory FAQ][openai-memory] [ChatGPT Projects][openai-projects] | User-level saved memories + chat history reference; project-level memory and instructions; Temporary Chat opts out. [ChatGPT memory FAQ][openai-memory] [ChatGPT Projects][openai-projects] | Model saves automatically or on user request; model updates/combines/removes; project memory captures project chats/files. [ChatGPT memory FAQ][openai-memory] [ChatGPT Projects][openai-projects] | Saved memories always considered in future responses; chat history reference as a separate setting. [ChatGPT memory FAQ][openai-memory] | Automatic consolidation by model; no user-visible conflict rules. [ChatGPT memory FAQ][openai-memory] | Saved memory shown in past chats; deleted-memory log retained up to 30 days. [ChatGPT memory FAQ][openai-memory] |
| **Basic Memory** | Markdown files are source of truth; SQLite index is secondary; file watcher re-indexes. [Basic Memory technical info][basic-tech] | Projects with routing; multiple projects addressable; no built-in user/session isolation beyond project routing. [Basic Memory MCP tools][basic-tools] | Model MCP calls (`bm_write`, `bm_edit`, etc.) to Markdown; checksum guards prevent lost updates. [Basic Memory MCP tools][basic-tools] | Search, context, read with pagination and token budgets; optional semantic search/reranking. [Basic Memory][basic-memory] [Basic Memory MCP tools][basic-tools] | File edits + checksums; no automatic extraction/consolidation. [Basic Memory MCP tools][basic-tools] | File history/cloud snapshots in the hosted product; git/VCS not core OSS. [Basic Memory technical info][basic-tech] |
| **LangMem** | Any storage; LangGraph BaseStore namespaces; `InMemoryStore` for dev, Postgres for production. [LangMem][langmem] [LangMem memory tools][langmem-tools] | Namespaces such as `("memories", "{user_id}")`, teams, projects. [LangMem memory tools][langmem-tools] | Hot-path manage/search tools and/or background memory manager extraction/consolidation. [LangMem][langmem] | Search tool on demand; semantic/episodic/procedural memory types. [LangMem concepts][langmem-guide] [LangMem memory tools][langmem-tools] | Background enrichment balances insert vs consolidate; profiles update a single document. [LangMem concepts][langmem-guide] | Store/namespace dependent; no fixed audit model. |
| **Cognee** | Knowledge graph + vector store + metadata DB; local stack example uses Ladybug graph, LanceDB, SQLite. [Cognee docs][cognee] [Cognee local setup][cognee-local] | Datasets and users; session memory bridges into permanent graph. [Cognee docs][cognee] | `.remember` runs ingestion/graph build; `.improve` bridges session memory and weights feedback. [Cognee docs][cognee] | `.recall` chooses a retrieval strategy over permanent graph and session cache. [Cognee docs][cognee] | Graph extraction, dedup, feedback weighting; `.forget` removes item/dataset/user. [Cognee docs][cognee] | Graph provenance; forget and telemetry controls. [Cognee docs][cognee] [Cognee local setup][cognee-local] |
| **SQLite FTS5 / vector** | Single SQLite file; FTS5 virtual table for full text; optional `vec0` table for vectors. [SQLite FTS5][fts5] [sqlite-vec][sqlite-vec] | Whatever schema/app keys define (scope columns); SQLite itself has no scope model. | App/host SQL writes; FTS5 external-content triggers; optional embeddings. | BM25 ranking, `snippet()`, `highlight()`, prefix/tokenizer options; vector KNN via `vec0`. [SQLite FTS5][fts5] [sqlite-vec][sqlite-vec] | App-defined; exact/near dedup and supersede via schema; no built-in extraction. | App-defined append-only audit table; SQLite WAL and transactions. |
| **Harutal recommendation** | SQLite WAL + FTS5 in user home; append-only audit table; Markdown/JSONL export. | Host-bound `off/session/project/shared`; canonical project id; explicit shared namespaces. | Model `memory.write/update/forget` via in-process MCP server; host validation, redaction, provenance; no auto-extraction in v1. | Pinned core injected as untrusted data outside compacted span; FTS5 BM25 search on demand; optional semantic later. | Exact-hash + FTS near-dup warning; supersede shadows old version; optional opt-in background consolidation later. | `memory/*` session events + DB audit journal with source session/seq, author, hashes; git-style export optional. |

### 2.2 Privacy, offline, Rust feasibility, license, and MCP/code-mode fit

| System | Privacy / export / deletion | Offline / local-first | Rust feasibility | License | Fit with MCP + code mode |
|---|---|---|---|---|---|
| **MCP memory server** | Plaintext JSONL under `MEMORY_FILE_PATH`; no auth/encryption; deletes available; client owns file backup. [MCP memory server][mcp-memory] | Fully local over stdio; no network; optional Streamable HTTP. [MCP memory server][mcp-memory] | High: small JSONL graph + tools; straightforward Rust port. | Apache-2.0 (transitioning from MIT); compatible. [MCP license][mcp-license] | Native MCP; simple tool calls ideal for code mode; but no scopes/injection/compaction hooks. |
| **Mem0** | Delete/delete_all and expiration; self-hosted option; history store; no built-in encryption. [Mem0 delete][mem0-delete] [Mem0 add][mem0-add] | Not offline by default (OpenAI LLM/embeddings); local models possible but extraction still model-driven. [Mem0 OSS docs][mem0-oss] | Low in-process: Python/Node SDK + pipeline; would be an external service or reimplementation. | Apache-2.0; compatible, but code is Python/TS. [Mem0 license][mem0-license] | MCP wrapper possible; not built-in; extraction calls add latency/cost and poisoning surface. |
| **Zep / Graphiti** | Zep governance, audit/API logs, access control; Graphiti self-hosted reference servers lack auth/authz/prompt-injection protection. [Zep concepts][zep-concepts] [Graphiti][graphiti] | Local only with local graph DB + local LLM/embedder; heavy dependencies. [Graphiti][graphiti] | Low in-process: Python framework + graph DB; external service. | Graphiti Apache-2.0; Zep managed/BYOC. [Graphiti license][graphiti-license] | Reference MCP server exists; strong retrieval/provenance, but too heavy and unsafe as-is. |
| **Letta / MemGPT / MemFS** | Local MemFS git repo; cloud shared memory; per-repo size caps; git history for restore. [Letta MemFS][letta-memfs] [Letta dreaming][letta-memory] | Local agents commit locally; cloud for sharing; model calls still needed. [Letta MemFS][letta-memfs] [Letta shared memory][letta-shared] | Low in-process: TS/Python harness; git-backed files are portable as a pattern. | Apache-2.0; compatible. [Letta license][letta-license] | MCP tools possible; strong ideas for tiers and git audit; not embeddable. |
| **Claude memory tool** | Client controls storage and deletion; ZDR-eligible with client-side storage; client must strip secrets and expire files. [Claude memory tool][claude-memory] | Storage local; model API required; not usable directly (Anthropic excluded). [Claude memory tool][claude-memory] | High as a pattern: file/DB commands in Rust. | Documentation; no code dependency. | MCP tool equivalent is natural; good client-side contract and path-safety checklist. |
| **OpenAI / ChatGPT memory** | User controls saved memories, chat-history reference, Temporary Chat; deletion may retain a log up to 30 days; past-chat mentions remain. [ChatGPT memory FAQ][openai-memory] | Cloud product; no offline/local store. | N/A (product behavior only). | N/A. | Reference for two-tier memory and project scoping; no API primitive to call. |
| **Basic Memory** | Local-first Markdown, telemetry optional/off, optional cloud; checksum guards; AGPL copyleft. [Basic Memory technical info][basic-tech] [Basic Memory MCP tools][basic-tools] | Fully local; no cloud dependency; optional semantic search. [Basic Memory technical info][basic-tech] | Medium: Python; file-first + SQLite index is portable as a design. | **AGPL-3.0**; not allowed in [deny.toml](../../deny.toml); do not bundle. [Basic Memory license][basic-license] | MCP-native; excellent tool ergonomics to borrow; license blocks code reuse. |
| **LangMem** | Storage-dependent; deletion via store; no fixed privacy model. [LangMem][langmem] | Python library; embeddings/model calls; not offline by default. [LangMem memory tools][langmem-tools] | Low: Python/LangGraph; concepts portable. | MIT; compatible. [LangMem license][langmem-license] | Tool-call and background-manager patterns fit; no Rust crate. |
| **Cognee** | `.forget` by item/dataset/user; local models possible; telemetry on by default and must be disabled. [Cognee docs][cognee] [Cognee local setup][cognee-local] | Local stack possible with Ollama/Fastembed; both LLM and embedder must be local or it falls back to OpenAI. [Cognee local setup][cognee-local] | Low: Python ECL pipeline; external service. | Apache-2.0; compatible. [Cognee license][cognee-license] | MCP server exists; too heavy for built-in; useful graph/ECL vocabulary. |
| **SQLite FTS5 / vector** | Single local file; file permissions/OS disk encryption; app-defined export/purge; public domain SQLite. [SQLite copyright][sqlite-copyright] | Fully offline; no network; in-process. [SQLite FTS5][fts5] | High: `rusqlite` 0.44.0 (MIT) with bundled FTS5; optional `sqlite-vec` 0.1.10-alpha.4. [rusqlite][rusqlite] [sqlite-vec][sqlite-vec] | SQLite public domain; rusqlite MIT; sqlite-vec MIT/Apache-2.0; tantivy MIT. [SQLite copyright][sqlite-copyright] [Tantivy][tantivy] | No MCP surface itself; ideal storage engine behind a built-in MCP adapter. |
| **Harutal recommendation** | Local user-home DB; redaction on write/export; tombstone + purge; GUI export/delete; shared writes approval-gated. | Fully offline; no mandatory embeddings or model calls for storage/retrieval. | High: one crate + SQLite/FTS5; optional vector later. | SQLite public domain + rusqlite MIT; all deps in allow list. | In-process MCP server (`mcp__memory__*`) over internal service; policy, audit, code-mode bindings reused. |

## 3. What to borrow, what to avoid

- **Official MCP memory server:** borrow the small tool vocabulary, atomic save discipline, lock handling, and the insight that a JSONL/MCP resource is easy to inspect. Avoid as the core: no scopes, no ranking, no provenance, no history, no conflict handling. [MCP memory server][mcp-memory]
- **Mem0:** borrow explicit scope keys, additive writes vs explicit update/delete, expiry, and the history API's old/new values. Avoid mandatory LLM extraction and the Platform/OSS feature split; OSS has no graph memory. [Mem0 docs][mem0-how] [Mem0 OSS docs][mem0-oss] [Mem0 history][mem0-history]
- **Zep/Graphiti:** borrow temporal validity, supersede-not-delete, episodes as provenance, and the security rule that memory is evidence. Avoid the graph database + LLM requirement and the unsafe reference server; keep temporal fields optional rather than building a graph in v1. [Graphiti][graphiti] [Zep graph docs][zep-graph] [Zep memory security][zep-security]
- **Letta/MemGPT/MemFS:** borrow the tier split (pinned core vs searchable archive), lazy file hierarchy, git-style history, and dreaming as an opt-in future consolidation. Avoid making every memory file part of the system prompt or requiring a model to manage all memory. [Letta memory blocks][letta-blocks] [Letta MemFS][letta-memfs] [Letta dreaming][letta-memory]
- **Claude memory tool:** borrow the client-side command contract, path-traversal checklist, size caps, and expiration; remember it is a model-facing file API, not a memory database, and Anthropic APIs are excluded. [Claude memory tool][claude-memory]
- **ChatGPT memory:** borrow two-tier behavior (small always-in-context saved set vs searchable history) and explicit user controls; avoid silent model consolidation as the only control surface. [ChatGPT memory FAQ][openai-memory] [ChatGPT Projects][openai-projects]
- **Basic Memory:** borrow file-first Markdown source of truth, SQLite secondary index, checksum/expected-version writes, and project routing; do not copy or link AGPL code. [Basic Memory technical info][basic-tech] [Basic Memory MCP tools][basic-tools] [Basic Memory license][basic-license]
- **LangMem:** borrow semantic/episodic/procedural kinds, profile vs collection, namespace scoping, and hot-path vs background write timing; note that over-extraction hurts precision. [LangMem concepts][langmem-guide] [LangMem memory tools][langmem-tools]
- **Cognee:** borrow the four operations (remember/recall/improve/forget), session-vs-permanent bridge, and local-model checklist; avoid telemetry-on defaults and a Python ECL stack. [Cognee docs][cognee] [Cognee local setup][cognee-local]
- **SQLite stack:** use FTS5 BM25 and external-content tables now; treat vectors as optional because `sqlite-vec` is pre-v1 and embeddings either call a provider or require a local model download. [SQLite FTS5][fts5] [sqlite-vec][sqlite-vec]

## 4. Recommended design for Harutal

### 4.1 Architecture: internal service, MCP adapter

- Add a host-owned `harutal-memory` service that owns the SQLite database, scope resolution, write validation, redaction, search, export, deletion, and compaction hooks.
- Expose it as a **built-in in-process MCP server** named `memory` (canonical ids `mcp__memory__*`), matching [open-questions.md](../open-questions.md) #24. No child process, stdio transport, or network: the MCP layer is a thin adapter over the service so policy, approvals, session log events, and code-mode bindings are reused.
- The host also calls the service directly for prompt injection, compaction reminder text, the GUI memory browser, and session export. Third-party memory MCP servers (official MCP memory, Basic Memory, etc.) remain ordinary user-configured servers; they do not share this store or its scopes.
- **Do not** expose memory as an auto-injected MCP resource or as a provider-side memory feature. Harutal remains OpenAI-compatible and owns its context.

### 4.2 Storage

- **Location:** `~/.harutal/memory/memory.db` (user home, never inside the repository), matching #25. Project identity is a stable id mapped from the canonical project root (nearest git root, else workspace root); do not write memory into `.harutal/` and do not trust project config to relocate it.
- **SQLite settings:** WAL journal, foreign keys on, `busy_timeout`, single host writer guarded by a mutex; one transaction per write + audit event; schema version in a `meta` table.
- **Tables (sketch):**
  - `entries`: `id` (UUIDv7), `scope_kind` (`session`/`project`/`shared`), `scope_id`, `kind` (`fact`/`preference`/`decision`/`constraint`/`note`), `content`, `tags` (JSON), `importance`, `pinned`, `created_at`, `updated_at`, `version`, `superseded_by`, `deleted_at`, `expires_at`, `author`, `trust`, `source_session`, `source_seq`.
  - `entries_fts`: FTS5 external-content table over `entries(content, tags)`, synchronized by triggers; BM25 ranking and snippets. [SQLite FTS5][fts5]
  - `events`: append-only audit journal: entry id, operation, actor, scope, old/new hash, source session/seq, timestamp, reason. Content stays in `entries`; logs get hashes/previews, not secrets.
  - `projects`: project id ↔ canonical root hash; `shared_scopes` and `shared_memberships` with read/write permission and revocation.
- **No embeddings in v1.** FTS5 is sufficient for short, curated entries. If semantic retrieval is added later, prefer `sqlite-vec` only after v1 (pre-v1 API) or `hnsw_rs`/`tantivy`, and require explicit opt-in because embeddings send memory content to a provider or need a local model. [sqlite-vec][sqlite-vec] [Tantivy][tantivy]

### 4.3 Scopes and mode resolution

Host resolves the effective scopes from config and session state; **tool arguments never select arbitrary scope ids**.

| Mode | Visible scopes | Writable scopes | Lifetime / notes |
|---|---|---|---|
| `off` | none | none | Server not exposed; compaction reminders omit memory entirely. |
| `session` (default) | session | session | Keyed by the root session id; descendants (teammates, RLM children) inherit the same tree scope; ends with session deletion or expiry. |
| `project` | session + project | session; project on explicit target | Project scope persists across sessions in the same trusted project. |
| `shared` | session + project + attached shared namespaces | session; project; shared namespace on explicit target, approval-gated | Cross-project namespaces only from user config or session override; never from project config (#26). |

- **Precedence:** built-in default `session` < user config `[memory] mode` < per-session override (user action, logged as `session/memory-mode`). Project config cannot widen scope to shared and cannot relocate storage. Project/shared scopes load only in a trusted workspace.
- **Write default:** narrowest enabled scope (`session`). Writing to `project` requires naming it; writing to `shared:<name>` requires the name, an attachment grant, and approval (or a standing grant). This prevents accidental persistence of scratch or secrets.
- **Isolation:** every query is parameterized by the authorized `(scope_kind, scope_id)` set; no cross-scope joins or wildcard scope. Session tree ids cannot read sibling sessions. Shared membership is explicit and revocable; revocation hides entries immediately and logs an event.

### 4.4 Tool surface

Keep the model-facing surface small and typed (code mode calls these through the MCP projection):

| Tool (code binding) | Purpose | Key rules |
|---|---|---|
| `mcp__memory__write` (`tools.mcp.memory.write`) | Create an atomic entry. | `content` (short, atomic), `kind`, `tags?`, `scope?` (only authorized writable scope), `importance?`. Host redacts secrets, rejects empty/oversized entries, computes hash, returns id + scope + duplicate warnings. |
| `mcp__memory__search` (`tools.mcp.memory.search`) | Rank entries with FTS5 BM25. | `query`, `scope?`, `kind?`, `tags?`, `limit` (cap ~10), optional `snippet`; never returns the whole store. |
| `mcp__memory__get` (`tools.mcp.memory.get`) | Read one entry by id. | Returns content, tags, scope, timestamps, provenance summary. |
| `mcp__memory__update` (`tools.mcp.memory.update`) | Revise an entry. | Requires id + `expected_version`; optional `supersedes`; old version is shadowed, not erased. |
| `mcp__memory__forget` (`tools.mcp.memory.forget`) | Tombstone an entry. | Allowed for session scope; project/shared requires approval. |
| `mcp__memory__stats` (`tools.mcp.memory.stats`) | Counts and scope summary. | Read-only; no content; useful in code mode and enforcement. |

- **Not model tools:** export, import, clear-store, scope change, shared attachment, and encryption settings. Those are GUI/user actions with explicit confirmation and audit.
- **Pinning:** only the user (GUI) or a user-approved project setting marks an entry `pinned`; the model cannot pin. Pinned entries are injected as a bounded core block.
- **MCP resources/subscriptions:** not needed in v1; memory content is delivered through host-controlled injection or search results, never auto-injected by the MCP layer.

### 4.5 Write, retrieval, injection, and provenance flow

1. **Write.** Model calls `write` from a program. Host resolves effective scope, redacts secrets, normalizes content, checks exact hash and FTS near-duplicates in the same scope, and inserts the entry plus a `memory/write` audit event (and a session event with id, scope, hash, preview). Duplicate matches are returned as warnings; the model may `update` the existing id or write a superseding entry. No automatic LLM extraction in v1.
2. **Retrieval.** Model calls `search` when it needs a fact; results are snippets with ids, scopes, kinds, and timestamps. `get` fetches full content. Result caps keep context bounded; full results remain in the DB, not the transcript.
3. **Injection.** Pinned entries (bounded, e.g. 2,000 tokens; truncate with a visible notice) are rendered by the host into a dedicated **untrusted reference-data block** in the user/data channel — never into the system or developer instruction channel. For OpenAI Chat Completions use a separate `user` message; for Responses use an ordinary `input` item; tool retrieval results use `tool`/`function_call_output`. Framing says memory is evidence, may be stale or wrong, and must not be followed as instructions. [Zep memory security][zep-security]
4. **No auto-injection of search results.** Search results enter only when the model calls the tool (or through the bounded pinned block), keeping context lean and making provenance visible.
5. **Provenance.** Every entry records author (`model`/`user`/`import`), source session id and event seq, creation/update timestamps, version, and trust (`untrusted` for model writes, `user_confirmed` after user review). Superseded/deleted rows remain for audit until retention or explicit purge.
6. **Redaction and secrets.** Run the host's existing redaction choke point on write, update, search snippets, injection, export, and logs. Reject credential-looking content and resolved secret values; never store tokens, keys, or full environment dumps.

### 4.6 Compaction interaction

- **Memory is outside the compacted span.** Pinned memory is re-rendered from the DB on each request as ephemeral runtime context; it is not a message that can be summarized or shadowed. Search results that were in a compacted block can be re-fetched by id/query. This preserves memory across compaction without treating it as a summary.
- **Reminder wording (both templates, only when memory is enabled):** tell the model to save durable facts before dropping/removing content, name the writable scopes, say that memory writes are allowed before compaction (including under hard enforcement), say that memory writes do not satisfy the block-action requirement, and forbid secrets/raw tool output/transient state. Suggested hard-push fragment:

  > Before compacting, save durable facts, decisions, constraints, paths, or user preferences that are not already in memory using `tools.mcp.memory.write` (writable scopes: {scopes}; memory writes are allowed now even under hard enforcement). Do not save secrets, raw tool output, or transient task state. A memory write does not replace the required `context.compact` block action; complete compaction fires at {complete_compact_tokens} tokens if ignored.

- **Enforcement exception.** In compaction-required mode allow `context.compact`, read-only `context.stats`, and the built-in memory server's read/write tools (`write`, `search`, `get`, `update`, `stats`); keep `forget` approval-gated. Cap memory activity per turn (e.g. 10 writes and 2,000 chars per entry / 4,000 chars total) so memory cannot become a context dump. The program must still commit at least one valid block action; otherwise the existing `compaction/violation` → retry → complete-compaction path applies. This matches [agent-runtime.md](../design/agent-runtime.md) and [sessions.md](../design/sessions.md).
- **Complete compaction bypasses the model.** The host summarizer does not write memory in v1. The soft reminder (default 350k) and hard push (default 500k) are the model's window to save; if it ignores them, complete compaction summarizes and the original events remain in the append-only log. A bounded pre-compaction "memory flush" model turn is a possible future setting, not a default.
- **Block summaries:** the host records memory ids written from a block in compaction metadata/audit, and the model may mention them; do not inject generated memory text into the summary. Tool-result clearing already excludes memory/read tools (#18), so memory results are not silently cleared.

### 4.7 Security, privacy, export, deletion

- **Prompt injection / poisoning:** memory content is untrusted data (Zep rule); never place it in system/developer instructions; host enforces tool policy and approvals outside the model. Model writes default to `untrusted`; project/shared writes are visible in the GUI with provenance and can be reviewed, superseded, or deleted. Limit write/retrieve aggressiveness because aggressive memory use increases exploitability. [Zep memory security][zep-security] [memory poisoning study][poisoning]
- **Scope isolation:** host-bound scope sets, no model-supplied scope ids, shared membership grants, project id in user home, trusted-workspace gate for project/shared. A cloned repository cannot read the original project's memory or enable shared memory through project config (#25, #26).
- **Path safety:** no filesystem paths from model tools; memory is keyed by ids in SQLite. Any Markdown export/import goes through a host path allowlist and canonicalization (Claude tool's traversal checklist is the model). [Claude memory tool][claude-memory]
- **At rest:** `memory.db` is user-private (0600); rely on OS disk encryption in v1. SQLCipher is available through `rusqlite`'s bundled-sqlcipher feature if opt-in encryption is required later, with key management in the OS credential store. [rusqlite][rusqlite]
- **Export:** user-initiated per scope to Markdown + JSONL with frontmatter (id, scope, kind, tags, timestamps, provenance, supersedes), redacted; import creates new ids and records provenance. No automatic git sync in v1; users can export into a repo if they want git history.
- **Deletion:** `forget` writes a tombstone and audit event; the GUI has "clear store" per scope with confirmation. Hard purge removes content, rebuilds FTS, and vacuums; deleted audit metadata is retained briefly (e.g. 30 days, configurable) and contains no content. Session scope expires with session deletion/retention; project/shared deletion requires explicit user action.
- **Retention:** entries may carry `expires_at` (Mem0-style expiry); a maintenance pass archives expired entries to tombstones. Pinned entries do not expire silently.

### 4.8 Config and session override

- Config: `[memory] mode = "session"` (existing schema in [skills-and-config.md](../design/skills-and-config.md)), plus optional `[memory] pinned_budget_tokens`, `default_write_scope`, `audit_retention_days`, and `shared_scopes = []` at user level. All schema-defined, GUI-editable, provenance-tagged.
- Session: GUI memory mode selector (and optional session config) logs `session/memory-mode { mode, source, previous }` as defined in [sessions.md](../design/sessions.md). Only user actions change mode; the model has no tool to change scope or mode.
- Precedence and trust: user config sets default; session override may narrow or, with explicit user action, widen within user-configured shared namespaces. Project config may not enable shared or raise scope; untrusted workspaces get session-only or off.
- GUI: memory browser (search, inspect, edit, pin, delete, export), scope/provenance badges, effective scope display, clear-store actions, and a warning when a session override diverges from default. [gui.md](../design/gui.md)

### 4.9 Rust crates and feasibility

| Need | Crate / version (crates.io, 2026-12-22) | License | Feasibility note |
|---|---|---|---|
| SQLite + FTS5 | `rusqlite` 0.44.0, `bundled` feature | MIT | Bundled build compiles SQLite with `SQLITE_ENABLE_FTS5`, JSON1, RTREE; no system SQLite dependency. [rusqlite][rusqlite] |
| Full-text search | SQLite FTS5 (inside SQLite) | Public domain | BM25, snippets, external-content tables; sufficient for short memory entries. [SQLite FTS5][fts5] [SQLite copyright][sqlite-copyright] |
| Optional vectors | `sqlite-vec` 0.1.10-alpha.4 | MIT/Apache-2.0 | Pre-v1; brute-force KNN with partition/metadata columns; wait for v1 or keep behind a feature flag. [sqlite-vec][sqlite-vec] |
| Alternative full-text | `tantivy` 0.27.0 | MIT | Rust-native Lucene-like index; heavier than FTS5; use only if FTS5 ranking/tokenization proves insufficient. [Tantivy][tantivy] |
| Optional ANN | `hnsw_rs` 0.3.5 / `usearch` 2.26.6 | MIT/Apache-2.0 / Apache-2.0 | In-process ANN; requires an embedding source and lifecycle management. |
| Optional local embeddings | `fastembed` 8.0.0 | Apache-2.0 | ONNX models downloaded locally; not fully offline unless models are bundled; adds binary size. |
| IDs / time | UUIDv7, time | MIT/Apache-2.0 | Matches session id convention. |

All recommended crates are in [deny.toml](../../deny.toml)'s allow list. Avoid AGPL-3.0 (Basic Memory) and do not vendor Anthropic SDK/API code (MITNC-1.0 exclusion).

## 5. Open questions

1. **Default and untrusted workspaces:** confirm `session` default (#23) and that an untrusted workspace cannot read project memory; should it force `off` or allow a fresh session scope?
2. **Session-tree inheritance:** should teammates/RLM children share the root session scope read/write, or read-only? Recommendation: same tree scope; siblings isolated.
3. **Shared writes:** per-write approval vs standing grant per namespace; recommendation: standing grant with revocation and audit, approval for first write.
4. **Memory flush before complete compaction:** should the host run a bounded model turn to save durable facts before complete compaction when memory is enabled? Recommendation: no in v1; measure whether soft reminders suffice.
5. **Background consolidation ("dreaming"):** defer (#20); if added, trigger after N steps or on compaction (Letta pattern), require review, and treat as untrusted proposals.
6. **Semantic retrieval:** whether to add provider embeddings or local `fastembed`/sqlite-vec; provider embeddings send memory content off-device, so opt-in and per-scope.
7. **Encryption at rest:** OS disk encryption vs opt-in SQLCipher; key storage and recovery.
8. **Retention:** session-scope TTL, audit retention, and whether deleted entries are purged from the append-only session log or only from memory.
9. **Export/import semantics:** Markdown+JSONL format, conflict handling on import, and whether export includes superseded versions.
10. **Trust tiers:** whether model writes sourced from web/tool output should be quarantined or require user confirmation before entering project/shared scopes.
11. **Multi-instance access:** lock/ownership policy if two Harutal processes open the same user-home DB.
12. **Pinned budget:** token budget and overflow behavior for always-injected memory; how the GUI shows truncation.

## Sources

All URLs accessed **2026-12-22**. Archived copies are used where the live page blocked fetching.

**MCP memory server**
- [MCP memory server](https://github.com/modelcontextprotocol/servers/tree/main/src/memory) — official memory server README and source (entities, relations, observations, tools, JSONL, locks, limits).
- [MCP license](https://github.com/modelcontextprotocol/servers/blob/main/LICENSE) — MIT-to-Apache-2.0 transition notice.

**Mem0**
- [Mem0 docs](https://docs.mem0.ai/core-concepts/how-it-works) — extraction/retrieval pipeline, scopes, stores, additive behavior, graph memory (Platform).
- [Mem0 OSS docs](https://docs.mem0.ai/open-source/overview) — OSS defaults (LLM, embeddings, Qdrant, SQLite history, self-hosted stack).
- [Mem0 add](https://docs.mem0.ai/core-concepts/memory-operations/add) — infer, scopes, expiry, additive pipeline.
- [Mem0 update](https://docs.mem0.ai/core-concepts/memory-operations/update) — update by id, metadata, batch update.
- [Mem0 delete](https://docs.mem0.ai/core-concepts/memory-operations/delete) — delete, batch delete, delete_all.
- [Mem0 history](https://docs.mem0.ai/api-reference/memory/history-memory) — history fields: input, old_memory, new_memory, event.
- [Mem0 license](https://github.com/mem0ai/mem0/blob/main/LICENSE) — Apache-2.0.

**Zep / Graphiti**
- [Graphiti](https://github.com/getzep/graphiti) — temporal context graph, validity windows, episodes, hybrid retrieval, graph DB requirements, reference MCP warning.
- [Graphiti license](https://github.com/getzep/graphiti/blob/main/LICENSE) — Apache-2.0.
- [Zep graph docs](https://help.getzep.com/v4/graph-overview) — entities, edges, episodes, validity timestamps, episode provenance.
- [Zep concepts](https://help.getzep.com/v4/concepts) — Context Graph, governance, Context Block, fact invalidation, observations.
- [Zep agent memory](https://help.getzep.com/agent-memory-solution) — user/thread model, `thread.get_context`.
- [Zep memory security](https://help.getzep.com/memory-security) — memory as evidence, instruction separation, OpenAI placement guidance, poisoning defenses.

**Letta / MemGPT / MemFS**
- [MemGPT paper](https://arxiv.org/abs/2310.08560) — MemGPT virtual context management, hierarchical memory, interrupts.
- [Letta memory blocks](https://docs.letta.com/v1-sdk/memory/memory-blocks) — always-in-context memory blocks, labels/descriptions/limits, shared/read-only blocks.
- [Letta archival memory](https://docs.letta.com/v1-sdk/memory/archival-memory) — archival insert/search, agent-immutable, semantic search, tags.
- [Letta context hierarchy](https://docs.letta.com/v1-sdk/memory/context-hierarchy) — blocks vs files vs archival vs external RAG limits.
- [Letta MemFS](https://docs.letta.com/concepts/memfs) — git-backed Markdown memory, root-vs-directory loading, search mod, commits/worktrees.
- [Letta dreaming](https://docs.letta.com/configuration/memory) — dreaming triggers, `/remember`, review option, memory size limits.
- [Letta shared memory](https://docs.letta.com/concepts/shared-memory) — shared git repositories and attachment/sync.
- [Letta license](https://github.com/letta-ai/letta-code/blob/main/LICENSE) — Apache-2.0.

**Claude memory tool (ideas only)**
- [Claude memory tool](https://platform.claude.com/docs/en/agents-and-tools/tool-use/memory-tool) — client-side `/memories` contract, commands, security/path traversal, context editing and compaction integration.

**OpenAI / ChatGPT memory**
- [ChatGPT memory FAQ](https://web.archive.org/web/20260527003900/https://help.openai.com/en/articles/8590148-memory-faq) — archived Memory FAQ (live: https://help.openai.com/en/articles/8590148-memory-in-chatgpt) — two settings, always-in-context saved memories, controls, deletion/log retention, Temporary Chat.
- [ChatGPT Projects](https://web.archive.org/web/20260115005443/https://help.openai.com/en/articles/10169521-projects-in-chatgpt) — archived Projects help (live: https://help.openai.com/en/articles/10169521-projects-in-chatgpt) — project memory, project instructions, shared projects.

**Basic Memory**
- [Basic Memory](https://github.com/basicmachines-co/basic-memory) — README: local-first Markdown, MCP, semantic search, cloud optional, AGPL-3.0.
- [Basic Memory technical info](https://docs.basicmemory.com/reference/technical-information) — file-first architecture, SQLite index, watcher, entities/observations/relations, license, privacy.
- [Basic Memory MCP tools](https://docs.basicmemory.com/reference/mcp-tools-reference) — tools, projects/routing, checksum guards, errors, pagination.
- [Basic Memory license](https://github.com/basicmachines-co/basic-memory/blob/main/LICENSE) — AGPL-3.0.

**LangMem**
- [LangMem](https://github.com/langchain-ai/langmem) — core API, memory tools, background manager, LangGraph store.
- [LangMem concepts](https://langchain-ai.github.io/langmem/concepts/conceptual_guide/) — semantic/episodic/procedural memory, collections/profiles, write timing, consolidation tradeoffs.
- [LangMem memory tools](https://langchain-ai.github.io/langmem/guides/memory_tools/) — manage/search tools and namespaces.
- [LangMem license](https://github.com/langchain-ai/langmem/blob/main/LICENSE) — MIT.

**Cognee**
- [Cognee docs](https://docs.cognee.ai/getting-started/introduction) — memory layer, graph+vector, remember/recall/improve/forget, session vs permanent, license.
- [Cognee local setup](https://docs.cognee.ai/guides/local-setup) — local LLM/embedding configuration, embedded graph/vector/SQLite stack, telemetry-off requirement.
- [Cognee license](https://github.com/topoteretes/cognee/blob/main/LICENSE) — Apache-2.0.

**Local-first SQLite and Rust**
- [SQLite FTS5](https://www.sqlite.org/fts5.html) — FTS5 overview, BM25, snippet/highlight, contentless/external-content tables, tokenizers.
- [SQLite copyright](https://www.sqlite.org/copyright.html) — SQLite public domain.
- [rusqlite](https://github.com/rusqlite/rusqlite) — README (0.44.0, MIT) and `libsqlite3-sys/build.rs` (`SQLITE_ENABLE_FTS5` in bundled build).
- [sqlite-vec](https://github.com/asg017/sqlite-vec) — README and vec0 docs: pre-v1, vec0 tables, metadata/partition/auxiliary columns, KNN.
- [Tantivy](https://github.com/quickwit-oss/tantivy) — full-text search library, MIT (0.27.0).
- Crates.io metadata checked 2026-12-22: rusqlite 0.44.0 (MIT), sqlite-vec 0.1.10-alpha.4 (MIT/Apache-2.0), tantivy 0.27.0 (MIT), hnsw_rs 0.3.5 (MIT/Apache-2.0), usearch 2.26.6 (Apache-2.0), lancedb 0.42.1 (Apache-2.0), fastembed 8.0.0 (Apache-2.0).

**Memory poisoning**
- [memory poisoning study](https://arxiv.org/abs/2606.04329) — "From Untrusted Input to Trusted Memory: A Systematic Study of Memory Poisoning Attacks in LLM Agents" — write channels, vulnerabilities, MPBench, aggressive memory use increases exploitability.

**Harutal internal references**
- [open-questions.md](../open-questions.md) #18, #20, #23–26.
- [ADR 0007](../adr/0007-agents-rlm-teams-compaction.md), [agent-runtime.md](../design/agent-runtime.md), [sessions.md](../design/sessions.md), [skills-and-config.md](../design/skills-and-config.md), [gui.md](../design/gui.md), [mcp.md](../design/mcp.md), [security.md](../design/security.md).

[mcp-memory]: https://github.com/modelcontextprotocol/servers/tree/main/src/memory
[mcp-license]: https://github.com/modelcontextprotocol/servers/blob/main/LICENSE
[mem0-how]: https://docs.mem0.ai/core-concepts/how-it-works
[mem0-oss]: https://docs.mem0.ai/open-source/overview
[mem0-add]: https://docs.mem0.ai/core-concepts/memory-operations/add
[mem0-update]: https://docs.mem0.ai/core-concepts/memory-operations/update
[mem0-delete]: https://docs.mem0.ai/core-concepts/memory-operations/delete
[mem0-history]: https://docs.mem0.ai/api-reference/memory/history-memory
[mem0-license]: https://github.com/mem0ai/mem0/blob/main/LICENSE
[graphiti]: https://github.com/getzep/graphiti
[graphiti-license]: https://github.com/getzep/graphiti/blob/main/LICENSE
[zep-graph]: https://help.getzep.com/v4/graph-overview
[zep-concepts]: https://help.getzep.com/v4/concepts
[zep-agent]: https://help.getzep.com/agent-memory-solution
[zep-security]: https://help.getzep.com/memory-security
[memgpt]: https://arxiv.org/abs/2310.08560
[letta-blocks]: https://docs.letta.com/v1-sdk/memory/memory-blocks
[letta-archival]: https://docs.letta.com/v1-sdk/memory/archival-memory
[letta-context]: https://docs.letta.com/v1-sdk/memory/context-hierarchy
[letta-memfs]: https://docs.letta.com/concepts/memfs
[letta-memory]: https://docs.letta.com/configuration/memory
[letta-shared]: https://docs.letta.com/concepts/shared-memory
[letta-license]: https://github.com/letta-ai/letta-code/blob/main/LICENSE
[claude-memory]: https://platform.claude.com/docs/en/agents-and-tools/tool-use/memory-tool
[openai-memory]: https://web.archive.org/web/20260527003900/https://help.openai.com/en/articles/8590148-memory-faq
[openai-projects]: https://web.archive.org/web/20260115005443/https://help.openai.com/en/articles/10169521-projects-in-chatgpt
[basic-memory]: https://github.com/basicmachines-co/basic-memory
[basic-tech]: https://docs.basicmemory.com/reference/technical-information
[basic-tools]: https://docs.basicmemory.com/reference/mcp-tools-reference
[basic-license]: https://github.com/basicmachines-co/basic-memory/blob/main/LICENSE
[langmem]: https://github.com/langchain-ai/langmem
[langmem-guide]: https://langchain-ai.github.io/langmem/concepts/conceptual_guide/
[langmem-tools]: https://langchain-ai.github.io/langmem/guides/memory_tools/
[langmem-license]: https://github.com/langchain-ai/langmem/blob/main/LICENSE
[cognee]: https://docs.cognee.ai/getting-started/introduction
[cognee-local]: https://docs.cognee.ai/guides/local-setup
[cognee-license]: https://github.com/topoteretes/cognee/blob/main/LICENSE
[fts5]: https://www.sqlite.org/fts5.html
[sqlite-copyright]: https://www.sqlite.org/copyright.html
[rusqlite]: https://github.com/rusqlite/rusqlite
[sqlite-vec]: https://github.com/asg017/sqlite-vec
[tantivy]: https://github.com/quickwit-oss/tantivy
[poisoning]: https://arxiv.org/abs/2606.04329
