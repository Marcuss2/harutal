# ADR-0025: Block-scoped reasoning replay and ephemeral reminders

- **Status:** Accepted
- **Date:** 2026-12-23
- **Deciders:** Harutal maintainers
- **Amends:** [ADR 0004](0004-openai-wire-protocol.md), [ADR 0007](0007-agents-rlm-teams-compaction.md), [ADR 0017](0017-v1-bootstrap-scope.md)
- **Amended by:** [ADR 0027](0027-compaction-stateful-shell-credentials-corrections.md) — stateful transition-only reminders and chain-tip rules; [ADR 0028](0028-compaction-spans-summary-recompaction-and-recovery.md) — summary spans fold earlier summaries/user messages; wire roles for summaries/runtime notices; [ADR 0040](0040-always-on-reasoning-replay-and-tool-call-extras.md) — always-on replay and explicit replay requirement
- **Related:** [ADR 0024](0024-block-aware-selfcompact.md), [design/sessions.md](../design/sessions.md), [design/llm.md](../design/llm.md), [design/agent-runtime.md](../design/agent-runtime.md)

## Context

The v1 specification used a single global `prefix_digest` to decide whether opaque provider items could be replayed, and dropped all opaque items when compaction invalidated that prefix. Compacting earlier blocks (`b0..b39`) while later steps in the same turn remained active (`b40..b58`) therefore stripped `reasoning_content`/encrypted reasoning from untouched active-turn steps. On DeepSeek thinking-with-tools, and potentially other reasoning routes, the next step fails because prior assistant tool calls lost their required reasoning replay.

Separately, `compaction/reminder` events were projected as runtime messages at their historical log positions, so old reminders accumulated permanently in every later request.

The user accepted that compaction invalidates the provider's KV/prompt cache (a performance cost), but required that it not destroy active-turn reasoning replay or permanently replay reminders.

## Decision

### Separate cache invalidation from reasoning-item validity

- **KV/prompt cache invalidation is accepted.** Any history edit (compaction/prune, summary, image drop, etc.) may invalidate the provider's prefix cache; the host logs the cache invalidation and does not promise cache continuity across edits.
- **Reasoning-item replay is anchored to origin + configuration + block, not whole-history prefix:**
  - A `ProviderItem` carries origin/configuration identity: provider, base URL, model, API protocol, rendered system/instructions digest, and tool/SDK schema digest (plus any provider-declared compatibility epoch). If any of those change, all previously stored opaque items are invalidated and omitted with a logged warning.
  - Each provider item is anchored to the assistant message/block that produced it. Items are replayed in order when the origin identity matches and their containing block remains untouched in the projected history.
  - A block's own items are dropped only when that block is itself altered/removed by compaction (`drop_tool_results`, `remove_block`, complete summary of that block) or when a shadowed event removes the block. `drop_images_before` changes user-message content and does not invalidate later blocks' provider items. Summary text inserted from host compaction has no provider items, including re-compacted/merged summary tags (ADR 0028).
  - Compacting earlier blocks must not drop opaque items for untouched later blocks, including the active turn and retained tail. This keeps DeepSeek `reasoning_content` replay and Responses reasoning/encrypted items valid for active steps after earlier blocks are compacted.
  - `prefix_digest` is removed from ProviderItem origin/replay conditions. A provider that still rejects replay after a history edit produces a typed error; no silent global drop.
- The stateless request still resends the full projected history. Stateful Responses chaining (ADR 0026) advances its chain tip only on a completed, accepted response; compaction/history edits reset the chain and rebuild from the same projection. Incomplete, failed, and cancelled/Stop streams never advance the chain tip (ADR 0027).

### Ephemeral tail-only reminders

- `compaction/reminder` remains a log-only event recording the delivered reminder tier and text for audit.
- Reminder messages are **never projected at historical event positions**. In stateless mode, at request build the host appends the currently due reminder (one active reminder at the tail after projected history) on each request while due. In stateful Responses mode (`store: true` + `previous_response_id`), input persists in the provider chain, so a reminder is appended only when the active tier first rises to soft/hard/enforced on the current chain or once on the first request of a new chain if the tier is still due; an unchanged tier is not repeated (ADR 0027).
- Reminders do not accumulate across steps; previously logged reminders are not replayed. In stateless mode the active reminder clears when compaction reduces tokens below the tier/reset condition. Old reminder content remains inspectable in the event log.
- The event stores `tier` (`soft` | `hard` | `enforced`), token estimates, image counts, and compactable summary; the tail text is present while applicable (stateless per request; stateful on transition/new chain).

## Consequences

- Active-turn reasoning replay survives earlier-block compaction; KV-cache hits before the compaction point are still lost and accepted.
- Provider compatibility depends on per-block replay actually being accepted by the provider; recorded fixtures must cover DeepSeek-with-tools and Responses encrypted reasoning across earlier-block compaction.
- Provider model/prompt/tool changes still invalidate all items, preserving the conservative safety rule where compatibility is unknown.
- Tail-only reminders reduce context growth and avoid polluting the stable history/prefix with stale instructions.

## Alternatives considered

| Alternative | Why not chosen |
|---|---|
| Keep global prefix_digest and drop all items on any compaction | Breaks active-turn reasoning replay on DeepSeek/thinking routes. |
| Never drop opaque items | Sends incompatible items across model/provider/protocol/system changes. |
| Drop only items in the exact compacted seq span | Equivalent to block-scoped validity; chosen per-block anchoring makes the rule explicit, including `drop_tool_results`. |
| Replay reminders at historical positions | Permanently accumulates stale reminders and changes history; prior reminder events duplicate guidance. |
| Put reminders into the system prompt | Mutates stable prefix/cache and mixes volatile state with system instructions. |

## References

- [ADR 0004](0004-openai-wire-protocol.md), [ADR 0007](0007-agents-rlm-teams-compaction.md), [ADR 0017](0017-v1-bootstrap-scope.md), [ADR 0024](0024-block-aware-selfcompact.md), [ADR 0027](0027-compaction-stateful-shell-credentials-corrections.md)
- [design/llm.md](../design/llm.md), [design/sessions.md](../design/sessions.md), [design/agent-runtime.md](../design/agent-runtime.md)
