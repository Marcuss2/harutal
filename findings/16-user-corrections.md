# 16 · Keep original user corrections traceable across compaction

**P1 · Documented recall limitation, not demonstrated model failure.** An old correction can remain in the session log but become difficult for the model to recover. A model-authored note is not a substitute for the user’s words.

## Evidence

[ADR 0028](../docs/adr/0028-compaction-spans-summary-recompaction-and-recovery.md#L23-L28) explicitly allows a summary to shadow older user messages while protecting the active one. [Block recall](../crates/harutal-agent/src/tools/context_read.rs#L197-L244) uses completed block boundaries; [rendering](../crates/harutal-agent/src/tools/context_read.rs#L336-L343) does not reconstruct arbitrary user events. The [Context Tape](../crates/harutal-app/src/app/render.rs#L402-L425) already supports navigation and staged recall. There is a natural starting point for a human correction workflow.

## Work and acceptance

1. Use a fixture where only the user changes a CSV export requirement from LF to CRLF. Avoid echoes in code, fixtures or assistant text. Compact across that message, merge the summary again, restart and inspect both GUI history and the actual next request. Contrast with a case where an older block does echo the correction.
2. Propose a way to navigate from a reviewed edit to the originating requirement and explicitly reattach it. Compare user-selected references against bounded, redacted retrieval by typed event sequence. Show whether the source is live, summarized or archived. Do not silently promote historical text to a new instruction.
3. Test two successive contradictory corrections, unavailable sealed history, a user message with an image, pagination and cross-session isolation. Verify that newer instructions win and the user can see exactly what will be sent. Keep the current user message protected.

Deliver the evidence and owning design decision before adding tools or events. Do not change the meaning of block IDs or use automatic full-transcript injection.

**Parallel Harutal sessions:** [coordinate first](README.md#parallel-harutal-sessions). Own correction fixtures and design. Coordinate Review with 04/05, archive access with 13 and memory experiments with 17/18. Keep the baseline measurable without a new dictionary.

## Resolution (2026-12-29)

ADR 0046 is accepted and implemented. `context.source(seq, offset, limit)` returns typed `live` / `summarized` / `archived` states with bounded redacted Unicode pages and `SOURCE_UNAVAILABLE` for missing or corrupt sealed history; `context.stats(range=...)` lists shadowed `user_sources` (including archived user-message provenance resolved lazily from sealed segments without a full-prefix read); explicit reattachment stages a removable composer chip and appends a `source/reattach` audit event.

The GUI now opens a bounded verbatim paginated viewer from Review or timeline source navigation before anything is staged, shows the exact redacted page that will be sent, disables staging with a visible reason when archived sealed history is unavailable, and uses the live resolved-credential redactor for both display and staging. State-to-view tests cover navigation, pagination, unavailable state, and staging; wgpu snapshots cover the same states. `user_corrections_evidence.rs` includes explicit cross-session isolation for an existing `user/message` seq in another session.
