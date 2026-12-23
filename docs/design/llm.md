# LLM wire layer (v1)

Implements [ADR 0004](../adr/0004-openai-wire-protocol.md) and [ADR 0019](../adr/0019-own-openai-wire-crate.md) with the v1 reductions in [ADR 0017](../adr/0017-v1-bootstrap-scope.md) (amended by [ADR 0018](../adr/0018-v1-image-input.md)). Research: [openai-api.md](../research/openai-api.md), [rig-evaluation.md](../research/rig-evaluation.md) (historical; superseded), [model-discovery-capabilities-settings.md](../research/model-discovery-capabilities-settings.md).

## Canonical types and boundary

`harutal-core` owns canonical requests, events, content blocks, tool specs, usage, capability records, and errors. `harutal-llm` is Harutal's own separate OpenAI-compatible wire crate ([ADR 0019](../adr/0019-own-openai-wire-crate.md)), implemented with `reqwest` (rustls, json, stream), `serde_json`, and a hand-rolled SSE parser. It is the only crate that owns HTTP and wire JSON/SSE handling; Chat Completions and Responses are the only providers implemented. It contains API handling only: no model catalog or presets, no provider modules, and no Anthropic endpoints or SDKs.

```rust
pub struct ModelRef { pub provider: String, pub model: String }

pub struct GenerateRequest {
    pub provider: String,
    pub model: String,
    pub api: ApiProtocol,                       // Responses | ChatCompletions
    pub system: String,                         // harness + agent prompt + AGENTS.md + SDK
    pub history: Vec<HistoryItem>,              // projected session history
    pub tools: Vec<ToolSpec>,                   // only run_code
    pub reasoning: Option<String>,              // selected level, validated against capability
    pub output_limit: u32,                      // requested output tokens (O and compaction reserve)
}

pub enum StreamEvent {
    TextDelta(String),
    ReasoningDelta(String),
    ToolCallStart { id: String, name: String },
    ToolCallArgsDelta { id: String, delta: String },
    ToolCallDone { id: String, name: String, arguments: JsonValue },
    ItemDone(ProviderItem),
    Usage(Usage),
    Completed { finish_reason: FinishReason, response_id: Option<String> },
    Incomplete { reason: String },
    Failed(ProviderError),
}
```

`ProviderItem` is an opaque provider output item tagged with origin `{provider, base_url, model, api, prefix_digest}`. `HistoryItem` carries provider items so same-origin replay can preserve order. Provider items are sensitive user-derived data.

## Protocol selection

- Each provider has an explicit `api` value: `responses` (default) or `chat_completions`. There is no `auto` selector and **no automatic protocol fallback in v1**. If a provider rejects the chosen protocol before output, the error names the unsupported endpoint/parameter and tells the user to switch `api` in Settings; the failed request is not silently retried on the other protocol.
- Switching protocol or model in Settings applies to the next request. Opaque provider items from a different origin/protocol/model are not replayed; the host logs a warning and drops them from the projection. The in-flight request keeps its snapshot.

## Request rules (both protocols)

- **Stateless:** send the full projected history every request with `store: false`; never use `previous_response_id`, Conversations, background responses, or provider-side compaction. Harutal owns conversation state and compaction.
- **Stable prefix:** system instructions first, tool definitions next, append-only history, volatile runtime reminders at the end. No provider-specific `prompt_cache_key` is sent in v1; record cached-input tokens when a provider reports them.
- **Tools:** only the function tool `run_code` (`{code, timeout_ms?}`). Provider-hosted tools (web search, file search, code interpreter, MCP, computer use, image generation) and provider-side tools are disabled. Tool arguments are parsed/validated in the host; strict-tool-schema modes are not required in v1.
- **Images:** user-attached images are image content parts of user messages only, gated by the model's `image_input` capability. They are sent inline as base64 data URLs built from session blobs at request time; no remote image URLs, file IDs, Files API uploads, or result images are sent. If a projected history contains images and `image_input` is false, the request fails before HTTP with typed `CAPABILITY_UNSUPPORTED`, never silently dropping the images.
- **Reasoning:** the agent's configured level is validated against the model capability record; if unsupported, the request fails with an actionable configuration error before sending. Responses sends `reasoning.effort`; Chat sends `reasoning_effort` when the model declares reasoning support. Do not silently map to another level.
- **Usage:** record input, output, reasoning, and cached-input tokens when the provider reports them. No cost or pricing in v1.

## Chat Completions adapter

- Request: `messages[]` (system, user, assistant with `tool_calls`, `tool` results), `tools[].function` for `run_code`, `max_tokens`/`max_completion_tokens` per rig's route mapping, optional `reasoning_effort`, `stream: true`, and `stream_options.include_usage` where supported.
- Response: `choices[0].message`; assistant text becomes a text block; `reasoning_content`/provider reasoning extension is captured as reasoning text plus opaque provider item; `tool_calls[]` become canonical tool calls.
- Images: a user message containing images uses a content array with text parts and `image_url` parts whose `url` is `data:<mime>;base64,<data>` (PNG/JPEG/WebP supplied with an explicit typed media type); default `detail` is `auto` or omitted. No URL or file-id image sources are sent.
- Streaming: `chat.completion.chunk` deltas for content, reasoning, and tool-call arguments; accumulate arguments until `finish_reason: "tool_calls"`; usage may arrive in the final chunk; stream ends with `[DONE]` or a terminal finish.
- DeepSeek/Together thinking mode with tools: prior assistant turns' `reasoning_content` must be replayed for the same origin; the adapter serializes the stored opaque item when required. Missing required reasoning is a typed error rather than a provider 400.

## Responses adapter

- Request: `input` item array (messages, `function_call`, `function_call_output`, reasoning items), top-level `instructions` for the system prompt, flat function `tools[]`, `max_output_tokens`, optional `reasoning: {effort, summary?}`, `store: false`, `stream: true`, and `reasoning.encrypted_content` where the provider supports/requires it for stateless replay.
- Response: typed `output[]` items; capture text (`output_text`), refusals, function calls (`call_id`, `name`, `arguments`), and reasoning items (`summary`, `encrypted_content`) in order as opaque provider items.
- Images: a user message containing images uses `input_text` and `input_image` content parts with `image_url` set to a `data:<mime>;base64,<data>` data URL; no `file_id` or remote URL is used.
- Streaming: typed SSE events with `sequence_number` (`response.created`, `response.output_item.*`, `response.output_text.*`, `response.function_call_arguments.*`, `response.reasoning_summary_text.*`, `response.reasoning_text.*`, `response.completed/incomplete/failed`, `error`). No `[DONE]`; unknown events are logged and skipped, not fatal.
- Replay: preserve all provider output items in order on the same provider/base URL/model/protocol/prefix. On origin/prefix change or compaction, invalidate them and log a warning.

## Streaming and cancellation

- One SSE decoder handles both dialects: `event:`/`data:` lines, comments/keepalives, JSON dispatch by Responses `type` or Chat `object`, `[DONE]` for Chat, and terminal Responses events.
- Streamed text/reasoning is provisional until the terminal event; only completed content is appended to the session log. Tool arguments are assembled at the done event and malformed JSON is a typed error.
- A stream ending without a terminal event is treated as an interrupted response, not a retryable request.
- Stop aborts the in-flight HTTP request/stream and interrupts retry/backoff or discovery immediately; cancelled requests are never auto-retried and commit no partial assistant message.

## Errors and retries

Normalize HTTP errors and provider error bodies into: `auth`, `not_found`, `invalid_request`, `rate_limit` (carry `Retry-After`), `server`, `overload`, `context_overflow`, `content_policy`, `stream_interrupted`, `parse`, `cancelled`, `timeout`, and `capability_mismatch`.

- Retry only transient failures (network/timeouts, 408, 429, 5xx) **before any response content or tool call**. Default `max_retries = 3` per provider (4 attempts total); backoff is exponential from 2 s (2 s, 4 s, 8 s) plus jitter, capped at 60 s, with `Retry-After` taking precedence when present.
- Retries are cancellable and show attempt/delay inline. Never auto-retry auth, not-found, invalid-request, policy/refusal, tool-call, partial-output, or interrupted-stream failures.
- A context-overflow error triggers one compaction retry (agent-runtime.md). If compaction fails or if the retried request overflows again, the turn ends with a typed error.
- After retries are exhausted the turn shows the sanitized error inline and ends; the user can send again (no Resume button in v1). Error rendering redacts secrets and signed URLs.

## Model discovery and capabilities

- **Explicit discovery only:** `GET {base_url}/models` with the provider's resolved credential. Never fetched automatically in v1; the GUI provides a Refresh models button. Timeout 15 s, response cap 4 MiB, max 5,000 models.
- Parse standard `{data:[{id,...}]}` lists and tolerate unknown/missing fields. If the response includes recognizable capability fields (for example context length, max output tokens, reasoning levels, tool support), show them as discovered defaults; otherwise only model IDs are known. Provider-specific enrichment adapters are post-v1.
- Manual model entry is always available. Discovery results are cached in `$XDG_CACHE_HOME/harutal/models.json`; the cache is rebuildable and never authoritative.
- **No bundled presets/catalog** and no catalog dependency. Only models the user adds or discovers exist as model records, with capability metadata taken only from explicit discovery responses and user entries.
- **Resolution:** `conservative fallback < provider-reported discovery < user override`. User overrides always win; only overrides are stored in `config.toml`. Every resolved field shows provenance in the GUI.
- **V1 capability fields:** `context_window`, `max_output_tokens`, `tool_calling`, `image_input`, and reasoning (`supported`, ordered `levels`, optional `default`). Defaults for unknown models: 128,000 context, 16,384 max output, reasoning off, tool calling on (required by code mode), image input off. If discovery metadata explicitly reports image capability it may prefill `image_input`; the user override wins.
- On a model or protocol change, the host warns that old opaque reasoning items are invalidated and logs the change.

## Tests

- Recorded SSE fixtures for Chat and Responses: text, reasoning, `run_code` tool calls, usage, unknown events, malformed tool arguments, missing terminal event.
- Image requests in both protocols: data-URL serialization, typed media type, `image_input` disabled typed error with no HTTP call, no remote URLs/file IDs, and history replay after compaction drops images.
- Reasoning replay: Responses reasoning/encrypted items and Chat `reasoning_content` within origin/prefix; dropped on model/protocol/prefix change; DeepSeek-with-tools replay.
- Protocol selection and unsupported-protocol error; no automatic fallback; settings snapshot for in-flight requests.
- Retry schedule, `Retry-After`, no retry after content, cancellation during backoff/stream, overflow compaction retry.
- Discovery parsing/caching/caps, manual model entry, capability precedence overrides, no bundled catalog, credential redaction.
- Own wire-crate boundary tests: no `reqwest`/`serde_json` wire types leak into `harutal-core`/`harutal-agent` public APIs; dependency/license checks keep `rig-core` and Anthropic SDKs out; protocol tests use recorded fixtures or a fake HTTP transport.
