# 05 · Distinguish recorded edit history from the current workspace delta

**P1 · Product gap, not a failed Git implementation.** A reviewer deciding what to keep needs to see what is different now, including changes outside the file tools.

## Evidence

[Review](../crates/harutal-app/src/review.rs#L1-L49) offers file and block navigation. Its [input](../crates/harutal-app/src/inspector.rs#L128-L185) adds historical counts, retains the latest available diff and groups edits by block. A change followed by its inverse can have nonzero historical churn but no net delta. An approved formatter or a second Harutal session can modify the same path without a matching file-tool record in this session.

## Work and acceptance

1. Start with a design based on the [workspace research](../docs/research/git-repositories-and-workspaces.md). Define the reference point: start of a turn, session or a named revision. Explain how to preserve pre-existing staged, unstaged and untracked work. Comparing only to HEAD does not isolate a turn.
2. Use a disposable workspace with an existing user change, two inverse edits, a formatter-only change, a new file and a concurrent edit. Specify results for renames, deleted files, binary/oversize content, no Git repository and a reopened old session without a baseline.
3. Keep a distinct historical action view. In a read-only delta view show the reference, freshness and any missing baseline. Attribute only supported actions; label uncertain or concurrent authorship. Confirm both views against the fixture, including zero net change after reversal.

The first deliverable is an approved design and test matrix. Do not add rollback, alter the index or capture unrestricted file contents. Respect workspace limits and retention decisions.

**Parallel Harutal sessions:** [coordinate first](README.md#parallel-harutal-sessions). Design in parallel with 04; integrate after its outcome rules settle. Coordinate any new snapshot/log format with 13/16/17. Use isolated working trees for implementation; intentionally shared fixtures only for concurrency tests.
