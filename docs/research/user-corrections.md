# Traceable user corrections across compaction

**Date:** 2026-12-29
**Finding:** [16 · Keep original user corrections traceable across compaction](../findings/16-user-corrections.md)
**Decision:** [ADR 0046](../adr/0046-traceable-user-corrections.md) (Accepted)

## Question

When compaction shadows an older `user/message`, the exact user words remain in the append-only log and GUI history, but can the model still recover them? Can a reviewer navigate from a changed file back to the requirement that motivated it and explicitly reattach that requirement without silently promoting historical text?

## What the current implementation does

- A committed `compaction/summary` shadows every non-active `user/message` and `runtime/reset` inside its span ([ADR 0028](../adr/0028-compaction-spans-summary-recompaction-and-recovery.md), [validate.rs](../../crates/harutal-agent/src/compaction/validate.rs)). The original event stays in `events.jsonl`; its seq is listed in the summary's `shadowed_seqs`.
- Model history projection drops shadowed user messages and renders only `<compacted-summary>...</compacted-summary>\n[summary block I–J]` ([engine.rs](../../crates/harutal-store/src/projection/engine.rs)). There is no automatic injection of the original message text.
- UI projection retains every `user/message` with its original content and a `shadowed` flag ([ui.rs](../../crates/harutal-store/src/projection/ui.rs)). The compaction card also exposes each summary's `shadowed_seqs`.
- `context.recall` addresses only completed blocks by `BlockId` ([context_read.rs](../../crates/harutal-agent/src/tools/context_read.rs)). It has no selector for a `user/message` event seq, and its block rendering cannot reconstruct an event that is not part of a block. A block that happens to echo the user's words is recoverable; a user-only correction is not.
- The Context Tape's Shift-click `Stage recall` action stages `context.recall("block N")` text into the composer. It has no equivalent for a shadowed user message.
- After a segmented-log split, shadowed events exist only in the sealed segment; the active file's `context/checkpoint` carries live events only ([ADR 0036](../adr/0036-segmented-session-log.md)). Full-history reads report `CorruptSegment` when sealed data is missing or damaged; `read_context_prefix` falls back to the active checkpoint and records `sealed_history_error`.

## Deterministic evidence fixture

`crates/harutal-agent/tests/user_corrections_evidence.rs` was added and run against `28f04a4` with the strict loopback provider, real session actor, real Monty runtime, and real `events.jsonl`:

```text
cargo test -p harutal-agent --test user_corrections_evidence
test newer_contradictory_correction_and_protected_image_are_kept ... ok
test echoing_block_remains_recoverable_through_context_recall ... ok
test user_only_correction_is_shadowed_but_kept_in_gui_history ... ok
```

The fixture uses a user-only requirement: the user changes a CSV export requirement from LF to CRLF. No tool code, tool result, assistant text, or scripted summary repeats the requirement.

1. **Baseline (`user_only_correction_is_shadowed_but_kept_in_gui_history`).**
   - Turn 1 contains the correction only in `user/message`; blocks `b0..b1` contain neutral exporter scaffolding.
   - Turn 2 compacts `b0..b1` with `from == "block 0"` so head absorption folds the non-active first user message into summary `S1`; neutral follow-up work completes in the same turn.
   - Turn 3 merges `S1` with `b2..b4` into `S2`; the interior Turn-2 user message is folded too while the Turn-3 user message stays protected.
   - The session is closed, reopened (restart), and a new turn inspects the actual next request and recalls `block 0`.
   - Observed: `S2.shadowed_seqs` contains the correction's `user/message` seq; the UI projection retains the message with its exact text and `shadowed = true`; the compaction card exposes the source seq; the actual next request contains `S2` and the current user message but not the correction; `context.recall(block_id="block 0")` returns block text without the correction. The original correction is preserved in the log/GUI but unrecoverable by the model.
2. **Contrast (`echoing_block_remains_recoverable_through_context_recall`).**
   - The same flow, except block 0's tool result echoes the correction.
   - Observed: the next request still contains only the summary and omits the correction, but `context.recall(block_id="block 0")` returns the echoing text and the following request carries it to the model. Recovery works only because the words leaked into a block.
3. **Contradictory corrections and images (`newer_contradictory_correction_and_protected_image_are_kept`).**
   - Turn 1's old correction (`CRLF`) and image are shadowed by a head-absorbing summary in Turn 2; Turn 2's newer contradictory correction (`LF`) and image remain the protected current message.
   - Observed: GUI history retains the old message and its image metadata; the summary closure contains only the old seq; the post-compaction request contains the newer correction and exactly one image data URL (the protected current image); the old correction and old image are absent.

## Design comparison

| Aspect | User-selected source references (host UI) | Bounded, redacted retrieval by typed event seq (model tool) |
|---|---|---|
| Who initiates | The user, while reviewing a diff or the timeline | The model, via a read-only tool call |
| Authority | Explicitly reattached by the user as part of a new `user/message`; a new user instruction | Historical reference data only; never a new instruction |
| Visibility | Exact bounded, redacted text and source state are shown before Send; chip is removable/editable | Returned in the tool result and recorded in the log; model sees a tagged historical block |
| Consent / no silent promotion | Strong: requires a click and Send; no automatic send | Model-initiated; labelled historical and subject to newer-instruction precedence |
| Coverage | Catches a missing correction when a human reviews an edit | Can recover during autonomous runs when the model notices a summary is insufficient |
| Failure modes | No user present; archived source unavailable | Model may not notice it needs retrieval; could misread old text as current without labels/precedence rules |
| Shared primitives | Typed `SourceRef`/`UserMessageRef(Seq)`, state resolution (`live` / `summarized` / `archived`), bounded redacted text, pagination, cross-session isolation | Same |

Neither option replaces the other:

- **User-only** leaves autonomous runs without a recovery path, and the model cannot retrieve an exact correction even when it knows the summary is vague.
- **Model-only** cannot guarantee a human reviewer sees or approves the exact text that becomes an instruction, and it risks silent promotion of superseded text.
- **Automatic full-transcript injection** is rejected: it bloats every request, defeats compaction, resets cache prefixes, and silently promotes historical text.
- **Changing block ids or synthesizing a block for user messages** is rejected: block ids are the stable compaction address space ([ADR 0035](../adr/0035-block-id-spelling.md)).

The decision is therefore a hybrid with distinct authority: explicit user reattachment is the only path that promotes source text into a user instruction; bounded retrieval by typed event sequence is a read-only recovery aid that never creates an instruction. See [ADR 0046](../adr/0046-traceable-user-corrections.md) for the exact contract.

## Proposed navigation and reattachment flow

1. **Navigate from an edit to its requirement.** Review already links a changed file/block to `block N`. The block's turn identifies its `user/message` seq(s); if the block is shadowed by a live summary, the summary's `shadowed_seqs` (intersected with `SessionEvent::UserMessage` seqs) identifies older user messages in that span. The UI lists these as candidate sources with state badges (`live`, `summarized`, `archived`), exact seq, summary range when applicable, and exact char count. It does not claim automatic causal attribution; the user chooses the source.
2. **Inspect the exact source.** Selecting a candidate opens the existing bounded viewer with exact, redacted text, pagination, and a state label. Images render as `[image omitted]`; blobs/base64 are never included. If the source is archived and sealed history is unavailable, the viewer shows a typed unavailable state and disables reattachment.
3. **Explicitly reattach.** `Reattach` stages a removable chip on the composer and inserts the exact host-rendered quote into the draft; the user can edit or remove it and must press Send. The outgoing message is a normal `user/message` (newest seq, protected current prompt) containing the quote; a small additive audit event records source seq, state at attach time, digest, char count, truncation, and redaction. Because the quote is plain user-message text, older builds still send it; no new wire role or content part is required.
4. **Model retrieval (companion).** A read-only, host-local lookup by typed `UserMessageRef(Seq)` returns bounded, redacted pages (same 8,000 default / 16,000 max Unicode-char window as `context.recall`), state, exact `total_chars`, and `truncated`. Its output is labelled historical source data, not an instruction; newer user messages win by seq order. Source seqs are discoverable from `context.stats(range=...)` summary rows (additive `user_sources` field), never from automatic transcript injection.
5. **Protected current message.** The active turn's `user/message` (or latest message during idle Full) remains protected exactly as today; source lookup and reattachment never shadow or prune it.

## Test matrix for implementation

| Case | Fixture / assertion |
|---|---|
| Correction survives summary merge and restart | CSV LF→CRLF user-only fixture; after two summary merges and reopen, navigate block→source seq, state `summarized`, exact preview; reattach + Send produces a new user message whose exact quote appears in the next request; no quote before Send |
| Echoing-block contrast | Existing `context.recall` on an echoing block still returns the words; no regression |
| Two successive contradictory corrections | U1 CRLF, U2 LF; model retrieval of U1 returns `state = summarized` with historical label and does not displace U2; explicit user reattach of U1 creates a new user message (newest) and the next request shows the exact ordered text; UI preview shows exactly what will be sent; current message stays protected |
| Unavailable sealed history | Segmented log with the shadowed source only in a missing/corrupt sealed segment; lookup returns typed `SOURCE_UNAVAILABLE`; UI shows `archived` unavailable and disables reattach; never falls back to summary text or empty success; active context still resumes |
| User message with an image | Shadowed message with image text + image; lookup/reattach renders `[image omitted]` and no base64/blob; GUI history retains image metadata; current protected message's image remains sent (exactly one data URL) |
| Pagination | Long multibyte user message over 16,000 Unicode chars; default 8,000 / max 16,000; exact `total_chars`, `offset`, `truncated`; limit validation; consecutive pages reassemble exactly |
| Cross-session isolation | Two sessions with overlapping seq numbers; lookup uses the current session only; a seq from another session returns typed `UNKNOWN_SOURCE`; no global source index |
| No automatic injection | Compaction without user reattach or model retrieval sends only the summary; block ids, summary tags, and wire roles unchanged |
| GUI state-to-view and visual checks | Source navigator, state badges, preview/truncation, staged chip, and unavailable state follow `docs/design/ui-guidelines.md`; state-to-view tests, inspected wgpu snapshots, and `mise run app` |

## Open questions / coordination

- **Review provenance (04/05):** navigation should reuse the block provenance link from the action/history view; do not add net-workspace claims or change outcome rules.
- **Archive access (13):** archived source lookup requires sealed-segment reads; if cost grows, the source lookup should use the same disposable index/measurement work as finding 13, not a second authoritative store.
- **Memory experiments (17/18):** this fixture (CSV LF→CRLF, no echoes, two summary passes, restart) can be reused by finding 18's adoption/adoption arms without adding a new memory dictionary or automatic prompt injection.
- **Implemented:** ADR 0046 is accepted. The read-only `context.source` tool, additive `source/reattach` audit event, `context.stats` `user_sources` fields (including archived provenance resolved lazily from sealed segments), typed source errors, projection/UI state, timeline/Review source navigation, bounded verbatim paginated source viewer with explicit staging and disabled unavailable state, live-credential redaction before staging, composer staged reattachment, and tests are implemented. The evidence test file now contains six passing tests (`cargo test -p harutal-agent --test user_corrections_evidence`), including explicit cross-session isolation for an existing seq, plus `context_read` unit tests covering live/summarized/archived states, pagination, redaction, images, unknown/kind-mismatch errors, unavailable sealed history, and segmented archived provenance.
