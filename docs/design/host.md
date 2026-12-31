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

- **Flags:** `--workspace <PATH>` (default `.`), `--prompt <TEXT>` / `--prompt-file <PATH>` (or stdin), `--session <UUID>` (resume), `--permission-mode <read-only|workspace-write|danger-full-access>`, `--provider <ID>`, `--model <ID>`, `--reasoning <LEVEL>`, `--rlm` / `--no-rlm`, `--max-steps <N>`, `--timeout-secs <N>`, `--worker-bin <PATH>`, `--json`, `--list-models`.
- **Model listing (`--list-models`):** runs without a prompt, session, or turn, using only `host.handshake(...)` and `host.get_config().await` over `HostClient` (both default `InProcessHost` and `--daemon` `UnixSocketHostClient`). Lists all configured models across providers (`providers.<id>.models` plus the active `agent.model` on its provider) in deterministic `(provider, model)` order with `provider` (id), `model` (wire id), `display_name`, `default` (bool, true for the configured `agent.provider`/`agent.model` pair), `reasoning_levels`, and `default_reasoning`. Plain output prints one line per model; `--json` prints one JSON object `{ "models": [...] }`. Credential references, API keys, and resolved secrets are never printed.
- **Active tool descriptor parity:** `HostService::ensure_actor` builds session Monty runtimes with `harutal_agent::tools::active_descriptors(&workspace, config.agent.subagents_enabled)`, matching `ToolPipeline::new` (which gates `git.*` on workspace-root `workspace_has_git`, i.e. `workspace/.git` existing as a directory or linked-worktree file) so the worker SDK, pipeline, and system prompt never drift.
- **Non-mutating overrides:** Runtime flags build `SessionOverrides` applied in memory to the host/session instance; `$XDG_CONFIG_HOME/harutal/config.toml` is never modified.
- **Approvals & cancellation:** Default permission mode is `workspace-write`; non-interactive `ApprovalRequired` events are denied with an error notice pointing to `--permission-mode danger-full-access`. `SIGINT` and `--timeout-secs` invoke out-of-band `HostClient::stop_session`.
- **Exit codes:** `0` on clean turn completion, `1` on CLI/host/turn error, `124` on timeout, `130` on `SIGINT` interruption.
- **Output:** Default mode streams assistant text to stdout and status/`session_id`/`events.jsonl` path to stderr. `--json` streams NDJSON `HostEvent`s plus a final `{ "kind": "summary", ... }` line on stdout.

## References

- [ADR 0050](../adr/0050-mvu-gui-and-host-seam.md) — MVU GUI architecture and `HostClient` seam
- [ADR 0051](../adr/0051-local-harutald-daemon.md) — Opt-in local `harutald` daemon
- [Target MVU & host architecture diagram](diagrams/gui-mvu-and-host-architecture.puml)
