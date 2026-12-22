# Pure-Rust SQLite alternatives

- **Question:** Is there an embedded SQL database like SQLite but written completely in Rust, and should Harutal use one for the built-in memory server?
- **Accessed:** 2026-12-22
- **Status:** Research only. [ADR 0011](../adr/0011-builtin-memory-server.md) still plans SQLite WAL + FTS5 through `rusqlite`; this note records the pure-Rust options and the tradeoff. Tracked as [open question #31](../open-questions.md).

## Short answer

Yes. The closest thing to "SQLite written in Rust" is **Turso Database** (formerly Limbo): an in-process, SQLite-compatible SQL database written in Rust, MIT licensed, at stable crate version `0.8.4` (2026-11-20). It is not yet 1.0, its SQL/C API compatibility is partial, and its full-text search uses Tantivy through an **experimental** `index_method` flag rather than SQLite FTS5. Several smaller pure-Rust SQL engines exist (SQLRite, Stoolap, GlueSQL), and a stable pure-Rust stack can be assembled from `redb` (or `fjall`) plus `tantivy`, at the cost of giving up SQL.

## Findings

1. **Turso Database is the strongest pure-Rust SQLite replacement, but not a drop-in v1 dependency yet.**
   - In-process SQL database in Rust, SQLite-compatible; the README claims production use at multiple organizations, while explicitly saying it has not reached 1.0 and recommends independent backups. [Turso README][turso-readme]
   - Compatibility target tracks SQLite 3.50.4; file format is fully supported, query language and C API are partial. Guarantees include being able to go back to SQLite and opening existing SQLite files; mixed SQLite/Turso multi-process use is not supported, and text values must be valid UTF-8. [Turso COMPAT][turso-compat]
   - Stable crate `turso 0.8.4` is MIT; `0.9.0-pre.10` is a pre-release (2026-12-14). The crate has ~2.25M downloads. Default features include `mimalloc`, `fts`, `simd`, and `tls-aws-lc`; local-only use can test a minimal feature set. [turso crate][turso-crate] [turso Cargo.toml][turso-cargo]
   - Rust API is async (`Builder::new_local(...)`, `connect()`, `execute()`, `query()`); the FTS example enables `.experimental_index_method(true)`. [Turso Rust example][turso-rust-example]
   - FTS is Turso-specific and powered by Tantivy, not SQLite FTS3/FTS4/FTS5: `CREATE INDEX ... USING fts`, `fts_match()`, `fts_score()` (BM25), `fts_highlight()`; no `snippet()`, no automatic segment merging (`OPTIMIZE INDEX` is manual), no read-your-writes inside a transaction (changes are visible after `COMMIT`), and no external-content/contentless tables. `CREATE INDEX ... USING` is listed under experimental **Index Methods** and must be enabled in the SDK; the docs describe experimental features as "stable enough for testing" but subject to API change. [Turso FTS docs][turso-fts] [Turso experimental features][turso-experimental]
   - Turso 0.7 (2026-07-13) added non-blocking embeddable behavior, MVCC concurrent writes, and FTS to the Python SDK; the engine is active but still pre-1.0. [Turso 0.7 release][turso-07]

2. **SQLRite is a from-scratch SQLite-like engine aimed at AI workloads, but it is an educational project with a custom file format.**
   - `sqlrite-engine 0.14.0` (MIT, MSRV 1.85) ships a single-file `.sqlrite` format, B-tree, WAL, transactions, `BEGIN CONCURRENT` MVCC, HNSW vector search, BM25 full-text search, and an MCP server. [SQLRite site][sqlrite-site] [sqlrite-engine crate][sqlrite-crate]
   - Its README says the goal is "to get a better understanding of database internals"; it is not SQLite file-format compatible, and its adoption is much smaller than SQLite's or Turso's. Suitable as a reference, not the primary v1 store. [SQLRite repo][sqlrite-repo]

3. **Stoolap is a young pure-Rust embedded SQL engine without built-in full-text search.**
   - `stoolap 0.5.2` (Apache-2.0, MSRV 1.89, 2026-12-07) advertises ACID/MVCC, joins/subqueries/CTEs/window functions, time-travel queries, columnar hot/cold storage, and HNSW vectors. [Stoolap repo][stoolap-repo] [stoolap crate][stoolap-crate]
   - No FTS/BM25 feature was found in its README; first release was 2025-12 and it has ~12k downloads, so it is less proven than SQLite or Turso.

4. **GlueSQL is a SQL engine, not a storage engine, and does not provide FTS.**
   - `gluesql 0.21.0` (Apache-2.0, MSRV 1.94) is an embeddable multi-model SQL engine with pluggable storage; `redb` is its recommended persistent embedded backend. [GlueSQL repo][gluesql-repo] [gluesql crate][gluesql-crate]
   - It does not include full-text search; using it would mean `GlueSQL + redb` plus a separate search index.

5. **The conservative pure-Rust stack is `redb` (or `fjall`) plus `tantivy`, without SQL.**
   - `redb 5.0.1` (MIT OR Apache-2.0, MSRV 1.90): pure-Rust ACID embedded key-value store, copy-on-write B+trees, MVCC, crash-safe, savepoints, multi-process access. No SQL, no FTS. [redb repo][redb-repo] [redb crate][redb-crate]
   - `fjall 3.1.13` (MIT OR Apache-2.0, MSRV 1.90): pure-Rust LSM-tree key-value engine, BTreeMap-like API, range/prefix iteration, column families, optional transactions; explicitly "not a relational database" and has no query language. [Fjall repo][fjall-repo] [fjall crate][fjall-crate]
   - `tantivy 0.27.0` (MIT, MSRV 1.88): Lucene-like full-text search library with BM25, tokenizers, phrase/prefix queries, facets, and incremental indexing. [Tantivy repo][tantivy-repo] [tantivy crate][tantivy-crate]
   - This stack has no experimental SQL compatibility risk, but Harutal would own the document schema, query layer, and consistency between the KV store and the search index (for example, rebuild the index from records after a crash).

## Comparison

| Option | Type | Version / license | SQL | Full-text search | Fit for Harutal memory |
|---|---|---|---|---|---|
| SQLite + `rusqlite` (current plan) | C SQLite bound from Rust | SQLite public domain; `rusqlite` MIT | SQLite | Mature FTS5, BM25, `snippet()`, triggers, external-content tables | Lowest risk; not pure Rust; adds a C build dependency. |
| Turso Database | Pure-Rust SQLite-compatible SQL engine | `0.8.4` (MIT) | SQLite-compatible, partial | Turso FTS via Tantivy; experimental `index_method`, no `snippet()`, manual `OPTIMIZE INDEX` | Best pure-Rust SQL candidate; pre-1.0 and FTS is experimental; isolate behind a trait. |
| SQLRite | Pure-Rust embedded SQL + vector | `0.14.0` (MIT) | Custom SQL, custom `.sqlrite` file format | BM25 FTS5-style, HNSW vectors | Interesting AI features; educational, young, not SQLite-compatible. |
| Stoolap | Pure-Rust embedded SQL | `0.5.2` (Apache-2.0) | SQL with MVCC/time-travel | None found | Young; no FTS; not a fit for memory search as-is. |
| GlueSQL + `redb` | SQL engine + KV storage | `0.21.0` (Apache-2.0) + `5.0.1` | GlueSQL SQL | None built in | Flexible engine, but still needs a separate search index. |
| `redb`/`fjall` + `tantivy` | KV storage + search library | `5.0.1` / `3.1.13` + `0.27.0` (MIT/Apache-2.0) | None | Tantivy BM25 and tokenizers | Stable pure-Rust fallback; more application-owned code and index consistency work. |

## Recommendation for Harutal

- **Keep SQLite/rusqlite as the v1 memory engine** unless "no C dependencies" is a hard product requirement. FTS5 gives Harutal BM25, snippets, transactions, and mature file handling with no experimental flags; memory entries are small and curated, so SQLite's maturity is worth more than purity here.
- **Put the store behind a narrow internal trait** (`MemoryStore` or equivalent) in `harutal-memory` so the engine can change without touching MCP tools, scope resolution, validation, or compaction hooks.
- **If pure Rust is a hard requirement, prototype Turso first.** Pin `turso = "=0.8.4"` (not a `0.9.0-pre` release), test a minimal feature set with `default-features = false` and `fts`, enable `experimental_index_method(true)`, and verify:
  - schema creation and WAL/transaction behavior on Linux, macOS, and Windows;
  - `fts_match`/`fts_score` ranking and `fts_highlight` snippets (compute excerpts in Rust because `snippet()` is absent);
  - `OPTIMIZE INDEX` maintenance and rollback behavior;
  - a single-instance lock for `~/.harutal/memory/memory.db` (Turso does not support mixed SQLite/Turso multi-process access);
  - export/backup and migration back to SQLite.
- **If SQL is not required and stable pure-Rust crates matter more than SQL, use `redb` + `tantivy`.** This avoids Turso's pre-1.0 SQL compatibility and experimental FTS flag, but moves query/schema/index-consistency work into Harutal.
- **Do not use SQLRite, Stoolap, or GlueSQL as the primary v1 store** yet: SQLRite is educational and has a custom format, Stoolap is very young and lacks FTS, and GlueSQL still needs a separate search index.
- **Revisit when Turso reaches 1.0 or its FTS index method leaves experimental status.** At that point a Turso swap should be a small change if the storage trait is already in place.

## Open questions

- Is a C SQLite dependency acceptable for the built-in memory server, or is pure Rust a hard requirement?
- If pure Rust is required: Turso + Turso FTS, Turso storage + direct Tantivy, or `redb` + `tantivy`?
- Is a single Harutal process per user-home memory database acceptable? (Turso's mixed SQLite/Turso multi-process limitation would require a file lock.)
- Should the memory DB remain readable by stock `sqlite3` after Turso adoption? Base tables should remain SQLite-file-format compatible, but FTS indexes use Turso/Tantivy rather than FTS5.

## Sources

All accessed 2026-12-22.

- [Turso README][turso-readme] — <https://github.com/tursodatabase/turso>
- [Turso COMPAT][turso-compat] — <https://github.com/tursodatabase/turso/blob/main/COMPAT.md>
- [Turso FTS docs][turso-fts] — <https://github.com/tursodatabase/turso/blob/main/docs/fts.md>
- [Turso experimental features][turso-experimental] — <https://docs.turso.tech/sql-reference/experimental-features>
- [Turso 0.7 release][turso-07] — <https://turso.tech/blog/turso-0.7.0>
- [turso crate][turso-crate] — <https://crates.io/crates/turso> (0.8.4, 2026-11-20; 0.9.0-pre.10, 2026-12-14)
- [turso Cargo.toml][turso-cargo] — <https://github.com/tursodatabase/turso/blob/main/bindings/rust/Cargo.toml>
- [Turso Rust example][turso-rust-example] — <https://github.com/tursodatabase/turso/blob/main/bindings/rust/examples/example.rs>
- [SQLRite site][sqlrite-site] — <https://www.sqlritedb.com/>
- [SQLRite repo][sqlrite-repo] — <https://github.com/joaoh82/rust_sqlite>
- [sqlrite-engine crate][sqlrite-crate] — <https://crates.io/crates/sqlrite-engine> (0.14.0, 2026-06-11)
- [Stoolap repo][stoolap-repo] — <https://github.com/stoolap/stoolap>
- [stoolap crate][stoolap-crate] — <https://crates.io/crates/stoolap> (0.5.2, 2026-12-07)
- [GlueSQL repo][gluesql-repo] — <https://github.com/gluesql/gluesql>
- [gluesql crate][gluesql-crate] — <https://crates.io/crates/gluesql> (0.21.0, 2026-11-24)
- [redb repo][redb-repo] — <https://github.com/cberner/redb>
- [redb crate][redb-crate] — <https://crates.io/crates/redb> (5.0.1, 2026-12-02)
- [Fjall repo][fjall-repo] — <https://github.com/fjall-rs/fjall>
- [fjall crate][fjall-crate] — <https://crates.io/crates/fjall> (3.1.13, 2026-10-25)
- [Tantivy repo][tantivy-repo] — <https://github.com/quickwit-oss/tantivy>
- [tantivy crate][tantivy-crate] — <https://crates.io/crates/tantivy> (0.27.0, 2026-10-17)

[turso-readme]: https://github.com/tursodatabase/turso
[turso-compat]: https://github.com/tursodatabase/turso/blob/main/COMPAT.md
[turso-fts]: https://github.com/tursodatabase/turso/blob/main/docs/fts.md
[turso-experimental]: https://docs.turso.tech/sql-reference/experimental-features
[turso-07]: https://turso.tech/blog/turso-0.7.0
[turso-crate]: https://crates.io/crates/turso
[turso-cargo]: https://github.com/tursodatabase/turso/blob/main/bindings/rust/Cargo.toml
[turso-rust-example]: https://github.com/tursodatabase/turso/blob/main/bindings/rust/examples/example.rs
[sqlrite-site]: https://www.sqlritedb.com/
[sqlrite-repo]: https://github.com/joaoh82/rust_sqlite
[sqlrite-crate]: https://crates.io/crates/sqlrite-engine
[stoolap-repo]: https://github.com/stoolap/stoolap
[stoolap-crate]: https://crates.io/crates/stoolap
[gluesql-repo]: https://github.com/gluesql/gluesql
[gluesql-crate]: https://crates.io/crates/gluesql
[redb-repo]: https://github.com/cberner/redb
[redb-crate]: https://crates.io/crates/redb
[fjall-repo]: https://github.com/fjall-rs/fjall
[fjall-crate]: https://crates.io/crates/fjall
[tantivy-repo]: https://github.com/quickwit-oss/tantivy
[tantivy-crate]: https://crates.io/crates/tantivy
