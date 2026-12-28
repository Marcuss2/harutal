# ADR-0012: Memory storage engine — Turso with the native crate

- **Status:** Reopened by [ADR 0042](0042-session-memory-dict.md)

> **Post-v1 (ADR 0017):** Turso and the memory store are not implemented in v1.
- **Date:** 2026-12-22
- **Deciders:** Harutal maintainers
- **Supersedes:** none; amends the storage-engine portion of [ADR 0011](0011-builtin-memory-server.md)
- **Research:** [pure-rust-sqlite-alternatives.md](../research/pure-rust-sqlite-alternatives.md)

## Context

ADR 0011 planned SQLite WAL + FTS5 through `rusqlite` for the built-in memory tools. The user wants a database that can be statically compiled into the Harutal binary and prefers avoiding dependencies implemented in other languages. Research identified Turso Database (formerly Limbo) as the closest pure-Rust, in-process, SQLite-compatible engine; the user accepted Turso, including its FTS limitations and manual `OPTIMIZE INDEX`, and asked whether SQLx would be a better SQL layer.

Turso's core is Rust and its file format is SQLite-compatible, but it is pre-1.0 (`0.8.4` stable, `0.9.0-pre` available), and its current build graph still includes some native build steps: with minimal features, `turso 0.8.4` resolves `cc` through `aegis`/`simsimd` and `bindgen`/`clang-sys` as a build dependency; enabling FTS adds Tantivy, which pulls `zstd-sys` (C). The binary is still statically linked and has no SQLite runtime dependency, but this is not a zero-other-language build. The user accepted these native build steps for v1 on 2026-12-22; this ADR records that tradeoff.

## Decision

- **Use Turso Database as the v1 memory storage engine.** Pin `turso = "=0.8.4"` (MIT) for v1; do not track `0.9.0-pre` releases automatically. Store at `$XDG_DATA_HOME/harutal/memory/memory.db` (default `~/.local/share/harutal/memory/memory.db`) with WAL, foreign keys, one host writer, and one transaction per write plus audit event, as in ADR 0011. Keep storage behind a narrow internal trait so SQLite/other engines remain replaceable.
- **Use the native `turso` crate, not SQLx.** SQLx's SQLite mode is FFI over `libsqlite3-sys` (the SQLite C library), not a generic protocol that can target any SQLite-compatible engine; with the stock `sqlite` feature it statically builds C SQLite. Pointing `sqlite-unbundled` at Turso's `turso_sqlite3` C API layer is not viable today: `sqlx-sqlite` calls functions Turso's compatibility matrix marks missing or stub, including `sqlite3_bind_text64`/`sqlite3_bind_blob64`, `sqlite3_extended_result_codes`, `sqlite3_sql`, `sqlite3_column_database_name`/`sqlite3_column_origin_name`, `sqlite3_commit_hook`/`sqlite3_rollback_hook`/`sqlite3_update_hook`, and `sqlite3_create_collation_v2`. Mainline SQLx has no Turso driver (open issues). The third-party `sqlx-turso` crate is `0.1.0-alpha.1` (May 2026), explicitly WIP, depends on `turso =0.7.0-pre.3` while current Turso is `0.8.4`, pins `sqlx =0.9.0`, and provides its own `sqlx_turso::query!` macros rather than stock SQLx macros. For the small, stable memory schema, use the native async Turso API behind a small typed repository layer with integration tests; the repository owns SQL and row mapping, while services own scope resolution, validation, redaction, and transactions. Revisit SQLx integration only if an official, current driver appears and compile-time checked queries become valuable.
- **SQL and schema.** Keep the ADR 0011 tables (`entries`, `events`, `projects`, `shared_scopes`, `shared_memberships`, `meta`). v1 creates no secondary B-tree indexes; the only index is the FTS index used for search. Schema version remains in `meta`.
- **Full-text search.** Use Turso FTS (Tantivy) with `CREATE INDEX ... USING fts (content, tags)`, enabled via Turso's experimental `index_method` builder flag and the crate's `fts` feature. Search uses `fts_match()`, `fts_score()` (BM25), and `fts_highlight()`; because Turso has no `snippet()`, Harutal computes short excerpts in Rust from the stored entry and matched terms. Do not use SQLite FTS5 virtual tables or synchronization triggers. FTS changes become visible after `COMMIT` (no read-your-writes inside the transaction); run maintenance with manual `OPTIMIZE INDEX` after bulk imports and on a user-triggered schedule. Treat FTS failures as degraded search (fall back to a bounded `LIKE` scan) rather than a storage failure.
- **Build configuration.** Start with `turso = { version = "=0.8.4", default-features = false, features = ["fts"] }` to avoid the default `mimalloc` allocator and the sync/TLS stack. Verify the resulting dependency tree in CI; document that FTS brings Tantivy/`zstd-sys` and that `aegis`, `simsimd`, and `bindgen`/`clang-sys` may remain in the build graph. A static single binary is still the deliverable; no runtime service or shared library is required.
- **Single-process ownership.** Take an exclusive lock on the memory store for the lifetime of a Harutal process. Turso does not support mixed SQLite/Turso multi-process access; a second Harutal instance should report the store as in use rather than opening it. Export/backup remains a host action; verify that base tables can be opened by stock SQLite and that FTS indexes can be rebuilt.
- **Upgrade and fallback.** Upgrade Turso deliberately after running the memory integration suite (transactions, FTS ranking, highlight, rollback, optimize, export/import, crash recovery). If pre-1.0 reliability, experimental FTS, or native build dependencies become unacceptable, switch the storage trait implementation to `redb` + `tantivy` (configured without Tantivy's default zstd feature) or to SQLite/`rusqlite` if C SQLite is then preferred.

## Consequences

- The memory tools link Turso into the Harutal binary and do not depend on a system SQLite library or a separate process.
- Turso is pre-1.0; the exact version is pinned, and memory data must remain exportable and restorable. The storage trait keeps migration cost bounded.
- FTS relies on an experimental Turso feature and Tantivy semantics: no `snippet()`, manual `OPTIMIZE INDEX`, no read-your-writes before commit, and no SQLite FTS5 compatibility. Search ranking and snippet tests are required.
- The build is static but not strictly free of native build steps; CI must build on all supported targets and report the dependency tree. The user accepted these steps for v1; if zero C/assembly build dependencies later become a hard requirement, this decision must be reopened.
- SQLx's pool, migrations, and compile-time checked queries are not used in v1; the memory service uses explicit transactions and a small typed repository layer instead.

## Alternatives considered

| Alternative | Why not chosen |
|---|---|
| SQLite WAL + FTS5 via `rusqlite` | Most mature FTS5, but SQLite is C and requires a bundled C build; the user wants a Rust database that statically compiles into the binary. Kept as a fallback behind the storage trait. |
| SQLx with its SQLite driver | SQLx is a good toolkit, but `sqlx::sqlite` uses `libsqlite3-sys`/C SQLite, not Turso; it would undo the engine choice. |
| `sqlx-turso` | Alpha/WIP, pinned to an old `turso 0.7.0-pre.3`, third-party, and uses its own macro family; not suitable for v1. Revisit later. |
| `redb` + `tantivy` | Stable pure-Rust stack, but no SQL and requires Harutal to own schema, queries, and index consistency; fallback if Turso's build/runtime risks become blockers. |
| SQLRite, Stoolap, GlueSQL | SQLRite is educational with a custom format; Stoolap is young and lacks FTS; GlueSQL is a SQL engine without FTS. None is a better v1 memory store. |

## References

- [pure-rust-sqlite-alternatives.md](../research/pure-rust-sqlite-alternatives.md) — accessed 2026-12-22
- [ADR 0011](0011-builtin-memory-server.md)
- [design/memory.md](../design/memory.md)
- [Turso README](https://github.com/tursodatabase/turso) — accessed 2026-12-22
- [Turso compatibility](https://github.com/tursodatabase/turso/blob/main/COMPAT.md) — accessed 2026-12-22
- [Turso FTS docs](https://github.com/tursodatabase/turso/blob/main/docs/fts.md) — accessed 2026-12-22
- [Turso experimental features](https://docs.turso.tech/sql-reference/experimental-features) — accessed 2026-12-22
- [sqlx SQLite driver docs](https://docs.rs/sqlx/latest/sqlx/sqlite/) — accessed 2026-12-22
- [sqlx-turso README](https://docs.rs/crate/sqlx-turso/0.1.0-alpha.1/source/README.md) — accessed 2026-12-22
