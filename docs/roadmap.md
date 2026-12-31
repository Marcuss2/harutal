# Roadmap

V1 is a single-agent Linux desktop coding harness with text and user-attached image input (see [ADR 0017](adr/0017-v1-bootstrap-scope.md) and [ADR 0018](adr/0018-v1-image-input.md)). All six milestones are complete; implementation plans are retained in [docs/plans/README.md](plans/README.md). Every v1 milestone ends with tests that pass on recorded fixtures or a fake provider; no test requires a live API key. Post-v1 work now follows the backlog below and the owning ADRs/design specs.

## Milestone 1 — Core, store, config, instructions

**Goal:** typed foundations and durable local state with no GUI or live model.

- `harutal-core`: IDs, message/content blocks (text, reasoning, image references), tool descriptors, events, errors, model capability records, permission types.
- `harutal-store`: append-only session JSONL log, event envelope, per-session content-addressed image blob store (atomic write, SHA-256, dedupe), projections, crash recovery, session locking.
- `harutal-config`: XDG roots, `config.toml` schema/load/validate and `toml_edit` writes, credential references (`credential:`/`env:`) with keychain-preferred resolution, latest-write-wins fallback entry, cleanup of stale alternate-store entries, and a 0600 fallback credentials file (temp mode set at open), model `image_input` and image limits, and the `AGENTS.md` chain loader (user + project root to cwd, size cap).
- Workspace toolchain tracks current stable Rust (1.100.1); pinned eframe 0.38.1 (1.95) and `monty`/`monty-pool` 1.7.0 (1.98) build on it.
- Tests: TOML round-trips and unknown-key preservation, credential resolution (keychain preferred, fallback file, latest-write precedence, keychain-save cleanup and cleanup-failure reporting, 0600-at-open, permission/symlink rejection, missing-in-both typed error), `AGENTS.md` chain ordering/caps, image block/blob validation/dedupe/missing-corrupt/limits, event replay and malformed-tail recovery.

**Exit:** a recorded event log replays deterministically to model history and transcript state; config round-trips without losing comments; no GUI dependency.

## Milestone 2 — LLM layer

**Goal:** stream real model responses against OpenAI-compatible endpoints with deterministic fixtures.

- `harutal-llm`: own OpenAI-compatible wire crate (`reqwest` + `serde_json` + hand-rolled SSE parser; no catalog, no third-party provider wire code, no Anthropic code), canonical requests/events, Chat Completions and Responses adapters, per-provider `response_state` (`autodetect` default since ADR 0031: starts stateful with a preflight probe and falls back to stateless; explicit `stateless` full-history or `stateful` Responses with `store: true` + `previous_response_id`; ADR 0037/0038), stable prefix, streaming text/reasoning and tool calls, inline user-image parts (Chat `image_url`, Responses `input_image`) from blobs.
- Reasoning replay anchored to origin/config identity (`provider`, `base_url`, `model`, `api`, prompt/SDK digests) and block: earlier-block compaction/tool-result pruning/image drops keep untouched later/active-turn items; items for altered/removed blocks or changed origin/config are dropped (ADR 0025).
- Stateful Responses chain lifecycle: new-input-only continuation, chain tip advancing only on completed accepted responses (never incomplete/failed/cancelled/Stop), chain reset on compaction/history/config changes, transition-only reminder delivery (no repeated tier; resend on new chain if due), one logged full-history expiry-recovery retry, retention/privacy warning, chain ids origin-bound (ADR 0026/0027).
- Context baseline fallback 1,000,000; configured/discovered windows below 1M warn and recompute thresholds (ADR 0024).
- Error taxonomy, bounded retries (default 3, exponential 2 s base + jitter, `Retry-After` precedence), cancellation via Stop, context-overflow classification.
- Explicit model discovery (`GET /models`), manual models, capability records (`context_window`, `max_output_tokens`, `tool_calling`, `image_input`, reasoning levels/default) with discovered/user/default provenance; cache under `$XDG_CACHE_HOME/harutal/models.json`.
- Recorded SSE fixtures for both protocols, block-scoped reasoning replay across earlier-block compaction, stateful chain continuation/reset/expiry, chain-tip freeze on incomplete/failed/cancelled/Stop streams, transition-only reminders, unknown events, interrupted streams, retry/cancel, image serialization/capability gating (stateless and stateful new-input-only), sub-1M warning, and discovery parsing.

**Exit:** a fake provider drives one request/stream/tool-call step; recorded fixtures cover both protocols and all retry/cancel paths deterministically.

## Milestone 3 — Runtime, tools, permissions

**Goal:** model-written Python can read/edit files and run approved shell commands safely within the v1 boundary.

- `harutal-runtime`: persistent Python/Monty worker per session, generated typed keyword-argument SDK, host-call suspend/resume with `asyncio.gather`/task fan-out serialized by the host, typed errors, limits, cancellation and process cleanup.
- `harutal-agent` tool pipeline: `fs.read`, `fs.list`, `fs.glob`, `fs.grep`, `fs.write`, `fs.edit`, `shell.exec`, `context.stats`.
- Policy: read-only / workspace-write / danger-full-access, workspace confinement, symlink escape checks, protected `.git` writes, shell approval (once/session/deny) with exact-call session grants (command + cwd only; cleared on mode change/session end), `/bin/bash --noprofile --norc -c` (no profile/rc sourcing), minimal shell environment, output/time limits, process-group kill on Stop/timeout.
- Tests: SDK generation and keyword-only signatures, positional/dict rejection, `asyncio.gather` ordered results/exception propagation, tool validation, each fs tool, path/symlink escapes, shell approval flow and exact-call session grant (changed args re-prompt; no all-shell grant; no profile env re-injection), Stop during program/approval/shell, timeout/output limits, worker crash recovery, `runtime/reset` notices with reasons (including app restart).

**Exit:** a fake model program reads, edits, and runs tests in a temp repository; denied calls are typed errors and never execute; Stop leaves no child process.

## Milestone 4 — Agent loop and compaction

**Goal:** a complete coding turn with session events and working context compression.

- Agent loop: user message → step → `run_code` → program/tool results → next step → finished `assistant/message`; model streaming, persistent worker reuse, Stop at every wait; error display and resend (no Resume UI).
- Session events for turns, requests/attempts/retries/usage, assistant messages, tool calls/results, programs, runtime resets, approvals, compaction, blocks, response chains, errors.
- Blocks and compaction (ADR 0024/0025/0027/0028): one `block/completed` per completed top-level step (appended before after-step evaluation) with `block N` id, exact `chars: u64`, nested tool counts, and preview; bare `[block N]` footer appended on first projection of a tool-step `run_code` result; coding SelfCompact rubric; zero approximate token estimation (all token counts `u64` / `NonZeroU64`, driven solely by exact provider-reported `usage.input_tokens`, invalidated on committed compaction until next response); effective input `E = max(0, W − O − B)` with `W` fallback 1,000,000 and sub-1M warning; ratios `reminder_ratio=0.40`, `hard_push_ratio=0.50`, `enforce_ratio=0.60`, `complete_ratio=0.80`, `retain_ratio=0.20` (of current projected chars), `max_summary_chars=128000`; stateless soft/hard/enforced tail reminders and stateful transition-only reminders (never replayed historically; highest tier once if skipped) with aggregate compactable index and image counts/bytes; `context.stats` exact current-char range rows/previews (plus optional lazy exact `measured_tokens`) and live summary count/chars and rows; `context.compact` with inclusive block ranges selecting live blocks and whole live summaries for `drop_tool_results` and/or `remove_block` + a smaller exact-char inline per-range summary with `block_range`/`[summary block I–J]` tag, head absorption when the first compactable unit (`from == "b0"`) is selected (plus `AGENTS.md` refresh on head replacement), no-op rejection, plus `drop_images_before="block N" | "active"` (removed completed block ids valid; active cutoff), atomic application and shadow projection; `context.recall` paged reconstruction of original block text (including compacted/removed blocks); enforcement Option A (output never withheld; audit `compaction/violation { step_id, reason }`, one enforced notice, forced complete compaction after a second failing non-final step, final-text exception; no-op/rejected compaction never counts); complete summarization at 0.80 that folds old user messages/resets/prior summaries and retains the current protected prompt plus newest block (idle Full uses the latest user message as current), overflow retry once, and manual Full compaction; Stop/crash settlement of outer calls/blocks with `CANCELLED`/`INTERRUPTED` and recovery; append-only compaction bracketing with ok-only transaction commit; stateful chain resets on committed compaction only.
- Context meter and summary/tier events exposed for the GUI.
- Tests: follow the behavioral instructions in [design/compaction-behavioral-tests.md](design/compaction-behavioral-tests.md) and the milestone suites: multi-step loop with a mock LLM server, block/completed ordering/normalization and bare `[block N]` footers after truncation, aggregate block/summary index and tail reminders (stateless/stateful transition, driven by exact provider `usage` cleared on compaction), image count/byte accounting, range validation (separated non-overlapping ranges allowed; unknown/uncompleted, overlap, reversed/empty, partial summary overlap, NOOP_COMPACTION rejected), range drop/remove and summary merge/tags/current chars, head absorption (first compactable unit `from == "b0"`, first messages, prior summaries not silently swallowed when starting after them, if-and-only-if, protected boundaries, `AGENTS.md` pinning and refresh on head replacement), `drop_images_before` validation/protection (removed block ids, `"active"`, no-match) and complete-compaction user-message folding/current-prompt retention, zero-tool-call blocks, `context.recall` paging/unknown/redaction/removed blocks, enforcement audit/notice/forced complete fallback without withholding, complete flow (exact char-based retain budgets), idle Full, overflow retry, Stop during stream/retry/tool/approval/compaction, Cancel/crash recovery (`CANCELLED`/`INTERRUPTED`, atomic step output commit, block completion, unclosed transaction), runtime reset notices folded/wire-mapped, multi-call blocks and wire roles (including multimodal/consecutive-user coalescing), fs glob/grep ignore/dotfiles and fs.read binary rejection, session replay after crash.

**Exit:** a long synthetic conversation triggers reminders, model-driven compaction, and complete fallback; projected history never exceeds the model window; replay matches the live transcript.

## Milestone 5 — Minimal GUI

**Goal:** a usable egui/eframe desktop app for coding sessions.

- Main window: workspace open, session list/new/resume, transcript (text, images/thumbnails, collapsible reasoning, program cards, tool cards, approval cards with exact-call session-grant explanation, compaction markers), context meter, composer with image attach/paste/drop + Send/Stop, error/retry status.
- Settings: provider/endpoint/protocol/`response_state` (`autodetect` default with retention warning and resolved-state note; explicit `stateless`/`stateful`; ADR 0031/0038), credential, model discovery/manual model/capability editor (including `image_input` and 1M fallback/sub-1M warning), agent model/reasoning/system prompt/max attempts/output limit, permission mode, compaction ratios (`reminder_ratio`, `hard_push_ratio`, `enforce_ratio`, `complete_ratio`, `retain_ratio`, safety margin, max summary), image limits/token estimate, about/data roots.
- Every config field has a schema-generated control with validation, reset-to-default, and provenance; GUI writes preserve comments via `toml_edit`.
- State-to-view tests, headless egui smoke test, approval/keyboard/Stop interaction tests where supported.

**Exit:** manual demo and scripted smoke run: configure a provider, open the Harutal repo, attach a screenshot/image and send a request, stream a response, approve a shell command, edit a file, trigger compaction, Stop mid-run, and resume the session after restart.

## Milestone 6 — Dogfood and v1 hardening

**Goal:** use Harutal to work on Harutal and fix what breaks.

- Run real coding tasks against this repository (read, edit, build, test, inspect UI screenshots, commit) and fix loop, compaction, prompt, and tool issues found.
- Verify secret redaction, credential fallback file permissions/warnings and stale-store cleanup/precedence, path containment, exact-call shell approval, image validation/storage/capability gating, crash recovery, long-session block-aware compaction (footers after truncation, re-compactable summaries, head absorption, tail reminders, Option A enforcement, recall, `drop_images_before`), stateful Responses chain tip/resets/expiry/transition-only reminders, runtime reset notices, wire role mapping, fs ignore/text behavior, and bounded outputs with integration tests.
- Keep CI gates green on the current stable Rust toolchain: fmt, clippy, tests, `cargo deny check`; no dead post-v1 feature in the v1 path.

**Exit criteria:** in a real session, Harutal modifies a Rust source file, runs `cargo test`, observes failures, iterates, uses an attached screenshot/image to inspect UI state, and finishes a task within the configured context budget using compaction; Stop cancels any active wait and leaves the session replayable.

## Post-v1 backlog

- MCP servers over stdio and HTTPS with OAuth 2.1 and CIMD (pre-registered clients supported; no DCR); first surface includes tools, resources, prompts, subscriptions, caching, MRTR, and elicitation. Tasks, Server Cards, and Skills over MCP are deferred; stdio fails closed without an OS sandbox.
- Skills (`.agents` format), suggestions/authoring, skill browser, bundled skills (including built-in skills for common subagent tasks that the model can choose to load for subagent workers once skills ship — successor to the dropped subagent personas plan).
- Agent Plugins 1.1 packages and hooks; workspace trust ledger.
- Built-in memory tools (native code-mode tools, Turso/FTS) and memory scopes.
- Audio/video support (ADR 0015), non-image attachments, image output/generation, and image-reading tools.
- Host-side web search (Exa first) and `web.fetch` (ADR 0016).
- Named agent TOML files (GUI-configured, selectable) and shared task board; Handoff; advanced post-v1 compaction cascade and warm-KV host summarization. (Resumable RLM children and reactive Swarm Board teammates are implemented under [ADR 0049](adr/0049-rlm-subagents-and-swarm.md).)
- OS sandbox backends, explicit Full access YOLO mode, network levels/allowlist proxy, redacted audit stream, supply-chain hardening; macOS/Windows; installers; accessibility/i18n/theme work; cost analytics; raw wire capture; provider-specific discovery adapters; model aliases; session search/export.
