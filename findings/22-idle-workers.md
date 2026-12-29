# 22 · Establish the actual lifetime of idle Monty workers

**P2 · Lifecycle hypothesis.** The ability to reset a worker is not proof that the desktop automatically evicts idle workers. Several open Harutal sessions make the distinction visible in both resource use and Python state continuity.

## Evidence

The [runtime contract](../docs/design/tools.md#L134) describes idle eviction. A [worker test](../crates/harutal-runtime/src/worker/tests.rs#L964-L991) explicitly requests a reset with the idle-eviction reason. Follow [session setup](../crates/harutal-app/src/app/mod.rs#L807-L840) through [session close](../crates/harutal-app/src/app/mod.rs#L982) and inspect the underlying pool configuration for an independent timer. Do not infer the absence of an eviction policy from a single search for the reset enum.

## Work and acceptance

1. Establish which component owns active and idle workers, what counts as activity and whether a timer, capacity pressure, explicit close or process exit releases them. In isolated sessions run distinct small programs, switch tabs and track process lifetimes, retained state and reset events. Avoid using live credentials.
2. If no automatic policy exists, report measured idle cost and seek a decision: narrow the specification or introduce an explicit idle/capacity policy. Do not invent a timeout that silently discards user-visible working state. If automatic eviction exists, demonstrate its trigger and notification path.
3. Use a controlled clock or deterministic pressure fixture. Cover two idle sessions, a long active program, a pending approval and concurrent close/resume. Eviction must not interrupt active work or affect a different session. After actual state loss require one truthful reset notice, fresh Python globals, intact log and usable next request. If 17 has landed, verify dictionary restoration separately.

**Parallel Harutal sessions:** [coordinate first](README.md#parallel-harutal-sessions). Own lifecycle observations. Coordinate worker changes with 07/17/21 and session ownership with 06. Use isolated temporary state so other running Harutal sessions are neither observed nor stopped.
