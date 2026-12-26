# ADR-0033: Per-provider `prompt_cache_key` opt-in for cache-aware requests

- **Status:** Accepted
- **Date:** 2026-12-26
- **Deciders:** Harutal maintainers
- **Amends:** [ADR 0004](0004-openai-wire-protocol.md), [ADR 0017](0017-v1-bootstrap-scope.md)
- **Related:** [ADR 0026](0026-stateful-responses.md), [ADR 0031](0031-autodetect-responses-state.md), [design/llm.md](../design/llm.md), [design/skills-and-config.md](../design/skills-and-config.md), [design/gui.md](../design/gui.md)

## Context

ADR 0004 kept v1 stateless-or-stateful per provider and said to keep a stable prompt prefix and record provider-reported cached-input tokens, but sent no `prompt_cache_key`: the field was listed as post-v1 ("no provider-specific `prompt_cache_key` … in v1") because support varies by provider.

Dogfooding changed the balance. The Fireworks provider turned out to be zero-data-retention: every `previous_response_id` continuation fails, so `response_state = "autodetect"` settles on **stateless** there (ADR 0031). On the stateless path every step resends the full projected history, and Fireworks documents the remedy for resent history explicitly: "set the same `prompt_cache_key` on every request in a conversation (for example, your conversation ID) so repeated prefixes are served from the prompt cache". A live check confirmed the effect: the same ~8.8k-token prefix reported `cached_tokens` 8678/8810 (98.5%) with a stable key against 8064/8812 (91.5%) without, and the keyed request cost roughly a thirteenth of the cache-write request.

Without the field, a permanently stateless session pays full prefill for its stable prefix on every step, and compaction — which resets the prefix — is the only remaining lever. The user asked for the key to be sent.

## Decision

- **Per-provider boolean `providers.<name>.prompt_cache_key`, default `false`.** It is a schema setting with a GUI row (Boolean, `Live` restart, user-editable, reset removes the key), like `response_state`. Default off keeps ADR 0004's rule intact: the field is sent only to providers that document support for it, and a strict provider that rejects unknown parameters is never sent one unless the user opts in.
- **Value is the session id.** `PromptCacheKey` is a non-empty string newtype; the agent builds it from `session_id.to_string()` (the conversation id) so every request of one conversation — including the complete-compaction summarizer — shares a key while separate sessions never collide. The value is not user-editable in v1; there is no per-model or per-conversation override.
- **Wire mapping.** When present, `GenerateRequest.prompt_cache_key` serializes as the JSON string field `prompt_cache_key` in both the Responses and the Chat Completions request bodies. When absent, the field is omitted entirely (no `null`).
- **Recorded for audit.** `request/header` gains an optional `prompt_cache_key` field (omitted from JSON when absent, `#[serde(default)]` on read), so a session log shows which key a request carried. It is not part of `OriginIdentity` and does not participate in provider-item origin matching or chain identity.
- **Never claimed as cache support.** The setting only sends the field; Harutal still records the provider-reported `cached_input_tokens` from `usage` and does not infer that a provider caches because it accepted the field.
- **Cost/pricing stays out of v1.** Recording cached-input tokens is unchanged; estimated savings and cost analytics remain post-v1.

## Consequences

- A stateless (or autodetected-stateless) session on a provider with prefix caching can reuse its stable prefix across steps and turns: the system prompt, tools/SDK, and append-only history stay identical while only the tail grows, which is exactly the shape automatic prefix caching rewards.
- Default configurations send nothing new, so existing providers and recorded fixtures are unchanged; enabling it is one GUI toggle or one `prompt_cache_key = true` line per provider.
- Changing or deleting the key (or starting a new session) resets cache routing for the provider; a compaction still changes the prefix, so the first request after it is a cache write regardless of the key.
- `request/header` events gain one optional field; older logs decode unchanged.
- **Amendment 2026-12-26 (dogfooding).** The default stays `false`: a strict provider that rejects unknown parameters must not receive the field unless the user opts in (see Alternatives). The Responses-state autodetect downgrade warning now names `providers.<name>.prompt_cache_key` when it is off, because a stateless session resends the full history on every step and the live session measured 99.8 % cached input tokens with the key set.

## Alternatives considered

| Alternative | Why not chosen |
|---|---|
| Always send `prompt_cache_key` | Some OpenAI-compatible providers reject unknown request fields; ADR 0004 requires sending it only where it is supported. |
| Random or per-turn key | Defeats prefix caching entirely; the key must be stable for the conversation. |
| Derive the key from the prompt hash or compaction epoch | Forces a new cache bucket after every compaction and needs hashing; the session id is simpler and matches the provider's "conversation id" example. |
| Per-model setting | Wire compatibility is a provider-level property, like `api` and `response_state`. |
| Wait for a provider-capability discovery flag | No provider exposes this in `GET /models`; an explicit user toggle with clear help text is honest about what Harutal knows. |
| Add estimated cache savings in the same change | Cost/pricing is post-v1 (ADR 0017); the key alone is the requested fix. |

## References

- [ADR 0004](0004-openai-wire-protocol.md), [ADR 0017](0017-v1-bootstrap-scope.md), [ADR 0026](0026-stateful-responses.md), [ADR 0031](0031-autodetect-responses-state.md)
- [design/llm.md](../design/llm.md), [design/skills-and-config.md](../design/skills-and-config.md), [design/gui.md](../design/gui.md)
- Fireworks Responses API guide (`https://docs.fireworks.ai/guides/response-api`) and prompt caching guide — accessed 2026-12-26
