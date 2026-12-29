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
