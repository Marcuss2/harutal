# ADR-0045: Current workspace delta is separate from recorded edit history

- **Status:** Accepted
- **Date:** 2026-12-29
- **Deciders:** Harutal maintainers
- **Supersedes:** none

## Context

The Review view currently aggregates recorded `fs.edit`/`fs.write` results from the session log into a changed-file list (`crates/harutal-app/src/inspector.rs`, `crates/harutal-app/src/review.rs`). That is a historical action view: it records churn from file tools, not what is different in the workspace now.

Three cases make the distinction observable:

- An edit followed by its inverse has nonzero historical added/removed counts but zero net workspace delta.
- An approved formatter, an external editor, or a second Harutal session can modify a path without a matching file-tool record in this session.
- Comparing only with Git `HEAD` does not isolate a turn: it includes pre-existing staged, unstaged, and untracked work, and hides changes after a commit made during the turn.

[Finding 05](../../findings/05-workspace-delta.md) requires a read-only workspace-delta view beside the historical action view, with an explicit reference point, freshness, missing-baseline handling, and conservative attribution. [Finding 04](../../findings/04-review-outcomes.md) owns the historical outcome rules (attempts versus successes, successful writes without previews) and must land before this work changes the same paths.

The [workspace research note](../research/git-repositories-and-workspaces.md) establishes the surrounding model: Git is the live authority, the session log is append-only, Harutal does not store unrestricted workspace contents or turn the log into a blob store, and non-Git directories degrade cleanly. The constraints for this decision are explicit: **no rollback or restore, no modification of the user's Git index/refs/object database, and no unrestricted file-content capture**. Workspace limits and retention rules apply to any disposable snapshot data.

## Decision

Keep **two distinct, read-only Review views**:

1. **Actions (historical):** the recorded file-tool action list with typed outcome status, attempts/failures, block/turn provenance, and the latest available recorded diff. It never claims to describe the current workspace.
2. **Workspace delta (current):** an on-demand comparison of the current non-ignored workspace against an explicit reference point. It shows added, modified, deleted, renamed, and type-changed paths, with a bounded diff only when content is available, plus attribution that distinguishes recorded successful actions from uncertain or concurrent/external changes.

### Reference points

Support three explicit reference kinds:

- **Turn start** — working-tree state captured at `turn/start`, before model work. This is the default for turn-scoped review and the only reference that isolates one turn.
- **Session start** — working-tree state captured when a session is created, before its first model request. This is the default for whole-session review.
- **Named revision** — a user-selected Git commit/ref (including `HEAD`) read from Git. It is explicit, not a turn baseline, and the UI must label that it includes pre-existing workspace changes and excludes changes already committed into the selected revision. It is unavailable in a non-Git workspace.

For turn/session baselines, **pre-existing staged, unstaged, and untracked work is part of the baseline**, so it is not reported as a session or turn delta. The real Git index, `HEAD`, refs, hooks, and object database are never modified.

### Baseline capture and storage

- New sessions capture a session-start baseline before their first model request; each turn captures a turn-start baseline at `turn/start` before model work. Capture is host work, bounded, cancellable by Stop, and never fails a turn if unavailable: the view reports a missing baseline instead.
- In a Git repository, capture uses host Git plumbing with a **private temporary index and object directory outside the repository** (a disposable cache entry), reading unchanged objects from the repository via alternates. It stages the working tree into that temporary index to include staged, unstaged, and untracked non-ignored files. It disables hooks, filters, textconv, external diff, fsmonitor, pager, prompts, optional locks, and lazy fetch. It never writes the repository index, refs, or object database.
- In a non-Git workspace, capture stores a bounded metadata manifest (path, kind, mode, size, mtime, and SHA-256 where within the content cap) using the same workspace containment and `.gitignore` rules as the fs tools. No file contents are stored; delta shows metadata-level changes plus successful recorded file-tool diffs where the current hash matches. Named revisions are disabled with `NOT_A_GIT_REPO`.
- Baseline payloads live only in a disposable cache under `$XDG_CACHE_HOME/harutal/workspace-delta/<session-id>/`, not in the session log, session data, archives, or memory dictionary. Content capture excludes `.git` internals, protected credential paths, symlinks followed outside the workspace, nested repositories/submodules (recorded as opaque gitlinks), ignored files, binary content, and files above the per-file cap. Fixed safety caps bound entries, bytes, and cache size; cache entries are LRU-evicted and removed with session deletion. Any exposure of caps as settings is schema-backed with provenance.
- A small **log-only** `workspace/baseline` event records the baseline id, reference kind/turn id, capture time, status (`captured`, `partial`, `failed`), optional repo identity/HEAD OID, manifest digest, entry count, and captured bytes. It carries **no paths, file contents, or diffs** and is skipped by model projection, compaction, memory, and archive-scanning projections. Old sessions with no such event report a missing baseline; opening one never auto-captures a baseline for its past.
- A reopened session whose baseline cache entry is missing, evicted, or corrupt shows a missing/unavailable baseline with the recorded reference time/status. Named Git revisions remain usable because Git supplies their content.

### Delta semantics and attribution

- Net-zero paths (for example an edit followed by its inverse) do not appear in the workspace delta. The historical action view still shows both actions and their churn.
- Renames use Git similarity detection where content snapshots exist; non-Git/exact-hash cases may report an exact-content rename, otherwise deletion plus addition. Deleted paths show baseline metadata and a deleted diff only when baseline text was captured. Binary, oversize, and otherwise uncaptured content is metadata-only (`Binary`, `Oversize`, `MetadataOnly`, `Unavailable`) and never rendered as text.
- Attribution is conservative and typed:
  - `RecordedFileTool { block_id, call_id }` only for a successful recorded `fs.edit`/`fs.write` after the reference whose result `sha256` matches the current file content hash.
  - Future typed host workspace/Git actions may be added only when they carry path-level evidence.
  - Approved `shell.exec` commands never get exact path attribution. If a successful shell command ran in the session interval, the row may name it as an `Uncertain` candidate; otherwise the change is `ConcurrentOrExternal`.
  - Failed, denied, pending, or crashed attempts never enter the delta. Historical status still comes from typed outcomes per ADR/finding 04.
- The delta view shows the selected reference, baseline capture time/status, computed-at freshness, partial-scan warnings, and a Refresh control. It is read-only: no rollback, restore, apply, stage, revert, checkout, reset, or index mutation controls. Review comments remain composer notes only.
- This feature is GUI/host-facing in its first phase; no model tool or generated SDK change is introduced.

### Limits and coordination

- Fixed first-phase caps default to 1 MiB per captured file (matching the `fs.read` cap), 32 MiB captured content per baseline, 10,000 manifest entries, 128 MiB global cache, and 8 retained turn baselines plus the session-start baseline. Exceeding a capture cap marks the baseline `partial` and the view warns that the delta may be incomplete; unscanned paths are never reported as deleted. Stop cancels capture/diff subprocesses and kills their process groups.
- Coordinate with finding 04 before touching the collector/Review UI; with finding 13 to keep baseline events small/log-only and out of archive read paths; with finding 16 for jump-to-block navigation only (no recall/user-message changes); and with finding 17 to keep baseline data out of the session memory dictionary.

## Consequences

- Review distinguishes recorded actions from current workspace state, including formatter, shell, and concurrent-session changes.
- Pre-existing staged/unstaged/untracked work stays untouched and is not misreported as session/turn delta.
- Baseline data is disposable cache, so reopened old sessions and evicted caches show an explicit missing baseline rather than guessing.
- No rollback/undo is added, and no repository state or unrestricted file contents are persisted.
- Implementation must first wait for finding 04's outcome rules, then add the host baseline/diff service, log-only baseline event, cache retention, Review UI state, and deterministic fixtures in the [test matrix](../design/workspace-delta-test-matrix.md).

## Alternatives considered

| Alternative | Why not chosen |
|---|---|
| Compare only with Git `HEAD` | Includes pre-existing user changes and hides changes committed during a turn; does not isolate a turn. |
| Extend the historical collector with a "net" flag | Cannot see formatter, shell, external, or concurrent-session changes that have no file-tool record; still no reference point. |
| Persist full snapshots in the session log or session `blobs/` | Turns the append-only log into an unbounded content store, duplicates secrets and large files, and conflicts with retention/archive-read rules. |
| Write baseline objects into the repository's `.git/objects` or index | Mutates user repository state, may trigger hooks/filters, and violates the read-only baseline rule. |
| Auto-capture a baseline when reopening an old session | Misrepresents the old session's start state as the current state and hides historical work. |
| Add rollback/restore from a baseline | Explicitly out of scope for finding 05 and conflicts with the product boundary; baseline data is disposable and may be evicted. |

## References

- [Finding 05: Distinguish recorded edit history from the current workspace delta](../../findings/05-workspace-delta.md)
- [Finding 04: Distinguish attempted file changes from successful edits](../../findings/04-review-outcomes.md)
- [Git repositories, workspaces, and worktrees](../research/git-repositories-and-workspaces.md) — accessed 2026-12-23
- [Session and event log (v1)](../design/sessions.md)
- [Security and permissions (v1)](../design/security.md)
- [ADR 0005: Configuration, XDG home layout, skills, and instructions](0005-config-and-home-layout.md)
- [ADR 0036: Segmented session logs with self-contained context checkpoints](0036-segmented-session-log.md)
