# ADR-0004: OpenAI Chat Completions and Responses layer

- **Status:** Proposed (wire-layer implementation superseded in part by [ADR 0010](0010-rig-as-llm-wire-layer.md))
- **Date:** 2026-12-21
- **Deciders:** Harutal maintainers
- **Supersedes:** none
- **Amended by:** [ADR 0010](0010-rig-as-llm-wire-layer.md) — uses `rig-core` behind `harutal-llm` instead of a hand-rolled wire layer

## Context

Harutal supports only OpenAI-compatible Chat Completions and Responses APIs. The two APIs have different request/response shapes, streaming dialects, tool-call encodings, reasoning-item rules, and provider support. Harutal owns conversation state and compaction. Research: [openai-api.md](../research/openai-api.md), [model-discovery-capabilities-settings.md](../research/model-discovery-capabilities-settings.md).

## Decision

- **One canonical model, two wire adapters.** `harutal-core` owns canonical messages, content blocks, tool specs, usage, capabilities, and stream events. `harutal-llm` implements `ChatCompletionsAdapter` and `ResponsesAdapter` behind one provider trait. Adapters are the only code that knows wire field names.
- **Wire layer: `rig-core` behind `harutal-llm` ([ADR 0010](0010-rig-as-llm-wire-layer.md)).** `harutal-llm` wraps `rig-core` 0.47.x pinned exactly, using only its OpenAI-compatible Chat/Responses model surface, and keeps the canonical types and raw capture in Harutal's hands via a recording HTTP transport. `harutal-core` and `harutal-agent` never see rig types. Do not depend on `async-openai` at runtime (its typed event stream errors on unknown provider events and its Chat types drop `reasoning_content`); use it only as a schema/fixture reference. Do not use `rig-agent`, `rig-harness`, or `rig-ecs`. Do not add `genai` (provider sprawl and Anthropic adapters).
- **Protocol selection.** Default `auto`: prefer **Responses** when the route/model capability record says it is supported (OpenAI preset; models that require Responses for tool calling), otherwise **Chat Completions**. Expose per-provider and per-model overrides. Do not blind-fallback on generic 400s; only fall back from Responses to Chat when the provider advertises Chat only, the user configured it, or a structured "unsupported endpoint/parameter" error occurs and the request is losslessly expressible in Chat (no reasoning items, hosted tools, or state). Record the fallback as evidence.
- **Stateless by default.** Harutal owns conversation state: send the projected history every request, set `store: false` on Responses, and do not use `previous_response_id` or Conversations in v1. Provider-side state, background mode, and provider-side compaction are not used.
- **Opaque provider items.** Store Responses reasoning items (including `encrypted_content`), assistant `phase`, and Chat `reasoning_content` as opaque records tagged with provider, model, protocol, and prefix digest. Replay them verbatim in order when the same provider/model/prefix continues. On model-family/protocol switch or history edit (compaction/pruning/instruction change), drop or invalidate them and emit a new event shadowing the old one; never mutate historical events.
- **Reasoning replay.** Responses: replay reasoning items with tool outputs. Chat: for providers that require prior `reasoning_content` when tools are present (DeepSeek, Together), the adapter serializes it using the model's wire mapping; missing required reasoning is a clear error, not a provider 400.
- **Tools: function tools only.** The only model-visible tool is `run_code`. Do not enable OpenAI-hosted tools (web search, code interpreter, MCP, computer use, image generation); they bypass Harutal's policy pipeline. Map `run_code` to Responses `{type:"function", name, description, parameters}` and Chat `{type:"function", function:{...}}`. Send `strict: true` only when the model supports it and the schema is normalized; otherwise validate arguments host-side. Cap top-level parallel tool calls; if a model returns multiple `run_code` calls, execute them serially and log each.
- **Streaming.** Support both SSE dialects: Chat chunks ending in `data: [DONE]`; Responses typed semantic events with `sequence_number` and terminal `response.completed`/`incomplete`/`failed`/`error`. Treat streamed text as provisional until the terminal event; assemble tool arguments at the done event; capture raw JSON; skip/log unknown events rather than failing; collect usage; detect streams that end without a terminal event; cancel the HTTP request/stream on abort or timeout.
- **Capability record** (preset < `/models` discovery < user override, with provenance) covers protocol, statefulness, reasoning levels/wire mapping/replay requirements, tools (`tool_choice`, parallel, strict), structured outputs per protocol, modalities (URL/base64/file_id, audio in/out), streaming usage, developer-role handling, error shape, and silent-ignore flags. Never infer capability from a provider silently accepting a field. Provider-side compaction is not a capability Harutal uses or probes.
- **Errors and retries.** Normalize `{error:{message,type,param,code}}`, Responses failed status/error events, and OpenRouter `error_type`. Classify auth, not-found, invalid request, rate limit (honor `Retry-After`), server/overload, context overflow, refusal, stream interruption, and parse errors. Retry only transient failures before any response/content, with bounded exponential backoff and jitter; never auto-retry a request that may have been billed/generated unless policy allows. A context-overflow error triggers one compaction retry (ADR 0007). Redact secrets and signed URLs.
- **Model discovery.** Explicit `GET {base}/models`; parse the standard `{data:[...]}` shape, enrich when providers add metadata (DeepSeek/OpenRouter), cache in `cache/models.json`, and always allow manual model entry. Every discovered value is a default, never a lock-in.
- **Compaction is Harutal-owned only.** Harutal supports OpenAI-compatible Chat Completions and Responses APIs and does not use provider-side compaction (`/responses/compact`, `context_management`, or provider compaction items). All compaction is performed by Harutal (ADR 0007) and is deterministic, auditable, and replayable. An unknown provider-emitted item is logged and dropped on replay, never relied on.
- **Multimodal:** image input via Chat `image_url` / Responses `input_image`; audio input where supported; audio output and video are deferred (video is a Responses `video_read` tool, not a content part). Capability flags gate attachments.
- **Mid-conversation `configuration_update`** is not in v1; a settings change starts a new prefix and may invalidate reasoning items (logged).
- **Tests:** recorded fixture tests for both SSE dialects and provider quirks (DeepSeek `reasoning_content` replay with tools, OpenRouter stateless 400, Fireworks usage-in-final-chunk, Ollama base64-only images, vLLM `previous_response_id`, unknown Responses item and unknown-event tolerance).

## Consequences

- Provider quirks are isolated in adapters and capability wire mappings; the agent loop sees one canonical event stream.
- Harutal is portable across Chat-only gateways and Responses-capable providers; switching providers may drop opaque reasoning items and is logged.
- The session log stores raw provider JSON and opaque items; export/redaction must treat them as sensitive user-derived data.
- The wire layer pins a fast-moving 0.x crate (`rig-core`) behind `harutal-llm`; rig upgrades are explicit work with fixture tests, and its unconditional provider modules (including Anthropic) are never constructed or exposed (rig#2237).
- Hosted OpenAI tools are intentionally unavailable; MCP and host tools go through code mode and Harutal's policy.

## Alternatives considered

| Alternative | Why not chosen |
|---|---|
| `async-openai` at runtime | Typed stream errors on unknown provider events; drops `reasoning_content`; provider variance is high. |
| `genai` | Provider sprawl including Anthropic adapters (license/scope conflict). |
| Hand-rolled wire layer | Replaced by ADR 0010: `rig-core` already covers lenient decoding, replay, errors, and the model catalog; keeping our own duplicates the most provider-variance-prone code. |
| `rig-agent` / `rig-harness` | Overlap Harutal's agent loop, policy, sessions, and UI; only `rig-core` is used. |
| Responses only | Many OpenAI-compatible gateways are Chat-only; newer models may require Responses, so both are needed. |
| Chat Completions only | Responses is recommended for new work; reasoning items/effort, hosted features, and newer model tool calling require it. |
| Stateful `previous_response_id` | Provider retention (30-day default), portability, compaction control, and privacy; Harutal owns state. |
| Provider-side compaction as primary | Gateways drop or translate it; Harutal's append-only compaction is deterministic and portable. |
| Hosted tools | Bypass Harutal's policy/approval/logging; code mode is the only tool surface. |

## References

- [OpenAI API research](../research/openai-api.md) — accessed 2026-12-21
- [Migrate to the Responses API](https://developers.openai.com/api/docs/guides/migrate-to-responses) — accessed 2026-12-21
- [Function calling](https://developers.openai.com/api/docs/guides/function-calling) — accessed 2026-12-21
- [Reasoning models](https://developers.openai.com/api/docs/guides/reasoning) — accessed 2026-12-21
- [Streaming API responses](https://developers.openai.com/api/docs/guides/streaming-responses) — accessed 2026-12-21
- [Conversation state](https://developers.openai.com/api/docs/guides/conversation-state) — accessed 2026-12-21
- [Model discovery research](../research/model-discovery-capabilities-settings.md)
- [rig evaluation research](../research/rig-evaluation.md) — accessed 2026-12-21
- [ADR 0010: rig-core as the LLM wire layer](0010-rig-as-llm-wire-layer.md)
