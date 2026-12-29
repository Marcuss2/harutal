# Workspace delta and historical actions (post-v1 design)

This is the concrete behavior for [ADR 0045](../adr/0045-workspace-delta.md) and [finding 05](../../findings/05-workspace-delta.md). It is a **post-v1** design; it is not implemented in the v1 Review view. Finding 04 owns the historical outcome rules and must land before implementation changes the shared collector/Review paths.

## 1. Scope and invariants

The Review stage exposes two separate read-only views:

- **Actions (historical)** — what recorded file-tool operations happened in this session, with typed outcome status, attempts, block/turn provenance, and recorded diffs. It records operations; it does not claim to describe the current workspace.
- **Workspace delta (current)** — what is different in the non-ignored workspace now relative to an explicit reference. It includes changes outside file tools (approved shell/formatter, external editor, another Harutal session, Git operations) when the workspace scan can see them.

Hard boundaries:

- No rollback, restore, apply, revert, stage, unstage, checkout, reset, or index mutation controls exist in either view. Inline review comments remain composer notes only.
- Baseline capture never modifies the user's Git index, `HEAD`, refs, hooks, or object database. Git plumbing runs with a private temporary index and temporary object directory outside the repository, with hooks/filters/textconv/ext-diff/fsmonitor/pager/prompts/optional locks/lazy fetch disabled.
- File contents are never written to the session log, session data, session `blobs/`, or the session memory dictionary. Only a small log-only baseline descriptor event is appended; any snapshot payload is disposable cache data with fixed caps, LRU eviction, and deletion with the session.
- Protected paths (`.git` internals, the fallback credentials file, policy-protected paths), symlinks escaping the workspace, nested repositories/submodules (recorded as opaque gitlinks, not recursed), ignored files, binary content, and oversize content are excluded from content capture.
- Stop cancels baseline capture and diff computation, kills their process groups, and never leaves a partial baseline marked `captured`.
- The first phase is host/GUI-only. It adds no model-visible tool and does not change the generated SDK.

## 2. Reference points

| Reference | Captured / resolved | Default for | Semantics |
|---|---|---|---|
| `turn_start` | Working-tree snapshot captured at `turn/start`, before the first model request of the turn | Turn-scoped delta | Isolates one turn. Pre-existing staged/unstaged/untracked work at turn start is part of the baseline and is not reported. Changes committed during the turn remain visible in the working-tree delta. |
| `session_start` | Working-tree snapshot captured when the session is created, before its first model request | Whole-session delta | Pre-existing staged/unstaged/untracked work at session creation is part of the baseline and is not reported. Old sessions without a recorded baseline do not get one retroactively. |
| `named_revision` | Git commit/ref resolved from the repository on demand (including `HEAD`) | Explicit user choice | Compares the current working tree with that revision. It includes pre-existing workspace changes and does not isolate a turn; after a commit, committed changes disappear from a `HEAD` comparison. Labeled explicitly in the UI. Unavailable in non-Git workspaces (`NOT_A_GIT_REPO`). |

The UI must always show the selected reference, its capture time or resolved commit, and the computed-at freshness. Comparing only to `HEAD` is never the default for turn or session review.

### Pre-existing work preservation

A session/turn baseline is a snapshot of the **working tree**, including:

- files with staged changes (the working-tree content, not just the index),
- files with unstaged changes,
- untracked non-ignored files.

It excludes ignored files (`.gitignore` semantics: root and nested, same as `fs.glob`/`fs.grep`, no user/global ignore files). Therefore pre-existing user work does not appear in the session/turn delta and the real index keeps its staged/unstaged/untracked classifications unchanged. A named revision (`HEAD`) does report pre-existing work because the reference is the commit, not the working tree; the UI says so.

## 3. Baseline capture

### Timing and failure behavior

- Session start: capture after the session workspace is resolved and before the first model request. If the session is created in an old workspace, capture is still best-effort; failure records a failed/partial baseline descriptor and never blocks session creation.
- Turn start: capture at `turn/start` before model work. Capture is bounded by the limits in §4 and cancellable by Stop. It must not block tool policy or approvals. If capture fails or is cancelled, no valid baseline is available for that turn; the delta view reports it as missing/failed.
- Named revisions need no capture; Git resolves the revision each time the delta is computed.

### Git repository capture

Use host Git plumbing with a disposable cache entry:

- `GIT_INDEX_FILE` points into the baseline cache entry; `GIT_OBJECT_DIRECTORY` points into that entry; `GIT_ALTERNATE_OBJECT_DIRECTORIES` references the repository's object database for unchanged objects. No object is written to the repository's `.git/objects`.
- Initialize the temporary index from the repository tree and stage the current working tree (`add -A` with the temporary index) so staged, unstaged, and untracked non-ignored files are represented. Write a tree object into the temporary object directory; the cache manifest records the tree and per-path metadata.
- Validate linked-worktree `.git` pointer layout before using it. Use the repository/worktree root discovered from the session working directory.
- Disable repository-controlled execution and nondeterminism: hooks (`core.hooksPath=/dev/null`), filters/clean/smudge, textconv, external diff, fsmonitor, pager, terminal prompts, optional locks, lazy fetch, and submodule recursion. Use a sanitized environment; never expose credentials.
- Do not write the repository index, refs, `HEAD`, packed-refs, or object database. A fixture hook/filter marker must prove they were not executed.

### Non-Git workspace capture

Store a bounded metadata manifest only:

- Entries cover non-ignored regular files, symlinks (metadata only, never followed), and nested-repo/submodule gitlinks within the workspace root. `.git` internals and protected paths are excluded.
- Each entry records path, kind, mode, size, mtime, and SHA-256 when the file is within the content cap. No file bytes are stored.
- Delta reports added/deleted/modified by manifest comparison. A unified content diff is available only from a successful recorded file-tool result whose result `sha256` matches the current file hash, and is labeled as a recorded tool diff rather than a baseline diff.
- Named revisions are disabled with a typed `NOT_A_GIT_REPO` status; the delta view still works with session/turn baselines and explains the limitation.

### Content capture rules and content states

| State | When | Delta behavior |
|---|---|---|
| `Text` | Regular UTF-8 text file within the per-file cap | Baseline/current content may be diffed (bounded) |
| `Binary` | NUL byte or invalid UTF-8 (matching `fs.read` `NOT_TEXT` rules) | Metadata/size change only; no text diff; label `Binary` |
| `Oversize` | File exceeds the per-file content cap | Metadata/size change only; no content read into snapshot; label `Oversize` |
| `MetadataOnly` | Content cap/budget reached or non-Git manifest entry | Path/mode/size/hash change only; label `Metadata only` |
| `Unavailable` | Baseline content missing/evicted/corrupt or file unreadable | Status from available metadata; label `Content unavailable` with reason |

Ignored files are not captured and not listed; pre-existing ignored files stay untouched. A `.gitignore`d path is never reported as deleted because it was never in the baseline.

## 4. Snapshot storage, limits, and retention

- Baseline payloads live under `$XDG_CACHE_HOME/harutal/workspace-delta/<session-id>/<baseline-id>/` (manifest + temporary Git object/index data where applicable). This is cache, not Data: it is rebuildable/disposable and never part of session archives.
- First-phase fixed caps:
  - per-file content capture: **1 MiB** (matches `fs.read`'s cap),
  - captured content per baseline: **32 MiB**,
  - manifest entries per baseline: **10,000**,
  - global cache: **128 MiB**, LRU-evicted,
  - retained turn baselines per session: **8** plus the session-start baseline while within cache caps.
- Exceeding a cap marks the baseline `partial` and records which limit was hit. The delta view shows a partial-baseline warning and never reports unscanned paths as deleted. The baseline descriptor's entry count/content bytes let the UI show how much was covered.
- Session deletion removes the session's baseline cache directory. Cache eviction removes old turn baselines first; if the session-start baseline is evicted, session-start delta reports `Baseline unavailable`.
- Any user-facing setting for these caps must be schema-backed with provenance and a GUI control; fixed defaults are used until then.

### Log-only baseline descriptor

Add an additive log-only event (old readers preserve/skip unknown events):

```json
{
  "type": "workspace/baseline",
  "data": {
    "baseline_id": "0190...-uuidv7",
    "reference": { "kind": "turn_start", "turn_id": "0190...-uuidv7" },
    "captured_at": "2026-12-29T10:00:00.000Z",
    "status": "captured",
    "repo": {
      "common_dir": "/home/user/project/.git",
      "worktree_root": "/home/user/project",
      "head_oid": "0123456789abcdef0123456789abcdef01234567",
      "branch": "main"
    },
    "manifest_digest": "<64 lowercase hex>",
    "entries": 42,
    "captured_bytes": 12345,
    "truncated": false
  }
}
```

`reference.kind` is `session_start`, `turn_start`, or (for an explicit resolved revision descriptor, if recorded) `named_revision`. `repo` is omitted for non-Git workspaces. `status` is `captured`, `partial`, or `failed` (typed reason). The event never contains paths, file contents, diffs, or secrets. It is skipped by model projection, compaction spans, memory restore, and archive summaries; it adds one small record per baseline. Coordinate its shape with findings 13, 16, and 17 before implementation.

## 5. Delta computation semantics

`WorkspaceDelta` is computed on demand from the current workspace and the selected reference; it is deterministic for the same filesystem state and reference.

| Status | Meaning | Notes |
|---|---|---|
| `Added` | Path exists now but not in reference | Attribution rules in §6 |
| `Modified` | Path exists in both with different content/mode/metadata | Content diff only when `Text` on both sides |
| `Deleted` | Path existed in reference but is absent now | Deleted diff only when baseline content was captured |
| `Renamed { from, similarity? }` | Git similarity detection where snapshots exist; non-Git exact hash match otherwise | Otherwise report `Deleted` + `Added` |
| `TypeChanged { from_kind, to_kind }` | File/symlink/gitlink kind changed | No content diff; metadata only |

- **Net zero:** if content and mode match the reference, the path is absent from the delta even if the historical view records edits that cancelled out. The UI may show a summary count of net-zero recorded paths and link to Actions.
- **Ignored/untracked:** untracked non-ignored files are included; ignored files are excluded. Pre-existing untracked files are in the baseline and not reported unless later changed.
- **Nested repositories/submodules:** recorded as gitlinks; a changed gitlink is `TypeChanged`/`Modified` metadata, never a recursive file list.
- **Symlinks:** recorded as symlink metadata (target string hash/length) and never followed; a symlink escaping the workspace is not read.
- **Binary/oversize:** status from metadata/hash; `ContentState::Binary`/`Oversize`; no text rendering.
- **Partial/truncated baseline:** only captured paths can produce Added/Deleted/Modified; unscanned paths are not assumed absent. UI shows a partial warning.
- **Named revision:** current working tree (including staged/unstaged/untracked non-ignored files) is compared with the revision tree; pre-existing work appears and is labeled. A revision missing from the object database returns typed `REVISION_NOT_FOUND`.
- **No Git repository:** session/turn baseline is the metadata manifest; named revision is unavailable; metadata-level delta still includes external changes; content diffs are limited to matching recorded file-tool results.
- **Freshness:** delta carries `computed_at` and the reference's `captured_at`/resolved OID. The view computes on open and explicit Refresh (and may refresh after a completed turn while open), never continuously polling. A newer session event or workspace change after `computed_at` does not silently update the displayed result; the UI shows the timestamp and offers Refresh.
- **Stop/cancel:** in-flight capture/diff subprocesses are killed; the view shows the last valid result or missing baseline, never a partially computed delta presented as complete.

## 6. Attribution

Attribution answers only "what does the session log support?" It never guesses beyond evidence.

| Attribution | Evidence required |
|---|---|
| `RecordedFileTool { block_id, call_id }` | A successful `fs.edit`/`fs.write` result after the selected reference for the normalized path, and the current file SHA-256 equals that result's `sha256` (and no later conflicting recorded result). Use the latest matching action. |
| `RecordedHostAction { ... }` | Reserved for future typed host workspace/Git operations that carry path-level evidence; not added in this phase. |
| `Uncertain { candidates, reason }` | A successful approved `shell.exec` ran in the session between the reference and compute, so it is a possible cause, but path-level authorship is not established. Also used when a recorded edit's result hash no longer matches the current file (`modified after recorded edit`) or multiple candidates exist. |
| `ConcurrentOrExternal` | No supported session action explains the path; includes another Harutal session, external editor, formatter run outside Harutal, build tool, or other process. Label explicitly `Concurrent or external change (authorship unknown)`. |

Rules:

- Failed, denied, pending, or crash-settled attempts never enter the delta. After finding 04, they remain visible in the historical Actions view with typed status.
- A successful write/edit whose preview/diff is unavailable still attributes in the delta when its result `sha256` matches the current content; the historical view explains the unavailable preview.
- A formatter-only change with no file-tool record is never attributed to a file tool. If an approved shell command ran in-session it may be shown as an uncertain candidate; otherwise it is `ConcurrentOrExternal`.
- If this session edited a path and a concurrent process later modified it, the hash mismatch downgrades attribution to `Uncertain`/`ConcurrentOrExternal`; the historical view still shows the recorded edit with its block provenance.
- Rename/delete/type-change attribution follows the same rules; file tools do not rename/delete, so these are usually `Uncertain` (shell candidate) or `ConcurrentOrExternal`.

## 7. Typed model (implementation sketch)

Use named domain types in `harutal-core` (no free-form JSON/strings), deterministic `BTreeMap`/`Vec` ordering, and typed errors. Implementation ownership: capture/diff host service in the post-v1 workspace/Git service (or `harutal-agent` until that crate exists), UI state/rendering in `harutal-app` Review, event payload in `harutal-core`.

```rust
pub struct WorkspaceBaselineId(TypedUuid<WorkspaceBaselineIdTag>);
pub struct CommitOid([u8; 20]); // strict hex newtype; display/parse validated

pub enum DeltaReferenceKind {
    SessionStart,
    TurnStart { turn_id: TurnId },
    NamedRevision { oid: CommitOid, label: Option<String> },
}

pub enum BaselineStatus {
    Captured,
    Partial { reason: CaptureLimit },
    Failed { error: DeltaError },
}

pub enum DeltaPathStatus {
    Added,
    Modified,
    Deleted,
    Renamed { from: PathBuf, similarity: Option<u8> },
    TypeChanged { from: EntryKind, to: EntryKind },
}

pub enum ContentState {
    Text { diff: String },
    Binary { baseline_size: Option<u64>, current_size: Option<u64> },
    Oversize { baseline_size: Option<u64>, current_size: Option<u64> },
    MetadataOnly { reason: ContentUnavailableReason },
    Unavailable { reason: ContentUnavailableReason },
}

pub enum DeltaAttribution {
    RecordedFileTool { block_id: BlockId, call_id: CallId },
    RecordedHostAction { block_id: BlockId, call_id: CallId },
    Uncertain { candidates: Vec<ActionCandidate>, reason: UncertainReason },
    ConcurrentOrExternal,
}

pub struct WorkspaceDelta {
    pub reference: DeltaReferenceKind,
    pub baseline_status: BaselineStatus,
    pub captured_at: Option<MillisTimestamp>,
    pub computed_at: MillisTimestamp,
    pub partial: bool,
    pub files: Vec<DeltaEntry>, // sorted by path; no HashMap
}

pub struct DeltaEntry {
    pub path: PathBuf,
    pub status: DeltaPathStatus,
    pub content: ContentState,
    pub attribution: DeltaAttribution,
    pub added_lines: Option<u32>,
    pub removed_lines: Option<u32>,
}
```

`DeltaError` is a typed enum (`NotGitRepository`, `RevisionNotFound`, `BaselineMissing { reason }`, `BaselineEvicted`, `BaselineCorrupt`, `CaptureLimitExceeded { limit }`, `ScanTruncated`, `Cancelled`, `GitUnavailable`, `Io { ... }`). Never stringly-typed errors in the event or UI.

## 8. UI states

The Review stage has a segmented control **Actions | Workspace delta**; both remain read-only.

### Workspace delta header

- Reference selector: `Turn start` (default for turn scope), `Session start` (default for whole session), `Named revision…` (Git picker; disabled with `Not a Git repository` otherwise).
- Reference label: turn id + capture time, session start time, or commit OID/branch/ref label. If `Named revision` is `HEAD`, show the pre-existing-work caveat.
- Freshness: `Computed <time>` and **Refresh**; a stale hint when new session activity exists after `computed_at`.
- Baseline status banner:
  - `captured`: normal;
  - `partial`: warning naming the limit and that unscanned paths are not reported as deleted;
  - missing/evicted/corrupt/failed: explicit `Baseline unavailable` banner with recorded capture time/status and reason, plus a link to Actions; no net delta is shown and no baseline is auto-created.
- Summary: changed file count, net `+/-` line counts when available, count of unattributed/concurrent paths.

### File list and detail

- File rail rows show status badge, path (or `old → new` for rename), content-state badge (`Binary`, `Oversize`, `Metadata only`, `Content unavailable`), attribution badge, and size delta.
- Detail pane shows a bounded non-wrapping unified diff when `ContentState::Text`; otherwise a metadata card with baseline/current size, mode, content state, reason, and attribution details. Deleted files show baseline metadata/deleted diff when captured.
- Attribution badges: `block N` for verified recorded file tools (click jumps to block), `Uncertain — possible shell command <call>` with explanation, or `Concurrent or external change (authorship unknown)`.
- Clicking a diff line opens the existing inline review comment editor; staging attaches a composer chip only. No file-mutation controls appear anywhere.
- A net-zero historical path can show `Net zero vs reference (recorded edits cancelled)` in its detail when reached from Actions; it is not in the changed-file list.

## 9. Coordination and follow-up

- **Finding 04 first:** its typed-outcome collector, attempt rows, and unavailable-preview rules land before this work changes Review/collector files. Delta uses the same outcome/hash data but never shows failed attempts as changes.
- **Finding 13:** the baseline descriptor is small, log-only, and excluded from archive read/scan paths; snapshot cache is outside the session archive. Measure log-size impact if needed; do not add a per-turn `workspace/changes` event in the first phase.
- **Finding 16:** delta/Actions may jump to blocks/events, but no user-message recall or correction semantics change.
- **Finding 17:** baseline data and workspace delta are not session-memory entries; no new memory keys or snapshot fields.
- **Other UI sessions (01/06/16):** serialize Review/UI edits during implementation; use isolated worktrees for concurrent work per the findings README.
- **No model surface:** no new host tool or SDK function in the first phase. If a model-facing delta tool is proposed later, it needs policy, redaction, bounded output, and a separate ADR/spec.

## 10. Acceptance

Implement the deterministic fixtures and expectations in [workspace-delta-test-matrix.md](workspace-delta-test-matrix.md), including:

1. a disposable workspace with a pre-existing user change, two inverse edits, a formatter-only change, a new file, and a concurrent edit;
2. renames, deleted files, binary/oversize content, no Git repository, and a reopened old session without a baseline;
3. both views checked against the fixture, including zero net change after reversal, reference/freshness/missing-baseline display, and conservative attribution;
4. non-mutation of the real Git index/refs/objects/hooks/filters and no file contents in the session log.
