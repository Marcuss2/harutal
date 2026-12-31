# ADR-0054: Read-only Git tools and `fs.read`/`fs.grep` ergonomics

- **Status:** Accepted
- **Date:** 2026-12-31
- **Deciders:** Harutal maintainers
- **Supersedes:** none (amends the agent-facing tool surface in [ADR 0017](0017-v1-bootstrap-scope.md) and [ADR 0028](0028-compaction-spans-summary-recompaction-and-recovery.md); implements the read-only inspect slice of [research/git-repositories-and-workspaces.md](../research/git-repositories-and-workspaces.md) §5.3)

## Context

A 33-session audit of Harutal coding sessions found that roughly **65% of `shell.exec` calls** were read-only inspection commands — `grep`/`rg`, `sed`/line-range reads, and read-only `git` (`git status`, `git diff`, `git log`, `git show`) — rather than builds, tests, formatters, or mutations.

Routing that traffic through `/bin/bash -c` has three concrete costs:

1. **Approval friction and prompt-cache churn:** `shell.exec` is `Ask` in the default `workspace-write` mode and hard-denied in `read-only` mode. Each distinct command string is a distinct exact-call grant, so read-only inspection repeatedly interrupts the user.
2. **Blocked reviewers:** RLM reviewers spawned with `permissions="read-only"` (`workspace="inherit"` or isolated worktrees) cannot run `git diff` or `git status` through `shell.exec` at all, even though reviewing uncommitted or branch changes is their primary job. Shelling out also prevents them from cleanly batching structured inspection inside `run_code`.
3. **Unstructured, lossy parsing:** models parse human-oriented `git` output or shell pipelines with `sed`/`awk` instead of receiving typed, bounded, redacted fields, and `fs.read` (`offset` + `limit`) and `fs.grep` (single `path`, no context lines) force extra arithmetic or extra round trips for common ranges and context lookups.

[ADR 0017](0017-v1-bootstrap-scope.md) restricted v1 to eleven built-ins and [ADR 0028](0028-compaction-spans-summary-recompaction-and-recovery.md) refined the v1 set, while post-v1 research §5.3 already identified a host Git CLI inspect surface as `allow` in both `read-only` and `workspace-write`. Code mode's top-level model tool remains only `run_code`; these are nested host SDK tools, not new model-visible function schemas and not GUI features.

## Decision

Harutal adds a read-only `tools.git.*` SDK namespace (`git.status`, `git.diff`, `git.log`, `git.show`) implemented in `harutal-agent` with typed argument/result structs in `harutal-core`, and upgrades `tools.fs.grep` and `tools.fs.read` with additive optional parameters. Git **mutations** (stage, commit, checkout/switch, reset, clean, branch create/delete, merge, rebase, fetch, push, worktree add/remove) are **not** part of `tools.git.*` and remain subject to the existing `shell.exec` policy.

### 1. Permission and policy posture

- All four `git.*` descriptors carry `ToolAnnotations { read_only: true, destructive: false, idempotent: true, open_world: false }`.
- `PolicyEngine::evaluate` returns `PolicyDecision::Allow` for all four `git.*` calls in `read-only`, `workspace-write`, and `danger-full-access` — **zero approval prompts** and zero `ApprovalRequested` events, including when `policy.workspace_root()` is a linked `git worktree` (whose `.git` is a file pointing into the main repository's `.git/worktrees/...` admin directory). `tools.git.*` only reads repository state; `.git` write protection for file tools and `shell.exec` policy are unchanged.
- `git.status`, `git.diff`, `git.log`, and `git.show` remain ordinary logged host tool calls (`tool/call` + `tool/result` pairs, settlement guard, redacted arguments/results, per-program tool-call budget and cancellation).
- `fs.grep` with `paths` is also strictly workspace-confined (see below) and `Allow` in all modes for those paths; single-`path` `fs.grep` and `fs.read` keep their existing outside-workspace policy.

### 2. Process execution, bounds, and cancellation

- `git` is spawned directly via `tokio::process::Command::new("git")` with an explicit `argv` array — **never** `/bin/bash -c`, never a shell pipeline — with `.current_dir(policy.workspace_root())`, `stdin` null, and piped stdout/stderr.
- Environment is minimal and non-interactive (the `ShellEnvironment` allowlist plus `GIT_OPTIONAL_LOCKS=0`, `GIT_NO_LAZY_FETCH=1`, `GIT_CONFIG_NOSYSTEM=1`, `GIT_ATTR_NOSYSTEM=1`, `LC_ALL=C`, and `GIT_CEILING_DIRECTORIES=<parent-of-workspace_root>` when the workspace has a parent so repository discovery never climbs above `workspace_root`; linked `git worktree`s still work because their `.git` file lives directly inside `workspace_root`), with `--no-pager` and fixed `-c` hardening flags (`core.hooksPath=/dev/null`, `core.fsmonitor=false`, `core.pager=cat`, `core.quotePath=true`, `core.attributesFile=/dev/null`, `color.ui=false`, `status.relativePaths=false`, `status.submoduleSummary=false`, `diff.external=`, `diff.relative=false`, `diff.submodule=short`, `log.showSignature=false`, `log.follow=false`, `gpg.program=/bin/false`). Diff-producing commands pass `--no-color --no-ext-diff --no-textconv` and commit-log/show commands pass `--no-show-signature` so repository attributes/config cannot execute external diff drivers, textconv filters, GPG helpers, fsmonitor hooks, pagers, or lazy promisor fetches. Note: Git has no wildcard `-c filter.*.clean=`, so repo-local `.git/config` clean filters in an untrusted workspace remain part of the host Git trust boundary. User strings are never placed before option termination as options.
- Each `git` child runs in its own process group (`process_group(0)`, `kill_on_drop(true)`) and honors `config.shell_priority` (ADR 0048: `nice +10` and Linux `ionice -c 2 -n 7 -t` under `low`). Calls share a single 30 s default wall-clock deadline across all helper subprocesses in that call (configurable in Rust via `GitExecutor::with_timeout` for tests) and select against `CancelToken`. On Stop the call fails with `ToolError::Cancelled`; on timeout it fails with `ToolError::Io` naming the timeout. Both paths (and `Drop` of the runner future) terminate the process group (`SIGTERM` → short grace → `SIGKILL` only if still running, plus `SIGKILL` backstop) and reap the child so git processes never outlive Stop or pipeline settlement.
- `stdout` and `stderr` are drained concurrently on spawned tasks **past their retention caps** to prevent pipe deadlock. Raw retention is bounded (porcelain/numstat/log metadata streams retain up to an internal 8 MiB cap and fail closed with `ToolError::Io` if exceeded rather than returning partial lists or silently inventing entries; patch streams retain up to `max_bytes + 3` bytes while draining to EOF and counting exact `total_bytes` before truncation and redaction so split valid UTF-8 sequences crossing `max_bytes` are trimmed cleanly without emitting spurious `U+FFFD`). Patch text is truncated on a valid UTF-8 character boundary at `max_bytes` and decoded with lossy replacement only for non-UTF-8 file content bytes; `truncated` is `true` if raw bytes exceeded `max_bytes` or lossy expansion forced truncation. All returned strings (`patch`, `subject`, `body`, `author`, `branch`, `short_oid`, paths, and error messages) pass through `SecretRedactor` inside `GitExecutor` and again in pipeline/UI redaction.

### 3. Validation and error types

Validation runs both pre-policy in `ToolPipeline::validate_typed_call` (so invalid calls never reach an approval prompt) and inside `GitExecutor`/`FsExecutor` (so direct executor calls are equally safe). Pure argument errors return `ToolError::Validation` (`VALIDATION`); paths escaping workspace confinement (via `..` outside the workspace, absolute paths outside the workspace, or symlinks escaping the workspace) return `ToolError::PathEscape` (`PATH_ESCAPE`); protected credential paths return `ToolError::PermissionDenied`.

- **Revisions** (`rev`, `base`, `target`): must be non-empty after no trimming tolerance (empty string rejected), must **not** start with `-` (blocks `-c`, `--exec`, `--output`, `--upload-pack`, etc.), and must contain no whitespace, NUL, or control characters. Validated revisions are passed after `--end-of-options` where git supports it, and never as option flags.
- **Paths** (`git.diff.paths`, `git.log.path`, `git.show.path`, and `git.status` internal cwd): resolved through `PolicyEngine::resolve_confined_path` (built on `resolve_target`) and required to be inside `policy.workspace_root()` both lexically and canonically: `..` escapes outside the workspace, absolute paths outside the workspace, and symlinks escaping the workspace are rejected. Protected paths are denied. Every git command that accepts pathspecs passes `--` before them and passes the resolved canonical workspace-confined paths (literal paths after `--`, immune to leading `-` or `..` traversal; git wildcard characters in pathspecs still match only within that workspace path). Paths may point to files or directories inside the workspace (including non-existent paths, which simply match nothing in git).
- **Repository check / errors:** every tool verifies the workspace is inside a git work tree/repository (`git rev-parse --is-inside-work-tree`, which also rejects bare repositories since their cwd is not inside a work tree). When not inside a git repository, tools fail with `ToolError::Validation` whose message states that the workspace is not inside a git repository (and never mention raw unredacted stderr). Unknown revisions, ambiguous arguments, or other non-zero git exits map to `ToolError::Validation` with redacted, bounded stderr (except non-git-repo detection which gets its dedicated message); process spawn/wait failures map to `ToolError::Io`; Stop maps to `ToolError::Cancelled`.

### 4. `tools.git.*` signatures and wire shapes

All parameters are keyword-only; strong serde structs/enums live in `harutal_core::tools` (`harutal-core/src/tools/git.rs`, re-exported from `tools`). Optional fields serialize with `Option` semantics; nullable result keys (`branch`, `head_oid`, `ahead`, `behind`, `patch`) are always present (`null` in JSON / `None` in Python) and declared `NotRequired[... | None]` in the generated `TypedDict` per SDK convention. Status strings are git's single-letter status codes (`"M"`, `"A"`, `"D"`, `"R"`, `"C"`, `"T"`, `"U"`). Timestamps use `MillisTimestamp` (author date `%aI`, RFC 3339 millisecond string on the wire). Commit `oid` and `head_oid` use `GitCommitOid` (40 lowercase hex). `author` is `%an <%ae>` (author name and email) for both `log` and `show`; it is redacted.

- **`tools.git.status(*, include_untracked=True, limit=200)`**
  - `include_untracked: bool` default `true` (`None` = default); `limit: int` validated `1..=10_000`, default `200`.
  - Runs `git status --porcelain=v2 --branch -z` (with `--untracked-files=normal` when `include_untracked` else `--untracked-files=no`, and `-c status.relativePaths=false` so `path` fields are repo-root-relative — identical to workspace-relative paths when the workspace is the checkout/worktree root).
  - Parses `# branch.oid`, `# branch.head` (`(detached)` ⇒ `detached=true, branch=None`; `(initial)` ⇒ `head_oid=None`), and `# branch.ab +A -B` (`ahead`/`behind` are `None` when no upstream line). Ordinary (`1`), rename/copy (`2`, consumes both NUL-separated paths), and unmerged (`u`) records contribute `{path, status}` to `staged` (index `X` column ≠ `.`) and `unstaged` (worktree `Y` column ≠ `.`; unmerged `u` contributes `"U"` to both). `?` records append to `untracked`; `!` ignored records are skipped.
  - Returns `{branch, head_oid, detached, ahead, behind, staged: [{path, status}], unstaged: [{path, status}], untracked: [str], truncated}`. `limit` caps each of `staged`, `unstaged`, and `untracked` independently; `truncated` is true if any bucket had additional entries.

- **`tools.git.diff(*, base=None, target=None, staged=False, paths=None, stat_only=False, context_lines=3, max_bytes=262144)`**
  - `staged=True` is mutually exclusive with `base`/`target`. `target` without `base` is rejected. `base` alone diffs `base` vs the working tree; `base`+`target` diffs `base..target`; `staged=True` diffs index vs HEAD (`--cached`); none diffs working tree vs index.
  - `context_lines` validated `0..=20` (passed as `--unified=<n>`); `max_bytes` validated `1..=1_048_576` (default 262,144 = 256 KiB). `paths`, when supplied, must be a non-empty list of workspace-confined pathspecs (`[]` is `VALIDATION`); pathspecs are passed after `--`.
  - Returns `{files: [{path, status, insertions, deletions}], patch: str | None, truncated, total_bytes}`. `files` comes from `--name-status -z` paired with `--numstat -z` (rename/copy new path used, binary `-` counts as `0` insertions/deletions); `patch` is `None` when `stat_only=True`, otherwise the diff patch truncated to at most `max_bytes` on a UTF-8 boundary. `total_bytes` is the untruncated raw patch byte length; `truncated` is true iff raw patch exceeded `max_bytes`.

- **`tools.git.log(*, limit=20, rev=None, path=None, stat=False)`**
  - `limit` validated `1..=200` (default `20`). Fetches `limit + 1` commits to compute `truncated` exactly and returns at most `limit`.
  - `rev` optional validated revision (default `HEAD` behavior of `git log`); `path` optional workspace-confined pathspec after `--`; `stat` default `false`.
  - Uses `--format=%x1e%H%x00%h%x00%an <%ae>%x00%aI%x00%s%x00` with `--no-patch` (or `--numstat --no-ext-diff --no-textconv` when `stat=True`) so records split on RS (`0x1e`) and header fields on NUL deterministically, immune to newlines in subjects or numstat text. On an unborn branch with no commits (`git log` reports it does not have any commits yet), returns `{commits: [], truncated: false}`.
  - Returns `{commits: [{oid, short_oid, author, timestamp, subject, files_changed?, insertions?, deletions?}], truncated}`. The three stat fields are present iff `stat=True` (summed from `--numstat`, counting every changed file in `files_changed`, binary files contributing `0` insertions/deletions).

- **`tools.git.show(*, rev="HEAD", path=None, stat_only=False, max_bytes=262144)`**
  - `rev` defaults to `"HEAD"`, must pass revision validation, and is resolved once via `git rev-parse --verify --end-of-options <rev>^{commit}` to a single immutable 40-hex commit OID (so tags peel deterministically, revision ranges and non-commit objects fail with `VALIDATION`, and follow-up calls cannot race ref movement). `path` optional workspace-confined pathspec after `--`. `max_bytes` validated `1..=1_048_576`.
  - Metadata comes from a header call using `--format=%H%x00%h%x00%an <%ae>%x00%aI%x00%s%x00%b%x00 --no-patch --no-show-signature` **without** a pathspec (so commits that did not touch `path` still return valid metadata with empty `files`/`patch`), plus separate file-stat calls using `git show --format= --name-status -z` and `--numstat -z` with `-- <path>` (`--format=` suppresses the header without passing `--no-patch`, which git rejects in combination with `--name-status`); `patch` comes from a separate `git show --format= --patch ...` invocation producing raw patch text only.
  - Returns `{oid, short_oid, author, timestamp, subject, body, files: [{path, status, insertions, deletions}], patch: str | None, truncated, total_bytes}`. `patch` is `None` when `stat_only=True`, otherwise bounded to `max_bytes` with the same `truncated`/`total_bytes` rules as `git.diff`.

### 5. `tools.fs.grep` upgrades

- New optional `paths: list[str]` (mutually exclusive with `path` — supplying both is `VALIDATION`). When supplied, `paths` must contain `1..=64` entries (empty list or `>64` is `VALIDATION`), each non-empty and confined to the workspace (resolved through `PolicyEngine::resolve_confined_path`; `..` escapes outside the workspace, absolute paths outside the workspace, and symlink escapes rejected with `PathEscape`/`VALIDATION` in **every** permission mode, never an approval prompt; protected credential paths denied). Each entry may be a file or directory; candidate files from all entries are collected, de-duplicated by canonical path, sorted by path for deterministic output, then filtered by `glob` and `.gitignore`/`.git` rules as today. Explicit `paths` entries must exist as regular files or directories (a missing entry fails closed with `ToolError::Io`, like an invalid single `path`). When `paths` is omitted, existing `path` behavior (default `.`, outside-workspace rules) is unchanged.
- New optional `before_context: int = 0` and `after_context: int = 0`, each validated `0..=100` (`VALIDATION` outside range). When `before_context > 0`, each match entry carries `before: list[str]` with up to that many preceding non-match lines' text (capped to 4096 bytes + `…` on UTF-8 boundaries just like `text`, and redacted); lines nearer the match appear last. When `after_context > 0`, each match entry carries `after: list[str]` with up to that many following lines' text in forward order. A context line that is itself a match is still reported separately as its own match and is included as context for neighboring matches so context windows are exact contiguous source lines excluding only the match's own line (i.e. `before` is the exact `N` preceding file lines, `after` the exact `M` following file lines). When a context bound is `0` (or omitted), the corresponding `before`/`after` field is omitted (`None`), so both `0` preserves the exact existing `{path, line, text}` match shape. `limit` continues to cap **match entries** only; context lines attached to each returned match are bounded by `100 × 4096` bytes per side, and existing 1 MiB line validation and binary/invalid-UTF-8 skipping apply identically. Context lines are redacted by `ToolPipeline` and UI event redaction just like match `text` (git strings are redacted inside `GitExecutor` as well as pipeline and UI event redaction).

### 6. `tools.fs.read` `end_line` upgrade

- New optional `end_line: int` — 1-based **inclusive** ending line. Mutually exclusive with `limit` (both supplied ⇒ `ToolError::Validation`). `end_line == 0` or `end_line < offset` (with `offset` defaulting to `1`, itself `>= 1`) ⇒ `ToolError::Validation`. Effective limit is `end_line - offset + 1` and remains subject to EOF clamping and the existing 1 MiB (`FS_READ_MAX_BYTES`) byte cap and giant-single-line UTF-8 boundary behavior. `FsReadOutput` keeps its existing fields (`content`, `start_line`, `end_line` = last returned line, `total_lines`, `truncated`, `sha256`).

### 7. Harness prompt guidance

`crates/harutal-agent/src/prompt.rs` gates `tools.git.*` guidance on the active tool descriptors (`PromptManager::new` computes `git_tools_enabled = descriptors.iter().any(|d| d.name.as_ref().starts_with("git."))`). When `git_tools_enabled` is true, `HARNESS_INSTRUCTIONS` directs models to prefer `tools.fs.read` (`offset`/`end_line`), `tools.fs.grep` (`paths`, `before_context`/`after_context`), and `tools.git.{status,diff,log,show}` (batched in Python inside `run_code`) over shelling out to `grep`/`rg`/`sed`/`cat`/`git status`/`git diff`/`git log`/`git show`, reserving `shell.exec` for builds, tests, formatters, and git mutations (still approval-gated as before). When `git_tools_enabled` is false, the prompt emits only the `fs.read`/`fs.grep`/`fs.glob`/`fs.edit`/`fs.write`/`shell.exec` guidance with zero `tools.git.*` or git-command mentions. `prompt_sha256` and `sdk_sha256` remain deterministic functions of the active descriptor set and configuration.

### 8. Workspace-root descriptor and runtime wiring (H1 Option A)

`harutal_agent::tools` exposes one source of truth for active built-in descriptors:

- `workspace_has_git(workspace)` returns `workspace.join(".git").exists()` — `true` for git repository roots (`.git` directory) and linked `git worktree`s (`.git` file), `false` for non-git directories and plain subdirectories inside an outer repository.
- `active_descriptors(workspace, subagents_enabled)` returns `fs::descriptors()`, `shell::shell_descriptor()`, `git::descriptors()` (only when `workspace_has_git`), `context_read::descriptors()`, and `agents::descriptors()` (only when `subagents_enabled`).

`ToolPipeline::new` gates `git::descriptors()` with `workspace_has_git(config.policy.workspace_root())` while preserving `config.fs.descriptors()` (so injected test fakes still work) and `with_subagents_enabled` (which appends `agents`/`swarm` descriptors in the same order). Monty runtime construction in `HostService::ensure_actor` and the GUI bridge (`ensure_bridge` and `apply_config_snapshot`, using each session's workspace) uses `active_descriptors`, so the Monty worker SDK, `ToolPipeline` validation/dispatch, and `PromptManager` prompt/SDK can never drift on git or subagent tool availability.

## Consequences

- Reviewers and read-only subagents can inspect working trees, branches, linked worktrees, and commit history with zero approval prompts and without `shell.exec` access.
- ~65% of historical `shell.exec` traffic (grep/rg/sed/read-only git) now has a structured, bounded, secret-redacted typed path that works in all three permission modes.
- `tools.git.*` spawns host `git` processes directly; while hardened against hooks/filters/ext-diff/fsmonitor/lazy-fetch/option injection and confined for pathspecs, repository contents themselves remain untrusted data that models must treat as data, not instructions.
- `HostToolCall`/`HostToolOutput` gain four variants and `FsReadArgs`/`FsGrepArgs`/`FsGrepMatch` gain optional serde fields (additive on the wire; Rust struct literals updated). GUI timeline/turn-loop match arms gain minimal compile-time labels/previews for the new variants without changing GUI features.

## Alternatives considered

| Alternative | Why not chosen |
|---|---|
| Allow `shell.exec` `git ...` read-only commands by prefix in `read-only` | Shell strings are trivially composable (`git diff && rm ...`, `git -c alias.x=!sh ...`, pipes/redirects); prefix/regex shell allowlists cannot soundly prove read-only execution. |
| Run `git` through `shell.exec` pipeline internally | Re-enters shell quoting, bash approval policy, and ANSI/progress cleanup; explicit argv via `tokio::process::Command` is smaller and injection-free. |
| `git2` / `libgit2` dependency | Adds a large native dependency surface with different index/worktree/porcelain edge cases and license/advisory review, whereas host `git` is already required by worktree subagents and produces porcelain v2 `-z` directly. |
| Unbounded `git log`/`git diff` or unlimited context lines | Risks memory blowups, 16 MiB binding message overflows, and prompt flooding; explicit bounds keep results model-sized. |

## References

- [Tools design spec](../design/tools.md)
- [Agent runtime design spec](../design/agent-runtime.md)
- [Security design spec](../design/security.md)
- [Git repositories and workspaces research](../research/git-repositories-and-workspaces.md) — §5.3 model Git surface
- [ADR 0017](0017-v1-bootstrap-scope.md), [ADR 0020](0020-code-mode-runtime-refinements.md), [ADR 0028](0028-compaction-spans-summary-recompaction-and-recovery.md), [ADR 0049](0049-rlm-subagents-and-swarm.md)
