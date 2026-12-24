# Milestone 1 — Core, Store, Config, and Instructions

- **Goal:** Typed domain foundations and durable local state with zero GUI, LLM HTTP, or Monty runtime dependencies ([roadmap.md](../roadmap.md#L5-L15)). Follow the shared rules and Single Semantic Owner Map in [docs/plans/README.md](README.md).
- **Hard vs. provisional scope in M1:** Freeze **hard contracts** (IDs, `events.jsonl` envelope & gap-free append-only authority, `session.lock`, atomic `blobs/<sha256>`, secret-free config/credentials, crash-prefix invariant). Implement and test `HistoryItem`, `ProjectedHistory`, `UiProjection`, and trait signatures so M1's deterministic replay gate passes, while treating those internal Rust handoff shapes as **provisional** (open to ergonomic refinement during M2/M4 without ADR churn unless user-visible behavior changes).
- **Crates:** `harutal-core`, `harutal-store`, `harutal-config`.
- **Owning specs & diagrams:** [architecture.md](../architecture.md), [sessions.md](../design/sessions.md), [skills-and-config.md](../design/skills-and-config.md), [security.md](../design/security.md), [glossary.md](../glossary.md), [core-types-and-events.puml](../design/diagrams/core-types-and-events.puml), [core-traits-and-contracts.puml](../design/diagrams/core-traits-and-contracts.puml), [store-projection-and-compaction.puml](../design/diagrams/store-projection-and-compaction.puml), [ADR 0017](../adr/0017-v1-bootstrap-scope.md), [ADR 0018](../adr/0018-v1-image-input.md), [ADR 0021](../adr/0021-credential-fallback.md), [ADR 0024](../adr/0024-block-aware-selfcompact.md)–[ADR 0028](../adr/0028-compaction-spans-summary-recompaction-and-recovery.md).

---

## Wave 0 — Dependency Spike & Crate Scaffolding (Serial · 1 Agent / Orchestrator)

**Why serial:** Locks workspace `Cargo.toml` dependencies, `deny.toml` compliance, and `harutal-core` module layout so all M1 subagents compile in parallel with zero lockfile conflicts.

- **Tasks:**
  1. Spike Linux `keyring` crate backend (prefer `sync-secret-service` + `crypto-rust` to avoid OpenSSL C build deps) and confirm `cargo deny check --all-features` passes for all M1 crates:
     - `harutal-core`: `serde`, `serde_json`, `uuid` (v7 + serde), `chrono` (serde), `thiserror`.
     - `harutal-store`: `harutal-core`, `serde`, `serde_json`, `sha2`, `hex`, `fs2` (or `rustix`/`libc` flock), `tempfile` (dev/atomic writes), `chrono`.
     - `harutal-config`: `harutal-core`, `serde`, `toml`, `toml_edit`, `keyring`, `thiserror`, `zeroize` (or secrecy wrapper).
  2. Add shared deps to root `Cargo.toml` and crate `Cargo.toml`s; verify `cargo check --workspace` and `cargo deny check --all-features`.
  3. Create empty module files and `lib.rs` `pub mod` declarations in `harutal-core`, `harutal-store`, and `harutal-config` matching [v1-workspace-modules.puml](../design/diagrams/v1-workspace-modules.puml).

**Done condition:** Empty module tree compiles cleanly and `cargo deny check --all-features` is green.

---

## Wave 1 — `harutal-core` Foundation (Parallel · 3 Subagents)

All three subagents write disjoint modules inside `crates/harutal-core/src/`.

### Subagent M1-W1A: IDs, Content, ProviderItems & Errors
- **Write scope:** `crates/harutal-core/src/{ids.rs, content.rs, error.rs}`
- **Implement:**
  - Strongly-typed newtypes: `SessionId(Uuid)` (UUIDv7 generator + serde), `Seq(u64)` (1-based non-zero validation, `Ord`), `BlockId(u64)` (displays/parses strictly `"b1"`, `"b2"`, …; rejects `"b0"`, `"b-1"`, `"b01"`, non-digits; numeric `Ord`), `BlockRange { from, to }` (`from <= to`, `contains`, `contains_range`, `intersects`), plus `TurnId`, `StepId`, `RequestId`, `CallId`, `ApprovalId`, `CompactionId`, `ChainId`.
  - `ContentBlock` tagged union (`Text`, `Reasoning`, `Image(ImageRef)`, `ToolCall`, `ToolResult`, `Summary`), `ImageMediaType` (`Png`, `Jpeg`, `Webp` with MIME strings).
  - `OriginIdentity { provider, base_url, model, api, prompt_sha256, sdk_sha256 }` and `ProviderItem { origin, item: serde_json::Value }`.
  - `ToolError { code: ToolErrorCode, message, details }` covering every v1 error code (`NOOP_COMPACTION`, `UNKNOWN_BLOCK`, `NOT_TEXT`, `CAPABILITY_UNSUPPORTED`, `PERMISSION_DENIED`, `APPROVAL_DENIED`, `TOOL_CALL_LIMIT`, `IMAGE_*`, `CANCELLED`, `INTERRUPTED`, etc.) and `CoreError`.
- **Unit tests:** `BlockId`/`BlockRange` parsing/ordering/intersection edge cases; serde round-trips for every `ContentBlock` and `ToolError`.

### Subagent M1-W1B: Full v1 Session Event Schema
- **Write scope:** `crates/harutal-core/src/events.rs`
- **Implement:**
  - `SessionHeader` (`kind: "header"`, `format: 1`, `session_id`, `created_at`, `workspace`, `app_version`).
  - `EventEnvelope` (`kind: "event"`, `seq`, `ts` UTC RFC3339 ms, `type`, `data`).
  - Every v1 `SessionEvent` variant matching [sessions.md](../design/sessions.md#L55-L115) and [core-types-and-events.puml](../design/diagrams/core-types-and-events.puml), including:
    - `SystemMessage`, `InstructionsSnapshot { sha256, files, content }`, `TurnStart`, `TurnEnd(TurnEndReason)`, `UserMessage`, `AssistantMessage`
    - `RequestHeader`, `RequestAttempt`, `RequestRetry`, `RequestFailed`, `Usage`, `ResponseChain`, `ResponseChainReset(ChainResetReason)`
    - `ToolCall(ToolSource)`, `ToolResult`, `ProgramStart`, `ProgramOutput`, `ProgramEnd`, `RuntimeReset(ResetReason)`, `BlockCompleted`, `ApprovalRequested`, `ApprovalDecided`
    - `CompactionReminder` (with `compactable: { from?, to?, count, tokens, tool_results }` and `summaries: { count, tokens }`), `CompactionStart`, `CompactionPrune`, `CompactionSummary` (required `block_range`, `anchor_seq`, `shadowed_seqs`, frozen `tokens`), `CompactionViolation`, `CompactionEnd`
    - `Error`, `Warning`, and forward-compatible `Unknown { event_type, data }` preserving unknown event types and extra unknown fields.
- **Unit tests:** Golden JSON serialization/deserialization fixtures for every variant, forward-compat unknown event type & unknown field preservation, strict rejection of missing required `block_range` on `CompactionSummary`.

### Subagent M1-W1C: Contracts, Capabilities, Compaction Budget & Trait Seams
- **Write scope:** `crates/harutal-core/src/{tools.rs, policy.rs, llm.rs, compaction.rs, traits.rs}`
- **Implement:**
  - `ToolDescriptor`, `ParamSpec`, `FieldSpec`, `ValueType` (typed Python-friendly schema IR — no `JsonSchema` crate needed in v1), `ToolAnnotations`, `PermissionMode`, `PolicyDecision`, `ApprovalPrompt`, `ApprovalDecision`, `SessionGrantKey { tool, canonical_args }`.
  - `ApiProtocol` (`Responses` default, `ChatCompletions`), `ResponseState` (`Stateless` default, `Stateful`), `Provenance` (`Default`, `Discovered`, `User`), `Resolved<T>`, `ModelRef`, `ModelCapabilities` (fallbacks: `context_window = 1_000_000`, `max_output_tokens = 128_000`, `tool_calling = true`, `image_input = false`, `reasoning = off`), `GenerateRequest`, `HistoryItem` (`ProjectInstructions`, `User`, `Assistant`, `ToolResult`, `CompactedSummary`, `RuntimeNotice`), `StreamEvent`, `FinishReason`, `ProviderError` / `ProviderErrorKind`.
  - `CompactionPolicy` (defaults: `0.40/0.50/0.60/0.80`, `retain_ratio = 0.20`, `safety_margin_tokens = 2048`, `max_summary_tokens = 32768`, `output_limit_tokens = 128000`), ratio ordering validation, `effective_input_budget(w, o)` with sub-1M and `O >= W - B` warning classification, `CompactionTier`, `CompactableUnit`, `ContextStats` (nullable `compactable.from`/`to` when `count == 0`, intersecting `range.summaries`).
  - Deterministic pre-usage token estimator helper (`estimate_text_tokens`, `estimate_history_tokens` with `image_token_estimate` default `1024`) in `compaction.rs`.
  - Clean cross-crate trait definitions (`traits.rs`) matching [core-traits-and-contracts.puml](../design/diagrams/core-traits-and-contracts.puml).
- **Unit tests:** Budget arithmetic on 1M (`E = 869,952`, tiers ~348k/435k/522k/696k), sub-1M clamping/warnings, `O >= W - B` warning, ratio ordering validation, deterministic token estimator.

**Wave 1 Sync Point (Orchestrator):** Export modules in `crates/harutal-core/src/lib.rs`, run `cargo test -p harutal-core`.

---

## Wave 2 — `harutal-store` & `harutal-config` (Parallel · 5 Subagents)

Once `harutal-core` compiles and passes tests, launch all 5 subagents concurrently across disjoint files!

### Subagent M1-W2A: `harutal-store` JSONL Log, Locking & Image Blob Store
- **Write scope:** `crates/harutal-store/src/{fs.rs, jsonl.rs, lock.rs, blobs.rs}`
- **Implement:**
  - `SessionDir` layout under `$XDG_DATA_HOME/harutal/sessions/<session-id>/` (`events.jsonl`, `session.lock`, `blobs/<sha256>`).
  - `JsonlLog`: header validation (`format == 1`; newer format opens read-only), single-write + flush atomic batch append (`append_batch` so `[AssistantMessage, ToolCall...]` commits in one write!), gap-free `seq` verification (`1, 2, ...`), longest valid prefix scan (malformed trailing line recoverable; malformed mid-log line before a later valid event is a hard error!).
  - `SessionLock`: advisory single-writer lock file (`pid` + `host`); second instance detects lock and opens read-only or refuses writes.
  - `BlobStore`: validate PNG/JPEG/WebP magic bytes + dimensions + `<= 40,000,000` pixels + size limits, SHA-256 hash, dedupe existing blob, atomic write (`temp` + `fsync` + `rename` + dir `fsync`), verified read (missing/corrupt blob returns typed `IMAGE_MISSING`/`IMAGE_INVALID`, never silently skipped).
- **Tests:** Atomic batch append, gap detection, malformed trailing line vs corrupt mid-log line, single-writer lock contention + read-only viewer, PNG/JPEG/WebP magic-byte/dimension/pixel/limit validation, dedupe, corrupt-blob detection, no base64 in `events.jsonl`.

### Subagent M1-W2B: `harutal-store` Crash Recovery & Deterministic Projections
- **Write scope:** `crates/harutal-store/src/{recovery.rs, projection.rs}`
- **Implement:**
  - `RecoveryScanner` + `RecoveryPlan` (writer-only, append-only, idempotent on repeated opens; read-only viewer inspects without writing):
    - Unclosed `compaction/start` → append `compaction/end { status: "failed", error }`.
    - Every unmatched outer `tool/call` (`source == Model`) → append `tool/result { is_error: true, error_code: "INTERRUPTED", ... }` (never touch nested `source == Program` calls).
    - Persisted step with `assistant/message` or outer `tool/call` missing `block/completed` → append `block/completed`.
    - Open turn without `turn/end` → append `turn/end { reason: "interrupted" }`.
    - Prior program state since last reset → append `runtime/reset { reason: "app_restart" }`.
  - `ProjectionEngine::derive_model_history`:
    - Filter compaction transactions strictly to `compaction/end { status: "ok" }` (ignore partial/failed/cancelled).
    - Process committed `compaction/summary` events in **chronological `event.seq` order** (`ActiveCompactionMap`): newer summary shadows its `shadowed_seqs` (including subsumed summaries' own `seq`, `anchor_seq`, and transitive closure) and supersedes earlier summaries even when sharing `anchor_seq`.
    - Apply `compaction/prune` (`tool-results-dropped` placeholder naming `block_id`, `call_id`, `seq`, `context.recall`; `images-dropped` placeholder).
    - Emit newest `system/message` (not in history), newest non-empty `instructions/snapshot` as `HistoryItem::ProjectInstructions` (never shadowed), non-shadowed `user/message`s, `assistant/message`s (omitting empty content-less/call-less crash-recovered messages; block-scoped `ProviderItem` filtering by `OriginIdentity` + untouched block + non-recovered block), outer `tool/call`+`tool/result` (64 KiB head+tail truncation BEFORE frozen `[block bN ...]` footer on the **last** outer result only), live summaries with frozen `[summary bI–bJ · ~tok]` tag, non-shadowed `runtime/reset` notices; skip log-only `compaction/reminder` and `compaction/violation`.
    - Derive ordered `compactable_units` (partition of `b1..bK`), `live_blocks`, `live_summaries`, current projected tokens (not frozen!), `chain_tip`, and `chain_reset_needed`.
  - `ProjectionEngine::derive_ui_state` + sidebar session summary reader (line-1 header + tail scan).
- **Tests:** Replay determinism, chronological summary supersession sharing `anchor_seq`, unclosed compaction ignored & failed on recovery, idempotent recovery across all crash windows (unmatched `tool/call`, missing `block/completed`, open turn, unclosed compaction, read-only non-mutation), footer-after-64-KiB-truncation, multi-outer-call last-only footer, block-scoped `ProviderItem` preservation across earlier-block compaction and drop on altered/recovered/origin-changed blocks, `instructions/snapshot` replacement without historical replay.

### Subagent M1-W2C: `harutal-config` XDG Roots, Schema, Provenance & `toml_edit` Store
- **Write scope:** `crates/harutal-config/src/{xdg.rs, schema.rs, store.rs}`
- **Implement:**
  - Linux XDG resolution (`XDG_CONFIG_HOME`, `XDG_DATA_HOME`, `XDG_STATE_HOME`, `XDG_CACHE_HOME`): absolute paths only; unset/empty/relative fall back to `~/.config`, `~/.local/share`, `~/.local/state`, `~/.cache`; no `--home`/`HARUTAL_HOME`.
  - Typed `ConfigV1` (`version = 1`, `[agent]`, `[permissions]`, `[compaction]`, `[limits]`, `[providers.<name>]`, `[providers.<name>.models.<id>]`) matching [skills-and-config.md](../design/skills-and-config.md#L45-L115), including `output_limit_tokens = 128000`, `max_summary_tokens = 32768`, `context_window` fallback `1_000_000`, `max_output_tokens` fallback `128_000`, `response_state = "stateless"` default (`stateful` rejected if `api != responses`), `tool_calling = false` rejected.
  - Field-level metadata schema (`SettingSpec` with type, default, help text, validation rules) for M5's schema-driven GUI, plus provenance resolution (`default < discovered < user`; "reset to default" removes the user key).
  - Atomic `toml_edit` writes (temp + fsync + rename + dir fsync) preserving comments, ordering, and unknown keys (surfacing unknown keys as diagnostics; newer `version > 1` opens read-only with typed error).
- **Tests:** XDG absolute/relative/empty fallback, comment & unknown-key round-trip preservation, version > 1 read-only error, invalid ratios / `stateful` on Chat / `tool_calling = false` validation rejections, capability precedence (`default < discovered < user`) and reset-to-default removal, atomic failure leaves original intact.

### Subagent M1-W2D: `harutal-config` Credentials & Fallback Store
- **Write scope:** `crates/harutal-config/src/credentials.rs`
- **Implement:**
  - `CredentialRef::parse`: `credential:<name>` or explicit `env:<VAR>` only (never ambient env fallback).
  - Resolution & latest-write-wins ([ADR 0021](../adr/0021-credential-fallback.md), [ADR 0027](../adr/0027-compaction-stateful-shell-credentials-corrections.md)):
    - If a valid fallback entry exists in `$XDG_DATA_HOME/harutal/credentials.toml`, it represents the latest explicit save and takes precedence over a potentially stale keychain entry until a later successful keychain save removes it.
    - Otherwise query OS keychain (`service = "harutal"`, `account = <name>`).
    - Missing in both stores → typed error (never silent fallback to env).
  - Save: try OS keychain first; on success, delete any same-name fallback entry (report cleanup failure as warning/error and retry next save). If keychain unavailable/unsupported/fails, write fallback `credentials.toml` atomically using temp file created with `OpenOptionsExt::mode(0o600)` and `O_CREAT | O_EXCL` (`create_new(true)`), `fsync`, `rename`, dir `fsync`.
  - Security checks on fallback file: reject symlinks (`O_NOFOLLOW` / `symlink_metadata`) and reject any mode with group/other bits (`mode & 0o077 != 0`).
  - Masked write-only preview (`configured`, `source: Keychain | File | Env`, `last_4`, `len`), zeroize secrets on drop, injectable mock `KeychainBackend` trait for deterministic testing.
- **Tests:** Keychain preferred, fallback when keychain unavailable, latest-write-wins (fallback overrides stale keychain until keychain save succeeds), keychain save cleans fallback + surfaces cleanup failure, temp file created `0600`-at-open, symlink rejection, `0644`/`0640` rejection, missing-in-both typed error, explicit `env:VAR` only, write-only mask never exposes secret.

### Subagent M1-W2E: `harutal-config` `AGENTS.md` Chain Loader
- **Write scope:** `crates/harutal-config/src/agents_md.rs`
- **Implement:**
  - Load in exact order: `$XDG_CONFIG_HOME/harutal/AGENTS.md` (if present), then `AGENTS.md` from workspace root down to cwd (v1: workspace root), plus sibling `AGENTS.local.md` beside project `AGENTS.md` (never read `CLAUDE.md`, `.cursorrules`, `.agents/`).
  - Enforce 64 KiB total cap with 4,096-byte per-file floor, truncating only at UTF-8 line boundaries with a visible warning naming the truncated file.
  - Validate strict UTF-8 (invalid UTF-8 produces a warning and skips that file).
  - Return deterministic rendered text, `files: Vec<PathBuf>`, warnings, and SHA-256 digest (`InstructionsSnapshotData`) ready for `instructions/snapshot`.
- **Tests:** Chain ordering, local overlay, missing files OK, 64 KiB cap + line-boundary truncation + warning, invalid UTF-8 skipped with warning, deterministic SHA-256 changes on edit/add/delete, `CLAUDE.md` ignored.

---

## Wave 3 — Integration, Adversarial Review & Gate (Serial · 2 Subagents)

1. **M1-Integrator:** Wire `lib.rs` exports in `harutal-store` and `harutal-config`, write cross-crate integration test (`config + AGENTS.md + store session log + image blobs + crash recovery + projection replay`), fix any warnings/lints.
2. **M1-Reviewer (read-only):** Verify against [sessions.md](../design/sessions.md), [skills-and-config.md](../design/skills-and-config.md), [security.md](../design/security.md), and [ADR 0021/0027/0028](../adr/0028-compaction-spans-summary-recompaction-and-recovery.md): no secret leakage, no `chmod`-after-create race, no base64 in events, deterministic replay, strictly acyclic crate deps.
3. **Exit gate:** `cargo fmt --all --check`, `cargo clippy --workspace --all-targets -- -D warnings`, `cargo test --workspace`, `cargo deny check --all-features` → commit & push.
