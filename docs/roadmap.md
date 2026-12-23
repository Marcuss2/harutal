# Roadmap

V1 is a single-agent Linux desktop coding harness with text and user-attached image input (see [ADR 0017](adr/0017-v1-bootstrap-scope.md) and [ADR 0018](adr/0018-v1-image-input.md)). Every v1 milestone ends with tests that pass on recorded fixtures or a fake provider; no test requires a live API key. The v1 scope is the only implementation work until all six milestones are complete.

## Milestone 1 — Core, store, config, instructions

**Goal:** typed foundations and durable local state with no GUI or live model.

- `harutal-core`: IDs, message/content blocks (text, reasoning, image references), tool descriptors, events, errors, model capability records, permission types.
- `harutal-store`: append-only session JSONL log, event envelope, per-session content-addressed image blob store (atomic write, SHA-256, dedupe), projections, crash recovery, session locking.
- `harutal-config`: XDG roots, `config.toml` schema/load/validate and `toml_edit` writes, credential references (`credential:`/`env:`) with keychain-first resolution and a 0600 fallback credentials file, model `image_input` and image limits, and the `AGENTS.md` chain loader (user + project root to cwd, size cap).
- Tests: TOML round-trips and unknown-key preservation, credential resolution (keychain preferred, fallback file, permission/symlink rejection, missing-in-both typed error), `AGENTS.md` chain ordering/caps, image block/blob validation/dedupe/missing-corrupt/limits, event replay and malformed-tail recovery.

**Exit:** a recorded event log replays deterministically to model history and transcript state; config round-trips without losing comments; no GUI dependency.

## Milestone 2 — LLM layer

**Goal:** stream real model responses against OpenAI-compatible endpoints with deterministic fixtures.

- `harutal-llm`: own OpenAI-compatible wire crate (`reqwest` + `serde_json` + hand-rolled SSE parser; no catalog, no `rig-core`, no Anthropic code), canonical requests/events, Chat Completions and Responses adapters, stateless full-history requests, stable prefix, streaming text/reasoning and tool calls, inline user-image parts (Chat `image_url`, Responses `input_image`) from blobs.
- Reasoning replay for same-origin Responses/Chat providers; invalidation on model/protocol/prefix change.
- Error taxonomy, bounded retries (default 3, exponential 2 s base + jitter, `Retry-After` precedence), cancellation via Stop, context-overflow classification.
- Explicit model discovery (`GET /models`), manual models, capability records (`context_window`, `max_output_tokens`, `tool_calling`, `image_input`, reasoning levels/default) with discovered/user/default provenance; cache under `$XDG_CACHE_HOME/harutal/models.json`.
- Recorded SSE fixtures for both protocols, reasoning replay, unknown events, interrupted streams, retry/cancel, image serialization/capability gating, and discovery parsing.

**Exit:** a fake provider drives one request/stream/tool-call step; recorded fixtures cover both protocols and all retry/cancel paths deterministically.

## Milestone 3 — Runtime, tools, permissions

**Goal:** model-written Python can read/edit files and run approved shell commands safely within the v1 boundary.

- `harutal-runtime`: persistent Python/Monty worker per session, generated typed keyword-argument SDK, host-call suspend/resume with `asyncio.gather`/task fan-out serialized by the host, typed errors, limits, cancellation and process cleanup.
- `harutal-agent` tool pipeline: `fs.read`, `fs.list`, `fs.glob`, `fs.grep`, `fs.write`, `fs.edit`, `shell.exec`, `context.stats`.
- Policy: read-only / workspace-write / danger-full-access, workspace confinement, symlink escape checks, protected `.git` writes, shell approval (once/session/deny), minimal shell environment, output/time limits, process-group kill on Stop/timeout.
- Tests: SDK generation and keyword-only signatures, positional/dict rejection, `asyncio.gather` ordered results/exception propagation, tool validation, each fs tool, path/symlink escapes, shell approval flow, Stop during program/approval/shell, timeout/output limits, worker crash recovery, `runtime/reset` notices with reasons (including app restart).

**Exit:** a fake model program reads, edits, and runs tests in a temp repository; denied calls are typed errors and never execute; Stop leaves no child process.

## Milestone 4 — Agent loop and compaction

**Goal:** a complete coding turn with session events and working context compression.

- Agent loop: user message → step → `run_code` → program/tool results → next step → finished `assistant/message`; model streaming, persistent worker reuse, Stop at every wait; error display and resend (no Resume UI).
- Session events for turns, requests/attempts/retries/usage, assistant messages, tool calls/results, programs, runtime resets, approvals, compaction, errors.
- Compaction: token estimation including `image_token_estimate`, effective input `context_window − output_limit_tokens − safety_margin_tokens`, reminder at 0.70 with an aggregate compactable block index and image counts/bytes; `context.stats` range detail; `context.compact` with inclusive block ranges for `drop_tool_results` and/or `remove_block` + a smaller per-range summary, plus `drop_images_before` for older user images; atomic application and shadow projection; complete summarization at 0.90 with old-image pruning, overflow retry once, and manual Full compaction; append-only compaction bracketing.
- Context meter and summary events exposed for the GUI.
- Tests: multi-step loop with fake provider, aggregate block summary, image token/estimate and count accounting, range validation (gaps, overlap, reversed/empty), range drop/remove, `drop_images_before` validation/protection and complete-compaction image pruning, zero-tool-call blocks, complete flow, overflow retry, Stop during stream/retry/tool/approval/compaction, runtime reset notices projected at their event position, session replay after crash.

**Exit:** a long synthetic conversation triggers reminders, model-driven compaction, and complete fallback; projected history never exceeds the model window; replay matches the live transcript.

## Milestone 5 — Minimal GUI

**Goal:** a usable egui/eframe desktop app for coding sessions.

- Main window: workspace open, session list/new/resume, transcript (text, images/thumbnails, collapsible reasoning, program cards, tool cards, approval cards, compaction markers), context meter, composer with image attach/paste/drop + Send/Stop, error/retry status.
- Settings: provider/endpoint/protocol/credential, model discovery/manual model/capability editor (including `image_input`), agent model/reasoning/system prompt/max steps/output limit, permission mode, compaction ratios, image limits/token estimate, about/data roots.
- Every config field has a schema-generated control with validation, reset-to-default, and provenance; GUI writes preserve comments via `toml_edit`.
- State-to-view tests, headless egui smoke test, approval/keyboard/Stop interaction tests where supported.

**Exit:** manual demo and scripted smoke run: configure a provider, open the Harutal repo, attach a screenshot/image and send a request, stream a response, approve a shell command, edit a file, trigger compaction, Stop mid-run, and resume the session after restart.

## Milestone 6 — Dogfood and v1 hardening

**Goal:** use Harutal to work on Harutal and fix what breaks.

- Run real coding tasks against this repository (read, edit, build, test, inspect UI screenshots, commit) and fix loop, compaction, prompt, and tool issues found.
- Verify secret redaction, credential fallback file permissions/warnings, path containment, shell approval, image validation/storage/capability gating, crash recovery, long-session compaction, runtime reset notices, and bounded outputs with integration tests.
- Keep CI gates green: fmt, clippy, tests, `cargo deny check`; no dead post-v1 feature in the v1 path.

**Exit criteria:** in a real session, Harutal modifies a Rust source file, runs `cargo test`, observes failures, iterates, uses an attached screenshot/image to inspect UI state, and finishes a task within the configured context budget using compaction; Stop cancels any active wait and leaves the session replayable.

## Post-v1 backlog (do not start before v1 exit)

- MCP servers over stdio and HTTPS with OAuth 2.1 and CIMD (pre-registered clients supported; no DCR); first surface includes tools, resources, prompts, subscriptions, caching, MRTR, and elicitation. Tasks, Server Cards, and Skills over MCP are deferred; stdio fails closed without an OS sandbox.
- Skills (`.agents` format), suggestions/authoring, skill browser, bundled skills.
- Agent Plugins 1.1 packages and hooks; workspace trust ledger.
- Built-in memory tools (native code-mode tools, Turso/FTS) and memory scopes.
- Audio/video support (ADR 0015), non-image attachments, image output/generation, and image-reading tools.
- Host-side web search (Exa first) and `web.fetch` (ADR 0016).
- Named agents (GUI-configured, selectable), resumable RLM children, teammates, task board; Handoff; advanced compaction cascade and enforcement thresholds.
- OS sandbox backends, explicit Full access YOLO mode, network levels/allowlist proxy, redacted audit stream, supply-chain hardening; macOS/Windows; installers; accessibility/i18n/theme work; cost analytics; raw wire capture; provider-specific discovery adapters; model aliases; session search/export.
