# 20 · Test one bounded read-only delegation before scaling to teams

**P3 · Research proposal, not a missing v1 requirement.** Multiple independent desktop sessions are not the same as recursive model calls or a collaborating team. Determine whether delegation adds value beyond local Python filtering.

## Evidence

[ADR 0007](../docs/adr/0007-agents-rlm-teams-compaction.md#L26-L33) describes bounded, resumable children separate from teammates. The [RLM paper](https://arxiv.org/abs/2512.24601) treats large inputs as external data that a program can partition and examine. It does not show that multiple writers to the same repository are beneficial. The [goals research](../docs/research/checklist-goal-systems.md#L103-L121) explicitly leaves automatic continuation undecided.

## Experiment and acceptance

1. Design one read-only question over a synthetic long log or a pinned repository snapshot. Require a conclusion and verifiable file ranges or event references. Hide the scoring key. Use a single local filtering program as the baseline and one fresh-context child as the comparison.
2. Define limits for aggregate tokens, requests, time, depth and child count, including retries. Specify inherited permissions, cancellation propagation, attribution, resume after worker loss and stale evidence when the underlying workspace changes. A child cannot expand the parent’s authority.
3. Test normal completion, insufficient budget, child error, parent Stop, restart and contradictory evidence. Report correct answers with valid references, unsupported claims, latency and total parent-plus-child cost. Preserve a negative outcome if local filtering wins.

The first deliverable is an evaluation protocol and fake-provider fixture, not a production scheduler. Defer shared write access, background goal loops, teammate messaging and broad integrations until the evidence and authority model support them.

**Parallel Harutal sessions:** [coordinate first](README.md#parallel-harutal-sessions). Own a separate research fixture. Reuse 15’s scoring definitions where appropriate. Production work depends on reviewed budget, lifecycle and isolation decisions, including 19. Do not delegate work to other sessions merely because this brief discusses delegation.
