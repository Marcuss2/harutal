# ADR-0038: Stateful preflight probe for silent `previous_response_id` ignores

- **Status:** Accepted
- **Date:** 2026-12-27
- **Deciders:** Harutal maintainers
- **Amends:** [ADR 0026](0026-stateful-responses.md), [ADR 0031](0031-autodetect-responses-state.md), [ADR 0037](0037-stateful-unsupported-fallback.md)
- **Related:** [design/llm.md](../design/llm.md), [design/skills-and-config.md](../design/skills-and-config.md), [design/sessions.md](../design/sessions.md), [design/gui.md](../design/gui.md)

## Context

ADR 0031 and ADR 0037 detect providers that reject `store`/`previous_response_id` or age out stored responses. A third class of provider accepts the request but silently ignores `previous_response_id` and/or `store`: the response succeeds, but the provider has no earlier chain, so only the delta input is seen. The session then appears healthy while losing context. Providers such as DeepSeek document that some unsupported Responses parameters are silently ignored; the same behavior is possible from a proxy or compatible server.

Passive detection cannot distinguish this case from a real continuation: both return a completed response. A preflight probe can: send a syntactically valid but nonexistent `previous_response_id` with a one-token request. A provider that checks the id rejects it as unknown/expired; a provider that ignores it returns a normal response.

## Decision

- **When to probe.** Before the first stateful Responses request in a turn, when `api = "responses"` and `response_state` is `autodetect` or `stateful`:
  - `autodetect` probes only when the per-provider cache has neither a `stateless` nor a `stateful` resolution.
  - explicit `stateful` probes unless the cache has a positive `stateful` resolution; it ignores a cached `stateless` resolution.
  - explicit `stateless` and Chat Completions never probe.
- **Probe request.** One minimal Responses request: `store: true`, `previous_response_id` set to a fixed syntactically valid nonexistent id (`resp_harutal_stateful_probe_00000000000000000000000000000000`), a one-token `max_output_tokens`, no tools (`tool_mode = None`), no reasoning, no prompt-cache key, and a minimal instruction/input. It uses the resolved provider, model, base URL, and credential.
- **Probe is not session traffic.** It appends no `request/header`, `request/attempt`, `request/retry`, `request/failed`, or `usage` events, and emits no provisional stream deltas. It does not advance a chain. Transient transport retries inside the provider client may still occur; they are not logged as session attempts.
- **Outcomes.** The first stream event decides:
  - any non-`Failed` event (or a 2xx stream that emits a response) => **ignored**;
  - `Failed(ExpiredPreviousResponseId)` => **validated**;
  - `Failed(StatefulUnsupported)` => **unsupported**;
  - cancellation => **cancelled**;
  - stream end with no event or any other failure => **inconclusive**.
- **`autodetect` behavior.**
  - ignored => switch the session to stateless, log `response/chain-reset { reason: "stateful_probe_ignored" }` if an earlier chain tip exists, and continue with a stateless request. After that request succeeds, cache `resolved_response_state = "stateless"` and append one durable runtime warning naming the ignored probe.
  - unsupported => switch to stateless, log `response/chain-reset { reason: "stateful_unsupported" }` if a chain tip exists, and after the stateless request succeeds cache stateless and append the warning.
  - validated => cache `resolved_response_state = "stateful"` immediately and continue stateful; no warning is appended.
  - inconclusive => continue stateful without writing a cache entry; the existing explicit-rejection and two-expiry detection paths remain.
  - cancelled => end the turn with the normal Stop result.
- **Explicit `stateful` behavior.**
  - validated => cache stateful and continue.
  - ignored or unsupported => log a chain reset if a tip exists, append one durable `diagnostic/error { Runtime }`, show the error in the UI, and end the turn with `Error`; send no real request and write no cache.
  - inconclusive => continue stateful without a cache entry.
- **Cache.** `$XDG_CACHE_HOME/harutal/response_state.json` version 1 gains `resolved_response_state = "stateful"` alongside `"stateless"`. `ResponseStateCache::stateful_supported` reads the positive entry; `record_stateful_supported` writes it. Entries remain scoped by provider id, base URL, and api. A positive stateful entry skips the probe; a stateless entry is used only by `autodetect`.
- **GUI.** The autodetect note distinguishes a cached `stateful` validation from a `stateless` fallback. Explicit mode overrides either cache entry.
- **Session log and warning budget.** The probe does not add warnings except the single confirmed autodetect result; the existing warning-storm watchdog still applies to that result. The probe is bounded to once per provider/model/base-url/api/response-state per turn when inconclusive.

## Consequences

- A provider that silently ignores `previous_response_id` is detected on the first stateful turn at the cost of one tiny request, and the session switches to stateless before any real delta-only request loses context.
- A provider that validates chain ids gets a positive cache entry after one probe, so later turns and sessions skip the probe and keep stateful continuation.
- Explicit `stateful` users get an immediate actionable error instead of silently losing context on an ignoring provider.
- The probe adds one request per provider lifetime (or per turn while the outcome is inconclusive). It does not clutter the session log or count as a session request.
- Providers that fail the probe with an unrelated error (auth, rate limit, unsupported `max_output_tokens`) remain on the previous path; the probe is conservative and never downgrades on an ambiguous failure.
- `response/chain-reset` gains the additive reason `stateful_probe_ignored`. Existing logs remain readable.

## Alternatives considered

| Alternative | Why not chosen |
|---|---|
| `GET /responses/{id}` probe | Not every compatible provider exposes retrieval; a 404 may mean retrieval is unsupported rather than state unsupported. The create probe exercises the exact continuation path. |
| Detect by comparing `input_tokens` with the previous chain | Requires real requests, only works after context has already been lost, and exact usage may be absent or cached. The preflight probe prevents the loss. |
| Always stay stateful on ambiguous probe results | Preserves existing behavior and avoids downgrading on auth/rate-limit/transport failures; explicit mode and the existing rejection/expiry paths still cover those cases. |
| Probe with a real previous response id | The first request has no previous id, and using an expired real id would only detect expiry, not silent ignoring. A nonexistent id is the discriminator. |
| Cache stateless immediately on probe ignored/unsupported | The stateless path has not yet been shown to work; the session caches only after the first real stateless request succeeds, matching ADR 0031/0037. |
| Log probe attempts as normal requests | Would pollute request/usage history and create failed-request noise for a diagnostic that is not user-facing session traffic. |

## References

- [ADR 0026](0026-stateful-responses.md), [ADR 0031](0031-autodetect-responses-state.md), [ADR 0037](0037-stateful-unsupported-fallback.md)
- [design/llm.md](../design/llm.md), [design/skills-and-config.md](../design/skills-and-config.md), [design/sessions.md](../design/sessions.md), [design/gui.md](../design/gui.md)
- [docs/research/openai-api.md](../research/openai-api.md) — provider compatibility notes, including silent parameter ignores
