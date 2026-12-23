# ADR-0019: Own OpenAI-compatible wire crate (drop rig-core)

- **Status:** Accepted
- **Date:** 2026-12-23
- **Deciders:** Harutal maintainers
- **Amends:** [ADR 0004](0004-openai-wire-protocol.md) (wire-layer implementation), [ADR 0015](0015-audio-video-support.md), [ADR 0018](0018-v1-image-input.md)
- **Supersedes:** [ADR 0010](0010-rig-as-llm-wire-layer.md) — adoption of `rig-core`
- **Research:** [openai-api.md](../research/openai-api.md), [rig-evaluation.md](../research/rig-evaluation.md)

## Context

ADR 0010 adopted `rig-core` 0.47.2 as the wire layer behind `harutal-llm` because it covered Chat Completions and Responses, lenient streaming, and error metadata. User review rejected that dependency: `rig-core` brings in support for the Anthropic API (and compiles other provider modules unconditionally), which conflicts with Harutal's MITNC-1.0 no-Anthropic rule and its OpenAI-compatible-only invariant. Its bundled catalog is also unwanted.

ADR 0004 originally chose a hand-rolled wire layer using `reqwest` + `serde_json` + a small SSE parser; that is again the chosen approach.

## Decision

- **Drop `rig-core` completely.** Remove it from the workspace, lockfile, crate manifests, docs, and tests. The workspace must not depend on any crate that includes Anthropic API/client code, and must not expose or import Anthropic SDKs.
- **Implement the wire layer in our own separate crate, `harutal-llm`.** It is the only crate that owns HTTP and wire JSON/SSE handling; `harutal-core` and `harutal-agent` continue to see only Harutal's canonical request, event, content, error, and capability types. `harutal-llm` depends on `reqwest` 0.13 (rustls, json, stream features), `serde_json`, and a small hand-rolled SSE parser; no other LLM crate is a dependency.
- **API handling only; no catalog.** The crate implements only OpenAI-compatible Chat Completions and Responses request/response handling and explicit `GET /models` discovery transport. It contains no model catalog, no bundled presets, no pricing table, no provider metadata tables, and no agent loop. Capability parsing comes only from explicit discovery metadata and user entries (ADR 0004); there is no catalog lookup.
- **Own the protocol details.** Request serialization (messages/input items, function tools, images, reasoning controls), streamed text/reasoning/tool-call handling, opaque provider-item capture and replay rules, lenient unknown-event skipping, HTTP/error normalization, and timeouts live in `harutal-llm` under Harutal's canonical types. Retry policy, Stop, compaction, and capability validation remain Harutal-owned as specified in [design/llm.md](../design/llm.md).
- **No Anthropic code path.** No Anthropic endpoints, headers, SDKs, response formats, or provider modules are implemented, tested, or bundled. Tests use recorded Chat/Responses fixtures or a fake HTTP transport; no live API key is required.
- **License and dependency checks.** `cargo deny`/license checks must keep `rig-core` and any Anthropic SDK out of the dependency graph.

## Consequences

- Harutal owns more wire code and fixture tests for two protocol dialects, provider quirks, SSE edge cases, and error mapping. This is the cost of excluding Anthropic provider code and staying in full control of the wire boundary.
- The dependency graph is smaller in provider surface and contains no Anthropic API client; `reqwest` (rustls) and `serde_json` remain required.
- The workspace MSRV returns to the pre-rig 1.88 baseline; dependency MSRV checks remain part of CI. `rig-core`'s 1.97.1 requirement is no longer inherited.
- Canonical boundary stability is unchanged: swapping/expanding protocol support later does not change `harutal-core`, `harutal-agent`, or the session schema.

## Alternatives considered

| Alternative | Why not chosen |
|---|---|
| Keep `rig-core` 0.47.2 | Includes Anthropic API/provider support and compiles provider modules unconditionally; violates the no-Anthropic rule and adds unwanted catalog/surface. |
| `async-openai` at runtime | Strict typed event stream rejects unknown provider events; Chat types drop `reasoning_content`. |
| `genai` | Provider sprawl including Anthropic adapters; wrong scope for OpenAI-compatible-only v1. |
| Publish a separate generic LLM crate now | Premature; an internal `harutal-llm` crate with the same canonical boundary is enough for v1 and can be split/published later if useful. |
| Keep a hand-written wire layer only in `harutal-agent` | Blurs boundaries and makes protocol testing harder; a separate `harutal-llm` crate is cleaner. |

## References

- [ADR 0004](0004-openai-wire-protocol.md) — protocols, statelessness, tools, capabilities
- [ADR 0010](0010-rig-as-llm-wire-layer.md) — superseded
- [openai-api.md](../research/openai-api.md), [rig-evaluation.md](../research/rig-evaluation.md)
- [design/llm.md](../design/llm.md), [design/skills-and-config.md](../design/skills-and-config.md)
