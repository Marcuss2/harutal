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
     - `harutal-core`: `serde`, `serde_json`, `serde_with` (`DurationMilliSeconds`), `uuid` (`v7` + `serde`), `newtype-uuid` (`v7` + `serde`), `nutype` (`serde`), `derive_more` (`display`, `from`, `as_ref`), `jiff` (`serde`), `url` (`serde`), `sha2`, `const-hex`, `secrecy` (`0.10`), `thiserror`.
     - `harutal-store`: `harutal-core`, `serde`, `serde_json`, `fs2` (or `rustix`/`libc` flock), `tempfile` (dev/atomic writes), `jiff` (reuses `Sha256Digest` from `harutal-core`).
     - `harutal-config`: `harutal-core`, `serde`, `toml`, `toml_edit`, `keyring`, `thiserror` (reuses `secrecy::SecretString` and `Sha256Digest` from `harutal-core`).
  2. Add shared deps to root `Cargo.toml` and crate `Cargo.toml`s; verify `cargo check --workspace` and `cargo deny check --all-features`.
  3. Create empty module files and `lib.rs` `pub mod` declarations in `harutal-core`, `harutal-store`, and `harutal-config` matching [v1-workspace-modules.puml](../design/diagrams/v1-workspace-modules.puml).

**Done condition:** Empty module tree compiles cleanly and `cargo deny check --all-features` is green.

---

## Wave 1 — `harutal-core` Foundation (Parallel · 3 Subagents)

All three subagents write disjoint modules inside `crates/harutal-core/src/`.

### Subagent M1-W1A: IDs, Content, ProviderItems & Errors
- **Write scope:** `crates/harutal-core/src/{ids.rs, content.rs, error.rs}`
- **Implement:**
  - Strongly-typed value/ID newtypes (zero bare `String` for IDs/digests/URLs/secrets): `Sha256Digest([u8; 32])` (`Copy`, backed by `sha2::Sha256` + `const-hex` with strict lowercase 64-char hex serde, path-safe), `Seq(u64)` (0-based `0, 1, 2, …`, gap-free monotonic), `BlockId(u64)` (0-based `"b0"`, `"b1"`, `"b2"`, …; rejects leading-zero duplicates like `"b01"` and non-digits), `BlockRange { from, to }` (`Copy`, `from <= to`), host-generated UUIDv7 `Copy` newtypes via `newtype-uuid` (`SessionId`, `TurnId`, `StepId`, `RequestId`, `ApprovalId`, `CompactionId`, `ChainId`), non-empty string newtypes via `#[nutype(validate(not_empty))]` (`CallId`, `ResponseId`, `ProviderId`, `ModelId`, `ToolName`, `ReasoningLevel`), normalized HTTP(S) `BaseUrl(url::Url)` (trailing slash stripped once), `derive_more` (`display`, `from`, `as_ref`) on custom domain wrappers, re-exported `secrecy::SecretString` (`SecretBox<str>`, zeroized on drop, `[REDACTED]` `Debug`, explicit `.expose_secret()`, no `Display`/`Serialize`), `jiff::Timestamp` for UTC RFC 3339 millisecond timestamps, and `std::time::Duration` serialized via `serde_with::DurationMilliSeconds` for `_ms` fields.
  - Narrow content types & values (no catch-all `ContentBlock` god-enum, and only two intentionally dynamic JSON sites in all of `harutal-core`: `OpaqueProviderPayload` and `SessionEvent::Unknown`): `UserContentPart` (`Text` | `Image(ImageRef)` with `Sha256Digest` + `NonZeroU64` bytes + `NonZeroU32` width/height), `AssistantPart` (`Text` | `Reasoning`), `ImageMediaType` (`Png`, `Jpeg`, `Webp`), and `ProgramValue` (`Bool | Int(i64) | Float(f64) | Str | List | Map(BTreeMap)` for Python return values, wrapped in `Option<ProgramValue>` so Python `None` is `None`).
  - `OriginIdentity { provider: ProviderId, base_url: BaseUrl, model: ModelId, api: ApiProtocol, prompt_sha256: Sha256Digest, sdk_sha256: Sha256Digest }` and `ProviderItem { origin, payload: OpaqueProviderPayload }`.
  - Domain-specific `thiserror::Error` enums (no flat 23-variant catch-all `ToolErrorCode` with untyped `Option<JsonValue>`!):
    - `CompactionError` (`Noop`, `UnknownBlock`, `InvalidRange`, `PartialSummaryOverlap { conflict: BlockRange }`, `ProtectedBoundary { protected_seq: Seq }`, `SummaryNotSmaller { summary_chars: u64, span_chars: u64 }`, `SummaryTooLarge { summary_chars: u64, limit: NonZeroU64 }`)
    - `ImageError` (`UnsupportedFormat`, `TooLarge`, `TooMany`, `MessageTooLarge`, `Invalid`, `MissingBlob { digest: Sha256Digest }`)
    - `ToolError` (`NotText { path, reason: NotTextReason }`, `PermissionDenied`, `ApprovalDenied`, `PathEscape`, `ToolCallLimit` with `is_catchable() == false`, `Cancelled`, `Interrupted`, `Validation`, `Io`, `Compaction(#[from] CompactionError)`) + `to_wire_record() -> ToolErrorRecord` for the Python/JSONL boundary
    - `SessionDiagnostic` (`Error(DiagnosticError)` | `Warning(DiagnosticWarning)`) and `CoreError`.
- **Unit tests:** `BlockId`/`BlockRange` parsing/ordering/intersection edge cases; serde round-trips for every `UserContentPart`, `AssistantPart`, `ProgramValue`, `CompactionError`, `ImageError`, and `ToolError`.

### Subagent M1-W1B: Full v1 Session Event Schema
- **Write scope:** `crates/harutal-core/src/events.rs`
- **Implement:**
  - `LogRecord` (`#[serde(tag = "kind", rename_all = "snake_case")]`: `Header(SessionHeader)` for line 1 | `Event(EventEnvelope)` for lines 2..N), eliminating raw string `kind` fields on the structs themselves.
  - `SessionHeader` (`format: 1`, `session_id`, `created_at`, `workspace`, `app_version`).
  - `EventEnvelope` (`seq`, `ts` UTC RFC3339 ms, `type`, `data`).
  - Every v1 `SessionEvent` variant matching [sessions.md](../design/sessions.md#L55-L115) and [core-types-and-events.puml](../design/diagrams/core-types-and-events.puml) with impossible states eliminated by enums:
    - `SystemMessage { text, sha256 }`, `InstructionsSnapshot { sha256, files, text }`, `TurnStart`, `TurnEnd(TurnEndReason)`, `UserMessage { turn_id, content: Vec<UserContentPart> }`, `AssistantMessage { turn_id, step_id, content: Vec<AssistantPart>, provider_items, finish_reason }`
    - `RequestHeader { ..., origin: OriginIdentity, protocol: RequestProtocol, ... }`, `RequestAttempt`, `RequestRetry`, `RequestFailed`, `Usage`, `ResponseChain`, `ResponseChainReset(ChainResetReason)`
    - `ToolCall { call_id, turn_id, step_id, payload: ToolCallPayload }` (`RunCode(RunCodeArgs)` | `HostTool { parent_call_id, call: HostToolCall }`), `ToolResult { call_id, outcome: ToolOutcome, duration }` (`Ok(ToolResultPayload)` | `Err(ToolError)`), `ProgramStart`, `ProgramOutput`, `ProgramEnd { call_id, outcome: ProgramOutcome, duration }` (`Ok { value: Option<ProgramValue> }` | ...), `RuntimeReset(ResetReason)`, `BlockCompleted { ..., tools: BTreeMap<ToolName, u32>, ... }`, `ApprovalRequested { ..., call: HostToolCall, grant_key: SessionGrantKey, ... }`, `ApprovalDecided`
    - `CompactionReminder` (with exact provider `input_tokens: u64`, `effective_input_tokens: u64`, `compactable.span: Option<BlockRange>`, `compactable.chars: u64`, and `summaries: { count, chars }`), `CompactionStart`, `CompactionPrune { compaction_id, target_seq, action: PruneAction }`, `CompactionSummary { ..., block_range, anchor_seq, shadowed_seqs, text, chars: u64, ... }`, `CompactionViolation`, `CompactionEnd { compaction_id, status: CompactionStatus }`
    - `Diagnostic(SessionDiagnostic)` (`Error(DiagnosticError)` | `Warning(DiagnosticWarning)`), and forward-compatible `Unknown { event_type, data }` preserving unknown event types and extra unknown fields.
- **Unit tests:** Golden JSON serialization/deserialization fixtures for every variant, forward-compat unknown event type & unknown field preservation, strict rejection of missing required `block_range` on `CompactionSummary`.

### Subagent M1-W1C: Contracts, Capabilities, Compaction Budget & Trait Seams
- **Write scope:** `crates/harutal-core/src/{tools.rs, policy.rs, llm.rs, compaction.rs, traits.rs}`
- **Implement:**
  - `ToolDescriptor`, `ParamSpec`, `FieldSpec`, `ValueType` (typed Python-friendly schema IR — no `JsonSchema` crate needed in v1), `ToolAnnotations`, `RunCodeArgs`, `HostToolCall` (typed v1 built-in args enum for all 10 tools), `HostToolOutput` (typed v1 built-in result enum), `PermissionMode`, `SessionGrantKey` (typed `Eq + Hash` enum: `ShellExec { command, resolved_cwd }` | `OutsideWorkspaceRead { tool, canonical_path }` | `OutsideWorkspaceWrite { tool, canonical_path }`), `PolicyDecision`, `ApprovalPrompt`, `ApprovalDecision`.
  - `WireToolMode` (`CodeMode` | `None`), `RequestProtocol` (`ChatCompletions` | `Responses { state: ResponsesRequestState }`), `Provenance`, `Resolved<T>`, `ModelRef { provider: ProviderId, model: ModelId }`, `ReasoningCapability` (`Unsupported` | `Supported { levels, default }`), `ModelCapabilities` (`NonZeroU64` fallbacks `1_000_000` / `128_000`), `GenerateRequest { origin, protocol, system, history, tool_mode, reasoning, output_limit: NonZeroU64 }`, `HistoryItem`, `StreamEvent`, `FinishReason`, `UsageStats` (`u64` token counts), `ProviderError` / `ProviderErrorKind` (`RateLimit { retry_after: Option<Duration> }`).
  - `Ratio(f64)` via `#[nutype(validate(finite, greater = 0.0, less = 1.0))]`, `CompactionThresholds` (strictly ascending invariant), `CompactionPolicy` (`u64` / `NonZeroU64` token budgets & `max_summary_chars = 128_000`), `ImageDropCutoff` (`BeforeBlock(BlockId)` | `BeforeActive`), `CompactableAggregate { span: Option<BlockRange>, count, chars: u64, tool_results }`, `CompactionTier`, `CompactableUnit`, `ContextStats` (`last_input_tokens: Option<u64>`, exact `chars`, optional lazy `measured_tokens: Option<u64>` — zero approximate token estimator).
  - Clean cross-crate trait definitions (`traits.rs`) including `BlobReader` (`harutal-llm` reads blobs through `&dyn BlobReader`, never depending on `harutal-store`), `SessionStore`, `CredentialResolver`, `LlmClient`, `CodeRuntime`, `BindingHost`, `ToolExecutor` matching [core-traits-and-contracts.puml](../design/diagrams/core-traits-and-contracts.puml).
- **Unit tests:** `u64` budget arithmetic on 1M (`E = 869,952`, tiers ~348k/435k/522k/696k), sub-1M clamping/warnings, `O >= W - B` warning, ratio ordering validation.

**Wave 1 Sync Point (Orchestrator):** Export modules in `crates/harutal-core/src/lib.rs`, run `cargo test -p harutal-core`.

---

## Wave 2 — `harutal-store` & `harutal-config` (Parallel · 5 Subagents)

Once `harutal-core` compiles and passes tests, launch all 5 subagents concurrently across disjoint files!

### Subagent M1-W2A: `harutal-store` JSONL Log, Locking & Image Blob Store
- **Write scope:** `crates/harutal-store/src/{fs.rs, jsonl.rs, lock.rs, blobs.rs}`
- **Implement:**
  - `SessionDir` layout under `$XDG_DATA_HOME/harutal/sessions/<session-id>/` (`events.jsonl`, `session.lock`, `blobs/<sha256>`).
  - `JsonlLog`: header validation (`format == 1`; newer format opens read-only), single-write + flush atomic batch append (`append_batch` so `[AssistantMessage, ToolCall...]` commits in one write!), gap-free `seq` verification (0-based `0, 1, 2, ...`), longest valid prefix scan (malformed trailing line recoverable; malformed mid-log line before a later valid event is a hard error!).
  - `SessionLock`: advisory single-writer lock file (`pid` + `host`); second instance detects lock and opens read-only or refuses writes.
  - `BlobStore`: validate PNG/JPEG/WebP magic bytes + dimensions + `<= 40,000,000` pixels + size limits, SHA-256 hash, dedupe existing blob, atomic write (`temp` + `fsync` + `rename` + dir `fsync`), verified read (missing/corrupt blob returns `ImageError::MissingBlob`/`ImageError::Invalid`, never silently skipped).
- **Tests:** Atomic batch append, gap detection, malformed trailing line vs corrupt mid-log line, single-writer lock contention + read-only viewer, PNG/JPEG/WebP magic-byte/dimension/pixel/limit validation, dedupe, corrupt-blob detection, no base64 in `events.jsonl`.

### Subagent M1-W2B: `harutal-store` Crash Recovery & Deterministic Projections
- **Write scope:** `crates/harutal-store/src/{recovery.rs, projection.rs}`
- **Implement:**
  - `RecoveryScanner` + `RecoveryPlan` (writer-only, append-only, idempotent on repeated opens; read-only viewer inspects without writing):
    - Unclosed `compaction/start` → append `compaction/end { status: "failed", error }`.
    - Every unmatched outer `tool/call` (`ToolCallPayload::RunCode`) → append `tool/result` with `ToolOutcome::Err(ToolError::Interrupted)` (never touch nested `ToolCallPayload::HostTool` calls).
    - Persisted step with `assistant/message` or outer `tool/call` missing `block/completed` → append `block/completed`.
    - Open turn without `turn/end` → append `turn/end { reason: "interrupted" }`.
    - Prior program state since last reset → append `runtime/reset { reason: "app_restart" }`.
  - `ProjectionEngine::derive_model_history`:
    - Filter compaction transactions strictly to `compaction/end { status: "ok" }` (ignore partial/failed/cancelled).
    - Process committed `compaction/summary` events in **chronological `event.seq` order** (`ActiveCompactionMap`): newer summary shadows its `shadowed_seqs` (including subsumed summaries' own `seq`, `anchor_seq`, and transitive closure) and supersedes earlier summaries even when sharing `anchor_seq`.
    - Apply `compaction/prune` (`tool-results-dropped` placeholder naming `block_id`, `call_id`, `seq`, `context.recall`; `images-dropped` placeholder).
    - Emit newest `system/message` (not in history), newest non-empty `instructions/snapshot` as `HistoryItem::ProjectInstructions` (never shadowed), non-shadowed `user/message`s, `assistant/message`s (omitting empty content-less/call-less crash-recovered messages; block-scoped `ProviderItem` filtering by `OriginIdentity` + untouched block + non-recovered block), outer `tool/call`+`tool/result` (64 KiB 1/3-head + 2/3-tail UTF-8 line-bounded truncation BEFORE bare `[block bN]` footer on the **last** outer result only), live summaries with bare `[summary bI–bJ]` tag, non-shadowed `runtime/reset` notices; skip log-only `compaction/reminder` and `compaction/violation`.
    - Derive ordered `compactable_units` (partition of `b0..bK`), `live_blocks`, `live_summaries`, exact current projected `chars: u64`, exact `last_input_tokens: Option<u64>` (cleared to `None` after any committed compaction until a later `usage` event), lazy exact per-block `measured_tokens: Option<u64>` (only from consecutive uncompacted `usage` deltas), `chain_tip`, and `chain_reset_needed`.
  - `ProjectionEngine::derive_ui_state` + sidebar session summary reader (line-1 header + tail scan).
- **Tests:** Replay determinism, chronological summary supersession sharing `anchor_seq`, unclosed compaction ignored & failed on recovery, idempotent recovery across all crash windows (unmatched `tool/call`, missing `block/completed`, open turn, unclosed compaction, read-only non-mutation), footer-after-64-KiB-truncation, multi-outer-call last-only footer, block-scoped `ProviderItem` preservation across earlier-block compaction and drop on altered/recovered/origin-changed blocks, `instructions/snapshot` replacement without historical replay.

### Subagent M1-W2C: `harutal-config` XDG Roots, Schema, Provenance & `toml_edit` Store
- **Write scope:** `crates/harutal-config/src/{xdg.rs, schema.rs, store.rs}`
- **Implement:**
  - Linux XDG resolution (`XDG_CONFIG_HOME`, `XDG_DATA_HOME`, `XDG_STATE_HOME`, `XDG_CACHE_HOME`): absolute paths only; unset/empty/relative fall back to `~/.config`, `~/.local/share`, `~/.local/state`, `~/.cache`; no `--home`/`HARUTAL_HOME`.
  - Typed `ConfigV1` (`version = 1`, `[agent]`, `[permissions]`, `[compaction]`, `[limits]`, `[providers.<name>]`, `[providers.<name>.models.<id>]`) matching [skills-and-config.md](../design/skills-and-config.md#L45-L115), including `u64`/`NonZeroU64` token limits (`output_limit_tokens = 128000`, `context_window` fallback `1_000_000`, `max_output_tokens` fallback `128_000`), `max_summary_chars = 128000`, no `image_token_estimate`, `response_state = "stateless"` default (`stateful` rejected if `api != responses`), `tool_calling = false` rejected.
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
