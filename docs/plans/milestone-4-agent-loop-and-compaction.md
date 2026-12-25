# Milestone 4 — Agent Loop and Compaction (`harutal-agent`)

- **Goal:** Complete single-agent coding turn loop with durable session events, Stop/crash settlement, block-aware SelfCompact, Option A enforcement, complete compaction fallback, and 100% coverage of **A1–A9, B1–B5, C1–C6, D1–D5, E1–E5** ([roadmap.md](../roadmap.md#L42-L52), [compaction-behavioral-tests.md](../design/compaction-behavioral-tests.md)). Follow the shared rules and Single Semantic Owner Map in [docs/plans/README.md](README.md).
- **Sequencing principle:** Land the **behavioral harness** first (Wave 0) → prove a thin **end-to-end walking skeleton** (Wave 1) → prove the **compaction + recall loop** early (Wave 2) → complete **enforcement, complete compaction, and Stop/crash recovery** (Wave 3) → lock in the full **A1–E5 behavioral matrix** (Wave 4).
- **Crates:** `harutal-agent` (minor provisional adjustments in `harutal-core`/`harutal-store` allowed if the walking skeleton or compaction proof surfaces friction).
- **Prerequisites:** Milestones 1, 2, and 3 merged & green.
- **Owning specs & diagrams:** [agent-runtime.md](../design/agent-runtime.md), [sessions.md](../design/sessions.md), [compaction-behavioral-tests.md](../design/compaction-behavioral-tests.md), [selfcompact-decision-graph.puml](../design/selfcompact-decision-graph.puml), [turn-step-and-stop-sequence.puml](../design/diagrams/turn-step-and-stop-sequence.puml), [session-and-turn-state-machine.puml](../design/diagrams/session-and-turn-state-machine.puml), [ADR 0024](../adr/0024-block-aware-selfcompact.md)–[ADR 0028](../adr/0028-compaction-spans-summary-recompaction-and-recovery.md).

---

## Wave 0 — Actor Protocol & Shared Behavioral Test Harness First (Serial · 1 Agent / Orchestrator)

**Test harness lands BEFORE runtime/compaction code** so every vertical slice writes real `events.jsonl` behavioral tests immediately.

- **Tasks:**
  1. Define `SessionCommand` (`SendMessage`, `Stop`, `DecideApproval`, `FullCompaction`, `UpdateSettings`, `Close`) and `UiEvent` (`StreamDelta`, `EventAppended`, `ApprovalRequired`, `StatusChanged`, `CompactionProgress`, `Error`, `Warning`) in `crates/harutal-agent/src/protocol.rs`.
  2. Build the shared behavioral harness (`crates/harutal-agent/tests/common/mod.rs`) exposing GUI-equivalent commands over temporary XDG roots + temp workspace + M2's strict loopback mock OpenAI server + real `SessionStore` + real `MontyWorker` + an `events.jsonl` parser/assertion helper + a test-only event-sink crash barrier wrapper (zero production fault hooks).
  3. Scaffold `crates/harutal-agent/src/{prompt.rs, actor.rs, turn_loop.rs, compaction/{mod.rs, validate.rs, apply.rs, complete.rs, reminders.rs}, tools/context_compact.rs}`.

---

## Wave 1 — Early Walking Skeleton (Parallel · 2 Subagents)

**Goal:** Prove the full vertical loop (`provider stream → atomic commit → Monty run_code → 1 fs/shell call + approval → events.jsonl → close & reopen replay`) *before* implementing compaction, enforcement, or full crash suites.

### Subagent M4-W1A: System Prompt Assembly & `AGENTS.md` Snapshot Manager
- **Write scope:** `crates/harutal-agent/src/prompt.rs`
- **Implement:**
  - Stable system prompt (`system/message`, hashed into `prompt_sha256` + `sdk_sha256`): (1) Harutal harness instructions (code mode, `run_code`, block footers, summary tags, protected-prompt & `from == "b0"` head-absorption rules), (2) agent `system_prompt`, (3) generated Python SDK + coding SelfCompact rubric (C1–C3, N1–N2).
  - `instructions/snapshot` (`AGENTS.md` chain) pinned after system prompt and tools at session start (and before `b0` exists); expose `refresh_instructions_if_changed(store, workspace)` for post-commit head replacement (outside shrink check; appends empty snapshot if deleted; never alters `prompt_sha256`).
- **Tests:** Section ordering, digest determinism, `AGENTS.md` pinning vs refresh without changing `prompt_sha256`.

### Subagent M4-W1B: Thin `SessionActor` & Walking-Skeleton `turn_loop`
- **Write scope:** `crates/harutal-agent/src/{actor.rs, turn_loop.rs}` + `crates/harutal-agent/tests/walking_skeleton.rs`
- **Implement (thin path first):**
  - Serialized `SessionActor` handling `SendMessage` (with PNG/JPEG/WebP validation + atomic blob put), `DecideApproval`, `Stop`, `UpdateSettings` (in-flight snapshot), `Close`.
  - Turn/step loop: `turn/start` + `user/message` → `derive_model_history` → `request/header` + `request/attempt` → stream deltas (`UiEvent` only) → atomic `append_batch([AssistantMessage, ToolCall...])` → `response/chain` on `response.completed` only → serial outer `run_code` execution in `MontyWorker` (with approval pausing program clock) → `program/end` + outer `tool/result` → `block/completed` → next step or final-text `turn/end(complete)` (plus basic Stop settlement).
- **Walking-skeleton test (`walking_skeleton.rs`):** Drive strict mock server → `run_code` → `fs.edit` + approval-gated `shell.exec` → `events.jsonl` assertion → close & reopen replay verification.

**Wave 1 Contract Check (Orchestrator):** Verify walking skeleton passes end-to-end; refine any provisional M1 `ProjectedHistory` / `HistoryItem` ergonomics discovered right now before building compaction!

---

## Wave 2 — Compaction + Recall Vertical Proof & Compaction Engine (Parallel · 2 Subagents)

**Goal:** Prove the hardest SelfCompact loop (`compact → miss detail → context.recall → continue → re-compact/merge`) early while building the full compaction engine.

### Subagent M4-W2A: `context.compact` Validator, Atomic Applicator & Recall-Loop Proof
- **Write scope:** `crates/harutal-agent/src/{compaction/validate.rs, compaction/apply.rs, tools/context_compact.rs}` + `crates/harutal-agent/tests/compaction_recall_proof.rs`
- **Implement:**
  - Full pre-transaction validation (all rejections precede `compaction/start`, append nothing, reset no chain, never satisfy enforcement):
    - Require `ranges` and/or `drop_images_before`; well-formed `from <= to`; reject unknown/uncompleted endpoints (`> max completed block_id`, never clamped, never in-flight step); allow **separated non-overlapping ranges**; reject overlapping ranges, empty selections, partial summary overlap (naming conflicting summary & start/after guidance), and spans crossing protected messages.
    - Reject zero-effect `drop_tool_results`-only ranges & zero-effect batches with `ToolError(NOOP_COMPACTION)`; allow combined `drop_tool_results + remove_block` when removal changes history.
    - **Head absorption (`remove_block` only):** iff `from == "b0"` (selecting first compactable unit — live `b0` or leading `[summary b0–bN]`); extend backward strictly over leading non-active `user/message`s and `runtime/reset`s (stopping at protected message; **never** silently swallowing an unselected live summary).
    - **Shrink check (exact projected Unicode characters):** new summary `chars` `<= max_summary_chars` (`128,000`) AND strictly `<` current projected `chars` of everything removed (blocks + subsumed summaries + folded user/reset — or any non-empty summary `<= max_summary_chars` when the span shadows images).
    - `drop_images_before`: parsed immediately into typed `ImageDropCutoff` (`BeforeBlock(BlockId)` — any completed block id, even if later removed, using immutable `first_seq` — or `BeforeActive` resolving to active user message seq); reject zero-match/unknown/protected.
  - Atomic commit: `compaction/start(model_blocks)` → `compaction/prune` / `compaction/summary` (`block_range`, `anchor_seq`, `shadowed_seqs` including subsumed summaries' own `seq`, `anchor_seq`, and transitive closure, exact `chars: u64`) → `compaction/end(ok)`.
  - Post-commit: if first compactable unit (`b0`) replaced, call `refresh_instructions_if_changed`; invalidate cached `last_input_tokens` to `None` (pending next provider response); flag stateful chain reset; return updated `context.stats`.
- **Early vertical proof (`compaction_recall_proof.rs`):** End-to-end mock-server run: multi-step coding work → `context.compact(remove_block b0..b4)` → model needs exact line from `b1` → `context.recall(block_id="b1")` → continues task → merges `[summary b0–b4] + b5..b9` → asserts `events.jsonl` & strict mock server HTTP 200 throughout.

### Subagent M4-W2B: Reminders, Option A Enforcement & Complete Compaction
- **Write scope:** `crates/harutal-agent/src/compaction/{reminders.rs, complete.rs}`
- **Implement:**
  - **Reminders (`compaction/reminder`, log-only audit):** soft (`0.40 E`), hard (`0.50 E`), enforced (`0.60 E`) triggered solely from exact provider-reported `last_input_tokens: Option<u64>`, recording exact `input_tokens`, `compactable` (nullable `from`/`to`, exact `chars`), `summaries: { count, chars }`, `images`, rubric. Stateless tail reminder while due; stateful transition-only reminders (highest tier once if skipped, or first request of a new chain while due).
  - **Enforcement (Option A):** never withhold completed output; satisfied only by committed `compaction/end(ok)` with effect; missing/rejected/no-op logs audit-only `compaction/violation { step_id, reason }` + one enforced tail notice; 2nd consecutive non-final failing step triggers Complete Compaction; final-text answer ends turn cleanly.
  - **Complete compaction (`threshold`, `overflow`, `manual_complete` including idle):**
    - Exact character-based retain budget (always >= newest complete block; summaries indivisible): `threshold` and `overflow` both retain newest units up to `retain_ratio * current_compactable_and_summary_chars`; `manual_complete` keeps newest complete block only (+ protected current prompt).
    - Split prefix around protected current user message (active prompt, or latest user prompt while idle); fixed 7-section template; image text placeholders only; wire `max_output_tokens` uses `output_limit_tokens` clamped to model `max_output_tokens`, while `max_summary_chars` (`128,000`) caps returned summary text; strict exact-char shrink check; Stop-cancellable; invalidate `last_input_tokens` to `None`; post-commit `AGENTS.md` refresh if `b0` covered.
- **Unit/slice tests:** Stateless vs stateful transition-only reminders, Option A 2-step escalation + final-text exception, post-compaction `last_input_tokens = None` invalidation, exact char-based retain budgets (including overflow with overestimated `W` and idle Full).

**Wave 2 Sync & Wiring (Orchestrator / 1 Subagent):** Wire `compaction/` + full Stop settlement (`CANCELLED` across all waits including multi-outer-call & compaction) + overflow single retry + stateful `chain_expired` single full-history retry + `max_steps_per_turn` into `actor.rs` and `turn_loop.rs`. Run `walking_skeleton` + `compaction_recall_proof`.

---

## Wave 3 — Full Behavioral Compaction Matrix (`A1–E5`) & Adversarial Audit (Parallel · 3 Subagents + Reviewer)

All behavioral tests drive the **real** `SessionStore`, `SessionActor`, `MontyWorker`, `HttpLlmClient`, and strict loopback mock server, asserting directly on `events.jsonl` and captured requests per [compaction-behavioral-tests.md](../design/compaction-behavioral-tests.md).

### Subagent M4-W3A: Behavioral Suites A & B (`A1–A9`, `B1–B5`)
- **Write scope:** `crates/harutal-agent/tests/behavioral_spans_and_summaries.rs`
- **Implement:** **A1–A9** (including **A3(a/b/c)** non-swallowing after leading summary + explicit `from == "b0"` absorption, **A8** overflow with overestimated `W`, **A9** `AGENTS.md` pinning + head refresh + deletion) and **B1–B5** (including `B5` intersecting summaries, `last_input_tokens: null` post-compaction & nullable `compactable.from`/`to`).

### Subagent M4-W3B: Behavioral Suites C & D (`C1–C6`, `D1–D5`)
- **Write scope:** `crates/harutal-agent/tests/behavioral_recovery_and_enforcement.rs`
- **Implement:** **C1–C6** (including **C4** real child-process `SIGKILL`, **C5(a/b/c)** atomic step-output commit & dropped `ProviderItem`s on recovered blocks, **C6** mid-compaction crash) and **D1–D5** (including **D3** exact-char shrink check + `last_input_tokens` invalidation and **D5** idle Full).

### Subagent M4-W3C: Behavioral Suite E (`E1–E5`) & Stateful Responses E2E
- **Write scope:** `crates/harutal-agent/tests/behavioral_wire_and_tools.rs`
- **Implement:** **E1–E5** (including **E4** multimodal & consecutive-user coalescing + strict 400 checks on both Chat & Responses, **E5** `.gitignore` + dotfiles + `NOT_TEXT`), plus full stateful Responses continuation/reset/transition-only-reminder/chain-expiry behavioral tests.

### Wave 3 Adversarial Review & Exit Gate (Serial · Reviewer Subagent)
- **M4-Reviewer (read-only):** Verify 100% of **A1–A9, B1–B5, C1–C6, D1–D5, E1–E5** are real behavioral tests against `events.jsonl` + strict mock server (zero projection shortcuts), audit Single Semantic Owner boundaries, and check [ADR 0024–0028](../adr/0028-compaction-spans-summary-recompaction-and-recovery.md).
- **Exit gate:** `cargo fmt --all --check`, `cargo clippy --workspace --all-targets -- -D warnings`, `cargo test --workspace`, `cargo deny check --all-features` → commit & push.
