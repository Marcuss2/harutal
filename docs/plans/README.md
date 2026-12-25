# Harutal v1 — Multi-Agent Implementation Plans (Milestones 1–6)

Orchestrator-ready implementation plans for building Harutal v1 from the empty crate scaffolds to v1 exit criteria. Every milestone balances **parallel subagent throughput** with **early vertical feedback** (test harnesses first, early walking skeleton, early live-provider certification, early compaction+recall proof).

## Milestone index

| Milestone | Crates touched | Plan | Prerequisite |
|---|---|---|---|
| **M1 — Core, store, config, instructions** | `harutal-core`, `harutal-store`, `harutal-config` | [milestone-1-core-store-config.md](milestone-1-core-store-config.md) | None |
| **M2 — LLM wire layer** | `harutal-llm` (+ reusable strict mock OpenAI server + opt-in live DeepSeek fixture capture) | [milestone-2-llm-layer.md](milestone-2-llm-layer.md) | M1 merged & green |
| **M3 — Runtime, tools, permissions** | `harutal-runtime`, `harutal-agent` (tools/policy/redactor) | [milestone-3-runtime-tools-permissions.md](milestone-3-runtime-tools-permissions.md) | M1 merged & green *(can run concurrently with M2!)* |
| **M4 — Agent loop & compaction** | `harutal-agent` (walking skeleton → compaction+recall proof → enforcement/complete → A1–E5 suite) | [milestone-4-agent-loop-and-compaction.md](milestone-4-agent-loop-and-compaction.md) | M2 + M3 merged & green |
| **M5 — Minimal desktop GUI** | `harutal-app`, `.github/workflows/ci.yml` | [milestone-5-minimal-gui.md](milestone-5-minimal-gui.md) | M4 merged & green *(thin shell can connect to M4's walking skeleton early if desired)* |
| **M6 — Dogfood & v1 hardening** | All 7 v1 crates | [milestone-6-dogfood-and-hardening.md](milestone-6-dogfood-and-hardening.md) | M5 merged & green |

> **Parallelism across milestones:** **M2 (`harutal-llm`)** and **M3 (`harutal-runtime` + `harutal-agent` tools/policy)** depend only on **M1** and touch disjoint crates — run them concurrently once M1 passes its gate.

---

## Single Semantic Owner Map (Prevent Cross-Crate Drift)

Disjoint file paths prevent git merge conflicts, not semantic drift or double-implementation. Every cross-cutting invariant has **one authoritative owner**:

| Cross-cutting responsibility | Single semantic owner | Consumers (must NOT re-implement) |
|---|---|---|
| **64 KiB (1/3 head + 2/3 tail, UTF-8 line-bounded) truncation + bare `[block bN]` footer (last outer result only)** | `harutal-store::projection` | `harutal-llm::wire_mapper` appends `<harutal-runtime>` suffix *after* the already-truncated/footered text; never re-truncates or recomputes footers |
| **Native wire role mapping, multimodal & consecutive-user coalescing, `parallel_tool_calls: false`** | `harutal-llm::wire_mapper` | `harutal-store::projection` emits canonical `HistoryItem`s; never hardcodes Chat/Responses JSON shapes |
| **Block-scoped `ProviderItem` filtering (origin + untouched + non-recovered block)** | `harutal-store::projection` (given current `OriginIdentity`) | `harutal-llm` serializes filtered items in order (and checks DeepSeek required `reasoning_content` before HTTP) |
| **Wire `function_call` reconstruction from committed `tool/call` events** | `harutal-llm::wire_mapper` | `harutal-llm::responses` stores only non-tool-call opaque items in `provider_items` |
| **Crash recovery (`INTERRUPTED`, missing `block/completed`, failed unclosed compaction, `turn/end`, `app_restart`)** | `harutal-store::recovery` (writer open only) | `harutal-agent` never writes startup recovery logic; read-only viewers never mutate logs |
| **Stateful chain validity (`chain_tip` & `chain_reset_needed`)** | `harutal-store::projection` derives from log; `harutal-agent::actor` emits `response/chain` / `response/chain-reset` | `harutal-llm::responses` only returns `response_id` on `response.completed` and classifies expiry errors |
| **Exact `u64` provider usage, budget/tier thresholds & projected char counts** | `harutal-core::compaction` (budget/tier formulas) + `harutal-store::projection` (`last_input_tokens: Option<u64>`, invalidated on compaction, + exact projected chars) | `harutal-agent::compaction` and `harutal-app::context_meter` read the single projection; zero approximate token estimators anywhere |
| **`AGENTS.md` loading, pinning, and post-commit head-replacement refresh** | `harutal-config::agents_md` (load/cap/hash) + `harutal-agent::prompt` (pin & refresh after `compaction/end(ok)` covering `b0`) | `harutal-store::projection` simply emits the newest `instructions/snapshot` as `HistoryItem::ProjectInstructions` |
| **Secret redaction** | `harutal-agent::redactor` (shared redaction pass) + `harutal-llm::error` (error sanitizer using resolved secret set) | No tool, event append, or view model may bypass redaction |
| **Policy evaluation, path canonicalization & exact-call session grants** | `harutal-agent::policy` | `harutal-runtime` never enforces permissions; `harutal-app` only renders host `ApprovalPrompt` |

---

## Hard vs. Provisional Contracts

- **Hard contracts (frozen from M1 — never drift without an ADR):**
  - `LogRecord` (`#[serde(tag = "kind")]`: `Header(SessionHeader)` | `Event(EventEnvelope)`) with 0-based gap-free `seq: u64`, UTC `jiff::Timestamp`, and append-only log authority
  - Strongly-typed IDs (`newtype-uuid` UUIDv7 host IDs, `nutype` non-empty IDs & `Ratio`, `Sha256Digest` via `sha2 + const-hex`, 0-based `Seq`/`BlockId`, `BlockRange`, `u64`/`NonZeroU64` token counts), `session.lock`, atomic content-addressed `blobs/<sha256>` via `SessionDir::blob_path`
  - Secret-free config/logs/events (`secrecy::SecretString`), `0600`-at-open credential fallback + latest-write-wins, path containment, exact-call session grants
  - Protected-event boundaries (system prompt, in-flight step, protected current user message), `from == "b0"` head absorption, Stop settlement, ok-only compaction transaction commit
- **Provisional internal contracts (implemented & tested in M1, expected to refine cleanly as M2–M4 exercise them without ADR churn unless user-visible behavior changes):**
  - Internal Rust handoff structs (`HistoryItem` variant fields, `ProjectedHistory` helper indices, `UiProjection` view-model structs)
  - Lazy exact per-block `measured_tokens: Option<u64>` delta derivation ergonomics
  - Internal trait method signatures (`SessionStore`, `LlmClient`, `CodeRuntime`, `BindingHost`, `ToolExecutor`)

---

## Orchestrator Playbook

### 1. Non-negotiable rules (referenced by every subagent — do not duplicate verbatim in every brief)
- **V1 scope only ([ADR 0017](../adr/0017-v1-bootstrap-scope.md)):** Never add or depend on `harutal-skills`, `harutal-mcp`, `harutal-memory`, or `harutal-web`. No post-v1 features.
- **Strictly acyclic deps ([architecture.md](../architecture.md)):** `harutal-core ← {harutal-config, harutal-store, harutal-llm, harutal-runtime} ← harutal-agent ← harutal-app`.
- **Single-writer file ownership:** Never edit outside your assigned write scope. Only the orchestrator (Wave 0 / Integration Wave) modifies workspace/crate `Cargo.toml`, `deny.toml`, or top-level `lib.rs` exports.
- **Stop on spec conflict:** If a real crate API (`monty-pool`, `keyring`, `eframe`) or live provider behavior conflicts with a spec detail, stop and report the exact conflict to the orchestrator before improvising.
- **Offline deterministic CI:** All default `cargo test --workspace` tests run offline against loopback mock HTTP servers, recorded SSE fixtures, and temp XDG/workspace roots. Live-provider smoke tests are strictly `#[ignore]` and opt-in via env vars.
- **Canonical vocabulary:** Follow [docs/glossary.md](../glossary.md) and [docs/design/diagrams/README.md](../design/diagrams/README.md).

### 2. Standard wave cadence
1. **Wave 0 — Spike, Test Harness & Contract Freeze (Serial):** Resolve external crate APIs/licenses, lock `Cargo.toml`, scaffold modules, and land the milestone's **test harness / mock infrastructure first** before Wave 1 begins.
2. **Waves 1..K — Parallel Implementation + Wave-Boundary Contract Check:** Subagents write disjoint modules and test directly against Wave 0's harness. At the end of **every** wave (not just end of milestone), run a brief cross-wave contract check verifying the Single Semantic Owner boundaries before launching the next wave.
3. **Final Wave — Integration, Behavioral Matrix & Adversarial Review:** Wire exports, run full behavioral suites, run an independent read-only **Spec & Security Reviewer** subagent against the owning ADRs/specs/behavioral test matrix.
4. **Milestone Exit Gate:**
   ```bash
   mise run check
   # Equivalent individual commands:
   # cargo fmt --all --check
   # cargo clippy --workspace --all-targets -- -D warnings
   # cargo test --workspace
   # RUSTDOCFLAGS="-D warnings" cargo doc --workspace --no-deps
   # cargo deny --all-features check
   # cargo machete crates
   ```
   Commit to `main` and push to `origin` per [AGENTS.md](../../AGENTS.md).

### 3. Subagent brief template
Pass: (1) Role & Wave ID, (2) Required reading (owning ADR, design spec, diagram, `docs/plans/README.md`, `docs/glossary.md`), (3) Exclusive write scope, (4) Semantic owner boundary from the table above, (5) Specific deliverables & edge cases from the milestone doc, (6) Verification commands (`cargo test -p ...` + `cargo clippy -p ... --all-targets -- -D warnings`), (7) Return summary (implemented files/types, test names + counts, any spec/API blocker).
