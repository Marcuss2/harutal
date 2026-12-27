# LLM wire layer (v1)

Implements [ADR 0004](../adr/0004-openai-wire-protocol.md) (amended by ADR 0018, ADR 0025, ADR 0026, ADR 0027, ADR 0028) and [ADR 0019](../adr/0019-own-openai-wire-crate.md) with the v1 reductions in [ADR 0017](../adr/0017-v1-bootstrap-scope.md). Research: [openai-api.md](../research/openai-api.md), [model-discovery-capabilities-settings.md](../research/model-discovery-capabilities-settings.md).

## Canonical types and boundary

`harutal-core` owns canonical requests, events, content blocks, tool specs, usage, capability records, and errors. `harutal-llm` is Harutal's own separate OpenAI-compatible wire crate ([ADR 0019](../adr/0019-own-openai-wire-crate.md)), implemented with `reqwest` (rustls, json, stream), `serde_json`, and a hand-rolled SSE parser. It is the only crate that owns HTTP and wire JSON/SSE handling; Chat Completions and Responses are the only providers implemented. It contains API handling only: no model catalog or presets, no provider modules, and no Anthropic endpoints or SDKs.

```rust
pub struct ModelRef { pub provider: ProviderId, pub model: ModelId }

pub enum WireToolMode {
    CodeMode,  // advertises static run_code schema + parallel_tool_calls: false
    None,      // complete-compaction summarizer (no tools)
}

pub enum RequestProtocol {
    ChatCompletions,                                    // always stateless
    Responses { state: ResponsesRequestState },
}

pub enum ResponsesRequestState {
    Stateless,                                          // store: false
    Stateful { previous_response_id: Option<ResponseId> }, // store: true
}

pub struct GenerateRequest {
    pub origin: OriginIdentity,                 // normalized BaseUrl, Sha256Digest prompt/SDK hashes
    pub protocol: RequestProtocol,              // ChatCompletions | Responses(Stateless | Stateful)
    pub system: String,                         // harness + agent prompt + generated SDK (AGENTS.md follows in history)
    pub history: Vec<HistoryItem>,              // projected session history (or new delta when stateful continuing)
    pub tool_mode: WireToolMode,                // CodeMode (run_code + parallel_tool_calls:false) | None
    pub reasoning: Option<ReasoningLevel>,      // validated against ReasoningCapability
    pub output_limit: NonZeroU64,               // requested output tokens (O, default 128_000, clamped)
}

pub enum StreamEvent {
    TextDelta(String),
    ReasoningDelta(String),
    ToolCallStart { id: CallId },
    ToolCallArgsDelta { id: CallId, delta: String },
    ToolCallDone { id: CallId, args: RunCodeArgs },
    ItemDone(ProviderItem),
    Usage(UsageStats),
    Completed { finish_reason: FinishReason, response_id: Option<ResponseId> },
    Incomplete { reason: String },
    Failed(ProviderError),
}
```

`ProviderItem` is an opaque non-tool-call provider output item tagged with `origin: OriginIdentity { provider: ProviderId, base_url: BaseUrl, model: ModelId, api: ApiProtocol, prompt_sha256: Sha256Digest, sdk_sha256: Sha256Digest }` and anchored to the assistant message/block that produced it (ADR 0025). `HistoryItem` carries provider items in order, and `harutal-llm` resolves image blob bytes through the `BlobReader` trait defined in `harutal-core` (never depending on `harutal-store`). Because `run_code` is the only v1 model tool, `harutal-llm` rejects any non-`run_code` tool name or invalid `RunCodeArgs` JSON at stream decode time with `ProviderErrorKind::Parse` rather than leaking untyped JSON arguments into `harutal-core`. Provider items are sensitive user-derived data. Resolved credentials arrive as `secrecy::SecretString` (`SecretBox<str>`, zeroized on drop, `[REDACTED]` `Debug`, explicit `.expose_secret()`, no `Display`/`Serialize`).

## Protocol selection

- Each provider has an explicit `api` value: `responses` (default) or `chat_completions`. There is no `auto` selector and **no automatic protocol fallback in v1**. If a provider rejects the chosen protocol before output, the error names the unsupported endpoint/parameter and tells the user to switch `api` in Settings; the failed request is not silently retried on the other protocol.
- Each provider has an explicit `response_state`: `autodetect` (default since ADR 0031), `stateless`, or `stateful` (ADR 0026). `stateful` applies only when `api = "responses"`; `autodetect` is accepted for any protocol and is inert for Chat Completions, which is always stateless. `autodetect` starts stateful; an explicit provider rejection of `store` or `previous_response_id` as unsupported falls back to stateless immediately, while an unknown/expired `previous_response_id` falls back after two expiry recoveries with no successful continuation. The fallback logs a runtime warning and caches the detection per provider in `$XDG_CACHE_HOME/harutal/response_state.json` so later sessions start stateless (ADR 0031/0037). There is no fallback for any other error, and an explicit `stateful`/`stateless` choice never changes mode on its own. The GUI explains that stateful Responses is recommended for supported providers and media-heavy sessions, shows the retention/privacy caveat, shows what autodetect resolved to, and allows any mode; stateless remains available for ZDR/privacy-sensitive work.
- Switching protocol, model, or `response_state` in Settings applies to the next request. The first request that actually uses a changed provider or model appends `model/switch` immediately before its `request/header`; settings edits without a request record nothing, and a request that later fails still records the switch. Opaque provider items from a different origin/protocol/model are not replayed; the host logs a warning and drops them from the projection. The in-flight request keeps its snapshot.

## Request rules (both protocols)

- **Stateless:** send the full projected history every request with `store: false`; never use `previous_response_id`, Conversations, background responses, or provider-side compaction. Harutal owns conversation state and compaction. This is the mode `autodetect` settles on after one detected chain rejection.
- **Stateful Responses (`stateful`, or `autodetect` before any detection):** with `api = "responses"`, send `store: true`; after a successful response with an id, store the chain id locally. The next request sends `previous_response_id` and only the new input items (new user message with its images, function-call outputs, etc.), not the full prior history; send the current `instructions` as required. The append-only local log remains the source of truth and full-history reconstruction; provider storage is a performance layer. No provider-side compaction or Conversations API is used. The chain tip advances only after a completed, accepted response (`response.completed`), never on incomplete, failed, cancelled/Stop, or malformed responses (ADR 0027). Chain resets (logged as `response/chain-reset`) start a new chain from the full projected history: any compaction/history edit, model/provider/protocol/response_state change, system-prompt or tool/SDK change, manual reset, restart without usable chain state, or chain-expiry recovery. If the provider rejects a stored `previous_response_id` as unknown/expired, log the reset and warning, then retry once with the full projected history; Stop cancels it and no loop occurs. With `response_state = "stateful"` the retry starts a new chain (`store: true`), and `autodetect` does the same for a first or isolated expiry (ordinary ageing, as Fireworks documents). Only when a session has logged a second expiry recovery without ever continuing a stored response successfully does `autodetect` conclude that the provider never keeps stored responses: it then retries stateless (`store: false`), records the provider in the response-state cache, appends a runtime warning, and keeps using stateless (ADR 0031). A provider that continued a stored response even once is never downgraded. If the provider explicitly rejects `store` or `previous_response_id` as unsupported, `autodetect` retries stateless immediately after one `response/chain-reset { reason: "stateful_unsupported" }`; explicit `stateful` ends the turn with `StatefulUnsupported` and never falls back (ADR 0037). A missing-model 404 on a request that carried `previous_response_id` is treated as the same stale stored-response rejection (some providers resolve the stored response's model internally and report a missing model instead of naming `previous_response_id`); a missing-model 404 on a request without `previous_response_id` stays a normal error. Prior input tokens in a chain are still billed as input tokens; statefulness reduces payload/media retransmission and latency, not token cost, so compaction remains mandatory.
- **Stable prefix:** system instructions first, tool definitions next, append-only history, volatile runtime reminders at the request tail when due. In stateful Responses mode a reminder is sent only on a tier transition or on the first request of a new chain while still due, never repeated unchanged, because request input persists in the provider chain (ADR 0025/0027). A per-provider `prompt_cache_key` boolean (default off; ADR 0033) sends `prompt_cache_key: <session id>` on every request of that provider — Responses and Chat Completions, including the complete-compaction summarizer — so providers with automatic prefix caching can reuse the conversation prefix; the field is omitted entirely when the provider has not opted in, and each `request/header` records the key it carried. Record cached-input tokens whenever a provider reports them, and never infer cache support merely because a provider accepted the field.
- **Tools:** only the function tool `run_code` (`{code, timeout_ms?}`). Provider-hosted tools (web search, file search, code interpreter, MCP, computer use, image generation) and provider-side tools are disabled. Every request sends `parallel_tool_calls: false` so providers do not emit parallel `run_code` calls; if a provider ignores it, multiple calls in one response are handled as one step/block with one result each and the block footer only on the final result. Tool arguments are parsed/validated in the host; strict-tool-schema modes are not required in v1.
- **Images:** user-attached images are image content parts of user messages only, gated by the model's `image_input` capability. In stateless mode they are sent inline as base64 data URLs built from session blobs on every request that includes them; in stateful Responses only new user images are sent in the new input and earlier images are carried by provider chain state. No remote image URLs, file IDs, Files API uploads, or result images are sent. If a projected history contains images and `image_input` is false, the request fails before HTTP with typed `CAPABILITY_UNSUPPORTED`, never silently dropping the images.
- **Reasoning:** the agent's configured level is validated against the model capability record; if unsupported, the request fails with an actionable configuration error before sending. Responses sends `reasoning.effort`; Chat sends `reasoning_effort` when the model declares reasoning support. Do not silently map to another level. Opaque reasoning items are replayed block-scoped under ADR 0025: only items whose origin/config identity matches and whose containing block is untouched in projection are sent; compacting earlier blocks or dropping earlier tool results/images never drops untouched later/active-turn items, and all items are dropped on provider/base URL/model/protocol/system-prompt/tools/SDK changes. A provider rejection after a history edit is a typed error, not a silent global drop.
- **Usage:** record input, output, reasoning, and cached-input tokens when the provider reports them. No cost or pricing in v1.

## Host content wire mapping

Chat Completions and Responses expose no `summary` or `runtime` wire role. Host-injected content uses native roles with explicit text tags; no custom role or raw provider role is ever sent.

- **Project instructions (`AGENTS.md`).** The newest non-empty `instructions/snapshot` is emitted immediately after the system prompt and tools as a native user-role item `<project-instructions>...</project-instructions>` at the head of projected history (coalesced in order with any adjacent leading user-role item such as `U1` or `[summary block 0–N]` while preserving image parts); it carries no provider items and is never shadowed by compaction, instead refreshing in place when a committed compaction replaces the first compactable unit (`block 0` or leading `[summary block 0–N]`).
- **Summaries.** A projected `compaction/summary` is a native user message (Chat `role: "user"`; Responses user `message` with `input_text`) whose text is `<compacted-summary>...</compacted-summary>`, followed by its bare host tag `[summary block 0–39]`. When adjacent in projected order to another user-role message (including a `user/message` with images, another host user-tagged item, or consecutive `user/message`s left by an errored/cancelled/interrupted turn with no committed assistant block), the host coalesces all adjacent user-role items into one user message in order, preserving ordered multimodal content parts (`[text, image_url/input_image, text, ...]`) whenever any coalesced item carries images rather than flattening or dropping images; it never changes a summary to an assistant or tool role and attaches no provider items.
- **Runtime notices and reminders.** `runtime/reset` notices, tail `compaction/reminder` text, and enforced notices are `<harutal-runtime>...</harutal-runtime>` text. When a notice is immediately adjacent after a model-visible tool result in projected history, or when a due tail reminder/notice is appended to a request whose final item is a tool result, it is appended as a suffix to that result's text content (Chat `role: "tool"` content; Responses `function_call_output.output`) after truncation and any `[block N]` footer. Otherwise it is emitted as a user-role text message at its position (coalesced in order with adjacent user-role content, preserving any image parts, when safe). No standalone user message is inserted between an assistant `tool_calls` item and its tool results.
- **Ordering.** Tool-content truncation → `[block N]` footer → runtime/reminder suffix. `compaction/violation` is audit-only and never sent; `compaction/reminder` events are not replayed historically.
- **No new roles or fallbacks.** If a provider rejects native roles, return a typed error; never invent a `summary`/`runtime` role or silently switch protocols.

## Chat Completions adapter

- Request: `messages[]` (system, user, assistant with `tool_calls`, `tool` results), `tools[].function` for `run_code`, `parallel_tool_calls: false`, `max_tokens` (or `max_completion_tokens` where the endpoint supports it), optional `reasoning_effort`, `stream: true`, and **unconditional `stream_options: {"include_usage": true}`** (required on Chat Completions endpoints). Chat requests are always stateless. Host summaries/runtime suffixes use the native roles and tags in “Host content wire mapping”.
- Response: `choices[0].message`; assistant text becomes a text block; `reasoning_content`/provider reasoning extension is captured as reasoning text plus opaque provider item; `tool_calls[]` become canonical tool calls.
- Images: a user message containing images uses a content array with text parts and `image_url` parts whose `url` is `data:<mime>;base64,<data>` (PNG/JPEG/WebP supplied with an explicit typed media type); default `detail` is `auto` or omitted. No URL or file-id image sources are sent.
- Streaming: `chat.completion.chunk` deltas for content, reasoning, and tool-call arguments; accumulate arguments until `finish_reason: "tool_calls"`; **must continue reading SSE past `finish_reason` through `[DONE]`** so the trailing `choices: [], usage: {...}` chunk (`u64` token counts) is captured before emitting `Completed`.
- DeepSeek/Together thinking mode with tools: prior assistant turns' `reasoning_content` must be replayed for the same origin when the model's explicit `reasoning_replay` capability is true; the adapter serializes the stored opaque item when required. Missing required reasoning is a typed error rather than a provider 400. The requirement is never inferred from provider, model, or base-URL names: non-thinking routes leave it false, while aliased thinking routes can enable it explicitly.

## Responses adapter

- Request: `input` item array (messages, `function_call`, `function_call_output`, reasoning items), top-level `instructions` for the system prompt, flat function `tools[]`, `parallel_tool_calls: false`, `max_output_tokens`, optional `reasoning: {effort, summary?}`, `stream: true`, and `reasoning.encrypted_content` where the provider supports/requires it for replay. Stateless requests send `store: false` and the full projected history; stateful requests send `store: true` plus `previous_response_id` and only the new input items when continuing an accepted chain.
- Response: typed `output[]` items; capture text (`output_text`), refusals, function calls (`call_id`, `name`, `arguments`), and reasoning items (`summary`, `encrypted_content`). Store non-tool-call opaque output items (reasoning, encrypted content, phase/message metadata) in `provider_items` in order; wire `function_call` items are reconstructed from committed `tool/call` events (and crash-recovered blocks drop opaque `provider_items`) so an interrupted step can never replay an unmatched `function_call`.
- Images: a user message containing images uses `input_text` and `input_image` content parts with `image_url` set to a `data:<mime>;base64,<data>` data URL; no `file_id` or remote URL is used.
- Streaming: typed SSE events with `sequence_number` (`response.created`, `response.output_item.*`, `response.output_text.*`, `response.function_call_arguments.*`, `response.reasoning_summary_text.*`, `response.reasoning_text.*`, `response.completed/incomplete/failed`, `error`). No `[DONE]`; unknown events are logged and skipped, not fatal.
- Replay: preserve all provider output items in order per the ADR 0025 origin/config identity and block anchor. Drop only items belonging to blocks altered/removed by compaction, or all items on origin/config changes; earlier-block compaction, earlier tool-result pruning, and image drops do not invalidate untouched later/active-turn items. In stateful mode a chain reset sends the full projected history and replays items under the same rules. The wire layer returns a response id on `Completed` only for a completed response; the host stores/advances the chain tip only when that response's output is accepted into projection. Incomplete, failed, cancelled, and malformed streams yield no chain advancement.

## Streaming and cancellation

- One SSE decoder handles both dialects: `event:`/`data:` lines, comments/keepalives, JSON dispatch by Responses `type` or Chat `object`, `[DONE]` for Chat, and terminal Responses events.
- Streamed text/reasoning is provisional until the terminal event; only completed content is appended to the session log. Tool arguments are assembled at the done event and malformed JSON is a typed error.
- A stream ending without a terminal event is treated as an interrupted response, not a retryable request.
- Stop aborts the in-flight HTTP request/stream and interrupts retry/backoff or discovery immediately; cancelled requests are never auto-retried and commit no partial assistant message.

## Errors and retries

Normalize HTTP errors and provider error bodies into: `auth`, `not_found`, `invalid_request`, `rate_limit` (carry `Retry-After`), `server`, `overload`, `context_overflow`, `content_policy`, `stream_interrupted`, `parse`, `cancelled`, `timeout`, and `capability_mismatch`.

- Retry only transient failures (network/timeouts, 408, 429, 5xx) **before any response content or tool call**. Default `max_retries = 3` per provider (4 attempts total); backoff is exponential from 2 s (2 s, 4 s, 8 s) plus jitter, capped at 60 s, with `Retry-After` taking precedence when present and likewise clamped to 60 s so a provider cannot stall a retry for years.
- Retries are cancellable and show attempt/delay inline. Never auto-retry auth, not-found, invalid-request, policy/refusal, tool-call, partial-output, or interrupted-stream failures.
- A context-overflow error triggers one compaction retry (agent-runtime.md). If compaction fails or if the retried request overflows again, the turn ends with a typed error.
- After retries are exhausted the turn shows the sanitized error inline and ends; the user can send again (no Resume button in v1). Error rendering redacts secrets and signed URLs.

## Model discovery and capabilities

- **Explicit discovery only:** `GET {base_url}/models` with the provider's resolved credential. Never fetched automatically in v1; the GUI provides a Refresh models button. Timeout 15 s, response cap 4 MiB, max 5,000 models.
- Parse standard `{data:[{id,...}]}` lists and tolerate unknown/missing fields. If the response includes recognizable capability fields (for example context length, max output tokens, reasoning levels, tool support), show them as discovered defaults; otherwise only model IDs are known. Provider-specific enrichment adapters are post-v1.
- Manual model entry is always available. Discovery results are cached in `$XDG_CACHE_HOME/harutal/models.json`; the cache is rebuildable and never authoritative.
- **No bundled presets/catalog** and no catalog dependency. Only models the user adds or discovers exist as model records, with capability metadata taken only from explicit discovery responses and user entries.
- **Resolution:** `conservative fallback < provider-reported discovery < user override`. User overrides always win; only overrides are stored in `config.toml`. Every resolved field shows provenance in the GUI.
- **V1 capability fields:** `context_window`, `max_output_tokens`, `tool_calling`, `image_input`, `reasoning_replay`, and reasoning (`supported`, ordered `levels`, optional `default`). Defaults for unknown models: 1,000,000 context (baseline for the Dec 2026 target model class), 128,000 max output, reasoning off, `reasoning_replay = false`, tool calling on (required by code mode), image input off. Configured or discovered windows below 1,000,000 show a visible warning and recomputed thresholds (ADR 0024). If discovery metadata explicitly reports image capability it may prefill `image_input`; explicit `reasoning_replay` / `requires_reasoning_replay` / `reasoning_content_required` metadata may prefill replay requirement, and the user override always wins.
- On a model, protocol, or configuration change, the host warns that old opaque reasoning items are invalidated and logs the change; any stateful Responses chain resets on the next request (ADR 0026).

## Tests

- Recorded SSE fixtures for Chat and Responses: text, reasoning, `run_code` tool calls, multiple tool calls in one response, usage, unknown events, malformed tool arguments, missing terminal event.
- Image requests in both protocols: data-URL serialization, typed media type, `image_input` disabled typed error with no HTTP call, no remote URLs/file IDs, stateful new-input-only images, and history replay after compaction drops images.
- Reasoning replay: Responses reasoning/encrypted items and Chat `reasoning_content` within origin/config identity and block anchor; keep untouched later/active-turn items across earlier-block compaction and dropped earlier tool results/images; drop items only for altered/removed blocks or on model/provider/base URL/protocol/instructions/tools change; DeepSeek-with-tools replay.
- Protocol and response-state selection and unsupported-protocol error; no automatic mode/protocol fallback; settings snapshot for in-flight requests.
- Stateful Responses: `store: true` + `previous_response_id` continuation with new input only; explicit unsupported stateful rejection falls back immediately in autodetect and never in explicit stateful; transition-only reminder delivery (soft/hard/enforced once per chain transition; resend on new chain only if still due; no repeated tier accumulation); chain tip advances only on completed accepted responses and never on incomplete/failed/cancelled/Stop streams; chain resets on committed compaction/history/config changes and never on rejected/no-op calls; expiry rejection starts one full-history recovery retry; Stop cancels recovery; restart without usable chain state starts a new chain; chain ids never cross origins; retention warning.
- Host wire mapping: summaries as native user messages tagged `<compacted-summary>` and coalesced in order with adjacent user content (preserving image content parts when a coalesced user message has images, and coalescing consecutive `user/message`s after errored/cancelled turns); runtime/reset/reminder notices as `<harutal-runtime>` suffixes on adjacent/trailing tool results or user-tagged text; no custom roles, no user message between tool call and tool results; `parallel_tool_calls: false` on both protocols; multiple outer calls in one step and footer only on the final result; strict provider accepting all generated requests.
- Retry schedule, `Retry-After`, no retry after content, cancellation during backoff/stream, overflow compaction retry.
- Discovery parsing/caching/caps, manual model entry, 1,000,000 fallback and sub-1M warning, capability precedence overrides, no bundled catalog, credential redaction.
- Own wire-crate boundary tests: no `reqwest`/`serde_json` wire types leak into `harutal-core`/`harutal-agent` public APIs; dependency/license checks keep Anthropic SDKs and other provider wire crates out; protocol tests use recorded fixtures or a fake HTTP transport.
