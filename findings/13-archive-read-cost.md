# 13 · Measure the cost of stats and recall as sealed history grows

**P2 · Performance hypothesis, not a measured regression.** The UI and agent have incremental paths, but a small model-facing result can still require reading a long archive.

## Evidence

[ADR 0036](../docs/adr/0036-segmented-session-log.md) defines an active checkpoint and immutable sealed history. The [turn cache](../crates/harutal-agent/src/turn_loop.rs#L102-L124) reads suffixes. In contrast, [stats](../crates/harutal-agent/src/tools/context_read.rs#L102-L110) and [recall](../crates/harutal-agent/src/tools/context_read.rs#L204-L253) call a full-prefix reader. [The store](../crates/harutal-store/src/jsonl.rs#L470-L499) follows earlier segments. Pagination bounds the returned text, not necessarily the work performed. [The continuation reader](../crates/harutal-store/src/jsonl.rs#L378-L404) also tries full history before its damaged-segment fallback.

## Experiment and acceptance

1. Build deterministic synthetic sessions with identical live context and 1, 10 and 100 sealed segments, scaling down if needed and reporting actual sizes. Compare cold open, first post-restart request, stats, recent/old recall and consecutive pages from the same block.
2. Separate wall time, bytes read/decompressed, peak memory and number of segments visited. Report median and p95 with sample counts, warm/cold method and machine details. Compare results and redaction against the current full reconstruction.
3. If cost grows materially, evaluate live checkpoint reads for stats and a disposable block-to-segment index for recall. Define invalidation after split or repair. Check legacy single-file sessions, missing or damaged history, multiple summary merges and exact page boundaries. Preserve explicit integrity errors; never treat an unavailable archive as empty history.

The first deliverable is a reproducible measurement and go/no-go recommendation. Avoid introducing a second authoritative store on speculation.

**Parallel Harutal sessions:** [coordinate first](README.md#parallel-harutal-sessions). Own a separate benchmark fixture. Coordinate checkpoint, projection and recall edits with 05/16/17. Do not benchmark while another session is saturating disk or CPU.


## Resolution (2026-12-29)

Measured with the deterministic fixture [`crates/harutal-agent/tests/archive_read_cost.rs`](../crates/harutal-agent/tests/archive_read_cost.rs); full methodology and release numbers are in [archive-read-cost.md](../docs/research/archive-read-cost.md). At 100 sealed segments, the old full-prefix path cost 83 ms / 438 KiB per stats or recent recall; active-only checkpoint reads took 1.6–2.1 ms and lazy verified old-block recall took 2.9 ms.

Implemented: `context.stats`, actor open, turn-loop cache, recovery, `context.compact`, and complete compaction use the active checkpoint; `context.recall` reads active first and locates/verifies only the sealed segment containing a shadowed block (`JsonlLog::read_sealed_segment_for_range`), returning explicit integrity errors for missing/damaged history. No persistent index or second store was added. Tests cover full-reconstruction parity, multiple summary merges, exact Unicode page boundaries, redaction, legacy single-file logs, and damaged sealed history.

Follow-up: `context.recall` treats blocks created and compacted inside the active post-split segment as active-segment blocks and renders them from active events; GUI open/reload uses `JsonlLog::read_context_prefix()` as an active-only read and never decompresses sealed segments, while explicit full-history context reads use `read_full_history_context_prefix()` and preserve `CorruptSegment` / `sealed_history_error` reporting.
