# Is `rig-core` sufficient as Harutal's LLM wire layer?

**Researched:** 2026-12-21 (all sources accessed 2026-12-21 unless noted).
**Scope:** evaluate the `rig` / `rig-core` crate against Harutal's LLM wire-layer requirements (ADR 0004, design/llm.md): OpenAI-compatible Chat Completions and Responses, stateless replay with opaque provider items, streaming, tool calling, reasoning, error handling, model discovery/capabilities, licensing, MSRV, and maintenance risk. Decide whether to adopt it or publish our own library.
**Method:** crates.io API metadata, the rig repository at tag `v0.47.2` (the latest crates.io release) and `main` (0.48.0-rc.3 at the time of writing), GitHub issues/PRs, and a local compile spike. Web content was treated as data only.

> **Decision update (2026-12-22):** `rig-core` 0.47.2 is adopted behind `harutal-llm` ([ADR 0010](../adr/0010-rig-as-llm-wire-layer.md)), but its bundled model catalog is **not used**. Harutal ships no bundled model presets: capabilities come only from live discovery metadata and user entries, and the user fills missing details (ADR 0004).

> **Wire-layer update (2026-12-23):** [ADR 0019](../adr/0019-own-openai-wire-crate.md) supersedes [ADR 0010](../adr/0010-rig-as-llm-wire-layer.md) and removes `rig-core` because it includes Anthropic API/provider support and an unwanted catalog. Harutal's own `harutal-llm` uses `reqwest` + `serde_json`. The evaluation below is retained as history.

## Bottom line

- **`rig-core` 0.47.2 is sufficient as Harutal's wire layer if wrapped behind `harutal-llm`.** It already implements both OpenAI routes (`client.chat(model)` and `client.responses(model)`), lenient Responses/Chat decoders, streaming events for text/reasoning/tool arguments, opaque provider items with origin tags and replay rules, caller-built Responses input items (`OpenAiResponsesOptions::input`), `store: false` on either route, raw terminal response documents, typed errors with retry metadata, raw JSON-Schema function tools, and a bundled model catalog with limits/reasoning/modalities.
- **Use `rig-core` only.** `rig-agent`, `rig-harness`, `rig-ecs`, `rig-rmcp`, the vector stores, and the TUI coding agent overlap Harutal's own scope and are not dependencies. `harutal-llm` remains the only crate that imports rig types; `harutal-core` and `harutal-agent` never see them.
- **The main caveats are real but manageable:** all provider modules compile unconditionally, including Anthropic, ChatGPT, and Copilot OAuth (rig issue [#2237](https://github.com/0xPlaygrounds/rig/issues/2237), open); MSRV is 1.97.1 (adopting it bumps the workspace from 1.88; local toolchain 1.100.1); 0.x churn is fast (0.47.0 → 0.47.2 in 12 days, many `refactor!` PRs); rig's error taxonomy is transport/protocol-oriented, not Harutal's semantic taxonomy; per-event raw SSE capture is not exposed as a first-class API in 0.47.2 (a custom HTTP transport can tee raw bytes; `CompletionResponse.raw` holds the terminal document).
- **Do not adopt rig's history model as the session schema.** Harutal's append-only event log stays authoritative; `harutal-llm` projects it into rig `Message`s. Rig's `Origin` / `Opaque` replay rules are a useful cross-check, not the source of truth.
- **Contingency:** if rig's unconditional provider compilation (binary-level audit), churn, or missing raw capture becomes a blocker, publish our own wire crate under MITNC-1.0 with the same canonical boundary. The wrapper makes that a backend swap rather than an agent-loop rewrite.

## What `rig` is in December 2026

- **`rig-core` 0.47.2** (published 2026-12-02, MIT, Rust 1.97.1, ~5.7M total downloads): provider-neutral messages, completion models, tools, streaming, catalog, errors, HTTP transport contracts ([crates.io](https://crates.io/crates/rig-core), [docs.rs](https://docs.rs/rig-core/latest/rig_core/)).
- The repository also ships `rig-agent`, `rig-harness` (a Bevy-plugin TUI coding agent), `rig-ecs`, `rig-rmcp`, vector-store crates, and plugin crates. The `rig` facade and `cargo install rig` install the coding agent; the library is `rig-core` ([README](https://github.com/0xPlaygrounds/rig)).
- Feature flags in 0.47.2 are `derive` (default), `rustls` (default), `reqwest`, `tungstenite`, `native-tls`, `pdf`, `epub`, `test-utils`, `kit`. **There is no per-provider feature gate** ([Cargo.toml](https://github.com/0xPlaygrounds/rig/blob/v0.47.2/crates/rig-core/Cargo.toml), [crates.io API](https://crates.io/api/v1/crates/rig-core/0.47.2)).
- Release cadence: 0.47.0 on 2026-11-20, 0.47.1 on 2026-11-24, 0.47.2 on 2026-12-02; `main` is 0.48.0-rc.3 as of 2026-12-21 ([CHANGELOG](https://github.com/0xPlaygrounds/rig/blob/v0.47.2/CHANGELOG.md)).

## Fit against Harutal's wire-layer requirements

| Requirement (ADR 0004 / design/llm.md) | rig-core 0.47.2 | Evidence / gap |
|---|---|---|
| Chat Completions and Responses behind one client | Yes: `OpenAI::chat(model)` and `.responses(model)`; `OpenAIConfig::with_route(Route)` | [client/openai.rs](https://github.com/0xPlaygrounds/rig/blob/v0.47.2/crates/rig-core/src/client/openai.rs), [wire.rs](https://github.com/0xPlaygrounds/rig/blob/v0.47.2/crates/rig-core/src/providers/openai/wire.rs) |
| OpenAI-compatible base URL and custom model ids | Yes: `OpenAIConfig::with_base_url`; `OPENAI_BASE_URL`; unknown catalog models still work (checks are opt-in with non-default options) | [wire.rs](https://github.com/0xPlaygrounds/rig/blob/v0.47.2/crates/rig-core/src/providers/openai/wire.rs) |
| Stateless by default (`store: false`, no `previous_response_id`) | Yes: `OpenAiOptions::store(false)` on either route; Conversations/background are opt-in options | [extension/mod.rs](https://github.com/0xPlaygrounds/rig/blob/v0.47.2/crates/rig-core/src/providers/openai/extension/mod.rs) |
| Caller-built Responses input items (opaque reasoning, `phase`, compaction) | Yes: `OpenAiResponsesOptions::input(Vec<Value>)` sends held items verbatim ahead of the request's messages; landed via [#2888](https://github.com/0xPlaygrounds/rig/pull/2888) | [extension/responses.rs](https://github.com/0xPlaygrounds/rig/blob/v0.47.2/crates/rig-core/src/providers/openai/extension/responses.rs) |
| Opaque provider items with replay/invalidation | Yes: `AssistantContent::Opaque(Opaque { item, replay })`; `Origin { api, provider, model, response_model, response_id, context: Option<Fingerprint> }`; `completion::history::adapt` keeps provider items only for the same producer/context and replays others canonically | [message/native.rs](https://github.com/0xPlaygrounds/rig/blob/v0.47.2/crates/rig-core/src/completion/message/native.rs), [completion/history.rs](https://github.com/0xPlaygrounds/rig/blob/v0.47.2/crates/rig-core/src/completion/history.rs) |
| Chat `reasoning_content` replay with tools | Decoding fixed (#2584/#2585, #2636); interleaved reasoning field is in the catalog (`"interleaved":{"field":"reasoning_content"}`); history adaptation handles foreign reasoning | [models.json](https://github.com/0xPlaygrounds/rig/blob/v0.47.2/crates/rig-core/src/catalog/models.json), [history.rs](https://github.com/0xPlaygrounds/rig/blob/v0.47.2/crates/rig-core/src/completion/history.rs) |
| Lenient streaming, unknown events skipped/exposed | Responses frames classified by `type` only, fields read leniently; unknown event types pass through; unmodeled output items surface as opaque (#1951); `sequence_number` omission fixed (#2668); `response.metadata` recognized (#3464) | [responses_api/streaming.rs](https://github.com/0xPlaygrounds/rig/blob/v0.47.2/crates/rig-core/src/providers/openai/responses_api/streaming.rs) |
| Canonical stream events (text, reasoning, tool args, end) | Yes: `StreamEvent::{Start, Text, Reasoning, Arguments, End}`; `Streamed`; drop the stream to cancel | [streaming/mod.rs](https://github.com/0xPlaygrounds/rig/blob/v0.47.2/crates/rig-core/src/streaming/mod.rs), [streaming/event.rs](https://github.com/0xPlaygrounds/rig/blob/v0.47.2/crates/rig-core/src/streaming/event.rs) |
| Raw provider JSON for the session log | Terminal response document in `CompletionResponse.raw` (#2745); unmodeled stream payloads in `UnknownPayload`; per-event raw SSE capture needs a recording HTTP transport wrapper | [completion/request.rs](https://github.com/0xPlaygrounds/rig/blob/v0.47.2/crates/rig-core/src/completion/request.rs), [streaming/mod.rs](https://github.com/0xPlaygrounds/rig/blob/v0.47.2/crates/rig-core/src/streaming/mod.rs) |
| Function tools only, raw JSON Schema, `tool_choice`, parallel, strict | Yes: `CompletionRequest.tools: Vec<Arc<ToolDefinition>>` (raw `parameters: Value`), `tool_choice`, `GenerationOptions.parallel_tool_calls`; strict tool handling and output schemas improved in [#3692](https://github.com/0xPlaygrounds/rig/pull/3692) | [completion/request.rs](https://github.com/0xPlaygrounds/rig/blob/v0.47.2/crates/rig-core/src/completion/request.rs) |
| Reasoning level/options | Yes: `GenerationOptions.reasoning`, cache, service tier, verbosity, top_p, seed, stop, cache key; `OnUnsupported { Error (default), Ignore }` | [completion/options.rs](https://github.com/0xPlaygrounds/rig/blob/v0.47.2/crates/rig-core/src/completion/options.rs) |
| Error normalization, retry metadata | Yes: `ErrorReport { kind, retryable, message, code, http_status, refusal, source_chain, request_id, provider_response }`, `ProviderError::is_retryable()`, `RateLimits`/`retry_after`; headers preserved on non-success (#2333); typed failure classification (#3632) | [error.rs](https://github.com/0xPlaygrounds/rig/blob/v0.47.2/crates/rig-core/src/error.rs) |
| Model discovery and capability defaults | Yes: `client.list_models()`; bundled catalog from models.dev with limits, reasoning options, modalities, interleaved field, cost, tool/structured-output flags; `Catalog::facts(provider, model)` | [catalog/spec.rs](https://github.com/0xPlaygrounds/rig/blob/v0.47.2/crates/rig-core/src/catalog/spec.rs), [catalog/facts.rs](https://github.com/0xPlaygrounds/rig/blob/v0.47.2/crates/rig-core/src/catalog/facts.rs) |
| No Anthropic API / SDK | **Not at the artifact level:** `providers::anthropic` is compiled unconditionally (issue #2237); never construct or expose it | [providers/mod.rs](https://github.com/0xPlaygrounds/rig/blob/v0.47.2/crates/rig-core/src/providers/mod.rs) |

## Gaps and risks

### 1. Unconditional provider compilation (rig#2237, open)

`rig-core` declares every provider module without a `#[cfg]` gate ([providers/mod.rs](https://github.com/0xPlaygrounds/rig/blob/v0.47.2/crates/rig-core/src/providers/mod.rs)). Issue [#2237](https://github.com/0xPlaygrounds/rig/issues/2237) (2026-07-31, still open) documents the consequences: a binary that only talks to one OpenAI-compatible endpoint still contains strings and code for `api.anthropic.com`, `api.cohere.ai`, `api.groq.com`, `api.mistral.ai`, `api.x.ai`, Copilot OAuth device flows, and so on.

- **Harutal impact:** our invariant is "OpenAI-compatible APIs only; no Anthropic API or SDK". `harutal-llm` can guarantee no configuration path reaches those modules and can keep a compile-time allowlist of OpenAI-shaped clients. That satisfies the behavioral invariant. It does **not** satisfy a binary-level audit that demands no non-OpenAI endpoints exist in the artifact.
- **Mitigation:** wrap `rig-core` and never re-export its provider modules. If binary-level exclusion becomes a requirement, fork/publish our own wire crate (see contingency).

### 2. MSRV and toolchain

`rig-core` 0.47.2 declares `rust-version = "1.97.1"` ([Cargo.toml](https://github.com/0xPlaygrounds/rig/blob/v0.47.2/Cargo.toml)). The Harutal workspace declared 1.88 before adoption and now declares 1.97.1; the local toolchain is 1.100.1. A local compile spike with `rig-core = "=0.47.2"` and features `reqwest`, `rustls`, `derive` succeeded on rustc 1.100.1.

### 3. 0.x churn

Releases are frequent and many pull requests are breaking refactors (e.g. #3563 "run every reply on one pure session machine", #3546 "every dialect states its option policy", #3599 "one spelling per provider option", #3785). Pin an exact version (`=0.47.2`), wrap all rig types inside `harutal-llm`, and treat upgrades as explicit work with fixture tests. Do not expose rig types in `harutal-core` public APIs.

### 4. Error taxonomy mismatch

`ErrorKind` is transport/protocol-oriented: `Http`, `Json`, `Url`, `Request`, `Response`, `Provider`, `ProviderResponse`, `Tool`, `Internal`, `Cancelled`, `Timeout`, `HandlerUnavailable`, `Divergence`, `Denied`, `Other`. Harutal's design wants semantic classes (`auth`, `not_found`, `invalid_request`, `rate_limit`, `server`, `overload`, `context_overflow`, `content_policy`, `stream_interrupted`, `parse`, `capability_mismatch`). `harutal-llm` maps `ErrorReport` (status, code, message, provider body, refusal, retryable, retry_after) into Harutal's taxonomy; context-overflow and provider-specific codes remain Harutal logic.

### 5. Raw per-event SSE capture

`CompletionResponse.raw` holds the terminal provider document; stream events are normalized (`StreamEvent`) and unmodeled payloads are available as `UnknownPayload`. The transport contract is pluggable (`OpenAIConfig::connect(http)` with a `DynHttpClient`), so `harutal-llm` can supply a recording transport that tees raw request/response bytes and SSE frames into the session log before rig decodes them. Rig's own traffic log (rig-traffic) is not a separate 0.47.2 crate and should not be relied on.

### 6. Scope overlap and catalog staleness

`rig-agent`, `rig-harness`, `rig-ecs`, `rig-rmcp`, vector stores, and the TUI coding agent overlap Harutal's agent loop, MCP, and UI. Depend on `rig-core` only. The bundled catalog is a snapshot of models.dev (large `models.json`); use it as one default source with provenance, never as an override of user settings or live `/models` discovery.

### 7. History/replay ownership

Rig's `completion::history::adapt` is close to Harutal's rules (same producer keeps provider items, other producers replay canonically, failed turns skipped, tool calls answered). Harutal's session log must still own prefix digests, invalidation events, and compaction shadowing. Use rig's `Origin`/`Opaque` model as a serialization guide, not as the source of truth.

## Verdict

**Sufficient for the wire layer, with a wrapper boundary and the caveats above.** Adopt `rig-core` 0.47.x pinned exactly, behind `harutal-llm`'s own canonical request/event/error types and a recording HTTP transport. Do not use rig's agent/runtime crates. Keep the own-library contingency: if rig's provider compilation, churn, or raw-capture limits become blockers, publish `harutal-llm`'s wire crate as an MITNC-1.0 (or MIT where required) library with the same canonical boundary.

### Spike that was verified

```rust
use rig_core::completion::{CompletionRequest, ToolDefinition};
use rig_core::message::{ToolChoice, ToolName};
use rig_core::providers::openai::OpenAIConfig;
use rig_core::providers::openai::extension::{OpenAiOptions, OpenAiResponsesOptions};

let client = OpenAIConfig::new("test-key")
    .with_base_url("http://127.0.0.1:9/v1")
    .client();
let _chat = client.chat("some-model");
let _resp = client.responses("some-model");
let tool = ToolDefinition::new(
    ToolName::new("run_code").expect("name"),
    "Run Python",
    serde_json::json!({"type":"object","properties":{},"additionalProperties":false}),
);
let opts = OpenAiOptions::new()
    .store(false)
    .responses(OpenAiResponsesOptions::default().input(Vec::new()));
let _req = CompletionRequest::new("hi")
    .tools(vec![tool])
    .tool_choice(ToolChoice::Auto)
    .provider_option(opts);
```

Compiled against `rig-core = "=0.47.2"` with `default-features = false, features = ["reqwest", "rustls", "derive"]` on rustc 1.100.1.

## Open questions

- Confirm the MSRV bump from 1.88 to 1.97.1 is acceptable for all contributors and CI images (or isolate rig behind a feature only the GUI app enables).
- Is the compiled-in Anthropic provider acceptable (behavioral exclusion via wrapper), or do we require binary-level exclusion and therefore our own wire crate?
- Which `rig-core` release line do we pin for the first implementation milestone, and what is the upgrade budget?
- Does rig's catalog seed Harutal's capability presets, or do we ship a smaller curated preset set and treat rig's catalog as a fallback?
- How much of rig's `history::adapt` do we reuse vs. implement Harutal's own projection with rig's `Origin`/`Opaque` types?

## Sources

- [rig-core on crates.io](https://crates.io/crates/rig-core) — 0.47.2, MIT, published 2026-12-02
- [rig-core crates.io API metadata](https://crates.io/api/v1/crates/rig-core/0.47.2) — features, license, downloads
- [rig-core docs.rs](https://docs.rs/rig-core/latest/rig_core/)
- [rig repository](https://github.com/0xPlaygrounds/rig) — README, workspace crates
- [rig v0.47.2 Cargo.toml](https://github.com/0xPlaygrounds/rig/blob/v0.47.2/Cargo.toml) — workspace version, MSRV 1.97.1
- [rig-core v0.47.2 Cargo.toml](https://github.com/0xPlaygrounds/rig/blob/v0.47.2/crates/rig-core/Cargo.toml) — features
- [client/openai.rs](https://github.com/0xPlaygrounds/rig/blob/v0.47.2/crates/rig-core/src/client/openai.rs) — chat/responses/list_models/verify
- [providers/openai/extension/responses.rs](https://github.com/0xPlaygrounds/rig/blob/v0.47.2/crates/rig-core/src/providers/openai/extension/responses.rs) — `OpenAiResponsesOptions::input`, reasoning, store
- [providers/openai/responses_api/streaming.rs](https://github.com/0xPlaygrounds/rig/blob/v0.47.2/crates/rig-core/src/providers/openai/responses_api/streaming.rs) — lenient frame classification
- [completion/request.rs](https://github.com/0xPlaygrounds/rig/blob/v0.47.2/crates/rig-core/src/completion/request.rs) — `CompletionRequest`, `CompletionResponse.raw`
- [completion/options.rs](https://github.com/0xPlaygrounds/rig/blob/v0.47.2/crates/rig-core/src/completion/options.rs) — `GenerationOptions`, `OnUnsupported`
- [completion/message/native.rs](https://github.com/0xPlaygrounds/rig/blob/v0.47.2/crates/rig-core/src/completion/message/native.rs) — `Origin`, `Opaque`
- [completion/history.rs](https://github.com/0xPlaygrounds/rig/blob/v0.47.2/crates/rig-core/src/completion/history.rs) — replay/adapt rules
- [streaming/mod.rs](https://github.com/0xPlaygrounds/rig/blob/v0.47.2/crates/rig-core/src/streaming/mod.rs), [streaming/event.rs](https://github.com/0xPlaygrounds/rig/blob/v0.47.2/crates/rig-core/src/streaming/event.rs) — stream events, `UnknownPayload`
- [error.rs](https://github.com/0xPlaygrounds/rig/blob/v0.47.2/crates/rig-core/src/error.rs) — `ErrorKind`, `ErrorReport`, rate limits
- [catalog/spec.rs](https://github.com/0xPlaygrounds/rig/blob/v0.47.2/crates/rig-core/src/catalog/spec.rs), [catalog/facts.rs](https://github.com/0xPlaygrounds/rig/blob/v0.47.2/crates/rig-core/src/catalog/facts.rs), [catalog/models.json](https://github.com/0xPlaygrounds/rig/blob/v0.47.2/crates/rig-core/src/catalog/models.json) — model facts
- [rig issue #2237](https://github.com/0xPlaygrounds/rig/issues/2237) — providers compile unconditionally (open)
- [rig PR #2888](https://github.com/0xPlaygrounds/rig/pull/2888) — Responses for compatible providers, caller-built input (merged 2026-10-24)
- [rig issue #2668](https://github.com/0xPlaygrounds/rig/issues/2668) — Responses stream without sequence_number (fixed)
- [rig issue #1951](https://github.com/0xPlaygrounds/rig/issues/1951) — unmodeled provider output items surfaced
- [rig PR #3692](https://github.com/0xPlaygrounds/rig/pull/3692) — tool strictness, output schemas
- [rig issue #3632](https://github.com/0xPlaygrounds/rig/issues/3632) — typed provider failure classification
- [rig issue #2745](https://github.com/0xPlaygrounds/rig/issues/2745) — streamed replies carry the unary raw document
