# 21 · Trace program output through failure and cancellation

**P2 · Source/spec discrepancy to verify end to end.** A program may print useful diagnostics before it fails. A user waiting for a long computation should know whether progress is live, buffered or discarded.

## Evidence

The [runtime design](../docs/design/tools.md#L129) describes streaming logs to the event sink. The [worker print callback](../crates/harutal-runtime/src/worker.rs#L1190-L1192) pushes into an output buffer. [Outcome mapping](../crates/harutal-agent/src/turn_loop.rs#L2215-L2247) uses logs on success and ignores additional failure fields. A [timeline fixture](../crates/harutal-app/src/timeline/tests.rs#L690-L705) can establish rendering, but cannot prove the live worker emitted an event. Check for another producer before concluding that output is lost.

## Work and acceptance

1. Run a real worker with a fake provider. Print a unique benign marker before a controlled wait, then complete, raise an exception or Stop. Observe UI events before release, durable events, final tool output, the next model request and replay. Capture which surfaces actually contain the marker.
2. If the discrepancy holds, agree on bounded live output and failure diagnostics under the owning spec. Keep human-facing progress separate from model-facing result text. Avoid duplicating logs into the next prompt. Preserve cancellation and event ordering; respect output caps and do not write after settlement.
3. Verify repeated prints, large output, a synthetic redaction marker split across chunks, timeout and a crash. A sentinel must never appear unredacted, even transiently. Reopening must not duplicate output. If buffering is intended, resolve the spec explicitly rather than claiming streaming.

**Parallel Harutal sessions:** [coordinate first](README.md#parallel-harutal-sessions). Own output fixtures first. Sequence worker and turn-loop changes with 07/09/14/17/22. Coordinate event schema and timeline changes before implementing new events.
