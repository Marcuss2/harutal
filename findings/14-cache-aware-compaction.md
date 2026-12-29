# 14 · Evaluate compaction by remaining task cost, not characters removed

**P2 · Observed cache loss; optimization is experimental.** Reducing the live prompt may be necessary for correctness even when it makes the next request more expensive.

## Evidence and calculation

The [dogfood measurements](../docs/plans/dogfood-findings.md#L21-L30) around sequence 10,537 show input dropping from 647,976 to 234,064 and cached input dropping from 647,436 to 5,148. Uncached input therefore rose from 540 to 228,916. At sequence 752 even total input increased. The [current rubric](../crates/harutal-agent/src/prompt.rs#L73-L82) already discusses cache cost; measure whether its advice is effective.

For an illustrative cached-to-uncached price ratio r, the immediate difference is 228,376 − 642,288r in uncached-token equivalents. If both alternative prefixes are fully cached thereafter, later savings are 413,912r per request. At r = 0.10 the difference takes about four additional requests to recover; at 0.01 about 54. Adjacent requests are not controlled alternatives. These figures omit write charges, expiry, summary output, new input and quality effects. They are not a provider bill.

## Experiment and acceptance

1. Replay matched tasks from equivalent workspace and history states. Compare current SelfCompact, older-result masking with recall, and masking before summarizing. Include near-finished tasks, long continuations, repeated corrections and impending overflow.
2. Report actual cached/uncached usage, output, retries, resets, latency and independent patch success. Use route-specific prices only where known. Distinguish missing cache data from zero hits. Compare cost per passing patch, including failed attempts.
3. Produce a recommendation by model, route and budget. Keep hard safety limits, protected messages, completed answers and manual compaction intact. A cost heuristic must never suppress necessary overflow protection. Use deterministic fixtures first; live comparisons require opt-in and a spend limit.

**Parallel Harutal sessions:** [coordinate first](README.md#parallel-harutal-sessions). Own the experiment, not shared policy. Freeze budget inputs with 08, route behavior with 09 and comparable task definitions with 15/18. Sequence prompt/turn-loop changes with 16/17/21.
