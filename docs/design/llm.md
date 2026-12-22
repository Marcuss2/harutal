# LLM wire layer

Implements [ADR 0004](../adr/0004-openai-wire-protocol.md); wire-layer implementation in [ADR 0010](../adr/0010-rig-as-llm-wire-layer.md). Research: [openai-api.md](../research/openai-api.md), [rig-evaluation.md](../research/rig-evaluation.md), [model-discovery-capabilities-settings.md](../research/model-discovery-capabilities-settings.md).

## Canonical types

`harutal-core` owns the canonical vocabulary; adapters never leak wire shapes into the agent loop.

```rust
pub struct ModelRef { pub provider: String, pub model: String }

pub struct GenerateRequest {
    pub model: ModelRef,
    pub system: Vec<ContentBlock>,              // top-level instructions (Responses) or system message (Chat)
    pub history: Vec<HistoryItem>,              // projected session history
    pub tools: Vec<ToolSpec>,                   // only run_code in v1
    pub tool_choice: ToolChoice,                // auto | none | required | named
    pub parallel_tool_calls: bool,              // default false for the top-level run_code
    pub reasoning: Option<ReasoningSelection>,  // level from the model capability record
    pub output_limit: Option<u32>,              // run policy, clamped to model capability
    pub modalities: ModalityRequest,            // text, images, audio input; video deferred
    pub stream: bool,                           // always true in the GUI
}

pub enum StreamEvent {
    TextDelta(String),
    ReasoningDelta(String),
    ToolCallStart { id: String, name: String },
    ToolCallArgsDelta { id: String, delta: String },
    ToolCallDone { id: String, name: String, arguments: JsonValue },
    ItemDone(ProviderItem),                     // opaque, provider+model tagged
    Usage(Usage),
    Completed { finish_reason: FinishReason, response_id: Option<String> },
    Incomplete { reason: String },
    Failed(ProviderError),
    Raw(JsonValue),                             // retained for the session log
}
```

`ProviderItem` is an opaque JSON value tagged with `provider`, `model`, `protocol`, and `prefix_digest`. It stores Responses reasoning items (including `encrypted_content`), assistant `phase`, compaction items, and Chat `reasoning_content`/provider extensions. The canonical `HistoryItem` also carries a `provider_items: Vec<ProviderItem>` field so the adapter can replay them in order.

## Implementation: rig-core boundary

`harutal-llm` uses `rig-core` 0.47.x (pinned exactly; features `reqwest`, `rustls`, `derive`) as the wire implementation behind Harutal's canonical types (ADR 0010). Rig types never leave `harutal-llm`.

- **Client construction.** Build `OpenAIConfig` with the resolved base URL and credential (`with_base_url`), then `client()` or `connect(recording_transport)`. Pick the route explicitly: `client.chat(model)` for Chat Completions, `client.responses(model)` for Responses, or `OpenAIConfig::with_route` when the capability resolver chose one. Construct only OpenAI-shaped clients; never construct or re-export rig's Anthropic, ChatGPT, or Copilot providers.
- **Request mapping.** Map the canonical request to `CompletionRequest`: `chat_history` (`Message`), `preamble`, `tools: Vec<Arc<ToolDefinition>>` (raw JSON Schema), `tool_choice`, `max_tokens`, `options: GenerationOptions` (reasoning, cache, parallel tool calls, top_p, seed, stop, cache key, `on_unsupported`), and `provider_options`. Set `OpenAiOptions::new().store(false)` on both routes. Pass opaque Responses items through `OpenAiResponsesOptions::input(items)` and reasoning summary/context through the same options object. Use `additional_params` only for explicit user-provided raw parameters.
- **History and replay.** Harutal projects its append-only log into rig `Message`s; rig's `Origin` and `AssistantContent::Opaque` carry provider/model/response metadata and opaque items. Harutal decides what is replayed and emits invalidation events; rig's `completion::history::adapt` is a reference for same-producer replay, not the authority.
- **Streaming.** Consume `Model::stream` and map `StreamEvent::{Start, Text, Reasoning, Arguments, End}` to the canonical `StreamEvent`. Log unmodeled payloads as opaque. Dropping the stream cancels the request. The recording transport captures raw SSE frames before decoding; `CompletionResponse.raw` captures the terminal provider document.
- **Errors.** Map `ProviderError` / `ErrorReport` (`kind`, `retryable`, `code`, `http_status`, `refusal`, `request_id`, `provider_response`, rate-limit `retry_after`) to Harutal's taxonomy. Context-overflow and capability-mismatch classification stays in `harutal-llm`; retry and compaction decisions stay in the agent loop.
- **Capabilities.** Rig's bundled catalog (`Catalog::facts`, `ModelSpec`) supplies defaults for limits, reasoning options, modalities, interleaved reasoning field, and tool/structured-output support, with provenance. `/models` discovery and user overrides still take precedence. Map `OnUnsupported` to a visible warning/error; never silently drop a user-set option.
- **Guardrails.** `rig-agent`, `rig-harness`, `rig-ecs`, `rig-rmcp`, and vector-store crates are not dependencies. Rig's providers compile unconditionally (rig#2237); if binary-level exclusion becomes required, publish Harutal's own wire crate (ADR 0010 contingency). Workspace MSRV is 1.97.1.

## Protocol selection

`api = "auto"` resolves using the model capability record:

1. If the model declares `api = "responses"` and the route supports it → Responses.
2. If the model declares `api = "chat_completions"` → Chat Completions.
3. If the model needs Responses-only features (e.g., tool calling on a model that requires Responses, `reasoning.effort = "max"`, reasoning summaries) → Responses if supported, otherwise fail with an actionable error.
4. Otherwise, if the route is known to support Responses (OpenAI preset, vLLM/LM Studio/OpenRouter/DeepSeek/Fireworks/Ollama where advertised) → Responses; else Chat Completions.
5. A configured `api` always wins. A structured "unsupported endpoint/parameter" error may trigger a one-time Responses → Chat fallback only when the request is losslessly expressible in Chat; log a warning and record evidence. Never blind-fallback on generic 400s.

## Chat Completions adapter

- Request: `messages[]` (system/developer, user, assistant, tool), `tools[].function`, `tool_choice`, `parallel_tool_calls`, `max_completion_tokens` or `max_tokens` per compat, `reasoning_effort` where supported, `stream: true`, `stream_options: {include_usage: true}` where supported.
- Response: `choices[0].message`; assistant `tool_calls[]` → canonical tool calls; `reasoning_content`/provider extension → opaque `ProviderItem` plus a reasoning block for the UI.
- Tool result: `{role: "tool", tool_call_id, content}`. Only the outer `run_code` result is sent; nested program calls are not.
- Streaming: `chat.completion.chunk`; `choices[].delta.content`/`reasoning_content`/`tool_calls[].function.arguments`; final `finish_reason`; usage in the final chunk (or with `include_usage`); ends with `data: [DONE]`.
- Model-specific restrictions: newer OpenAI models reject tool calling in Chat unless `reasoning_effort = "none"`; route those to Responses. DeepSeek/Together thinking mode with tools requires replaying `reasoning_content`; the adapter enforces it.

## Responses adapter

- Request: `input` item array (messages, `function_call`, `function_call_output`, reasoning items), top-level `instructions` for the system prompt, `tools[]` (flat function tools), `tool_choice`, `parallel_tool_calls`, `max_output_tokens`, `reasoning: {effort, summary?, context?}`, `store: false`, `stream: true`.
- Response: `output[]` typed items; `message` items contain `output_text`/refusal parts; `function_call` items carry `call_id`, `name`, `arguments`; `reasoning` items carry `summary` and `encrypted_content`. Preserve every output item in order as `ProviderItem`.
- Tool result: `{type: "function_call_output", call_id, output}`; `output` may be a string or content parts (images/files) where the model supports it.
- Streaming: typed SSE events with `sequence_number`; handle `response.created`, `response.in_progress`, `response.output_item.added/done`, `response.content_part.added/done`, `response.output_text.delta/done`, `response.function_call_arguments.delta/done`, `response.reasoning_summary_text.delta`, `response.reasoning_text.delta`, `response.completed/incomplete/failed`, `error`. No `[DONE]`.
- Stateless replay: `store: false`; no `previous_response_id`/Conversations in v1. Replay all output items (including encrypted reasoning and assistant `phase`) in order on the same provider/model/prefix. On model-family/protocol switch or history edit, drop/invalidate provider reasoning items and log a warning.
- Do not enable hosted tools (web search, file search, code interpreter, MCP, computer use, image generation); they bypass Harutal's policy pipeline. Video is a `video_read` hosted tool, so it is out of scope; audio output is Chat-only and deferred.

## Reasoning

- Model capability record: `supported`, `kind` (toggle/effort/budget/effort_and_budget), `levels` (ordered), `default`, `always_on`, `wire` mapping, `stream_field`, `interleaved`, `context` support, `summary` support, `encrypted_items`.
- The agent's selected level is policy, validated against the effective capability record. If the level is unavailable, refuse or warn visibly; never silently map except through the declared `wire` mapping.
- Responses: `reasoning.effort`; `reasoning.summary` and `reasoning.context` are optional capability-gated settings. `reasoning.mode` (standard/pro) is optional.
- Chat: `reasoning_effort` where supported; DeepSeek `thinking` and provider extensions through wire mapping only, not provider-specific code paths in the agent loop.
- Reasoning tokens count toward output and context; usage records `reasoning_tokens` when reported.
- Mid-conversation `configuration_update` is not in v1; a settings change starts a new prefix and may invalidate reasoning items (logged).

## Tool calling

- Only function tools; `run_code` is the sole tool in v1. Hosted tools are disabled.
- Strict schemas: send `strict: true` only when the model capability says strict tool schemas are supported and the schema is normalized (all properties required, `additionalProperties: false`, optional as nullable). Otherwise send non-strict and validate arguments in the host.
- Tool arguments are untrusted JSON; parse and validate against the schema before execution. Invalid arguments are a tool error, not a host panic.
- Parallel top-level calls: default `parallel_tool_calls: false`; if a provider ignores it and returns multiple `run_code` calls, execute them serially and return all results in order.
- Tool results: the outer `run_code` result only. Nested host/MCP calls are logged as child events, not sent to the model.
- Reasoning items must accompany tool outputs in Responses; the adapter preserves order.

## Streaming implementation

- One SSE parser handles both dialects: accumulate `event:` (optional) and `data:` lines; ignore comments/keepalive; dispatch by JSON `type` (Responses) or chunk `object` (Chat); handle `[DONE]` (Chat) and terminal events (Responses).
- Keep raw JSON for each event in the session log (bounded/coalesced for text deltas); project to canonical events.
- Unknown event types are logged and skipped, never fatal.
- Partial text is provisional until `response.completed` or Chat `finish_reason`. A stream ending without a terminal event is an interrupted response.
- Assemble tool arguments at the done event / `finish_reason: "tool_calls"`; reject malformed JSON with a typed error.
- Request usage: Chat `stream_options.include_usage` where supported; Responses usage in `response.completed`.
- Cancellation: abort the HTTP request/stream on user cancel or timeout; no background task leaks. Bounded connect/read/total timeouts. `background: true` is deferred.
- Ignore obfuscation fields in canonical output; consider disabling to reduce bytes where supported.

## State, replay, and compaction

- Harutal always sends the projected history; no provider-side state in v1.
- Opaque provider items are stored with provider/model/protocol/prefix tags. Replay verbatim in order on the same provider/model/prefix.
- On model-family switch, protocol switch, or history edit (compaction, pruning, instruction change), provider reasoning items are invalidated; emit a new event shadowing the old one and log a warning. Never mutate historical events.
- Harutal's compaction is authoritative. Provider `/responses/compact` or `context_management` are opt-in per-provider/agent capabilities (default off in v1; [open question 17](../open-questions.md)): rig-core 0.47.2 exposes the request shape and opaque compaction items. If enabled, treat returned items as opaque, do not prune a standalone compact window, restate settings after compaction, invalidate items on model/protocol switch, and fall back to local compaction if the gateway drops them. See [compaction-methods.md](../research/compaction-methods.md).
- Prior input tokens are still billed when using `previous_response_id`; Harutal's stateless replay has predictable billing.

## Errors and retries

Normalize:

- OpenAI `{error:{message,type,param,code}}`;
- Responses HTTP 200 with `status: "failed"` and `error` in the body;
- streaming `error` events and `response.failed`;
- OpenRouter `error_type`;
- provider-specific codes/messages (DeepSeek context overflow, Fireworks truncation, etc.).

Taxonomy: `auth`, `not_found`, `invalid_request`, `rate_limit` (honor `Retry-After`), `server`, `overload`, `context_overflow`, `content_policy`, `stream_interrupted`, `parse`, `cancelled`, `timeout`, `capability_mismatch`.

Retries: only transient failures before any response/content, bounded exponential backoff with jitter. Never auto-retry a request that may have been billed/generated unless policy allows. A context-overflow error triggers one compaction retry (ADR 0007). Optional-feature 400s produce an actionable error naming the parameter and offer "disable this capability for this model" rather than a silent retry. Redact secrets and signed URLs.

## Model discovery

- Explicit `GET {base}/models` with Bearer auth; parse standard `{object:"list", data:[...]}`; tolerate missing/extra fields.
- Enrich when present (DeepSeek, OpenRouter, Ollama `/api/show`, vLLM, LM Studio native endpoints). OpenAI/Ollama/vLLM/LM Studio often return bare IDs; rely on presets + user overrides.
- Bounded: 15 s timeout, 4 MiB response cap, 5,000 models max, one page unless explicitly supported. Cache in `cache/models.json` with `fetched_at`, endpoint, ETag, and recognized fields. Discovery is manual by default; optional startup/24h.
- Manual model entry is always available. Every discovered value is a default with provenance, never a lock-in.

## Tests

Recorded fixture tests for both SSE dialects and provider quirks:

- Responses reasoning item + encrypted content replay with tool outputs.
- Chat DeepSeek `reasoning_content` replay with tools.
- OpenRouter stateless 400 on `store: true`/`previous_response_id`.
- Fireworks usage in final chunk.
- Ollama base64-only images and missing `tool_choice`.
- vLLM `previous_response_id` capability flag.
- Responses compaction item replay and gateway drop.
- Unknown event tolerance, stream ending without terminal event, malformed tool arguments.
- Error normalization for 401/404/429/5xx, context overflow, and provider-specific error bodies.
