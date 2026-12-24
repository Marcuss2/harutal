# Milestone 4 — Agent Loop and Compaction (`harutal-agent`)

- **Goal:** Complete single-agent coding turn loop with durable session events, Stop/crash settlement, block-aware SelfCompact, Option A enforcement, complete compaction fallback, and full coverage of all behavioral tests **A1–E5** ([roadmap.md](../roadmap.md#L42-L52), [compaction-behavioral-tests.md](../design/compaction-behavioral-tests.md)).
- **Crates:** `harutal-agent` (core actor, loop, compaction engine, `context.compact` tool), minor hooks in `harutal-store` only if needed.
- **Prerequisites:** Milestones 1, 2, and 3 merged & green.
- **Owning specs & diagrams:** [agent-runtime.md](../design/agent-runtime.md), [sessions.md](../design/sessions.md), [compaction-behavioral-tests.md](../design/compaction-behavioral-tests.md), [selfcompact-decision-graph.puml](../design/selfcompact-decision-graph.puml), [turn-step-and-stop-sequence.puml](../design/diagrams/turn-step-and-stop-sequence.puml), [session-and-turn-state-machine.puml](../design/diagrams/session-and-turn-state-machine.puml), [ADR 0024](../adr/0024-block-aware-selfcompact.md)–[ADR 0028](../adr/0028-compaction-spans-summary-recompaction-and-recovery.md).

---

## Wave 0 — Actor & Compaction Module Scaffold (Serial · 1 Agent / Orchestrator)

- **Tasks:**
  1. Define the `SessionCommand` (send message with images, stop, approve/deny, full compaction, update settings, close) and `UiEvent` (stream deltas, event appended, approval prompt, status change, compaction progress, error/warning) enums in `harutal-agent/src/protocol.rs`.
  2. Scaffold module files in `crates/harutal-agent/src/`: `prompt.rs`, `actor.rs`, `turn_loop.rs`, `compaction/mod.rs`, `compaction/validate.rs`, `compaction/apply.rs`, `compaction/complete.rs`, `compaction/reminders.rs`, `tools/context_compact.rs`.
  3. Expose a clean test-harness hook for deterministic crash barriers (wrapping the event sink in tests only — zero production fault hooks, per [compaction-behavioral-tests.md](../design/compaction-behavioral-tests.md#L9-L10)).

---

## Wave 1 — Parallel Core Loop & Compaction Engine (Parallel · 5 Subagents)

### Subagent M4-W1A: System Prompt Assembly & `AGENTS.md` Snapshot Manager
- **Write scope:** `crates/harutal-agent/src/prompt.rs`
- **Implement:**
  - Assemble the stable system prompt (`system/message`, hashed into `prompt_sha256` + `sdk_sha256`) in exact order:
    1. Harutal harness instructions (code mode, `run_code`, block footers, summary tags, protected-prompt & `from == "b1"` head-absorption rules, tool-use rules).
    2. Configured agent `system_prompt`.
    3. Generated Python SDK, runtime notes, and the **coding SelfCompact rubric** (C1–C3 compress, N1–N2 suppress).
  - Manage `instructions/snapshot` (`AGENTS.md` chain) placed immediately **after** system prompt and tools:
    - Load at session start (and before `b1` exists if needed).
    - Stay pinned across normal steps once `b1` exists.
    - Provide `refresh_instructions_if_changed(store, workspace)` called **only after `compaction/end { status: "ok" }`** when a committed compaction replaced the **first compactable unit (`b1`)** (appends new `instructions/snapshot`, including empty snapshot if files deleted; never inside the shrink check).
- **Tests:** Prompt section ordering, digest determinism, `AGENTS.md` pin vs refresh on edit/delete, zero change to `prompt_sha256` when `AGENTS.md` refreshes.

### Subagent M4-W1B: `context.compact` Validator & Atomic Applicator
- **Write scope:** `crates/harutal-agent/src/{compaction/validate.rs, compaction/apply.rs, tools/context_compact.rs}`
- **Implement:**
  - Strict pre-transaction validation (all rejections happen BEFORE `compaction/start`, append nothing, reset no chain, and never satisfy enforcement):
    - Require at least one of `ranges` or `drop_images_before`.
    - Validate each range: well-formed `from <= to`, known & completed endpoints (`<= max completed block_id`, never clamped, never covering in-flight step), selects at least one live block or whole live summary, no overlapping ranges in the batch (**separated non-overlapping ranges with untouched blocks between them ARE allowed**), reject partial overlap with a live summary (error names the conflicting summary range and tells the model to start at its start or after its end).
    - Reject spans crossing a protected message (active user message, or latest user message while idle).
    - Reject zero-effect `drop_tool_results`-only ranges and any zero-effect batch with `ToolError(NOOP_COMPACTION)`; allow combined `drop_tool_results + remove_block` when removal changes history.
    - **Head absorption (`remove_block` only):** trigger **iff** `from == "b1"` (selecting the first compactable unit — live `b1` or leading `[summary b1–bN]`); extend backward strictly over leading non-active `user/message`s and `runtime/reset`s (stopping at any protected message; **never** silently swallowing an unselected live summary!).
    - **Shrink check (current projected tokens):** new summary's current projected tokens (including tag/wrapper) strictly `<` current projected tokens of everything the span removes (selected blocks, subsumed summaries, folded user/reset content) AND summary text `<= max_summary_tokens` (default `32768`).
    - `drop_images_before`: `"bN"` (any completed block id, even if later removed, using immutable `block/completed.first_seq`) or `"active"` (active user message seq); reject unknown/uncompleted block, invalid value, protected active message, or zero undropped images matched.
  - Atomic commit: `compaction/start { trigger: "model_blocks" }` → `compaction/prune` (tool results naming `block_id`, `call_id`, `seq`, `context.recall`; user images with `user/message` seq) / `compaction/summary` (required `block_range`, `anchor_seq`, `shadowed_seqs` including subsumed summaries' own event `seq`, `anchor_seq`, and transitive closure, frozen display `tokens`) → `compaction/end { status: "ok" }`.
  - Post-commit: if the first compactable unit (`b1`) was replaced, call `refresh_instructions_if_changed`; recompute current projected tokens; flag stateful chain reset; return updated `context.stats`.
- **Tests:** Pure unit matrix for every rejection/acceptance rule + `NOOP_COMPACTION` + head absorption (`from == "b1"` vs `from == "bN+1"` after summary) + current-token shrink check.

### Subagent M4-W1C: Reminders, Option A Enforcement & Complete Compaction Engine
- **Write scope:** `crates/harutal-agent/src/compaction/{reminders.rs, complete.rs}`
- **Implement:**
  - **Reminders (`compaction/reminder`, log-only audit):** soft (`0.40 E`), hard (`0.50 E`), enforced (`0.60 E`) recording `compactable` (nullable `from`/`to`) + `summaries: { count, tokens }` + `images` + coding rubric. Stateless appends active reminder at request tail while due; stateful Responses sends transition-only reminders (highest applicable tier once if skipped, or once on first request of a new chain while still due).
  - **Enforcement (Option A):** never withhold completed step output; satisfy only via committed `compaction/end { status: "ok" }` with effect; missing/rejected/no-op compaction logs audit-only `compaction/violation { step_id, reason }` + queues one enforced tail notice; a second consecutive non-final failing step triggers Complete Compaction; final-text answer ends turn cleanly without forced summarization.
  - **Complete compaction (`threshold`, `overflow`, `manual_complete` including idle):**
    - Trigger-scoped retain budget (always at least newest complete block; live summaries indivisible):
      - `threshold`: up to `retain_ratio * E`.
      - `overflow`: `min(retain_ratio * E, retain_ratio * current_compactable_and_summary_tokens)`.
      - `manual_complete`: newest complete block only (plus protected current prompt).
    - Partition prefix around protected current user message (active turn prompt, or latest user message while idle); summarize each eligible protected-free segment separately with fixed 7-section template and image text placeholders only (never image bytes).
    - Summarizer wire request uses `max(output_limit_tokens, max_summary_tokens)` clamped to model `max_output_tokens` (so reasoning tokens cannot starve the summary), while enforcing `max_summary_tokens` (`32768`) on the returned summary text + strict current-token shrink check.
    - Bracket with `compaction/start` → `compaction/summary` per span → `compaction/end { status: "ok" | "failed" | "cancelled" }` (cancellable via Stop; failed/non-shrinking leaves history unchanged). Post-commit: refresh `AGENTS.md` if `b1` span covered; flag stateful chain reset.
- **Tests:** Stateless vs stateful transition-only reminders, Option A 2-step escalation + final-text exception, trigger-scoped retain budgets (`threshold` / `overflow` with overestimated 1M window / idle `manual_complete` below `retain_ratio * E`), summary indivisibility, reasoning-model wire cap decoupling.

### Subagent M4-W1D: Session Actor, Turn/Step Loop, Stop & Stateful Chain Manager
- **Write scope:** `crates/harutal-agent/src/{actor.rs, turn_loop.rs}`
- **Implement:**
  - Single-session serialized `SessionActor` handling `SendMessage`, `Stop`, `DecideApproval`, `FullCompaction`, `UpdateSettings` (snapshot in-flight request; apply to next request; warn/invalidate old `ProviderItem`s & reset stateful chain on origin/config change), `Close`.
  - Step lifecycle matching [turn-step-and-stop-sequence.puml](../design/diagrams/turn-step-and-stop-sequence.puml):
    - Validate + persist user image blobs atomically before `turn/start` + `user/message`.
    - Stream LLM response → provisional `UiEvent` deltas → atomic `append_batch([AssistantMessage, ToolCall...])` on completion.
    - Advance `response/chain` **only** on `response.completed` accepted into projection (never incomplete/failed/cancelled/malformed); on expired `previous_response_id`, log `response/chain-reset { reason: "chain_expired" }` + warning and retry once with full history (`store: true`).
    - Execute outer `run_code` calls serially in order (all in one step/block `bN`; footer on last outer result only).
    - Append `block/completed` **always before** after-step context/reminder/enforcement/complete-compaction evaluation.
    - **Stop from any active wait:** cancel HTTP stream/retry/compaction/discovery, kill Monty worker tree & shell process group, cancel pending approval; if `assistant/message` or any outer `tool/call` committed, settle remaining outer calls with `CANCELLED`, append `block/completed`, append `runtime/reset(stop)` if worker had state, append `turn/end(cancelled)`; if stopped mid-stream before commit, discard partial stream and create no block; never auto-retry.
    - Context-overflow error → one Complete Compaction retry per request; second overflow or failed compaction ends turn with typed error.
    - `max_steps_per_turn` ends turn with `turn/end { reason: "limit" }`.
- **Tests:** Multi-step loop, multi-`run_code` single block, Stop at every wait (stream, retry backoff, program, shell, approval, compaction), overflow single retry, stateful chain tip freeze & expiry recovery, settings mid-turn snapshot.

---

## Wave 2 — Full Behavioral Compaction Suite (`A1–E5`) & Adversarial Audit (Parallel · 3 Subagents + Reviewer)

All behavioral tests drive the **real** `SessionStore`, `SessionActor`, `MontyWorker`, `HttpLlmClient`, and strict loopback mock OpenAI server, asserting directly on `events.jsonl` and captured HTTP request bodies per [compaction-behavioral-tests.md](../design/compaction-behavioral-tests.md).

### Subagent M4-W2A: Behavioral Suites A & B (`A1–A9`, `B1–B5`)
- **Write scope:** `crates/harutal-agent/tests/behavioral_spans_and_summaries.rs`
- **Implement:** Every case **A1, A2, A3(a/b/c), A4, A5, A6(a/b/c), A7, A8 (including overflow < `retain_ratio * E`), A9 (`AGENTS.md` pinning + head refresh + deletion)** and **B1, B2, B3, B4, B5** against real `events.jsonl` + strict mock server (both Chat & Responses).

### Subagent M4-W2B: Behavioral Suites C & D (`C1–C6`, `D1–D5`)
- **Write scope:** `crates/harutal-agent/tests/behavioral_recovery_and_enforcement.rs`
- **Implement:** Every case **C1, C2, C3, C4 (real child process SIGKILL!), C5(a/b/c), C6** and **D1, D2, D3, D4, D5 (idle Full below `retain_ratio * E`)** with deterministic event-sink crash barriers and real process restarts.

### Subagent M4-W2C: Behavioral Suite E (`E1–E5`) & Stateful Responses E2E
- **Write scope:** `crates/harutal-agent/tests/behavioral_wire_and_tools.rs`
- **Implement:** Every case **E1, E2, E3, E4 (including multimodal & consecutive-user coalescing + strict 400 checks on both protocols), E5 (`.gitignore` + dotfiles + `NOT_TEXT`)**, plus full stateful Responses continuation/reset/transition-only-reminder/chain-expiry behavioral tests.

### Wave 2 Sync & Adversarial Review (Serial · Reviewer Subagent)
- **M4-Reviewer (read-only):** Verify 100% of **A1–A9, B1–B5, C1–C6, D1–D5, E1–E5** are real behavioral tests (no mocked-out projection shortcuts, real `events.jsonl` assertions, strict mock server enabled) and audit against [ADR 0024–0028](../adr/0028-compaction-spans-summary-recompaction-and-recovery.md).
- **Exit gate:** `cargo fmt --all --check`, `cargo clippy --workspace --all-targets -- -D warnings`, `cargo test --workspace`, `cargo deny check --all-features` → commit & push.
