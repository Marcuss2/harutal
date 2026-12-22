//! Host-side web fetch and search providers (ADR 0016).
//!
//! Owns the canonical `SearchRequest`/`SearchResponse` types, the `SearchProvider` trait,
//! the Exa adapter (first implementation), and the local fetch service with SSRF/network
//! policy. `harutal-agent` registers the code-mode bindings; `harutal-app` renders settings.
//! Provider-hosted/server-side search tools are never used.
//!
//! Scaffolding only: implementation begins after the ADRs in `docs/adr` are accepted.
