# ADR-0030: Monty TaskGroup deferred from the v1 concurrency surface

- **Status:** Accepted
- **Date:** 2026-12-25
- **Deciders:** Harutal maintainers
- **Amends:** [ADR 0020](0020-code-mode-runtime-refinements.md)
- **Related:** [ADR 0003](0003-code-mode-runtime.md), [design/tools.md](../design/tools.md)

## Context

ADR 0020 required host-serialized nested calls to accept `asyncio.gather`, `asyncio.create_task`, and `TaskGroup`. The real Monty 1.7.0 worker exposes `gather` and `create_task`, but its asyncio module has no `TaskGroup`. A program using that name receives a Python `AttributeError`; the earlier contract cannot be satisfied by the pinned runtime without an emulation layer.

## Decision

- V1 supports `asyncio.gather` and `asyncio.create_task`. The host accepts their concurrent call initiation, queues calls in initiation order, executes them serially, and resolves each awaitable with its own result or structured tool error.
- `asyncio.TaskGroup` is deferred from v1. It produces an explicit unsupported-feature error naming Monty's missing capability; Harutal does not emulate it and does not fall back to CPython or another runtime.
- This changes only the available Python concurrency surface. Approval clock pausing, tool-call budgets, cancellation, process-group cleanup, and deterministic result ordering are unchanged.

## Consequences

- Models must use `asyncio.gather` or `asyncio.create_task` for concurrent host-call initiation in v1.
- The generated SDK and runtime tests must not imply TaskGroup support. Real-worker tests cover the two supported surfaces and the explicit TaskGroup failure.
- A future Monty upgrade or a separately reviewed compatibility implementation can restore TaskGroup support through a new decision.

## Alternatives considered

| Alternative | Why not chosen |
|---|---|
| Emulate TaskGroup in a Python shim | Adds subtly different cancellation/exception semantics without sufficient evidence of parity. |
| Silently omit TaskGroup from documentation | Hides a real runtime limitation and makes failures harder to diagnose. |
| Switch runtime or add CPython fallback | Violates the Monty-only architecture and expands scope. |

## References

- [ADR 0003](0003-code-mode-runtime.md), [ADR 0020](0020-code-mode-runtime-refinements.md)
- [design/tools.md](../design/tools.md)
