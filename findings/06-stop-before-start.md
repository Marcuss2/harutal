# 06 · Test Stop between Send and turn startup

**P1 · Race hypothesis, not a reproduced failure.** A Stop issued as soon as the GUI shows work might cancel an old token while a fresh turn proceeds. Establish the actual ordering before patching.

## Evidence

The [GUI](../crates/harutal-app/src/app/mod.rs#L1030-L1042) marks the session running before enqueueing Send. [Stop](../crates/harutal-app/src/session_bridge.rs#L93-L100) immediately cancels the shared token and queues a command. The [bridge](../crates/harutal-app/src/session_bridge.rs#L156-L178) can replace a cancelled token and awaits the current command. The [actor](../crates/harutal-agent/src/actor.rs#L538-L592) builds the message and installs a new token. The [existing bridge test](../crates/harutal-app/src/session_bridge.rs#L267-L284) waits for a running event first.

## Work and acceptance

1. Use a fake provider and deterministic barriers before dequeue, during message preparation and just after token installation. Issue Send then Stop without waiting for a running callback. Count provider requests, terminal events and subsequent commands. Do not rely on sleeps.
2. If confirmed, bind cancellation to the intended turn before work becomes visible. Cover repeated Stop, switching to another session, and a fresh Send immediately after cancellation. Do not let an old Stop cancel the new turn.
3. Require zero provider calls when cancellation wins before dispatch, no retry and no stranded active state. For a logged turn require one terminal event; for a command cancelled before admission require no orphan events. Reopen the session and verify projection parity.

If the ordering is already safe, provide the passing regression and explain the synchronization guarantee instead of rewriting the actor.

**Parallel Harutal sessions:** [coordinate first](README.md#parallel-harutal-sessions). Own the bridge, actor startup and tests. Coordinate app dispatch with 01/04 and token semantics with 07/22. Mid-operation cancellation is a separate issue.
