# 02 · Reconcile the documented Responses default with the first request

**P0 · Confirmed documentation mismatch; changing the default is a separate decision.** A user relying on the quick start may believe provider storage is disabled unless explicitly enabled.

## Evidence

The [overview](../README.md#L12) describes stateless as default. The [security design](../docs/design/security.md#L42-L46) describes autodetect, but its earlier summary and [test expectation](../docs/design/security.md#L80) still say opt-in. The [schema](../crates/harutal-config/src/schema/mod.rs#L402-L414) defaults to autodetect. On Responses this can start stateful, including the [synthetic preflight](../docs/adr/0038-stateful-preflight-probe.md#L17-L38). The [wire mapper](../crates/harutal-llm/src/responses.rs#L159-L174) sends an explicit store flag. The settings warnings already explain retention in some states.

## Work and acceptance

1. Trace an omitted setting, explicit stateless, explicit stateful and autodetect through a fake endpoint. Capture the probe separately from the first request containing user content. Repeat for a cold cache, cached fallback and Chat Completions.
2. Correct active onboarding, examples, the security summary and test instructions. Mark historical decisions as superseded where needed rather than rewriting the history. Explain that local logs, provider storage, prompt caching and the provider’s wider retention policy are distinct.
3. Check that explicit stateless never sends a stateful probe, stored request or previous-response ID. Verify UI wording before first send and after fallback. Document what happens when the probe is inconclusive. Use synthetic data only.

A different default or a first-use consent gate needs a decision covering existing configs with omitted fields. Do not silently migrate them as a documentation fix.

**Parallel Harutal sessions:** [coordinate first](README.md#parallel-harutal-sessions). Own the overview and Responses wording. Serialize shared security/config docs with 03 and 19; coordinate cache tests with 09 and settings changes with 08.
