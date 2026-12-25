# Milestone 3 — Runtime, Built-In Tools, and Permissions

- **Goal:** Model-written Python runs in a persistent Monty worker against the generated keyword-argument SDK, executing policy-checked `fs.*`, `shell.exec`, and read-only `context.*` tools safely with reliable process-group cancellation ([roadmap.md](../roadmap.md#L31-L40)). Follow the shared rules and Single Semantic Owner Map in [docs/plans/README.md](README.md).
- **Crates:** `harutal-runtime`, `harutal-agent` (policy, redactor, tool pipeline, built-in tools).
- **Owning specs & diagrams:** [tools.md](../design/tools.md), [security.md](../design/security.md), [ADR 0003](../adr/0003-code-mode-runtime.md), [ADR 0020](../adr/0020-code-mode-runtime-refinements.md), [ADR 0024](../adr/0024-block-aware-selfcompact.md), [ADR 0027](../adr/0027-compaction-stateful-shell-credentials-corrections.md), [ADR 0028](../adr/0028-compaction-spans-summary-recompaction-and-recovery.md), [v1-workspace-modules.puml](../design/diagrams/v1-workspace-modules.puml).

---

## Wave 0 — Monty 1.7.0 Spike & Crate Scaffolding (Serial · 1 Subagent)

**Critical risk-reducer:** Do NOT design `harutal-runtime` blind before testing the actual `monty` / `monty-pool` `1.7.0` API!

- **Tasks:**
  1. Add `monty` / `monty-pool` (`1.7.0`), `ignore` (BurntSushi `.gitignore` walker), `regex`, `globset`, `tokio` (`process`, `time`, `sync`), `nix` or `libc` (for Linux `setsid`/`setpgid` + `killpg` process-group termination) to workspace/crate `Cargo.toml`s.
  2. Run `cargo deny --all-features check` immediately and confirm all transitive licenses are allowed.
  3. Write a tiny spike test in `harutal-runtime` proving:
     - Persistent worker variable survival across two Python snippets.
     - Async host-call suspend/resume (`await tools.demo(x=1)`).
     - `asyncio.gather` fan-out queued/resolved serially in initiation order.
     - Cooperative stop + process-tree kill leaves zero orphan child processes.
     - If `monty-pool` exhibits any API mismatch vs [ADR 0003](../adr/0003-code-mode-runtime.md)/[ADR 0020](../adr/0020-code-mode-runtime-refinements.md), report it to the orchestrator immediately before Wave 1 begins.
  4. Scaffold module files in `harutal-runtime/src/` and `harutal-agent/src/{policy.rs, redactor.rs, tools/}`.

---

- **Wave 0 spike resolution:** `monty-pool 1.7.0` launches an external `monty subprocess` binary with an empty environment. Harutal therefore ships its own minimal `harutal-monty-worker` over `monty-proto`'s worker state machine, as ADR 0003's Harutal-managed-worker alternative permits; no machine-installed Monty CLI is required. `Cargo.lock` holds `salsa`, `salsa-macros`, and `salsa-macro-rules` at 0.28.5 because the newer resolver-selected macro versions do not compile Monty 1.7.0's Ruff 0.0.21 dependencies. The real-worker spike proves state persistence, direct async host futures, initiation-ordered `asyncio.gather` settlement, and process-group cleanup. As permitted by the provisional M1 trait shapes, discovery, nested binding invocation, and tool execution use boxed futures so HTTP/process cancellation and approval waits cannot be blocked by a synchronous trait boundary.
- **Monty error-surface amendment:** independent executable probes confirmed that Monty 1.7.0 rejects user exception subclasses and builtin-exception attribute assignment. With explicit user approval, ADR 0029 records the v1 projection: catchable host failures become builtin `Exception` with `TOOL_ERROR <compact JSON {code,message,details}>`; generated SDK text documents that exact envelope; `ToolCallLimit` terminates/resets the worker and remains uncatchable. No CPython fallback or second runtime is introduced.
- **TaskGroup amendment:** the real Monty 1.7.0 asyncio module exposes `gather` and `create_task` but no `TaskGroup`. With explicit user approval, ADR 0030 narrows v1 concurrency to the two available surfaces; TaskGroup returns an explicit unsupported-feature error and is not emulated. Host calls remain serialized in initiation order.
- **Review hardening:** filesystem reads/hash/validation are streamed and bounded; grep uses exact full-line matching with a 1 MiB line ceiling and 4096-byte marked match-text cap; write/edit rejects existing files over 16 MiB before reading; unified diffs are capped at 1 MiB with an omitted-byte marker. Optional SDK object fields render `NotRequired[T | None]` to match omitted-or-null serde output.

## Wave 1 — Runtime & Security/Tools Core (Parallel · 5 Subagents)

### Subagent M3-W1A: `harutal-runtime` Deterministic Python SDK Generator
- **Write scope:** `crates/harutal-runtime/src/sdk.rs`
- **Implement:**
  - Deterministic generator directly from `&[ToolDescriptor]`'s typed `ParamSpec`/`ValueType` IR → Python 3.12+ stub declarations (`TypedDict`, `Literal`, `list`, `dict`, unions) + runtime `tools.<ns>.<name>` binding definitions.
  - Strict keyword-only signatures (`async def read(*, path: str, offset: int | None = None, limit: int | None = None) -> FsReadResult: ...`), required vs optional (`| None = None`) parameters, identifier-safety fallback (`tools["ns"]["name"]`).
  - Pure-Rust `ValueType` argument validator (zero external `jsonschema` crate) rejecting unknown kwargs, missing required kwargs, mistyped values, or positional/single-dict calls with typed `ToolError(Validation)` before invoking the host tool.
  - Deterministic SHA-256 `sdk_sha256` digest.
- **Tests:** Snapshot tests of generated SDK for the full v1 tool set (10 tools), deterministic ordering/digest, positional/dict/unknown-kwarg rejection tests.

### Subagent M3-W1B: `harutal-runtime` Persistent Monty Worker & Limits
- **Write scope:** `crates/harutal-runtime/src/{worker.rs, protocol.rs, limits.rs}`
- **Implement:**
  - Per-session crash-isolated child worker process (`monty`/`monty-pool`) with zero host env vars or credentials passed to the child.
  - Host-mediated async suspend/resume binding bridge: serialize nested host calls one at a time in initiation order while accepting Python `asyncio.gather`, `asyncio.create_task`, and `TaskGroup` (returning results in input order and propagating exceptions per Python semantics).
  - Limits (all configurable within ceilings): default program timeout `300 s` (max `600 s`), **pause program clock during approval waits**, combined stdout/stderr+result output cap `64 MiB`, worker memory limit `512 MiB`, max `2048` tool calls per program (raises uncatchable `TOOL_CALL_LIMIT`), control message cap `16 MiB`.
  - Failure & Stop handling: reject new calls → cooperative stop → brief grace period → kill worker process tree; track `has_prior_program_state` so replacement triggers exactly one `runtime/reset { reason }` (`stop`, `timeout`, `output_limit`, `tool_call_limit`, `worker_exit`, `idle_eviction`, `tool_set_change`) and never duplicates resets on a fresh worker.
- **Tests:** Variable persistence across steps, `asyncio.gather` ordering & exception propagation, approval clock pause (controlled clock/gate), `TOOL_CALL_LIMIT` uncatchable, timeout/output-limit/worker-crash/Stop cleanup with zero surviving processes, `runtime/reset` exact trigger & non-duplication.

### Subagent M3-W1C: `harutal-agent` Policy Engine, Path Containment & Secret Redactor
- **Write scope:** `crates/harutal-agent/src/{policy.rs, redactor.rs}`
- **Implement:**
  - `PolicyEngine` enforcing `ReadOnly`, `WorkspaceWrite` (default), `DangerFullAccess` with deny-always-wins precedence ([security.md](../design/security.md#L16-L33)).
  - Canonical workspace path resolution: resolve `..`, follow/canonicalize symlinks before containment checks (reject symlink escapes outside workspace with `PATH_ESCAPE`), deny writes to `.git/` internals in all modes, deny reads AND writes to `$XDG_DATA_HOME/harutal/credentials.toml` in all modes.
  - `SessionGrantStore` (in-memory `HashSet<SessionGrantKey>`, cleared on mode change and session end): keyed by the typed, hashable `SessionGrantKey` enum (`ShellExec { command, resolved_cwd }` | `OutsideWorkspaceRead { tool, canonical_path }` | `OutsideWorkspaceWrite { tool, canonical_path }`) — never raw JSON, prefix, glob, family, or all-shell; grants only satisfy `Ask` and never bypass hard denials.
  - `SecretRedactor`: single host redaction pass scrubbing all resolved secret values (and common credential encodings) from tool results, shell stdout/stderr, `context.recall` output, errors, diagnostics, and logs.
- **Tests:** Full permission matrix, `..`/symlink escape attacks, `.git` write denial across all 3 modes, `credentials.toml` read+write denial even in `danger-full-access`, exact-call session grant hit/miss on modified command or cwd + clear on mode change, redaction canary tests.

### Subagent M3-W1D: `harutal-agent` Built-In Filesystem Tools (`fs.*`)
- **Write scope:** `crates/harutal-agent/src/tools/fs.rs`
- **Implement all 6 `fs.*` tools** (`ToolExecutor` / typed handlers + `ToolDescriptor`):
  - `fs.read { path, offset?, limit? }`: 1-based line offset, default limit 2000 lines, 1 MiB cap; returns raw clean UTF-8 `{ content, start_line, end_line, total_lines, truncated, sha256 }` (never injects line prefixes into `content`; slices giant single-line files `> 1 MiB` cleanly on UTF-8 char boundaries); **strictly validate text** — reject NUL/binary bytes (`NOT_TEXT`, `details.reason = "binary"`) and invalid UTF-8 (`NOT_TEXT`, `details.reason = "invalid_utf8"`), never lossy-decode!
  - `fs.list { path? }`: default `.`, sorted by name, hidden files included (`{ name, kind: file|dir|symlink, size? }`).
  - `fs.glob { pattern, path?, include_ignored? }`: workspace-relative deterministic order, cap 1000; default prunes `.git/`, **includes non-ignored dotfiles** (`.hidden(false)` in `ignore::WalkBuilder`!), honors root & nested workspace `.gitignore` including negation (no user/global ignore files) **before** applying cap; `include_ignored: true` disables `.gitignore` but still prunes `.git/`.
  - `fs.grep { pattern, path?, glob?, limit?, include_ignored? }`: Rust regex, cap 200 matches; same `.git/` + dotfiles + `.gitignore` rules before cap; skips binary/non-UTF-8 files rather than failing the search.
  - `fs.write { path, content, expected_sha256? }`: creates parent dirs inside workspace, atomic temp-in-parent-dir + `rename()` **preserving existing file mode bits** (`0755` scripts stay executable!), optional `expected_sha256` optimistic-lock guard; returns `{ bytes, lines, created, diff?, sha256 }`.
  - `fs.edit { path, old_string?, new_string?, replace_all?, edits?, expected_sha256? }`: single edit OR atomic multi-hunk `edits` batch (mutually exclusive — validate all hunks before writing so failure leaves disk untouched); reject empty `old_string` and no-op `old_string == new_string`; on multi-match report exact 1-based line numbers; on zero-match check CRLF/whitespace near-matches and include actual context lines without silent fuzzy mutation; atomic temp-in-parent-dir + `rename()` preserving mode bits; return `{ replacements, diff, first_changed_line, sha256 }`.
- **Tests:** Every fs tool in temp workspace with `.git/`, `.github/workflows/ci.yml`, `.gitignore` + nested `.gitignore` + negation, ignored `target/`, binary/NUL/invalid-UTF-8 files, giant >1 MiB single-line file, symlink escapes, `0755` mode preservation, `expected_sha256` mismatch, atomic multi-hunk rollback, multi-match line numbers, CRLF/whitespace near-miss error hints, no-op rejection, unified diff return, cap counting only non-ignored matches (covers **E5** unit/integration requirements).

### Subagent M3-W1E: `harutal-agent` `shell.exec`, `context.stats`, `context.recall` & Tool Pipeline
- **Write scope:** `crates/harutal-agent/src/tools/{shell.rs, context_read.rs, pipeline.rs}`
- **Implement:**
  - `shell.exec { command, cwd?, timeout_ms? }`: runs `/bin/bash --noprofile --norc -c <command>` in its own Linux process group (`setpgid`/`setsid`) with `stdin = Stdio::null()`, minimal non-interactive env ONLY (`PATH`, `HOME`, `USER`, `LANG`, `TMPDIR`, `SHELL`, `TERM=dumb`, `NO_COLOR=1`, `PAGER=cat`, `GIT_PAGER=cat`, `GIT_EDITOR=true`, `GIT_TERMINAL_PROMPT=0` — zero host credentials/profile sourcing), default timeout `300 s` (max `600 s`), concurrent `stdout`/`stderr` pipe draining (draining past cap to prevent 64 KiB pipe deadlocks), lossy UTF-8 decode, `\r` progress-bar frame collapsing + ANSI CSI/OSC stripping, **1/3 head + 2/3 tail line-bounded `1 MiB` cap** with exact omitted lines/bytes marker, `SIGTERM` → ~250–500 ms grace → `SIGKILL` to `-pgid` on timeout or Stop (returning partial captured output with `timed_out: true`), runs output through `SecretRedactor`.
  - `context.stats { range? }`: returns exact provider-reported `last_input_tokens: Option<u64>` (cleared on committed compaction until next response), `u64` budget state (1M/128k defaults), projected image count/bytes, `compactable` (`from`/`to` `null` when `count == 0`, exact `chars: u64`), `summaries: { count, chars }`, and optional `range` with live blocks (exact `chars` + optional lazy exact `measured_tokens`) + **intersecting** live summaries (full `block_range` + exact current `chars`).
  - `context.recall { block_id, offset?, limit? }`: read-only reconstruction from `events.jsonl` (assistant text, outer tool calls/args/results including compacted/dropped/merged blocks; shadowed `user/message`s not addressed by `block_id`; provider-hidden reasoning & image bytes omitted/placeholders), Unicode-char paging (default offset 0, default limit 8000, max 16000), `UNKNOWN_BLOCK` on unknown/uncompleted id, passed through `SecretRedactor`.
  - `ToolPipeline` implementing `BindingHost`: decode Python kwargs via `ValueType` into typed `HostToolCall` → policy check on `&HostToolCall` → approval channel (pausing program clock) → typed handler execution returning `Result<HostToolOutput, ToolError>` → redaction → `tool/call`/`tool/result` event emission (converting `ToolError::to_wire_record()` only at the Monty/JSONL boundary).
- **Tests:** Shell minimal non-interactive env (verify profile/rc NOT sourced, host secret env absent, and interactive prompt fails fast via `/dev/null` stdin), concurrent stdout+stderr heavy output (no pipe deadlock), `\r` progress-bar collapse + ANSI strip, 1/3-head + 2/3-tail line-bounded 1 MiB truncation, partial output returned on timeout, exact-call approval + Stop `SIGTERM`→`SIGKILL` kills child process tree (`sleep 60` grandchild verified dead), `context.stats` intersecting summaries & empty `compactable`, `context.recall` Unicode paging, `UNKNOWN_BLOCK`, redaction, and compacted-block recall.

---

## Wave 2 — End-to-End Code-Mode Integration & Review (Serial · 2 Subagents)

1. **M3-Integrator:** Wire `harutal-runtime` + `ToolPipeline` end-to-end: run a scripted Python program in the real Monty worker that reads files via `fs.glob`/`fs.read`, edits a Rust file via `fs.edit`, runs an approved `shell.exec`, tests `asyncio.gather`, verifies denied calls never execute, and verifies Stop leaves zero child processes.
2. **M3-Reviewer (read-only):** Security & spec audit against [tools.md](../design/tools.md) and [security.md](../design/security.md) (profile-less bash, exact-call session grants, `.git`/credentials protection, dotfiles in `fs.glob`/`fs.grep`, `NOT_TEXT`, no ambient env leaks to Monty or bash).
3. **Exit gate:** `cargo fmt --all --check`, `cargo clippy --workspace --all-targets -- -D warnings`, `cargo test --workspace`, `cargo deny --all-features check` → commit & push.
