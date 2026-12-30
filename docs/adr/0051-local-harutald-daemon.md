# ADR-0051: Opt-in local `harutald` daemon over NDJSON JSON-RPC 2.0

- **Status:** Accepted
- **Date:** 2026-12-30
- **Amended:** 2026-12-31 (added the 3-tier `build_version()` handshake check with `HostError::VersionMismatch` and the `harutald` Linux StatusNotifierItem tray icon via `ksni`, `--no-tray`, and schema-driven `daemon.tray_icon`)
- **Deciders:** Harutal maintainers
- **Supersedes:** [ADR-0009](0009-no-headless-mode.md)

## Context

[ADR 0009](0009-no-headless-mode.md) dropped headless mode so Harutal would stay a single desktop GUI process. Dogfooding and long-running multi-agent work have since surfaced two concrete needs that a pure single-process GUI cannot satisfy:

1. **Detachable session execution.** Users want to close the GUI window while active sessions and RLM subagents continue running, then reopen the GUI and reattach cleanly.
2. **Same-machine client-server preparation.** Running the host behind a narrow local IPC boundary prepares Harutal for future remote hosting and ACP adapters without pulling TCP, TLS, HTTP, or internet-facing attack surface into the codebase today.

Four independent architecture reviews evaluated the proposed local daemon design and identified critical requirements around frame sizing vs. image defaults (`DEFAULT_MAX_IMAGE_BYTES = 10 MiB`, `DEFAULT_MAX_MESSAGE_IMAGE_BYTES = 20 MiB` in `crates/harutal-config/src/schema/mod.rs:64-68`), reliable event delivery (`broadcast::Sender` silently drops lagged messages), out-of-band `Stop`, multi-client conflict resolution, Unix socket security, and credential handling.

## Decision

Harutal introduces an **opt-in local single-user daemon binary (`harutald`)** communicating over a **local Unix domain socket** using **bounded NDJSON JSON-RPC 2.0**.

**Default is OFF:** `InProcessHost` remains the default mode with zero daemon processes, zero sockets, and no background server. Remote TCP/TLS/SSH transports and ACP/benchmark adapters are explicitly deferred to future ADRs.

### 1. Wire protocol and bounded framing

- **Format:** Newline-delimited JSON-RPC 2.0 (`serde_json::to_string` + `\n`, where embedded newlines inside JSON strings are escaped as `\n`).
- **Pre-allocation frame cap:** Readers wrap the stream in `AsyncReadExt::take(max_frame_bytes + 1)` *before* buffering a line; `AsyncBufReadExt::read_line` must never allocate unboundedly. The effective limit is negotiated during `host/handshake` (default **4 MiB** for control/chunk frames, hard max **16 MiB**).
- **Large payloads never ride inside a single RPC frame:**
  - User images and binary blobs upload/download via chunked `blob.put_chunk` / `blob.get_chunk` RPCs (≤ 1–2 MiB raw bytes base64-encoded per chunk, SHA-256 verified on commit). `SendMessage` passes `Vec<StagedBlobRef>`, not raw bytes or inline base64.
  - Long-session snapshots paginate via `SnapshotChunk` frames (≤ 4 MiB each) keyed by a snapshot generation token.
- **Transport agnostic:** The codec operates over any `AsyncRead + AsyncWrite`, so a future ADR can layer SSH forwarding, TLS, or ACP without rewriting `HostService` or `harutal-app`.

### 2. Reliable event delivery and priority cancellation

- **Durable vs. transient events:** Every durable event carries a full `EventEnvelope` (`Seq` + `Timestamp` + `SessionEvent`). Transient `StreamDelta` events are coalesced per `(session_id, turn_id, step_id, channel)` under backpressure.
- **Subscribe-before-snapshot (gap-free):** `subscribe_session` registers the subscriber *before* capturing `snapshot_last_seq` and returning paginated `SnapshotChunk`s. The client deduplicates any buffered envelope with `seq <= snapshot_last_seq`.
- **Per-subscriber bounded `mpsc` (no silent drops):** `HostService` does **not** use `tokio::sync::broadcast` for durable events. Each subscriber gets a bounded `mpsc` channel. If a slow subscriber overflows, the host drops queued durable envelopes for that subscriber and emits `HostEvent::ResyncRequired { session_id, last_seq }`, triggering a paginated snapshot catch-up from `last_seq`.
- **Out-of-band priority cancellation:** `session.stop` and `models.cancel_refresh` execute immediately on the connection reader task *outside* the per-session serialized command queue, calling `CancelToken::cancel()` directly so "Stop always works" holds even while a turn, approval wait, compaction, or retry sleep is active.
- **Request/generation correlation:** Every RPC carries a JSON-RPC `id`, and model refreshes / snapshots carry a monotonic `generation: u64` so stale responses are ignored after cancellation or reconnect.

### 3. Multi-client concurrency resolution

Multiple local clients (e.g., two GUI windows) may attach to one `harutald` instance simultaneously. Conflicts are resolved without CRDTs or distributed locks using Harutal's append-only session log and optimistic concurrency (CAS):

- **Composer drafts:** Strictly client-local (`DraftsState`); never synced over IPC.
- **Observation fan-out:** All attached clients receive every durable `EventEnvelope` and coalesced `StreamDelta` for subscribed sessions.
- **`SendMessage`:** Carries `expected_last_seq: Option<Seq>`. If another client appended first, the host rejects the stale send with `HostError::StaleSession { expected, actual }` so the losing client refreshes and keeps its local draft.
- **`DecideApproval`:** Serialized by `ApprovalId` inside `SessionActor`. First decision wins, settles the approval, and broadcasts `ApprovalDecided`; a racing second decision receives `HostError::ApprovalAlreadyResolved { approval_id }`.
- **`Stop` (`session.stop`):** Out-of-band and idempotent; cancels active work and broadcasts `TurnEnd(Interrupted)`.
- **`apply_config_edit`:** Carries `base_revision: ConfigRevision`. Stale edits receive `ConfigCommitOutcome::StaleRevision`; successful writes broadcast `HostEvent::ConfigUpdated`.
- **`open_workspace`:** Client-scoped view filter; never closes another client's running `SessionActor`s.

### 4. Local socket security, lifecycle, and threat model

- **Threat model:** Local single-user Unix domain socket. Same-UID peers on the machine can connect; this is explicitly accepted for single-user desktop workflows and future local clients. Optional controller-token FD binding is noted as an additive future tightening.
- **Socket path:**
  1. `$XDG_RUNTIME_DIR/harutal/daemon.sock` when `$XDG_RUNTIME_DIR` is set.
  2. Fallback: `$XDG_STATE_HOME/harutal/run/daemon.sock` when `$XDG_RUNTIME_DIR` is unset. **Never** shared `/tmp`.
  3. Validate `sun_path` length `<= 104` bytes before calling `bind` (fail with a clear error rather than panicking or truncating).
- **Directory and permissions:** Open/create the socket directory with mode `0700`, `O_NOFOLLOW`, and verify directory ownership matches the current UID before binding. Bind `daemon.sock` with mode `0600`.
- **Single-instance lock & stale-socket cleanup:** Acquire an exclusive `flock` on `daemon.lock` in the same `0700` directory *before* unlinking any UID-owned stale `daemon.sock`.
- **Peer authentication:** Verify connecting peers via `SO_PEERCRED` (using `rustix`, preserving `#![forbid/deny(unsafe_code)]` — zero `unsafe` in Harutal) and reject mismatched UIDs immediately.
- **Handshake mismatch guard:** `host/handshake` exchanges `{ protocol_version, harutal_version, pid, xdg_data_dir, xdg_config_dir, max_frame_bytes }`. A client refuses to attach if `protocol_version`, `harutal_version`, `xdg_data_dir`, or `xdg_config_dir` mismatch. Exact `harutal_version` equality is enforced on both sides and returns `HostError::VersionMismatch { client, server }` (JSON-RPC code `-32012`) with an actionable `restart harutald` message.
  - **3-tier `build_version()`:** `harutal-host-proto::build_version()` is computed at build time from `CARGO_PKG_VERSION`, `PROFILE`, git state, and `HARUTAL_RELEASE`. (1) A clean tagged release (`PROFILE = release`, clean tree, exact `v<CARGO_PKG_VERSION>` tag) or `HARUTAL_RELEASE=1` reports bare `CARGO_PKG_VERSION` (for example `0.1.0`). (2) A non-release `release` build (off-tag or dirty) reports `CARGO_PKG_VERSION+<short-sha>` (or `CARGO_PKG_VERSION+<short-sha>.dirty.<hash8>` when dirty). (3) A local `debug` build reports `CARGO_PKG_VERSION+dev.<short-sha>.<tree-hash8>`, where `<tree-hash8>` is the first 8 lowercase hex characters of SHA-256 over `git status --porcelain` plus `git diff HEAD` (or over `clean` when the tree is clean). When `git` or `.git` is unavailable, builds fall back to `+dev.unknown` (debug), `+unknown` (non-release release), or bare `CARGO_PKG_VERSION` (`HARUTAL_RELEASE=1`). The client also verifies the server's returned `harutal_version` matches its own build.
- **Exclusive session ownership:** Running `InProcessHost` against a session already locked by `harutald` (or vice versa) returns typed `HostError::SessionOwnedElsewhere` rather than corrupting or deadlocking `session.lock`.
- **Credentials and secrets:**
  - Zero `get_credential` RPC exists; credentials are write-only (`save_credential` / `delete_credential`).
  - Credential IPC buffers are zeroized on drop on both client and daemon sides; raw JSON-RPC frames containing credential RPCs are never logged or traced.
  - **`env:` credential caveat:** `env:<VAR>` references resolve inside `harutald`'s process environment, not the connecting GUI's environment. GUI/Settings surfaces this provenance note when daemon mode is active.
- **Idle actor eviction:** `harutald` keeps running sessions, sessions awaiting approval, and recently viewed sessions live, and may evict idle unsubscribed `SessionActor`s (shutting down their Monty worker) after a configurable idle TTL; re-subscribing reloads cleanly from the append-only session log.
- **Linux system tray (`ksni`):** `harutald` optionally exposes a Linux `StatusNotifierItem` (`org.kde.StatusNotifierItem` + `com.canonical.dbusmenu`) tray icon via `ksni` (`zbus ^5`). It renders a procedural Harutal Pinch H ARGB32 pixmap (no runtime asset dependency), shows a live tooltip (`Harutal daemon v<build_version>` plus `Idle` or `N active sessions · M approvals pending`), and offers `Open Harutal` (detached `harutal-app`, passing `--daemon` only when that binary supports it), a read-only status line (active sessions / pending approvals / socket path), `Stop all sessions` (cascading Stop across active sessions), and `Quit daemon` (graceful shutdown that removes the icon). The tray is controlled by the schema-driven `daemon.tray_icon: bool` setting (default `true`) and the `harutald --no-tray` flag (which always disables it). When no D-Bus session bus or `StatusNotifierWatcher` is available (SSH, CI, tests), `harutald` prints one concise stderr info line and keeps running headless.

## Consequences

- Users can opt into `harutald` to keep long-running agent sessions and RLM trees alive across GUI restarts without changing `harutal-app`'s MVU core ([ADR 0050](0050-mvu-gui-and-host-seam.md)).
- Default desktop execution remains zero-daemon `InProcessHost`, keeping startup, debugging, and packaging simple.
- [ADR 0009](0009-no-headless-mode.md) is superseded: Harutal now permits an opt-in local daemon socket for the desktop GUI and an official thin local CLI client (`harutal-cli`, [ADR 0052](0052-thin-cli-client.md)) over `HostClient`. Public/internet-facing servers and ACP endpoints remain out of scope until a dedicated future ADR decides otherwise.
- Detailed RPC schemas, error codes, and the 4-wave rollout live in [docs/design/host.md](../design/host.md).

## Alternatives considered

| Alternative | Why not chosen |
|---|---|
| Keep single-process only (ADR 0009 unchanged) | Cannot detach GUI from running sessions/subagents or share a host across two windows. |
| Length-prefixed binary/JSON-RPC framing | Harder to inspect/debug with standard Unix tools and unnecessary when NDJSON with `take(cap + 1)` handles escaping and bounds cleanly. |
| TCP / HTTP loopback server with bearer token | Wider attack surface (local ports, CORS, token persistence) and no `SO_PEERCRED` kernel peer verification. |
| `tokio::sync::broadcast` for durable events | Silently drops events on lag, violating the append-only event-log authority invariant. |
| Inline base64 images inside `SendMessage` | Exceeds a 16 MiB frame cap under default `20 MiB` per-message image limits (~26.7 MiB base64). |
| CRDTs or pessimistic session locks for multi-client | Heavy complexity for no gain; append-only `Seq` + optimistic CAS + client-local drafts resolve every real race cleanly. |

## References

- [ADR 0009](0009-no-headless-mode.md) — Superseded single-process decision
- [ADR 0050](0050-mvu-gui-and-host-seam.md) — MVU GUI architecture and `HostClient` seam
- [docs/design/host.md](../design/host.md) — Host protocol specification and conformance test suite
- [Target MVU & host architecture diagram](../design/diagrams/gui-mvu-and-host-architecture.puml)
