# ADR-0031: Autodetect Responses state with a per-provider detection cache

- **Status:** Accepted
- **Date:** 2026-12-26
- **Deciders:** Harutal maintainers
- **Amends:** [ADR 0004](0004-openai-wire-protocol.md), [ADR 0026](0026-stateful-responses.md)
- **Amended by:** [ADR 0037](0037-stateful-unsupported-fallback.md) — an explicit `store`/`previous_response_id` unsupported rejection falls back immediately instead of waiting for two expiry recoveries; [ADR 0038](0038-stateful-preflight-probe.md) — a preflight probe resolves silent ignores and caches positive stateful support
- **Related:** [design/llm.md](../design/llm.md), [design/skills-and-config.md](../design/skills-and-config.md), [design/gui.md](../design/gui.md), [design/security.md](../design/security.md)

## Context

ADR 0026 made `response_state` an explicit per-provider choice — `"stateless"` (default) or `"stateful"` — with one logged chain-expiry recovery and no automatic protocol fallback, on the grounds that a silent fallback would hide state loss.

The first real dogfooding session (2026-12-26, Fireworks provider, `api = "responses"`, `response_state` unset) showed the cost of that split. The provider accepted `store: true` but rejected every `previous_response_id` continuation with a 404 that `harutal-llm` classifies as `expired_previous_response_id`. Per ADR 0026 the host logged `request/failed`, appended `response/chain-reset { reason: "expiry_recovery" }`, and retried with full projected history — but the retry started a **new stateful chain**, so the very next step sent a doomed continuation again. In that session 47 of 49 provider failures were this one case, the run issued 101 requests for 51 responses, and ~113 s of wall clock went into requests that could never succeed. Nothing in the GUI said so; only `response/chain-reset` events in the log.

The user's correction: add an `"autodetect"` mode, make it the default, start stateful, fall back to stateless when the provider proves it cannot continue a chain, and remember the result per provider so later sessions do not repeat the probe.

## Decision

- **`response_state` gains `"autodetect"`, and it becomes the default** for `[providers.<name>]` (`ResponseState::default()`). `"stateful"` and `"stateless"` stay explicit and keep ADR 0026's behavior. `"autodetect"` is accepted for any `api` and is inert for Chat Completions, which is always stateless; only `"stateful"` is rejected with `api = "chat_completions"`.
- **Autodetect starts stateful.** Until a detection exists, an autodetect provider builds exactly the stateful protocol ADR 0026 describes (`store: true`, chain continuation).
- **Detection trigger is exactly one condition:** a stateful continuation fails with `expired_previous_response_id` **and the session has by then logged at least two expiry recoveries without ever continuing a stored response successfully**. Any other failure follows the existing paths unchanged.
  - Two strikes plus the "never continued" guard separate "this provider never keeps stored responses" from ordinary ageing. Fireworks documents that stored responses "can be evicted much sooner, often within about an hour", so the first expiry after a gap is ordinary ageing: ADR 0026's recovery applies (log the reset, retry with a new **stateful** chain) and nothing is cached. A provider that never keeps stored responses — zero-data-retention accounts, including Fireworks Nexus — fails *every* continuation it is asked for, so a second failure with no successful continuation in between is unambiguous. A provider that continues a stored response even once in a session is never downgraded, however many later tips age out. Both facts are derived from the append-only log (`response/chain-reset { reason: "expiry_recovery" }` count, and a repeated `response/chain` chain id meaning a continuation succeeded), so no extra session state or wall-clock heuristic is needed.
- **Fallback on detection.** For an autodetect provider, a detected rejection logs `request/failed`, appends `response/chain-reset { reason: "expiry_recovery" }`, and retries **stateless** with the full projected history — not a fresh stateful chain. The rest of the session uses stateless Responses. Explicit `"stateful"` keeps ADR 0026's new-chain recovery; explicit `"stateless"` is unaffected.
- **The detection is confirmed and cached only after the stateless retry succeeds.** The host then writes the rebuildable detection cache `$XDG_CACHE_HOME/harutal/response_state.json` (version 1, keyed by provider id, `base_url`, and `api`, value `resolved_response_state: "stateless"` with `detected_at_unix_secs`) and appends a durable `diagnostic/warning { kind: "runtime_notice" }` explaining what happened. Later turns and later sessions read the cache before the first request and go straight to stateless, so the total cost is at most two failed continuations per provider lifetime — typically inside the first two turns — and none afterwards.
- **A failed cache write is non-fatal.** The running session already uses stateless; only the next session pays one extra probe. The cache is rebuildable and never authoritative: a corrupt, oversized, missing, or origin-mismatched entry is ignored, and deleting the file is always safe. A different `base_url` or `api` invalidates an entry.
- **Explicit modes ignore the cache.** A user who selects `"stateful"` keeps ADR 0026's recovery; a user who selects `"stateless"` never sends a chain. The cache never overrides an explicit setting.
- **The GUI states what was autodetected.** The Response state row offers `autodetect` / `stateless` / `stateful`; with autodetect selected it explains the fallback, and once a detection exists it shows "Autodetected: this provider rejected stateful chain continuation, so requests use stateless Responses", refreshed from the cache file when it changes on disk.
- **Settings schema and warnings follow.** `providers.<name>.response_state` defaults to `autodetect`; the retention warning covers autodetect as well (provider retention and privacy policies apply while the chain is stateful).

## Consequences

- The default changes from `stateless` to `autodetect`. Configurations that omit `response_state` now start stateful on Responses providers: an existing user gets the media/payload benefit ADR 0026 wanted without editing config, at the cost of one probe request per provider. Chat Completions configurations are unaffected (no validation change, no behavior change).
- Users who need zero provider-side state for ZDR/privacy must select `stateless` explicitly; the retention warning is emitted for both `autodetect` and `stateful`.
- Repeated expiry recovery stops being a per-step tax: it happens at most twice, is logged, is visible in Settings, and is remembered across sessions.
- A provider that does support stored responses keeps them: only a provider that never once continued a chain is downgraded, so a long gap or a mid-turn pause cannot silently switch the session to stateless mode.
- A user who changes the account behind an unchanged provider id and base URL (for example from a zero-data-retention account to one that stores responses) can select `"stateful"` explicitly; an explicit mode always overrides the cached detection, and the Settings note names what was detected.
- The alternative ADR 0026 rejected — "automatic fallback from stateful to stateless on any error" — is still rejected: the fallback is bounded to one specific, provider-reported rejection, it is logged durably, it is cached visibly, and it never overrides an explicit setting.
- New state: one rebuildable cache file outside the session log. It contains no secrets, no prompts, and no response content — only provider id, base URL, protocol, the resolved state, and a timestamp.

## Alternatives considered

| Alternative | Why not chosen |
|---|---|
| Keep explicit-only and let users discover the failure | The dogfooding session paid ~113 s and 50 wasted requests before anyone could see it; the setting is invisible until it hurts. |
| Fall back silently on any error | Hides real state loss and provider faults; ADR 0026 rejected this and the bounded trigger keeps that guarantee. |
| Fall back but never cache | Every session and every turn repeats the probe; the observed cost is per step, not per session. |
| Persist the detection into `config.toml` | Rewrites user-owned configuration and blurs provenance between a user choice and an observation; a rebuildable cache keeps config authoritative. |
| Store the detection only in the session log | No cross-session benefit, and the probe repeats in every new session. |
| Make `stateless` the default and require opt-in stateful | Loses the media-heavy payload/latency benefit ADR 0026 deliberately chose. |
| Reject autodetect for Chat Completions configs | Breaks existing `api = "chat_completions"` configurations that omit the key; autodetect is inert there. |

## References

- [ADR 0004](0004-openai-wire-protocol.md), [ADR 0026](0026-stateful-responses.md), [ADR 0027](0027-compaction-stateful-shell-credentials-corrections.md)
- [design/llm.md](../design/llm.md), [design/skills-and-config.md](../design/skills-and-config.md), [design/gui.md](../design/gui.md), [design/security.md](../design/security.md)
