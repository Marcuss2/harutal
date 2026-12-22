# LLM wire layer

Implements [ADR 0004](../adr/0004-openai-wire-protocol.md), [ADR 0015](../adr/0015-audio-video-support.md); wire-layer implementation in [ADR 0010](../adr/0010-rig-as-llm-wire-layer.md). Research: [openai-api.md](../research/openai-api.md), [rig-evaluation.md](../research/rig-evaluation.md), [model-discovery-capabilities-settings.md](../research/model-discovery-capabilities-settings.md).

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
    pub modalities: ModalityRequest,            // text, images, audio in/out; video input is sampled frames as images
    pub stream: bool,                           // always true in the GUI
}

pub enum StreamEvent {
    TextDelta(String),
    ReasoningDelta(String),
    AudioDelta { data: Vec<u8>, transcript_delta: Option<String> }, // Chat audio output (ADR 0015)
    AudioDone { attachment_id: String },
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

`ProviderItem` is an opaque JSON value tagged with `provider`, base URL/route, `model`, `protocol`, `prefix_digest`, and the detected reasoning carrier. It stores autodetected Responses reasoning items (including `encrypted_content`), assistant `phase`, and Chat `reasoning_content`, `reasoning`, `reasoning_text`, `reasoning_details`, `reasoning_opaque`, and provider extensions. The canonical `HistoryItem` also carries a `provider_items: Vec<ProviderItem>` field so the adapter can replay them in order. Items are sensitive user-derived data.

## Implementation: rig-core boundary

`harutal-llm` uses `rig-core` 0.47.x (pinned exactly; features `reqwest`, `rustls`, `derive`) as the wire implementation behind Harutal's canonical types (ADR 0010). Rig types never leave `harutal-llm`.

- **Client construction.** Build `OpenAIConfig` with the resolved base URL and credential (`with_base_url`), then `client()` or `connect(recording_transport)`. Pick the route explicitly: `client.chat(model)` for Chat Completions, `client.responses(model)` for Responses, or `OpenAIConfig::with_route` when the capability resolver chose one. Construct only OpenAI-shaped clients; never construct or re-export rig's Anthropic, ChatGPT, or Copilot providers.
- **Request mapping.** Map the canonical request to `CompletionRequest`: `chat_history` (`Message`), `preamble`, `tools: Vec<Arc<ToolDefinition>>` (raw JSON Schema), `tool_choice`, `max_tokens`, `options: GenerationOptions` (reasoning, cache, parallel tool calls, top_p, seed, stop, cache key, `on_unsupported`), and `provider_options`. Set `OpenAiOptions::new().store(false)` on both routes. Keep the system prompt and tool definitions at the front, keep history append-only, and put volatile reminders after it. Send `prompt_cache_key` only where the capability record says it is supported. Pass opaque Responses items through `OpenAiResponsesOptions::input(items)` and reasoning summary/context through the same options object. Use `additional_params` only for explicit user-provided raw parameters.
- **History and replay.** Harutal projects its append-only log into rig `Message`s; rig's `Origin` and `AssistantContent::Opaque` carry provider/model/response metadata and opaque items. Harutal decides what is replayed and emits invalidation events; rig's `completion::history::adapt` is a reference for same-producer replay, not the authority.
- **Streaming.** Consume `Model::stream` and map `StreamEvent::{Start, Text, Reasoning, Arguments, End}` to the canonical `StreamEvent`. Log unmodeled payloads as opaque. Dropping the stream cancels the request. Stop interrupts the HTTP stream or any retry/backoff wait immediately. The recording transport captures raw SSE frames before decoding; `CompletionResponse.raw` captures the terminal provider document. **Media beyond rig:** pinned `rig-core` 0.47.2 drops Chat `delta.audio.data` bytes and does not encode Responses audio input; `harutal-llm` parses those raw SSE frames and implements the wire additions required by ADR 0015, with fixtures proving bytes/transcript preservation.
- **Errors.** Map `ProviderError` / `ErrorReport` (`kind`, `retryable`, `code`, `http_status`, `refusal`, `request_id`, `provider_response`, rate-limit `retry_after`) to Harutal's taxonomy. Context-overflow and capability-mismatch classification stays in `harutal-llm`; retry and compaction decisions stay in the agent loop.
- **Capabilities (live discovery only).** There is no bundled model preset catalog, and `rig-core`'s bundled catalog (`Catalog::facts`, `ModelSpec`) is not used. Explicit live discovery adapters (for example DeepSeek `/models`, llama.cpp `/props` + `/v1/models`, LiteLLM `/model/info`, LM Studio `/api/v1/models`, Ollama `/api/show`, OpenRouter `/api/v1/models`) extract only fields the endpoint actually reports. Provider-reported metadata prefills capabilities—limits, reasoning options, modalities, interleaved reasoning fields, tool/structured-output support, pricing—with provenance; missing details such as context window, maximum output tokens, and reasoning levels stay unknown for the user to fill in. Every field is user-overridable and user overrides always win. Fetched metadata never overwrites an override. Map `OnUnsupported` to a visible warning/error; never silently drop a user-set option.
- **Guardrails.** `rig-agent`, `rig-harness`, `rig-ecs`, `rig-rmcp`, and vector-store crates are not dependencies. Rig's providers compile unconditionally (rig#2237); if binary-level exclusion becomes required, publish Harutal's own wire crate (ADR 0010 contingency). Workspace MSRV is 1.97.1.

## Protocol selection

`api` is an explicit user setting: `responses` (default) or `chat_completions`, per provider or model. There is no `auto` selector.

1. A configured per-model `api` wins over the provider setting; the provider setting wins over the default `responses`.
2. Use the selected protocol. A request requiring a capability the selected protocol lacks (for example reasoning summary in Chat) fails with an actionable error; if the destination protocol supports it, offer switching, not a silent retry.
3. When Responses is selected and the provider rejects the endpoint/parameter with a structured unsupported error before any output, and the request is losslessly expressible in Chat, fall back once to Chat Completions. Log a warning and record evidence.
4. Never fall back on generic 400s, auth, rate-limit, or server errors, and never after any content or tool call. If the user selected Chat Completions, never auto-upgrade to Responses.

## Chat Completions adapter

- Request: `messages[]` (system/developer, user, assistant, tool), `tools[].function`, `tool_choice`, `parallel_tool_calls`, `max_completion_tokens` or `max_tokens` per compat, `reasoning_effort` where supported, `stream: true`, `stream_options: {include_usage: true}` where supported.
- Response: `choices[0].message`; assistant `tool_calls[]` → canonical tool calls; `reasoning_content`/provider extension → opaque `ProviderItem` plus a reasoning block for the UI.
- Tool result: `{role: "tool", tool_call_id, content}`. Only the outer `run_code` result is sent; nested program calls are not.
- Streaming: `chat.completion.chunk`; `choices[].delta.content`/`reasoning_content`/`tool_calls[].function.arguments`; final `finish_reason`; usage in the final chunk (or with `include_usage`); ends with `data: [DONE]`.
- Audio input: user content part `input_audio` with base64 `data` and `format` (`wav`/`mp3`), normalized from a validated, duration/size-capped attachment (ADR 0015). Audio output: when the model capability declares it, request `modalities: ["text", "audio"]` and `audio`; parse raw SSE `delta.audio.data`/`transcript`/`expires_at` (and non-streaming `message.audio`) into canonical `AudioDelta`/`AudioDone` plus an audio blob, keeping transcript text as text. Responses does not support audio output; if the selected protocol lacks a required media capability, return a typed capability error instead of silently switching protocol.
- Model-specific restrictions: newer OpenAI models reject tool calling in Chat unless `reasoning_effort = "none"`; show an actionable error offering the Responses protocol. DeepSeek/Together thinking mode with tools requires replaying `reasoning_content`; the adapter enforces it.

## Responses adapter

- Request: `input` item array (messages, `function_call`, `function_call_output`, reasoning items), top-level `instructions` for the system prompt, `tools[]` (flat function tools), `tool_choice`, `parallel_tool_calls`, `max_output_tokens`, `reasoning: {effort, summary?, context?}`, `store: false`, `stream: true`, and `prompt_cache_key` only where supported. Request `reasoning.encrypted_content` where the provider supports and requires it for stateless replay.
- Response: `output[]` typed items; `message` items contain `output_text`/refusal parts; `function_call` items carry `call_id`, `name`, `arguments`; `reasoning` items carry `summary` and `encrypted_content`. Preserve every output item in order as `ProviderItem`.
- Audio input: `input_audio` parts with an inline `audio_url` data URL (or `file_id` only when Files API is explicitly supported/configured; v1 uses inline data); formats/limits follow model capability and ADR 0015. Audio output is not supported on Responses.
- Tool result: `{type: "function_call_output", call_id, output}`; `output` may be a string or content parts (images/files) where the model supports it. Video is never sent as a provider-native part or `video_read` tool; it is sampled to image frames client-side (ADR 0015).
- Streaming: typed SSE events with `sequence_number`; handle `response.created`, `response.in_progress`, `response.output_item.added/done`, `response.content_part.added/done`, `response.output_text.delta/done`, `response.function_call_arguments.delta/done`, `response.reasoning_summary_text.delta`, `response.reasoning_text.delta`, `response.completed/incomplete/failed`, `error`. No `[DONE]`.
- Stateless replay: `store: false`; no `previous_response_id`/Conversations in v1. Autodetect and preserve all provider output items (including encrypted reasoning and assistant `phase`) in order on the same provider/base URL/model/protocol/prefix. On model-family/protocol switch or history edit, drop/invalidate provider reasoning items and log a warning.
- Do not enable hosted tools (web search, file search, code interpreter, MCP, computer use, image generation); they bypass Harutal's policy pipeline. Provider-hosted `video_read` is not supported and provider-native video parts are not included in v1; the portable path is sampled frames sent as images. Audio output is Chat-only. Audio input, microphone capture, audio output playback, and video frame input are in scope per [ADR 0015](../adr/0015-audio-video-support.md) and [media-support.md](../research/media-support.md).

## Reasoning

- Model capability record: `supported`, `kind` (toggle/effort/budget/effort_and_budget), `levels` (ordered), `default`, `always_on`, `wire` mapping, `stream_field`, `interleaved`, `context` support, `summary` support, `encrypted_items`.
- The agent's selected level is policy, validated against the effective capability record. If the level is unavailable, refuse or warn visibly; never silently map except through the declared `wire` mapping.
- Responses: `reasoning.effort`; `reasoning.summary` and `reasoning.context` are optional capability-gated settings. `reasoning.mode` (standard/pro) is optional.
- Chat: `reasoning_effort` where supported; DeepSeek `thinking` and provider extensions through wire mapping only, not provider-specific code paths in the agent loop.
- Reasoning tokens count toward output and context; usage records `reasoning_tokens` when reported.
- Mid-conversation setting changes are allowed and apply to the next request; the in-flight request keeps its snapshot. Prefix-affecting changes (model, protocol, instructions, tools, skills, reasoning mode) warn that the prompt cache is invalidated and may invalidate reasoning items. A model change opens a warning recommending compaction, naming reasoning-replay incompatibility and the new context limit, with Compact and switch / Switch anyway / Cancel. The change and invalidated items are logged.

## Tool calling

- Only function tools; `run_code` is the sole model-visible tool in v1. Provider-hosted tools (including provider-side web search, code interpreter, file search, hosted MCP, computer use, image generation) are disabled. Host-side web search and fetch are generated SDK bindings (`tools.web.search`, `tools.web.fetch`), gated by Harutal policy, approval, network rules, SSRF checks, and logging.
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
- Cancellation: abort the HTTP request/stream on user Stop or timeout; interrupt retry/backoff sleeps and protocol fallback; no background task leaks. Stop is always available while work is active and never auto-retries. Bounded connect/read/total timeouts. `background: true` is deferred.
- Ignore obfuscation fields in canonical output; consider disabling to reduce bytes where supported.

## State, replay, and compaction

- Harutal always sends the projected history; no provider-side state in v1. The request keeps a stable prefix: system instructions and tool definitions first, append-only history, volatile reminders last. DeepSeek caches matching token prefixes automatically; DSH uses the same stateless full-history shape, and `prompt_cache_key` is sent only where supported. Record cached-input tokens and show cache hits/misses and savings. Never rewrite earlier messages to update skills/cwd/reminders; append runtime messages instead.
- Opaque provider items are autodetected from the response and stored with provider/base URL/model/protocol/prefix/carrier tags. Replay verbatim in order only on the same origin and prefix; request `encrypted_content` where supported and retain a provider/model override map for ambiguous carriers.
- On model-family switch, protocol switch, or history edit (compaction, pruning, instruction change), provider reasoning items are invalidated; emit a new event shadowing the old one and log a warning. Never mutate historical events. Switching into DeepSeek thinking-with-tools mid-conversation requires prior reasoning in every assistant turn; warn and recommend compaction.
- Harutal's compaction is authoritative and the only compaction used. Harutal supports OpenAI-compatible Chat Completions and Responses and does not call provider-side compaction (`/responses/compact`, `context_management`, or provider compaction items); provider-side compaction is out of scope. If a provider emits an unknown item anyway, log it, treat it as opaque, and drop it on replay. See [compaction-methods.md](../research/compaction-methods.md).
- Prior input tokens are still billed when using `previous_response_id`; Harutal's stateless replay has predictable billing.

## Errors and retries

Normalize:

- OpenAI `{error:{message,type,param,code}}`;
- Responses HTTP 200 with `status: "failed"` and `error` in the body;
- streaming `error` events and `response.failed`;
- OpenRouter `error_type`;
- provider-specific codes/messages (DeepSeek context overflow, Fireworks truncation, etc.).

Taxonomy: `auth`, `not_found`, `invalid_request`, `rate_limit` (honor `Retry-After`), `server`, `overload`, `context_overflow`, `content_policy`, `stream_interrupted`, `parse`, `cancelled`, `timeout`, `capability_mismatch`.

Retries: only transient failures (network/timeouts, 408, 429, 5xx) before any response content or tool call. Default 10 retries per request (11 total attempts), configurable per provider. Backoff for retry `n` is quadratic from a 2-second base: `2s × n²` plus random jitter; `Retry-After` takes precedence when present. Retry waits are cancellable and surface attempt count, delay, and failure reason inline plus Cancel; Stop interrupts the wait. Never auto-retry auth, not-found, invalid-request, policy, refusal, tool-call, or partial-output failures. A stream ending without a terminal event is an interrupted response, not a retryable request. A context-overflow error triggers one compaction retry (ADR 0007). Optional-feature 400s produce an actionable error naming the parameter and offer "disable this capability for this model" rather than a silent retry.

After the retry loop is exhausted, the failed turn shows an inline failure entry with hover/click copy of the full sanitized error and a **Resume** action. Resume reissues the turn from the last committed context without adding a user message, starts a fresh retry budget, records a new attempt linked to the failed one, and discards/marks provisional partial output. Redact secrets and signed URLs.

## Model discovery

- Model records enter only through explicit live discovery or manual entry. Harutal ships no bundled model presets/catalog, and rig's bundled catalog is not consulted; discovery is the only automatic capability source. Provider metadata prefills only what it reports.
- Explicit `GET {base}/models` with Bearer auth; parse standard `{object:"list", data:[...]}`; tolerate missing/extra fields.
- Enrich when present (DeepSeek, OpenRouter, Ollama `/api/show`, vLLM, LM Studio native endpoints). OpenAI/Ollama/vLLM/LM Studio often return bare IDs; the user fills capability details (context window, maximum output tokens, reasoning levels, etc.) in the model editor.
- Bounded: 15 s timeout, 4 MiB response cap, 5,000 models max, one page unless explicitly supported. Cache in Cache-root `models.json` with `fetched_at`, endpoint, ETag, and recognized fields. Discovery is manual by default; optional startup/24h.
- Manual model entry is always available. Every discovered value is a default with provenance, never a lock-in.
- Model records have a stable identity (provider + base URL + wire model ID) and an optional local display alias. Aliases can be edited and searched with the wire ID, survive refresh/discovery, and are never sent on the wire.
- Fetch adapters are explicit and cancellable: DeepSeek `/models`, llama.cpp `/props` + `/v1/models`, LiteLLM `/model/info`/`/model_group/info`, LM Studio `/api/v1/models`, Ollama `/api/show`, OpenRouter `/api/v1/models`, and generic `{data:[...]}` `/models`. Fetched metadata fills capability fields with provenance only where the provider reports them; missing fields stay unknown for user entry and are never invented, and fetched metadata never overwrites user overrides. Unknown fields are labelled unknown/assumed. Harness-level modality defaults: image input on; audio/video model capability fields off until enabled by the user or accepted discovery metadata (ADR 0015); harness support for audio input/output and video frame sampling is implemented but every attachment requires both the model capability and harness support.

## Tests

Recorded fixture tests for both SSE dialects and provider quirks:

- Responses reasoning item + encrypted content replay with tool outputs.
- Chat DeepSeek `reasoning_content` replay with tools.
- OpenRouter stateless 400 on `store: true`/`previous_response_id`.
- Fireworks usage in final chunk.
- Ollama base64-only images and missing `tool_choice`.
- Audio input encoding/validation (Chat WAV/MP3, Responses inline when enabled), raw SSE audio output bytes + transcript, audio-only missing-device fallback paths, video frame sampling to image parts, capability errors for protocol/model gaps.
- vLLM `previous_response_id` capability flag.
- Responses compaction item replay and gateway drop.
- Unknown event tolerance, stream ending without terminal event, malformed tool arguments.
- Error normalization for 401/404/429/5xx, context overflow, and provider-specific error bodies.
- Retry schedule (10 retries, quadratic 2s base, jitter, Retry-After precedence), no retry after content, protocol fallback, Stop during backoff/stream, and Resume after exhaustion.
- Cache-key placement by capability, cached-token usage, opaque reasoning autodetection/replay across same/foreign origin, model aliases, usage attribution, and cost provenance.
- Live-discovery-only capability resolution: no bundled model preset or rig catalog lookup; provider-reported fields prefilled with provenance; missing context/max-output/reasoning fields remain unknown for user entry; user overrides win.
