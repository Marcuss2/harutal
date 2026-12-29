# ADR-0026: Stateful Responses mode, encouraged for media-heavy use

- **Status:** Accepted
- **Date:** 2026-12-23
- **Deciders:** Harutal maintainers
- **Amends:** [ADR 0004](0004-openai-wire-protocol.md), [ADR 0017](0017-v1-bootstrap-scope.md)
- **Amended by:** [ADR 0027](0027-compaction-stateful-shell-credentials-corrections.md) — chain advances only on completed accepted responses; transition-only reminders; [ADR 0028](0028-compaction-spans-summary-recompaction-and-recovery.md) — rejected/no-op compaction never resets chains; summary re-compaction resets them; [ADR 0031](0031-autodetect-responses-state.md) — `response_state = "autodetect"` is the default and falls back to stateless once, caching the result per provider; [ADR 0037](0037-stateful-unsupported-fallback.md) — explicit stateful parameter rejection falls back immediately; [ADR 0038](0038-stateful-preflight-probe.md) — a one-token invalid-id probe detects silent `previous_response_id` ignores and caches positive/negative support
- **Related:** [design/llm.md](../design/llm.md), [design/skills-and-config.md](../design/skills-and-config.md), [design/sessions.md](../design/sessions.md), [design/gui.md](../design/gui.md)

## Context

ADR 0004 made all requests stateless (`store: false`, full projected history every request), which maximizes provider portability and local ownership. With image input in v1 and audio/video planned, resending every prior image/media blob on every step is wasteful in request payload, latency, and repeated media transport. The OpenAI Responses API supports server-held responses via `store: true` + `previous_response_id`, where only new input/items are sent for continuation. Chat Completions has no equivalent and remains stateless.

Statefulness is not portable across all OpenAI-compatible providers: several are stateless-only or reject `store`/`previous_response_id`; provider retention and ZDR policies differ; and prior input tokens remain billed in the chain. Harutal's append-only session log must stay the source of truth and compaction must remain Harutal-owned.

The user directed Harutal to encourage stateful Responses use because it is better for large numbers of images and future audio/video.

## Decision

- **Explicit per-provider `response_state` setting: `"autodetect"` (default), `"stateless"`, or `"stateful"`** (ADR 0031; before that amendment the default was `"stateless"`). It applies only when the provider's `api = "responses"`; Chat Completions is always stateless. The GUI explains that stateful Responses is recommended for supported providers and media-heavy sessions, shows provider retention implications, and allows any mode. `"autodetect"` starts stateful and, when the provider rejects chain continuation, falls back to stateless once, logs it, and caches the result per provider; `"stateful"` and `"stateless"` remain explicit and never fall back silently.
- **Stateful Responses transport:** set `store: true`; after a successful response with an id, store that chain id locally. The next request sends `previous_response_id` plus only the new input items (new user message, function-call outputs, etc.), not the full prior history. Continue to send the current `instructions`/system prompt when required by the Responses contract; a configuration change invalidates the chain.
- **Harutal remains the source of truth.** The full append-only session log and projected history are retained locally; provider storage is a performance layer. All provider output/opaque items are still captured in the session log for audit and full-history reconstruction. No provider-side compaction or Conversations API is used in v1.
- **Chain resets are explicit and logged:** any compaction/history edit, model/provider/protocol/system-prompt/tool change, response_state change, manual reset, or chain-expired recovery starts a new chain by sending the full projected history with `store: true` and recording a reset event. Accepted KV-cache invalidation applies. Compacting earlier blocks always abandons the old provider chain and starts a new one with compacted context.
- **Chain tip advances only on a completed, accepted response:** store/advance the chain id after a normal `response.completed` whose output enters the projection. Never advance on failed, cancelled (including Stop mid-stream), incomplete, interrupted, or malformed responses; keep the previous usable chain tip or start a new chain from full projected history if it is unusable. Any projection edit resets the chain before the next request (ADR 0027).
- **Reminder inputs:** in stateful mode, append an active reminder only on a tier transition or on the first request of a new chain when the tier is still due, never repeatedly on every step (ADR 0025/0027). Violation notices are sent once per violation.
- **Chain-expiry recovery:** if a provider rejects a stored `previous_response_id` as unknown/expired, log the reset, warn, and retry once with full projected history (Stop-cancellable; never loop). With `"stateful"` the retry starts a new stateful chain; with `"autodetect"` it retries stateless and remembers the provider (ADR 0031). This is state recovery, not a silent mode change: the detection is logged and visible in Settings.
- **Privacy and retention:** stateful mode stores provider-side response state (for example OpenAI's default retention window) and requires explicit configuration. (Amended by ADR 0031/0037/0038: the default is now `autodetect`, which starts stateful and falls back to stateless when the provider rejects or ignores continuation; explicit `stateless` remains the zero-provider-state choice.) The GUI shows a persistent/clear stateful indicator and the retention caveat; stateless mode remains available for ZDR/privacy-sensitive work. Stateful chain IDs never leave their origin provider.
  - **Amendment 2026-12-27 (top bar).** The indicator is no longer a `Stateful` pill in the session top bar, which reserves pills for exceptions the user must act on: the composer's model readout carries it in a Paradox hover card (`Responses state: stateful / autodetect` vs `stateless`, with the Provider settings deep link), and Settings → Provider & model keeps the mode and retention caveat.
  - **Amendment 2026-12-27 (model picker hover).** The `ResponseState` card no longer opens on the closed composer model selector, where it covered the conversation and the open menu: it opens beside a hovered model option in the open composer model picker (right when it fits, otherwise left) so picking is never blocked. The closed selector and the open picker itself show no hover card.
- **Billing reality:** prior input tokens in a chain are still billed as input tokens; statefulness reduces payload/media retransmission and latency, not token accounting. Harutal compaction/context budgeting remains mandatory.
- **Reasoning items:** local recording/replay follows ADR 0025. In stateful mode the provider chain carries prior outputs; on any chain reset, the projected full history is sent and opaque items are included only under ADR 0025's origin/block rules.
- **Session state:** record chain identity and resets in events (`response/chain`, `response/chain-reset`); the latest chain link for the current provider/origin is used. No provider state is treated as truth after restart; if chain state is unavailable, start a new chain.

## Consequences

- Media-heavy Responses sessions avoid resending prior images/media on each step; image/audio/video performance and payloads improve substantially.
- Provider portability and local-first privacy are preserved by an explicit stateless mode/default and clear retention warning.
- Stateful mode adds chain lifecycle, reset/fallback paths, and provider-specific retention behavior to the wire crate and session log; tests must cover chain reset on compaction, expiry, and toggle changes, no chain advance on incomplete/failed/cancelled streams, and transition-only reminder delivery without accumulation.
- The default is `autodetect` since ADR 0031 (stateful first, stateless after one detected rejection); `stateless` remains one explicit choice away for privacy/ZDR work, and the UI and docs encourage stateful Responses where the provider supports it.

## Alternatives considered

| Alternative | Why not chosen |
|---|---|
| Force stateful Responses everywhere | Stateless-only providers reject it; privacy/ZDR users need stateless. |
| Keep stateless forever | Re-sends every image/media each step; poor for media-heavy workloads. |
| Automatic fallback from stateful to stateless on any error | Hides state loss/errors; explicit setting plus one logged chain-expiry recovery is safer. ADR 0031 narrows this to one provider-reported rejection (`previous_response_id`), which is logged, cached, and shown in Settings. |
| Provider-side compaction / Conversations API | Harutal must own compaction and keep local state authoritative; deferred. |
| Assume stateful reduces token billing | False: prior chain input still bills; compaction still required. |

## References

- [ADR 0004](0004-openai-wire-protocol.md), [ADR 0017](0017-v1-bootstrap-scope.md), [ADR 0025](0025-block-scoped-reasoning-and-reminders.md), [ADR 0027](0027-compaction-stateful-shell-credentials-corrections.md)
- [design/llm.md](../design/llm.md), [design/skills-and-config.md](../design/skills-and-config.md), [design/sessions.md](../design/sessions.md), [design/gui.md](../design/gui.md)
- [openai-api.md](../research/openai-api.md) — Responses statefulness and provider gaps (accessed 2026-12-21)
