# ADR-0043: Per-model Responses-state detection cache

- **Status:** Accepted
- **Date:** 2026-12-30
- **Deciders:** Harutal maintainers
- **Amends:** [ADR 0031](0031-autodetect-responses-state.md), [ADR 0038](0038-stateful-preflight-probe.md)
- **Supersedes:** none
- **Related:** [design/llm.md](../design/llm.md), [design/skills-and-config.md](../design/skills-and-config.md), [design/gui.md](../design/gui.md), [research/openai-api.md](../research/openai-api.md), [finding 09](../findings/09-route-capabilities.md)

## Context

One provider entry — one base URL and one API protocol — can serve several models with different
`previous_response_id` behavior. ADR 0031 and ADR 0038 scope the rebuildable detection cache to
provider id, base URL, and api, so a resolution found for one model applies to every model behind
that endpoint. The per-turn guard (`probed_stateful` in `crates/harutal-agent/src/turn_loop.rs`)
already includes the model; the persistent cache does not.

The deterministic mixed-route loopback in `crates/harutal-agent/tests/route_capabilities.rs`
serves model A (validates `previous_response_id` and restores the stored chain), model B (accepts
the request and silently ignores `previous_response_id`), and model C (rejects stateful parameters
with 400) from one endpoint, records every request, and reports the user markers each routed model
actually saw. With the provider-scoped cache:

| Scenario | Requests | Result |
|---|---|---|
| A → B → A, cold cache, autodetect | probe→A validated (`stateful` cached), A×2 stateful, B×2 stateful, A×1 | B's **second** request sent `previous_response_id`, which B ignored: the payload carried only the newest user message and the earlier markers were silently lost. No probe ran for B because A's positive entry suppressed it. HTTP 200, no warning. |
| B → A, cold cache, autodetect | probe→B ignored (`stateless` cached), B stateless, A×2 stateless | A, which validates and continues, was permanently forced stateless and never probed. No context loss, but a capability regression with no recovery. |
| A → B, reopened session | same, no new probe | the wrong resolution is read back from disk by every later session. |
| any model switch | `response/chain-reset { model_change }` | safe: `OriginIdentity` includes the model, so the first request after a switch resends the full history and no `previous_response_id` from another origin was ever sent. |

The chain is therefore already origin-scoped; only the capability cache was not.

## Decision

Scope every detection entry to provider id, base URL, api, **and model**, and bound the positive
resolution's lifetime.

- **Cache document version 2.** `$XDG_CACHE_HOME/harutal/response_state.json` becomes
  `{"version": 2, "providers": {<provider>: {"base_url", "api", "models": {<model>:
  {"resolved_response_state", "detected_at_unix_secs"}}}}}`. `stateful_supported`,
  `stateful_unsupported`, `record_stateful_supported`, `record_stateful_unsupported`, and
  `cached_resolved_response_state` take the model id as part of the route key.
- **Migration.** Version 1 entries are provider-wide and cannot be attributed to a model, so they
  are ignored on read and the next write replaces the document with a version 2 one. The cache is
  rebuildable: a legacy entry costs at most one extra probe per model, never a wrong mode. No
  migration step, no reading of v1 data into v2.
- **Expiry.** A positive `stateful` resolution expires after 14 days
  (`RESPONSE_STATE_STATEFUL_TTL_SECS`); an expired entry is ignored, so the next stateful turn
  probes again. A `stateless` resolution never expires. `stateful` is the only resolution that can
  silently lose context when a route changes behavior, and re-verifying it costs one minimal probe
  with synthetic content. `stateless` is the safe direction, and re-probing it could return an
  inconclusive outcome that leaves the next real request stateful on a route that ignores
  continuation. Expired entries are not deleted: they are ignored on read and overwritten when that
  model resolves again.
- **Concurrent writes.** A write merges the route entry into the current version 2 document, writes
  a temp file named `.{file}.{pid}.{counter}.tmp` (process-local atomic counter), and renames it.
  Two sessions in one process no longer share a temp path, and each keeps the other's entries when
  it re-reads. The rename is last-write-wins: a concurrently written entry may still be dropped,
  which costs one extra probe and never a wrong mode. No file lock is added — a stale lock would be
  a new failure mode for a cache that is explicitly rebuildable.
- **Unchanged.** The probe request (synthetic instructions, `ping` input, one output token, no
  tools, no reasoning, no prompt-cache key, not logged as session traffic), the fallback and retry
  rules, the per-turn probe guard, cancellation, the warning budget, the session log's authority,
  and explicit `stateful`/`stateless` modes. No live probe ever carries project content.
- **GUI.** The autodetect note names the model whose resolution it shows and states that the
  detection is cached per provider and model, and that a positive result is re-checked
  periodically.

## Consequences

- Each model behind an endpoint is detected on its own: one probe per route instead of one per
  provider, and switching models no longer carries a resolution from another route.
- A route that silently ignores `previous_response_id` is switched to stateless before its first
  real request even when another model on the same endpoint already validated stateful
  continuation, and a validating route is never downgraded by another model's fallback.
- A positive resolution is re-verified at most every 14 days per route, bounding how long a
  changed provider-side behavior can go unnoticed.
- The cache file grows by one small object per configured model per provider; a legacy or corrupt
  document is replaced on the next write.
- No live provider conformance run is added. The published matrix covers synthetic loopback routes
  only; real model/route combinations behind shared gateways (OpenRouter, OpenCode, vLLM, a local
  router in front of several models) remain unverified and are recorded as unknown in
  [research/openai-api.md](../research/openai-api.md). A live conformance check would be an
  explicit opt-in with synthetic inputs and must separate "supports stateful continuation" from
  "consents to provider-side storage".

## Alternatives considered

| Alternative | Why not chosen |
|---|---|
| Keep provider-scoped keys and reset the entry on every model switch | The resolution returns as soon as that model is used again; it does not fix two models alternating in one session. |
| Keep the version 1 layout and add the model to the provider key | A version bump is needed for the nested format anyway; leaving v1 entries readable as if they were model-scoped is exactly the bug. |
| Treat a model without an entry as inheriting the provider's last resolution until it probes | Retains the silent-loss hazard for the first turn of every new model behind an endpoint. |
| Expire every resolution, including `stateless` | Re-probing a stateless route can be inconclusive (auth, rate limit, transport), which leaves the next real request stateful on a route that ignores continuation. |
| No expiry at all | A route that validated once is trusted forever; a re-pointed model alias or an added translation layer would silently lose context with no detection path. |
| File lock around the read-modify-write | Adds a stale-lock failure mode for a cache whose worst case without it is one extra probe. |

## References

- [ADR 0031](0031-autodetect-responses-state.md), [ADR 0037](0037-stateful-unsupported-fallback.md), [ADR 0038](0038-stateful-preflight-probe.md)
- [design/llm.md](../design/llm.md), [research/openai-api.md](../research/openai-api.md)
- [finding 09](../findings/09-route-capabilities.md)
- `crates/harutal-agent/tests/route_capabilities.rs` — mixed-route matrix and controls
- `crates/harutal-llm/src/response_state.rs` — cache document, migration, expiry
