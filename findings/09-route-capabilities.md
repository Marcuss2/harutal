# 09 · Test Responses continuation across models behind one endpoint

**P1 · Compatibility hypothesis.** Rejecting an unknown previous-response ID demonstrates ID validation. It does not show that the provider restores the correct prior content for every routed model.

## Evidence

[ADR 0038](../docs/adr/0038-stateful-preflight-probe.md) defines the minimal negative probe and its inconclusive outcome. The [per-turn key](../crates/harutal-agent/src/turn_loop.rs#L994-L1017) includes the model, while the persistent [detection cache](../crates/harutal-llm/src/response_state.rs#L1-L35) is provider-oriented. A cached positive result can suppress another probe. This is intentional behavior to evaluate, not evidence that a specific provider loses history.

## Work and acceptance

1. Build a deterministic two-model loopback endpoint. Model A honors continuation; B ignores it or rejects the parameters. Run A → B → A with cold, warm and reopened caches. Inspect the first real payload after each switch and whether a previous ID from another origin is ever used.
2. Add controls for a valid continuation, expiry, an inconclusive probe, explicit stateless and explicit stateful. [The shared harness](../crates/harutal-agent/tests/common/mod.rs#L172-L179) pre-seeds support in some fixtures; arrange test state deliberately. Demonstrate whether a marker from the first input survives a second request, not just HTTP success.
3. Report the matrix and decide whether model-scoped keys, invalidation or expiry are justified. For a cache change, specify version migration and concurrent writes by separate sessions. Preserve fallback, retry limits, cancellation and log authority. No silent live probes with project content.

A live conformance test belongs behind explicit opt-in with synthetic inputs. Publish only tested model/route combinations, including unknowns. Separate support from storage consent.

**Parallel Harutal sessions:** [coordinate first](README.md#parallel-harutal-sessions). Own detection-cache fixtures and the compatibility matrix. Agree on the first-send contract with 02; serialize edits to the turn loop and shared test harness with 08/12/14/17/21.
