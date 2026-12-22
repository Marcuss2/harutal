# Pure-Rust SQLite alternatives

- **Question:** Is there an embedded SQL database like SQLite but written completely in Rust, and should Harutal use one for the built-in memory server?
- **Accessed:** 2026-12-22
- **Status:** Decision recorded in [ADR 0012](../adr/0012-memory-storage-engine.md): use Turso with the native `turso` crate and a small typed repository layer, no SQLx. The user accepted the current native build steps for v1; monitor them as deferred research.

## Short answer

Yes. The closest thing to "SQLite written in Rust" is **Turso Database** (formerly Limbo): an in-process, SQLite-compatible SQL database written in Rust, MIT licensed, at stable crate version `0.8.4` (2026-11-20). It is not yet 1.0, its SQL/C API compatibility is partial, and its full-text search uses Tantivy through an **experimental** `index_method` flag rather than SQLite FTS5. Several smaller pure-Rust SQL engines exist (SQLRite, Stoolap, GlueSQL), and a stable pure-Rust stack can be assembled from `redb` (or `fjall`) plus `tantivy`, at the cost of giving up SQL.

## Findings

1. **Turso Database is the strongest pure-Rust SQLite replacement, but not a drop-in v1 dependency yet.**
   - In-process SQL database in Rust, SQLite-compatible; the README claims production use at multiple organizations, while explicitly saying it has not reached 1.0 and recommends independent backups. [Turso README][turso-readme]
   - Compatibility target tracks SQLite 3.50.4; file format is fully supported, query language and C API are partial. Guarantees include being able to go back to SQLite and opening existing SQLite files; mixed SQLite/Turso multi-process use is not supported, and text values must be valid UTF-8. [Turso COMPAT][turso-compat]
   - Stable crate `turso 0.8.4` is MIT; `0.9.0-pre.10` is a pre-release (2026-12-14). The crate has ~2.25M downloads. The 0.8.4 default features are `mimalloc` and `fts`; the 0.9 pre-release defaults add `simd` and `tls-aws-lc`. Local-only use can disable defaults and enable only `fts`. [turso crate][turso-crate] [turso Cargo.toml][turso-cargo]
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

6. **Turso is Rust-first, but its current build graph is not strictly C-free.**
   - A local `cargo tree -e normal,build` check on 2026-12-22 with `turso = { version = "=0.8.4", default-features = false, features = ["fts"] }` resolved `cc` through `aegis` and `simsimd`, `bindgen`/`clang-sys` through `turso_sdk_kit`, and `zstd-sys` through Tantivy's default zstd feature. Without `fts`, the minimal tree still showed `aegis`, `simsimd`, and `bindgen`/`clang-sys` (the default `mimalloc` was not in that minimal tree).
   - The same check against `turso 0.9.0-pre.10` with minimal features plus `fts` no longer showed `simsimd`, but still showed `aegis`/`cc`, `bindgen`/`clang-sys`, and `zstd-sys`. `turso_core`'s `rusqlite` dependency is a dev-dependency, not linked into the binary. [turso 0.8.4 dependencies][turso-core-deps] [turso_sdk_kit 0.8.4][turso-sdk-kit]
   - Turso still links statically and has no SQLite runtime library, but a strict zero-other-language build would need a different stack (for example `redb` + `tantivy` with Tantivy's default zstd feature disabled).

7. **SQLx is not a drop-in SQL layer for Turso.**
   - Stock `sqlx 0.9.1`'s SQLite driver uses `libsqlite3-sys`; its docs state that the `sqlite` feature builds SQLite 3 from bundled C source and statically links it, requiring C build tools. Using SQLx with its SQLite driver would bring back C SQLite and bypass Turso. [sqlx SQLite docs][sqlx-sqlite-docs]
   - "SQLite mode" is not a swappable backend interface: `sqlx-sqlite` is FFI over the SQLite C API and owns a `sqlite3*` handle. It calls, among others, `sqlite3_bind_text64`, `sqlite3_bind_blob64`, `sqlite3_extended_result_codes`, `sqlite3_sql`, `sqlite3_column_database_name`, `sqlite3_column_origin_name`, `sqlite3_commit_hook`, `sqlite3_rollback_hook`, `sqlite3_update_hook`, and `sqlite3_create_collation_v2`. Turso's SQLite C API compatibility layer (`turso_sqlite3`) is ongoing and its COMPAT matrix marks many of those missing or stubbed, so sqlx-sqlite cannot simply link against Turso's C API library today. [Turso COMPAT][turso-compat]
   - Mainline SQLx has no Turso/libSQL driver: the libSQL/Turso driver request in SQLx and the SQLx-backend request in Turso are open. [SQLx issue #2674][sqlx-turso-issue] [Turso issue #635][turso-sqlx-issue]
   - The third-party `sqlx-turso 0.1.0-alpha.1` (MIT OR Apache-2.0, May 2026) is explicitly WIP, depends on `sqlx =0.9.0` and `turso =0.7.0-pre.3` (older than current `0.8.4`), has ~156 downloads and an 8-star repository, and provides its own `sqlx_turso::query!` macro family rather than stock `sqlx::query!`. Its README says APIs and behavior may change before production use. [sqlx-turso crate][sqlx-turso-crate] [sqlx-turso README][sqlx-turso-readme]
   - For v1, use the native `turso` async API behind a small typed repository layer with integration tests. SQLx's pool/migrations/checked-query macros are not needed for the small memory schema; revisit only if an official, current driver appears.

## Comparison

| Option | Type | Version / license | SQL | Full-text search | Fit for Harutal memory |
|---|---|---|---|---|---|
| SQLite + `rusqlite` (fallback) | C SQLite bound from Rust | SQLite public domain; `rusqlite` MIT | SQLite | Mature FTS5, BM25, `snippet()`, triggers, external-content tables | Lowest risk; not pure Rust; adds a C build dependency. |
| Turso Database (adopted v1) | Rust-first SQLite-compatible SQL engine | `0.8.4` (MIT) | SQLite-compatible, partial | Turso FTS via Tantivy; experimental `index_method`, no `snippet()`, manual `OPTIMIZE INDEX` | Adopted in [ADR 0012](../adr/0012-memory-storage-engine.md); pre-1.0, experimental FTS, and current build graph has native steps; isolated behind a trait. |
| SQLRite | Pure-Rust embedded SQL + vector | `0.14.0` (MIT) | Custom SQL, custom `.sqlrite` file format | BM25 FTS5-style, HNSW vectors | Interesting AI features; educational, young, not SQLite-compatible. |
| Stoolap | Pure-Rust embedded SQL | `0.5.2` (Apache-2.0) | SQL with MVCC/time-travel | None found | Young; no FTS; not a fit for memory search as-is. |
| GlueSQL + `redb` | SQL engine + KV storage | `0.21.0` (Apache-2.0) + `5.0.1` | GlueSQL SQL | None built in | Flexible engine, but still needs a separate search index. |
| `redb`/`fjall` + `tantivy` | KV storage + search library | `5.0.1` / `3.1.13` + `0.27.0` (MIT/Apache-2.0) | None | Tantivy BM25 and tokenizers | Stable pure-Rust fallback; more application-owned code and index consistency work. |

## Adopted design and follow-ups

- **Adopt Turso with the native `turso` crate** (pinned `=0.8.4`, MIT, `default-features = false, features = ["fts"]`) for the v1 memory store. See [ADR 0012](../adr/0012-memory-storage-engine.md). Keep the store behind a narrow `MemoryStore` trait so SQLite/`rusqlite` or `redb` + `tantivy` remain fallbacks.
- **Do not use SQLx for v1.** Stock SQLx SQLite is C SQLite; `sqlx-turso` is alpha and pinned to an old Turso pre-release. Use the native Turso async API behind a small typed repository layer that owns SQL and row mapping; services own scope resolution, validation, redaction, and transactions.
- **FTS:** use Turso's Tantivy-backed FTS index with `experimental_index_method(true)`; use `fts_match()`/`fts_score()`/`fts_highlight()`, compute excerpts in Rust because `snippet()` is absent, and run `OPTIMIZE INDEX` manually after bulk changes or via a user-triggered maintenance action. No other secondary indexes in v1. FTS changes are visible after `COMMIT`; tests must not read FTS inside the write transaction.
- **Single-process:** take an exclusive lock on `~/.harutal/memory/memory.db` for the process lifetime; Turso does not support mixed SQLite/Turso multi-process access. Verify export/backup and that base tables remain readable by stock `sqlite3`.
- **Build caveat:** the binary is statically linked, but the current Turso graph still contains native build steps (`cc` via `aegis`/`simsimd`, `bindgen`/`clang-sys`, and `zstd-sys` through FTS). Verify this in CI and report the dependency tree. If zero C/assembly build dependencies become a hard requirement, reopen the decision and evaluate `redb` + `tantivy` configured without zstd, or SQLite/`rusqlite`.
- **Revisit:** upgrade Turso deliberately after the memory integration suite passes; evaluate `sqlx-turso` only when it is stable and tracks current Turso. Do not use SQLRite, Stoolap, or GlueSQL as the primary v1 store.

## Open questions

- Accepted: the user accepted Turso's current native build steps for v1 on 2026-12-22; monitor them and fall back to `redb` + `tantivy` if zero C/assembly build dependencies become a hard requirement.
- Should the memory DB remain readable by stock `sqlite3` after Turso adoption? Base tables should remain SQLite-file-format compatible, but FTS indexes use Turso/Tantivy rather than FTS5.
- When should `sqlx-turso` be re-evaluated? Only after it is stable and tracks current Turso; an official SQLx driver would be preferable.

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
- [Turso core dependencies][turso-core-deps] — <https://crates.io/crates/turso_core/0.8.4/dependencies>
- [Turso SDK kit 0.8.4][turso-sdk-kit] — <https://github.com/tursodatabase/turso/blob/v0.8.4/sdk-kit/Cargo.toml>
- [sqlx SQLite docs][sqlx-sqlite-docs] — <https://docs.rs/sqlx/latest/sqlx/sqlite/>
- [sqlx-turso crate][sqlx-turso-crate] — <https://crates.io/crates/sqlx-turso> (0.1.0-alpha.1, 2026-05-26)
- [sqlx-turso README][sqlx-turso-readme] — <https://docs.rs/crate/sqlx-turso/0.1.0-alpha.1/source/README.md>
- [SQLx libSQL/Turso driver issue][sqlx-turso-issue] — <https://github.com/transact-rs/sqlx/issues/2674>
- [Turso SQLx backend issue][turso-sqlx-issue] — <https://github.com/tursodatabase/turso/issues/635>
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
[turso-core-deps]: https://crates.io/crates/turso_core/0.8.4/dependencies
[turso-sdk-kit]: https://github.com/tursodatabase/turso/blob/v0.8.4/sdk-kit/Cargo.toml
[sqlx-sqlite-docs]: https://docs.rs/sqlx/latest/sqlx/sqlite/
[sqlx-turso-crate]: https://crates.io/crates/sqlx-turso
[sqlx-turso-readme]: https://docs.rs/crate/sqlx-turso/0.1.0-alpha.1/source/README.md
[sqlx-turso-issue]: https://github.com/transact-rs/sqlx/issues/2674
[turso-sqlx-issue]: https://github.com/tursodatabase/turso/issues/635
