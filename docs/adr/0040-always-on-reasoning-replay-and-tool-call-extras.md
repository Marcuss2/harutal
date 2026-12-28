# ADR-0040: Always-on reasoning replay, explicit replay requirement, and tool-call extras

- **Status:** Accepted
- **Date:** 2026-12-28
- **Deciders:** Harutal maintainers
- **Supersedes:** none (amends [ADR 0004](0004-openai-wire-protocol.md), [ADR 0025](0025-block-scoped-reasoning-and-reminders.md))
- **Amended by:** none
- **Related:** [research/reasoning-replay.md](../research/reasoning-replay.md), [design/llm.md](../design/llm.md), [design/skills-and-config.md](../design/skills-and-config.md), [design/sessions.md](../design/sessions.md)

## Context

Research across OpenAI-compatible providers ([research/reasoning-replay.md](../research/reasoning-replay.md), 2026-12-28) found three distinct concerns conflated by the default-off boolean `reasoning_replay`:

1. Chat `reasoning_content` replay. DeepSeek thinking mode with `tools` returns HTTP 400 if prior turns lack `reasoning_content`; most other Chat providers require or recommend passing it back for quality/continuity.
2. Responses opaque item replay. OpenAI-compatible Responses routes require passing reasoning/encrypted output items back with tool outputs in stateless mode; Harutal already replays preserved items whenever origin and block match.
3. Per-tool-call opaque extras. Gemini 3/4 OpenAI-compatible Chat requires `assistant.tool_calls[].extra_content.google.thought_signature` on the first function call of each step in the current turn, returning HTTP 400 if absent. Harutal reconstructs `tool_calls[]` from committed `tool/call` events, so that nested extra was dropped.

The old boolean did not gate serialization: the adapters already replayed stored items, and the flag only enabled a pre-HTTP check that every prior assistant turn had non-empty `reasoning_content`. That made `false` look like "do not replay" when it actually meant "do not preflight-check". It also could not model current-turn tool-call signatures, and discovery metadata has no standard replay-required field.

## Decision

1. **Replay is always on.** When a stored provider item exists, originates from the current origin identity, and its containing block is untouched, Harutal sends it back. Omission would lose reasoning quality or fail required routes; no provider benefits from stripping valid items. The origin/block filtering in ADR 0025 is unchanged.
2. **Replace the boolean `reasoning_replay` with an explicit requirement `ReasoningReplayRequirement`** (`none` default, `reasoning_content`, `tool_call_signature`), resolved through the usual `default < discovered < user` precedence and never inferred from provider, model, or base-URL names.
   - `none`: no preflight requirement; send whatever replay items exist.
   - `reasoning_content`: Chat Completions thinking-with-tools routes (for example DeepSeek) must have non-empty `reasoning_content` on every projected prior assistant turn while tools are active; a missing item is a pre-HTTP `CapabilityMismatch` with a compaction/start-new-session hint instead of a provider 400.
   - `tool_call_signature`: Chat Completions routes requiring per-tool-call extras (for example Gemini 3/4) must have non-empty opaque extras attached to the first tool call of each assistant step in the current turn (the messages after the most recent user message); missing extras fail pre-HTTP with the same error class.
   - Legacy configuration/discovery booleans migrate explicitly: `true` maps to `reasoning_content`, `false` maps to `none`. Discovery honors explicit fields only and accepts the string values or booleans.
3. **Carry per-tool-call opaque extras as origin-tagged `ProviderItem`s.** A new payload discriminator `type: "tool_call_extras"` with `call_id` and `fields` (the original non-standard tool-call JSON object, for example `extra_content`) is stored alongside the assistant message's other non-tool-call provider items. Because it rides existing `ProviderItem` storage, origin matching, block-scoped invalidation, crash-recovery drops, redaction, and drop diagnostics apply unchanged. Adapters capture unknown fields from streamed Chat tool-call deltas and Responses `function_call` output items, and `harutal-llm` merges those fields back onto the reconstructed tool-call object on replay. Reserved wire keys (`id`, `type`, `function`, etc.) are never overwritten.
4. **OpenAI Responses stays best-effort for prefix changes.** Harutal replays encrypted reasoning items verbatim in stateless Responses, but OpenAI may still remove them on its own `prefix_mismatch`/`model_mismatch` rules, and custom compaction cannot obtain OpenAI's provider-side retention. This is documented; no special-case machinery is added.

## Consequences

- The settings and capability surface now says what it means: replay is always attempted; the requirement field only chooses pre-HTTP validation.
- DeepSeek Chat thinking-with-tools and Gemini 3/4 current-turn tool loops produce a clear local error when required carriers are absent instead of an opaque provider 400.
- Existing `reasoning_replay = true` configs keep their DeepSeek-style validation; `false` becomes the default `none`. No new inference from names is added.
- Responses and Chat request bytes increase only when valid stored items already exist, which was the prior replay behavior.
- The session log gains `tool_call_extras` payloads inside `provider_items`; export/redaction already treats them as sensitive user-derived JSON.

## Alternatives considered

| Alternative | Why not chosen |
|---|---|
| Keep a boolean that toggles replay on/off | Replay is always safer; off only creates broken or degraded requests and misrepresents current behavior. |
| Single `required` boolean | Cannot distinguish DeepSeek's all-turns `reasoning_content` requirement from Gemini's current-turn tool-call signature requirement without provider-name heuristics, which the project forbids. |
| Provider-specific hardcoded checks by model name | Violates explicit capability declaration and breaks aliased/self-hosted routes. |
| Store tool-call extras in a new event type or on `tool/call` | Duplicates origin/block filtering and widens migration surface; existing `ProviderItem` carrier already provides the needed invariants. |
| Attempt to suppress OpenAI prefix-mismatch drops | OpenAI removes items server-side; only provider-side compaction retains them, which Harutal does not use. |

## References

- [research/reasoning-replay.md](../research/reasoning-replay.md) — provider survey, accessed 2026-12-28
- [ADR 0004](0004-openai-wire-protocol.md), [ADR 0025](0025-block-scoped-reasoning-and-reminders.md)
- [design/llm.md](../design/llm.md), [design/skills-and-config.md](../design/skills-and-config.md), [design/sessions.md](../design/sessions.md)
