# ADR-0052: Official thin CLI client (`harutal-cli`) over `HostClient`

- **Status:** Accepted
- **Date:** 2026-12-30
- **Deciders:** Harutal maintainers
- **Supersedes:** none (amends [ADR-0051](0051-local-harutald-daemon.md))

## Context

[ADR 0050](0050-mvu-gui-and-host-seam.md) and [ADR 0051](0051-local-harutald-daemon.md) introduce a clean, `egui`-free `HostClient` seam (`harutal-host-proto` + `harutal-host`) so the desktop GUI and an opt-in local daemon share one host implementation. Dogfooding Harutal on its own repository and running repeatable benchmarks (such as `frontierharness.org`) require a non-GUI client that exercises the exact same session actor, event log, RLM subagents, and policy stack without duplicating logic or adding an internet-facing server.

## Decision

Harutal ships an **official thin local CLI client (`crates/harutal-cli`, binary `harutal-cli`)** built strictly on `Arc<dyn HostClient>` from `harutal-host-proto` and `harutal-host`.

1. **Thin client boundary:** `harutal-cli` has **zero `egui`/`eframe` dependencies** and owns no agent loop, config writer, or session storage logic. All operations flow through `HostClient`.
2. **Backend selection:** Default backend is `InProcessHost` (zero daemon, zero sockets). An opt-in `--daemon` flag connecting via `UnixSocketHostClient` is planned when Wave 3 (`harutald`) lands.
3. **Non-mutating runtime overrides:** CLI flags (`--permission-mode`, `--provider`, `--model`, `--reasoning`, `--rlm` / `--no-rlm`, `--max-steps`) apply **in-memory to the session/host instance** via `SessionOverrides` and never rewrite `$XDG_CONFIG_HOME/harutal/config.toml`.
4. **Permissions and non-interactive approvals:** The default permission mode remains `workspace-write`. In non-interactive mode, any `ApprovalRequired` prompt is denied immediately with an actionable notice on stderr pointing to `--permission-mode danger-full-access`. `--permission-mode danger-full-access` requires explicit opt-in.
5. **Cancellation and bounds:** `SIGINT` (`Ctrl-C`) and `--timeout-secs <N>` call out-of-band `HostClient::stop_session` and wait for durable turn settlement (timeout exits with code `124`; `TurnEndReason::Limit` from `--max-steps` / turn step limit reports `status="limit"` and exits with code `2`).
6. **Output modes:**
   - Default (human-readable): streams assistant text to stdout; writes concise status lines, tool/subagent notices, `session_id`, and the exact `events.jsonl` path to stderr.
   - `--json`: emits one NDJSON JSON object per `HostEvent` on stdout followed by a final `summary` record (`session_id`, `log_path`, `status`, `turn_end_reason`, `usage`).
7. **Self-hosting safety:** `--worker-bin <PATH>` (or `HARUTAL_MONTY_WORKER_BIN`) lets callers pin a frozen `harutal-monty-worker` binary so a delegated session building the repo does not overwrite its own live worker.
8. **Model listing (`--list-models`):** performs only `host.handshake(...)` and `host.get_config()` (no prompt, session creation, or turn) and lists configured models across providers (`provider`, `model`, `display_name`, `default`, `reasoning_levels`, `default_reasoning`) as plain text or a single `{ "models": [...] }` JSON object under `--json`, never emitting credential references or secret values. Works in both default `InProcessHost` and `--daemon` `UnixSocketHostClient` modes.
9. **Session transcript export (`harutal-cli export`):** `harutal-cli export <SESSION_ID> --format markdown|json [--include-children] [--output <PATH>]` performs only `handshake` and `HostClient::export_session` (no prompt, session creation, or turn) and works with default `InProcessHost` and `--daemon` / `--socket` (`UnixSocketHostClient` and `session.export` RPC). Zero `harutal-store` dependency remains in `harutal-cli`: store reads (`read_full_history_context_prefix`), checkpoint deduplication, lineage discovery, secret redaction, and Markdown/JSON formatting all run inside the host. Degraded sealed-history fallback attaches a visible notice in both Markdown and JSON `content`. Stdout is used by default; `--output` writes atomically via a same-directory temp file and rename.

Remote TCP/HTTP/TLS servers and ACP adapters remain out of scope unless added by a dedicated future ADR.

## Consequences

- Benchmarks, scripted runs, and self-hosting dogfood sessions exercise the exact `HostClient` contract used by the GUI and `harutald`.
- `harutal-cli` serves as a live integration check proving `harutal-host-proto` and `harutal-host` are completely independent of `egui`.
- Users can audit every delegated run directly from its printed `session_id` and append-only `events.jsonl` path (including child subagent logs when `--rlm` is enabled).

## Alternatives considered

| Alternative | Why not chosen |
|---|---|
| Throwaway dev/benchmark script wrapping `SessionActor` directly | Duplicates `HostService` wiring and does not validate the `HostClient` seam. |
| Mutate `config.toml` for CLI flags | Risks leaving dirty or dangerous settings (like `danger-full-access`) persisted after a single run. |
| Auto-approve `shell.exec` under `workspace-write` in CLI | Silently weakens permission invariants; explicit `--permission-mode danger-full-access` is clearer and safer. |

## References

- [ADR 0050](0050-mvu-gui-and-host-seam.md) — MVU GUI architecture and `HostClient` seam
- [ADR 0051](0051-local-harutald-daemon.md) — Opt-in local `harutald` daemon
- [docs/design/host.md](../design/host.md) — Host protocol and `harutal-cli` specification
