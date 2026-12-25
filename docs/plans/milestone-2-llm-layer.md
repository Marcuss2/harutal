# Milestone 2 — LLM Wire Layer (`harutal-llm`)

- **Goal:** Stream real model responses against OpenAI-compatible Chat Completions and Responses endpoints through Harutal's own wire crate, verified first against a strict loopback mock HTTP server and then validated with an opt-in live DeepSeek / OpenAI fixture-capture checkpoint ([roadmap.md](../roadmap.md#L17-L29)). Follow the shared rules and Single Semantic Owner Map in [docs/plans/README.md](README.md).
- **Crates:** `harutal-llm` (can run concurrently with Milestone 3 once Milestone 1 is merged).
- **Owning specs & diagrams:** [llm.md](../design/llm.md), [ADR 0004](../adr/0004-openai-wire-protocol.md), [ADR 0018](../adr/0018-v1-image-input.md), [ADR 0019](../adr/0019-own-openai-wire-crate.md), [ADR 0025](../adr/0025-block-scoped-reasoning-and-reminders.md)–[ADR 0028](../adr/0028-compaction-spans-summary-recompaction-and-recovery.md), [store-projection-and-compaction.puml](../design/diagrams/store-projection-and-compaction.puml), [compaction-behavioral-tests.md](../design/compaction-behavioral-tests.md#L8).

---

## Wave 0 — Dependency Lock, Recorded Fixtures & Strict Mock Server First (Serial · 2 Sequential or 1 Subagent)

**Test infrastructure arrives BEFORE adapters** so every Wave 1 subagent builds and verifies against strict wire validation immediately.

1. **Dependencies & Scaffold:** Confirm `crates/harutal-llm/Cargo.toml` depends ONLY on `harutal-core`, `reqwest` (rustls, json, stream), `serde`, `serde_json`, `tokio`, `futures-core`/`tokio-stream`, `base64`, `url`, `thiserror`, `tracing` (plus lightweight loopback HTTP test server dev-dep). Zero third-party OpenAI/Anthropic SDKs, zero model catalogs. Scaffold `src/{sse.rs, wire_mapper.rs, chat.rs, responses.rs, retry.rs, discovery.rs, client.rs, error.rs}` and verify `cargo deny --all-features check`.
2. **Strict Loopback Mock OpenAI Server & Seed Fixtures (`harutal-llm::test_support` feature-gated for M4/M6 reuse + `tests/fixtures/`):**
   - Implement `/v1/chat/completions`, `/v1/responses` (streaming & non-streaming), and `/v1/models`.
   - Record every captured request path/headers/body and support scripted responses (text, reasoning, `run_code`, multiple `run_code` calls, chunked SSE, incomplete/failed streams, 429 with `Retry-After`, 5xx, `context_overflow`, expired `previous_response_id`).
   - Configurable **strict mode** returning HTTP 400 on: unknown/custom wire roles, unmatched or out-of-order or duplicate tool calls/results, standalone `user` message inserted between assistant `tool_calls` and tool outputs, missing `parallel_tool_calls: false`, or remote image URLs/`file_id`.
   - Seed initial Chat Completions & Responses SSE transcript fixtures under `crates/harutal-llm/tests/fixtures/`.

---

## Wave 1 — Parallel Protocol Implementation Against Strict Mock (Parallel · 5 Subagents)

### Subagent M2-W1A: Hand-Rolled SSE Decoder & Error Normalizer
- **Write scope:** `crates/harutal-llm/src/{sse.rs, error.rs}`
- **Implement:**
  - Streaming byte-chunk SSE decoder for both protocols (`event:`/`data:`, `:` comments/keepalives, CRLF/LF, UTF-8 splits across chunks, Chat `[DONE]`, Responses terminal events, unknown events skipped non-fatally).
  - HTTP/error body normalizer into `ProviderErrorKind` (`Auth`, `NotFound`, `InvalidRequest`, `RateLimit` with integer/HTTP-date `Retry-After`, `Server`, `Overload`, `ContextOverflow`, `ContentPolicy`, `StreamInterrupted`, `Parse`, `Cancelled`, `Timeout`, `CapabilityMismatch`) with secret & signed-URL redaction.
- **Tests:** 1-byte chunk fuzz/matrix, keepalives, UTF-8 split, missing terminal event → `StreamInterrupted`, `Retry-After` parsing, error redaction canary.

### Subagent M2-W1B: Native Wire Mapper & Multimodal Coalescing
- **Write scope:** `crates/harutal-llm/src/wire_mapper.rs`
- **Semantic boundary:** Consumes already-truncated/footered `HistoryItem`s from `harutal-store::projection`; owns native role serialization, coalescing, suffix placement, and `function_call` wire reconstruction.
- **Implement:**
  - Native roles only (`system`/`user`/`assistant`/`tool` — never custom `summary`/`runtime` roles).
  - Map `ProjectInstructions` (`<project-instructions>`) and `CompactedSummary` (`<compacted-summary>` + tag) to native `user` messages; coalesce all adjacent user-role items (including consecutive `user/message`s after errored/cancelled turns and multimodal user messages with images) in order, preserving ordered content parts (`[text, image_url/input_image, text, ...]`).
  - Suffix `<harutal-runtime>` notices/reminders onto an adjacent/trailing `tool` / `function_call_output` text after the already-present truncation/footer; never insert a `user` message between assistant `tool_calls` and tool results.
  - Gate images on `image_input == true` (pre-HTTP `CapabilityMismatch`); inline base64 data URLs (`image_url` / `input_image`) only.
  - Always honor `WireToolMode` (`CodeMode` → static `run_code` JSON Schema + `parallel_tool_calls: false`; `None` → omit tools for complete compaction); resolve projected image bytes via `&dyn BlobReader` (zero dependency on `harutal-store`); reconstruct `function_call`/`tool_calls` from committed `tool/call`s; serialize already-filtered `ProviderItem`s in order; pre-HTTP typed error if DeepSeek thinking-with-tools is missing required `reasoning_content`.
- **Tests:** All wire mapping cases verified directly against Wave 0's strict mock server (HTTP 200 on valid, HTTP 400 regression tests if coalescing/suffixing breaks).

### Subagent M2-W1C: Chat Completions Adapter
- **Write scope:** `crates/harutal-llm/src/chat.rs`
- **Implement:** `POST {base_url}/chat/completions` (always stateless), `tools[].function` (`run_code`), `parallel_tool_calls: false`, `max_tokens`/`max_completion_tokens`, validated `reasoning_effort` (pre-HTTP error if unsupported), `stream: true`, and **unconditional `stream_options: {"include_usage": true}`**; chunk accumulator for text, `reasoning_content` + opaque `ProviderItem`, indexed `tool_calls[]` (including multiple calls) decoding into typed `RunCodeArgs` at done event (rejecting non-`run_code` names or malformed JSON with `ProviderErrorKind::Parse`), reading SSE past `finish_reason` through `[DONE]` to capture trailing `choices: [], usage: {...}` (`u64` token counts), terminal finish.
- **Tests:** Recorded SSE fixtures + strict mock server round-trips (text, DeepSeek `reasoning_content` replay, single/multi `run_code`, malformed tool JSON, missing terminal event).

### Subagent M2-W1D: Responses Adapter (Stateless & Stateful)
- **Write scope:** `crates/harutal-llm/src/responses.rs`
- **Implement:** `POST {base_url}/responses`, top-level `instructions`, `input[]`, flat `run_code`, `parallel_tool_calls: false`, `max_output_tokens`, `reasoning: { effort, summary? }`, `include: ["reasoning.encrypted_content"]`, `stream: true`.
  - `stateless`: `store: false`, full projected history, never `previous_response_id`.
  - `stateful`: `store: true`, `previous_response_id` + new input delta only when continuing, full projected history on new/reset chain.
  - Capture non-tool-call opaque items (`reasoning`/`encrypted_content`/phase) in `StreamEvent::ItemDone` (never duplicate `function_call`); decode `function_call` items into typed `StreamEvent::ToolCallDone { id, args: RunCodeArgs }` (rejecting unknown tool names or malformed JSON with `ProviderErrorKind::Parse`).
  - Emit `response_id` on `StreamEvent::Completed` **only** on `response.completed` (never incomplete/failed/cancelled/malformed); classify expired `previous_response_id` for single full-history recovery retry.
- **Tests:** Recorded SSE fixtures + strict mock server round-trips (stateless, stateful continuation/reset/expiry, chain-tip freeze, unknown events skipped, `input_image` new-input-only).

### Subagent M2-W1E: Retry Policy, Client & Model Discovery
- **Write scope:** `crates/harutal-llm/src/{retry.rs, discovery.rs, client.rs}`
- **Implement:**
  - `RetryPolicy`: retry transient errors (network/timeout/408/429/5xx) **before any output delta only**, default `max_retries = 3`, exponential `2s/4s/8s` + jitter (cap 60 s), `Retry-After` precedence, Stop-cancellable.
  - `ModelDiscovery`: explicit `GET {base_url}/models` only, 15 s timeout, 4 MiB cap, max 5,000 models, tolerant parsing, `$XDG_CACHE_HOME/harutal/models.json` cache, 1M context / 128k output fallback with sub-1M & `O >= W - B` warnings, Stop-cancellable.
  - `HttpLlmClient` implementing `LlmClient` with zero `reqwest`/`serde_json` wire types leaked in public APIs.
- **Tests:** Mock-clock retry schedule + Stop during backoff + no-retry-after-output, discovery caps/parsing/cache/Stop, credential redaction canary.

**Wave 1 Contract Check (Orchestrator):** Verify `harutal-store::projection` ↔ `harutal-llm::wire_mapper` handoff (no double truncation, exact footer+suffix order) and run `cargo test -p harutal-llm`.

---

## Wave 2 — Integration, Opt-In Live Provider Checkpoint & Review (Serial · 2 Subagents)

1. **M2-Integrator + Live Provider Certification (`crates/harutal-llm/tests/live_provider_smoke.rs`):**
   - Wire `lib.rs` exports and full mock-server end-to-end tests across both protocols.
   - Add an **explicit `#[ignore]` opt-in live-provider smoke test** (gated by e.g. `HARUTAL_LIVE_BASE_URL`, `HARUTAL_LIVE_API_KEY`, `HARUTAL_LIVE_MODEL`, `HARUTAL_LIVE_API` — **never run in CI**) probing real **DeepSeek V4.1 Flash 1214** (and/or OpenAI Responses) on 5 checks:
     1. Streaming text + `run_code` tool-call extraction (`parallel_tool_calls: false`).
     2. Reasoning / opaque item replay (`reasoning_content` / `encrypted_content`) across a 2-step tool turn.
     3. Stateful `previous_response_id` continuation + reset (when testing Responses).
     4. Exact `usage` & `cached_input_tokens` field shapes.
     5. Cancellation / mid-stream abort and `context_overflow` / invalid-request error shapes.
   - When run by the maintainer/orchestrator with credentials, sanitize captured raw SSE streams (strip secrets/headers) and commit them under `crates/harutal-llm/tests/fixtures/` as permanent offline regression fixtures, adjusting `chat.rs`/`responses.rs` immediately for any real-provider quirk discovered!
2. **Recovery boundary refinement:** a stateful `GenerateRequest.history` may contain only the new delta, so `harutal-llm` classifies an unknown/expired previous response as typed `ProviderErrorKind::ExpiredPreviousResponseId` but never retries it with that partial history. The M4 session actor owns full-projection rebuilding, the logged `response/chain-reset`, and the single Stop-cancellable restart with `previous_response_id: None`. Ordinary pre-output transient retries and this one authority-owned chain recovery remain separate; there is no protocol or response-state fallback.
3. **Review refinements:** reasoning replay is an explicit `reasoning_replay: Resolved<bool>` capability (default false) resolved from fallback, explicit discovery metadata, then user override; provider/model/base-URL name heuristics are forbidden. `Retry-After` retains precedence but is clamped to the 60-second retry ceiling. Untrusted SSE lines/events/accumulators and non-success error bodies are bounded, and the strict mock validates required generation fields, duplicate call ids, and inline-only image sources.
4. **M2-Reviewer (read-only):** Verify boundary hygiene, zero Anthropic/catalog/third-party SDK code, strict protocol/mode non-fallback, and full [llm.md](../design/llm.md#L106-L116) coverage.
5. **Exit gate:** `cargo fmt --all --check`, `cargo clippy --workspace --all-targets -- -D warnings`, `cargo test --workspace`, `cargo deny --all-features check` → commit & push.
