//! Built-in local-first memory server: SQLite/FTS5 store, scopes, redaction,
//! export, deletion, and the in-process MCP adapter.
//!
//! Scaffolding only: implementation begins after the ADRs in `docs/adr` are accepted.
//! Planned dependency: `rusqlite` with bundled SQLite/FTS5 (see ADR 0011).
//! A pure-Rust alternative (Turso) is evaluated in docs/research/pure-rust-sqlite-alternatives.md;
//! keep storage access behind an internal trait so the engine can change.
