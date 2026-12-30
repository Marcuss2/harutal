# ADR-0050: MVU GUI architecture and `HostClient` seam

- **Status:** Accepted
- **Date:** 2026-12-30
- **Deciders:** Harutal maintainers
- **Supersedes:** none

## Context

`harutal-app` currently concentrates five distinct layers inside `HarutalApp` (`crates/harutal-app/src/app/mod.rs`) and its widget sub-states:

1. **Host/runtime ownership on the GUI shell.** `HarutalApp` owns the Tokio runtime, `AppProviderResolver`, `HttpLlmClient`, `SessionBridge`s, `MontyRuntime` workers, and `LogCursor`s. Opening or closing sessions calls `runtime.block_on(...)` directly on the UI thread (`app/mod.rs:893-925`, `1092-1115`).
2. **Direct I/O inside widgets and rendering.** `SettingsState` owns `ConfigStore` and `CredentialStore` and walks `sessions_dir` synchronously (`settings/types.rs:743-773`). `render_image_lightbox` (`app/render.rs:921`) runs uncached `fs::read` + image decode every frame without symlink, size, or SHA-256 verification. `timeline/media.rs` reads session blobs synchronously during layout/render. `ComposerServices` calls `rfd` and spawns background threads directly.
3. **Quadratic UI-thread projection and fragmented dispatch.** `SessionViewModel::apply_appended_events` (`view_model.rs:753-766`) re-runs `ProjectionEngine::derive_ui_state(&self.raw_events)` over the entire log on every reload. Nine `*Action` enums plus `ComposerOutput` are dispatched inline across `render.rs`.
4. **Impossible states and remaining type/secret gaps.** Even after the type-hygiene cleanup (`ActiveModal`, `SettingsDialog`, `ActiveStream`, `DetectedResponseState`, `SecretDraft` on `SettingsState.credential_input`, `SidebarNavState`, `BTreeMap` summaries), `NewProviderDraft.api_key` (`settings/types.rs:273`) remains a plain unzeroized `String`, `FullCompaction` is driven by a two-phase client ping-pong (`FullCompactionTracking.drive_sent`, `app/mod.rs:1898-1907`), `UiEvent::EventAppended(SessionEvent)` (`harutal-agent/src/protocol.rs:129`) lacks `Seq` and `Timestamp`, `SessionEvent` only derives `Serialize` (only `EventEnvelope` derives `Deserialize`), and `SubagentOrchestrator` (`tools/agents.rs:1528`) drops child `_ui_rx`.
5. **Client-server readiness.** Preparing Harutal for an opt-in local daemon (`harutald`, [ADR 0051](0051-local-harutald-daemon.md)) requires decoupling `harutal-app` from `harutal-agent`, `harutal-llm`, `harutal-runtime`, `harutal-store`, and `toml_edit`.

An adversarial four-reviewer audit (native research, Gemini Helium, DeepSeek V4.1 1214, GLM 5.3 Flash) also caught two egui-specific flaws in naive Elm-style MVU designs:

- A strictly immutable `view(&AppState)` cannot pass `&mut dyn egui::TextBuffer` to `egui::TextEdit` without cloning every frame (breaking IME composition and same-frame `Enter` submission).
- Putting `SecretString` directly inside a pure `AppState` breaks `TextEdit` and risks leaking secrets into `UiMsg`, `Effect`, or `Debug` output; and `Escape` handling (`app/render.rs:682-716`) interleaves domain modals with widget-layer tooltip depth and approval-card focus.

## Decision

Harutal adopts an **egui-idiomatic MVU architecture** for `harutal-app` behind a **split `HostClient` seam** (`harutal-host-proto` + `harutal-host`), keeping all host I/O, session actors, config persistence, and credential resolution strictly outside `harutal-app`.

### 1. Crate split and dyn-compatible `HostClient`

- **`harutal-host-proto` (new crate, protocol & DTOs only):**
  - Owns `HostClient`, `HostRequest`, `HostEvent`, `HostError`, `HostCapabilities`, `SessionSnapshot`, `SnapshotChunk`, `StagedBlobRef`, `ConfigEditRequest`, `ConfigEditOp`, `ConfigCommitOutcome`, `LoadedConfigView`, `SessionListItem`, and the bounded NDJSON JSON-RPC 2.0 codec.
  - Uses `BoxFuture<'_, Result<T, HostError>>` (matching `harutal-core` and `harutal-agent/src/protocol.rs`) so `Arc<dyn HostClient>` is dyn-compatible. Native `async fn` in traits is not used on `HostClient`.
  - Depends only on `harutal-core`, `harutal-config` schema/types (no `toml_edit` writes or filesystem stores), `serde`, `serde_json`, `tokio` (minimal codec/sync traits), and `thiserror`. Zero `egui`, `harutal-agent`, `harutal-llm`, `harutal-runtime`, or `harutal-store` dependencies.
- **`harutal-host` (new crate, implementation & daemon):**
  - Owns `HostService`, `InProcessHost` (default), `UnixSocketHostClient` (opt-in daemon client), `HarutaldServer` (`bin: harutald`), `ConfigStore`, `CredentialStore`, `ResponseStateCache`, `ModelDiscovery`, `HttpLlmClient`, and `SessionActor` management.
  - `harutal-app` depends on `harutal-host-proto` and selects `InProcessHost` (default) or `UnixSocketHostClient` at startup via `harutal-host`.

### 2. egui-idiomatic MVU separation

State is partitioned into three explicit buckets so `view()` remains pure over domain state while `egui::TextEdit` and IME stay native:

1. **`DomainState` (read-only in `view(&DomainState, ...)`):**
   - Connection status (`HostConnectionState`), open workspace, `LoadedConfigView` (single source of truth; duplicate `EffectiveConfigView` is removed), `sessions: BTreeMap<SessionId, SessionEntry>`, `session_order: Vec<SessionId>`, `nav: NavigationState`, `active_modal: Option<ModalState>`, `settings: SettingsModel`, `review`, `context_tape`, `notices`, and `data_generation: u64`.
   - Zero `ConfigStore`, `CredentialStore`, `Tokio`, `egui::Context`, or filesystem handles.
2. **`DraftsState` (`&mut DraftsState` in `view()`, strictly client-local):**
   - Per-session composer drafts (`ComposerDraft`: text, staged attachments, staged source reattachments, local error), settings text/field drafts, search/filter queries, and zeroized `SecretDraft(SecretBox<String>)` for credential inputs (`NewProviderDraft.api_key` and `SettingsModel.credential_input`).
   - `SecretDraft` implements `egui::TextBuffer`, redacts `Debug`, and is **never** cloned into `UiMsg`, `Effect`, or logs; credential submission moves/consumes the secret into a one-shot zeroized `Effect::Host(SaveCredential { ... })` directly at dispatch time.
3. **`UiEphemeral` (`&mut UiEphemeral` in `view()`):**
   - `HarutalTheme`, `ParadoxTooltipState`, `ApprovalFocusState`, per-session scroll caches, derived view caches (`file_changes_cache`, `review_sources_cache`), and bounded decoded `egui::TextureHandle` caches keyed by `Sha256Digest` (populated asynchronously via `HostClient::get_blob_chunk` + background decode, never per-frame `fs::read`).

- **Pure reducer signature:**
  `update(state: &mut DomainState, drafts: &mut DraftsState, ctx: &UpdateCtx, msg: Msg) -> Vec<Effect>`
  - `UpdateCtx { now: Instant, viewport_width: u16, approval_card_focused: bool, tooltip_depth: u8 }` supplies the minimal frame-time inputs required so the full 9-level `Escape` hierarchy (`app/render.rs:682-716`) is pure and unit-testable without `egui::Context`.
  - `Effect` distinguishes `Host(HostRequest)`, `Platform(PlatformEffect)` (`rfd` picker, clipboard, open logs, OS theme reload, secret-safe credential dispatch), and `Ui(UiEffect)` (`PopTooltipLayer`, `RestoreApprovalFocus`, `FocusComposer`, `ClosePrefixViewer`, `CancelReviewComment`).
- **Single ingress `Msg`:** `Msg::{ Ui(UiMsg), Host(HostEvent), Platform(PlatformEvent) }`, replacing the 9 `*Action` enums plus `ComposerOutput`.

### 3. Algebraic state models (eliminating remaining illegal states)

- **`SessionEntry`:** `Summary(SessionListItem) | Loaded(Box<LoadedSession>) | LoadError(SessionLoadError)`.
- **Orthogonal `LoadedSession` axes** (replacing flattened `SessionLifecycle`):
  - `activity: SessionActivity` (`Idle { last_turn_end, interrupted } | Running(TurnPhase) | Closed`).
  - `TurnPhase` (`Preparing | Streaming(ActiveStream) | ExecutingTool | Retrying(RetryView)`).
  - `compaction: Option<CompactionState>` (allows mid-turn compaction without overwriting turn phase).
  - `pending_approvals: Vec<PendingApproval>` (supports concurrent approvals from parallel subagents/tools; host always assigns `ApprovalId`).
- **`NavigationState`:** `MainStage` (`Welcome | Session(SessionId) | Review(SessionId) | Settings`) + `SidebarLayout` (`Collapsed | Docked { width_px: u16 } | Expanded { saved_width_px: u16 } | Drawer`) using `u16` pixel widths so `NavigationState: Eq`.
- **`ModalState`:** mutually exclusive `ApprovalReview(MissionApprovalTarget) | Lightbox(LightboxModel) | SourceViewer(SourceViewerModel) | Confirm(PendingConfirmation)` — moving `Confirm` here handles inline model/permission changes even when Settings is closed.
- **`SourcePageState`:** 4-state `Loading | Ready(ContextSourceOutput) | Unavailable(String) | Error(String)`.

### 4. `HostService` ownership of config, edits, and runtime

- `HostService` owns `ConfigStore`, `toml_edit`, `Provenance`, `ResponseStateCache`, and mid-session confirmation checks.
- Clients never call `save_config(ConfigV1)` (which would destroy TOML comments, lose provenance, and bypass confirmation guards). Instead, clients submit `apply_config_edit(ConfigEditRequest { base_revision: ConfigRevision, ops: Vec<ConfigEditOp>, confirmed: bool }) -> ConfigCommitOutcome`:
  - `Applied(LoadedConfigView)`
  - `ConfirmationRequired { id: ConfirmationId, reasons: Vec<ConfirmationReason>, summary: String }`
  - `Rejected(Vec<FieldError>)`
  - `StaleRevision { expected: ConfigRevision, actual: ConfigRevision }`
- `HostService` also owns `AboutInfo` (including async workspace session counts replacing synchronous `count_sessions*` walks), `open_workspace`, `SessionActor` lifecycles, `MontyRuntime` creation/teardown (removing UI-thread `block_on`), blob reads/writes, and source pagination.

### 5. Wave 0 prerequisites and incremental projection

Before migrating the GUI shell to MVU:

1. **Self-driving `FullCompaction`:** Move `FullCompaction` execution inside `SessionActor` so the host drives compaction to completion without the client ping-pong (`FullCompactionTracking.drive_sent`).
2. **Typed `EventEnvelope` stream:** Change live event delivery to carry `EventEnvelope` (`Seq` + `Timestamp` + `SessionEvent`) instead of bare `SessionEvent`.
3. **`ChildSessionObserver`:** Add an observer callback/channel to `SessionActorConfig` so `SubagentOrchestrator` (`tools/agents.rs:1528`) no longer drops child `_ui_rx`.
4. **Secret hygiene:** Convert `NewProviderDraft.api_key` to `SecretDraft`.
5. **Incremental projection:** Replace full-log $O(n^2)$ `rebuild_from_raw_events` in `apply_appended_events` with incremental envelope application (or snapshot deltas) inside `SessionProjection` so long sessions do not stall the UI thread.
6. **Test harness determinism:** Provide a `#[cfg(test)]` `pump_until_idle()` helper for `egui_kittest` and `visual_parity_tests.rs` so async `Effect::Host` transitions complete deterministically during snapshot and layout tests.

## Consequences

- `view()` cannot mutate domain state, perform disk I/O, or call `ConfigStore`/`CredentialStore`; `update()` is pure and unit-testable in microseconds without spinning up `egui`.
- `harutal-app` drops direct dependencies on `harutal-agent`, `harutal-llm`, `harutal-runtime`, `harutal-store`, and `toml_edit`.
- Swapping `InProcessHost` for `UnixSocketHostClient` ([ADR 0051](0051-local-harutald-daemon.md)) requires zero changes to `DomainState`, `DraftsState`, `update()`, or `view()`.
- Full migration is sequenced into 4 waves detailed in [docs/design/host.md](../design/host.md).

## Alternatives considered

| Alternative | Why not chosen |
|---|---|
| Strict Elm `view(&AppState)` with no `&mut DraftsState` | Requires cloning `TextEdit` buffers every frame, breaking IME composition and same-frame `Enter` submission. |
| Single `harutal-host` crate for both trait and implementation | Leaks `harutal-agent`, `harutal-llm`, `harutal-runtime`, `harutal-store`, and `toml_edit` into `harutal-app`. |
| Native `async fn` in `HostClient` trait | Not dyn-compatible in Rust; prevents `Arc<dyn HostClient>` runtime backend switching. |
| `save_config(ConfigV1)` RPC | Destroys `toml_edit` comments, loses field provenance, races across clients, and bypasses mid-session confirmations. |
| Keep `SecretString` inside `AppState` | Does not implement `egui::TextBuffer` and increases risk of cloning secrets into `UiMsg`/`Effect`/`Debug`. |
| Keep `InProcessHost` inside `harutal-app` | Duplicates actor orchestration and prevents thin-client reuse with `harutald`. |

## References

- [ADR 0002](0002-gui-framework.md) — Native GUI framework (`egui`/`eframe`)
- [ADR 0051](0051-local-harutald-daemon.md) — Opt-in local `harutald` daemon
- [docs/design/host.md](../design/host.md) — Host protocol, RPC table, multi-client CAS, and 4-wave migration plan
- [Current GUI audit diagram](../design/diagrams/gui-current-audit.puml)
- [Target MVU & host architecture diagram](../design/diagrams/gui-mvu-and-host-architecture.puml)
