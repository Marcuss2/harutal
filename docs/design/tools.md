# Tools and code mode (v1)

Code mode is Harutal's only tool-execution mode. The model does not receive native schemas for host tools; it receives one function tool, `run_code`, plus a generated Python SDK describing the functions available inside the program. MCP, web, memory tools, agents, task, and UI tools are post-v1 and are not registered in v1; the post-v1 `skills.load` / `skills.suggest` host tools are registered by the Skills backend.

## Tool descriptor

Every v1 host tool is described in `harutal-core` using a small typed Python-friendly schema IR (not raw JSON Schema — post-v1 MCP translates incoming JSON Schema into this IR at the `harutal-mcp` boundary, while `run_code`'s own single OpenAI wire schema stays a tiny constant in `harutal-llm`):

```rust
pub struct ToolDescriptor {
    pub name: String,              // canonical, e.g. "fs.read"
    pub display_name: String,
    pub description: String,
    pub params: Vec<ParamSpec>,    // keyword-only Python parameters
    pub returns: ValueType,        // TypedDict / primitive / list / union
    pub annotations: ToolAnnotations,
    pub version: String,
}

pub struct ParamSpec {
    pub name: String,
    pub ty: ValueType,
    pub required: bool,
    pub description: String,
}

pub struct FieldSpec {
    pub name: String,
    pub ty: ValueType,
    pub required: bool,
    pub description: String,
}

pub enum ValueType {
    Str,
    Int,
    Float,
    Bool,
    Any,
    Literal(Vec<String>),                           // -> Literal["file", "dir", "symlink"]
    List(Box<ValueType>),                           // -> list[T]
    Dict(Box<ValueType>),                           // -> dict[str, T]
    Object { name: String, fields: Vec<FieldSpec> },// -> TypedDict
    Union(Vec<ValueType>),                          // -> A | B
}

pub struct ToolAnnotations {
    pub read_only: bool,
    pub destructive: bool,
    pub idempotent: bool,
    pub open_world: bool,
}
```

Descriptions are shown to the model as documentation only. A descriptor cannot grant permission; annotations inform policy and UI, never replace it.

## The model-visible tool

The only function tool advertised to the LLM is `run_code`:

```json
{
  "name": "run_code",
  "description": "Execute a Python 3 program that calls the generated tools SDK and returns a JSON result. The code argument must be Python source, never JavaScript.",
  "parameters": {
    "type": "object",
    "properties": {
      "code": { "type": "string", "description": "Python 3 source code." },
      "timeout_ms": { "type": "integer", "minimum": 1 }
    },
    "required": ["code"],
    "additionalProperties": false
  }
}
```

The program timeout defaults to 300,000 ms and is capped at 600,000 ms. `run_code` accepts Python 3 source only; there is no language switch, so the tool description and harness prompt both state explicitly that JavaScript and other languages are unsupported (ADR 0003). The full generated SDK is a system-prompt section. No provider-hosted tools are ever advertised; all host tools are code-mode bindings subject to host policy.

## Generated SDK

`harutal-runtime` generates deterministic Python declarations from the active descriptors. Bindings are async and take **keyword arguments** matching the tool's input properties — not a single dict argument and not positional arguments (ADR 0020):

```python
from typing import TypedDict

class FsReadResult(TypedDict):
    content: str
    start_line: int
    end_line: int
    total_lines: int
    truncated: bool
    sha256: str

async def read(*, path: str, offset: int | None = None, limit: int | None = None, end_line: int | None = None) -> FsReadResult: ...
```

Inside a program, tools are accessed through the `tools` namespace and called with keywords:

```python
result = await tools.fs.read(path="src/lib.rs", limit=200)
```

Example batched repository inspection inside one `run_code` program (read-only tools run with no approval prompts even for `permissions="read-only"` reviewers):

```python
import asyncio

status, diff, commits = await asyncio.gather(
    tools.git.status(),
    tools.git.diff(staged=False, context_lines=3),
    tools.git.log(limit=10),
)
lines = await tools.fs.read(path="src/lib.rs", offset=20, end_line=60)
hits = await tools.fs.grep(
    pattern="fn main",
    paths=["src", "crates"],
    before_context=2,
    after_context=2,
)
```

- Canonical names use `namespace.name`; bindings use `tools.<namespace>.<name>` when both are safe Python identifiers, otherwise subscript form `tools["ns"]["name"]`. Built-ins including `git.status`/`git.diff`/`git.log`/`git.show` are all safe identifiers (`tools.git.status`, ...).
- Required `ParamSpec` entries (`required: true`) become required keyword-only parameters; optional entries (`required: false`) get `| None = None` defaults (`None` meaning omitted). Unknown, missing, mistyped, or positional dict arguments fail pure-Rust `ValueType` validation with a typed `ToolError` before the tool runs (no external JSON-Schema validator crate required).
- The SDK is deterministic for a given tool set; its digest is recorded in `request/header`. The SDK is the model's source of truth for names, arguments, required fields, and result shapes.
- A successful call resolves to the typed `HostToolOutput` matching the descriptor's `returns` type (converted to Python values by Monty). Rust's typed `thiserror` `ToolError` enum (which wraps `CompactionError` and carries exact variant fields like `NotTextReason`, `BlockRange`, `PathBuf`, `ToolName` — `ImageError` and `ProviderError` are separate domain error enums and never mixed into `ToolError`) is converted to its wire record at the Monty boundary. Monty 1.7.0 cannot subclass `Exception` or attach attributes to builtin exceptions, so a catchable failure raises builtin `Exception` with the deterministic message `TOOL_ERROR <compact JSON {code,message,details}>`, as decided by ADR 0029. Programs catch it with `except Exception as err:` and call the synchronous host helper `tools.parse_tool_error(str(err))`, which returns the parsed `{code, message, details?}` dict (or `None` for a message that is not an envelope); there is no Python `err.code`, `err.details`, or `err.is_catchable()` attribute. Permission denials (`PermissionDenied`, `ApprovalDenied`) never execute the tool and remain logged. Exceeding the tool-call budget produces `TOOL_CALL_LIMIT` and terminates/resets the worker rather than resuming the call, so it cannot be caught.

## Code runtime contract

```rust
pub trait CodeRuntime: Send + Sync {
    async fn run(&self, spec: RunSpec, bindings: BindingHost) -> RunOutcome;
}

pub struct RunSpec {
    pub program: String,
    pub cwd: PathBuf,
    pub timeout: Duration,
    pub limits: RunLimits,          // output bytes, memory, tool calls
    pub state_owner: SessionId,     // persistent Monty worker per session
}

pub enum RunOutcome {
    Success { value: Option<ProgramValue>, logs: String },
    Failure { kind: RunFailureKind, message: String, logs: String },
}
```

`RunFailureKind` covers `exception`, `timeout`, `abort`, `worker_exit`, `invalid_output`, `output_limit`, and `protocol`. A program failure is an outcome returned to the agent loop, not a host panic. The runtime streams redacted, bounded `program/output` chunks (`stdout`/`stderr`, at most 64 KiB per event) to the session event sink while the program runs; live output follows the program output cap, held-back partial-secret suffixes flush before `program/end`, and no output is written after settlement. `program/output` is human-facing progress only and is never projected into the next model request: the bounded outer `run_code` result remains the sole model-facing text, and a failing program includes its bounded captured logs in that failure result (Stop remains typed `CANCELLED`). The worker's short print flush interval (5 ms) may batch burst prints into one chunk, and pending output always flushes before a suspension or program end so a wait never hides it. Tool-call starts/settles, approval waits, and suspension points are streamed the same way; the final outcome remains bounded.

### Persistent worker

- Python via Pydantic Monty (`monty`/`monty-pool`) is the only runtime and language (ADR 0003). There is no fallback runtime and no selector.
- One worker is owned by one session and reused across steps so variables survive. It is idle-evicted and discarded on stop, worker failure, tool-set change, or session end. Persistent state is untrusted and never restored from the event log. When a worker with prior program state is discarded/replaced, or on app restart when the log holds prior program state, the host appends `runtime/reset { reason }` and the next request receives a short host runtime notice that variables/imports are gone (ADR 0020).
- Monty has no ambient host filesystem, process, or network access. The only host effects are through `tools.*` bindings using Monty's async host-call suspend/resume protocol; stdout/stderr are captured separately from control traffic.
- The worker runs in a child process for crash isolation. It does not receive host environment variables or credentials. V1 does not add an OS process sandbox around the worker.
- On timeout, cancel, output limit, or tool-call limit, the host rejects new calls, requests cooperative stop, waits briefly, then kills the worker process tree and settles pending calls as cancelled.

## Limits

Defaults are user-configurable within the maxima:

| Limit | Default | Notes |
|---|---|---|
| Program timeout | 300 s | Includes nested tool waits; approval waits pause the program clock |
| Max program timeout | 600 s | Ceiling for model-requested `timeout_ms` |
| Program output | 64 MiB | Combined logs + result; exceeding aborts the program |
| Worker memory | 512 MiB | Runtime heap limit plus process backstop |
| Tool calls per program | 2048 | Includes failures and denials |
| Control message size | 16 MiB | Per binding request/response |
| Shell command timeout | 300 s | Per `shell.exec`; max 600 s |
| Shell process priority | `low` | `limits.shell_priority` (`low` \| `normal`); `low` runs the child process group at `nice +10` and, on Linux, under `ionice -c 2 -n 7 -t` (ADR 0048) |
| Shell output | 1 MiB | Captured 1/3 head + 2/3 tail on UTF-8 line boundaries (after `\r` progress collapse & ANSI strip); marker names omitted lines & bytes |
| Model-visible tool result | 64 KiB | Larger values are truncated 1/3 head + 2/3 tail on UTF-8 line boundaries in model projection; log retains up to 1 MiB |

The host executes binding calls one at a time in v1. Python programs may still start multiple calls concurrently with `asyncio.gather` or `asyncio.create_task`: the host queues them in initiation order, executes them serially, and resolves each awaitable normally. `asyncio.gather` returns results in input order and propagates exceptions per normal Python semantics; it is never rejected merely for concurrency. Monty 1.7.0 does not expose `asyncio.TaskGroup`, so TaskGroup is deferred from the v1 surface and produces an explicit unsupported-feature error rather than emulation or a fallback runtime (ADR 0030). An approval wait blocks the queue while the program clock pauses.

## Policy and approvals

Policy runs in the host before any tool executes, using the descriptor, canonical name, arguments, session workspace, and permission mode. Deny wins; a denied call never reaches the tool.

### Permission modes

| Mode | Read inside workspace | Write inside workspace | `shell.exec` | Outside workspace |
|---|---|---|---|---|
| `read-only` | allow | deny | deny | deny |
| `workspace-write` (default) | allow | allow | ask | ask |
| `danger-full-access` | allow | allow | allow | allow |

- `workspace-write` approvals support **Allow once**, **Allow for session**, and **Deny**. A session grant is keyed by a typed, hashable `SessionGrantKey` enum (`ShellExec { command, resolved_cwd }` | `OutsideWorkspaceRead { tool, canonical_path }` | `OutsideWorkspaceWrite { tool, canonical_path }`) matching only the exact canonicalized target represented by the approval card — never raw unnormalized JSON, a prefix, glob, command family, or all-shell grant. Resolved secrets are redacted in the card display, but the grant binds the raw canonical arguments. Any different arguments re-prompt. Session grants live in memory, are logged, are cleared at session end and on permission-mode changes, and only satisfy the approval gate; they never bypass hard denials or path containment. There are no persistent standing grants in v1.
- Approval requests show the tool, exact arguments (including the full shell command and cwd) without truncation, with resolved secret values redacted, and a plain-language reason. The UI is host-rendered, never built from tool output. A pending approval pauses the program clock; Stop cancels it and settles the call as denied/cancelled.
- No approval times out automatically in v1; it waits for the user or Stop. `danger-full-access` is an explicit user choice visible in the session header.
- An approval or allowlist never bypasses path containment: symlinks are resolved and escapes outside the workspace are rejected.

### Tool-specific rules

- `fs.read`, `fs.list`, `fs.glob`, `fs.grep`: read-only, confined to the workspace in `read-only` and `workspace-write`; outside paths require approval in `workspace-write` and are allowed in `danger-full-access`. `fs.glob` and `fs.grep` prune `.git/`, include non-ignored dotfiles/hidden files by default (matching `fs.list`, e.g. `.github/`, `.cargo/`, `.gitignore`), and honor workspace `.gitignore` files (root and nested, standard gitignore semantics including negation; no user/global ignore files) by default; `include_ignored: true` includes `.gitignore`d paths but still prunes `.git/`. `fs.read` returns raw clean UTF-8 text (never mangling `content` with line-number or hash prefixes so Python programs can parse it directly), rejects binary/NUL or invalid-UTF-8 content with typed `NOT_TEXT` (`details.reason: "binary" | "invalid_utf8"`) and never lossy-decodes, and handles giant single-line files (`> 1 MiB`) cleanly on UTF-8 char boundaries; `fs.grep` skips binary/non-UTF-8 files rather than failing the search. With `paths` (mutually exclusive with `path`, 1–64 entries) `fs.grep` searches multiple workspace-confined files/directories in deterministic sorted order and is `Allow` in all modes for those inside-workspace paths (outside-workspace `paths` are rejected, never approved); `before_context`/`after_context` (`0..=20`) attach preceding/following lines when non-zero (ADR 0054). `fs.read` also accepts `end_line` (1-based inclusive, mutually exclusive with `limit`) (ADR 0054) and `force` (optional bool, default `false`, ADR 0059). Inside Python, `tools.fs.read` always returns full UTF-8 `content`; when finalizing outer `run_code` stdout, verbatim dumps (`>= 512` bytes) of unchanged `(sha256, content)` already live in an earlier non-compacted block (from an earlier printed `fs.read` or verbatim `fs.write`) are replaced with an omission notice unless `force=True`, and large (`>= 4,096` bytes) non-verbatim outputs containing unchanged live reads get a trailing `[note: ...]`.
- `fs.write`, `fs.edit`: writes in `workspace-write` inside the workspace are allowed; outside paths require approval. Writes to `.git` internals are denied by default in all modes. Atomic writes create the temp file in the target's parent directory (avoiding cross-filesystem `EXDEV`) and preserve existing file mode bits (e.g. `0755` executables) before `rename()`.
- `git.status`, `git.diff`, `git.log`, and `git.show`: strictly read-only repository inspection (`ToolAnnotations { read_only: true, destructive: false, idempotent: true, open_world: false }`), always `Allow` with **zero approval prompts** in `read-only`, `workspace-write`, and `danger-full-access`, including inside linked `git worktree` workspaces (ADR 0054). Pathspec arguments are confined to the workspace (rejecting `..` escapes, absolute paths outside the workspace, and symlink escapes) and passed after `--`; revision arguments (`rev`, `base`, `target`) reject empty strings, leading `-`, whitespace, NUL, and control characters. Git mutations (`stage`, `commit`, `checkout`, `reset`, `push`, etc.) are not in `tools.git.*` and remain under `shell.exec` policy.
- `shell.exec`: denied in `read-only`, approval-gated in `workspace-write`, allowed without approval in `danger-full-access`. It runs `/bin/bash --noprofile --norc -c <command>` as a child process under the user's account (no OS sandbox in v1) with `stdin` attached to `/dev/null` (so interactive prompts fail fast instead of hanging) and a minimal non-interactive environment (`PATH`, `HOME`, `USER`, `LANG`, `TMPDIR`, `SHELL`, plus `TERM=dumb`, `NO_COLOR=1`, `PAGER=cat`, `GIT_PAGER=cat`, `GIT_EDITOR=true`, `GIT_TERMINAL_PROMPT=0` — zero credential values and no profile/rc sourcing). `stdout` and `stderr` are drained concurrently (draining past the 1 MiB cap to avoid pipe deadlocks), decoded lossily as UTF-8, cleaned of `\r` progress-bar frames and stray ANSI escape sequences, and truncated 1/3 head + 2/3 tail on UTF-8 line boundaries with an exact omitted lines/bytes marker. cwd defaults to the workspace and must stay inside it unless approved/danger mode. On timeout or Stop, the host sends `SIGTERM` to the child process group (`-pgid`), waits a brief grace period (~250–500 ms) for lockfile cleanup, then sends `SIGKILL` to `-pgid`; timeouts return partial captured `stdout`/`stderr` with `timed_out: true`. Under the default `limits.shell_priority = "low"` the child process group is reniced to `nice +10` immediately after spawn (`setpriority_pgrp`, best-effort: `ESRCH`/`EPERM` are ignored) and, on Linux with an `ionice` helper present, spawned as `ionice -c 2 -n 7 -t /bin/bash --noprofile --norc -c <command>` so builds stay in the background without starving on lock files; `ionice` `exec`s bash in place, so the pid, process group, exit codes, and group termination are unchanged, and a host without `ionice` runs `/bin/bash` directly. `limits.shell_priority = "normal"` spawns `/bin/bash` at the host's own priority (ADR 0048).
- `context.stats`, `context.compact`, `context.recall`, and `context.source`: host-local context operations; `context.recall` and `context.source` are read-only; all are always allowed subject to the runtime/tool-call limits. `context.source` returns bounded, redacted original user-message reference data (never a new instruction) with state `live`/`summarized`/`archived`, and returns typed `UNKNOWN_SOURCE`, `SOURCE_KIND_MISMATCH`, or `SOURCE_UNAVAILABLE` instead of empty text. Compaction rules are in [agent-runtime.md](agent-runtime.md).

## Built-in tools (v1)

| Tool | Arguments | Result |
|---|---|---|
| `fs.read` | `{path, offset?: int, limit?: int, end_line?: int, force?: bool}` (1-based line offset, default limit 2000 lines; `end_line` is 1-based inclusive and mutually exclusive with `limit`, must be `>= 1` and `>= offset`; `force=True` bypasses outer-output live-file deduplication) | `{content, start_line, end_line, total_lines, truncated, sha256}`; raw UTF-8 text (no injected line prefixes); max 1 MiB read/truncated (line boundary when `>= 1` line fits, UTF-8 char boundary for giant single lines); binary/NUL/non-UTF-8 returns typed `NOT_TEXT` and no content; outer `run_code` stdout deduplicates unchanged live verbatim dumps (`>= 512` bytes) unless `force=True` (ADR 0059) |
| `fs.list` | `{path?: str}` (default `.`) | `{entries: [{name, kind: "file" \| "dir" \| "symlink", size?}]}` sorted by name; hidden files included |
| `fs.glob` | `{pattern: str, path?: str, include_ignored?: bool}` | `{paths: [str], truncated}` workspace-relative paths, deterministic order, cap 1000; default prunes `.git/`, includes non-ignored dotfiles, and honors `.gitignore` before the cap |
| `fs.grep` | `{pattern: str, path?: str, paths?: [str], glob?: str, limit?: int, include_ignored?: bool, before_context?: int, after_context?: int}` (`path` and `paths` mutually exclusive; `paths` has 1–64 workspace-confined entries; `before_context`/`after_context` in `0..=20`) | `{matches: [{path, line, text, before?, after?}], truncated}`; Rust regex; cap 200 matches; `before`/`after` present only when the respective context bound is `> 0` (each line capped at 4096 bytes + `…` and redacted); `paths` is confined to the workspace in all modes; default prunes `.git/`, includes non-ignored dotfiles, and honors `.gitignore`; skips binary/non-UTF-8 files |
| `fs.write` | `{path: str, content: str, expected_sha256?: str}` | `{bytes: int, lines: int, created: bool, diff?: str, sha256: str}`; creates parent directories inside workspace; atomic temp-in-parent-dir + `rename()` preserving existing mode bits; optional `expected_sha256` optimistic-lock guard |
| `fs.edit` | `{path: str, old_string?: str, new_string?: str, replace_all?: bool, edits?: [{old_string, new_string, replace_all?}], expected_sha256?: str}` | `{replacements: int, diff: str, first_changed_line: int \| null, sha256: str}`; single edit OR atomic multi-hunk `edits` batch (mutually exclusive; all hunks validate or file stays untouched); rejects empty `old_string` and no-op `old_string == new_string`; multi-match error reports exact 1-based line numbers; zero-match error checks CRLF/whitespace near-matches and shows actual context without silent fuzzy mutation; atomic write preserving mode bits |
| `git.status` | `{include_untracked?: bool, limit?: int}` (`include_untracked` default `true`; `limit` default 200, `1..=10_000`) | `{branch: str \| null, head_oid: str \| null, detached: bool, ahead: int \| null, behind: int \| null, staged: [{path, status}], unstaged: [{path, status}], untracked: [str], truncated}` from `git status --porcelain=v2 --branch -z`; `status` is git's single-letter code (`M`, `A`, `D`, `R`, `C`, `T`, `U`); `limit` caps each bucket independently |
| `git.diff` | `{base?: str, target?: str, staged?: bool, paths?: [str], stat_only?: bool, context_lines?: int, max_bytes?: int}` (`staged=True` mutually exclusive with `base`/`target`; `target` requires `base`; `context_lines` `0..=20` default 3; `max_bytes` `1..=1_048_576` default 262144; `paths` non-empty workspace-confined pathspecs after `--`) | `{files: [{path, status, insertions, deletions}], patch: str \| null, truncated, total_bytes}`; `base` alone = base vs worktree, `base`+`target` = `base..target`, `staged` = index vs HEAD, none = worktree vs index; `patch` is `null` when `stat_only=True`, else UTF-8-boundary-capped at `max_bytes`; `total_bytes` is full raw patch byte count |
| `git.log` | `{limit?: int, rev?: str, path?: str, stat?: bool}` (`limit` default 20, `1..=200`; `rev` validated revision; `path` workspace-confined pathspec after `--`) | `{commits: [{oid, short_oid, author, timestamp, subject, files_changed?, insertions?, deletions?}], truncated}`; author date `%aI` as RFC 3339 millis; `author` is `%an <%ae>`; stat fields present iff `stat=True` |
| `git.show` | `{rev?: str, path?: str, stat_only?: bool, max_bytes?: int}` (`rev` default `"HEAD"`, validated and peeled with `^{commit}`; `max_bytes` `1..=1_048_576` default 262144) | `{oid, short_oid, author, timestamp, subject, body, files: [{path, status, insertions, deletions}], patch: str \| null, truncated, total_bytes}`; `patch` is `null` when `stat_only=True` |
| `shell.exec` | `{command: str, cwd?: str, timeout_ms?: int}` | `{exit_code: int \| null, stdout: str, stderr: str, timed_out: bool}`; `/bin/bash --noprofile --norc -c <command>` with `stdin=/dev/null`, non-interactive minimal env, concurrent pipe drain, `\r` progress collapse + ANSI strip, 1/3-head + 2/3-tail 1 MiB line-bounded cap, `SIGTERM`→grace→`SIGKILL` process-group kill, partial output preserved on timeout |
| `context.stats` | `{range?: {from: str, to: str}, limit?: int, offset?: int}` (`limit` default 40, max 200; `offset` default 0; both require `range`; range endpoints must be completed blocks, an unknown endpoint is `UNKNOWN_BLOCK` like `context.compact`; reads the active checkpoint without decompressing sealed history, and legacy single-file logs directly; archived `user_sources` lookup is best-effort on bare calls) | exact provider-reported `last_input_tokens: u64 \| null` and `last_cached_input_tokens: u64 \| null` (both cleared on committed compaction until next response), token-weighted `session_cache` and `since_compaction_cache` (`{input_tokens, cached_input_tokens, requests}` from `usage` events that reported cache telemetry; session never resets, since-compaction resets on committed compaction; rate is summed cached / summed input, requests without telemetry excluded), budget state (`u64` `context_window`, `output_limit_tokens`, `effective_input_tokens`, ratios), projected image count/bytes, compactable block summary `{from?,to?,count,chars,tool_results}` (`from`/`to` `null` when `count == 0`), live-summary aggregate `{count,chars}`, and optional top-level `user_sources: {sources: [{seq, state, chars?}], count, truncated}` (value-free, ascending, capped at 64, redacted Unicode `chars`, covering live, summarized, and resolved archived user messages; omitted from `context.compact`); with `range`, adds totals (`chars`, `tool_results` over the whole interval), `blocks_total`, `blocks_offset`, `truncated`, one page of per-block rows `{id, turn_id?, chars, measured_tokens?, tool_results, tools, preview}` inside the interval, plus summary rows `{block_range, chars, user_sources, user_source_count, user_sources_truncated}` for every live summary intersecting the interval (`user_sources` lists up to 64 shadowed user-message seqs in the summary closure); zero approximate token estimates |
| `context.compact` | `{ranges?: [{from: str, to: str, drop_tool_results?: bool, remove_block?: bool, summary?: str}], drop_images_before?: "block N" \| "active"}` | updated `context.stats` aggregate value (`last_input_tokens: null` until next provider response) plus `chars_freed` (exact projected characters removed by this compaction); at least one of `ranges`/`drop_images_before`; ranges select live blocks and whole live summaries by block range (non-overlapping ranges may leave untouched blocks between them; unknown/uncompleted endpoints are rejected, never clamped); a previously removed completed block id is still a valid `"block N"` cutoff and `"active"` cuts before the active user message; a range sets at least one action; `remove_block` requires a non-empty summary (`<= max_summary_chars`, default `128,000`) strictly smaller in exact Unicode characters than everything removed (selected blocks, summaries, folded user/reset content — or any valid summary when the span shadows images); a model `remove_block` range selecting the first compactable unit (`from == "block 0"`, whether live `block 0` or leading `[summary block 0–N]`) absorbs the protected-free non-compactable head prefix (never silently swallowing an unselected live summary) and refreshes `AGENTS.md` if changed on disk; spans never cross the protected user message; no-effect calls return typed `NOOP_COMPACTION`; partial summary overlap, missing/oversized/non-shrinking summaries, range, image, and protection errors are `ToolError` (rules in [agent-runtime.md](agent-runtime.md)) |
| `context.recall` | `{block_id: str, offset?: int, limit?: int}` (Unicode-character offset, default 0; default limit 8000, max 16000 per call) | `{block_id, text, offset, total_chars, truncated}`; deterministic rendering of the block's original model-visible content from the append-only log (assistant text, tool call names/arguments, tool results), including blocks already dropped/removed by compaction (shadowed `user/message`s stay in the log/GUI and are not addressed by `block_id` in v1); reads the active checkpoint first and lazily verifies only the sealed segment containing a shadowed block (missing/damaged history is an explicit typed I/O error, never `UNKNOWN_BLOCK` or empty text); provider-hidden reasoning items and image bytes are omitted/rendered as placeholders; unknown or uncompleted blocks return typed `UNKNOWN_BLOCK`; output is redacted and treated as untrusted tool output |
| `context.source` | `{seq: int, offset?: int, limit?: int}` (0-based event seq of an original `user/message`, discoverable via `tools.context.stats()["user_sources"]`; Unicode-character offset default 0; default limit 8000, max 16000) | `{source, state, tag, text, offset, total_chars, truncated, redacted, warning?}`; `state` is `{kind: "live" \| "summarized" \| "archived", summary_seq?, block_range?}` (derived from `ActiveCompactionMap` transitive closure); returns bounded, redacted original user-message text (`[image omitted]` for images) with a host `<historical-user-source ...>` tag marking it as reference data, never a new instruction; when `state` is `live`, populates optional `warning` naming where the message already sits (`in block N`, `immediately before block N`, or `in the current active turn`) (ADR 0059); reads active history first and lazily verifies the sealed segment for archived sources (missing/damaged history is typed `SOURCE_UNAVAILABLE`, never empty); unknown seq returns `UNKNOWN_SOURCE` and a non-user event returns `SOURCE_KIND_MISMATCH` (both pointing to `tools.context.stats()` / `user_sources`); read-only and scoped to the current session |

Tools are added only when policy, result shape, limits, and cancellation are specified.

Filesystem bounds are explicit and fail closed rather than approximating results. `fs.read` streams hashing/validation and retains only the selected bounded window. `fs.grep` evaluates the regex against each complete line; a valid text line over 1 MiB returns typed validation naming the path, line, and limit, while returned match text is capped at 4096 bytes with a trailing `…` marker (the match is still reported). `fs.write` and `fs.edit` reject an existing file over 16 MiB before reading it. Returned unified diffs are capped at 1 MiB and end with `[diff truncated: N bytes omitted]` when necessary. `tools.git.*` children run `git` directly via `tokio::process::Command` (never `bash -c`) with workspace cwd, `--no-pager`, `GIT_OPTIONAL_LOCKS=0`, `GIT_NO_LAZY_FETCH=1`, hooks/fsmonitor/pager disabled, `--no-ext-diff`/`--no-textconv` on diffs, minimal non-interactive environment, concurrent pipe drain, 30 s default timeout, `SIGTERM`→grace→`SIGKILL` process-group termination on timeout or Stop (Stop returns `CANCELLED`), 8 MiB metadata cap (overflow fails closed with `IO`), UTF-8-boundary `max_bytes` patch capping, and `SecretRedactor` on every returned string and error (ADR 0054).

## Rendering and truncation

- File reads/edits render as file cards; edits include a diff; shell renders command + stdout/stderr + exit/timeout status; program cards show the Python source, live `program/output` chunks, nested tool calls, and result/error. Live program output is log/UI only and never duplicates logs into model projection; reopening replays the same durable chunks once.
- Large tool results are bounded in the session log (1 MiB) and truncated **1/3 head + 2/3 tail on UTF-8 line boundaries** in the model projection (64 KiB) with a clear marker naming omitted lines & bytes; the original tool process output is bounded per tool above.
- Block footers: each outer `run_code` result is truncated to the model-visible 64 KiB (1/3 head + 2/3 tail, line-bounded) cap first; then the final outer result of a completed tool-step block gets an immutable bare block-id footer `[block 14]` (no approximate token counts). The footer is included before the result is ever sent, never truncated or rewritten, and omitted when the block is shadowed/removed. A result replaced by `drop_tool_results` emits a recoverable placeholder naming the block id, call id, and original seq instead of content+footer; multiple outer results in one block get only one footer, on the last result (ADR 0024/0028; [agent-runtime.md](agent-runtime.md)).
- `context.recall` returns redacted original block text reconstructed from the log, not live tool output or image bytes; `context.source` returns redacted original user-message text with `[image omitted]` placeholders and a host historical-source tag; callers page with `offset`/`limit` and must treat both as untrusted data. Only explicit user reattachment promotes source text into a new user instruction.
- Image input is a user-message attachment handled by the GUI/store/LLM layers, not a host tool; no tool can read, attach, or return images in v1. No audio, video, MCP, web, or UI-ask tools exist in v1.

## Tests

- SDK generation snapshots and naming with keyword-only signatures; positional/dict arguments rejected; typed error throwing; tool-call limit cannot be caught; `asyncio.gather`/task fan-out serialized by the host with ordered results and normal exception propagation.
- Each fs tool: relative/absolute paths, `..` and symlink escapes, `.git` protection, read-only mode, workspace-write/outside approval, `fs.read` raw content/`start_line`/`end_line`/`sha256`/giant-single-line UTF-8 truncation/`NOT_TEXT` for binary/NUL/invalid UTF-8; `fs.write`/`fs.edit` mode preservation (`0755` stays executable), `expected_sha256` optimistic-lock rejection, unified `diff` return, atomic multi-hunk `edits` rollback on hunk failure, multi-match line-number reporting, CRLF/whitespace near-miss diagnostics, no-op/empty `old_string` rejection; `fs.glob`/`fs.grep` default `.git`/`.gitignore` pruning with `include_ignored`, cap accounting, and binary skipping; `fs.grep` multi-`paths` (mutual exclusion, 1–64 cap, workspace escape/symlink rejection, de-duplication) and `before_context`/`after_context` bounds + exact lines; `fs.read` `end_line` inclusive ranges, `limit` conflict, `0`/`< offset` errors, EOF clamping, and 1 MiB cap.
- Shell: approval flow (once/session/deny), session grant matches only identical command+cwd (changed args re-prompt; grants cleared on mode change/session end), `stdin=/dev/null` fail-fast on interactive prompts, minimal non-interactive env (no credentials, no profile/rc sourcing), concurrent stdout/stderr drain without pipe deadlock, `\r` progress-bar collapsing + ANSI stripping, 1/3-head + 2/3-tail line-bounded 1 MiB cap, lossy UTF-8 decoding, cwd containment, 300 s default timeout returning partial output + `timed_out: true`, `SIGTERM`→grace→`SIGKILL` process-group kill on timeout and Stop, and low process priority (`limits.shell_priority = "low"`: `nice >= 10` for the shell and its children, Linux `ionice -p` best-effort prio 7 where `ioprio_set` is permitted, a missing `ionice` path still running commands, `normal` keeping the host nice value, and group termination still killing grandchildren) (ADR 0048).
- Git (`tools.git.*`, ADR 0054): all four tools against real temp repos and linked `git worktree`s (branch/HEAD/detached/staged/unstaged/untracked/ahead-behind status; diff worktree/staged/`base`/`base..target`/`stat_only`/`context_lines`/`max_bytes` truncation; log `limit`/`rev`/`path`/`stat`/`truncated`; show commit/`path`/`stat_only`); option-injection revisions (`-c`, `--exec`, `--output`) rejected as `VALIDATION`; path escapes (`..`, outside absolute, symlink outside) rejected; non-git workspace typed error; `SecretRedactor` on patch/subject/body/author/paths/errors; zero approval prompts and `Allow` in `read-only`, `workspace-write`, and `danger-full-access`; timeout and Stop kill child git processes.
- Runtime: persistence across steps, worker crash/restart, timeout, output limit, memory/tool-call limits, approval wait pauses clock, cancellation settles pending calls, and `runtime/reset` notices with reasons (including app restart and eviction). Live `program/output` events stream stdout/stderr before completion, failure, timeout, Stop, or a worker crash; repeated prints and large output are chunk-bounded; a secret split across print fragments is redacted before any live or durable event; failure results carry bounded captured logs while `program/output` is absent from the next model request and replay shows each chunk once.
- Context tools: stats exact provider usage (`last_input_tokens: null` after compaction) & exact current chars (`from`/`to` null when empty, intersecting summary rows, lazy `measured_tokens`), ratios, range totals/rows/previews, summary rows, image counts/bytes, `drop_images_before` validation/protection (including previously removed block ids and `"active"`), inclusive range operations, summary selection/merge/partial-overlap rejection, head absorption (first compactable unit `from == "block 0"`, first messages, prior summaries not silently swallowed when starting after them, if-and-only-if, protected boundaries, `AGENTS.md` refresh on head replacement), non-overlapping separated ranges allowed, unknown/uncompleted/overlap/reversed/empty range rejection, valid/invalid compact batches (including missing/oversized `> max_summary_chars`/non-shrinking exact-char summaries and `NOOP_COMPACTION`), atomic failure, zero-tool-call blocks, multiple outer calls, and `context.recall` paging, `UNKNOWN_BLOCK`, redaction, image/reasoning placeholders, and recall of compacted/removed/merged blocks. Follow the behavioral matrix in [compaction-behavioral-tests.md](compaction-behavioral-tests.md).


## Post-v1: RLM subagent and swarm tools (`tools.agents.*`, `tools.swarm.*`, ADR 0049)

Enabled by default (`agent.subagents_enabled = true`). When disabled, `tools.agents.*` and `tools.swarm.*` are omitted from the generated Python SDK and harness prompt, and any direct invocation fails closed with `PERMISSION_DENIED`.

- **`tools.agents.spawn_rlm(prompt, name?, role?, context?, model?, reasoning?, workspace="inherit"|"worktree", fork=False, board=True, resume?, permissions?, compact_handoff=False, max_steps=None, timeout_ms?)`** — always non-blocking (no `wait` parameter); starts or resumes a full recursive Harutal child session with its own Monty Python worker and policy-checked tools bounded by the caller's permission mode, and immediately returns `{ agent_id, name, role, status, model, reasoning, workspace, branch, permission_mode, board }`. `max_steps` defaults to `limits.subagent_default_max_steps` (`80` by default). Optional `role` (`SubagentRole` nutype: surrounding ASCII spaces trimmed (newlines/tabs never trimmed away), trimmed non-empty single line `<= 120` Unicode characters, rejecting control characters and line/paragraph separators) advertises what the worker owns on the peer roster; invalid roles fail with `VALIDATION`. `role` is persisted on `SubagentLineage.role`, omitted from JSON when `None`, and fixed at initial spawn. `Your roster role` reaches the child prompt only when `board=True`; with `board=False`, `role` is metadata only and never reaches the child — worker instructions belong in `prompt`. Every optional parameter accepts `None` as equivalent to omission (nulls stripped before typed decode). Colliding `name` values auto-deduplicate (`name`, `name-2`, …) and return the resolved `name` (`"lead"` and `"all"` remain reserved for board addressing).
  - `context` accepts any JSON-compatible Python value (`None`, `bool`, `int`, finite `float`, `str`, `list`, `dict` with `str` keys) up to `limits.subagent_max_data_bytes` (default `8 MiB`). Invalid values return `ToolError::Validation` naming the exact path and runtime type (for example `context.rows[3].data is bytes, expected a JSON type`). Payloads `<= 64 KiB` store inline in events; larger payloads offload to `BlobStore`. In child sessions, `context` is injected as top-level Python variable `context` (`None` when omitted) via payload references on `subagent/spawned` (`context_ref`), not `memory.session`. Within a live worker `context` is only bound when not already present, so mutations across `run_code` programs survive; on worker respawn and cold resume it is re-hydrated from the latest non-null `context_ref`. The child prompt carries only constant-size shape metadata (`DataShape` + byte size, no value preview) reflecting the effective context. `context` is fixed at initial spawn (omitted on `resume`).
  - `workspace="worktree"` creates an isolated git worktree under `<xdg_state>/worktrees/<child_id>` on branch `harutal/<root_short>/<name>` and exports `CARGO_TARGET_DIR=<worktree>/target` by default (`limits.worktree_cargo_target = "isolated"`), automatically setting `RUSTC_WRAPPER=<sccache>` when `sccache` is on `PATH`. `limits.worktree_cargo_target = "shared"` opts into sharing `<root>/target` for non-overlapping crates/serial builds.
  - `fork=True` copies the parent prefix cut strictly at the last completed `turn/end` (excluding the current in-flight turn) including `system/message` and `instructions/snapshot`; fresh and fork child logs backfill any missing initial `system/message` and `instructions/snapshot` before turn start so `<project-instructions>` is always projected. `resume=<agent_id>` appends a follow-up `prompt` to an existing child in the same tree (`fork` and `resume` are mutually exclusive). On `resume`, `name`, `role`, `context`, `workspace`, and `board` are fixed: omit them (or pass `None`); passing non-null values fails with `VALIDATION`. `compact_handoff=True` forces compaction on a model swap during resume.
  - Saving Settings with `rlm_enabled = false` on `agent.subagent_model` is never blocked (safety kill-switch): Settings shows a non-blocking warning while spawning without explicit `model=` fails closed with `VALIDATION`. Toggling `agent.subagents_enabled` or editing `agent.system_prompt` applies immediately on next request via `UpdateSettings` without the route/compaction confirmation modal (starting a new `OriginIdentity`).
  - `permissions` can narrow a child below the caller's active `permission_mode` (`read-only`, `workspace-write`, `danger-full-access`) and rejects escalation.
  - `board=True` (default) records `BoardParticipation::Joined` and prepends a compact active peer roster (`name` + `role` of other non-cancelled `Joined` peers in the root tree, sorted by roster name, excluding self) to the child's initial prompt; `board=False` records `BoardParticipation::Isolated` on child lineage and never receives the roster block. Peers refresh the roster via `tools.agents.list_agents()`.
- **`tools.agents.get_result(agent_id)`** — reads a child session's latest settled turn result by exact `agent_id` (`{ agent_id, name, status, text, data, branch, diff_summary, usage, duration_ms }`, hydrating `data` as native Python from inline storage or `BlobStore`). While the child is actively running a turn, returns `status: "running"` — including after `resume` when an earlier turn already settled (`text`/`data` then still hold the latest settled result, so callers must poll until `status != "running"` or rely on reactive settlement notices before reading a follow-up result; `text`/`data` are `None` only when no turn has settled yet).
- **`tools.agents.cancel(agent_id)`** — scoped cancellation of one child session and its descendants via its `CancelToken` without cancelling the caller or sibling workers.
- **`tools.agents.set_result(value)`** — stores any JSON-compatible Python value (`<= 64 KiB` inline, `> 64 KiB` `BlobStore`-offloaded) returned hydrated as native Python via `tools.agents.get_result(agent_id)`. Path + runtime type are reported on validation errors.
- **`tools.agents.list_models()`** — read-only discovery returning RLM-enabled, tool-calling models with a single unambiguous copyable `selector` (`display_name` when unique, `provider/display_name` when colliding), plus `provider`, `is_default`, `reasoning_levels`, `default_reasoning`, `context_window`, `image_input`, and `max_concurrent_requests`.
- **`tools.agents.list_agents()`** — read-only inspection returning `{ agents, tree_usage }`: `agents` lists child sessions in the root tree, each including `agent_id`, `name`, `role`, `depth`, `active`, `status` (including `budget_exhausted`), `board` (`"joined"`/`"isolated"`), `model`, `model_configured`, `reasoning`, `workspace`, `branch`, `permission_mode`, per-child cumulative `usage` (`UsageStats` summed from all top-level `usage` events in that child's full session log across sealed and active segments), and live zero-transcript heartbeat fields (`steps`, `elapsed_ms`, `last_tool`). Top-level `tree_usage` is exact `UsageStats` summed across the root session plus all descendants (each descendant counted once).
- **`tools.swarm.post(body, reply_to?)`** — validates that `reply_to` (when supplied) names an existing `SwarmPostId` on the root board (unknown ids fail with `ToolError::Validation` / wire `VALIDATION` and append nothing), appends a `swarm/post` event (with optional `reply_to` persisted and omitted from JSON when `None`) to the root session's durable Swarm Board, parses `@lead`, `@all`, and `@<name>` mentions, returns `{ post_id, seq, mentions }`, and delivers them reactively to addressed `Joined` sessions (including `reply_to` in the delivered board notice). Only available when `board=True` (`board=False` fails with `PERMISSION_DENIED`).
- **`tools.swarm.read(since_seq?, limit=50, for_me=False, reply_to?)`** — reads Swarm Board history deterministically from the single root append-only session log (across all segments), ordered by ascending `seq` with `limit` (default `50`) applied after filters and `since_seq` keeping `seq > since_seq`. Entries are `{ seq, post_id, author_session_id, author, body, mentions, reply_to? }`. `for_me=True` keeps posts authored by the caller, mentioning the caller (`@lead` for root, `@<name>` for a child) or `@all`, or replying directly (`reply_to`) to a post authored by the caller. `reply_to=<post_id>` returns that target post plus its transitive `reply_to` replies in `seq` order (returning an empty `posts` list when `<post_id>` is unknown); `for_me` and `reply_to` compose when both are given. Only available when `board=True` (`board=False` fails with `PERMISSION_DENIED`). (There is no blocking wait tool in `tools.swarm.*`; idle sessions wake reactively on unread posts or settlement notices.)

**Tree token budget (`limits.subagent_tree_max_tokens`, default `None` = unlimited):** Once total tree tokens (`tree_usage.input_tokens + tree_usage.output_tokens`) reach or exceed the cap (`>=`), further `spawn_rlm` calls (including `resume`) fail with typed `ToolError::BudgetExceeded` (`BUDGET_EXCEEDED`, catchable) and autonomous board wakeups are rejected without starting LLM turns (see [agent-runtime.md](agent-runtime.md)).
