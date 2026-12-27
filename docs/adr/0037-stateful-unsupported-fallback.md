# ADR-0037: Explicit stateful rejection falls back immediately

- **Status:** Accepted
- **Date:** 2026-12-27
- **Deciders:** Harutal maintainers
- **Amends:** [ADR 0031](0031-autodetect-responses-state.md), [ADR 0026](0026-stateful-responses.md)
- **Amended by:** [ADR 0038](0038-stateful-preflight-probe.md) — a preflight probe catches silent `previous_response_id` ignores before real requests
- **Related:** [design/llm.md](../design/llm.md), [design/sessions.md](../design/sessions.md), [design/skills-and-config.md](../design/skills-and-config.md)

## Context

[ADR 0031](0031-autodetect-responses-state.md) made `response_state = "autodetect"` start stateful Responses and fall back to stateless only after two `expired_previous_response_id` recoveries with no successful continuation. That trigger assumed providers either keep stored responses or report a `previous_response_id` as unknown/expired.

Live testing on 2026-12-27 against a local llama.cpp server (`llama serve`, build 12826, commit 8e23278c7, LiquidAI/LFM3-1.7B-GGUF) found a third behavior: `/v1/responses` works stateless (streaming, `run_code` tool calls, usage, and `cached_tokens`), accepts `store: true` and returns a response id, but rejects every `previous_response_id` with HTTP 400:

```json
{"error":{"message":"llama.cpp does not support 'previous_response_id'.","type":"invalid_request_error","code":400}}
```

`harutal-llm` classified that as `InvalidRequest`, so `autodetect` never downgraded. It also appended protocol guidance telling the user to switch `api` to Chat Completions even though `/v1/responses` itself works. Other compatible providers can reject `store: true` or `previous_response_id` as unsupported too (for example OpenRouter rejects both), so the same gap applies whenever a provider states the rejection explicitly.

## Decision

- Add `ProviderErrorKind::StatefulUnsupported` for an error that explicitly identifies stateful Responses parameters (`store` or `previous_response_id`) as unsupported. Unknown/expired `previous_response_id` remains `ExpiredPreviousResponseId`; ambiguous errors remain `InvalidRequest`.
- In `autodetect`, a `StatefulUnsupported` rejection while stateful switches the session to stateless Responses immediately: append `request/failed`, append `response/chain-reset { reason: "stateful_unsupported" }`, retry once with the full projected history and `store: false`, and cache the detection only after that retry succeeds. No two-strike wait is needed for an explicit unsupported signal; the existing two-strike rule remains for expiry.
- Explicit `response_state = "stateful"` never falls back: it logs the reset and ends the turn with `StatefulUnsupported`, and the error tells the user to select `stateless` or `autodetect` in Settings. Explicit `stateless` is unchanged.
- Do not append protocol-switch guidance to `StatefulUnsupported`; append stateful guidance instead. Add `stateful_unsupported` to `ChainResetReason`.

## Consequences

- A llama.cpp or similar stateless-only Responses provider costs one rejected continuation on the first stateful turn, then runs stateless for the rest of the session and later sessions; its provider-side prompt cache can still report cached input tokens.
- Explicit `stateful` users get an actionable error instead of a misleading protocol-switch hint or a pointless retry.
- The new error kind and chain-reset reason are additive. Existing session logs and expired-chain handling are unchanged; the two-strike expiry rule still protects providers that only age out stored responses.
- Providers that silently ignore `store`/`previous_response_id` instead of rejecting them remain a separate risk; users can select `stateless` explicitly for those providers.

## Alternatives considered

| Alternative | Why not chosen |
|---|---|
| Treat an explicit unsupported rejection as `ExpiredPreviousResponseId` | Misnames the failure; explicit `stateful` would retry a request that cannot succeed, and `autodetect` would waste a second continuation before downgrading. |
| Keep the two-strike rule for all stateful failures | Costs an extra doomed stateful request per provider lifetime when the provider already said the parameter is unsupported. |
| Fall back on any 400 response | Would hide real request errors and contradict ADR 0031's bounded trigger; the classification requires an explicit stateful-parameter rejection. |
| Add provider-specific llama.cpp detection | The rejection is a protocol-level signal; a typed error and generic guidance cover any compatible provider. |

## References

- [ADR 0026](0026-stateful-responses.md), [ADR 0031](0031-autodetect-responses-state.md)
- [design/llm.md](../design/llm.md), [design/sessions.md](../design/sessions.md), [design/skills-and-config.md](../design/skills-and-config.md)
- [docs/research/openai-api.md](../research/openai-api.md) — provider compatibility notes, updated with the llama.cpp live finding
