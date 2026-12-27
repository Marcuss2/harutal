# Tools and code mode (v1)

Code mode is Harutal's only tool-execution mode. The model does not receive native schemas for host tools; it receives one function tool, `run_code`, plus a generated Python SDK describing the functions available inside the program. MCP, web, skills, memory tools, agents, task, and UI tools are post-v1 and are not registered in v1.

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

async def read(*, path: str, offset: int | None = None, limit: int | None = None) -> FsReadResult: ...
```

Inside a program, tools are accessed through the `tools` namespace and called with keywords:

```python
result = await tools.fs.read(path="src/lib.rs", limit=200)
```

- Canonical names use `namespace.name`; bindings use `tools.<namespace>.<name>` when both are safe Python identifiers, otherwise subscript form `tools["ns"]["name"]`. V1 built-ins are all safe identifiers.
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

`RunFailureKind` covers `exception`, `timeout`, `abort`, `worker_exit`, `invalid_output`, `output_limit`, and `protocol`. A program failure is an outcome returned to the agent loop, not a host panic. The runtime streams logs, tool-call starts/settles, approval waits, and suspension points to the session event sink while running; the final outcome remains bounded.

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

- `fs.read`, `fs.list`, `fs.glob`, `fs.grep`: read-only, confined to the workspace in `read-only` and `workspace-write`; outside paths require approval in `workspace-write` and are allowed in `danger-full-access`. `fs.glob` and `fs.grep` prune `.git/`, include non-ignored dotfiles/hidden files by default (matching `fs.list`, e.g. `.github/`, `.cargo/`, `.gitignore`), and honor workspace `.gitignore` files (root and nested, standard gitignore semantics including negation; no user/global ignore files) by default; `include_ignored: true` includes `.gitignore`d paths but still prunes `.git/`. `fs.read` returns raw clean UTF-8 text (never mangling `content` with line-number or hash prefixes so Python programs can parse it directly), rejects binary/NUL or invalid-UTF-8 content with typed `NOT_TEXT` (`details.reason: "binary" | "invalid_utf8"`) and never lossy-decodes, and handles giant single-line files (`> 1 MiB`) cleanly on UTF-8 char boundaries; `fs.grep` skips binary/non-UTF-8 files rather than failing the search.
- `fs.write`, `fs.edit`: writes in `workspace-write` inside the workspace are allowed; outside paths require approval. Writes to `.git` internals are denied by default in all modes. Atomic writes create the temp file in the target's parent directory (avoiding cross-filesystem `EXDEV`) and preserve existing file mode bits (e.g. `0755` executables) before `rename()`.
- `shell.exec`: denied in `read-only`, approval-gated in `workspace-write`, allowed without approval in `danger-full-access`. It runs `/bin/bash --noprofile --norc -c <command>` as a child process under the user's account (no OS sandbox in v1) with `stdin` attached to `/dev/null` (so interactive prompts fail fast instead of hanging) and a minimal non-interactive environment (`PATH`, `HOME`, `USER`, `LANG`, `TMPDIR`, `SHELL`, plus `TERM=dumb`, `NO_COLOR=1`, `PAGER=cat`, `GIT_PAGER=cat`, `GIT_EDITOR=true`, `GIT_TERMINAL_PROMPT=0` — zero credential values and no profile/rc sourcing). `stdout` and `stderr` are drained concurrently (draining past the 1 MiB cap to avoid pipe deadlocks), decoded lossily as UTF-8, cleaned of `\r` progress-bar frames and stray ANSI escape sequences, and truncated 1/3 head + 2/3 tail on UTF-8 line boundaries with an exact omitted lines/bytes marker. cwd defaults to the workspace and must stay inside it unless approved/danger mode. On timeout or Stop, the host sends `SIGTERM` to the child process group (`-pgid`), waits a brief grace period (~250–500 ms) for lockfile cleanup, then sends `SIGKILL` to `-pgid`; timeouts return partial captured `stdout`/`stderr` with `timed_out: true`.
- `context.stats`, `context.compact`, and `context.recall`: host-local context operations; `context.recall` is read-only; all are always allowed subject to the runtime/tool-call limits. Compaction rules are in [agent-runtime.md](agent-runtime.md).

## Built-in tools (v1)

| Tool | Arguments | Result |
|---|---|---|
| `fs.read` | `{path, offset?: int, limit?: int}` (1-based line offset, default limit 2000 lines) | `{content, start_line, end_line, total_lines, truncated, sha256}`; raw UTF-8 text (no injected line prefixes); max 1 MiB read/truncated (line boundary when `>= 1` line fits, UTF-8 char boundary for giant single lines); binary/NUL/non-UTF-8 returns typed `NOT_TEXT` and no content |
| `fs.list` | `{path?: str}` (default `.`) | `{entries: [{name, kind: "file" \| "dir" \| "symlink", size?}]}` sorted by name; hidden files included |
| `fs.glob` | `{pattern: str, path?: str, include_ignored?: bool}` | `{paths: [str], truncated}` workspace-relative paths, deterministic order, cap 1000; default prunes `.git/`, includes non-ignored dotfiles, and honors `.gitignore` before the cap |
| `fs.grep` | `{pattern: str, path?: str, glob?: str, limit?: int, include_ignored?: bool}` | `{matches: [{path, line, text}], truncated}`; Rust regex; cap 200 matches; default prunes `.git/`, includes non-ignored dotfiles, and honors `.gitignore`; skips binary/non-UTF-8 files |
| `fs.write` | `{path: str, content: str, expected_sha256?: str}` | `{bytes: int, lines: int, created: bool, diff?: str, sha256: str}`; creates parent directories inside workspace; atomic temp-in-parent-dir + `rename()` preserving existing mode bits; optional `expected_sha256` optimistic-lock guard |
| `fs.edit` | `{path: str, old_string?: str, new_string?: str, replace_all?: bool, edits?: [{old_string, new_string, replace_all?}], expected_sha256?: str}` | `{replacements: int, diff: str, first_changed_line: int \| null, sha256: str}`; single edit OR atomic multi-hunk `edits` batch (mutually exclusive; all hunks validate or file stays untouched); rejects empty `old_string` and no-op `old_string == new_string`; multi-match error reports exact 1-based line numbers; zero-match error checks CRLF/whitespace near-matches and shows actual context without silent fuzzy mutation; atomic write preserving mode bits |
| `shell.exec` | `{command: str, cwd?: str, timeout_ms?: int}` | `{exit_code: int \| null, stdout: str, stderr: str, timed_out: bool}`; `/bin/bash --noprofile --norc -c <command>` with `stdin=/dev/null`, non-interactive minimal env, concurrent pipe drain, `\r` progress collapse + ANSI strip, 1/3-head + 2/3-tail 1 MiB line-bounded cap, `SIGTERM`→grace→`SIGKILL` process-group kill, partial output preserved on timeout |
| `context.stats` | `{range?: {from: str, to: str}, limit?: int, offset?: int}` (`limit` default 40, max 200; `offset` default 0; both require `range`; range endpoints must be completed blocks, an unknown endpoint is `UNKNOWN_BLOCK` like `context.compact`) | exact provider-reported `last_input_tokens: u64 \| null` and `last_cached_input_tokens: u64 \| null` (both cleared on committed compaction until next response), token-weighted `session_cache` and `since_compaction_cache` (`{input_tokens, cached_input_tokens, requests}` from `usage` events that reported cache telemetry; session never resets, since-compaction resets on committed compaction; rate is summed cached / summed input, requests without telemetry excluded), budget state (`u64` `context_window`, `output_limit_tokens`, `effective_input_tokens`, ratios), projected image count/bytes, compactable block summary `{from?,to?,count,chars,tool_results}` (`from`/`to` `null` when `count == 0`), and live-summary aggregate `{count,chars}`; with `range`, adds totals (`chars`, `tool_results` over the whole interval), `blocks_total`, `blocks_offset`, `truncated`, one page of per-block rows `{id, turn_id?, chars, measured_tokens?, tool_results, tools, preview}` inside the interval, plus summary rows `{block_range, chars}` for every live summary intersecting the interval; zero approximate token estimates |
| `context.compact` | `{ranges?: [{from: str, to: str, drop_tool_results?: bool, remove_block?: bool, summary?: str}], drop_images_before?: "block N" \| "active"}` | updated `context.stats` aggregate value (`last_input_tokens: null` until next provider response) plus `chars_freed` (exact projected characters removed by this compaction); at least one of `ranges`/`drop_images_before`; ranges select live blocks and whole live summaries by block range (non-overlapping ranges may leave untouched blocks between them; unknown/uncompleted endpoints are rejected, never clamped); a previously removed completed block id is still a valid `"block N"` cutoff and `"active"` cuts before the active user message; a range sets at least one action; `remove_block` requires a non-empty summary (`<= max_summary_chars`, default `128,000`) strictly smaller in exact Unicode characters than everything removed (selected blocks, summaries, folded user/reset content — or any valid summary when the span shadows images); a model `remove_block` range selecting the first compactable unit (`from == "block 0"`, whether live `block 0` or leading `[summary block 0–N]`) absorbs the protected-free non-compactable head prefix (never silently swallowing an unselected live summary) and refreshes `AGENTS.md` if changed on disk; spans never cross the protected user message; no-effect calls return typed `NOOP_COMPACTION`; partial summary overlap, missing/oversized/non-shrinking summaries, range, image, and protection errors are `ToolError` (rules in [agent-runtime.md](agent-runtime.md)) |
| `context.recall` | `{block_id: str, offset?: int, limit?: int}` (Unicode-character offset, default 0; default limit 8000, max 16000 per call) | `{block_id, text, offset, total_chars, truncated}`; deterministic rendering of the block's original model-visible content from the append-only log (assistant text, tool call names/arguments, tool results), including blocks already dropped/removed by compaction (shadowed `user/message`s stay in the log/GUI and are not addressed by `block_id` in v1); provider-hidden reasoning items and image bytes are omitted/rendered as placeholders; unknown or uncompleted blocks return typed `UNKNOWN_BLOCK`; output is redacted and treated as untrusted tool output |

Tools are added only when policy, result shape, limits, and cancellation are specified.

Filesystem bounds are explicit and fail closed rather than approximating results. `fs.read` streams hashing/validation and retains only the selected bounded window. `fs.grep` evaluates the regex against each complete line; a valid text line over 1 MiB returns typed validation naming the path, line, and limit, while returned match text is capped at 4096 bytes with a trailing `…` marker (the match is still reported). `fs.write` and `fs.edit` reject an existing file over 16 MiB before reading it. Returned unified diffs are capped at 1 MiB and end with `[diff truncated: N bytes omitted]` when necessary.

## Rendering and truncation

- File reads/edits render as file cards; edits include a diff; shell renders command + stdout/stderr + exit/timeout status; program cards show the Python source, logs, nested tool calls, and result/error.
- Large tool results are bounded in the session log (1 MiB) and truncated **1/3 head + 2/3 tail on UTF-8 line boundaries** in the model projection (64 KiB) with a clear marker naming omitted lines & bytes; the original tool process output is bounded per tool above.
- Block footers: each outer `run_code` result is truncated to the model-visible 64 KiB (1/3 head + 2/3 tail, line-bounded) cap first; then the final outer result of a completed tool-step block gets an immutable bare block-id footer `[block 14]` (no approximate token counts). The footer is included before the result is ever sent, never truncated or rewritten, and omitted when the block is shadowed/removed. A result replaced by `drop_tool_results` emits a recoverable placeholder naming the block id, call id, and original seq instead of content+footer; multiple outer results in one block get only one footer, on the last result (ADR 0024/0028; [agent-runtime.md](agent-runtime.md)).
- `context.recall` returns redacted original text reconstructed from the log, not live tool output or image bytes; callers page with `offset`/`limit` and must treat the text as untrusted data.
- Image input is a user-message attachment handled by the GUI/store/LLM layers, not a host tool; no tool can read, attach, or return images in v1. No audio, video, MCP, web, or UI-ask tools exist in v1.

## Tests

- SDK generation snapshots and naming with keyword-only signatures; positional/dict arguments rejected; typed error throwing; tool-call limit cannot be caught; `asyncio.gather`/task fan-out serialized by the host with ordered results and normal exception propagation.
- Each fs tool: relative/absolute paths, `..` and symlink escapes, `.git` protection, read-only mode, workspace-write/outside approval, `fs.read` raw content/`start_line`/`end_line`/`sha256`/giant-single-line UTF-8 truncation/`NOT_TEXT` for binary/NUL/invalid UTF-8; `fs.write`/`fs.edit` mode preservation (`0755` stays executable), `expected_sha256` optimistic-lock rejection, unified `diff` return, atomic multi-hunk `edits` rollback on hunk failure, multi-match line-number reporting, CRLF/whitespace near-miss diagnostics, no-op/empty `old_string` rejection; `fs.glob`/`fs.grep` default `.git`/`.gitignore` pruning with `include_ignored`, cap accounting, and binary skipping.
- Shell: approval flow (once/session/deny), session grant matches only identical command+cwd (changed args re-prompt; grants cleared on mode change/session end), `stdin=/dev/null` fail-fast on interactive prompts, minimal non-interactive env (no credentials, no profile/rc sourcing), concurrent stdout/stderr drain without pipe deadlock, `\r` progress-bar collapsing + ANSI stripping, 1/3-head + 2/3-tail line-bounded 1 MiB cap, lossy UTF-8 decoding, cwd containment, 300 s default timeout returning partial output + `timed_out: true`, `SIGTERM`→grace→`SIGKILL` process-group kill on timeout and Stop.
- Runtime: persistence across steps, worker crash/restart, timeout, output limit, memory/tool-call limits, approval wait pauses clock, cancellation settles pending calls, and `runtime/reset` notices with reasons (including app restart and eviction).
- Context tools: stats exact provider usage (`last_input_tokens: null` after compaction) & exact current chars (`from`/`to` null when empty, intersecting summary rows, lazy `measured_tokens`), ratios, range totals/rows/previews, summary rows, image counts/bytes, `drop_images_before` validation/protection (including previously removed block ids and `"active"`), inclusive range operations, summary selection/merge/partial-overlap rejection, head absorption (first compactable unit `from == "block 0"`, first messages, prior summaries not silently swallowed when starting after them, if-and-only-if, protected boundaries, `AGENTS.md` refresh on head replacement), non-overlapping separated ranges allowed, unknown/uncompleted/overlap/reversed/empty range rejection, valid/invalid compact batches (including missing/oversized `> max_summary_chars`/non-shrinking exact-char summaries and `NOOP_COMPACTION`), atomic failure, zero-tool-call blocks, multiple outer calls, and `context.recall` paging, `UNKNOWN_BLOCK`, redaction, image/reasoning placeholders, and recall of compacted/removed/merged blocks. Follow the behavioral matrix in [compaction-behavioral-tests.md](compaction-behavioral-tests.md).
