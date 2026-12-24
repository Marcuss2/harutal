# Milestone 2 — LLM Wire Layer (`harutal-llm`)

- **Goal:** Stream real model responses against OpenAI-compatible Chat Completions and Responses endpoints through Harutal's own wire crate, verified deterministically with recorded fixtures and a strict loopback mock HTTP server ([roadmap.md](../roadmap.md#L17-L29)).
- **Crates:** `harutal-llm` (can run in parallel with Milestone 3 once Milestone 1 is merged).
- **Owning specs & diagrams:** [llm.md](../design/llm.md), [ADR 0004](../adr/0004-openai-wire-protocol.md), [ADR 0018](../adr/0018-v1-image-input.md), [ADR 0019](../adr/0019-own-openai-wire-crate.md), [ADR 0025](../adr/0025-block-scoped-reasoning-and-reminders.md)–[ADR 0028](../adr/0028-compaction-spans-summary-recompaction-and-recovery.md), [store-projection-and-compaction.puml](../design/diagrams/store-projection-and-compaction.puml), [compaction-behavioral-tests.md](../design/compaction-behavioral-tests.md#L8).

---

## Wave 0 — Dependency Lock & Module Scaffold (Serial · 1 Agent / Orchestrator)

- **Tasks:**
  1. Confirm `crates/harutal-llm/Cargo.toml` depends ONLY on `harutal-core`, `reqwest` (rustls, json, stream), `serde`, `serde_json`, `tokio`, `futures-core`/`tokio-stream`, `base64`, `url`, `thiserror`, `tracing` (plus dev-deps `axum` or lightweight `hyper`/`tokio::net::TcpListener` for the loopback strict mock server). **Zero** third-party OpenAI/Anthropic SDKs, **zero** model catalogs.
  2. Scaffold modules in `crates/harutal-llm/src/`: `sse.rs`, `wire_mapper.rs`, `chat.rs`, `responses.rs`, `retry.rs`, `discovery.rs`, `client.rs`, `error.rs`, plus `tests/support/mock_openai.rs` (or a reusable `dev` helper).
  3. Verify `cargo check -p harutal-llm` and `cargo deny check --all-features`.

---

## Wave 1 — Parallel Core Protocol Implementation (Parallel · 5 Subagents)

### Subagent M2-W1A: Hand-Rolled SSE Decoder & Error Normalizer
- **Write scope:** `crates/harutal-llm/src/{sse.rs, error.rs}`
- **Implement:**
  - Streaming byte-chunk SSE decoder handling both protocols: `event:`/`data:` multi-line payloads, `:` comments/keepalives, CRLF/LF normalization, partial UTF-8/line splits across TCP chunks, Chat `[DONE]` sentinel, Responses terminal events (`response.completed`, `response.incomplete`, `response.failed`, `error`), unknown event logging/skipping (non-fatal).
  - HTTP status + provider error body normalizer into `ProviderErrorKind`: `Auth`, `NotFound`, `InvalidRequest`, `RateLimit` (parsing integer and HTTP-date `Retry-After`), `Server`, `Overload`, `ContextOverflow`, `ContentPolicy`, `StreamInterrupted`, `Parse`, `Cancelled`, `Timeout`, `CapabilityMismatch`.
  - Secret and signed-URL redaction hook on all provider error messages.
- **Tests:** Chunk-boundary fuzz/matrix tests (1-byte chunks, multi-line `data:`, keepalives, UTF-8 split across chunks, missing terminal event → `StreamInterrupted`, `Retry-After` parsing, error redaction).

### Subagent M2-W1B: Native Wire Mapper & Multimodal Coalescing
- **Write scope:** `crates/harutal-llm/src/wire_mapper.rs`
- **Implement:**
  - Map canonical `GenerateRequest` + `HistoryItem[]` + image bytes (from `BlobStore` / resolver closure) to native Chat Completions `messages[]` and native Responses `input[]`:
    - **Native roles only:** never emit custom `summary`/`runtime` roles.
    - **Project instructions & Summaries:** `<project-instructions>...</project-instructions>` and `<compacted-summary>...</compacted-summary>` (+ `[summary b…–b… · ~Nk tok]` tag) map to native `user` messages.
    - **Coalescing:** coalesce adjacent user-role items (`ProjectInstructions`, `CompactedSummary`, consecutive `User` messages left by errored/cancelled turns, standalone `RuntimeNotice`) into one user message in order — preserving ordered multimodal content parts (`[text, image_url/input_image, text, ...]`) whenever any coalesced item carries images!
    - **Runtime & tail reminder suffixes:** attach `<harutal-runtime>...</harutal-runtime>` as a suffix to an adjacent/trailing `tool` / `function_call_output` text after 64 KiB truncation and any frozen `[block bN]` footer; never insert a standalone `user` message between an assistant `tool_calls` message and its tool results.
    - **Images:** gate on `image_input == true` (fail before HTTP with `CapabilityMismatch` / `CAPABILITY_UNSUPPORTED`, never silently drop); serialize PNG/JPEG/WebP inline as `data:<mime>;base64,<data>` (`image_url` in Chat; `input_image` in Responses); never send remote URLs or `file_id`.
    - **Tool calls & ProviderItems:** always set `parallel_tool_calls: false`; advertise ONLY `run_code`; reconstruct wire `function_call` / `tool_calls` from committed `tool/call` events; replay block-anchored opaque `ProviderItem`s in order only when origin matches and block is untouched; DeepSeek/Together thinking-with-tools check (missing required `reasoning_content` is a typed error before HTTP).
- **Tests:** Coalescing with multimodal user images (before/after summary, consecutive user messages), suffix placement onto trailing tool result vs standalone user message, `image_input=false` pre-HTTP failure, `parallel_tool_calls: false`, block-scoped `ProviderItem` replay across earlier-block compaction and drop on origin mismatch, zero custom roles.

### Subagent M2-W1C: Chat Completions Adapter
- **Write scope:** `crates/harutal-llm/src/chat.rs`
- **Implement:**
  - Request builder: `POST {base_url}/chat/completions`, always stateless, `messages[]`, `tools[].function` (`run_code`), `parallel_tool_calls: false`, `max_tokens`/`max_completion_tokens`, optional `reasoning_effort` (validated against model capability; fail before HTTP if unsupported, never silently map), `stream: true`, `stream_options: { include_usage: true }`.
  - Streaming accumulator: `chat.completion.chunk` text deltas, `reasoning_content`/provider reasoning deltas + opaque `ProviderItem` capture, indexed `tool_calls[]` argument assembly (including multiple `run_code` calls if provider ignores `parallel_tool_calls: false`) with strict JSON validation at done event (malformed JSON → typed `Parse` error), usage capture, terminal finish detection.
- **Tests:** Recorded SSE fixtures: text, reasoning + DeepSeek `reasoning_content` replay, single & multiple `run_code` tool calls, malformed tool JSON, usage in final chunk, missing `[DONE]`/finish → `StreamInterrupted`, unsupported protocol/reasoning pre-HTTP errors.

### Subagent M2-W1D: Responses Adapter (Stateless & Stateful)
- **Write scope:** `crates/harutal-llm/src/responses.rs`
- **Implement:**
  - Request builder: `POST {base_url}/responses`, top-level `instructions`, `input[]`, flat function `tools[]` (`run_code`), `parallel_tool_calls: false`, `max_output_tokens`, optional `reasoning: { effort, summary? }`, `include: ["reasoning.encrypted_content"]` when supported, `stream: true`.
  - Mode enforcement:
    - `stateless`: `store: false`, full projected history, never sends `previous_response_id`.
    - `stateful`: `store: true`; if continuing an active chain, sends `previous_response_id` + new input items only; on chain reset / new chain, sends full projected history without `previous_response_id`.
  - Streaming parser: `response.created`, `response.output_item.added/done`, `response.output_text.delta/done`, `response.function_call_arguments.delta/done`, `response.reasoning_summary_text.*`, `response.reasoning_text.*`, `response.completed`, `response.incomplete`, `response.failed`, `error`.
  - Non-tool-call opaque items (`reasoning` with `encrypted_content`, assistant phase/metadata) emitted via `StreamEvent::ItemDone` (never duplicating `function_call` inside `provider_items`).
  - Emit `response_id` on `StreamEvent::Completed` **only** on `response.completed`; `incomplete`, `failed`, malformed, and cancelled streams return no chain advancement!
  - Detect unknown/expired `previous_response_id` error for one logged full-history recovery retry.
- **Tests:** Recorded SSE fixtures for stateless + stateful continuation, chain-tip freeze on incomplete/failed/cancelled/malformed streams, unknown event skipped safely, `encrypted_content` replay, image `input_image` new-input-only in stateful mode, chain-expiry error classification.

### Subagent M2-W1E: Retry Policy, Client Orchestrator & Model Discovery
- **Write scope:** `crates/harutal-llm/src/{retry.rs, discovery.rs, client.rs}`
- **Implement:**
  - `RetryPolicy`: retry transient errors (network/timeout, 408, 429, 5xx) **strictly before any output/tool-call delta**; default `max_retries = 3` (4 attempts), exponential backoff `2s, 4s, 8s` + jitter capped at 60 s, `Retry-After` precedence; immediately cancellable via `CancelToken` (never auto-retry `Auth`, `NotFound`, `InvalidRequest`, `ContentPolicy`, `StreamInterrupted`, `Parse`, `Cancelled`, or partial output).
  - `ModelDiscovery`: explicit `GET {base_url}/models` only (never automatic), 15 s timeout, 4 MiB response cap, max 5,000 models, tolerant `{ data: [{ id, ... }] }` parsing of recognized capability fields, rebuildable cache read/write under `$XDG_CACHE_HOME/harutal/models.json`, 1M context / 128k output fallback with sub-1M & `O >= W - B` warnings, cancellable via Stop.
  - `HttpLlmClient` implementing `harutal_core::traits::LlmClient` with `Authorization: Bearer <secret>` resolved at request time (never logged) and zero `reqwest`/`serde_json` wire types leaked in public signatures.
- **Tests:** Deterministic mock-clock retry schedule + `Retry-After` + Stop during backoff + no-retry-after-first-delta, discovery parsing/caps/4 MiB limit/5,000 model limit/cache round-trip/Stop cancellation, credential redaction canary.

---

## Wave 2 — Strict Mock OpenAI Server & Integration Review (Serial · 2 Subagents)

1. **M2-Integrator:** Build the reusable **strict loopback mock OpenAI-compatible HTTP server** (`tests/strict_mock_server.rs` or a `harutal-llm` test-support module gated cleanly for M4/M6 reuse!) implementing both `/v1/chat/completions` and `/v1/responses` (streaming + non-streaming + `/v1/models`) with strict wire validation returning HTTP 400 on:
   - unknown/custom roles,
   - unmatched or out-of-order tool calls/results or duplicate tool results,
   - standalone `user` message inserted between assistant `tool_calls` and tool outputs,
   - missing `parallel_tool_calls: false`,
   - remote image URLs / `file_id`.
   Run full round-trip tests against it (including stateful chain expiry single-retry and Stop during stream).
2. **M2-Reviewer (read-only):** Verify boundary hygiene (`reqwest`/`serde_json` wire structs don't leak into `harutal-core`), zero Anthropic/catalog/third-party SDK code, strict protocol/mode non-fallback, and full [llm.md](../design/llm.md#L106-L116) test checklist.
3. **Exit gate:** `cargo fmt --all --check`, `cargo clippy --workspace --all-targets -- -D warnings`, `cargo test --workspace`, `cargo deny check --all-features` → commit & push.
