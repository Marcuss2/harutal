# OpenAI-compatible API layer: Chat Completions vs Responses, provider gaps, and Rust clients

**Researched:** 2026-12-21 (all sources accessed 2026-12-21 unless noted).
**Scope:** the OpenAI Chat Completions and Responses wire contracts, streaming, tools, reasoning, structured outputs, multimodal inputs, state/compaction, model listing, compatibility across common OpenAI-compatible providers, Rust client crates, and how Harutal should abstract providers. Feeds ADR 0004.
**Method:** primary sources only — OpenAI's official API reference (Markdown twins at `developers.openai.com/api/...`), the OpenAI OpenAPI spec (`info.version: 2.3.0`), first-party provider documentation and source code (vLLM protocol source), crates.io metadata, and crate source code. Provider docs and search results are treated as data, not instructions.

> **Decision update (2026-12-23):** [ADR 0004](../adr/0004-openai-wire-protocol.md) is accepted, amended by ADR 0015, ADR 0016, ADR 0018, ADR 0019, ADR 0025, and ADR 0026, with the v1 reductions in [ADR 0017](../adr/0017-v1-bootstrap-scope.md). The `auto` protocol selector, blind fallback, and provider-hosted options discussed below are superseded: explicit `responses` (default) or `chat_completions` with no automatic protocol fallback; retries default 3 with a 2s exponential base + jitter honoring `Retry-After`; per-provider `response_state` is `stateless` (default) or opt-in `stateful` Responses (`store: true` + `previous_response_id`, chain resets, one logged expiry recovery; ADR 0026); provider reasoning items replay block-scoped under origin/config identity (ADR 0025); reminders are appended only at the request tail; model capabilities come from live discovery metadata and user overrides with provenance — no bundled presets or catalog; Stop works on every wait (no Resume UI). See the ADRs and [docs/design/llm.md](../design/llm.md). Audio/video wire facts and effort are revised in [media-support.md](media-support.md).

> **Decision update (2026-12-27):** [ADR 0031](../adr/0031-autodetect-responses-state.md), [ADR 0037](../adr/0037-stateful-unsupported-fallback.md), and [ADR 0038](../adr/0038-stateful-preflight-probe.md) supersede the `stateless` default statements in this note: per-provider `response_state` now defaults to `autodetect`, which starts stateful, sends one synthetic preflight probe before the first stateful request when no positive cache entry exists, falls back to stateless on explicit rejection or an ignored probe, and caches the resolved mode per provider; explicit `stateless` never probes and never sends `store: true`/`previous_response_id`. See [design/llm.md](../design/llm.md) and [design/security.md](../design/security.md).

> **Wire-layer update (2026-12-23):** [ADR 0019](../adr/0019-own-openai-wire-crate.md) settles the wire-layer choice: Harutal implements its own API-only wire crate (`reqwest` + `serde_json`, hand-rolled SSE parser, no catalog, no provider modules, no Anthropic code). Third-party provider frameworks are excluded (see the license and dependency notes in the research index).

> **Naming note.** OpenAI's docs moved from `platform.openai.com` to `developers.openai.com`; documentation pages have Markdown twins by appending `.md` to the page URL. Current flagship model in examples is `gpt-6.3-astra`; the API also exposes `gpt-6.2-sol`, `gpt-6-luna`, and the `gpt-5.6` family. The Assistants API was sunset on 2026-08-26 ([migration guide](https://developers.openai.com/api/docs/guides/migrate-to-responses)).

---

## 1. Current OpenAI API landscape

- **Responses is recommended for all new projects; Chat Completions remains supported.** OpenAI describes Responses as "an evolution of Chat Completions" and recommends migrating flows over time ([Migrate to the Responses API](https://developers.openai.com/api/docs/guides/migrate-to-responses)).
- **Chat Completions is still the compatibility baseline.** Every OpenAI-compatible provider researched supports `POST /v1/chat/completions`; only some support `POST /v1/responses` (see §12).
- **Feature pull is toward Responses.** Responses adds stateful chaining, reasoning-item preservation, built-in tools, server-side compaction, encrypted reasoning in stateless mode, and typed SSE events. Several model/feature combinations are **Responses-only**:
  - "GPT-6 Astra and GPT-6.1 Sol require the Responses API for tool calling" ([Function calling](https://developers.openai.com/api/docs/guides/function-calling)).
  - "Starting with GPT-5.4, Chat Completions does not support tool calling with `reasoning_effort` values other than `none`" ([Migrate to the Responses API](https://developers.openai.com/api/docs/guides/migrate-to-responses)).
  - `reasoning.effort: "max"` is accepted by Responses but Chat Completions rejects `max` with HTTP 400 (`unsupported_value`) for `gpt-6.3-astra`; try `xhigh` there ([Reasoning models](https://developers.openai.com/api/docs/guides/reasoning)).
  - Reasoning summaries and reasoning context controls exist only in Responses.
- **The two APIs are different shapes, not one shape with an alias.** Chat Completions is `messages[]` → `choices[0].message`; Responses is `input` (string or item array) → `output` (typed item array). `n` is not supported in Responses (one generation per request); "Newer models reject an explicit `n`, even `n=1`" in Chat Completions ([Chat create](https://developers.openai.com/api/reference/resources/chat/subresources/completions/methods/create), [Migrate](https://developers.openai.com/api/docs/guides/migrate-to-responses)).

---

## 2. Chat Completions wire contract

Endpoint: `POST /v1/chat/completions` ([Create chat completion](https://developers.openai.com/api/reference/resources/chat/subresources/completions/methods/create)).

### Request body (top-level fields, current reference)

| Field | Notes |
|---|---|
| `model` | Model id string (or enum of current models). |
| `messages` | Array of message params: roles `developer`, `system`, `user`, `assistant`, `tool`; assistant messages may carry `tool_calls`, `refusal`, `audio`, `annotations`; tool messages carry `tool_call_id`. |
| `tools`, `tool_choice`, `parallel_tool_calls` | Function/custom tools; see §5. |
| `response_format` | `text`, `json_object`, or `json_schema` (with `name`, `strict`, `schema`); see §7. |
| `reasoning_effort` | Default `"medium"`; model-dependent values; see §6. |
| `max_completion_tokens` / `max_tokens` | Upper bounds including visible + reasoning tokens (`max_completion_tokens`). |
| `stream`, `stream_options` | SSE streaming; `include_usage`, `include_obfuscation`. |
| `temperature`, `top_p`, `presence_penalty`, `frequency_penalty`, `seed`, `stop`, `logit_bias`, `logprobs`, `top_logprobs`, `n` | Sampling/decoding. `stop` is unsupported on some newer models ("Omit `stop` for models that do not support stop sequences, including `gpt-6.3-astra` and `gpt-6-luna`"). |
| `audio`, `modalities` | Audio output (`modalities: ["text","audio"]` + `audio: {voice, format}`). |
| `store` | Whether to store the completion for retrieval/distillation/evals. Default depends on the project's API call logging setting; new orgs default to per-call, i.e. effectively `false` when omitted ([Migrate](https://developers.openai.com/api/docs/guides/migrate-to-responses)). |
| `metadata`, `service_tier`, `safety_identifier`, `user`, `prompt_cache_key`, `prompt_cache_options`, `prompt_cache_retention` | Platform/caching/identity fields. `user` is being replaced by `safety_identifier` + `prompt_cache_key`. |
| `prediction`, `moderation`, `verbosity`, `web_search_options` | Predicted outputs, moderation, verbosity, legacy web-search options. |
| `functions`, `function_call` | Deprecated in favor of `tools` / `tool_choice`. |

### Response shape (`ChatCompletion`)

- `id`, `object: "chat.completion"`, `created`, `model`, `system_fingerprint`, `service_tier`, `metadata`, `moderation`, `usage`.
- `choices[]`: `index`, `finish_reason` (`stop` | `length` | `tool_calls` | `content_filter` | `function_call`), `logprobs`, `message`.
- `message`: `role: "assistant"`, `content` (string or null), `refusal` (string or null), `tool_calls[]` (`{id, type: "function", function: {name, arguments}}`), `annotations`, `audio`, deprecated `function_call`.
- `usage`: `prompt_tokens`, `completion_tokens`, `total_tokens`, plus `prompt_tokens_details` (`cached_tokens`, `audio_tokens`, `image_tokens`, `text_tokens`, `cache_write_tokens`) and `completion_tokens_details` (`reasoning_tokens`, `audio_tokens`, `accepted_prediction_tokens`, `rejected_prediction_tokens`, `text_tokens`).

### Streaming

SSE chunks with `object: "chat.completion.chunk"`, each carrying `choices[].delta` (`content`, `role`, `refusal`, `tool_calls[]` with `index` + partial `function.arguments`, `audio`, `obfuscation`) and `finish_reason`. The stream ends with `data: [DONE]` ([Chat streaming events](https://developers.openai.com/api/reference/resources/chat/subresources/completions/streaming-events), [Chat create example](https://developers.openai.com/api/reference/resources/chat/subresources/completions/methods/create)). `stream_options.include_usage` adds a final usage chunk; `stream_options.include_obfuscation` (default on) adds a random-length `obfuscation` string field to delta events to normalize chunk sizes. Tool-call deltas are indexed by `choices[0].delta.tool_calls[].index` and must be accumulated client-side.

---

## 3. Responses wire contract

Endpoint: `POST /v1/responses` ([Create a response](https://developers.openai.com/api/reference/resources/responses/methods/create)). Related endpoints: `GET /responses/{id}`, `DELETE /responses/{id}`, `POST /responses/{id}/cancel` (background only), `GET /responses/{id}/input_items`, `POST /responses/input_tokens`, `POST /responses/compact` ([Compact](https://developers.openai.com/api/reference/resources/responses/methods/compact)).

### Request body (top-level fields, current reference)

| Field | Notes |
|---|---|
| `model` | Model id. |
| `input` | String **or** array of input items (messages, images/files/audio, function calls/outputs, reasoning, item references, compaction/config items, etc.). |
| `instructions` | System/developer guidance inserted into the context for this request. With `previous_response_id`, applies only to the request that supplies it (initial `developer` message stays in the chain) ([Conversation state](https://developers.openai.com/api/docs/guides/conversation-state)). |
| `tools`, `tool_choice`, `parallel_tool_calls` | Function, custom, and built-in/hosted tools; `parallel_tool_calls` defaults `true`. |
| `reasoning` | `{effort, summary, mode, context, ...}`; see §6. |
| `text` | `{format: {type: "text"|"json_schema"|"json_object", ...}, verbosity}`; see §7. |
| `max_output_tokens`, `max_tool_calls` | Output cap (visible + reasoning) and cap on built-in tool calls. |
| `temperature`, `top_p`, `top_logprobs` | Sampling/logprobs. |
| `stream`, `stream_options` | `stream_options.include_obfuscation` only. |
| `store` | **Defaults to `true`**; responses retained at least 30 days unless `store: false` or ZDR. |
| `previous_response_id`, `conversation` | Provider-side state; mutually exclusive. |
| `context_management` | `[{type: "compaction", compact_threshold: int >= 1000}]`; server-side compaction (§9). |
| `include` | Extra output data: `reasoning.encrypted_content`, `message.input_image.image_url`, `message.output_text.logprobs`, `file_search_call.results`, `web_search_call.action.sources`, `computer_call_output.output.image_url`, `code_interpreter_call.outputs`. |
| `truncation` | `"auto"` | `"disabled"` (default `disabled`). |
| `metadata`, `safety_identifier`, `service_tier`, `user`, `prompt_cache_key`, `prompt_cache_options`, `prompt_cache_retention` | Platform/caching/identity fields. |
| `background`, `background_options` | Async execution; `completion_window` `soonest`/`2h`/`8h`. |
| `image` | `{context_compression: "auto"|"enabled"|"disabled"}` for tool images. |
| `moderation`, `access_programs`, `storage_routing`, `prompt` | Platform-specific; `prompt` (saved prompts) is deprecated. |

### Input item union

`ResponseInput` is a union of **at least 36 item types**, including: `EasyInputMessage` and `Message` (roles `user`, `assistant`, `system`, `developer`; optional assistant `phase`), `ResponseOutputMessage`, `FunctionCall`, `FunctionCallOutput`, `ToolSearchCall`/`ToolSearchOutput`, `FileSearchCall`, `ComputerCall`/`ComputerCallOutput`, `WebSearchCall`, plus reasoning items, `item_reference`, `additional_tools`, `configuration_update`, `compaction_trigger`, custom tool calls, shell calls, and video/audio reference items ([Responses create](https://developers.openai.com/api/reference/resources/responses/methods/create)).

Content parts inside messages: `input_text` (`text`, optional `prompt_cache_breakpoint`), `input_image` (`image_url` or `file_id`, `detail`), `input_file`, `input_audio` (`audio_url` base64 data URL or `file_id`; remote audio URLs are not supported), video references via `video_read`/execution mode.

### Response object (`object: "response"`)

`id`, `created_at`, `status`, `error` (nullable typed error), `incomplete_details`, `instructions`, `model`, `output[]`, optional `output_text` (SDK helper aggregates text; do not assume `output[0].content[0].text` — [Text generation](https://developers.openai.com/api/docs/guides/text)), `parallel_tool_calls`, `previous_response_id`, `conversation`, `reasoning`, `store`, `temperature`, `text`, `tool_choice`, `tools`, `top_p`, `truncation`, `usage`, `metadata`, `service_tier`, `background`, `completed_at`, `max_output_tokens`, `max_tool_calls`, `prompt_cache_key`, `safety_identifier`, `incomplete_details`, `input_transformations`, `tool_usage`.

- `output[]` items are typed (`message`, `reasoning`, `function_call`, `web_search_call`, `file_search_call`, `image_generation_call`, `compaction`, etc.). Reasoning items can include `summary` and, in stateless mode, `encrypted_content`.
- `usage`: `input_tokens`, `output_tokens`, `total_tokens`, `input_tokens_details` (`cached_tokens`, `cache_write_tokens`), `output_tokens_details` (`reasoning_tokens`).

### Streaming (typed semantic events)

SSE frames have both an `event:` name and a JSON `data:` payload whose `type` equals the event name and which carries a monotonically increasing `sequence_number`. **There is no `data: [DONE]`** ([Responses create streaming example](https://developers.openai.com/api/reference/resources/responses/methods/create), [Responses streaming events](https://developers.openai.com/api/reference/resources/responses/streaming-events)).

The reference defines **59 event types**. Groups:

- **Lifecycle:** `response.created`, `response.in_progress`, `response.completed`, `response.failed`, `response.incomplete`, `response.queued`, `error`.
- **Items/parts:** `response.output_item.added` / `.done`, `response.content_part.added` / `.done`.
- **Text/refusal:** `response.output_text.delta` / `.done`, `response.output_text.annotation.added`, `response.refusal.delta` / `.done`.
- **Function/custom tools:** `response.function_call_arguments.delta` / `.done`, `response.custom_tool_call_input.delta` / `.done`.
- **Reasoning:** `response.reasoning_summary_part.added` / `.done`, `response.reasoning_summary_text.delta` / `.done`, `response.reasoning_text.delta` / `.done`.
- **Hosted tools:** `response.web_search_call.*`, `response.file_search_call.*`, `response.code_interpreter_call.*`, `response.code_interpreter_call_code.*`, `response.image_generation_call.*`, `response.mcp_call.*`, `response.mcp_list_tools.*`, `response.shell_call_command.*`, `response.shell_call_output_content.*`.
- **Compaction:** `response.compaction.compacting` (emitted when summary content is sampled for a compaction trigger; carries no summary content).
- **Audio:** `response.audio.delta` / `.done`, `response.audio.transcript.delta` / `.done`.

Consumer rules from the streaming guide ([Streaming API responses](https://developers.openai.com/api/docs/guides/streaming-responses)): treat streamed text as provisional until `response.completed`; `response.output_text.done` only finalizes one part; handle `response.incomplete`, `response.failed`, and `error` separately; an iterator can end without an exception while the response is unfinished; keep partial text marked incomplete. Background responses with `stream: true` resume from the last saved event cursor instead of creating a second response.

---

## 4. Tools / function calling

Sources: [Function calling](https://developers.openai.com/api/docs/guides/function-calling), [Migrate to the Responses API](https://developers.openai.com/api/docs/guides/migrate-to-responses), both create references.

| Aspect | Chat Completions | Responses |
|---|---|---|
| Tool definition | Externally tagged: `{type: "function", function: {name, description, parameters, strict}}` | Internally tagged: `{type: "function", name, description, parameters, strict}` |
| `strict` default | Non-strict by default | Omitting `strict` attempts strict normalization; falls back to non-strict best effort and returns the resolved tool with `strict: false`; set `strict: false` to opt out explicitly |
| Model call | Assistant `message.tool_calls[]` = `{id, type, function: {name, arguments}}`; `finish_reason: "tool_calls"` | Output item `function_call` = `{type, id, call_id, name, arguments, status}` |
| Tool result | Message `{role: "tool", tool_call_id, content}` | Input item `{type: "function_call_output", call_id, output}`; `output` is a string or an array of image/file content parts |
| Parallel calls | `parallel_tool_calls` (default true) | `parallel_tool_calls` (default true); `max_tool_calls` caps built-in tools only |
| `tool_choice` | `none`, `auto`, `required`, specific function, allowed tools | Same, plus built-in tool choice forms |
| Streaming | `delta.tool_calls[].function.arguments` fragments | `response.output_item.added` → `response.function_call_arguments.delta` → `.done` → `response.output_item.done` |

- **Strict mode requirements** (both APIs, via Structured Outputs): every object must set `additionalProperties: false`; every property must be listed in `required`; optional values are modelled as required keys whose type array includes `"null"` (and enum includes `null`). `strict: true` with an incompatible schema is rejected with details; Responses falls back only when `strict` is omitted.
- **Reasoning items must be replayed with tool outputs in Responses.** "For reasoning models … any reasoning items returned in model responses with tool calls must also be passed back with tool call outputs"; keep original order and append new items ([Reasoning models § Keeping reasoning items in context](https://developers.openai.com/api/docs/guides/reasoning)).
- **Custom tools** accept free-form text (optionally constrained by Lark or regex context-free grammars); they are a Responses/Chat tool type, not JSON-schema functions. Harutal's code mode likely only needs function tools.
- **Hosted tools** (web search, file search, computer use, code interpreter, MCP, image generation) are Responses-native. Chat Completions "cannot use OpenAI-hosted tools natively" except the legacy `web_search_options` field.
- **Tool search** (`defer_loading`, `tool_search_call`/`tool_search_output`) is supported on `gpt-5.4`+ and some providers (DeepSeek supports client-executed `tool_search` on `deepseek-flash`).

---

## 5. Reasoning items and effort

Sources: [Reasoning models](https://developers.openai.com/api/docs/guides/reasoning), [Responses create](https://developers.openai.com/api/reference/resources/responses/methods/create), [Chat create](https://developers.openai.com/api/reference/resources/chat/subresources/completions/methods/create).

### Request controls

- **Effort.** `reasoning.effort` (Responses) / `reasoning_effort` (Chat). Values are model-dependent: `none`, `minimal`, `low`, `medium`, `high`, `xhigh`, `max`. Defaults are model-dependent (`gpt-6.3-astra` and `gpt-5.5` default to `medium`; GPT-6.1 Sol defaults to `medium`). For `gpt-6.3-astra` text-only requests, Chat accepts `low`/`medium`/`high`/`xhigh` and rejects `max` (try `xhigh`); Responses accepts all five. GPT-6 Astra and GPT-6.2 models reject `none`; GPT-6.1 Sol rejects `none` and `minimal`; `gpt-5.4` rejects `minimal`. Reasoning tokens are billed as output tokens and count toward the context window; they appear in `usage.output_tokens_details.reasoning_tokens`.
- **Mode (Responses only).** `reasoning.mode: "standard" | "pro"` on supported GPT-5.6/GPT-6 models (not GPT-6.3 Astra). Mode and effort are independent; pro mode does more model work and bills at standard token rates.
- **Summary (Responses only).** `reasoning.summary: "auto" | "concise" | "detailed"`; opt-in; summaries land in the reasoning item's `summary` array. Raw reasoning tokens are never exposed.
- **Context (Responses only).** `reasoning.context: "auto" | "current_turn" | "all_turns"`. GPT-5.6 family defaults to `all_turns`; earlier models default to `current_turn`. The response echoes the effective value. `all_turns` requires access to earlier response items (`previous_response_id`, conversation, or manual replay) and only reuses reasoning within the same model family.
- **Encrypted reasoning.** In stateless mode (`store: false` or ZDR), reasoning items include `encrypted_content` by default; the legacy `include: ["reasoning.encrypted_content"]` is accepted for compatibility but not required. Pass the opaque items back in later requests.
- **Mid-conversation changes (Responses).** A `configuration_update` input item can change `reasoning.effort` and `text.format` for subsequent responses without changing the request-level fields (preserves prompt-cache prefix). Supported on GPT-6+ standard single-agent mode; each update replaces the whole setting (format update accepts `json_schema` and `text` only).
- **Phase.** Assistant messages may carry `phase: "commentary" | "final_answer"` (recommended for GPT-5.4/5.5 long tool-heavy flows); replay the original `phase` or preambles may be treated as final answers.

### Reasoning-item retention

The API removes reasoning items when: the model family changes or moves to a less capable model (`model_mismatch`), the organization/user changes (`organization_mismatch`), on GPT-6.2+ the history prefix before the item changes (`prefix_mismatch`) or the `safety_identifier` differs (`end_user_mismatch`), or the model uses only current-turn reasoning (`turn_boundary`). `input_transformations` on the response diagnoses removal. This matters for any harness that compacts or edits history: editing earlier messages can silently invalidate reasoning items.

### Chat Completions differences

- Chat Completions returns no reasoning items or summaries; only `usage.completion_tokens_details.reasoning_tokens` reports them. Provider extensions (DeepSeek `reasoning_content`, Together `reasoning`/`reasoning_content`) are non-OpenAI fields returned at the message top level.
- Tool calling with reasoning in Chat is restricted on newer OpenAI models (see §1).

---

## 6. Structured outputs

Sources: [Structured model outputs](https://developers.openai.com/api/docs/guides/structured-outputs), create references.

- **Shape.** Responses: `text.format = {type: "json_schema", name, strict, schema}` (or `{type: "json_object"}`, or `{type: "text"}`). Chat Completions: `response_format = {type: "json_schema", json_schema: {name, strict, schema}}` (or `{type: "json_object"}`). Using `response_format` in a Responses request is a common migration error.
- **Refusals.** A safety refusal is surfaced in a `refusal` field rather than schema-conforming content; applications must check for refusals, incomplete responses (`incomplete_details` / `finish_reason: "length"`), and API errors. Structured Outputs "constrains completed, non-refusal model output"; it does not validate business rules.
- **Supported JSON Schema subset.** Types `string`, `number`, `boolean`, `integer`, `object`, `array`, `enum`, `anyOf`. Root must be an object (root `anyOf` is rejected; discriminated unions are allowed only nested inside an object). All fields must be `required`; `additionalProperties: false` required on every object. Supported keywords include `minLength`/`maxLength`/`pattern`/`format` (date-time, time, date, duration, email, hostname, ipv4, ipv6, uuid), numeric bounds/`multipleOf`, array `minItems`/`maxItems`. Unsupported: `allOf`, `not`, `dependentRequired`, `dependentSchemas`, `if`/`then`/`else`. `$defs`/definitions and recursive schemas are supported. Limits: 5,000 object properties per root/definition, 10 nesting levels, 120,000 Unicode code points of names/enum/const strings, 1,000 enum values per schema (and if >250 enum values, 15,000 code points). Fine-tuned models drop several string/number/array keywords.
- **Streaming.** JSON deltas arrive through text/argument delta events; the guide recommends relying on SDK helpers for streaming structured data. `response.output_text.done` does not guarantee the whole response completed.
- **JSON mode.** `json_object` only guarantees valid JSON (and requires the word "JSON" somewhere in the context); it does not follow a schema. Providers differ sharply here (DeepSeek replaces non-JSON with spaces; see §12).

---

## 7. Multimodal inputs and outputs

### Images (vision)

- **Chat Completions:** content part `{type: "image_url", image_url: {url, detail}}` — URL or base64 data URL ([Images and vision](https://developers.openai.com/api/docs/guides/images-vision)).
- **Responses:** content part `{type: "input_image", image_url | file_id, detail}`. Input can be a fully qualified URL, a base64 data URL, or a Files API file ID.
- **Formats/limits (OpenAI):** PNG, JPEG, WEBP, non-animated GIF; up to 512 MB total payload per request; up to 1,500 images per request; up to 30,000 patches per image after model/detail resizing (images over the limit are rejected, not resized). `detail` ∈ `low`, `high`, `original`, `auto` (default `auto`; model-specific sizing tables).
- Vision is supported in both APIs on mainline models.

### Audio

- **Chat Completions supports audio input and output.** Output: `modalities: ["text","audio"]` + `audio: {voice, format}` with an audio-capable model such as `gpt-audio-1.5`; response `message.audio` contains `id`, base64 `data`, `transcript`, `expires_at`; streamed audio arrives as partial deltas ([Audio in Chat Completions](https://developers.openai.com/api/docs/guides/audio-chat-completions)). Input: content part `{type: "input_audio", input_audio: {data, format}}`.
- **Responses supports audio input only** (understanding, not speech generation). Content part `{type: "input_audio", audio_url | file_id}`; `audio_url` must be a base64 data URL (no remote audio URLs); uploaded file via Files API with `purpose: "user_data"`. Only `gpt-6.3-astra` currently supports audio understanding in Responses. Limits: up to 20 minutes per clip; 100 MiB uploaded file / 50 MiB inline data URL; 64 MiB decoded audio per request across all recordings including earlier turns and tool results; ~600 context tokens/minute and 1,200 billable input tokens/minute. Formats: wav, mp3, m4a, webm, ogg, pcm (raw PCM: mono, signed 16-bit LE, sample rate 8–48 kHz) ([Audio understanding](https://developers.openai.com/api/docs/guides/audio-understanding)).

### Video

- **Video is not a plain content part.** Only `gpt-6.3-astra` supports video understanding, via a native `video_read` tool in the Responses API. The model agentically requests metadata or segments (frames at an FPS, optional crop/resize, audio clip); results are returned as `video_read_call_output` items (server-hosted via Files API or client-executed by the app). Limits include 50 MiB per inline image/audio data URL, 512 MiB total inline data URLs per request (including replayed items and URL prefixes), and the 64 MiB decoded-audio cap ([Video understanding](https://developers.openai.com/api/docs/guides/tools-video-understanding)).

### Chat vs Responses modality summary

From the migration guide: Chat Completions has audio input **and output**; Responses has audio **input only**; vision, structured outputs, function calling are in both. Hosted tools, MCP, image generation, computer use, code interpreter, and reasoning summaries are Responses-side (or Responses + SDK).

---

## 8. Stateful conversations, `previous_response_id`, Conversations, compaction

Sources: [Conversation state](https://developers.openai.com/api/docs/guides/conversation-state), [Compaction](https://developers.openai.com/api/docs/guides/compaction), [Compact endpoint](https://developers.openai.com/api/reference/resources/responses/methods/compact), [Responses create](https://developers.openai.com/api/reference/resources/responses/methods/create).

### State options in Responses

1. **Manual (stateless) replay.** Pass the full `input` item list on every request. For reasoning models, preserve every item in `output` (including encrypted reasoning items and assistant `phase`) and append new items in order.
2. **`previous_response_id`.** Chain responses; only the new input is sent. `instructions` apply only to the request that supplies them; a `developer` message in the initial input stays in the chain. Responses are stored 30 days by default (`store: true`); set `store: false` for stateless/ZDR. **All prior input tokens in the chain are still billed as input tokens.** Cannot be combined with `conversation`.
3. **Conversations API.** `POST /conversations` creates a durable object; pass `conversation: <id>` on responses. Items persist with no 30-day TTL. `conversation` and `previous_response_id` are mutually exclusive.
4. **WebSocket mode.** Persistent socket with repeated `response.create` events; continuation uses the same `previous_response_id` semantics; connection-local cache holds recent responses; an uncached ID requires resending full context with `previous_response_id: null`.

### Compaction (Responses)

- **Server-side compaction:** add `context_management: [{type: "compaction", compact_threshold: N}]` (N ≥ 1000) to `POST /responses`. When rendered tokens cross the threshold, the server compacts, emits an encrypted `compaction` output item in the same stream, and prunes context before continuing. The compaction item is opaque. ZDR-friendly with `store: false`. For stateless input-array chaining, append output items as usual; with `previous_response_id`, pass only the new user message and do not prune manually. After appending output items, you may drop items before the most recent compaction item to reduce latency. If the conversation had `configuration_update` items, the API emits one fresh `configuration_update` after the compaction item carrying the latest `reasoning.effort` and `text.format`; replay it in order. `additional_tools` declarations are preserved inside the automatic compaction item.
- **Explicit trigger:** append `{"type": "compaction_trigger"}` as the last input item. Returns a `compaction` item without a fresh `configuration_update`; the compaction item does **not** carry earlier `additional_tools`; restate changed settings with a `configuration_update` after the summary.
- **Standalone endpoint `POST /v1/responses/compact`:** fully stateless and ZDR-friendly. Send the full window (which must still fit the model context); receive a new compacted window (an encrypted compaction item plus retained items). **Do not prune the output** — it is the canonical next context window. Rejects histories containing `configuration_update` items (including via `previous_response_id`); strip updates, compact, then append one fresh `configuration_update` with the latest effort/format, then the next user message. Does not restore `additional_tools`.
- **Streaming event:** `response.compaction.compacting` is emitted while summary content is sampled; it carries no summary content.

### Chat Completions

- Stateless; the application sends the accumulated `messages` each turn. `store` only controls platform-side retention of the completion for retrieval/distillation/evals, not conversation continuation. There is no `previous_response_id` or Conversations equivalent.

---

## 9. Model listing

`GET /v1/models` ([Models — List](https://developers.openai.com/api/reference/resources/models/methods/list)):

- Query: `after`, `limit` (1–10,000, default 10,000), `order` (`asc` | `desc`, default `desc`).
- Response: `{object: "list", data: [{id, object: "model", created, owned_by, shutdown_date}], first_id?, last_id?, has_more?}`.
- **OpenAI's model object carries no capability metadata** (no context window, modalities, reasoning levels, or protocol support). Capability data must come from presets/user overrides, or from providers that enrich `/models` (notably DeepSeek and OpenRouter — see §12).

---

## 10. Differences at a glance

| Capability | Chat Completions | Responses |
|---|---|---|
| Endpoint | `POST /v1/chat/completions` | `POST /v1/responses` |
| Input | `messages[]` (roles, content, tool_calls) | `input`: string or typed item array |
| Output | `choices[0].message` | `output[]` typed items (+ optional `output_text`) |
| Multiple generations | `n` (newer models reject even `n=1`) | Not supported |
| State | Stateless (client replays `messages`) | `store` default true, `previous_response_id`, Conversations |
| Server-side compaction | No | `context_management`, `compaction_trigger`, `/responses/compact` |
| Streaming | `chat.completion.chunk` deltas, ends `data: [DONE]` | Typed SSE events with `sequence_number`, terminal `response.completed`/`incomplete`/`failed`, no `[DONE]` |
| Function tools | `tools[].function` (externally tagged) | `tools[].name` (internally tagged) |
| Tool result | `role: "tool"` message | `function_call_output` item with `call_id` |
| Tool strict default | Non-strict | Attempts strict, falls back with `strict: false` |
| Reasoning effort | `reasoning_effort`; model limits; `max` rejected on gpt-6.3-astra; GPT-6 Astra/6.1 Sol need Responses for tools | `reasoning.effort` incl. `max`; `reasoning.mode`, `.summary`, `.context`; reasoning items + encrypted content |
| Structured outputs | `response_format` | `text.format` |
| Images | `image_url` content part | `input_image` content part (URL, data URL, file_id) |
| Audio | Input **and** output | Input only (gpt-6.3-astra) |
| Video | No native video tool | `video_read` tool (gpt-6.3-astra) |
| Hosted tools (web/file search, code interpreter, computer use, MCP, image gen) | Not native (legacy `web_search_options` only) | Native |
| Developer role | Supported | Supported (or top-level `instructions`) |
| Error shape | `{error: {message, type, param, code}}` | Same plus typed response `error` object and `status: "failed"` |
| API errors on unsupported fields | Provider-dependent; OpenAI returns 400 | OpenAI returns 400; several compatible providers silently ignore |

---

## 11. Provider compatibility

The matrix below records what each provider's first-party docs say about the OpenAI-compatible surface, plus live checks where marked. "Chat" = `/v1/chat/completions`; "Responses" = `/v1/responses`.

| Provider | Chat | Responses | Stateful Responses | Tools | Structured outputs | Reasoning | Notable gaps |
|---|---|---|---|---|---|---|---|
| **OpenAI** | Yes | Yes | Yes (`store`, `previous_response_id`, Conversations, compaction) | Yes + hosted | Yes (`text.format`, `response_format`) | Effort/mode/summary/context, encrypted items | `n` rejected by newer models; Chat tool+reasoning restricted on newer models |
| **OpenRouter** | Yes | Yes, **stateless only** | No: `store: true` or non-null `previous_response_id` rejected with 400 | Yes (function + server tools) | Yes | `reasoning.effort` minimal/low/medium/high; `configuration_update` | Compaction only for OpenAI/Azure-served OpenAI models; translated providers drop `context_management`; reduced error codes + `error_type` |
| **Ollama** | Yes | Yes (v0.13.3+), **stateless only** | No (`previous_response_id`/`conversation` unsupported) | Chat: yes (no `tool_choice`); Responses: yes | Chat: `response_format`; Responses: not listed | `reasoning_effort` / `reasoning.effort`; `think` extension; summaries in Responses | Chat: no `tool_choice`, `logit_bias`, `user`, `n`, logprobs; vision base64 only (no image URL); cloud has no stateful Responses |
| **llama.cpp server** | Yes | Yes (build 12826 verified), **stateless only** | No: accepts `store: true` and returns an id, but rejects `previous_response_id` with 400 and stores no response | Responses: yes (verified with a `run_code` tool call); Chat: template-dependent | Not documented here | `reasoning_text` / `reasoning_content`; template-dependent controls | Automatic prompt cache reports `cached_tokens`; reasoning `encrypted_content` may be empty; local server ignores the API key |
| **LM Studio** | Yes | Yes | **Yes** (`previous_response_id` example) | Chat: tool params listed; Responses: tools + remote MCP (opt-in) | Not listed on Chat parameter list | `reasoning.effort` example | Small documented parameter surface on Chat (no `response_format` listed); state is local-process |
| **vLLM** | Yes (+ batch) | Yes (+ retrieve/cancel) | `store` default true; `previous_response_id` supported | Yes; `parallel_tool_calls` best-effort | Yes | `reasoning` passed through; `include_reasoning` extension | No `context_management`/compaction, no `conversation`; `prompt_cache_key` ignored; `prompt_cache_*`/ `safety_identifier` echoed but not acted on; background requires `store: true` |
| **DeepSeek** | Yes | Yes, **stateless** | No: `store` unsupported (always false), `previous_response_id`/`conversation` unsupported | Responses: function, web_search (v4-pro), client `tool_search` (flash), `apply_patch` custom; Chat: function tools | Responses: `text.format` fully supported; Chat: `json_object` (no `json_schema` in Chat docs) | `reasoning_effort` none/low/high/max (aliases mapped); `thinking` toggle; `reasoning_content` in Chat | Unsupported Responses params are **silently ignored** (incl. `include`, `truncation`, `context_management`, `stream_options`); context overflow returns 400; `parallel_tool_calls` ignored |
| **Together** | Yes | Yes | Docs list `responses.create` supported; state details not in compat page | Yes | Yes (`response_format`) | `reasoning_effort` only on GPT-OSS (low/medium/high); other controls are Together-native | `store`, `metadata`, `prediction`, `service_tier` accepted but ignored; `n` not on all models; `logit_bias` mostly unsupported; vision `detail` ignored; `reasoning_content` field name model-dependent; usage token-detail location varies; errors match on HTTP status |
| **Fireworks** | Yes | Yes (stateful; reasoning, tools, MCP, streaming) | Stateful persisted responses per docs | Yes | Yes (JSON schema + grammars) | `reasoning_content` in chat/training schema | `max_tokens` auto-truncated to fit context (`context_length_exceeded_behavior`, default `truncate`); streaming usage in final chunk by default |
| **OpenCode Console / Go** | Yes (`/inference[/go]/openai/v1/chat/completions`) | Yes (`/inference[/go]/openai/v1/responses`) | Translation layer; state details not documented here | Yes (translated per model) | Not documented here | Per-model `capabilities.reasoning.effort` in the model list | Text generation requires `x-opencode-session: ses_...` (400 `MissingSessionID` without it) and a product User-Agent; base URLs `/inference` (pay-as-you-go) and `/inference/go` (Go) |

### Mixed-model routes behind one endpoint (finding 09, 2026-12-30)

One base URL can serve several models with different `previous_response_id` behavior, so the
response-state detection cache is scoped to provider, base URL, protocol, **and model**
(ADR 0043). The matrix below was measured with the deterministic loopback in
`crates/harutal-agent/tests/route_capabilities.rs`, which stores each response it creates with the
user markers it actually saw, so "the first marker survived the second request" is asserted on the
provider side rather than inferred from HTTP 200.

| Synthetic route | Behavior | `autodetect`, cold cache | `autodetect`, warm cache | explicit `stateful` | explicit `stateless` |
|---|---|---|---|---|---|
| `route-honors` | Validates `previous_response_id`; unknown id → 404 `previous_response_not_found`; known id → restores the stored chain | probe → 404 (`stateful` cached); the next turn sends `previous_response_id` and the first marker survives | no probe; continues statefully | probe validated, then stateful | no probe; `store: false`, full history |
| `route-ignores` | 200; silently ignores `previous_response_id` (delta input only) | probe → normal response → switches to stateless + runtime warning; real requests `store: false` with full history | no probe; stays stateless | probe ignored → turn ends `Error`, no real request, no cache entry | no probe; `store: false` |
| `route-rejects` | 400 `does not support 'previous_response_id' or 'store'` | probe → `StatefulUnsupported` → stateless + warning | no probe; stays stateless | probe unsupported → turn ends `Error`, no real request, no cache entry | no probe; `store: false` |

Controls in the same suite: valid continuation (the marker survives), chain expiry (one
`response/chain-reset { expiry_recovery }` then a full-history retry; a single expiry keeps
stateful), inconclusive probe (500 → the real request stays stateful and nothing is cached), and
both explicit modes above. Cancellation and the probe's non-logging rules are covered by
`crates/harutal-agent/tests/behavioral_cd.rs`.

Invariants demonstrated across the A → B → A and B → A runs, cold, warm, and after reopening the
session:

- **No `previous_response_id` ever crossed models.** Every captured request continued only a
  response created by its own model; a model switch logs `response/chain-reset { model_change }`
  and the first request after it resends the full history.
- **One probe per route.** Each model probes once on a cold cache, and a reopened session reuses
  both cached resolutions without probing again.
- **Each model's markers survived its own second request.** Before ADR 0043 the provider-scoped
  cache let model A's positive result suppress model B's probe, so B's second request carried only
  the newest marker; and a stateless resolution learned from B forced A stateless forever.

**Live combinations: unknown.** No live provider or gateway conformance run was performed for this
finding. A live check belongs behind explicit opt-in with synthetic inputs only, and must report
per model id rather than per endpoint. Endpoints whose documented behavior differs per route today
are the ones to watch: OpenRouter and OpenCode Console (stateless only, explicit 400), llama.cpp
server (stateless; rejects `previous_response_id`), DeepSeek (silently ignores `store` and
`previous_response_id`), vLLM and LM Studio (stateful supported), Fireworks (stateful per model,
but Nexus accounts never store). Whether any one of them behaves uniformly across all of its model
ids is untested.

**Support is not consent.** A validated `stateful` result proves the route checks
`previous_response_id`; it says nothing about retention or consent. Fireworks Nexus, for example,
accepts `store: true` with 200 and still stores nothing. `response_state = "stateless"` remains the
explicit choice for ZDR and privacy-sensitive work.

### Provider notes and traps

**OpenRouter** ([Responses overview](https://openrouter.ai/docs/api_reference/responses/overview), [compaction](https://openrouter.ai/docs/api_reference/responses/compaction), [error handling](https://openrouter.ai/docs/api_reference/responses/error-handling), [basic usage](https://openrouter.ai/docs/api_reference/responses/basic-usage), [models API](https://openrouter.ai/docs/api/api-reference/models/list-all-models-and-their-properties)):
- Responses API is explicitly **stateless**; `store: true` or non-null `previous_response_id` is a 400. Replayed assistant messages require `id` and `status` fields; replayed assistant content uses `output_text`, user content `input_text`.
- Compaction warning: "Compaction is supported for OpenAI models served by OpenAI or Azure. Providers whose requests are translated to another API format, such as Chat Completions or Anthropic Messages, drop the field and return a normal response without a `compaction` item." A compaction item is only readable by the provider that produced it.
- Error format `{error: {code, message}, metadata}` with a **reduced** code set (`invalid_prompt`, `rate_limit_exceeded`, `image_content_policy_violation`, `permission_denied`, `server_error`); failed responses add a top-level canonical `error_type` for precise classification.
- `function_call_output.output` accepts a string or an array of `input_text`/`input_image`/`input_file` parts.
- Model catalog `GET /api/v1/models` exposes `architecture.input_modalities`/`output_modalities`, `context_length`, `pricing`, `supported_parameters`, `top_provider.context_length`/`max_completion_tokens` — the richest machine-readable capability data among the providers studied.
- Model IDs are namespaced (`openai/...`, `anthropic/...`); reasoning effort documented as `minimal`/`low`/`medium`/`high` with `configuration_update` mid-conversation.

**Ollama** ([OpenAI compatibility](https://docs.ollama.com/api/openai-compatibility)):
- `/v1/chat/completions` supports streaming, JSON mode, `seed`, vision (base64 only; image URL unsupported), tools, `reasoning_effort` and `reasoning.effort`, `stream_options.include_usage`, `max_tokens`/`max_completion_tokens`. Unsupported: `tool_choice`, `logit_bias`, `user`, `n`, logprobs.
- `/v1/responses` (added v0.13.3) is stateless only: no `previous_response_id` or `conversation`; supported fields are `model`, `input`, `instructions`, `tools`, `stream`, `temperature`, `top_p`, `max_output_tokens`, `reasoning.effort`, `think` (extension), and `truncation` (local server). Supports streaming, function tools, reasoning summaries.
- Local server ignores the API key; cloud requires `OLLAMA_API_KEY` and supports stateless Responses + `web_search` tool but not stateful Responses or custom/freeform tool-call replay.
- Reasoning effort names are model-defined via `/api/show`; compatibility aliases (`minimal`→`low`, `xhigh`/`ultra`→`max`) are applied for models without metadata.

**llama.cpp server** (verified live 2026-12-27 on build 12826, commit 8e23278c7, LiquidAI/LFM3-1.7B-GGUF):
- `/v1/responses` supports stateless streaming, `run_code` tool calls, usage, and `cached_tokens` (prompt cache). `store: true` is accepted and a response id is returned, but `GET /v1/responses/{id}` is 404 and every `previous_response_id` continuation returns 400 `{"error":{"message":"llama.cpp does not support 'previous_response_id'.","type":"invalid_request_error","code":400}}`. The one-token stateful preflight probe (ADR 0038) classifies this as `StatefulUnsupported` and resolves autodetect to stateless before any real request; explicit `stateful` fails with the actionable error instead of sending a real continuation.
- Use `response_state = "stateless"`, or `autodetect`, which probes once, falls back immediately on that explicit rejection, and caches stateless for the provider (ADR 0037/0038). Stateless requests still get provider prompt-cache hits; stateful chaining is not available.

**LM Studio** ([overview](https://lmstudio.ai/docs/developer/openai-compat), [Responses](https://lmstudio.ai/docs/developer/openai-compat/responses), [Chat](https://lmstudio.ai/docs/developer/openai-compat/chat-completions)):
- Implements `/v1/models`, `/v1/responses`, `/v1/chat/completions`, `/v1/embeddings`, `/v1/completions` (plus a native `/v1/decisions`).
- Responses supports `previous_response_id` follow-ups, streaming (`response.created`, `response.output_text.delta`, `response.completed`), tools, and opt-in remote MCP.
- Chat documented parameter list: `model`, `top_p`, `top_k`, `messages`, `temperature`, `max_tokens`, `stream`, `stop`, `presence_penalty`, `frequency_penalty`, `logit_bias`, `repeat_penalty`, `seed`.

**vLLM** ([OpenAI-compatible server](https://docs.vllm.ai/en/latest/serving/online_serving/openai_compatible_server.html), [Responses protocol source](https://github.com/vllm-project/vllm/blob/main/vllm/entrypoints/openai/responses/protocol.py)):
- Supports `/v1/completions`, `/v1/chat/completions` (+ batch), `/v1/responses` (create, retrieve, cancel), embeddings, transcriptions, translations.
- `ResponsesRequest` fields include `background`, `include` (6 literals), `input`, `instructions`, `max_output_tokens`, `max_tool_calls`, `metadata`, `parallel_tool_calls`, `previous_response_id`, `reasoning`, `store` (default true), `stream`, `temperature`, `text`, `tool_choice`, `tools`, `top_logprobs`, `top_p`, `truncation`, `user`, plus extensions (`top_k`, `min_p`, `repetition_penalty`, `seed`, `stop`, `include_reasoning`, `structured_outputs`, `session_id`, `priority`, `thinking_token_budget`, `vllm_xargs`, `cache_salt`, …).
- Gaps: no `context_management`, no `conversation`, no compaction endpoint; `prompt_cache_key` explicitly "not implemented yet and vLLM will ignore it"; `prompt_cache_options`/`prompt_cache_retention`/`safety_identifier` accepted and echoed but not acted on; `background` requires `store: true`; `previous_response_id` and `previous_input_messages` are mutually exclusive.
- Chat: `parallel_tool_calls: true` is best-effort (model-dependent, not guaranteed >1); `user` ignored; `--api-key` does not protect every endpoint (notably `/invocations`), so rely on network isolation.
- `/v1/responses/render` preprocesses a request without inference and returns prompt token IDs (useful for token budgeting).

**DeepSeek** ([Responses API guide](https://api-docs.deepseek.com/guides/responses_api), [Thinking mode](https://api-docs.deepseek.com/guides/thinking_mode), [Chat API](https://api-docs.deepseek.com/api/create-chat-completion), [JSON output](https://api-docs.deepseek.com/guides/json_mode), [List models](https://api-docs.deepseek.com/api/list-models)):
- Models: `deepseek-flash` (DeepSeek-V4.1-Flash) and `deepseek-v4-pro`.
- **Responses API** exists primarily for Codex compatibility, base URL `https://api.deepseek.com`. Supported: `model`, `input`, `instructions` (inserted as first system message), `stream`, `temperature`, `top_p`, `max_output_tokens`, `top_logprobs`, `tools` (function; `web_search` with `deepseek-v4-pro`; client-executed `tool_search` with `deepseek-flash`; `custom` only `apply_patch`), `tool_choice` (`none`/`auto`/`required`/function), `reasoning` (`effort` supported; `summary` accepted but never generated), `text` (`format` fully supported; `verbosity` accepted, no effect), `user`, plus extensions `safety_check`, `title`.
- **Not supported (silently ignored):** `previous_response_id`, `conversation`, `store` (always returns `store: false`), `background`, `metadata`, `include`, `prompt`, `truncation` (context overflow returns 400), `service_tier`, `safety_identifier`, `prompt_cache_key`/`retention`, `context_management`, `stream_options`. `parallel_tool_calls` and `max_tool_calls` are ignored (parallel is always enabled).
- Input items: `message` (roles user/assistant/system/developer; `developer` treated as `system` on flash and `user` on v4-pro; content `input_text`/`output_text`/`input_image`; `input_file` with `file_id` on user messages), `function_call` (merged into adjacent assistant message), `function_call_output` (string or content parts; images processed), `reasoning` (plain-text `content` merged into adjacent assistant message; `summary` and `encrypted_content` unsupported), `custom_tool_call`/`custom_tool_call_output`, `tool_search_call`/`tool_search_output`; other item types ignored.
- Streaming: SSE events carry `event` name and `sequence_number`; ends with `response.completed` / `response.incomplete` / `response.failed`; **no `data: [DONE]`**. Event list includes reasoning text deltas, function call argument deltas, custom tool input deltas, web search call progress, etc.
- **Chat Completions thinking mode:** `thinking: {type: enabled|disabled}` (default enabled, default effort `high`) and `reasoning_effort` `none`/`low`/`high`/`max` (compat aliases: `minimal`→`low`, `medium`/`xhigh`→`high`, `ultra`→`max`). In thinking mode `temperature`, `presence_penalty`, `frequency_penalty` have no effect; `top_p` behavior is model-specific. Chain-of-thought is returned in `message.reasoning_content` (and `delta.reasoning_content` when streaming). **With `tools`, the `reasoning_content` of all previous turns must be passed back or the API returns 400**; without `tools` it is ignored and not concatenated.
- Chat JSON mode uses `response_format: {type: "json_object"}` (not `json_schema`); it requires the word "json" in the prompt and replaces unrecognized non-JSON output with spaces.
- DeepSeek extensions: `latest_reminder` message role, `prefix` (beta, `/beta` base URL), `server_tool_calls` pass-back, `file` content part (`file_id`/`file_data`), image `detail` low/high/original/auto.
- **`GET /models` returns rich capability metadata**: `name`, `context_window` (1,048,576), `max_output_tokens` (393,216), `input_modalities` (`text`, `image`), `output_modalities` (`text`), `effort: {supported_levels, default_level}`, and `api_capabilities`.

**Together** ([OpenAI compatibility](https://docs.together.ai/docs/openai-api-compatibility), [Responses API](https://docs.together.ai/docs/inference/responses-api)):
- Endpoints: chat (streaming, vision, tools, `response_format`), completions, embeddings (dedicated only), audio speech/transcriptions/translations, `GET /v1/models`, `POST /v1/responses`. Not supported: Assistants/Threads/Runs, OpenAI-shaped batch/files, moderations, images.
- Model IDs are namespaced (`zai-org/...`); OpenAI names return 404. Errors are OpenAI-shaped but `type`/`code` are Together's — match HTTP status. `usage` places cached/reasoning counts differently by model (nested `*_details` vs flat `cached_tokens`), so read both defensively. Reasoning models return chain-of-thought in `reasoning` or `reasoning_content` depending on model; pass it back under the same key for preserved thinking/tool calling. `service_tier`, `store`, `metadata`, `prediction` accepted but ignored; `logit_bias` unsupported on most models; vision `detail` ignored; `reasoning_effort` only on GPT-OSS (`low`/`medium`/`high`).

**Fireworks** ([OpenAI compatibility](https://docs.fireworks.ai/tools-sdks/openai-compatibility), [Responses API](https://docs.fireworks.ai/guides/response-api)):
- OpenAI-compatible chat/completions; training data uses the same message schema plus `reasoning_content` thinking traces and per-message weights.
- `max_tokens` is auto-adjusted down when prompt + max_tokens exceeds context (`context_length_exceeded_behavior: "truncate" | "error"`, default `truncate`), unlike OpenAI's 400.
- Streaming returns `usage` in the final chunk (the one with `finish_reason`) by default; the OpenAI SDK's typed `Chunk` does not expose `usage` unless you read the raw object or use `include_usage` where supported.
- Fireworks also documents a stateful Responses API (`POST /responses`) with reasoning, tool calls, MCP, conversation continuation, and streaming ([API reference](https://docs.fireworks.ai/api-reference/post-responses)). Responses are stored by default; `store: false` opts out, and a response created with `store: false` can never be referenced by `previous_response_id`. Stored responses live in a cache that "can be evicted much sooner, often within about an hour", and the documented remedy for a lost stored response is to resend the history in `input` with a stable `prompt_cache_key` ([Response API guide](https://docs.fireworks.ai/guides/response-api), accessed 2026-12-26).
- **Verified live (2026-12-26):** a Fireworks **Nexus** account is zero-data-retention, so it *never* stores responses. `POST /responses` with `store: true` returns 200, but every `previous_response_id` continuation returns `404 {"error":{"type":"not_found_error","code":"model_not_found","message":"Model not found."}}` — a missing-*model* error for what is really a missing stored response, which is why `harutal-llm` reclassifies a missing-model 404 on a continuation as an expired chain. `GET /v1/responses/{id}` states it plainly: "responses are stored only when `store` is not false, and accounts with zero data retention (including all Nexus accounts) never store them". A minimal non-streaming body (`model` + `input` + `previous_response_id`) reproduces it, so the failure is the provider's, not a malformed request; `model` is required on continuations (`400 BAD_REQUEST` when omitted). Consequence: stateful Responses is unusable on Nexus accounts, and `response_state = "autodetect"` settles on stateless there (ADR 0031). Fireworks' automatic prefix cache still applies on the stateless path (`cached_tokens` ≈ 98% with a stable `prompt_cache_key`, ≈ 92% without).

**OpenCode Console / Go** ([Go](https://opencode.ai/docs/console/go/), [Harnesses](https://opencode.ai/docs/console/harnesses), [Inference API](https://opencode.ai/docs/console/api/inference), live check 2026-12-28):
- Base URLs: `https://opencode.ai/inference` (pay-as-you-go) and `https://opencode.ai/inference/go` (Go). OpenAI paths are `/openai/v1/chat/completions` and `/openai/v1/responses`; the model list answers at `GET /inference[/go]/v1/models` and also on `/openai/v1/models`.
- Text generation requires a stable per-conversation session id in `x-opencode-session` (documented shape `ses_...`). Live check 2026-12-28: `POST /inference/go/openai/v1/responses` and `/chat/completions` without the header return HTTP 400 `{"type":"error","error":{"type":"MissingSessionID","message":"Request is missing x-opencode-session and cannot be routed efficiently."}}` before credential checks; with the header the request reaches credential checks (401 with a bogus key). Clients should also identify themselves with their own User-Agent instead of a generic library name. Harutal sends both through a URL-scoped override (ADR 0039).
- Console translates each request to the model's native API family, so every paid/Go text model is reachable through both OpenAI protocols; free-tier chat models are limited to OpenCode itself (HTTP 403 for other clients).
- `GET /inference/go/v1/models` returns rich metadata (`name`, `canonical_id`, `capabilities.tools`, `capabilities.reasoning.effort`, `limit.context`, `limit.output`, `api.<family>.base_url`, `recommended_api`, `go.monthly_usage`) and is readable without a credential.
- Responses has no server-side state: `store: true` or `previous_response_id` is rejected with HTTP 400 and an explicit message — `store: OpenCode doesn't store responses; omit store or set it to false, and include earlier output in the input` for native Responses targets, `store: stored responses require a native Responses target; use store=false and send prior output items in input` for translated targets, and the analogous `previous_response_id: ...` messages. Harutal classifies these as `StatefulUnsupported` (ADR 0037), so `response_state = "autodetect"` falls back to stateless on the first probe and caches stateless for the provider. `store: false` with the full input works for both native and translated targets.
- An unknown model returns HTTP 400 with `{"error":{"type":"server_error","message":"Model <id> isn't included in OpenCode Go."}}`; the 400 status wins, so Harutal classifies it as `invalid_request` rather than a retryable server error.
- Chat Completions reasoning streams as `delta.reasoning_content` or `delta.reasoning` depending on the upstream model; Harutal captures and replays whichever field name the stream used.

---

## 12. Rust client crates

Metadata from crates.io API (accessed 2026-12-21) and crate source.

| Crate | Latest (date) | License / MSRV | Downloads (total) | Scope | Assessment |
|---|---|---|---|---|---|
| **async-openai** | 0.43.0 (2026-11-01) | MIT, Rust 1.75 | 12.9M, ~2,050 GH stars, active (pushed 2026-12-16) | Full OpenAI API: Responses (+ Conversations, websocket events, compaction), Chat Completions, Models, Audio, Images, Realtime, Batch, Files, Admin, etc. Feature-gated; `byot` raw-type escape hatch; tower middleware; WASM; retries on rate limit | Most complete and maintained Rust OpenAI client. Good reference; usable with caveats below. |
| **openai-api-rs** | 10.0.2 (2026-10-03) | MIT | 876k, ~484 stars | Chat, Completions, Images, Embeddings, Audio, Files, Assistants, Batch, Realtime, Responses | Smaller, older design; fewer typed features; less suitable for a harness needing lossless provider variance. |
| **genai** | 0.8.0-alpha.2 (2026-12-11; stable 0.7.x) | MIT OR Apache-2.0 | 822k | Multi-provider abstraction: native adapters for OpenAI, OpenAI Responses (`openai_resp`), DeepSeek, Together, Fireworks, OpenRouter, Ollama, custom `genai_{n}` endpoints | Opinionated multi-provider layer; 0.8 still alpha; brings many adapters Harutal does not need (and Anthropic support Harutal must exclude). |
| **openai_dive** | 1.5.1 (2026-11-18) | MIT | 149k | Async OpenAI client | Smaller community; not evaluated as primary. |
| **openai-rust2** | 2.0.0 (2026-11-02) | MIT | 9k | OpenAI-compatible endpoints, streaming chat, Responses, images | Tiny adoption. |
| **openai-protocol** | 4.0.0 (2026-12-17) | Apache-2.0 | 2.6M (transitive via smg) | OpenAI-compatible API protocol definitions and types | Types-only, from an inference gateway project; not a client. |
| **openai-types** | 0.2.1 (2026-08-22) | MIT | 29k | Typed OpenAI API models, serde-only | Types-only; low adoption. |

### async-openai specifics (from source)

- **Dependencies:** `reqwest` 0.13 (json, stream, multipart, query), `eventsource-stream` 0.2, `tokio`, `futures`, `tower` (optional middleware), `secrecy`, `derive_builder`; default feature is `rustls` (aws-lc-rs); optional `native-tls`; WASM target supported ([Cargo.toml](https://github.com/64bit/async-openai/blob/main/async-openai/Cargo.toml), [README](https://github.com/64bit/async-openai)).
- **Responses client** exposes `create`, `create_stream`, `retrieve`, `retrieve_stream`, `delete`, `cancel`, `list_input_items`, `get_input_token_counts`, `compact`, plus Conversations ([responses_.rs](https://github.com/64bit/async-openai/blob/main/async-openai/src/responses/responses_.rs)). Types include `CompactionSummaryItemParam`, `CompactionTriggerItemParam`, `context_management`, `reasoning.mode`/`.context`, `previous_response_id`, `conversation`.
- **Streaming** deserializes each SSE `data` payload into the tagged `ResponseStreamEvent` enum; it stops on `[DONE]` and skips `event: keepalive`. Because the enum is strictly typed and has no catch-all variant, **an unknown event type or an unexpected field shape from a compatible provider produces a deserialization error** (the crate's `_byot` methods are the escape hatch and return raw `serde_json::Value`) ([stream.rs](https://github.com/64bit/async-openai/blob/main/async-openai/src/types/responses/stream.rs), [client.rs](https://github.com/64bit/async-openai/blob/main/async-openai/src/client.rs)).
- **Chat types** have no `reasoning_content` field on `ChatCompletionStreamResponseDelta` (only `content`, `function_call`, `tool_calls`, `role`, `refusal`, `audio`, plus chunk-level `obfuscation`). Serde silently drops unknown fields, so **DeepSeek/Together `reasoning_content` would be lost** unless using `byot` or custom types ([chat_.rs](https://github.com/64bit/async-openai/blob/main/async-openai/src/types/chat/chat_.rs)).
- **Customization:** `Config` for base URL/headers/query, per-request path/header/query overrides, `byot` for arbitrary request/response types, dynamic dispatch via `Box<dyn Config>`.

### Recommendation: hand-roll the wire layer inside `harutal-llm` (updated 2026-12-23)

**Decision:** [ADR 0019](../adr/0019-own-openai-wire-crate.md) adopts Harutal's own API-only wire crate (`reqwest` + `serde_json` + a small SSE parser) behind Harutal's canonical types. Third-party provider frameworks and typed client crates are not runtime dependencies. `async-openai` is a schema/fixture reference only, and `genai` is avoided (provider sprawl and Anthropic support). Reasons:

1. **Lossless session log.** Harutal's session log is append-only and must preserve provider items (opaque `encrypted_content`, compaction items, `phase`, `reasoning_content`, unknown fields) for exact replay. Typed crates that drop unknown fields or fail on unknown event variants work against that invariant. Preserve raw JSON alongside canonical projections.
2. **Provider variance is the norm, not the exception.** DeepSeek returns `reasoning_content` and silently ignores unsupported Responses fields; Together varies field names and usage shape; OpenRouter reduces error codes; Fireworks truncates `max_tokens`. A strict OpenAI-typed client fights all of this.
3. **Dependency surface.** The project rule is to keep dependencies small and justify them. A thin client over `reqwest` + `serde_json` (with `eventsource-stream` optional) is smaller than async-openai's full feature tree, and avoids pulling Admin/Realtime/Webhook/etc. types. If a type crate is wanted, async-openai's `response-types` / `chat-completion-types` can be studied (or `openai-types` considered) but the wire layer should own its canonical model.
4. **Capability negotiation and error mapping** are Harutal-specific (see §13) and need custom logic anyway.

Use `async-openai` only as a **reference implementation and schema cross-check** (e.g., dev-dependency tests comparing serialized fixtures), not as the runtime dependency. Own the Chat/Responses wire code in `harutal-llm`, keep raw JSON capture and canonical types in Harutal, and reject typed clients that silently drop unknown fields or fail on unknown event variants. `genai` remains avoided (provider sprawl, Anthropic adapters).

---

## 13. Recommended provider abstraction for Harutal

This aligns with [architecture.md](../architecture.md) ("both APIs are driven statelessly; Harutal owns conversation state") and the capability model in [model-discovery-capabilities-settings.md](model-discovery-capabilities-settings.md).

### 13.1 Layering

```
harutal-core        canonical Message/ContentBlock/ToolSpec/Usage, ModelCapabilities, WireCompat
harutal-llm
  ├─ canonical request/response/stream-event types (lossless: keep raw provider JSON alongside)
  ├─ ProviderClient trait  (send(request) -> stream of canonical events)
  ├─ ChatCompletionsAdapter  (own wire; messages[], tools[].function, data: [DONE])
  ├─ ResponsesAdapter        (own wire; input items, tools[], typed SSE events)
  ├─ capability resolver     (preset < /models discovery < user override; provenance)
  ├─ error normalizer        (status + body -> typed ProviderError)
  └─ model discovery         (GET /models; provider-specific enrichment)
```

The two adapters are implemented by Harutal's own wire crate `harutal-llm` (ADR 0019); `harutal-llm` owns the canonical types, recording transport, error mapping, and capability resolver.

- One **canonical request** (model, system/developer instructions, item history, tool specs, structured-output schema, reasoning policy, output cap, modalities, stream flag).
- Two **wire adapters** implement it. The route has an explicit `ApiProtocol` (`responses` default | `chat_completions`): no `auto` selector and no automatic fallback. The user switches protocol per provider in Settings when the chosen protocol is unsupported; the error names the unsupported protocol/parameter.
- A **canonical event stream** (`TextDelta`, `ReasoningDelta`, `ToolCallDelta`, `ToolCallDone`, `ItemDone`, `Usage`, `Completed`, `Incomplete`, `Failed`, `Raw`) normalized from both APIs, with the raw JSON payload retained for the session log.
- **Protocol fallback** is superseded in v1: there is no automatic switch. A 400 for an unsupported field could be a provider bug or schema error, so the request fails with a typed, actionable error that tells the user to switch `api` in Settings; never silently rewrite config or retry on the other protocol.

### 13.2 Capability record fields needed for the wire layer

Extending the capability record already proposed in the model-discovery note:

- `api: ApiProtocol` and per-model override; `wire_compat` switches:
  - `developer_role` vs map to `system` (DeepSeek treats `developer` as `system` on flash, `user` on v4-pro; older Ollama/local templates may not accept `developer`).
  - `max_tokens_field` (`max_completion_tokens` vs `max_tokens`; vLLM/Ollama accept both; Fireworks truncates).
  - `stream_usage` (`include_usage` vs usage in final chunk by default vs none).
  - `stateful_responses` (`store`, `previous_response_id`, `conversation`); per-provider `response_state` is explicit `stateless` (default) or `stateful` Responses (ADR 0026), never auto-detected; Conversations is not used in v1.
  - `server_compaction` (`context_management`/`compaction_trigger`/`/responses/compact`).
  - `reasoning`: `levels`, `default`, `always_on`, `wire` mapping (e.g., Harutal `off` -> DeepSeek `none`, `minimal` -> `low`, `xhigh` -> `high`, `max` -> `max`), `stream_field` (`reasoning_content` for DeepSeek/Together, `reasoning_text` events for Responses), `interleaved` (must replay prior reasoning — DeepSeek with tools), `context` (`all_turns` support), `summary` support, `encrypted_items`.
  - `tools`: `tool_calling`, `parallel_tool_calls`, `tool_choice` modes, `strict_tool_schemas`, `tool_strict_default` (Chat non-strict vs Responses attempt-strict), `tool_result_content_parts` (image/file results in `function_call_output`), `custom_tools`, `tool_search`.
  - `structured_output`: `json_object`, `json_schema`, `strict`, `chat_response_format` vs `responses_text_format` (some providers support one and not the other — DeepSeek docs show `text.format` on Responses but only `json_object` on Chat).
  - `vision`: `url`, `base64`, `file_id`, `detail_levels`, `chat_part` (`image_url`) vs `responses_part` (`input_image`); Ollama rejects URLs, so Harutal should inline images as data URLs when `url` is false.
  - `audio`: input (Chat `input_audio`; Responses `input_audio` with data URL/file_id), output (Chat `modalities` + `audio`), limits.
  - `video`: tool-based only (`video_read`); not a content part; defer per open-questions #11.
  - `error_shape`: OpenAI standard vs OpenRouter `error_type` vs provider-specific; `silent_ignore_unsupported` (DeepSeek, Together for some fields) — capability checks must be proactive, never inferred from "no error".
  - `model_list_metadata`: whether `GET /models` enriches (DeepSeek, OpenRouter) or is bare (OpenAI, Ollama, vLLM, LM Studio).
  - `prefix_stability`: whether editing history invalidates reasoning items (OpenAI GPT-6.2+ `prefix_mismatch`; other providers unknown).

- **Precedence** (from the capability note): built-in preset < provider `/models` discovery < user override, with provenance stored. Discovery fills defaults only; the GUI shows and overrides every value.
- **Active probing** (opt-in, explicit user action): `GET /models` plus optionally a tiny non-streaming request with a feature (e.g., `json_schema`), recorded as evidence with route fingerprint and timestamp. Never probe automatically on every request.
- **Evidence-driven mismatch handling:** on a typed 400 for an unsupported parameter, surface an actionable error naming the parameter and route, offer a "disable this capability for this model" action, and record the evidence. Do not silently retry without telling the user, except for the narrow documented fallback above.

### 13.3 State, replay, and compaction strategy

- **Harutal owns conversation state.** Keep `store: false` on Responses requests by default, do not use `previous_response_id` or Conversations, and always send the projected history from the append-only session log. This matches [architecture.md](../architecture.md), maximizes provider portability, and avoids provider-side retention of prompts (30-day default) and ZDR issues.
- **Opaque item passthrough.** When a provider returns opaque items (Responses reasoning items with `encrypted_content`, compaction items, assistant `phase`, DeepSeek `reasoning_content`), store them in the session log as opaque, provider+model-tagged records and replay them verbatim in the original order when the same provider/model/prefix is used. On model-family switch or history edit (compaction, pruning, instruction change), drop provider reasoning items (or mark them invalid) because OpenAI and likely others remove them anyway; never mutate historical events — emit a new event that shadows the old one.
- **Reasoning replay rule for Chat providers:** if a provider requires prior `reasoning_content` back when tools are present (DeepSeek, Together), the canonical assistant message must carry an opaque `provider_reasoning` block, and the Chat adapter must serialize it as the provider's field name from capability metadata. If it is missing, surface a clear error rather than letting the provider 400.
- **Compaction is Harutal's job first.** Harutal already does agent-driven context compaction (ADR 0007). Provider-side compaction is an optional capability:
  - If enabled and the provider supports `context_management`, treat the returned `compaction` item as opaque and replay it; restate `configuration_update` settings after compaction; do not prune manually when using provider state.
  - If using `/responses/compact`, pass the returned window as-is (do not prune), strip `configuration_update` items first, and restate settings after.
  - Never depend on provider compaction for correctness; if the capability is absent or the provider drops the field (OpenRouter translated providers), fall back to Harutal's local compaction.
- **Do not rely on `previous_response_id` billing assumptions:** OpenAI still bills all prior input tokens in the chain, so provider-side chaining saves bandwidth/state management, not tokens.

### 13.4 Streaming implementation rules

- Support both SSE dialects in one parser: accumulate `event:` (optional) and `data:` lines; ignore comments/keepalive; dispatch by JSON `type` (Responses) or chunk `object` (Chat); handle `[DONE]` (Chat) and terminal events (Responses).
- Preserve the raw JSON of each event in the session log; project to canonical events. Unknown event types should be logged and skipped (or exposed as `Raw`), not treated as fatal — this is where typed crates fail on provider variance.
- Handle Responses `response.completed` / `response.incomplete` / `response.failed` / `error`; Chat `finish_reason` and `[DONE]`; treat partial text as provisional until the terminal event; detect a stream that ends without a terminal event and report an interrupted response.
- Handle tool-call argument deltas keyed by item/index; assemble only at `response.function_call_arguments.done` / `response.output_item.done` or Chat `finish_reason: "tool_calls"`.
- Request usage in streaming: Chat `stream_options: {include_usage: true}` (and tolerate providers that send usage in the final chunk anyway, e.g., Fireworks); Responses `response.completed` carries `usage`.
- Cancellation-safe: cancel the HTTP request/stream on user abort or timeout; bound per-request timeouts; no background task leaks. `background: true` is a separate feature and can be deferred (it also requires `store` handling and a polling/resume path).
- Respect `obfuscation` fields (Chat `stream_options.include_obfuscation`, Responses `stream_options.include_obfuscation`) — ignore them in canonical output; consider disabling to reduce bytes.

### 13.5 Tool-calling canonical mapping

- Advertise only function tools in v1 (Harutal's `run_code` is the only model-facing tool per architecture; MCP and host tools are reached through generated code, so hosted OpenAI tools would bypass the host policy layer and should be disabled/unsupported).
- Canonical `ToolSpec` → Responses `{type: "function", name, description, parameters, strict?}`; → Chat `{type: "function", function: {name, description, parameters, strict?}}`.
- Send `strict: true` only when `strict_tool_schemas` is true; normalize the schema (all properties required, `additionalProperties: false`, optional as nullable) before sending; if the provider has no strict support, send non-strict and validate arguments host-side.
- Map tool results: Responses `{type: "function_call_output", call_id, output}`; Chat `{role: "tool", tool_call_id, content}`. Preserve multiple parallel calls and their ordering. For reasoning providers in Responses, include preceding reasoning items in the same input batch.
- Cap parallel tool calls if configured; surface `tool_choice` support per capability (Ollama lacks it; DeepSeek vLLM/Together have quirks).
- Model-authored tool arguments are untrusted JSON: parse/validate before executing, enforce the task deadline and max-call budget (the function-calling guide recommends a deadline and max call count; `max_tool_calls` only limits built-in tools).

### 13.6 Error normalization and retries

- Parse OpenAI error body `{error: {message, type, param, code}}`; Responses may also return a 200 with `status: "failed"` and `error` in the body (background/failed responses), and streaming emits `error` events.
- OpenRouter adds canonical `error_type`; prefer it for classification when present.
- DeepSeek/Together/others silently ignore unsupported params — do not use errors as capability detection.
- Classify: auth (401/403), not found (404, including model-not-found), invalid request (400/422), rate limit (429, honor `Retry-After`), server/overload (5xx), context overflow (provider-specific code/message), content policy/refusal, stream interruption, deserialization mismatch. Retry only idempotent-ish transient failures (429/5xx/network before response) with bounded exponential backoff + jitter; never auto-retry a request that may have already been billed/generated unless the user's policy allows it. Surface typed, actionable errors with the provider/model/parameter.
- Redact secrets and signed URLs from logs; never persist API keys (credential store / env reference only).

### 13.7 Model discovery

- `GET {base}/models` with Bearer auth; tolerate missing/extra fields; parse the standard `{object:"list", data:[{id, object, created, owned_by}]}` first.
- Enrichment when present: DeepSeek (`name`, `context_window`, `max_output_tokens`, `input_modalities`, `output_modalities`, `effort.supported_levels/default_level`, `api_capabilities`); OpenRouter (`architecture.input_modalities/output_modalities`, `context_length`, `supported_parameters`, `pricing`, `top_provider.max_completion_tokens`). OpenAI/Ollama/vLLM/LM Studio return bare IDs — rely on presets + user overrides.
- Discovery is explicit and cacheable; fall back to manual model entry when `/models` is unavailable or unhelpful. Every discovered value is a default with provenance, never a lock-in.

---

## 14. Concrete recommendations for ADR 0004

1. **Two wire adapters, one canonical model.** Implement `ChatCompletionsAdapter` and `ResponsesAdapter` behind a single provider trait in `harutal-llm`. Canonical request/response/stream types live in `harutal-core`; adapters are the only code that knows wire field names.
2. **Implement the wire layer in Harutal's own `harutal-llm` crate (ADR 0019).** Use `reqwest` + `serde_json` + a small SSE parser; keep canonical types and raw JSON capture in Harutal; no third-party provider framework. `async-openai` remains a schema/fixture reference; `genai` is avoided.
3. **Stateless by default; stateful Responses explicit opt-in.** (Superseded 2026-12-27 by ADR 0031/0037/0038: default is `autodetect`, which starts stateful with a preflight probe and falls back to stateless.) Per provider `response_state`: `stateless` sends the projected history with `store: false`; `stateful` (Responses only, ADR 0026) sends `store: true` + `previous_response_id` and only new input items, resets the chain on history/config changes, and does one logged full-history expiry recovery; Chat Completions is always stateless. No Conversations or background mode in v1.
4. **Protocol selection.** Explicit per provider: `responses` (default) or `chat_completions`; no `auto` selector and no automatic fallback. On an unsupported-protocol error, tell the user to switch in Settings. Keep the in-flight request's snapshot.
5. **Capability negotiation is a first-class record** (fallback < `/models` discovery < user override, with provenance; no bundled presets) and must cover at least: protocol, statefulness, compaction, reasoning levels/wire mapping/replay requirements, tools (`tool_choice`, parallel, strict), structured outputs (json_object/json_schema per protocol), modalities (url/base64/file_id, audio in/out, video defer), streaming usage, developer-role handling, and error shape.
6. **Never infer capabilities from silent acceptance.** Several providers ignore unsupported fields; validate before sending and record observed evidence on failures.
7. **Lossless replay of opaque provider items.** Store reasoning/encrypted/compaction/phase/reasoning_content blobs as opaque records tagged with `{provider, base_url, model, api, prompt_sha256, sdk_sha256}` and block anchor; replay in order when origin/config matches and the containing block is untouched. Compacting earlier blocks, pruning earlier tool results, or dropping images keeps untouched later/active-turn items; drop items for altered/removed blocks or on origin/config changes (ADR 0025). Represent invalidation as new session events shadowing old ones.
8. **Compaction stays Harutal-owned**; provider compaction is an optional capability with strict replay rules (don't prune standalone compact output; restate `configuration_update` after compaction; fall back when dropped by a gateway).
9. **Function tools only in v1.** Reject/ignore hosted tools; keep the host policy pipeline authoritative. Normalize strict schemas and validate arguments.
10. **Robust SSE handling:** both dialects, unknown events skipped/logged, terminal-state detection, partial-output marking, usage collection, cancellation and bounded timeouts, raw event capture.
11. **Unified error taxonomy** with provider-specific mapping; bounded retries for transient failures only; redact secrets and signed URLs.
12. **Model discovery via `GET /models`** with best-effort enrichment and manual fallback; every value overridable in the GUI.
13. **Tests:** recorded fixture tests for both SSE dialects and provider quirks (DeepSeek `reasoning_content` replay with tools, OpenRouter stateless 400, Fireworks usage-in-final-chunk, Ollama base64-only images, vLLM `previous_response_id`, Responses compaction item replay, unknown-event tolerance).

---

## 15. Open questions

1. **Default protocol for OpenAI and Responses-capable providers:** resolved in ADR 0004: explicit per-provider `responses` (default) or `chat_completions`, no `auto` selector, and no automatic fallback; the user switches on an unsupported-protocol error.
2. **Provider-side state policy:** resolved in ADR 0026 and amended by ADR 0031/0037/0038: per-provider `response_state` is `autodetect` (default; starts stateful with a preflight probe and falls back to stateless), explicit `stateless`, or explicit `stateful` Responses (`store: true` + `previous_response_id`; no Conversations/provider compaction), with a retention/privacy caveat and persistent GUI indicator; stateless stays available for privacy/ZDR and media-heavy sessions are encouraged to opt in for payload/latency savings.
3. **Hosted tools scope:** confirm function tools only in v1; hosted web search/code interpreter/MCP would bypass the host policy layer and conflict with code mode.
4. **Opaque reasoning/compaction item retention:** store `encrypted_content` and compaction items in the session log? They are opaque but provider-encrypted user-derived data; retention/export/redaction rules need a decision. Also, how long to keep items after a model-family switch invalidates them?
5. **Capability trust policy:** how much to trust provider `/models` metadata (DeepSeek/OpenRouter) vs bundled presets vs user overrides, and whether to expose opt-in active probing as a GUI action (the capability note recommends opt-in).
6. **Do we implement `/responses/compact` / `context_management` at all** if Harutal already has agent-driven compaction? (Suggested: capability-gated optional enhancement, not required.)
7. **SSE parser dependency:** `eventsource-stream` 0.2 (what async-openai uses) vs a small in-house parser for exact control over `event:`/`data:`/`id:` fields and unknown events. Either is defensible; the in-house parser is ~100 lines and avoids a dependency.
8. **HTTP client/TLS choice:** `reqwest` 0.13 with rustls (matching async-openai) vs the project's existing HTTP stack; must be justified under the dependency rule.
9. **Provider extension support:** do we expose DeepSeek `thinking`, `reasoning_content`, OpenRouter `error_type`, Ollama `think`, vLLM `include_reasoning` as first-class config, or only through capability wire-mapping? (Suggested: only via generic wire-mapping where possible; no provider-specific code paths beyond adapters.)
10. **Audio output:** is Chat Completions `modalities: ["audio"]` in scope for the desktop GUI (TTS), or deferred with video?
11. **Structured-output fallback:** when `json_schema` is unsupported, do we fall back to `json_object` + client validation/repair, or fail the request? (Suggested: validate + bounded repair, user-visible.)
12. **Mid-conversation `configuration_update`:** support it (GPT-6+ feature) or always resend request-level settings and accept reasoning-item loss on change? (Suggested: not in v1; treat settings changes as new prefix.)

---

## 16. Sources (all accessed 2026-12-21)

**OpenAI official**
- API reference: [Responses create](https://developers.openai.com/api/reference/resources/responses/methods/create), [Responses compact](https://developers.openai.com/api/reference/resources/responses/methods/compact), [Responses streaming events](https://developers.openai.com/api/reference/resources/responses/streaming-events), [Chat create](https://developers.openai.com/api/reference/resources/chat/subresources/completions/methods/create), [Chat streaming events](https://developers.openai.com/api/reference/resources/chat/subresources/completions/streaming-events), [Models list](https://developers.openai.com/api/reference/resources/models/methods/list), [Responses overview](https://developers.openai.com/api/reference/responses/overview), [Chat Completions overview](https://developers.openai.com/api/reference/chat-completions/overview).
- Guides: [Migrate to the Responses API](https://developers.openai.com/api/docs/guides/migrate-to-responses), [Function calling](https://developers.openai.com/api/docs/guides/function-calling), [Structured model outputs](https://developers.openai.com/api/docs/guides/structured-outputs), [Reasoning models](https://developers.openai.com/api/docs/guides/reasoning), [Streaming API responses](https://developers.openai.com/api/docs/guides/streaming-responses), [Conversation state](https://developers.openai.com/api/docs/guides/conversation-state), [Compaction](https://developers.openai.com/api/docs/guides/compaction), [Images and vision](https://developers.openai.com/api/docs/guides/images-vision), [Audio understanding](https://developers.openai.com/api/docs/guides/audio-understanding), [Audio in Chat Completions](https://developers.openai.com/api/docs/guides/audio-chat-completions), [Video understanding](https://developers.openai.com/api/docs/guides/tools-video-understanding), [Text generation](https://developers.openai.com/api/docs/guides/text).
- Spec: [openai/openai-openapi](https://github.com/openai/openai-openapi) (`openapi.yaml`, `info.version 2.3.0`).

**Providers**
- OpenRouter: [Responses API](https://openrouter.ai/docs/api_reference/responses/overview), [Basic usage](https://openrouter.ai/docs/api_reference/responses/basic-usage), [Reasoning](https://openrouter.ai/docs/api_reference/responses/reasoning), [Tool calling](https://openrouter.ai/docs/api_reference/responses/tool-calling), [Compaction](https://openrouter.ai/docs/api_reference/responses/compaction), [Error handling](https://openrouter.ai/docs/api_reference/responses/error-handling), [Models API](https://openrouter.ai/docs/api/api-reference/models/list-all-models-and-their-properties).
- Ollama: [OpenAI compatibility](https://docs.ollama.com/api/openai-compatibility).
- LM Studio: [OpenAI compatibility](https://lmstudio.ai/docs/developer/openai-compat), [Responses](https://lmstudio.ai/docs/developer/openai-compat/responses), [Chat Completions](https://lmstudio.ai/docs/developer/openai-compat/chat-completions).
- vLLM: [OpenAI-Compatible Server](https://docs.vllm.ai/en/latest/serving/online_serving/openai_compatible_server.html), [Responses protocol source](https://github.com/vllm-project/vllm/blob/main/vllm/entrypoints/openai/responses/protocol.py), [Tool calling](https://github.com/vllm-project/vllm/blob/main/docs/features/tool_calling.md), [Structured outputs](https://github.com/vllm-project/vllm/blob/main/docs/features/structured_outputs.md), [Reasoning outputs](https://github.com/vllm-project/vllm/blob/main/docs/features/reasoning_outputs.md).
- DeepSeek: [Using the Responses API](https://api-docs.deepseek.com/guides/responses_api), [Thinking mode](https://api-docs.deepseek.com/guides/thinking_mode), [Chat Completions API](https://api-docs.deepseek.com/api/create-chat-completion), [Responses API reference](https://api-docs.deepseek.com/api/create-response), [JSON output](https://api-docs.deepseek.com/guides/json_mode), [Lists Models](https://api-docs.deepseek.com/api/list-models), [V4.1-Flash-1214 release](https://api-docs.deepseek.com/news/news261214).
- Together: [OpenAI compatibility](https://docs.together.ai/docs/openai-api-compatibility), [Responses API](https://docs.together.ai/docs/inference/responses-api).
- Fireworks: [OpenAI compatibility](https://docs.fireworks.ai/tools-sdks/openai-compatibility), [Responses API](https://docs.fireworks.ai/guides/response-api), [Create Response](https://docs.fireworks.ai/api-reference/post-responses).

**Rust crates**
- crates.io metadata via `https://crates.io/api/v1/crates`: [async-openai](https://crates.io/crates/async-openai), [openai-api-rs](https://crates.io/crates/openai-api-rs), [genai](https://crates.io/crates/genai), [openai_dive](https://crates.io/crates/openai_dive), [openai-rust2](https://crates.io/crates/openai-rust2), [openai-protocol](https://crates.io/crates/openai-protocol), [openai-types](https://crates.io/crates/openai-types).
- async-openai source: [README](https://github.com/64bit/async-openai), [Cargo.toml](https://github.com/64bit/async-openai/blob/main/async-openai/Cargo.toml), [responses_.rs](https://github.com/64bit/async-openai/blob/main/async-openai/src/responses/responses_.rs), [types/responses/stream.rs](https://github.com/64bit/async-openai/blob/main/async-openai/src/types/responses/stream.rs), [types/responses/response.rs](https://github.com/64bit/async-openai/blob/main/async-openai/src/types/responses/response.rs), [client.rs](https://github.com/64bit/async-openai/blob/main/async-openai/src/client.rs), [types/chat/chat_.rs](https://github.com/64bit/async-openai/blob/main/async-openai/src/types/chat/chat_.rs).
- openai-api-rs source: [README](https://github.com/dongri/openai-api-rs), [Cargo.toml](https://github.com/dongri/openai-api-rs/blob/main/Cargo.toml); genai: [README](https://github.com/jeremychone/rust-genai).
