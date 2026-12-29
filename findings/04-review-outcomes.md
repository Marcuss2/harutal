# 04 · Distinguish attempted file changes from successful edits

**P1 · Confirmed aggregation behavior.** Opening Review after an unsuccessful edit can put a file in the changed-file list even though that operation did not modify it.

## Evidence

The [UI projection](../crates/harutal-store/src/projection/ui.rs#L515-L531) retains calls and their outcomes. The [collector](../crates/harutal-app/src/inspector.rs#L108-L185) selects file edits and writes, extracts a diff on success, then constructs a change even when no successful diff was found. A later unsuccessful attempt can therefore affect the block attached to a previous change. A successful write can also legitimately lack a diff. Filtering out all empty strings would lose useful evidence.

## Work and acceptance

1. Build a deterministic timeline with a pending write, denied edit, failed edit, successful write without diff and successful edit with diff. Append a failed retry to the successfully edited path in a later block.
2. Derive change status from the typed outcome, not the presence of diff text. Keep attempts visible in the action history. Preserve successful changes with unavailable previews and explain that condition to users.
3. Check file counts, added/removed counts, block links and the selected file in both turn and session views. Failed retries must not steal provenance. Verify updates when a pending result settles and after reopening the session. Include two files with the same basename.

This view records operations; do not make a net-workspace claim or start scanning the filesystem. That is [05](05-workspace-delta.md).

**Parallel Harutal sessions:** [coordinate first](README.md#parallel-harutal-sessions). Own the collector, cached view and targeted Review fixtures. Land before 05 changes these paths. Serialize shared UI files with 01/06/16.
