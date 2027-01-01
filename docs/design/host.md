# Host Protocol & Local Daemon Specification (Post-v1)

This specification defines the implementation-ready contract for the `HostClient` seam ([ADR 0050](../adr/0050-mvu-gui-and-host-seam.md)) and the opt-in local `harutald` daemon ([ADR 0051](../adr/0051-local-harutald-daemon.md)).

**Default mode is OFF:** `InProcessHost` runs directly inside the GUI process with no daemon process and no sockets. `harutald` is opt-in only, binds a local single-user Unix domain socket, and exposes no TCP/HTTP/TLS/SSH or ACP listener.

## 1. Crate boundaries & dependency rules

| Crate | Owns | Forbidden dependencies |
|---|---|---|
| `harutal-host-proto` | `HostClient` (`BoxFuture` trait, dyn-compatible), RPC request/response/notification DTOs, `HostError`, `HostCapabilities`, `SessionSnapshot`/`SnapshotChunk`, `StagedBlobRef`, `ConfigEditRequest`/`ConfigEditOp`/`ConfigCommitOutcome`, `LoadedConfigView`, bounded NDJSON JSON-RPC 2.0 codec | `egui`, `eframe`, `harutal-agent`, `harutal-llm`, `harutal-runtime`, `harutal-store`, `toml_edit` |
| `harutal-host` | `HostService`, `InProcessHost`, `UnixSocketHostClient`, `HarutaldServer` (`bin: harutald`), `ConfigStore`, `CredentialStore`, `ResponseStateCache`, `ModelDiscovery`, `HttpLlmClient`, `SessionActor` lifecycle, `daemon.lock`/socket/`SO_PEERCRED` (`rustix`) | `egui`, `eframe` |
| `harutal-app` | `DomainState`, `DraftsState` (client-local, incl. `SecretDraft`), `UiEphemeral`, pure `update()`, read-only-domain `view()`, `HarutalShell`, `PlatformAdapter` | `harutal-agent`, `harutal-llm`, `harutal-runtime`, `harutal-store`, `toml_edit` (once Wave 3 completes) |

`HostClient` uses `BoxFuture<'_, Result<T, HostError>>` (matching `harutal-agent/src/protocol.rs`) so `HarutalShell` holds `Arc<dyn HostClient>` and switches cleanly between `InProcessHost` and `UnixSocketHostClient`.

## 2. Wire framing (NDJSON JSON-RPC 2.0)

- **Encoding:** One UTF-8 JSON-RPC 2.0 object per line, serialized with `serde_json::to_string` followed by `\n`. Newlines inside string values are standard JSON `\n` escapes.
- **Pre-allocation cap:** Readers wrap the underlying `AsyncRead` with `take(max_frame_bytes + 1)` *before* reading until `\n`. Unbounded `AsyncBufReadExt::read_line` is forbidden.
  - Default `max_frame_bytes`: **4 MiB** (4,194,304 bytes).
  - Hard ceiling: **16 MiB** (16,777,216 bytes).
  - Effective limit is negotiated in `host/handshake` (`min(client_max, server_max)`).
- **Oversized frames:** Rejected immediately with JSON-RPC error code `-32600` / `HostError::FrameTooLarge` and connection frame resync (or close if unframed bytes overflow past the cap).
- **No raw credential logging:** Frames for `config.save_credential` and `config.delete_credential` are never logged or traced; credential byte buffers are zeroized on drop on both ends.

## 3. `HostClient` RPC & notification surface

All RPC methods return `Result<T, HostError>`. Every request carries a JSON-RPC `id`; operations that can be superseded or cancelled (`session.subscribe`, `models.refresh`) also carry a monotonic `generation: u64` so late responses are discarded safely.

### 3.1 RPC methods

| Method | Priority / Queue | Key request fields | Response | Notes |
|---|---|---|---|---|
| `host.handshake` | Immediate | `protocol_version`, `harutal_version`, `xdg_data_dir`, `xdg_config_dir`, `max_frame_bytes` | `HostCapabilities { protocol_version, harutal_version, pid, xdg_data_dir, xdg_config_dir, max_frame_bytes, daemon_mode }` | Fails with `HostError::ProtocolMismatch`, `HostError::VersionMismatch` (exact `harutal_version` equality, verified by both sides), or `HostError::XdgMismatch` if paths/versions differ |
| `workspace.open` | Immediate | `path: PathBuf` | `Vec<SessionListItem>` | Client-scoped view filter; never closes another client's running actors |
| `session.create` | Immediate | `workspace: PathBuf` | `SessionListItem` | Creates session directory and header |
| `session.delete` | Immediate | `session_id: SessionId` | `()` | Fails if owned elsewhere or running unless stopped first |
| `session.rename` | Serialized (actor/log) | `session_id`, `title: String` | `()` | Appends `session/renamed` |
| `session.repair` | Immediate | `session_id: SessionId` | `RepairReport` | Preserves trailing bytes to `events.jsonl.truncated` before truncating |
| `session.subscribe` | Immediate | `session_id`, `since_seq: Option<Seq>`, `generation: u64` | `SubscribeAck { snapshot_last_seq: Option<Seq>, chunk_count: u32, generation: u64 }` | Registers subscriber *before* capturing `snapshot_last_seq`; sends paginated `SnapshotChunk` notifications |
| `session.unsubscribe` | Immediate | `session_id` | `()` | Removes subscriber; does not stop a running actor |
| `session.send_message` | Serialized (`SessionActor`) | `session_id`, `expected_last_seq: Option<Seq>`, `text: String`, `attachments: Vec<StagedBlobRef>`, `reattachments: Vec<SourceReattachment>` | `SendAck { user_seq: Seq }` | CAS check; stale seq returns `HostError::StaleSession` |
| `session.stop` | **Out-of-band priority** | `session_id: SessionId` | `()` | Runs on reader task outside actor queue; calls `CancelToken::cancel()` immediately; idempotent |
| `session.decide_approval` | Serialized (`SessionActor`) | `session_id`, `approval_id: ApprovalId`, `decision: ApprovalDecision` | `()` | First wins; racing decision gets `HostError::ApprovalAlreadyResolved` |
| `session.full_compaction` | Serialized (`SessionActor`) | `session_id: SessionId` | `()` | Self-driven inside `SessionActor` (no client ping-pong) |
| `blob.put_chunk` | Immediate | `session_id`, `upload_id: UploadId`, `offset: u64`, `total_bytes: u64`, `sha256: Sha256Digest`, `data_b64: String` (≤ 1–2 MiB raw) | `BlobPutAck { next_offset: u64, staged_ref: Option<StagedBlobRef> }` | Verifies total size, bounds, magic bytes, and SHA-256 on final chunk |
| `blob.get_chunk` | Immediate | `session_id`, `sha256: Sha256Digest`, `offset: u64`, `limit: u32` (≤ 2 MiB) | `BlobChunk { data_b64: String, total_bytes: u64, eof: bool }` | Verifies symlink safety, size limit, and SHA-256 before returning |
| `source.fetch_page` | Immediate | `session_id`, `seq: Seq`, `offset: u64`, `limit: u64` | `SourcePageOutput` | Powers 4-state `SourcePageState` modal |
| `config.get` | Immediate | — | `LoadedConfigView` | Includes `ConfigRevision`, `Provenance`, `ResponseStateCache` status, diagnostics |
| `config.apply_edit` | Serialized (config writer) | `ConfigEditRequest { base_revision: ConfigRevision, ops: Vec<ConfigEditOp>, confirmed: bool }` | `ConfigCommitOutcome` | `Applied \| ConfirmationRequired \| Rejected \| StaleRevision`; preserves `toml_edit` comments |
| `config.save_credential` | Immediate (no log) | `provider_id: ProviderId`, `secret: Zeroizing<String>` | `CredentialStatus` | Write-only; zeroized buffer on both sides |
| `config.delete_credential` | Immediate (no log) | `provider_id: ProviderId` | `CredentialStatus` | Removes keychain + fallback entry |
| `models.refresh` | Immediate | `provider_id: ProviderId`, `generation: u64` | `()` | Streams `HostEvent::ModelRefreshFinished { generation, ... }` |
| `models.cancel_refresh` | **Out-of-band priority** | `provider_id: ProviderId`, `generation: u64` | `()` | Runs on reader task outside queue; cancels discovery immediately |
| `host.about_info` | Immediate | `workspace: Option<PathBuf>` | `AboutInfo` | Async XDG paths, session counts, version, license (replaces UI-thread `count_sessions*` walks) |
| `session.export` | Immediate (host blocking pool; no session actor required) | `session_id: SessionId`, `format: ExportFormat`, `include_children: bool` (`ExportSessionRequest`) | `ExportSessionResponse` | Deterministic Markdown or typed JSON session transcript, optional descendant RLM tree; see §3.4 |

There is **no `get_credential` RPC**. Credentials never leave the host process.

### 3.2 Server-to-client notifications (`HostEvent`)

| Event | Durability | Behavior |
|---|---|---|
| `SnapshotChunk { session_id, generation, index, total, envelopes: Vec<EventEnvelope>, done: bool }` | Catch-up | ≤ 4 MiB per frame; client deduplicates against `snapshot_last_seq` |
| `EventAppended { session_id, envelope: EventEnvelope }` | Durable | Carries `Seq`, `Timestamp`, `SessionEvent`; never silently dropped |
| `ResyncRequired { session_id, last_seq: Option<Seq> }` | Control | Emitted when a slow subscriber's bounded `mpsc` overflows; client re-subscribes from `last_seq` |
| `StreamDelta { session_id, turn_id, step_id, channel, text }` | Transient | Coalesced per `(session_id, turn_id, step_id, channel)` under backpressure |
| `ApprovalRequired { session_id, prompt: ApprovalPrompt }` | Durable-backed | Host always assigns `ApprovalId` |
| `ApprovalDecided { session_id, approval_id: ApprovalId, decision: ApprovalDecision }` | Durable-backed | Broadcast to all subscribers |
| `StatusChanged { session_id, activity: SessionActivity, compaction: Option<CompactionState> }` | Transient | Orthogonal turn + compaction state |
| `RetryScheduled { session_id, retry: RetryView }` | Transient | Live retry countdown |
| `ConfigUpdated { view: LoadedConfigView }` | Durable | Broadcast after every applied `config.apply_edit` |
| `SessionListUpdated { session_id, summary: SessionListItem }` | Transient | Updates sidebar rows across windows |
| `ModelRefreshFinished { provider_id, generation, result: Result<Vec<DiscoveredModel>, ProviderErrorSummary> }` | Transient | Ignored if `generation` is stale |
| `HostError { session_id: Option<SessionId>, error: HostError }` | Control | Sanitized error notice |

### 3.3 Typed `HostError` codes

| Variant | JSON-RPC code | Retryable / UX action |
|---|---|---|
| `InvalidRequest(String)` | `-32600` | Fix request; do not auto-retry |
| `FrameTooLarge { limit_bytes: u64 }` | `-32001` | Switch to chunked transfer / lower chunk size |
| `ProtocolMismatch { client: u32, server: u32 }` | `-32002` | Prompt restart/upgrade |
| `XdgMismatch { field: String }` | `-32003` | Refuse attach; explain mismatched XDG root |
| `SessionNotFound(SessionId)` | `-32004` | Remove stale selection |
| `SessionOwnedElsewhere { session_id: SessionId }` | `-32005` | Offer switching to running daemon or closing other instance |
| `StaleSession { expected: Option<Seq>, actual: Option<Seq> }` | `-32006` | Keep local draft; refresh timeline and let user re-send |
| `ApprovalAlreadyResolved { approval_id: ApprovalId }` | `-32007` | Dismiss stale approval prompt |
| `ConfigStaleRevision { expected: ConfigRevision, actual: ConfigRevision }` | `-32008` | Reload config view and show diff/retry |
| `Validation(Vec<FieldError>)` | `-32009` | Inline field errors |
| `BlobIntegrity(String)` | `-32010` | Show corrupt/missing placeholder |
| `Cancelled` | `-32011` | Expected on Stop/cancel; never auto-retry |
| `VersionMismatch { client: String, server: String }` | `-32012` | Restart `harutald` so client and daemon share one build |
| `Internal(String)` | `-32603` | Sanitized message; point to redacted logs |

### 3.4 Deterministic session transcript export (`session.export` / `HostClient::export_session`)

`HostClient::export_session(req: ExportSessionRequest)` performs all session-log reads, checkpoint deduplication, lineage discovery, secret redaction, and Markdown/JSON formatting **inside the host** behind `HostClient`. Neither `harutal-host-proto` nor `harutal-cli` depends on `harutal-store`; `harutal-store` provides no client-facing API here — its `harutal_store::export` module is called by `HostService::export_session` on `tokio::task::spawn_blocking` and never acquires a session writer lock or spawns a session actor. `InProcessHost`, `UnixSocketHostClient`, and the `harutald` JSON-RPC method `session.export` all use the same path.

Typed wire contracts are defined in `harutal-core::export` and re-exported from `harutal-host-proto` (root and `types`):

- `ExportFormat`: `Markdown` | `Json`, serde `rename_all = "snake_case"` (`"markdown"`, `"json"`).
- `ExportSessionRequest { session_id: SessionId, format: ExportFormat, include_children: bool }` (`include_children` defaults to `false`).
- `ExportSessionResponse { format: ExportFormat, content: String, notice: Option<String> }` (`notice` uses `#[serde(default, skip_serializing_if = "Option::is_none")]`). For `Markdown`, `content` is the Markdown document; for `Json`, `content` is pretty-printed `SessionExportDocument` JSON with a trailing newline, so a client only writes/prints `content` (and optionally checks `notice`).

#### JSON schema (`SessionExportDocument`)

The JSON document uses only strong domain types and deterministic `Vec` collections (`BTreeMap` if maps are added — never `HashMap`, and no loose `serde_json::Value` named fields):

- Root: `version` (`NonZeroU32`, `SESSION_EXPORT_SCHEMA_VERSION` = 1), `session_id: SessionId` (requested session), `include_children: bool`, optional `notice: String`, `sessions: Vec<ExportedSession>`.
- `ExportedSession`: `session_id`, `parent_session_id?: Option<SessionId>` (from `lineage`), `lineage?: Option<SubagentLineage>` (carries `root_session_id`, `parent_session_id`, `depth`, `name`, etc.), `title?: String`, `created_at: MillisTimestamp`, `workspace: PathBuf`, `app_version: String`, `notice?: String` (session-specific sealed-history warning), `first_seq?` / `last_seq?: Option<Seq>`, `totals: SessionExportTotals`, `turns: Vec<ExportTurnSummary>`, `items: Vec<TranscriptEntry>`.
- `TranscriptEntry { seq: Seq, timestamp: MillisTimestamp, item: TranscriptItem }`. `TranscriptItem` is `#[serde(tag = "kind", rename_all = "snake_case")]` with typed struct variants covering `TurnStart`, `TurnEnd` (`TurnEndReason`), `SessionRenamed`, `UserMessage` (`Vec<UserContentPart>`), `AssistantMessage` (text + reasoning `Vec<AssistantPart>`; opaque provider items omitted), `ToolCall` (`ExportToolCallPayload`: `RunCode(RunCodeArgs)` or `HostTool { parent_call_id, call: Box<HostToolCall> }`), `ToolResult` (`Box<ToolOutcome>`, `duration_ms`), `ProgramOutput`, `ProgramEnd`, `RuntimeReset` (`ResetReason`), `RuntimeNotice`, `CompactionStart`, `CompactionSummary`, `CompactionEnd`, `ApprovalRequested`, `ApprovalDecided`, `SubagentSpawned`, `SubagentSettled`, `Usage`, `SessionRoute`, and `Diagnostic`. `SystemMessage`, `InstructionsSnapshot`, and `context/checkpoint` envelopes are storage/projection metadata, not repeated as transcript items (checkpoint content is accounted for via deduplication below).
- `SessionExportTotals`: `source_events` (`u64` distinct non-checkpoint source events considered), `entries` and per-kind counts (`turns`, `user_messages`, `assistant_messages`, `tool_calls`, `tool_results`, `compaction_summaries`, `runtime_resets`, all `u32`), and `usage: UsageStats` (saturating sum of exact `usage` events in this session log only — never adding `subagent/settled` usage again or audit-only `compaction/summarizer` usage).
- `ExportTurnSummary { turn_id, start_seq, end_seq?, reason?: Option<TurnEndReason>, usage: UsageStats }` pairs `turn/start`, `turn/end`, and `usage` events per turn.

#### Determinism, sealed-history fallback, lineage, and redaction

- **Deterministic:** no wall-clock generation timestamp is recorded. Re-exporting an unchanged log produces byte-identical `content`. Within each session `items` has strictly ascending, unique `seq` order (`Seq` `BTreeMap` dedup). Non-checkpoint top-level events from `JsonlLog::read_full_history_context_prefix()` take precedence; checkpoint-embedded events fill only sequence numbers absent from top-level records, so multi-segment sealed + active chains and checkpoint embeddings never double-count events.
- **Sealed-history fallback:** missing, damaged, or cyclic sealed segments do not fail export (`read_full_history_context_prefix()` returns active-only events with `sealed_history_error`). The active checkpoint's live events are expanded and deduplicated, `notice` is set on `ExportSessionResponse`, `SessionExportDocument`, and the affected `ExportedSession`, and the notice text is visibly embedded inside `content` itself: a top-level `> **Warning:** ...` blockquote (plus a per-session `> **Session warning:** ...` blockquote) in Markdown, and the JSON `"notice"` string fields in JSON. A descendant child log that fails to read degrades only that child and is reported in `notice`; a missing root session fails with `HostError::SessionNotFound`.
- **`include_children`:** child sessions are discovered by scanning `sessions_root/<id>/events.jsonl` headers and matching `lineage.root_session_id` (for a root request, `header.session_id`; for a child request, that child's root tree and only descendants reachable through `parent_session_id` links). Ordering is the requested session first, then descendants by `(lineage.depth, lineage.name, header.created_at, SessionId)` ascending. Hierarchy is preserved in JSON via `parent_session_id` and `lineage`, and in Markdown via a `## Session tree` outline plus `- Parent session: ...` / `- Subagent name: ...` / `- Root session: ...` metadata on every session section.
- **Secret-free:** `HostService` obtains `SecretRedactor` from `HostProviderResolver::resolved_redactor()` (every currently resolvable provider credential) and redacts every string value of the structured document (via a transient JSON string tree that is deserialized back into typed structs before rendering) plus the final Markdown/JSON output. Secrets are replaced with `[REDACTED]`, including secrets embedded in tool arguments, tool results, program output, or summaries, and redaction never changes JSON validity. Configuration files, keychain stores, and blob bytes are never copied into exports.

Over the Unix socket, `session.export` returns one JSON-RPC response and is therefore bounded by the negotiated `max_frame_bytes` (default 4 MiB, hard ceiling 16 MiB); very large transcripts that exceed the frame ceiling are reported as `FrameTooLarge` and can be exported locally via default `InProcessHost` (no socket framing).

### 3.5 Skills, Workspace Trust, Suggestions & App Diagnostics (`HostClient` RPCs)

Added by the 2027-01-01 amendments to [ADR 0013](../adr/0013-skill-suggestions-and-browser.md) and [ADR 0041](../adr/0041-turn-header-warning-summary.md). All methods are implemented by both `InProcessHost` and `harutald` / `UnixSocketHostClient`:

| Method | Key request fields | Response | Notes |
|---|---|---|---|
| `workspace.trust_status` | `workspace: PathBuf` | `TrustStatus` | Reads `$XDG_DATA_HOME/harutal/projects/trusted-workspaces.toml` |
| `workspace.set_trust` | `workspace: PathBuf`, `trusted: bool` | `TrustStatus` | Atomic update; revocable; emits `SkillsCatalogUpdated` |
| `skills.list` | `workspace: Option<PathBuf>` | `SkillsCatalogView` | Global, project (trust-gated), bundled, lint/scan findings, precedence ranks, trust state |
| `skills.reload` | `workspace: Option<PathBuf>` | `SkillsCatalogView` | Re-scans roots from disk and broadcasts `SkillsCatalogUpdated` |
| `skills.set_status` | `name: SkillName`, `scope: SkillScope`, `status: SkillStatus` | `SkillsCatalogView` | Enable/disable/lock via `config.toml`; bundled skills stay read-only |
| `skills.move_to_trash` | `name: SkillName`, `scope: SkillScope`, `workspace: Option<PathBuf>` | `SkillTrashEntry` | Native stores only; moves bundle into `$XDG_DATA_HOME/harutal/trash/skills/` |
| `skills.trash_list` | — | `Vec<SkillTrashEntry>` | Lists recoverable Trash entries |
| `skills.trash_restore` | `trash_id: SkillTrashId`, `workspace: Option<PathBuf>` | `SkillsCatalogView` | Restores to original store (backs up any existing occupant to Trash) |
| `skills.trash_delete` | `trash_id: SkillTrashId` | `()` | Permanently deletes one Trash entry |
| `skills.suggestions_list` | `session_id: Option<SessionId>` | `Vec<PendingSkillSuggestion>` | Lists pending suggestions (optionally filtered to one source session) |
| `skills.suggestion_update` | `id: SkillSuggestionId`, `name: SkillName`, `description: String` | `PendingSkillSuggestion` | Validates frontmatter rules and persists edits to `suggestion.json` |
| `skills.suggestion_reject` | `id: SkillSuggestionId` | `()` | Removes pending suggestion and logs rejection |
| `skills.suggestion_preview_block` | `id: SkillSuggestionId`, `block_id: BlockId` | `RecalledBlockExcerpt` | Reads redacted raw block text from source session log (including sealed segments) |
| `skills.suggestion_launch_handoff` | `id: SkillSuggestionId`, `scope: SkillScope`, `workspace: Option<PathBuf>` | `SessionListItem` | Creates a visible handoff session seeded with recalled cited blocks + pinned `writing-for-agents` + staging/target paths; logs `handoff_launched` and, after turn completion, validates/scans the staged bundle, backs up any occupant, promotes atomically, and logs `approved` with bundle hashes |
| `skills.repos_list` | — | `Vec<GitSkillRepoView>` | Subscribed Git repos, pinned commit SHAs, discovered skills |
| `skills.repo_add` | `url: String`, `label: Option<String>` | `GitSkillRepoView` | Validates repo URL and persists subscription; no background polling |
| `skills.repo_remove` | `repo_id: String` | `()` | Removes subscription without deleting installed skills |
| `skills.repos_check_updates` | `repo_id: Option<String>` | `Vec<GitSkillRepoView>` | Explicit fetch/diff against pinned SHAs; never overwrites local files |
| `skills.repo_install` | `repo_id: String`, `skill_name: SkillName`, `scope: SkillScope`, `workspace: Option<PathBuf>` | `SkillSummary` | Secret-scans, validates, backs up prior copy to Trash, installs pinned SHA, logs `skill-installs.jsonl` |
| `skills.preview` | `target: SkillPreviewTarget` | `SkillPreviewDocument` | Read-only preview of a bundled, catalog (trust-gated for project scope), or pinned Git-repository skill's `SKILL.md` and bundle file list |
| `warnings.app_diagnostics` | `workspace: Option<PathBuf>` | `Vec<AppWarning>` | Credential fallback file, unknown config keys, `CLAUDE.md` detected (skill lint/scan findings stay in `skills.list` on the Skills page) |

**Notifications (`HostEvent`):**
- `SkillSuggested { session_id: SessionId, suggestion: PendingSkillSuggestion }`
- `SkillsCatalogUpdated`

## 4. Chunked blobs & paginated snapshots

- `DEFAULT_MAX_IMAGE_BYTES = 10 MiB` and `DEFAULT_MAX_MESSAGE_IMAGE_BYTES = 20 MiB` (`crates/harutal-config/src/schema/mod.rs:64-68`) produce ~26.7 MiB base64 in one message (and far more as a serde integer array).
- Therefore, images never travel inline in `session.send_message`:
  1. Client splits each image into chunks of ≤ 1–2 MiB raw bytes, base64-encodes each chunk, and sends `blob.put_chunk`.
  2. Host validates cumulative size, image magic bytes, dimensions, and final `Sha256Digest`, persists/stages the blob, and returns `StagedBlobRef { sha256, mime, bytes, width, height, display_name }`.
  3. `session.send_message` submits only `Vec<StagedBlobRef>`.
  4. Image previews and lightboxes fetch via `blob.get_chunk` and cache decoded `egui::TextureHandle`s inside `UiEphemeral` keyed by `Sha256Digest`.
- Long sessions never serialize the entire event log into a single response: `session.subscribe` emits paginated `SnapshotChunk` notifications capped at ≤ 4 MiB per frame.

## 5. Reliable delivery & subscribe-before-snapshot

```text
Client                          HostService
  │                                  │
  ├── session.subscribe(id, since) ─▶│ 1. Register per-subscriber bounded mpsc
  │                                  │ 2. Capture snapshot_last_seq under actor state
  │◀─ SubscribeAck(last_seq, N) ─────┤
  │◀─ SnapshotChunk(0..N-1) ─────────┤ 3. Stream envelopes since `since`..=last_seq
  │◀─ EventAppended(envelope) ───────┤ 4. Live envelopes queued in mpsc
  │   (drop any seq <= last_seq)     │
```

- **No `broadcast::Sender` for durable events.** Overflow on a slow subscriber drops queued durable envelopes for *that subscriber only* and enqueues `HostEvent::ResyncRequired { session_id, last_seq }`. Other subscribers remain unaffected.
- **Transient coalescing:** `StreamDelta` buffers coalesce consecutive deltas with identical `(session_id, turn_id, step_id, channel)` keys so a stalled client catches up immediately once readable.

## 6. Multi-client concurrency resolution (CAS)

No CRDTs and no pessimistic session locks are used. Conflict resolution relies entirely on Harutal's append-only log (`Seq`), per-session `SessionActor` serialization, and client-local drafts:

| Action | Mechanism | Outcome on race |
|---|---|---|
| Typing in composer | Client-local `DraftsState` | Completely isolated; never synced |
| Observing timeline | Per-subscriber bounded `mpsc` | Every client sees identical `Seq`-ordered envelopes |
| `SendMessage` | `expected_last_seq: Option<Seq>` CAS | Winner appends; loser gets `StaleSession`, refreshes, keeps draft |
| `DecideApproval` | Serialized by `ApprovalId` | Winner settles + broadcasts `ApprovalDecided`; loser gets `ApprovalAlreadyResolved` |
| `Stop` | Out-of-band `CancelToken::cancel()` | Idempotent; broadcasts `TurnEnd(Interrupted)` |
| `apply_config_edit` | `base_revision: ConfigRevision` CAS | Winner commits + broadcasts `ConfigUpdated`; loser gets `StaleRevision` |
| `open_workspace` | Client-scoped filter | Never stops/closes another client's active sessions |

## 7. `harutald` lifecycle, security & eviction

- **Socket location:**
  - Primary: `$XDG_RUNTIME_DIR/harutal/daemon.sock`
  - Fallback when `$XDG_RUNTIME_DIR` is unset: `$XDG_STATE_HOME/harutal/run/daemon.sock`
  - **Never** shared `/tmp`.
  - Validate `sun_path` length `<= 104` bytes before `bind`.
- **Directory & socket creation:** Create/open directory with mode `0700`, `O_NOFOLLOW`, verify UID ownership equals current UID; bind socket with mode `0600`.
- **Single-instance lock:** Hold exclusive `flock` on `daemon.lock` in the socket directory *before* unlinking any UID-owned stale `daemon.sock`.
- **Peer authentication:** Verify `SO_PEERCRED` UID via `rustix` (zero `unsafe`). Reject mismatched UIDs before reading any JSON frame.
- **Same-UID threat model:** Accepted for local single-user desktop workflows; optional controller-token FD binding can tighten this in a future ADR.
- **`env:` credential caveat:** `env:<VAR>` resolves from `harutald`'s environment, not the GUI's. Settings surfaces this explicitly when daemon mode is active.
- **Idle actor eviction:** `harutald` retains running, approval-pending, and recently viewed actors; unsubscribed idle actors close their Monty worker after an idle TTL and reload cleanly from the append-only log on next subscribe.
- **Session ownership exclusivity:** `session.lock` prevents `InProcessHost` and `harutald` from double-owning a session; attempts return `HostError::SessionOwnedElsewhere`.
- **Build-version handshake (`build_version()`):** `harutal-host-proto::build_version()` is computed by `build.rs` and enforced with exact equality in `HostService::handshake()` and `UnixSocketHostClient::handshake()` (`HostError::VersionMismatch`). It has three tiers: clean tagged release or `HARUTAL_RELEASE=1` → `CARGO_PKG_VERSION`; non-release `release` build → `CARGO_PKG_VERSION+<short-sha>` (`.dirty.<hash8>` when dirty); local `debug` build → `CARGO_PKG_VERSION+dev.<short-sha>.<tree-hash8>` where `<tree-hash8>` is the first 8 lowercase hex chars of SHA-256 over `git status --porcelain` + `git diff HEAD` (or `clean` when clean). Git-unavailable fallbacks are `+dev.unknown` (debug), `+unknown` (release), or bare `CARGO_PKG_VERSION` (`HARUTAL_RELEASE=1`).
- **Linux system tray (`ksni`):** `harutald` exposes an optional `org.kde.StatusNotifierItem` + `com.canonical.dbusmenu` tray icon (`crates/harutal-host/src/tray.rs`) rendered from a procedural Harutal Pinch H ARGB32 pixmap. Tooltip: `Harutal daemon v<build_version>` plus `Idle` or `N active sessions · M approvals pending`. Menu: `Open Harutal` (spawns `harutal-app` detached, passing `--daemon` only when supported), a read-only status line (active sessions / pending approvals / socket path), `Stop all sessions` (cascading Stop on active sessions), and `Quit daemon` (graceful shutdown, tray removal). Controlled by schema-driven `daemon.tray_icon: bool` (default `true`) and the `--no-tray` flag, which always disables it. If no D-Bus session bus or `StatusNotifierWatcher` exists, one concise stderr line is printed and the daemon continues headless.

## 8. Four-wave migration plan & conformance tests

| Wave | Scope | Exit gate |
|---|---|---|
| **Wave 0** (prerequisites) | Self-driving `FullCompaction` in `SessionActor`; `EventEnvelope` in live events; `ChildSessionObserver` in `SessionActorConfig`; `NewProviderDraft.api_key` → `SecretDraft`; fix `render_image_lightbox` per-frame `fs::read` + symlink/SHA-256 check; incremental projection in `SessionProjection`; move `block_on` worker spawn/close off UI thread; async `AboutInfo`. | All existing tests + `mise run check` pass; no UI-thread `fs::read` or `block_on`. |
| **Wave 1** (`harutal-host-proto` + `harutal-host` + `InProcessHost`) | Define `harutal-host-proto` DTOs, `BoxFuture` `HostClient`, `HostError`, bounded NDJSON codec; implement `HostService` and `InProcessHost`; add parameterized `HostClient` conformance test suite; add `#[cfg(test)]` `pump_until_idle()` helper for `egui_kittest` / `visual_parity_tests.rs`. | Conformance suite passes against `InProcessHost`. |
| **Wave 2** (MVU `harutal-app`) | Introduce `DomainState`, `DraftsState`, `UiEphemeral`, `UpdateCtx`, `UiEffect`, unified `Msg`, pure `update()`, read-only-domain `view()`, and thin `HarutalShell` wired to `Arc<dyn HostClient>`. Remove `harutal-agent`/`harutal-llm`/`harutal-runtime`/`harutal-store`/`toml_edit` deps from `harutal-app`. | Unit tests for `update()` (incl. 9-level Escape); `pump_until_idle()` snapshot parity passes; `wgpu` snapshots inspected. |
| **Wave 3** (opt-in `harutald`) | Implement `HarutaldServer` (`bin: harutald`), `UnixSocketHostClient`, `daemon.lock` + `SO_PEERCRED` (`rustix`) + handshake mismatch checks + chunked blobs + paginated snapshots + out-of-band cancel + idle eviction; add opt-in daemon toggle (default OFF) in Settings. | Same parameterized conformance suite passes against **both** `InProcessHost` and `UnixSocketHostClient` + multi-client CAS tests (stale send, racing approval, out-of-band Stop, slow-subscriber `ResyncRequired`). |

## 9. Official thin CLI client (`harutal-cli`, ADR 0052)

`crates/harutal-cli` builds the official `harutal-cli` binary directly on top of `Arc<dyn HostClient>` (default `InProcessHost`, zero `egui`).

- **Flags:** `--workspace <PATH>` (default `.`), `--prompt <TEXT>` / `--prompt-file <PATH>` (or stdin), `--session <UUID>` (resume), `--permission-mode <read-only|workspace-write|danger-full-access>`, `--provider <ID>`, `--model <ID>`, `--reasoning <LEVEL>`, `--rlm` / `--no-rlm`, `--max-steps <N>`, `--timeout-secs <N>`, `--worker-bin <PATH>`, `--json`, `--list-models`. Subcommand `export` (see below) has its own dedicated flags.
- **Session transcript export (`harutal-cli export`):** `harutal-cli export <SESSION_ID> --format markdown|json [--include-children] [--output <PATH>]`. `--daemon` and `--socket <PATH>` are accepted either before or after the `export` subcommand and route through `UnixSocketHostClient::export_session` (`session.export` RPC); default mode uses `InProcessHost` over `HostService`. Export performs only handshake + `HostClient::export_session` — it never reads stdin, creates a session, subscribes, or runs a turn. Without `--output`, the exported `content` is written to stdout. With `--output <PATH>`, parent directories are created as needed and the file is replaced atomically via a same-directory `0600`/umask-safe `create_new` temp file + `fsync` + rename (no partial file left on error and no leftover temp files), with nothing written to stdout. On clean success stderr is empty; if the export is degraded (`notice: Some`), the notice is already visible inside `content` and is also echoed once as `warning: ...` on stderr. Exit codes: `0` on success, `1` on host export or file write failure, `2` on argument validation errors (missing/invalid `<SESSION_ID>`, missing/invalid `--format`, missing `--output` value, `--format`/`--include-children`/`--output` outside `export`, duplicate `export`, extra positional arguments, or combining run-only flags such as `--json`, `--prompt`, `--session`, `--list-models`, `--workspace`, or runtime overrides with `export`). `--help` prints `HELP_TEXT` including the `export` synopsis.
- **Model listing (`--list-models`):** runs without a prompt, session, or turn, using only `host.handshake(...)` and `host.get_config().await` over `HostClient` (both default `InProcessHost` and `--daemon` `UnixSocketHostClient`). Lists all configured models across providers (`providers.<id>.models` plus the active `agent.model` on its provider) in deterministic `(provider, model)` order with `provider` (id), `model` (wire id), `display_name`, `default` (bool, true for the configured `agent.provider`/`agent.model` pair), `reasoning_levels`, and `default_reasoning`. Plain output prints one line per model; `--json` prints one JSON object `{ "models": [...] }`. Credential references, API keys, and resolved secrets are never printed.
- **Active tool descriptor parity:** `HostService::ensure_actor` builds session Monty runtimes with `harutal_agent::tools::active_descriptors(&workspace, config.agent.subagents_enabled)`, matching `ToolPipeline::new` (which gates `git.*` on workspace-root `workspace_has_git`, i.e. `workspace/.git` existing as a directory or linked-worktree file) so the worker SDK, pipeline, and system prompt never drift.
- **Non-mutating overrides:** Runtime flags build `SessionOverrides` applied in memory to the host/session instance; `$XDG_CONFIG_HOME/harutal/config.toml` is never modified.
- **Approvals & cancellation:** Default permission mode is `workspace-write`; non-interactive `ApprovalRequired` events are denied with an error notice pointing to `--permission-mode danger-full-access`. `SIGINT` and `--timeout-secs` invoke out-of-band `HostClient::stop_session`.
- **Exit codes:** `0` on clean turn completion (or export/model-listing success), `1` on CLI/host/turn/export I/O error, `2` on CLI argument validation error (including `export` usage errors) or turn step-limit stop (`TurnEndReason::Limit`, `status="limit"`), `124` on timeout, `130` on `SIGINT` interruption.
- **Output:** Default mode streams assistant text to stdout and status/`session_id`/`events.jsonl` path to stderr. `--json` streams NDJSON `HostEvent`s plus a final `{ "kind": "summary", ... }` line on stdout.

## References

- [ADR 0050](../adr/0050-mvu-gui-and-host-seam.md) — MVU GUI architecture and `HostClient` seam
- [ADR 0051](../adr/0051-local-harutald-daemon.md) — Opt-in local `harutald` daemon
- [Target MVU & host architecture diagram](diagrams/gui-mvu-and-host-architecture.puml)
