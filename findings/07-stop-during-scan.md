# 07 · Verify that Stop interrupts an already-running filesystem scan

**P1 · Timing hypothesis.** A pre-cancelled call returning immediately does not prove that a scan already in progress sees Stop promptly.

## Evidence

The [Monty worker](../crates/harutal-runtime/src/worker.rs#L1180-L1185) allocates a separate cancellation token. One [settlement path](../crates/harutal-runtime/src/worker.rs#L1352-L1361) cancels it after the outer race returns. The [pipeline](../crates/harutal-agent/src/tools/pipeline.rs#L685-L695) calls the filesystem executor synchronously. [Search](../crates/harutal-agent/src/tools/fs/search.rs#L349-L360) checks cancellation while reading. Verify which token those checks see and whether the outer race can make progress during that poll.

## Work and acceptance

1. Exercise a real code-mode read-only search with a controllable reader or test-only checkpoint. After the first chunk, cancel the parent from an independent task, release the checkpoint and count additional chunks. Compare to the existing [filesystem tests](../crates/harutal-agent/src/tools/fs/tests.rs#L1373-L1391).
2. If cancellation is delayed, separate interrupt propagation from the task polling the blocking operation. Bound any offloaded work; dropping a future alone must not leave the scan running. Preserve host-call ordering, limits and policy checks. Do not move mutating file operations into detached jobs.
3. Verify prompt termination without traversing the entire fixture, one settlement per started call, no later result, no leaked task and a usable next turn. Include a normal completion control and a second session that keeps working. Record counts and timing, not just a timeout assertion.

If the issue cannot occur, document the path that delivers cancellation and keep a regression exercising that path.

**Parallel Harutal sessions:** [coordinate first](README.md#parallel-harutal-sessions). Own filesystem dispatch and cancellation tests. Sequence worker edits with 17/21/22 and agree on the parent cancellation contract with 06.
