# ADR-0010: Use `rig-core` as the LLM wire layer behind `harutal-llm`

- **Status:** Superseded by [ADR 0019](0019-own-openai-wire-crate.md) (2026-12-23)

> **Superseded:** `rig-core` is removed because it includes Anthropic API/provider support and an unwanted catalog. Harutal implements its own OpenAI-compatible wire crate in `harutal-llm` using `reqwest` + `serde_json` ([ADR 0019](0019-own-openai-wire-crate.md)). The material below is retained for history.

> **V1 scope (ADR 0017):** wire layer only. Raw HTTP/SSE capture through the custom recording transport, cost/token analytics beyond reported usage, and rig catalog use are not v1. Capabilities remain live-discovery/manual per ADR 0004 as amended.
- **Date:** 2026-12-21
- **Deciders:** Harutal maintainers
- **Supersedes:** part of [ADR 0004](0004-openai-wire-protocol.md) — the "hand-roll the wire layer" implementation choice only; ADR 0004's protocol, state, replay, tools, error, and discovery decisions stand
- **Amended:** 2026-12-22 — rig's bundled model catalog is not used; capabilities come only from live discovery metadata and user entries (ADR 0004)

## Context

ADR 0004 chose a hand-rolled wire layer (`reqwest` + `serde_json` + a small SSE parser) and avoided `rig-core` based on its earlier scope and MSRV. The user directed us to evaluate `rig` first and only create and publish our own library if it is not sufficient. Research ([rig-evaluation.md](../research/rig-evaluation.md)) inspected `rig-core` 0.47.2 (the latest crates.io release, MIT, Rust 1.97.1) and found it already covers the wire-layer requirements: Chat Completions and Responses routes, custom base URLs, `store: false`, caller-built Responses input items, opaque provider items with origin tags and replay rules, lenient streaming decoders with unknown-event tolerance, typed errors with retry metadata, raw JSON-Schema function tools, and a bundled model catalog with limits, reasoning options, and modalities. A local compile spike with `rig-core = "=0.47.2"` succeeded on rustc 1.100.1.

The main caveats are that all provider modules compile unconditionally (including Anthropic, ChatGPT, and Copilot OAuth; rig issue #2237, open), MSRV is 1.97.1, the crate is on a fast 0.x cadence, its error taxonomy is transport/protocol-oriented rather than Harutal's semantic taxonomy, and per-event raw SSE capture needs a custom transport wrapper.

## Decision

- **Adopt `rig-core` 0.47.x as the wire layer, pinned exactly (`=0.47.2`), behind `harutal-llm`.** Use `default-features = false` with features `reqwest`, `rustls`, `derive`. `harutal-llm` remains the only crate that imports rig types; `harutal-core` and `harutal-agent` see only Harutal's canonical request, event, error, and capability types. A rig upgrade is an explicit change with fixture tests.
- **Use only the model/wire surface.** `OpenAIConfig` / `OpenAI` (`chat(model)`, `responses(model)`, `with_base_url`, `with_route`), `CompletionRequest`, `ToolDefinition`, `GenerationOptions`, `OpenAiOptions` / `OpenAiResponsesOptions`, `Message` / `AssistantContent::Opaque` / `Origin`, `StreamEvent`, and `ErrorReport`. Do not depend on `rig-agent`, `rig-harness`, `rig-ecs`, `rig-rmcp`, vector-store crates, or the TUI coding agent.
- **Keep Harutal's session log authoritative.** Project Harutal's append-only history into rig `Message`s; never store rig's types as the session schema. Stateless requests use `OpenAiOptions::store(false)` and no `previous_response_id` or Conversations. Pass opaque provider items verbatim through `OpenAiResponsesOptions::input`; Harutal still owns prefix digests, invalidation events, and compaction shadowing. Rig's `Origin` / `Opaque` replay rules are a cross-check, not the source of truth.
- **Record raw traffic through a custom transport.** Implement a `DynHttpClient` wrapper that tees raw request/response bytes and SSE frames into the session log, then delegates to rig's reqwest transport. `CompletionResponse.raw` supplies the terminal provider document; unmodeled stream payloads are logged as opaque. Do not rely on rig's own traffic-log feature in 0.47.x.
- **Map errors and own retries.** Convert rig's `ProviderError` / `ErrorReport` (kind, retryable, code, http_status, refusal, request_id, provider_response, rate-limit/retry-after metadata) into Harutal's semantic taxonomy. Retry policy, backoff, context-overflow recovery, and capability-mismatch handling stay in Harutal. Never auto-retry after content may have been generated.
- **Capabilities stay Harutal-owned; no bundled catalog.** Rig's bundled catalog (`Catalog` / `ModelFacts`) is not used for capability resolution. Harutal ships no model presets: only explicit live discovery metadata and user entries supply capability values. Provider-reported metadata prefills fields and never overwrites user overrides; the user fills missing details such as context window, maximum output tokens, and reasoning levels. Map rig's `OnUnsupported` policy to Harutal's visible warning/error behavior; never let a rig check silently drop a user-set option.
- **OpenAI-compatible allowlist only.** `harutal-llm` constructs only OpenAI-shaped clients and never re-exports or constructs rig's Anthropic, ChatGPT, or Copilot providers. Because rig compiles all providers unconditionally (rig#2237), the artifact contains their strings; if binary-level exclusion becomes a requirement, invoke the contingency below.
- **MSRV.** The workspace `rust-version` becomes 1.97.1 (from 1.88) to match rig-core 0.47.2. `rust-toolchain.toml` stays on stable; the local toolchain is 1.100.1.
- **Contingency — publish our own library.** If rig's unconditional provider compilation, churn, raw-capture limits, or licensing become blockers, create and publish Harutal's own wire crate (for example `harutal-llm` or a dedicated crate) under MITNC-1.0 with the same canonical boundary. Because rig types never leak past `harutal-llm`, this is a backend swap, not an agent-loop rewrite. Preserve rig's MIT notice for any derived code.

## Consequences

- Harutal avoids re-implementing the most provider-variance-prone code: lenient decoders, replay adaptation, and error classification. `harutal-llm` becomes an adapter over rig plus Harutal-specific mapping, recording, and live-discovery-only capability handling.
- The workspace gains rig-core's dependency tree and a Rust 1.97.1 minimum; binaries include all rig provider modules (audit surface and size). `cargo deny`/SBOM/license checks must include rig-core (MIT).
- Rig is on 0.x; pinning exactly and wrapping types is mandatory to avoid churn leaking into the session schema or agent loop.
- Error semantics, capability provenance, prefix invalidation, and raw capture remain our work; do not assume rig's defaults match Harutal's policy.
- The published-own-library path stays open and is the documented response if rig becomes insufficient.

## Alternatives considered

| Alternative | Why not chosen |
|---|---|
| Hand-rolled wire layer (original ADR 0004) | Duplicates rig's lenient decoders, replay rules, and error metadata; more code to test against provider variance. Kept only as the contingency crate. |
| Publish our own library now | Not needed while rig-core 0.47.2 is sufficient; building now delays Phase 1 and risks the same provider-variance work. |
| `async-openai` at runtime | Strict typed event stream errors on unknown provider events; Chat types drop `reasoning_content`. |
| `genai` | Provider sprawl, including Anthropic adapters; 0.8 was still alpha at research time. |
| `rig-agent` / `rig-harness` / `rig-ecs` | Overlap Harutal's agent loop, policy, sessions, and UI; we use only `rig-core`. |
| Unconditional full `rig` facade | Brings agent/harness/plugin crates and the coding agent; unnecessary scope. |

## References

- [rig evaluation research](../research/rig-evaluation.md) — accessed 2026-12-21
- [rig-core on crates.io](https://crates.io/crates/rig-core) — 0.47.2, MIT, published 2026-12-02
- [rig-core 0.47.2 Cargo.toml](https://github.com/0xPlaygrounds/rig/blob/v0.47.2/crates/rig-core/Cargo.toml) — features, MSRV
- [rig issue #2237](https://github.com/0xPlaygrounds/rig/issues/2237) — providers compile unconditionally (open)
- [rig PR #2888](https://github.com/0xPlaygrounds/rig/pull/2888) — Responses caller-built input, compatible providers
- [rig issue #2668](https://github.com/0xPlaygrounds/rig/issues/2668) — lenient Responses streaming
- [rig-core completion request](https://github.com/0xPlaygrounds/rig/blob/v0.47.2/crates/rig-core/src/completion/request.rs) — `CompletionRequest`, `CompletionResponse.raw`
- [rig-core OpenAI extension options](https://github.com/0xPlaygrounds/rig/blob/v0.47.2/crates/rig-core/src/providers/openai/extension/responses.rs) — `store`, `input`, reasoning options
- [rig-core error types](https://github.com/0xPlaygrounds/rig/blob/v0.47.2/crates/rig-core/src/error.rs) — `ErrorReport`, retry metadata
