# ADR-0003: Code-mode language and runtime

- **Status:** Accepted

> **V1 scope (ADR 0017, amended by ADR 0020):** Python + Monty, persistent worker per session in the single-agent v1 build; program state never restored, with a `runtime/reset` notice when it is lost; keyword-argument SDK; host-serialized nested calls that still accept `asyncio.gather`; 16 MiB control messages, no approval timeout, no OS process sandbox yet.
- **Date:** 2026-12-21
- **Decided:** 2026-12-22
- **Deciders:** Harutal maintainers
- **Supersedes:** none
- **Amended by:** [ADR 0020](0020-code-mode-runtime-refinements.md) — reset notices, keyword-argument SDK, asyncio.gather support

## Context

Code mode is Harutal's only tool-execution mode. The model writes a program that calls host tools through a generated SDK. The runtime must be fast, fit a desktop installer, work on Linux/macOS/Windows, isolate model-written code, support async host tool calls and cancellation, and provide enough Python to be useful to agents. The research is in [code-mode-runtime.md](../research/code-mode-runtime.md) and [rlm-teams-compaction.md](../research/rlm-teams-compaction.md).

## Decision

Use **Python as the only code-mode language**, executed by **Pydantic Monty** (`monty` + `monty-pool`) in a **persistent, crash-isolated worker subprocess per agent** under Harutal's OS sandbox.

- **Only language: Python.** The generated SDK and `run_code` expose Python only. JavaScript/TypeScript, Node, QuickJS, and other languages are out of scope; there is no language setting or second SDK.
- **Only runtime: Monty.** Monty is a language-level sandbox: no filesystem, network, environment, process, FFI, or C-extension access unless the host explicitly exposes a function or mount. Host tools are async host functions; the host dispatches every call through policy, approval, logging, and the session log. Harutal pins the Monty crates and ships the Monty worker binary for each target platform.
- **No fallback runtime and no silent fallback.** If Monty rejects unsupported Python syntax, stdlib, packages, or features, the runtime returns a typed error naming the missing capability; it never retries the program in CPython or another runtime. CPython, PyO3-embedded CPython, QuickJS, Node/V8, RustPython, and Wasmtime tiers are out of scope; there is no backend selector or opt-in fallback setting.
- **Persistent worker per agent is the only state model.** Each live agent owns one Monty worker whose variables (including RLM context) survive across steps. A worker is never shared between agents, is idle-evicted after a timeout, and is discarded/replaced on cancellation, sandbox-policy change, tool-set change, worker failure, or session end. There is no fresh-per-call mode. Persistent state is untrusted and is never restored from a session log. Whenever a worker with prior program state is discarded or replaced (including app restart), record a `runtime/reset` event and inject a short runtime notice into the next request so the model knows its variables/imports are gone (ADR 0020).
- **Worker launch and process isolation.** The worker runs under the OS sandbox. Verify that `monty-pool`'s worker launch can run inside Harutal's OS-sandbox wrapper; if not, run the `monty` crate inside a Harutal-managed sandboxed worker process.
- **Execution contract.** A streaming event sink carries logs, tool-call start/settle, approval waits, and suspension points; the final result stays bounded. Approval waits pause the program clock and have a separate approval timeout; session token/cost/wall-clock budgets still apply. Failure kinds are orthogonal: `exception`, `timeout`, `abort`, `worker_exit`, `invalid_output`, `output_limit`, `protocol`, and `sandbox_unavailable`. Defaults: 120 s timeout (600 s ceiling), 64 MiB combined output, 512 MiB memory, 2048 tool calls per program, 10 parallel tool calls, and 128 MiB control message.

## Consequences

- Harutal ships the Monty worker binary for each target platform (macOS x86_64/arm64, Linux glibc/musl x86_64/aarch64, Windows x86_64/arm64).
- Monty supports a Python 3.15 subset, not full CPython: third-party packages and `sys.path`/site-packages do not exist, and stdlib modules such as `enum`, `contextlib`, `struct`, `inspect`, `logging`, `traceback`, `uuid`, and `urllib` are absent, along with user-defined exception classes, async generators, and async comprehensions. Agents will hit these limits. Unsupported-feature errors must name the missing capability and direct the model to rewrite the program in the supported subset or use a host tool; no fallback runtime exists.
- Monty is young 1.x software. Pin the version (starting with 1.7.0 stable; evaluate 1.8 betas separately), track upstream issues, and maintain a Monty compatibility/upgrade suite. Validate the supported Python subset with Harutal evals and measure unsupported-feature failure rates.
- Persistent workers must be managed carefully: idle eviction, discard on cancellation, sandbox-policy change, tool-set change, worker failure, or session end. Persistent state is untrusted and never restored from a session log.
- Configuration has no `runtime.language`, `runtime.backend`, `runtime.mode`, or `runtime.fallback_on_unsupported`; Python/Monty/persistent is fixed. The GUI shows the fixed runtime and exposes limits and lifecycle timing.
- The worker's stdout/stderr is captured and capped; Monty's binding events are carried separately from program output. The worker's language-level sandbox has no ambient authority, and the worker still runs in an OS-sandboxed subprocess for crash isolation and defense in depth.
- No CPython bundling, JavaScript runtime, Node, or Wasmtime tier is required or supported. Adding any of them would require superseding this ADR.

## Alternatives considered

| Alternative | Why not chosen |
|---|---|
| CPython subprocess fallback | Would provide full syntax/stdlib/packages, but adds a second runtime, bundling/licensing work (`python-build-standalone` MPL-2.0 or PSF-2.0 source build), and an unsupported-feature branch. Rejected as scope creep; Python/Monty is the only runtime. |
| JavaScript via QuickJS-NG / Node | Adds a second language, SDK, and runtime; QuickJS lacks Node/npm and Node's permission model/vm are not security boundaries. Rejected as scope creep. |
| CPython via PyO3 in-process | No isolation for untrusted code; a C-extension crash or memory corruption takes down the GUI; GIL serializes. |
| Wasmtime + WASM runtime | Strong isolation but adds a compiler/runtime layer and host-callback complexity; no second runtime in v1. |
| Fresh worker per call | Cheapest isolation, but loses variables and makes RLM context-as-variable awkward; the persistent worker per agent is the chosen model. |
| RustPython / Boa | Not production-ready or incomplete conformance. |

## References

- [Code-mode runtime research](../research/code-mode-runtime.md) — accessed 2026-12-21; decision update 2026-12-22
- [Monty security model](https://pydantic.dev/docs/monty/concepts/security/)
- [Monty Rust quickstart](https://pydantic.dev/docs/monty/quickstart/rust/)
- [Monty resource limits](https://pydantic.dev/docs/monty/concepts/resource-limits/)
- [Monty limitations](https://pydantic.dev/docs/monty/limitations/)
- [Recursive Language Models paper](https://arxiv.org/abs/2512.24601)
