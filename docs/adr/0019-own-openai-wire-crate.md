# ADR-0019: Own OpenAI-compatible wire crate

- **Status:** Accepted
- **Date:** 2026-12-23
- **Deciders:** Harutal maintainers
- **Amends:** [ADR 0004](0004-openai-wire-protocol.md) (wire-layer implementation), [ADR 0015](0015-audio-video-support.md), [ADR 0018](0018-v1-image-input.md)
- **Amended by:** [ADR 0027](0027-compaction-stateful-shell-credentials-corrections.md) — workspace MSRV tracks the current stable toolchain
- **Research:** [openai-api.md](../research/openai-api.md)

## Context

Harutal must support OpenAI-compatible Chat Completions and Responses without carrying third-party LLM SDKs that include non-OpenAI provider integrations, Anthropic API code, bundled catalogs, or provider sprawl. The user requires keeping these out of the product, codebase, and documentation. The wire layer also needs to fit Harutal's canonical boundary, replay rules, Stop/retry semantics, image input, and explicit discovery.

ADR 0004 chose a hand-written wire layer using `reqwest` + `serde_json` + a small SSE parser. That remains the approach.

## Decision

- **Implement the wire layer in our own separate crate, `harutal-llm`.** It is the only crate that owns HTTP and wire JSON/SSE handling; `harutal-core` and `harutal-agent` continue to see only Harutal's canonical request, event, content, error, and capability types. `harutal-llm` depends on `reqwest` 0.13 (rustls, json, stream features), `serde_json`, and a small hand-rolled SSE parser; no LLM SDK is a dependency.
- **API handling only; no catalog.** The crate implements only OpenAI-compatible Chat Completions and Responses request/response handling plus explicit `GET /models` discovery transport. It contains no model catalog, no bundled presets, no pricing table, no provider metadata tables, and no agent loop. Capability parsing comes only from explicit discovery metadata and user entries (ADR 0004); there is no catalog lookup.
- **Own the protocol details.** Request serialization (messages/input items, function tools, images, reasoning controls), streamed text/reasoning/tool-call handling, opaque provider-item capture and replay rules, lenient unknown-event skipping, HTTP/error normalization, and timeouts live in `harutal-llm` under Harutal's canonical types. Retry policy, Stop, compaction, stateful chain lifecycle (ADR 0026), and capability validation remain Harutal-owned as specified in [design/llm.md](../design/llm.md).
- **No non-OpenAI provider code or SDKs.** No Anthropic endpoints, headers, SDKs, response formats, or provider modules are implemented, tested, or bundled. Tests use recorded Chat/Responses fixtures or a fake HTTP transport; no live API key is required.
- **License and dependency checks.** `cargo deny`/license checks keep Anthropic SDKs and third-party LLM provider bundles out of the dependency graph.

## Consequences

- Harutal owns more wire code and fixture tests for two protocol dialects, provider quirks, SSE edge cases, and error mapping. This is the cost of keeping third-party SDKs and non-OpenAI provider code out of the product.
- The dependency graph stays small: `reqwest` (rustls), `serde_json`, and the standard Rust ecosystem.
- The workspace MSRV tracks the current stable Rust toolchain (`1.100.1` at this time); pinned eframe 0.38.1 needs Rust 1.95 and `monty`/`monty-pool` 1.7.0 need Rust 1.98, so older compilers are not supported. Dependency MSRV checks remain part of CI.
- Canonical boundary stability is unchanged: swapping/expanding protocol support later does not change `harutal-core`, `harutal-agent`, or the session schema.

## Alternatives considered

| Alternative | Why not chosen |
|---|---|
| Third-party LLM SDK at runtime | Brings non-OpenAI providers, unwanted catalogs, extra dependencies, and provider sprawl; also risks Anthropic code. |
| `async-openai` at runtime | Strict typed event stream rejects unknown provider events; Chat types drop `reasoning_content`. |
| `genai` | Provider sprawl including Anthropic adapters; wrong scope for OpenAI-compatible-only v1. |
| Publish a separate generic LLM crate now | Premature; an internal `harutal-llm` crate with the same canonical boundary is enough for v1 and can be split/published later if useful. |
| Keep a hand-written wire layer only in `harutal-agent` | Blurs boundaries and makes protocol testing harder; a separate `harutal-llm` crate is cleaner. |

## References

- [ADR 0004](0004-openai-wire-protocol.md) — protocols, state, reasoning replay, tools, capabilities
- [ADR 0025](0025-block-scoped-reasoning-and-reminders.md), [ADR 0026](0026-stateful-responses.md)
- [openai-api.md](../research/openai-api.md)
- [design/llm.md](../design/llm.md), [design/skills-and-config.md](../design/skills-and-config.md)
