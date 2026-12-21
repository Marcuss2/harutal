# ADR-0003: Code-mode language and runtime

- **Status:** Proposed
- **Date:** 2026-12-21
- **Deciders:** Harutal maintainers
- **Supersedes:** none

## Context

Code mode is Harutal's only tool-execution mode. The model writes a program that calls host tools through a generated SDK. The runtime must be fast, fit a desktop installer, work on Linux/macOS/Windows, isolate model-written code, support async host tool calls and cancellation, and provide enough Python/JavaScript to be useful to agents. The research is in [code-mode-runtime.md](../research/code-mode-runtime.md) and [rlm-teams-compaction.md](../research/rlm-teams-compaction.md).

## Decision

- **Default agent-facing language: Python.** It is the natural language for tool orchestration and data shaping, and the best Rust-native sandbox is Python-first.
- **Default runtime: Pydantic Monty** (`monty` + `monty-pool`), running model programs in crash-isolated worker subprocesses under Harutal's OS sandbox. Monty is a language-level sandbox: no filesystem, network, environment, process, FFI, or C-extension access unless the host explicitly exposes a function or mount. Host tools are exposed as async host functions; the host dispatches every call through policy, approval, logging, and the session log.
- **Fallback runtime: CPython in a sandboxed subprocess** for programs that need full syntax/stdlib/third-party packages. Use `python -I -S`, a dedicated control channel, OS sandboxing, and kill the process tree on timeout/cancel. Do **not** embed CPython with PyO3 for untrusted code.
- **Optional JavaScript: QuickJS-NG via `rquickjs`** in a separate worker process, with no Node APIs or npm. Not part of v1 unless enabled; Node subprocess is an opt-in compatibility backend only.
- **Execution state:** a **persistent worker per agent is the default** for Python/Monty so that variables (including RLM context) survive across steps; idle workers are evicted after a timeout. A per-call fresh worker is a per-agent/per-call option for untrusted or one-shot work. A persistent worker is discarded on cancellation, sandbox-policy change, tool-set change, worker failure, or session end. (The research recommended fresh-per-call as the safest default; Harutal deviates because RLM's context-as-variable pattern needs retained state, and Monty's language-level sandbox plus crash-isolated worker keeps the risk bounded.)
- **No silent fallback.** If a Monty program fails on an unsupported feature, return a typed error naming the limitation and suggest CPython or a simpler program. Auto-fallback to CPython is never a silent rerun of side effects; it is an explicit per-run or per-agent choice.
- **No Wasmtime tier in v1.** Revisit for a hardened/multi-tenant tier.

## Consequences

- Harutal ships the Monty worker binary for each target platform (macOS x86_64/arm64, Linux glibc/musl x86_64/aarch64, Windows x86_64/arm64). Verify that `monty-pool`'s worker launch can run inside Harutal's OS-sandbox wrapper; if not, run the `monty` crate inside a Harutal-managed sandboxed worker.
- Agents will sometimes write Python that Monty does not support (missing stdlib modules, user-defined exception classes, async generators, third-party packages). The error message must name the missing capability and the fallback path.
- CPython is a compatibility floor. Bundling `python-build-standalone` (MPL-2.0) needs license review; v1 can require a user-configured interpreter path or defer bundling until a PSF-2.0 build is available.
- QuickJS on Windows via MSVC is experimental upstream; verify before promising JS on Windows.
- The runtime emits a streaming event sink for logs, tool-call start/settle, approval waits, and suspension points; the final result stays bounded.
- Approval waits pause the program execution clock and have a separate approval timeout. The session's token/cost/wall-clock budgets still apply.
- Failure kinds are orthogonal: `exception`, `timeout`, `abort`, `worker_exit`, `invalid_output`, `output_limit`, `protocol`, `sandbox_unavailable`.

## Alternatives considered

| Alternative | Why not chosen |
|---|---|
| CPython via PyO3 in-process | No isolation for untrusted code; a C-extension crash or memory corruption takes down the GUI; GIL serializes. |
| Node/V8 (deno_core or Node subprocess) as default | Heavy dependency/binary, no sandbox in deno_core, Node permission model/vm are not security boundaries; DSH uses Node but Harutal can do better. |
| Boa | Experimental, incomplete conformance; not recommended. |
| QuickJS as default | Excellent small JS runtime, but no Node/npm and the best sandbox is Python-first; kept optional. |
| Wasmtime + WASM runtime | Strong isolation but adds a compiler/runtime layer and host-callback complexity; future hardened tier. |
| RustPython | Not production-ready; no CPython C-extension compatibility. |
| Fresh-per-call only | Cheapest isolation but loses variables and makes full RLM awkward; kept as an option, not the default. |

## References

- [Code-mode runtime research](../research/code-mode-runtime.md) — accessed 2026-12-21
- [Monty security model](https://pydantic.dev/docs/monty/concepts/security/)
- [Monty Rust quickstart](https://pydantic.dev/docs/monty/quickstart/rust/)
- [Monty resource limits](https://pydantic.dev/docs/monty/concepts/resource-limits/)
- [Python `-I` isolated mode](https://docs.python.org/3/using/cmdline.html)
- [CPython audit hooks are not a sandbox](https://docs.python.org/3/library/sys.html#sys.addaudithook)
- [rquickjs](https://crates.io/crates/rquickjs)
- [Recursive Language Models paper](https://arxiv.org/abs/2512.24601)
