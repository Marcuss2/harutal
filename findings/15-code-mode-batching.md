# 15 · Measure whether batching host calls improves coding outcomes

**P2 · Unproven performance claim.** One Python program can perform many operations between model requests. That does not imply concurrent host execution or lower total cost on every task.

## Evidence

The [wire mapper](../crates/harutal-llm/src/wire_mapper.rs#L464-L512) still exposes a single function with a Python source argument. The [prompt](../crates/harutal-agent/src/prompt.rs#L30-L41) encourages batching. The [runtime integration assertion](../crates/harutal-agent/tests/m3_integration.rs#L999-L1030) expects serialized nested calls even with Python concurrency constructs. [CodeAct](https://arxiv.org/abs/2402.01030) is motivation for testing executable actions, not a Harutal benchmark.

## Experiment and acceptance

1. Compare ordinary batching against a clearly instructed one-host-call-per-program control inside a test-only harness. Keep model, SDK, worker persistence, authority, initial checkout, response mode, context strategy and task budget fixed. Report compliance and count failures rather than silently excluding them.
2. Use at least a one-line edit, a search/filter task, a multi-file migration and a failed-build repair. Include an error after a completed edit: a failed Python program does not imply rollback. Check the final tree with hidden tests outside the agent workspace.
3. Report paired successes/regressions, model round trips, nested calls, Python tokens, bytes returned to the model, approvals, retries, worker resets, latency and total cost per successful patch. Separate single-step and multi-step tasks. If gains come only from returning less text, report that rather than attributing them to concurrency.

This tests batching, not Python versus JSON. Do not add a second production execution surface, public CLI or native tool mode. Use only approved opt-in live trials; otherwise deliver the deterministic harness and protocol with no efficacy claim.

**Parallel Harutal sessions:** [coordinate first](README.md#parallel-harutal-sessions). Own isolated evaluation fixtures. Coordinate scoring with 14/18/20. Avoid changing runtime scheduling while measuring it; pin the tested revision.
