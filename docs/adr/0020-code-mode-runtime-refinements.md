# ADR-0020: V1 code-mode refinements — reset notices, keyword-argument SDK, and asyncio.gather

- **Status:** Accepted
- **Date:** 2026-12-23
- **Deciders:** Harutal maintainers
- **Amends:** [ADR 0003](0003-code-mode-runtime.md), [ADR 0017](0017-v1-bootstrap-scope.md)
- **Amended by:** [ADR 0028](0028-compaction-spans-summary-recompaction-and-recovery.md) — reset events inside compacted spans are folded; cancellation/crash recovery settles outer calls and blocks; [ADR 0029](0029-monty-tool-error-projection.md) — builtin-exception tool error projection; [ADR 0030](0030-monty-taskgroup-v1-scope.md) — TaskGroup deferred from v1
- **Related:** [design/tools.md](../design/tools.md), [design/agent-runtime.md](../design/agent-runtime.md), [design/sessions.md](../design/sessions.md)

## Context

Review of the v1 specs found three code-mode issues:

1. Python worker state survives steps but is never restored from the session log. After Stop, timeout, worker failure, idle eviction, tool-set change, or app restart, the model's projected history still shows earlier `run_code` successes, so it may reference variables that no longer exist and spend turns on `NameError`.
2. The generated SDK used a single typed dict argument (`await tools.fs.read({"path": ...})`), ported from JSON-RPC patterns. Idiomatic keyword arguments (`await tools.fs.read(path=..., limit=...)`) are more reliable and concise for Python-writing models.
3. Nested host calls are serialized in v1, but Python code may reasonably use `asyncio.gather` to fan out independent file reads. Serializing must not mean rejecting `asyncio.gather`.

## Decision

- **Worker-state reset event and notice.** Add a log-only `runtime/reset` event with `reason` in `stop`, `timeout`, `output_limit`, `tool_call_limit`, `worker_exit`, `idle_eviction`, `tool_set_change`, or `app_restart`.
  - The host appends one `runtime/reset` whenever it discards/replaces a worker that has completed prior program state, or on first session activation/request after an app restart when the log contains program state since the last reset. It never appends a reset for a fresh worker that has not run a program, and never duplicates a reset for the same lost state.
  - Projection emits a short host-owned runtime message at the reset event's position in the next request, never stored as a `user/message` and never as system/developer instructions. Text identifies the reason and states that variables, functions, and imports from earlier programs are gone, files and session history remain, and the model should re-read files or recreate values before continuing.
  - Worker state is still never restored from the session log. A reset notice never changes files, history, or prior events. The GUI may show it as a subtle runtime notice. A reset event strictly inside a compacted summary span is folded into that span; outside a span it remains, and its wire mapping is `runtime` text in a tagged suffix/user message, never a custom role (ADR 0028).
- **Idiomatic keyword-argument SDK.** Generated Python bindings accept keyword arguments matching the tool's input properties, not a single dict and not positional arguments:
  - Example: `result = await tools.fs.read(path="src/lib.rs", limit=200)`.
  - Generated declarations use keyword-only parameters (`async def read(*, path: str, offset: int | None = None, limit: int | None = None) -> FsReadResult: ...`); optional schema properties have defaults, required properties have no default. Result types remain typed dicts.
  - The host validates unknown/missing properties exactly as before and raises typed `ToolError`. Passing a dict as a positional argument is a validation error. The SDK digest covers the generated signatures.
- **Keep `asyncio.gather` working.** Python programs may schedule multiple host-call coroutines concurrently with `asyncio.gather`, `asyncio.create_task`, or `TaskGroup`. The host accepts them and executes the calls one at a time in initiation order (serialized, deterministic), resolving each awaitable with its own result or `ToolError`; `asyncio.gather` returns results in input order and propagates exceptions normally. There is no concurrency-unsupported error. An approval wait blocks the call queue; the program clock pauses while awaiting approval. Tool-call budgets count every queued call, and exceeding the budget raises uncatchable `TOOL_CALL_LIMIT`.
- **Applies to all generated bindings.** V1 built-ins and later native tools (for example memory) use the same keyword-argument convention; MCP bindings follow the SDK naming scheme in [design/mcp.md](../design/mcp.md).

## Consequences

- The model is explicitly told when variables vanish, reducing wasted turns; the notice costs a few tokens only after real resets.
- The session log records why the worker was replaced, making Stop/crash/eviction behavior inspectable.
- SDK generation and tests must cover keyword signatures and the serialized concurrent-call path rather than assuming one synchronous nested call at a time.
- No parallel host execution is introduced in v1; `asyncio.gather` is a compatibility and ergonomics requirement, not a performance feature.

## Alternatives considered

| Alternative | Why not chosen |
|---|---|
| Silently reset the worker with no notice | The model can still see old successful programs and keeps referencing stale variables. |
| Replay all prior programs to rebuild Python state | Unreliable, repeats side effects, and conflicts with the rule that persistent state is not restored from logs. |
| Reset notice as a system prompt edit | Invalidates stable-prefix/provider reasoning state; a runtime event at its position is simpler and categorical as runtime data. |
| Keep dict-argument SDK | Produces more syntax errors/tokens and is unidiomatic Python. |
| Reject concurrent binding calls | Breaks common `asyncio.gather` fan-out patterns models write; serializing avoids concurrency without rejecting the program. |

## References

- [ADR 0003](0003-code-mode-runtime.md), [ADR 0017](0017-v1-bootstrap-scope.md)
- [design/tools.md](../design/tools.md), [design/agent-runtime.md](../design/agent-runtime.md), [design/sessions.md](../design/sessions.md)
