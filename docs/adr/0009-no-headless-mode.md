# ADR-0009: Headless mode dropped in favor of `pi`

- **Status:** Superseded by [ADR-0051](0051-local-harutald-daemon.md)
- **Date:** 2026-12-21
- **Deciders:** Harutal maintainers
- **Supersedes:** none

> Superseded by [ADR 0051](0051-local-harutald-daemon.md), which introduces an opt-in local `harutald` daemon (default off) over a Unix domain socket using bounded NDJSON JSON-RPC 2.0. Remote servers, CLI runners, and ACP endpoints remain out of scope unless added by a future ADR.

## Context

An earlier scope included a headless mode for programmatic/CI runs using the same configuration as the GUI. The user has since decided that `pi` already covers that goal well and that Harutal should focus entirely on the desktop GUI experience.

## Decision

Harutal has **no headless mode**. It ships no CLI runner, no server mode, no JSON-RPC/ACP endpoint, and no CI-oriented entrypoint. The application is a GUI desktop process. Programmatic and CI use cases are delegated to `pi`.

## Consequences

- No headless configuration surface, no non-GUI auth flow, and no automation protocol need to be designed or maintained.
- Tests still run headlessly (unit/integration tests and GUI snapshot tests), but they are test harnesses, not a user-facing headless product.
- The GUI must cover all user workflows, including configuration, approvals, and session management.
- If a future user explicitly reopens this decision, a new ADR is required.

## Alternatives considered

| Alternative | Why not chosen |
|---|---|
| Keep a minimal headless CLI | Duplicates `pi` and creates a second UX/configuration contract to maintain. |
| Add a JSON-RPC server for automation | Same duplication; also expands the attack surface. |

## References

- [`pi`](https://github.com/badlogic/pi-mono) — accessed 2026-12-21
- [Vision](../vision.md)
