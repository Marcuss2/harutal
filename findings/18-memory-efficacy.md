# 18 · Isolate the benefit of session memory from the benefit of an existing checkout

**P2 · Evaluation design gap.** The [current benchmark proposal](../docs/research/memory-efficacy-benchmark.md#L103-L111) suggests a fresh session with no prior memory as a baseline. That can remove useful history along with the dictionary. A scripted [recall test](../crates/harutal-agent/tests/compaction_recall_proof.rs#L143-L186) proves retrieval works when requested, not whether a model notices that it needs retrieval.

## Why a matched baseline matters

[CompAct-Bench](https://arxiv.org/html/2611.25673v1) reports that at a late coding boundary, starting from the reconstructed working tree rather than the original repository changed no-history accuracy from 15.6% to 71.9%. Those figures are not a Harutal result. [VibeMemBench](https://arxiv.org/html/2609.23570v1) also distinguishes useful supplied experience from autonomous construction and retrieval.

## Experiment and acceptance

1. Counterbalance a user-only requirement such as CSV line endings. Include tasks where a fixture independently reveals the correct value. Hold the model, workspace snapshot, user turns, projected history, summary text, tool access and continuation budget constant within each comparison. Audit earlier code and recallable blocks for answer leakage.
2. **Access:** branch equivalent evaluation states into empty, correctly seeded and equally sized irrelevant dictionaries. Cross intact history, masked outputs with recall and two summary passes with worker retained versus reset. Add stale values and rejected corrections. Keep memory differences confined to the evaluation harness, not a production off switch.
3. **Adoption:** start before the correction and let the model decide whether to write notes. Count all pairs, including non-writers. Compare against the current harness and a lightweight source-reference alternative. Score emitted bytes and regressions with hidden tests outside the workspace.
4. Predeclare useful gain and tolerable stale-error rates. Report paired wins and losses, task-level uncertainty, regressions after reset, and cost per passing patch including retries. Accept negative results. If only seeded values help, distinguish capture failure from retrieval failure.

**Parallel Harutal sessions:** [coordinate first](README.md#parallel-harutal-sessions). Develop fixtures and scorers alongside 16/17; actual dictionary arms depend on 17. Coordinate budgets with 14/15. Keep paid trials opt-in and separate from deterministic CI.
