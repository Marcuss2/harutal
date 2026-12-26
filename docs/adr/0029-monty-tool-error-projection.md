# ADR-0029: Monty builtin-exception tool error projection

- **Status:** Accepted
- **Date:** 2026-12-25
- **Deciders:** Harutal maintainers
- **Amends:** [ADR 0003](0003-code-mode-runtime.md), [ADR 0020](0020-code-mode-runtime-refinements.md)
- **Related:** [design/tools.md](../design/tools.md), [ADR 0028](0028-compaction-spans-summary-recompaction-and-recovery.md)

## Context

The v1 tool specification originally required host failures to raise a Python `ToolError(code, message, details)` with typed attributes and an `is_catchable()` distinction. Independent executable probes against the pinned Monty 1.7.0 runtime found that user-defined exception subclasses are rejected and builtin exceptions have no attribute dictionary. `monty-pool::ResumeValue::Error` likewise carries only a builtin exception type and message. The literal Python error class is therefore unavailable without changing the Monty-only runtime decision.

## Decision

- Keep Python/Monty as the only code-mode runtime; do not add CPython or another fallback.
- Convert Rust's typed `ToolError` to its existing wire record at the host boundary. For ordinary catchable failures, resume the Monty call with builtin `Exception` whose message is exactly `TOOL_ERROR <compact JSON {code,message,details}>`. The JSON object uses the canonical wire `code`, `message`, and optional `details` fields; serialization is deterministic.
- Document this envelope in the generated SDK text. Python programs use `except Exception as err:` and may parse `str(err)`; no `err.code`, `err.details`, or `err.is_catchable()` attributes are promised in v1.
- **Amendment 2026-12-26 (dogfooding).** The `tools` module also exposes a synchronous host helper `tools.parse_tool_error(message: str) -> ToolErrorRecord | None` that parses the `TOOL_ERROR <json>` envelope out of `str(err)` into its `{code, message, details?}` dict (and returns `None` for any other message). It is a synchronous `MontyObject::function`, not an async host tool: it never reaches policy, approvals, logging, or the tool-call budget. The generated SDK documents it, so the model no longer string-parses the envelope by hand.
- `ToolCallLimit` remains uncatchable: reject further calls, terminate the program/worker, and emit the corresponding reset reason instead of resuming the offending call with a catchable exception.
- Policy denial, approval denial, validation, logging, redaction, and append-only event behavior are unchanged. The narrowed surface is limited to Python exception representation.

## Consequences

- Existing Python `except Exception` handling works with the real Monty worker, while structured consumers can recover the canonical wire record from the documented message envelope.
- Code that expects attribute-based Python `ToolError` inspection must use the JSON envelope instead.
- Tests must exercise the real worker for both catchable structured errors and uncatchable tool-call-limit termination.

## Alternatives considered

| Alternative | Why not chosen |
|---|---|
| Keep the literal `ToolError` attribute contract | Monty 1.7.0 cannot represent it. |
| Return error objects instead of raising | Breaks normal Python exception semantics and existing program structure. |
| Add a CPython fallback | Violates the Monty-only runtime and expands scope/supply chain. |
| Encode only a human-readable message | Loses the deterministic code/details needed at the Python boundary. |

## References

- [ADR 0003](0003-code-mode-runtime.md), [ADR 0020](0020-code-mode-runtime-refinements.md)
- [design/tools.md](../design/tools.md)
