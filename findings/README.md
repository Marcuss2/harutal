# Harutal findings and agent handoffs

These briefs describe [the reviewed revision](https://github.com/Marcuss2/harutal/tree/06f20aa54608bed9f3a8c4c340219d0e6f96b349) (29 December 2026). They are a research backlog, not new architecture decisions, release commitments or a live assignment board. Source links point into the checkout; line numbers describe that revision. Recheck the named symbols and tests on current main before changing anything.

## Parallel Harutal sessions

You may be running **directly in Harutal alongside other independent Harutal sessions**. They may share the same files, Git index, build output and app data. A separate conversation is not a separate working tree. Sessions do not automatically know who is editing what.

1. **Assign one brief per session.** The human coordinator records the session, finding ID, starting commit, expected files and dependencies outside this shared index. Read [AGENTS.md](../AGENTS.md), then the owning spec or ADR linked in the brief. If already fixed, report the relevant commit and test instead of duplicating work.
2. **Reserve writes before editing.** Prefer separate worktrees for concurrent edits when arranged by the coordinator. Otherwise agree on disjoint paths first. Include shared specs, test helpers, manifests, snapshots and generated outputs. When scopes overlap, one session owns the integration; others can gather evidence or prepare isolated fixtures. Do not run broad formatters, switch branches, stash, clean or reset a shared checkout.
3. **Isolate execution.** Use disposable test workspaces and XDG roots, not another running session’s files or credentials. Prefer separate worktree-local build directories until [12](12-worker-test-path.md) is resolved. Serialize builds if sharing a target or measuring performance. Default to deterministic fake providers. Live requests need explicit approval and a budget.
4. **Agree on publication.** In a shared checkout designate one Git writer at a time for staging, committing and pushing to main under the repository workflow. Review the staged diff and stage only owned paths; never include another session’s pending work. If upstream advanced, coordinate integration rather than force-pushing. The integrator reruns checks on the combined change.
5. **Report the result.** Return the ID, baseline, evidence or reproduction, files changed, exact test results, outstanding decisions and commit if published. Follow the [verification rules](../AGENTS.md#workflow), including visual checks for GUI changes. A successful research task may conclude that no change is warranted.

**Example starting allocation:** one session tackles 10 (two desktop lint sites), one 11 (workflow only), one 12 (test worker discovery) and one 13 (measurement plan only). Sessions 11 and 12 agree on the worker command before CI integration. Run 04 before integrating 05. Build 18’s fixtures while 17 is in design, then measure on the same integrated revision. The parallel notes in each brief are warnings about likely overlap, not an exhaustive lock list.

## Choose a finding

Priority is suggested urgency: **P0** informed consent and trust boundaries, **P1** reliability and near-term work, **P2** measurement or follow-up, **P3** exploration. Priority is independent of evidence strength. Confirmed mismatches can be corrected within existing decisions. For hypotheses, reproduce or disprove first. For proposals, stop at the specified design or experiment until the owning decision permits implementation.

| ID | Brief | Priority | First deliverable |
|---|---|---|---|
| 01 | [Complete Mission Control approvals](01-approval-parity.md) | P0 | Consistent informed review and UI tests |
| 02 | [Responses storage default](02-response-storage-default.md) | P0 | First-request matrix and accurate documentation |
| 03 | [Credential fallback](03-credential-fallback.md) | P0 | Storage lifecycle and disclosure checks |
| 04 | [Review outcomes](04-review-outcomes.md) | P1 | Attempt versus success regression fixtures |
| 05 | [Current workspace delta](05-workspace-delta.md) | P1 | Baseline and attribution design |
| 06 | [Stop immediately after Send](06-stop-before-start.md) | P1 | Deterministic startup race test |
| 07 | [Stop during filesystem scans](07-stop-during-scan.md) | P1 | In-flight cancellation evidence |
| 08 | [Effective input budget](08-context-budget.md) | P1 | Small-window and missing-metadata cases |
| 09 | [Model-specific Responses behavior](09-route-capabilities.md) | P1 | Mixed-route continuation matrix |
| 10 | [Desktop Clippy failures](10-desktop-clippy.md) | P1 | Green lint with preserved behavior |
| 11 | [Independent CI checks](11-independent-ci.md) | P1 | Tests still report when lint fails |
| 12 | [Worker test binary discovery](12-worker-test-path.md) | P1 | Clean default and custom target runs |
| 13 | [Archive read cost](13-archive-read-cost.md) | P2 | Fixed-live-context scaling measurements |
| 14 | [Cache-aware compaction](14-cache-aware-compaction.md) | P2 | Whole-task cost and quality comparison |
| 15 | [Code-mode batching](15-code-mode-batching.md) | P2 | Matched execution experiment |
| 16 | [Traceable user corrections](16-user-corrections.md) | P1 | Correction survival and retrieval design |
| 17 | [Session memory dictionary](17-session-memory.md) | P1 | ADR 0042 reducer and replay contract |
| 18 | [Memory efficacy](18-memory-efficacy.md) | P2 | Matched controls and independent scoring |
| 19 | [OS shell confinement](19-shell-confinement.md) | P0 | Linux enforcement matrix and reviewed scope |
| 20 | [Bounded delegation](20-bounded-delegation.md) | P3 | Read-only comparison before teams |
| 21 | [Program output on failure](21-program-output.md) | P2 | End-to-end event and rendering trace |
| 22 | [Idle worker lifetime](22-idle-workers.md) | P2 | Determine production policy and reset behavior |

## Session prompt

> Work on finding NN in this queue. Read the brief and parallel-session rules first. Other Harutal sessions may be active. Confirm your file scope with the coordinator, recheck the finding on current main and follow the brief’s decision boundary. Report the evidence, changes, tests and remaining dependencies. Leave unrelated work untouched.
