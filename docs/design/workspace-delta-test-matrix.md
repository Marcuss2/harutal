# Workspace delta test matrix

Deterministic acceptance fixtures for [ADR 0045](../adr/0045-workspace-delta.md) and [workspace-delta.md](workspace-delta.md). Use disposable workspaces with isolated `XDG_CONFIG_HOME`, `XDG_DATA_HOME`, `XDG_STATE_HOME`, and `XDG_CACHE_HOME`; never use a live workspace or a real provider. The implementation must land after finding 04's outcome rules and must not change the v1 Review collector's historical semantics except as finding 04 requires.

## 1. Base fixture: `delta-fixture`

Create a fresh Git repository with one initial commit containing:

| Path | Initial content / kind |
|---|---|
| `.gitignore` | `ignored.tmp
build/
` |
| `staged.txt` | `base
` |
| `unstaged.txt` | `base
` |
| `inverse.txt` | `alpha
` |
| `format.txt` | `let x=1
` |
| `rename-old.txt` | 20 deterministic lines (`line 01
` … `line 20
`) |
| `deleted.txt` | `delete me
` |
| `binary.bin` | bytes `00 01 02 03` (NUL/invalid UTF-8) |
| `oversize.txt` | 1,100,000 deterministic ASCII bytes (above the 1 MiB per-file content cap) |
| `concurrent.txt` | `concurrent
` |

Before the session starts, create **pre-existing user work**:

1. Change `staged.txt` to `staged user change
` and `git add staged.txt` (staged).
2. Change `unstaged.txt` to `unstaged user change
` (unstaged).
3. Create untracked `preexisting-untracked.txt` with `untracked user file
`.
4. Create ignored `ignored.tmp` with `ignored
` and ignored `build/out.txt`.

Record `git status --porcelain=v2`, the real index file bytes/digest, `HEAD` OID, refs, and `.git/objects` inventory before starting the session.

## 2. Base fixture turn script

Start a session (captures `session_start` baseline). Run one turn with these blocks:

| Block | Action | Recorded? |
|---|---|---|
| block 0 | `fs.edit(inverse.txt, alpha → beta)` | yes, successful |
| block 1 | `fs.edit(inverse.txt, beta → alpha)` | yes, successful |
| block 2 | `fs.write(new-file.txt, "new\n")` | yes, successful |
| block 3 | approved `shell.exec` formatter (`format.txt` becomes `let x = 1;\n`) | shell call only; no file-tool edit |
| block 4 | approved `shell.exec` rename (`mv rename-old.txt rename-new.txt`) | shell call only |
| block 5 | approved `shell.exec` delete (`rm deleted.txt`) | shell call only |
| concurrent process | second Harutal session/external process changes `concurrent.txt` to `concurrent edit\n`, rewrites `binary.bin` to `00 01 03`, and appends a line to `oversize.txt` | not recorded in this session |

Leave `staged.txt`, `unstaged.txt`, `preexisting-untracked.txt`, and `ignored.tmp` untouched.

### Expected historical Actions view (session scope)

| Path | Historical result |
|---|---|
| `inverse.txt` | Present with two block entries (block 0, block 1), nonzero added/removed churn (2 added / 2 removed total), latest recorded diff; both actions remain visible even though net workspace delta is zero |
| `new-file.txt` | Present, block 2, 1 added line, diff recorded |
| `format.txt`, `rename-new.txt`, `deleted.txt`, `binary.bin`, `oversize.txt`, `concurrent.txt` | Not present as file-tool changes (no successful `fs.edit`/`fs.write` record) |
| `staged.txt`, `unstaged.txt`, `preexisting-untracked.txt`, `ignored.tmp` | Not present |

The Actions view records operations only; it makes no net-workspace claim.

### Expected Workspace delta view (session-start reference)

| Path | Status | Content state | Attribution | Notes |
|---|---|---|---|---|
| `new-file.txt` | Added | Text diff `+new` | `RecordedFileTool` block 2 | current SHA-256 equals `fs.write` result `sha256` |
| `format.txt` | Modified | Text diff (`-let x=1` / `+let x = 1;`) | `Uncertain` — candidate approved shell block 3 (no file-tool match) | formatter-only change outside file tools |
| `rename-new.txt` | Renamed from `rename-old.txt` | Text diff available from baseline/current snapshots | `Uncertain` — candidate approved shell block 4 | rename shown as `old → new`; no rollback |
| `deleted.txt` | Deleted | Deleted text diff from captured baseline | `Uncertain` — candidate approved shell block 5 | baseline text was captured |
| `concurrent.txt` | Modified | Text diff | `ConcurrentOrExternal` (authorship unknown) | external/concurrent edit not in this session log |
| `binary.bin` | Modified | `Binary` (size change, no text diff) | `ConcurrentOrExternal` | no content rendered; metadata/size only |
| `oversize.txt` | Modified | `Oversize` (size change, no content diff) | `ConcurrentOrExternal` | baseline captured metadata only; never read/render content |
| `inverse.txt` | **Absent (net zero)** | — | — | delta summary shows 0 net change for this path; detail may say `Net zero vs reference (recorded edits cancelled)` |
| `staged.txt`, `unstaged.txt`, `preexisting-untracked.txt` | **Absent** | — | — | pre-existing work is in the baseline; classifications unchanged |
| `ignored.tmp`, `build/out.txt` | **Absent** | — | — | ignored files excluded from baseline/delta |

Delta summary counts: 7 changed paths (1 added, 4 modified, 1 renamed, 1 deleted), with unattributed/concurrent count including the external changes. Historical summary still reports `inverse.txt` churn and `new-file.txt`.

### Non-mutation assertions

After session-start capture (before any session edit) and after baseline/turn capture:

- `git status --porcelain=v2` shows the same staged/unstaged/untracked classifications for pre-existing paths; `staged.txt` is still staged, `unstaged.txt` still unstaged, `preexisting-untracked.txt` still untracked.
- Real index file digest/bytes are unchanged by capture; `git diff --cached` still shows only the pre-existing staged change.
- `HEAD`, refs, and `.git/objects` inventory are unchanged by capture; no baseline objects are written into the repository.
- A fixture hook (`pre-commit`, `post-checkout`, etc.) that writes a marker does not run; a `.gitattributes` clean/smudge filter that writes a marker does not run during capture/diff.
- Baseline cache exists only under `$XDG_CACHE_HOME/harutal/workspace-delta/<session-id>/`; `events.jsonl` contains only the small `workspace/baseline` descriptor, with no paths, diffs, or file contents; session `blobs/` is unchanged.

## 3. Reference-point matrix

| Case | Setup | Expected |
|---|---|---|
| Turn start isolates a turn | Turn 2 starts after turn 1 changes; in turn 2 write `turn2.txt` and do two inverse edits on `inverse2.txt` | `turn_start` delta shows only `turn2.txt`; `inverse2.txt` net zero; turn 1 paths absent. `session_start` delta shows turn 1 + turn 2 changes. |
| Session start includes turn changes | Same fixture | `session_start` includes all session changes; pre-existing staged/unstaged/untracked remain absent. |
| Named revision HEAD | Before any commit in session, select `named_revision = HEAD` | Shows pre-existing staged/unstaged/untracked (`staged.txt`, `unstaged.txt`, `preexisting-untracked.txt`) plus session changes; UI shows the "includes pre-existing changes / not turn isolation" caveat. |
| Commit during turn | In a turn, write `committed.txt` and commit it via an approved/host Git action | `turn_start` delta still shows `committed.txt` (working tree differs from turn-start baseline). `named_revision = HEAD` no longer shows it, proving HEAD does not isolate the turn. |
| Missing named revision | Select a nonexistent commit/ref | Typed `REVISION_NOT_FOUND`; no crash; other references still work. |
| Missing turn/session baseline | Old session log with no `workspace/baseline` event | Delta shows `Baseline unavailable — no baseline recorded` with reference; no net delta, no auto-capture on open; historical Actions still works; named Git revision remains usable. Sending a new turn captures a turn-start baseline for that new turn only. |
| Evicted/corrupt baseline | Delete or corrupt the baseline cache directory after capture, reopen session | Delta shows `Baseline unavailable` with recorded capture time/status and eviction/corruption reason; no false empty delta; historical Actions and named Git revision still work. |
| Freshness | Open delta, then change a file externally, then Refresh | Before Refresh shows old `computed_at`; after Refresh shows new `computed_at` and new path status. No continuous polling. |

## 4. Edge-case matrix

| Case | Setup | Expected |
|---|---|---|
| Rename by similarity | `rename-old.txt` → `rename-new.txt` with same content via shell/external | Git snapshot: `Renamed { from: rename-old, similarity }`; non-Git: exact-hash rename if hash captured, otherwise Deleted + Added. Never inferred from file-tool history. |
| Rename + edit | Rename and change content so similarity drops below threshold | Deleted + Added; attribution uncertain/external; no false rename claim. |
| Deleted file, baseline text captured | `rm deleted.txt` | Deleted with baseline metadata and deleted diff; no restore/rollback action. |
| Deleted file, baseline content unavailable | Delete an oversize/binary file | Deleted metadata-only row (`Oversize`/`Binary`/`Unavailable`); no content diff; no error. |
| Binary modified | Change `binary.bin` bytes | Modified, `Binary`, size delta, no content/diff rendered or stored as text. |
| Oversize modified | Append to `oversize.txt` | Modified, `Oversize`, size delta, no content read into snapshot/diff; baseline metadata-only. |
| No Git repository | Copy fixture without `.git`; start session; edit one file via `fs.write`, change one externally, do inverse edits | Session/turn delta works from bounded metadata manifest: `fs.write` path Added/Modified attributed by hash; external change Modified metadata-only (`Content unavailable`/`Metadata only`, no baseline diff); inverse net zero; named revision disabled with `NOT_A_GIT_REPO`; no `.git` creation. |
| Concurrent edit to same path as recorded edit | `fs.edit(concurrent.txt, ...)` succeeds (block N), then external process overwrites it | Historical Actions shows recorded edit with block N; delta shows Modified with `Uncertain`/`ConcurrentOrExternal` because current hash ≠ recorded result `sha256`; never attributes the external content to block N. |
| Formatter-only change | Approved shell formatter (in-session) vs external formatter | In-session shell: `Uncertain` candidate shell call, never `RecordedFileTool`. External: `ConcurrentOrExternal`. |
| Failed/denied/pending attempts | Include pending write, denied edit, failed edit, successful write without diff, successful edit with diff (finding 04 fixture) | Failed/denied/pending attempts never appear in delta. Historical Actions shows attempt status per finding 04; successful write without diff still attributes in delta if result hash matches, historical shows preview unavailable. |
| Zero net reversal | Two inverse edits in one or different blocks | Delta has no entry for path; summary notes net-zero recorded path; historical Actions shows both actions and churn. |
| Partial/truncated baseline | Configure tiny test caps (entries/content) or use large fixture | Baseline status `partial`; UI warning; captured paths still diffed; unscanned paths never reported Deleted; no crash. |
| Cache retention | Exceed retained turn baselines/global cache | Oldest turn baselines evicted LRU; selecting an evicted reference shows missing baseline; session-start baseline retained if within cap; session deletion removes the session cache directory. |
| Stop during capture/diff | Slow/large fixture, press Stop during baseline capture or Refresh | Capture/diff cancelled, process group killed, partial result not marked `captured`; view reports missing/failed or previous valid result; repository unchanged. |
| Protected/excluded paths | Include `.git/config`, credentials file path, symlink to outside workspace, nested repo/submodule, ignored file | None are captured/rendered; symlink outside not followed; nested repo reported as gitlink metadata only; ignored file absent; protected file never read into snapshot. |
| Secret redaction | Put a resolved credential canary in a changed text file | Rendered diff/errors pass the host redaction pass; canary not shown; snapshot cache still disposable and not in session log. |
| Baseline descriptor compatibility | Open log with `workspace/baseline` in an older reader | Unknown event preserved/skipped; model projection, compaction, memory restore, and archive summaries ignore it; no format bump required for the additive event. |
| No model surface | Inspect generated SDK after implementation | SDK digest and tool list unchanged; workspace delta is not a model tool in this phase. |

## 5. UI state-to-view assertions

- Review shows separate **Actions** and **Workspace delta** modes; switching does not mutate files or index.
- Delta header displays selected reference (turn/session/named revision), capture time or resolved OID, `computed_at`, Refresh, partial/missing baseline banner, and read-only indication.
- File rail displays status, rename `old → new`, content-state badge, attribution badge, and size delta; selection persists across Refresh when path still exists.
- Verified file-tool attribution links to the block (`block N` jump); uncertain shell attribution names the candidate call but labels uncertainty; concurrent/external rows say authorship is unknown.
- Binary/oversize rows render metadata cards, not text; missing baseline renders an explicit unavailable state with no changed-file list; net-zero historical path shows zero-delta detail when reached from Actions.
- No rollback, restore, apply, stage, unstage, revert, checkout, or reset controls exist in either view; inline comments only stage composer chips.
- Narrow layout (`< 720 px`) keeps reference/freshness/baseline status reachable and does not overlap the diff/detail pane; follows `ui-guidelines.md` and `gui.md` layout rules.
- Stop cancels a running delta Refresh and leaves the last valid view or missing-baseline state.

## 6. Suggested deterministic implementation tests

1. Pure unit tests for reference/status/attribution enums, manifest comparison, net-zero detection, rename detection, content-state classification (text/binary/oversize/metadata-only), and typed errors.
2. Host integration tests using disposable temp repositories and a fake/scripted provider or direct host action script; assert session log event payload, cache layout/caps/eviction, repo non-mutation, and both view projections.
3. GUI state-to-view tests (egui_kittest) for reference selector, freshness, missing/partial baseline, attribution badges, net-zero detail, read-only controls, and narrow layout; include visual snapshots per `ui-guidelines.md` when the GUI implementation lands.
4. No live provider/network tests; no shared real workspace; use isolated XDG roots and temporary repos.
