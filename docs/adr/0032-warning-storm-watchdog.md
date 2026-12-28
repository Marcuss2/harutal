# ADR-0032: Aggregate provider-item drop diagnostics and stop warning storms

- **Status:** Accepted
- **Date:** 2026-12-26
- **Deciders:** Harutal maintainers
- **Amended by:** [ADR 0041](0041-turn-header-warning-summary.md) — warnings summarize on the turn header (`1 warning` right-aligned next to `Completed in …`) instead of warning rows and bottom-pinned notices
- **Related:** [design/sessions.md](../design/sessions.md), [design/agent-runtime.md](../design/agent-runtime.md), [design/gui.md](../design/gui.md), [agent-handbook.md](../agent-handbook.md)

## Context

The second dogfooding session (2026-12-26) changed the model mid-session while the log already held 173 assistant messages with opaque provider items. Because the origin identity includes the model, every earlier item was correctly ineligible for replay under the new origin, and projection reported one `ProviderItemDrop` per assistant message sequence. `consume_provider_item_drops` turned each record into its own durable `diagnostic/warning { kind: "provider_items_dropped" }` event and UI warning, and its in-memory diagnosed set reset on app restart. One model change therefore appended 179 warning events and rendered 179 warning cards at once; a restart re-emitted historical drops. The model switch itself was valid and the items were correctly withheld — the diagnostic transport was wrong, and nothing stopped a future warning storm before it filled the append-only log.

## Decision

- **Aggregate provider-item drops by reason, retaining per-record details.** `consume_provider_item_drops` sums newly diagnosed drops by reason and appends at most one `ProviderItemsDropped { count, reason, details }` warning per reason per pass (the count is the total dropped items for that reason). `details` carries one entry per affected assistant message with its `seq`, optional `block_id`, exact `count`, and normalized item-kind counts (`reasoning`, `message`, `tool_call`, `opaque`). The UI emits one matching warning per reason instead of one per assistant sequence; older warnings without `details` still decode and render with the aggregate count.
- **Do not re-diagnose historical drops after restart.** At `SessionActor` construction the diagnosed set is seeded from the drops already visible in the existing projection under the current origin. A live origin change still diagnoses only the newly mismatched sequences; reopening the app with the same origin repeats nothing. A config change made while the app is closed may therefore not produce a drop warning; model switches and chain resets are recorded when a request is next sent.
- **Collapse warning cards in the GUI and make them expandable.** The timeline groups contiguous `ProviderItemsDropped` diagnostics into one summary warning with a plain-language explanation, total item count, record count, and per-reason counts. Clicking the warning expands it to list each stored detail record (block, assistant-message sequence, item kinds, and reason); legacy warnings without details show the aggregate count and a note that per-record details were not recorded. Raw events remain verbatim and the append-only log is never rewritten, so existing sessions stay readable without changing their history. (Amended by [ADR 0041](0041-turn-header-warning-summary.md): warnings recorded during a turn are summarized on that turn's header as a right-aligned `N warnings` label that expands in place, with no standalone warning rows or bottom-pinned notices.)
- **Warning-storm watchdog.** Durable diagnostic warnings are counted per turn (and per full compaction). `ActorSink` filters every append batch through a shared `WarningWatchdog` before it reaches the JSONL log:
  - Up to `WARNING_STORM_LIMIT` (8) warnings per turn are appended normally.
  - A batch that would exceed the limit is rewritten in place: all warning events in that batch are replaced by one `diagnostic/warning { kind: "runtime_notice" }` summary containing the total count, the limit, and the first warning's text; the watchdog marks itself tripped and cancels the active operation's `CancelToken`.
  - Later warnings in the same turn are dropped without being appended. The turn loop detects the tripped watchdog at its next safe point (settling an in-flight step if there is one) and ends the turn with `turn/end { reason: "error" }` (a user Stop still ends as `cancelled`). Full compaction settles as cancelled.
  - The watchdog resets with a fresh cancel token when a turn or full compaction starts, and clears its tripped/summary state when the active operation settles. The summary is the only durable warning added by the storm; the UI notices and the settings-update result that trips the watchdog return that summary instead of the suppressed warnings.
- **No replay or redaction policy change.** Origin matching, block-scoped replay, redaction, and append-only history are unchanged. Provider items are still never replayed across origins; this ADR only bounds how their omission is reported.

## Consequences

- A model, provider, prompt, tool, or protocol change with many prior assistant messages produces one warning per reason instead of one per message, and reopening the app does not repeat it.
- Existing sessions with a warning wall render one collapsed summary card; the underlying historical events remain in the log by append-only contract.
- Any future burst of more than 8 durable warnings in one turn stops the turn and records one summary warning, bounding log growth to at most 9 warnings for that turn. Legitimate runs with at most 8 warnings are unchanged.
- A warning storm that occurs while idle (for example repeated settings updates) is still bounded: warnings beyond the budget are suppressed and one summary is appended; no turn is running to cancel.

## Alternatives considered

| Alternative | Why not chosen |
|---|---|
| Keep one warning per dropped sequence | Directly produces the observed 179-event wall and repeated cards on restart; the count per reason is what the user needs. |
| Drop provider-item drop warnings entirely | Hides real replay-invalidation events (altered blocks, crash recovery, origin changes) that explain why reasoning context was withheld. |
| Store diagnosed sequence numbers in a new durable event | Adds schema surface and migration work for a diagnostic that is inherently advisory; seeding from the current projection is deterministic and keeps old logs compatible. |
| Stop on the first warning of any kind | Would turn benign AGENTS.md truncation or credential-fallback notices into aborts; a burst budget distinguishes a storm from a few actionable warnings. |
| Suppress at the UI only | Leaves the append-only log cluttered and cannot stop the turn; filtering before append protects both. |
| Delete or rewrite old warning events | Violates the append-only session log invariant; timeline grouping is sufficient for legacy sessions. |

## References

- [ADR 0025](0025-block-scoped-reasoning-and-reminders.md) — origin-tagged opaque provider items and block-scoped replay
- [design/sessions.md](../design/sessions.md), [design/agent-runtime.md](../design/agent-runtime.md), [design/gui.md](../design/gui.md), [agent-handbook.md](../agent-handbook.md)
