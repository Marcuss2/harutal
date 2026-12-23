# Model discovery, capability metadata, and fully user-overridable settings

Research for the Harutal model-capability, discovery, and provider-settings design.

> **Decision update (2026-12-22):** [ADR 0004](../adr/0004-openai-wire-protocol.md) is accepted. The protocol selector is explicit (`responses` default or `chat_completions`, no `auto`), retries default to 10, and fetched metadata (explicit adapters such as llama.cpp, LiteLLM, LM Studio, Ollama, OpenRouter, DeepSeek) is only a default with provenance: every capability is user-overridable and user overrides are never overwritten. Local model aliases are supported for long names. The older example values `api = "auto"` and `max_retries = 5` below are historical. **Further updates (2026-12-22):** [ADR 0005](../adr/0005-config-and-home-layout.md) places files under XDG Config/Data/State/Cache with no project config layer and makes an unavailable OS keychain an error (no plaintext `secrets/` fallback; explicit `env:` refs only). [ADR 0015](../adr/0015-audio-video-support.md) puts audio and video in scope with model capability fields default off until user-enabled. **Model-catalog update (2026-12-22):** the model catalog is **live discovery only**—no bundled model presets or catalog. Provider-reported metadata prefills fields; the user fills missing details such as reasoning levels, context window, and maximum output tokens. **Compaction/context update (2026-12-23):** [ADR 0024](../adr/0024-block-aware-selfcompact.md) sets the unknown-model context window baseline/fallback to 1,000,000 tokens; configured or discovered windows below 1M warn and recompute thresholds. Paths like `~/.harutal/cache/models.json` and fallback-store sections below are historical; current paths are in [design/skills-and-config.md](../design/skills-and-config.md).

- **Researched:** 2026-12-21.
- **Primary web sources (all accessed 2026-12-21):** [OpenAI OpenAPI specification](https://github.com/openai/openai-openapi/blob/master/openapi.yaml), [OpenRouter Models API reference](https://openrouter.ai/docs/api-reference/list-available-models) and live [`/api/v1/models`](https://openrouter.ai/api/v1/models), [models.dev API](https://models.dev/api.json) and [models.dev README](https://github.com/sst/models.dev/blob/dev/README.md), [LiteLLM model price/context catalog](https://github.com/BerriAI/litellm/blob/main/model_prices_and_context_window.json), [Ollama API docs](https://github.com/ollama/ollama/blob/main/docs/api.md) and [`capability.go`](https://github.com/ollama/ollama/blob/main/types/model/capability.go), [llama.cpp server README](https://github.com/ggml-org/llama.cpp/blob/master/tools/server/README.md), [vLLM `ModelCard`](https://github.com/vllm-project/vllm/blob/main/vllm/entrypoints/serve/engine/protocol.py), [LM Studio issue #2139](https://github.com/lmstudio-ai/lmstudio-bug-tracker/issues/2139), [OpenCode models](https://opencode.ai/docs/models/), [OpenCode providers](https://opencode.ai/docs/providers/), [Zed LLM providers](https://zed.dev/docs/ai/llm-providers) and [Zed API access](https://zed.dev/docs/ai/use-api-access), [Continue model capabilities](https://docs.continue.dev/customize/deep-dives/model-capabilities) and [Continue YAML reference](https://docs.continue.dev/reference), [Electron `safeStorage`](https://www.electronjs.org/docs/latest/api/safe-storage), [Rust `keyring` crate](https://docs.rs/keyring/latest/keyring/) and [keyring-rs README](https://github.com/open-source-cooperative/keyring-rs/blob/main/README.md), [freedesktop Secret Service API](https://specifications.freedesktop.org/secret-service-spec/latest/), [OWASP Secrets Management Cheat Sheet](https://cheatsheetseries.owasp.org/cheatsheets/Secrets_Management_Cheat_Sheet.html).
- **Local reference implementation:** DeepSeek Harness (DSH) packages `@deepseek-ai/dsh-client-ui-settings-models`, `dsh-llm`, `dsh-llm-pi-ai`, `dsh-credentials`, `@earendil-works/pi-ai` 1.6.0, version `0.2.2-rc.5`, under `/usr/lib/node_modules/@deepseek-ai/dsh/node_modules/@deepseek-ai/`, inspected 2026-12-21. DSH is a useful design-verification twin, not a source of requirements.
- **Project constraints taken as given:** native Rust desktop GUI; OpenAI-compatible Chat Completions and Responses only; TOML config at `~/.harutal/config.toml` with mandatory `version` and lossless migrations; no hidden settings; every user-visible value is schema-described, GUI-editable, and provenance-labelled; secrets are credential references, never config values; GUI writes preserve comments via `toml_edit` ([docs/agent-handbook.md](../agent-handbook.md), [docs/design/skills-and-config.md](../design/skills-and-config.md), [docs/design/gui.md](../design/gui.md)). This note fills in the unresolved model-discovery and capability details.

## 1. What OpenAI-compatible providers actually return

### 1.1 The baseline `GET /v1/models` carries almost no capability data

The official OpenAI model object has four required fields — `id`, `object`, `created`, `owned_by` — and one optional `shutdown_date` ([OpenAI OpenAPI `Model` schema](https://github.com/openai/openai-openapi/blob/master/openapi.yaml)). It does **not** advertise context window, output cap, modalities, reasoning levels, tool calling, structured output, or pricing. Every one of those must come from a catalog, a provider-specific extension, user configuration, or probing.

That baseline is also what a generic OpenAI-compatible server is most likely to implement. Extra fields are not forbidden, but they are not portable:

| Server | Listing endpoint | Capability-ish fields it adds | What it still does not say |
|---|---|---|---|
| OpenAI | `GET /v1/models` | `shutdown_date` only | everything else |
| OpenRouter | `GET /api/v1/models` | `context_length`, `architecture.input_modalities`/`output_modalities`, `pricing` (with tier overrides), `top_provider.context_length`, `top_provider.max_completion_tokens`, `supported_parameters`, `reasoning.mandatory`, `endpoints`, `canonical_slug` | per-endpoint differences, reliability of each listed parameter on this key/account |
| Ollama | `GET /api/tags`, then `POST /api/show` | `details` (family, parameter size, quantization), `model_info.<arch>.context_length`, `capabilities` | max output cap; structured-output guarantee; reasoning levels |
| llama.cpp | `GET /v1/models`, `GET /props` | `architecture.input_modalities`/`output_modalities`, `meta.n_ctx_train`, `meta.n_params`, `modalities.vision`, `chat_template_caps.reasoning_effort_levels`, `chat_template_caps.reasoning_effort_rejected` | output cap; tool support (template-dependent) |
| LM Studio | native `GET /api/v1/models`; OpenAI `GET /v1/models` | native endpoint: `max_context_length`, `loaded_instances[].config.context_length`; OpenAI endpoint: no context field | tools, vision, reasoning levels, output cap |
| vLLM | `GET /v1/models` | `max_model_len`, `root`, `parent`, `permission` | vision, tool calling, structured output; those depend on model and server flags |

Evidence for the table:

- OpenRouter's live catalog returned 488 models on 2026-12-21. Field frequencies: `context_length` 488, `architecture` 488, `pricing` 488, `supported_parameters` 488, `reasoning` 382, `alias_target` 30. Within `supported_parameters`: `tools` 430, `structured_outputs` 428, `reasoning` 387, `reasoning_effort` 280, `response_format` 437, `tool_choice` 423, `parallel_tool_calls` 42, `strict_tool_schemas` 19. The API also exposes per-provider endpoint records at `/api/v1/models/{author}/{slug}/endpoints` ([OpenRouter Models API](https://openrouter.ai/docs/api-reference/list-available-models)).
- Ollama `/api/show` returns `model_info` including `llama.context_length` and a `capabilities` array, for example `["completion", "vision"]` ([Ollama API docs](https://github.com/ollama/ollama/blob/main/docs/api.md)). The capability vocabulary in current source is `completion`, `tools`, `insert`, `vision`, `embedding`, `thinking`, `image`, `audio`, `decision`, `speech` ([capability.go](https://github.com/ollama/ollama/blob/main/types/model/capability.go)). Ollama does not report a separate max-output cap in that response.
- llama.cpp's `/v1/models` returns `architecture.input_modalities`/`output_modalities` and `meta.n_ctx_train`; `/props` returns `modalities` and `chat_template_caps`, where `reasoning_effort_levels` lists values the template renders distinctly and `reasoning_effort_rejected` lists values it rejects with HTTP 400 ([llama.cpp server README](https://github.com/ggml-org/llama.cpp/blob/master/tools/server/README.md)). The README explicitly warns that clients must check `/models` or `/v1/models` for the `multimodal` capability before sending multimodal requests.
- LM Studio's OpenAI-compatible `/v1/models` returned only `id`, `object`, `owned_by` in the reported reproduction, while the native `/api/v1/models` endpoint returns `max_context_length` and `loaded_instances[].config.context_length` ([LM Studio issue #2139](https://github.com/lmstudio-ai/lmstudio-bug-tracker/issues/2139), opened 2026-07-04, still open on 2026-12-21).
- vLLM's `ModelCard` has `id`, `object`, `created`, `owned_by`, `root`, `parent`, `max_model_len`, `permission` ([vLLM protocol.py](https://github.com/vllm-project/vllm/blob/main/vllm/entrypoints/serve/engine/protocol.py)). OpenCode documents that vLLM discovery uses `max_model_len` and includes only models owned by `vllm`, that discovered models advertise text input/output but not vision or tools, and that tool calling requires server flags such as `--enable-auto-tool-choice` and `--tool-call-parser` ([OpenCode vLLM discovery](https://opencode.ai/docs/models/#vllm)).
- OpenRouter's docs also warn about sentinel prices: dynamic router models set `pricing.prompt` and `pricing.completion` to `"-1"`, and `:free` models set them to `"0"`; naive numeric sorting puts routers first ([OpenRouter pricing notes](https://openrouter.ai/docs/api-reference/list-available-models)).

### 1.2 Third-party catalogs are useful but not authority

Two large open catalogs are widely used as defaults:

- **models.dev** is an open-source model database consumed by OpenCode. Its live `api.json` on 2026-12-21 contained 330 providers and 10,700 model entries. Fields include `attachment`, `reasoning`, `reasoning_options` (for example `[{ type = "toggle" }, { type = "effort", values = ["low", "high", "max"] }]`), `tool_call`, `interleaved.field`, `structured_output`, `temperature`, `knowledge`, `release_date`, `last_updated`, `modalities.input`/`output`, `limit.context`/`input`/`output`, `cost.input`/`output`/`cache_read`/`cache_write`, `canonical_model_id`, and `status` ([models.dev README](https://github.com/sst/models.dev/blob/dev/README.md), [api.json](https://models.dev/api.json)). It is community-contributed and provider-hosted, so it can lag a release or describe a first-party host differently from a relay.
- **LiteLLM's price/context catalog** had 7,660 entries on 2026-12-21. Its field vocabulary is broader than any single provider's: `max_input_tokens`, `max_output_tokens`, `input_cost_per_token`, `output_cost_per_token`, `supports_function_calling`, `supports_parallel_function_calling`, `supports_vision`, `supports_reasoning`, `reasoning_effort_levels`, `supports_response_schema`, `supports_native_structured_output`, `supports_prompt_caching`, `supported_modalities`, `supported_endpoints`, `deprecation_date`, `successor_model`, and per-tier prices ([LiteLLM JSON](https://github.com/BerriAI/litellm/blob/main/model_prices_and_context_window.json)). It is a library-maintained catalog keyed by LiteLLM model strings, not a live endpoint probe.

**Design consequence:** treat any catalog as a *source of candidate defaults*, never as a fact about the user's actual endpoint. A relay or self-hosted server can serve the same model id with different limits, modalities, pricing, or parameter support. This is also why OpenCode's fallback assumptions for a model not in its catalog are explicitly labelled "fallback assumptions, not detected capabilities" ([OpenCode models](https://opencode.ai/docs/models/)).

### 1.3 Capability-by-capability reliability

| Capability | What is usually available | Where it is missing or misleading | Harutal implication |
|---|---|---|---|
| **Context window** | OpenRouter `context_length`; Ollama `model_info.<arch>.context_length`; llama.cpp `meta.n_ctx_train`; vLLM `max_model_len`; LM Studio native `max_context_length` | OpenAI `/v1/models` has none; LM Studio's OpenAI endpoint omits it (issue #2139); vLLM `max_model_len` is a *server launch setting* and can be lower than the model's trained window; llama.cpp `n_ctx` is the loaded server context; gateway `context_length` may describe one upstream endpoint, not all | Treat as per-route/per-server, not per-model-name. Always show the source and timestamp. Allow override; recompute compaction from the effective value. |
| **Max output tokens** | OpenRouter `top_provider.max_completion_tokens`; models.dev `limit.output`; LiteLLM `max_output_tokens` | Absent from OpenAI `/v1/models`, Ollama `/api/show`, llama.cpp `/v1/models`, vLLM `ModelCard`; some catalogs report the model's trained cap while the API enforces a smaller per-request cap; some report the full context as output | Keep separate concepts: capability `max_output_tokens` and per-request policy `output_limit`. Never infer output cap from context window. |
| **Reasoning / thinking** | OpenRouter `supported_parameters` (`reasoning`, `reasoning_effort`, `include_reasoning`) and `reasoning.mandatory`; models.dev `reasoning_options` (`toggle`, `effort`, `budget`); llama.cpp `chat_template_caps.reasoning_effort_levels`; Ollama `thinking` capability; LiteLLM `supports_reasoning`, `reasoning_effort_levels` | OpenAI `/v1/models` says nothing; reasoning models may be always-on, may reject `reasoning_effort`, may expect `thinking: { type }`, `enable_thinking`, `chat_template_kwargs`, or `reasoning: { effort }`; streamed reasoning field varies (`reasoning_content`, `reasoning_details`, `reasoning_text`); effort values differ per model and API | Model reasoning as a structured capability (kind, levels, wire mapping, default, always-on, reasoning field), not a boolean. Default to unsupported until declared or probed. |
| **Vision / audio / video / file input** | OpenRouter `architecture.input_modalities` (values observed include `text`, `image`, `file`, `video`); models.dev `modalities.input`; llama.cpp `architecture.input_modalities` and `modalities`; Ollama `vision`, `audio`, `image`, `speech` capabilities; LiteLLM `supports_vision`, `supports_audio_input`, `supports_video_input`, `supports_pdf_input` | OpenAI `/v1/models` says nothing; many gateways omit or over-report; a model may accept images in chat but not in a particular request shape; Harutal's current design/DSH/pi-ai model only `text` and `image` | Use a typed modality set, but mark harness support separately. Over-claiming admits an attachment the provider rejects mid-turn; under-claiming refuses early with a clear message. Default text-only. |
| **Tool calling** | OpenRouter `supported_parameters` includes `tools`, `tool_choice`, `parallel_tool_calls`, `strict_tool_schemas`; Ollama `tools` capability; models.dev `tool_call`; LiteLLM `supports_function_calling`, `supports_parallel_function_calling`, `supports_tool_choice` | OpenAI `/v1/models` says nothing; vLLM needs server flags; llama.cpp depends on chat template; a model can list tools but fail with Harutal's `run_code` schema or streaming tool-call deltas | Code mode depends on tool calling. Store granular flags (`tool_calling`, `parallel_tool_calls`, `tool_choice`, `strict_tool_schemas`) and probe/verify. |
| **Structured output** | OpenRouter `structured_outputs`, `response_format`, `strict_tool_schemas`; models.dev `structured_output`; LiteLLM `supports_response_schema`, `supports_native_structured_output` | OpenAI `/v1/models` says nothing; `json_object` vs `json_schema` vs strict mode are distinct; some endpoints accept the field and ignore it | Model separately: `json_object`, `json_schema`, `strict`; never assume because tool calling works. |
| **Pricing** | OpenRouter `pricing` per token plus tier overrides; models.dev `cost` per million tokens; LiteLLM per-token prices with batch/priority variants | Not in any `/v1/models` baseline; OpenRouter sentinel `-1`/0; per-endpoint prices differ; prices change; gateway can mark up | Pricing is display/estimation metadata only. Store with currency, unit, source, timestamp; allow user override; never block requests on missing pricing. |
| **Protocol quirks** | Catalog compatibility tables (DSH `compat`, OpenCode `compatibility`, Zed `capabilities`) | Almost never advertised by the endpoint; discovered empirically or from docs | Model explicit wire-compatibility switches separately from capability flags; validate only switches relevant to the chosen protocol. |

## 2. How existing harnesses handle manual overrides

| Harness | Source of model facts | Manual override model | Can an override *disable* a detected capability? | Credentials / precedence | Notable takeaway |
|---|---|---|---|---|---|
| **DeepSeek Harness (DSH)** | Installed pi-ai catalog (no network for catalog routes) or bounded live interrogation of a custom route; discovery replies are candidate metadata only and are never stored as authority ([discovery.ts](file:///usr/lib/node_modules/@deepseek-ai/dsh/node_modules/@deepseek-ai/dsh-llm-pi-ai/src/discovery.ts)) | Per-route `models` list or `modelOverrides` keyed by model id; fields `contextWindow`, `maxTokens`, `input`, `reasoningEfforts` (`false` disables reasoning), `compat`; route-level defaults `defaultContextWindow` 1,000,000, `defaultMaxTokens` 128,000, `defaultInput` `["text"]` ([config.ts](file:///usr/lib/node_modules/@deepseek-ai/dsh/node_modules/@deepseek-ai/dsh-llm-pi-ai/src/config.ts)) | **Yes** — `reasoningEfforts = false` strips reasoning from a catalog model; `input = ["text"]` corrects a vision claim; `modelOverrides` leaves the rest of the catalog intact | Write-only credential ref; stored key outranks environment; masked preview only; provider deletion removes only the derived `<ROUTE>_API_KEY` target ([README](file:///usr/lib/node_modules/@deepseek-ai/dsh/node_modules/@deepseek-ai/dsh-client-ui-settings-models/README.md)) | Best structural model: field-by-field override over a catalog, strict validation on writes, deferred diagnostics on reads, explicit provenance of catalog vs profile. |
| **OpenCode** | models.dev catalog, provider packages, config, and local discovery for Ollama/LM Studio/vLLM ([models](https://opencode.ai/docs/models/), [providers](https://opencode.ai/docs/providers/)) | Provider/model entries with `capabilities` (`tools`, `freeform`, `input`, `output`), `limit` (`context`, `output`, `input`), `compatibility` (reasoning field, max-tokens field, cache format, etc.), `variants`, `modelID` alias, `disabled` | Yes; explicit values replace fallbacks | `apiKey` via `{env:VAR}` or `{file:...}`; warns not to commit secrets; provider `env` lists lookup names | Excellent separation of capability, limits, wire compatibility, and named reasoning variants. Its fallback for an unknown model (200k context, 32k output, tools true, text+image input) is explicitly an assumption. |
| **Zed** | Provider catalogs / built-in knowledge | `available_models` entries with `name`, `display_name`, `max_tokens` (context window), `max_output_tokens`/`max_completion_tokens`, `reasoning_effort`, `tool_override`, `mode.budget_tokens`, and an OpenAI-compatible `capabilities` object (`tools`, `images`, `parallel_tool_calls`, `prompt_cache_key`, `chat_completions`, `interleaved_reasoning`, `max_tokens_parameter`) | Yes; defaults for OpenAI-compatible models are explicit (`tools: true`, `images: false`, `chat_completions: true`, etc.) | Keys saved through Zed go to the system keychain, not `settings.json`; **non-empty environment variables take precedence over keychain values**; unset and restart to stop using env ([Zed API access](https://zed.dev/docs/ai/use-api-access)) | Very clear default capability set for custom OpenAI-compatible endpoints, and a clean split of reasoning effort vs capability switches. |
| **Continue** | Two-tier autodetection by provider and model name | `capabilities: [tool_use, image_input]` in `config.yaml` | **No** — docs state capabilities only add to autodetection; an empty array does not disable autodetection ([Continue capabilities](https://docs.continue.dev/customize/deep-dives/model-capabilities)) | `apiKey` or environment variable | Counter-example to avoid: an override that cannot turn a wrong detection off leaves users stuck with a lying catalog. |
| **models.dev / LiteLLM** | Community/library catalogs | None (data sources) | n/a | n/a | Good offline seed vocabulary and canonical-id mapping, but must be refreshable and overridable. |

### 2.1 Lessons from the comparison

1. **Field-level override, not whole-model replacement.** DSH's `modelOverrides` lets a user correct one field of one catalog model without restating the rest. Whole-record replacement makes catalog updates destructive.
2. **Overrides must be able to both add and remove.** Continue's add-only capability list is a known dead end. Harutal should support explicit `false`/empty values that override detected truth.
3. **Unknown is a first-class state.** OpenCode's documented fallbacks and DSH's `DEFAULT_INPUT = ["text"]` show that every harness must choose defaults; Harutal should label them "default/assumed", not "detected".
4. **Reasoning is a rich, per-model capability.** All modern harnesses model levels/variants and wire mappings, not a boolean. Provider-level reasoning controls are a trap because models on one route disagree.
5. **Wire compatibility is separate from capability.** Whether the endpoint accepts `max_tokens` vs `max_completion_tokens`, `developer` vs `system`, `reasoning_content` round-tripping, or `cache_control` is a compatibility switch, not a capability of the model.
6. **Credentials are write-only and provenance-visible.** DSH never reads a stored key back into the UI; Zed and DSH choose different env-vs-keychain precedence, so Harutal must make the source explicit and visible rather than silently picking one.

## 3. Proposed Harutal capability model

### 3.1 Separate three things that are often conflated

1. **Capability record** — what the route/model can do (context window, modalities, tools, reasoning, structured output, pricing metadata, wire compatibility). This is *descriptive* and may be discovered, catalogued, overridden, or probed.
2. **Run policy / limits** — what Harutal chooses to use for a given agent or session (reasoning level, output cap, context budget, tool availability). This is *prescriptive* and belongs to agent/session/runtime settings, not the capability record.
3. **Observed evidence** — what actually happened at runtime (a 400 for an unsupported parameter, a context overflow, a successful probe). Evidence is recorded with timestamp and route fingerprint; it may suggest a capability change, but must not silently rewrite user config.

### 3.2 Capability record fields

Proposed Rust shape in `harutal-core` (sketch; field names chosen to align with existing [skills-and-config.md](../design/skills-and-config.md) TOML):

```rust
pub struct ModelCapabilities {
    pub api: ApiProtocol,                 // chat_completions | responses (per model override allowed)
    pub context_window: Option<u32>,      // total prompt + completion window
    pub max_input_tokens: Option<u32>,    // optional stricter input cap
    pub max_output_tokens: Option<u32>,   // model/endpoint output capability
    pub reasoning: ReasoningCapability,
    pub input: ModalitySet,               // text, image, audio, video, pdf/file
    pub output: ModalitySet,              // text, audio, image, video
    pub tools: ToolCapability,
    pub structured_output: StructuredOutputCapability,
    pub pricing: Option<PricingRecord>,
    pub compat: WireCompat,
    pub lifecycle: Lifecycle,             // active | deprecated | preview; dates optional
}

pub struct ReasoningCapability {
    pub supported: bool,
    pub kind: ReasoningKind,              // none | toggle | effort | budget | effort_and_budget
    pub levels: Vec<ReasoningLevel>,      // ordered, lowest to highest; includes "off"/"none" when supported
    pub default_level: Option<String>,
    pub always_on: bool,                  // model reasons even when off is requested
    pub wire: BTreeMap<String, String>,   // Harutal level -> provider value; empty = same name
    pub budget: Option<BudgetRange>,      // min/max thinking tokens where token budgets apply
    pub stream_field: Option<String>,     // e.g. reasoning_content, reasoning_details, reasoning_text
    pub interleaved: bool,                // prior reasoning must be echoed back
}

pub struct ToolCapability {
    pub tool_calling: bool,
    pub parallel_tool_calls: bool,
    pub tool_choice: bool,
    pub strict_tool_schemas: bool,
    pub freeform_input: Vec<String>,      // optional formats; empty for none
}

pub struct StructuredOutputCapability {
    pub json_object: bool,
    pub json_schema: bool,
    pub strict: bool,
}

pub struct ModalitySet {
    pub text: bool,
    pub image: bool,
    pub audio: bool,
    pub video: bool,
    pub pdf: bool,
}
```

Notes:

- `max_output_tokens` is a **capability**; per-request `output_limit` is a policy. A model with a 128k output capability can still be run with a 32k per-request cap.
- `max_input_tokens` exists because catalogs such as models.dev and LiteLLM distinguish it from the total context window; if absent, effective input budget is `context_window - max_output_tokens - headroom`.
- `ModalitySet` covers audio/video/pdf so catalog data is not lost, even if the current Harutal runtime only attaches text and images. The GUI and runtime must consult a separate **harness support** flag: a model can support `audio`, but Harutal v1 may not.
- `WireCompat` should mirror what DSH/OpenCode/Zed expose: `system_role`, `max_tokens_field`, `reasoning_format`, `streaming_usage`, `parallel_tool_calls`, `prompt_cache_key`, `supports_strict_mode`, `supports_developer_role`, `supports_mid_conversation_system`, `supports_tool_additions`, `supports_effort_updates`, `cache_control_format`, and similar. Only switches meaningful for the chosen protocol should be shown and validated.
- `pricing` stores `input_per_million`, `output_per_million`, `cache_read_per_million`, `cache_write_per_million`, `currency`, optional tier table, `source`, `as_of`. It is informational and never a gate.
- `lifecycle` carries optional `deprecated`, `deprecation_date`, `successor_model`, `knowledge_cutoff`; useful for warnings and model picker ordering, not for runtime behavior.

### 3.3 Provenance model

Every resolved capability field should carry provenance, not just the whole record. Users need to know *which field* came from where.

**Resolution layers (lowest to highest):**

| Rank | Layer | Provenance label | Stored where | Notes |
|---|---|---|---|---|
| 1 | Built-in schema default | `default` | compiled schema | Always defined; conservative values |
| 2 | Bundled catalog snapshot | `catalog` | packaged data file | Optional offline seed (models.dev-style, filtered to OpenAI-compatible providers); shipped with app and versioned |
| 3 | Live provider discovery | `discovered` | `~/.harutal/cache/models.json` | Rebuildable cache; includes endpoint, fetched_at, etag, raw field subset |
| 4 | User config | `user` | `~/.harutal/config.toml` | Explicit override only; never materialized defaults |
| 5 | Project config | `project` | `<project>/.harutal/config.toml` | Trusted workspaces only |
| 6 | Named agent override | `agent` | agent file (`agents/<name>.toml`) | Scoped to that agent; see §3.6 |
| 7 | Session override | `session` | append-only session event | Model/reasoning/policy chosen for this session; capability overrides rare but allowed for experimentation |

Additional non-layered provenance for evidence:

- `probed` — a user-triggered capability test result, stored in `~/.harutal/cache/capabilities.json` or session event, with route fingerprint (`base_url`, `api`, `model`) and timestamp.
- `observed` — runtime mismatch evidence (e.g., a 400 naming an unsupported field). Never authoritative; surfaced as a warning/suggestion.

**Field-level resolution:**

```text
effective(field) =
  first defined among:
    session override
    agent override
    project config
    user config
    discovered value
    catalog value
    built-in default
```

Each resolved field returns:

```rust
pub struct Resolved<T> {
    pub value: T,
    pub source: ProvenanceSource,   // default | catalog | discovered | user | project | agent | session | probed
    pub source_detail: Option<String>, // e.g. "GET https://openrouter.ai/api/v1/models @ 2026-12-21T12:00:00Z"
    pub confidence: Confidence,     // asserted | catalog | discovered | probed | assumed
    pub stale: bool,                // discovered snapshot older than TTL
}
```

**Rules:**

- The config file stores only overrides. Resetting a field deletes the key from the writable layer, revealing the next layer. Defaults and discovered values are never written into `config.toml`.
- A discovered value that equals the user's explicit value still shows the user override as the source; the GUI can show "matches discovered".
- Discovery never overwrites a user override. When discovery reports a different value, show a diff badge and a one-click "adopt discovered value".
- Alias/canonical-id matching (e.g., `canonical_slug` from OpenRouter, `canonical_model_id` from models.dev) may be used to *suggest* a catalog entry, but never silently merges a user override onto a different id.
- `cache/models.json` is a cache: safe to delete, rebuilt on refresh. Session history and diagnostics record which effective values were used at request time (for replayability) without storing secrets.

### 3.4 Config schema (TOML)

Extending the existing [`config.toml` design](../design/skills-and-config.md):

```toml
version = 1

[providers.openai]
display_name = "OpenAI"
base_url = "https://api.openai.com/v1"
api = "auto"                    # auto | chat_completions | responses
credential = "credential:openai" # or "env:OPENAI_API_KEY"
timeout_ms = 600000
max_retries = 5
default_model = "gpt-5.2"
discovery = "manual"            # manual | 24h | startup (opt-in; default manual)

# Only fields the user overrides are stored. Everything else resolves from
# catalog -> discovery -> defaults, and each resolved field carries provenance.
[providers.openai.models."gpt-5.2"]
display_name = "GPT-5.2"
context_window = 400000
max_output_tokens = 128000
tool_calling = true

[providers.openai.models."gpt-5.2".reasoning]
supported = true
kind = "effort"                 # toggle | effort | budget | effort_and_budget
levels = ["none", "low", "medium", "high"]
default = "medium"
always_on = false
# Optional wire spellings; absent means the level name is sent as-is.
# [providers.openai.models."gpt-5.2".reasoning.wire]
# none = "none"
# low = "low"
# medium = "medium"
# high = "high"
stream_field = "reasoning_content"
interleaved = false

[providers.openai.models."gpt-5.2".input]
text = true
image = true
audio = false
video = false
pdf = false

[providers.openai.models."gpt-5.2".output]
text = true
audio = false
image = false
video = false

[providers.openai.models."gpt-5.2".structured_output]
json_object = true
json_schema = true
strict = true

[providers.openai.models."gpt-5.2".pricing]
input_per_million = 1.25
output_per_million = 10.0
cache_read_per_million = 0.125
cache_write_per_million = 0.0
currency = "USD"
# source and as_of are diagnostic metadata, optional
source = "user"
as_of = "2026-12-21"

[providers.openai.compat]
max_tokens_field = "max_completion_tokens"
reasoning_format = "openai"
streaming_usage = true
```

For a hand-added model not present in any catalog, the same `models.<id>` table holds the full declaration. For a model that should be hidden from the picker, add `disabled = true` (mirroring OpenCode) rather than deleting a catalog entry.

**Defaults when nothing is known** (all labelled `default`/`assumed` in the GUI):

| Field | Default | Rationale |
|---|---|---|
| `context_window` | 1,000,000 | Baseline/fallback for the Dec 2026 target model class (30B–100B SOTA models; ADR 0024). Smaller configured/discovered windows are allowed with a visible warning and recomputed thresholds; the user can raise or lower it. |
| `max_output_tokens` | 16,384 | Avoids assuming the full context is available as output. |
| `max_input_tokens` | `None` (derive from context) | Only set when a source states a stricter input cap. |
| `input` | `{ text = true, image = false, audio = false, video = false, pdf = false }` | DSH's "under-claim is safer than over-claim" rule: a wrongly admitted image fails mid-turn after the message is durable; a wrongly refused image fails early with a clear override path. |
| `output` | `{ text = true, audio = false, image = false, video = false }` | Harutal is a text/tool agent. |
| `reasoning.supported` | `false` | Never send `reasoning_effort` or thinking fields until declared or probed. |
| `tool_calling` | `true` | Harutal's code mode is unusable without tools; OpenAI-compatible endpoints are expected to support function calling, and Zed/OpenCode make the same assumption. If the first request rejects tools, fail with an actionable error and offer a probe/override. |
| `parallel_tool_calls` | `false` | Conservative; enable only when declared/probed. |
| `tool_choice` | `true` | Standard OpenAI field; can be disabled in compat if the endpoint rejects it. |
| `structured_output` | all `false` | Not needed for core code mode; enable when declared. |
| `pricing` | `None` | Unknown pricing is shown as "unknown", not $0. |

### 3.5 Validation

Validation has two severities: **error** (refuse save / refuse request) and **warning** (save, but show a badge).

**Hard errors (per field / per model):**

- `context_window`, `max_input_tokens`, `max_output_tokens` must be positive integers; reject `0` or negative.
- `max_output_tokens <= context_window`; `max_input_tokens <= context_window`; if both input and output caps are set and sum exceeds context, error or auto-clamp with explicit user confirmation.
- `reasoning.default` must be one of `reasoning.levels` when `supported = true`.
- `reasoning.levels` must be non-empty when `supported = true`; each level unique; ordered low-to-high as offered.
- `reasoning.wire` keys must be members of `levels`; values non-empty strings (or explicit `null`/omitted semantics for `off`).
- `budget.min <= budget.max`, both positive.
- `base_url` must be a valid `http://` or `https://` URL; reject other schemes; warn on non-loopback `http://`.
- `api` must be `auto | chat_completions | responses`.
- Model id non-empty; provider route id matches `^[a-z][a-z0-9-]*$` (DSH's route-id rule also keeps credential-name derivation valid).
- Credential reference must match `credential:<name>` or `env:<VAR>` grammar; reject raw key-looking values in config.
- `compat` switches must be meaningful for the selected `api`; reject a switch the protocol cannot read (DSH refuses rather than showing a dead switch).
- Unknown TOML keys: preserve, surface as warning, never drop silently (matches existing config spec).

**Warnings:**

- `context_window` above a sanity threshold (for example > 2,000,000) or suspiciously low (< 4,096).
- `max_output_tokens == context_window` (likely a catalog error).
- `input.image = true` but runtime/harness cannot attach images (separate harness-support warning).
- `pricing` all zeros or missing; pricing older than N days; `currency` missing.
- Model id not present in any catalog/discovery, or discovery says the model was removed.
- `reasoning.supported = true` with no levels and no kind.
- `tool_calling = false` (Harutal cannot run agent turns with this model; allow saving for inspection but flag the model as unusable in pickers).

**Write safety:**

- Use optimistic concurrency on settings writes (DSH uses `settings/conflict` with a revision; a concurrent edit from another window or external file edit must refuse rather than clobber).
- Write through a format-preserving TOML editor so comments, key order, and unknown keys survive.
- Validate on save and again on load. Stored config that no longer validates after an upgrade should load read-only with diagnostics, not silently disappear (DSH's strict-on-write / deferred-on-read pattern).

### 3.6 Per-agent overrides

Named agents already select `model` and `reasoning` ([agent-runtime.md](../design/agent-runtime.md)). Add explicit, scoped capability overrides and separate policy limits:

```toml
[agents.reviewer]
display_name = "Reviewer"
model = "openai/gpt-5.2"
reasoning = "high"              # run policy: selected level; validated against effective capability
output_limit = 32000            # run policy: per-request cap <= capability max_output_tokens
context_budget = 200000         # run policy: compaction uses min(context_budget, effective window)

# Capability overrides for this agent, keyed by the model reference they apply to.
# Only apply while the agent actually uses that model; stale entries warn.
[agents.reviewer.model_overrides."openai/gpt-5.2"]
context_window = 200000

[agents.reviewer.model_overrides."openai/gpt-5.2".input]
image = false
```

- **Why key by `provider/model`:** an agent's model can be changed at session start or per RLM/spawn call. Keying overrides by model reference avoids silently applying a context override meant for model A to model B. If the key does not match the agent's current model, show a warning ("override for X is inactive") and keep it for later.
- **Provenance:** these fields resolve with `agent` provenance, above project config and below session override. The GUI model picker/agent editor shows the effective value and a badge.
- **Reasoning validation:** the agent's `reasoning` value must be one of the effective model's `reasoning.levels`; if the model has no reasoning capability and `reasoning` is set, refuse save or warn clearly. If a catalog update removes a level an agent uses, show a load-time diagnostic and fall back to the model's default level only with an explicit visible warning, not silently.
- **Per-agent policy limits:** `output_limit` and `context_budget` are *not* capability claims; they clamp requests and compaction without changing what other agents may use.
- **Inheritance:** project agents can override user agents by name (existing precedence). Project-scoped overrides are marked `project` in the GUI and only load in trusted workspaces.

## 4. Safe fallbacks when a model lies about capabilities

### 4.1 Principles

1. **Conservative unknown.** Over-claiming admits a request the provider rejects mid-turn after durable history has been written; under-claiming fails early with a clear, actionable message. This is the same reasoning DSH uses for its text-only default input ([config.ts](file:///usr/lib/node_modules/@deepseek-ai/dsh/node_modules/@deepseek-ai/dsh-llm-pi-ai/src/config.ts)).
2. **Never silently mutate capability records from runtime failures.** Record observed evidence, surface a badge/suggestion, and let the user or an explicit policy adopt it.
3. **Degrade optional features before required ones.** Reasoning, structured output, and images are enhancements; `run_code` tool calling is required for an agent turn.
4. **Bound every retry and probe.** One retry with a removed optional field; probes only on explicit user action or an opt-in setting; all network operations have timeouts and size limits.

### 4.2 Runtime mismatch handling

| Failure signal | Likely capability mismatch | Safe response |
|---|---|---|
| HTTP 400 with OpenAI error code `context_length_exceeded` (or provider message naming maximum context) | `context_window` too high | If auto-compaction is enabled, compact once and retry with reduced budget. If it fails again, end turn with a typed `context_overflow` error. Record an observed hint (for example, "provider reports limit N"); offer "adopt" in settings. Do not loop. |
| HTTP 400 naming unsupported `reasoning_effort` / `thinking` / `reasoning` field | `reasoning.supported` or level mapping wrong | If reasoning is an optional enhancement, retry once without the reasoning field, log a visible warning, and suggest disabling reasoning for this route/model. If the user explicitly selected a reasoning level, surface the error and offer the model's non-reasoning mode instead of silently dropping it. |
| HTTP 400 naming `response_format` / `json_schema` | `structured_output` wrong | Retry once without structured output if the caller can accept plain text; otherwise fail with a typed error. Update suggestion, not config. |
| HTTP 400 naming `max_completion_tokens` vs `max_tokens`, `developer` role, or other wire field | `compat` switch wrong | This is a protocol-compatibility issue. Offer a one-click compat fix in the error UI (set `max_tokens_field = "max_tokens"`, `system_role = "system"`, etc.) and retry after user confirmation. Never guess-and-retry endlessly. |
| HTTP 400/415 on image content (unsupported content type / model does not support vision) | `input.image` wrongly claimed | If the image was already attached, fail the step with an actionable error naming the model and the override path; optionally offer to retry with images offloaded to text placeholders (the session can keep the durable attachment). Mark observed mismatch. |
| Tool-call schema rejected or no tool call produced | `tool_calling` false, or model cannot handle `run_code` schema, or streaming tool-call format incompatible | Fail with typed `model_cannot_run_tools` error; suggest switching model/route. Do not silently fall back to JSON-mode prompting (Harutal is code-mode only). |
| HTTP 401/403 | Credential invalid/missing, not capability | Surface auth error; do not downgrade capabilities. Offer credential editor. |
| HTTP 429 / 5xx | Transient or quota | Existing retry policy; capability record unchanged. |
| Empty or truncated stream / missing finish reason | Provider/stream quirk | Use existing retry policy; if repeated, record observed stream quirk and suggest `compat` adjustment. |

### 4.3 Active capability probing (opt-in)

Add a **Test capabilities** action per model/route in Settings. It runs bounded, cheap probes and records `probed` evidence:

1. **Tool call probe:** one short request with a single trivial tool schema and `tool_choice: "auto"` (or required if supported); verify the model emits a valid tool call and the stream assembles it. This directly tests the feature Harutal depends on.
2. **Structured output probe:** one tiny JSON-schema request; verify valid JSON and `finish_reason`.
3. **Vision probe:** one small image (for example a 1x1 or tiny generated PNG) with a deterministic question; only if the user asks to test images, because it costs tokens and may be rejected by policy.
4. **Reasoning probe:** request the lowest declared effort and inspect whether the response carries a reasoning field/block; test each offered level only if the user chooses "test all levels" (costly).
5. **Limits probe:** a minimal request at a small `max_tokens` to check the accepted field name; context window is not probed by filling the window (too expensive). Prefer catalog/endpoint metadata and runtime overflow evidence.

Probe results:

- Store in `cache/capabilities.json` keyed by `{base_url, api, model, credential_fingerprint?}` with timestamp and result details (no secrets, no prompt content beyond a fixed probe string).
- Show a "Test result" panel with pass/fail/unsupported/error per capability and a "Use these results" button that writes explicit user overrides (or a "Reset to probed" state if Harutal models probed as a layer).
- Probes must be cancellable and have tight timeouts; never run automatically at startup without opt-in. A "test on first use" option is acceptable only with a clear setting and visible cost warning.

### 4.4 Fallback chains (optional, explicit)

Some users want automatic failover (primary model fails with unsupported feature → fallback model). Design it as an explicit **run policy**, not capability magic:

```toml
[agents.default]
model = "openai/gpt-5.2"
fallback_models = ["openrouter/anthropic/claude-sonnet-4.6"] # optional
```

Rules:

- Fallback is allowed only for retryable capability/availability errors, never for policy denials or cancellations.
- The fallback model must pass the same capability preconditions (tool calling enabled; context sufficient for the projected request). If it does not, fail with a clear list of reasons rather than sending a doomed request.
- Log a session event `model/fallback` naming primary, fallback, and reason; the transcript shows which model answered.
- Do not silently switch models mid-turn for a partial response; switch only before a request is sent or after a clean failure with no emitted content.

## 5. Credential storage and security

### 5.1 Storage tiers

- **Primary: OS keychain** through the Rust keyring ecosystem. The `keyring` crate provides access to native secure stores on macOS, Windows, and *nix; current guidance is to depend on `keyring-core` plus the specific platform store crates rather than pulling every store via the CLI feature ([keyring docs](https://docs.rs/keyring/latest/keyring/), [keyring-rs README](https://github.com/open-source-cooperative/keyring-rs/blob/main/README.md)). Platform stores are macOS Keychain, Windows Credential Manager/DPAPI-backed stores, and Linux Secret Service (GNOME Keyring/KWallet) via the freedesktop Secret Service API ([Secret Service spec](https://specifications.freedesktop.org/secret-service-spec/latest/)). Electron's `safeStorage` documents the same platform split and a critical Linux caveat: when no keyring is available, Chromium may fall back to a hardcoded plaintext password (`basic_text` backend), which is not real protection ([Electron safeStorage](https://www.electronjs.org/docs/latest/api/safe-storage)).
- **Explicit environment reference:** `env:OPENAI_API_KEY`. No copy is stored. The GUI shows "from environment: OPENAI_API_KEY" and whether it is set. Environment variables are a convenience, not a secure vault: OWASP notes risks of process listing, child-process inheritance, crash dumps, and logs, and recommends avoiding them where feasible ([OWASP Secrets Management](https://cheatsheetseries.owasp.org/cheatsheets/Secrets_Management_Cheat_Sheet.html)).
- **Fallback file store:** existing design reserves `~/.harutal/secrets/`. Use it only when the OS keychain is unavailable, and only after explicit user consent. Requirements:
  - Directory `0700`, files `0600`, owned by the current user.
  - Prefer an encrypted file (key derived from a user passphrase or a per-install random key stored in the OS keychain if available) over plaintext; never pretend a plaintext file is secure. Label the store `weak-fallback` in the GUI and diagnostics.
  - If the user declines a weak fallback, allow `env:` references only and show the provider as "credential not configured".
- **Never in config, logs, session events, diagnostics, or rendered tool output.** The existing invariant stands.

### 5.2 Resolution and precedence

Make credential source explicit in config when ambiguity matters:

```toml
[providers.openai]
credential = "credential:openai"   # keychain/store only
# or
credential = "env:OPENAI_API_KEY"  # environment only
```

- If `credential` is omitted, use a documented default resolution order: **keychain first, then environment** (DSH's stored-key-outranks-env behavior), and show the effective source in the GUI. Document the choice prominently, because Zed uses the opposite order (non-empty env overrides keychain) ([Zed API Access](https://zed.dev/docs/ai/use-api-access)). Harutal should not leave this implicit: display "Using: OS keychain (overrides OPENAI_API_KEY)" or "Using: environment OPENAI_API_KEY (no stored key)".
- Explicit `credential:` or `env:` pins the source and suppresses fallback; if the pinned source is missing, report that exact missing source rather than silently trying another.
- Key rotation takes effect on the next request without restarting the app or editing config; the credential seam resolves per request.
- Provider deletion removes a stored credential only when Harutal created it and the reference is the derived/default one for that provider; custom references, environment references, and user-managed keychain entries are retained (DSH's ownership rule). Show exactly what will be deleted in a confirmation.

### 5.3 GUI and redaction rules

- **Write-only fields.** A saved key is displayed as a masked preview (for example last 4 characters and length), never read back into an input. Typing or pasting replaces the whole key; Backspace/Delete on a saved mask stages removal; Cancel preserves the existing key. Do not offer copy/reveal for a saved key. DSH's API-key UI is a good reference ([README](file:///usr/lib/node_modules/@deepseek-ai/dsh/node_modules/@deepseek-ai/dsh-client-ui-settings-models/README.md)).
- **Masked preview is generated by the host**, not the GUI, and the full secret never crosses into the view-model layer. The GUI receives only `{ configured, source, writable, masked }`.
- **Custom headers** can contain secrets (for example an `X-Api-Key`). Mark secret headers as credential references, mask their values in the GUI, and redact them from logs and error messages. Warn if a header value looks like a raw key pasted into config.
- **Redaction:** before writing errors, logs, session events, or tool results, redact resolved credential values and common key patterns. Provider error bodies can echo request headers or tokens; treat all provider error text as untrusted and run it through the redactor.
- **No full environment inheritance.** The code runtime and MCP servers receive only configured values, never the host environment (existing [agent-handbook.md](../agent-handbook.md) rule). This also prevents a provider key in `env:` from leaking to a worker.
- **Memory hygiene:** hold secrets in a zeroizing wrapper (`secrecy`/`zeroize`-style) and avoid copying them into long-lived structs or serializable view models. Dependency/license review is required for any crypto or zeroization crate.
- **Network hygiene:** allow keyless local endpoints (Ollama, LM Studio, vLLM). Warn when a bearer credential would be sent to a non-loopback `http://` URL; require HTTPS or explicit confirmation. Do not log authorization headers.
- **OAuth / device flows** (some gateways offer them) are out of scope for v1 unless a provider requires them; if added, store refresh/access tokens as keychain records with metadata, never in config. List as an open question.

## 6. Provider configuration UX

### 6.1 Provider list

Each provider row shows:

- Display name, route id, base URL, API protocol (auto/chat/responses), model count, credential status (configured / missing / from environment), discovery status (never run / last refresh time / error), and last validation warning.
- A provider with a stored catalog/discovery error stays visible with its diagnostic and edit/delete actions; it is not hidden.
- Rows are ordered: configured providers, then available presets, then add-provider action. (DSH's provider ordering is a UI choice, not a requirement.)

### 6.2 Add / edit provider flow

1. **Choose preset** (OpenAI, OpenRouter, Ollama, LM Studio, vLLM, custom OpenAI-compatible) or enter custom route id/name.
2. **Endpoint & protocol:** base URL; protocol `auto` (recommended) or explicit `chat_completions`/`responses`; show which protocol `auto` resolves to and why. `auto` resolution: try discovery, then a small protocol-compat probe or the catalog's known API; user can override.
3. **Credential:** write-only API key input, or select `env:VAR`; display which credential variables the preset conventionally uses; allow keyless local routes. Never ask for an environment variable *name* as the primary field—DSH's single API-key field with derived env fallback is cleaner.
4. **Discover models:** explicit button (or opt-in auto discovery). Show candidates with id, display name, context/output if reported, modalities, and source. User selects rows to import; importing creates *discovered* entries in the cache, not config overrides. If discovery is unsupported or fails, allow manual model-id entry immediately.
5. **Test connection / capabilities:** optional, explicit; shows per-capability pass/fail and latency. Never blocks saving a provider; a failed test is diagnostic.
6. **Save:** write config through `toml_edit`, preserve comments; validate; store credential separately; handle partial failure (config saved, credential failed → retry only the credential step, like DSH's two-stage commit).

### 6.3 Model list and capability editor

Per-provider model list:

- Sections/filters: **Discovered** (from last discovery), **Overridden** (any user/project/agent override), **Manual** (hand-added), **Disabled**, **Missing** (configured but no longer listed).
- Each row shows id, display name, effective context/output, capability chips (reasoning, vision, tools, structured output), provenance badges per key field, and an "expand" editor.
- Row actions: override/reset field, duplicate to manual model, disable, test capabilities, open raw effective TOML.
- "Refresh models" runs discovery with a bounded response size (DSH caps replies at 4 MiB and rejects larger rather than truncating an unparseable listing; it also accepts both a standard `data` array and an enriched `models` map from gateways). Show raw HTTP status/error and parsed count; never show credentials.
- "Add model manually" is always available.

Capability editor groups:

1. **Identity & protocol** — id, display name, API protocol, base URL override (rare), enabled.
2. **Limits** — context window, max input, max output, tokenizer/estimation hint; show "unknown" placeholders from defaults, provenance badge, reset.
3. **Reasoning** — supported switch, kind, levels ordered with add/remove/reorder, default level, wire mapping per level, always-on, stream field, interleaved; inline validation.
4. **Modalities** — input checkboxes (text/image/audio/video/pdf), output checkboxes; a clear note when Harutal does not yet support a modality.
5. **Tools & structured output** — tool calling, parallel tool calls, tool choice, strict schemas, freeform formats; JSON object / JSON schema / strict.
6. **Pricing** — per-million input/output/cache read/cache write, currency, tier rows, source/as-of; display-only.
7. **Compatibility** — protocol-specific switches, only those relevant to the selected API; each with help text and a "reset to default/detected" control.

Every field row:

- Label, help text, control, effective value, provenance badge (`default`, `catalog`, `discovered`, `user`, `project`, `agent`, `session`, `probed`), source detail tooltip ("from GET ... at ..."), reset button, restart badge if needed.
- Overrides visually distinct from inherited values; show "differs from discovered: X → Y" with an adopt action.
- Validation errors inline; save disabled on hard errors; warnings shown without blocking save.

### 6.4 Discovery behavior

- **Manual by default** for custom routes; optional scheduled refresh (for example every 24h) and startup refresh as explicit settings. Catalog-known providers need no network call for model lists if a bundled catalog is present (DSH's approach).
- **Bounded**: timeout per request (for example 15s), maximum response bytes (4 MiB), maximum number of models retained (for example 5,000), no following pagination beyond one page unless explicitly supported; cancellation on provider edit/close.
- **Parsers:** OpenAI `data` array (and enriched `models` map where gateways use it); Ollama `/api/tags` + `/api/show`; llama.cpp `/v1/models` + `/props`; LM Studio native `/api/v1/models` when available; vLLM `/v1/models`; OpenRouter `/api/v1/models`. Unknown protocols report "cannot interrogate; enter models manually" rather than guessing response fields.
- **Cache**: `~/.harutal/cache/models.json` with per-provider `fetched_at`, endpoint, ETag, and raw subset of relevant fields. Cache is rebuildable and never authority. The GUI shows staleness.
- **Diagnostics**: status code, error category (auth/network/parse/unsupported), URL (without query secrets), duration, parsed model count, fields recognized/ignored. No secrets.

## 7. Concrete recommendations

1. **Adopt a field-level capability record with per-field provenance.** Use layers `default < catalog < discovered < user < project < agent < session`, plus non-layered `probed`/`observed` evidence. Store only overrides in TOML; keep discovery in a rebuildable cache.
2. **Model reasoning richly** (kind, ordered levels, default, wire mapping, always-on, stream field, interleaved) and **never offer provider-level reasoning controls**; reasoning is per-model.
3. **Separate capability from policy.** `max_output_tokens`/context are capabilities; `output_limit`, `context_budget`, and selected `reasoning` level are agent/run policy.
4. **Default conservatively for unknowns:** text-only input, no reasoning, no structured output, 128k context / 16k output; default tool calling on because code mode requires it, but verify/probe and fail with an actionable error rather than silently downgrading.
5. **Implement safe mismatch handling:** one optional-feature retry with the offending field removed, one compaction retry on `context_length_exceeded`, no loops, typed errors, visible session warnings, and "adopt observed/probed value" suggestions—never automatic config mutation.
6. **Make overrides able to disable as well as enable** (avoid Continue's add-only trap). Support `reasoning = { supported = false }`, `input.image = false`, `tool_calling = false`, and `disabled = true` for hiding a model.
7. **Per-agent overrides keyed by `provider/model`**, with stale-key warnings, plus policy fields `reasoning`, `output_limit`, `context_budget`.
8. **Credentials:** OS keychain primary via keyring-core + specific stores; explicit `credential:`/`env:` references; keychain-first implicit default with visible source; write-only masked UI; host-side redaction; no silent plaintext fallback (explicit consent + weak-fallback label).
9. **Provider UX:** presets, explicit "Discover models", candidate adoption, manual add fallback, per-model capability editor with provenance badges and reset, compatibility switches scoped to the chosen protocol, discovery diagnostics, and two-stage save (config then credential).
10. **Bundled catalog optional, not mandatory:** if shipping a models.dev-style snapshot, version it, filter it to relevant providers, let users disable it, and never let it outrank discovery or user config. Live discovery should be explicit because endpoints may be metered or offline.

## 8. Open questions

- **Context default for unknown models:** 128k is a compromise between DSH's 1M and OpenCode's 200k; should Harutal instead start at 32k or 64k for local endpoints and 128k for remote? This is a UX/cost tradeoff that needs a product decision.
- **Should tool-calling default to true or be probed before the first agent turn?** A first-turn failure is cheap to recover from, but probing every new model costs tokens and time. A "test on first use" setting with visible cost may be the best middle ground.
- **Catalog shipping/update policy:** bundle a snapshot in the installer, download on first run, or leave catalogs entirely user-configured? Bundling improves out-of-box UX but adds a data-update surface and a potential source of stale/lying metadata.
- **OAuth and non-API-key auth:** some OpenAI-compatible gateways support OAuth/device flows. Harutal v1 may keep API keys and env refs only; if OAuth is added, it needs keychain record design and token refresh/revocation UX.
- **Per-agent capability overrides keyed by model vs agent-scoped only:** keying by `provider/model` avoids stale application but duplicates keys when agents switch models. Should the GUI edit these through the agent editor or through the model editor?
- **How much of the raw discovery payload to retain:** storing full provider responses helps debugging but may contain account/org metadata. Retaining only normalized fields plus status/ETag is safer; confirm.
- **Probe result sharing across providers with identical base URL/model:** cache key includes base URL, API, and model id; should it also include a credential fingerprint or account/org id? Different accounts on the same gateway can have different entitlements.
- **Audio/video/pdf runtime support:** the capability schema should carry them now, but when Harutal's runtime gains attachment support, which modalities get first-class UI and tool bindings?

## 9. Source notes and access dates

All web sources accessed **2026-12-21**. Live catalog counts are snapshots from that date and will change.

- OpenAI OpenAPI specification, `Model` schema and `context_length_exceeded` error code: <https://github.com/openai/openai-openapi/blob/master/openapi.yaml>
- OpenRouter Models API docs and live catalog: <https://openrouter.ai/docs/api-reference/list-available-models>, <https://openrouter.ai/api/v1/models>
- models.dev API, README, and v2 schema notes: <https://models.dev/api.json>, <https://github.com/sst/models.dev/blob/dev/README.md>
- LiteLLM model catalog: <https://github.com/BerriAI/litellm/blob/main/model_prices_and_context_window.json>
- Ollama API and capability enum: <https://github.com/ollama/ollama/blob/main/docs/api.md>, <https://github.com/ollama/ollama/blob/main/types/model/capability.go>
- llama.cpp server README (`/props`, `/v1/models`): <https://github.com/ggml-org/llama.cpp/blob/master/tools/server/README.md>
- vLLM `ModelCard`: <https://github.com/vllm-project/vllm/blob/main/vllm/entrypoints/serve/engine/protocol.py>
- LM Studio issue #2139: <https://github.com/lmstudio-ai/lmstudio-bug-tracker/issues/2139>
- OpenCode models, providers, and config docs: <https://opencode.ai/docs/models/>, <https://opencode.ai/docs/providers/>, <https://opencode.ai/docs/config/>
- Zed LLM providers and API access: <https://zed.dev/docs/ai/llm-providers>, <https://zed.dev/docs/ai/use-api-access>
- Continue model capabilities and YAML reference: <https://docs.continue.dev/customize/deep-dives/model-capabilities>, <https://docs.continue.dev/reference>
- Electron `safeStorage`: <https://www.electronjs.org/docs/latest/api/safe-storage>
- Rust `keyring` and keyring-rs README: <https://docs.rs/keyring/latest/keyring/>, <https://github.com/open-source-cooperative/keyring-rs/blob/main/README.md>
- freedesktop Secret Service API: <https://specifications.freedesktop.org/secret-service-spec/latest/>
- OWASP Secrets Management Cheat Sheet: <https://cheatsheetseries.owasp.org/cheatsheets/Secrets_Management_Cheat_Sheet.html>

Local DSH files inspected (version `0.2.2-rc.5`, 2026-12-21):

- `dsh-client-ui-settings-models/README.md` — provider/model editor, API-key write-only UX, onboarding, known limitations.
- `dsh-client-ui-settings-models/src/client/CustomProviderCard.tsx`, `ModelRow.tsx`, `ModelInputTypes.tsx`, `ModelReasoningEfforts.tsx`, `schema-operations.ts`.
- `dsh-llm/src/types.ts` — provider/model discovery and capability interfaces.
- `dsh-llm-pi-ai/src/discovery.ts`, `catalog.ts`, `config.ts`, `models.ts` — catalog vs profile override, discovery bounds, defaults, validation.
- `dsh-credentials/README.md` — credential references, records, write-only descriptions.
- `@earendil-works/pi-ai` 1.6.0 `dist/types.d.ts`, `dist/providers/model-schema.d.ts`, `README.md` — model schema and thinking-level/compat model.

Project design references: [docs/agent-handbook.md](../agent-handbook.md), [docs/architecture.md](../architecture.md), [docs/design/skills-and-config.md](../design/skills-and-config.md), [docs/design/gui.md](../design/gui.md), [docs/design/agent-runtime.md](../design/agent-runtime.md).
