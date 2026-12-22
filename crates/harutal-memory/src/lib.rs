//! Built-in local-first memory server: Turso/FTS store, scopes, redaction,
//! export, deletion, and the in-process MCP adapter.
//!
//! Scaffolding only: implementation begins after the ADRs in `docs/adr` are accepted.
//! Planned dependency: `turso` pinned to `=0.8.4` with the `fts` feature, native crate
//! (no SQLx; see ADR 0012). Keep storage access behind an internal trait so the engine
//! can change.
