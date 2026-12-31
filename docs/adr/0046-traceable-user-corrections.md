# ADR-0046: Traceable user corrections, explicit reattachment, and bounded source retrieval

- **Status:** Accepted
- **Date:** 2026-12-29
- **Deciders:** Harutal maintainers
- **Amends:** [ADR 0024](0024-block-aware-selfcompact.md), [ADR 0028](0028-compaction-spans-summary-recompaction-and-recovery.md), [ADR 0036](0036-segmented-session-log.md)
- **Related:** [design/agent-runtime.md](../design/agent-runtime.md), [design/sessions.md](../design/sessions.md), [design/tools.md](../design/tools.md), [design/gui.md](../design/gui.md), [design/compaction-behavioral-tests.md](../design/compaction-behavioral-tests.md), [research/user-corrections.md](../research/user-corrections.md), [finding 16](../findings/16-user-corrections.md)

## Context

Compaction may shadow older `user/message` events inside a summary span while protecting only the active turn's user message (ADR 0028). The original event stays in `events.jsonl` and in the UI timeline, but the model-visible history keeps only the model-authored summary. `context.recall` addresses completed blocks by `BlockId`; it cannot reconstruct an arbitrary `user/message`, and a user-only correction that no block echoes is unrecoverable after compaction. A model-authored note is not a substitute for the user's words.

The evidence fixture in [research/user-corrections.md](../research/user-corrections.md) demonstrates the baseline with a CSV export requirement changed from LF to CRLF only in the user's message: after head absorption, a summary merge, and a restart, the original message remains in GUI history and the summary's `shadowed_seqs`, but the actual next request omits the correction and `context.recall(block_id="block 0")` returns block text without it. In the contrast fixture, an older block echoes the words and `context.recall` recovers them.

Review already links a changed file to `block N`, but not to the user requirement that motivated the edit. The Context Tape stages `context.recall` for blocks only. After a segmented-log split (ADR 0036), shadowed events exist only in sealed history; the active checkpoint carries live events only, and full-history reads can fail with a corrupt or missing segment.

## Decision

Keep block ids and their meaning unchanged, add no automatic full-transcript injection, and make user corrections traceable through a typed source reference with two distinct paths: **explicit user reattachment** (the only path that promotes historical text into a new user instruction) and **bounded, redacted retrieval by typed event sequence** (read-only historical data that never becomes an instruction).

### 1. Typed source reference and state

- Define a typed `UserMessageRef(Seq)` (or a `SourceRef` enum whose only v1 variant is `UserMessage(Seq)`) referencing a `user/message` event by its existing 0-based event sequence. Never overload `BlockId` for user messages and never mint a block id for them.
- Resolution verifies the target event is a `SessionEvent::UserMessage`; a non-user event seq returns a typed `SOURCE_KIND_MISMATCH`, an unknown seq returns `UNKNOWN_SOURCE`, and a lookup is always scoped to the current session id (cross-session seqs are unknown).
- Define a wire enum `SourceState`:
  - `live` — the event is unshadowed in the current model projection.
  - `summarized { summary_seq: Seq, block_range: BlockRange }` — the event is shadowed by the active committed summary with that event seq and block range; the original is readable from available history.
  - `archived` — the source is not in the active segment's live checkpoint and must be read from sealed history. If sealed history is unavailable or corrupt, lookup fails with typed `SOURCE_UNAVAILABLE` (sanitized reason) and never returns empty success or substitutes summary text.
- State is derived from existing log data: `UserMessage` seqs, `BlockCompleted`/turn ownership, `CompactionSummary.shadowed_seqs`, and `read_context_prefix`/`sealed_history_error`. Navigation requires no new event.

### 2. Navigation from a reviewed edit to the originating requirement

- In Review and the timeline, each completed block exposes a source navigator. Candidate sources are the `user/message` seq(s) of the block's turn and, when the block is shadowed by a live summary, the `user/message` seqs in that summary's `shadowed_seqs` closure. The navigator shows seq, state (`live` / `summarized` / `archived`), summary range when summarized, and exact character count. It does not claim automatic causal attribution; the user selects the source.
- Selecting a candidate opens the bounded verbatim viewer with exact redacted text, Unicode-character pagination, and the state badge. Image parts render as `[image omitted]`; image blobs/base64 are never included. The viewer shows exactly what would be sent, including a truncation marker when only a page is attached.
- Timeline user-message cards (including shadowed and archived messages) and Context Tape summary segments expose the same state badge and source viewer. Unshadowed (`SourceState::Live`) user-message cards hide the source button so normal history stays quiet; `SourceState::Summarized` and `SourceState::Archived` badges expose a Paradox tooltip explaining that compaction or segment archiving replaced/moved the message and that clicking inspects the verbatim redacted text or `Stage reattach`. The existing Context Tape `Stage recall` action for blocks remains unchanged.

### 3. Explicit user reattachment (authority path)

- `Reattach` is an explicit user action on a selected source. It stages a removable composer chip and inserts the exact host-rendered, bounded, redacted quote into the draft; the user can edit or remove it and must press Send. Nothing is sent automatically, and no source is reattached by the model or host on its own.
- The outgoing event remains a normal `user/message` (newest seq, protected current prompt) whose text contains the visible quote with a provenance header, for example:

  ```text
  Reattached user source (seq 3, summarized in summary block 0–4; exact text, redacted):
  > The CSV export requirement changed: use CRLF line endings instead of LF.
  ```

  Because the quote is plain user-message text, older builds still send it; no new wire role or `UserContentPart` variant is introduced.
- Append an additive audit event `source/reattach` in the same turn batch as `turn/start` and `user/message` with a typed payload: `{ source: UserMessageRef, state: SourceState, sha256: Sha256Digest, chars: u64, truncated: bool, redacted: bool }`. The event is audit/UI provenance only; projection never renders it as separate wire content. Older builds preserve it as `SessionEvent::Unknown` and ignore it while the quoted text remains in `user/message`.
- Reattachment copies text parts only. Images in the source render as `[image omitted]`; the user attaches an image again explicitly through the composer if needed. The active/current user message and its images are never altered.
- If the source is archived and sealed history is unavailable, the UI shows the unavailable state and disables reattachment; it never falls back to the model summary.

### 4. Bounded, redacted retrieval by typed event sequence (read-only path)

- Add a read-only, host-local tool `context.source(seq, offset=None, limit=None)` (same permission classification and annotations as `context.recall`) returning a typed `ContextSourceOutput { source: UserMessageRef, state: SourceState, tag: String, text: String, offset: u64, total_chars: u64, truncated: bool, redacted: bool }` where `tag` is the host-owned `<historical-user-source ...>` marker.
- Pagination matches `context.recall`: default 8,000 Unicode characters, maximum 16,000, offset/limit validated with typed `Validation` errors, exact `total_chars` and `truncated`, and no lossy splitting. Redaction uses the same host `SecretRedactor`; images render as `[image omitted]` with no blob or base64. Lookup never appends events, mutates the log, or changes projection.
- Model-visible retrieval output is explicitly historical reference data, tagged by the host (for example `<historical-user-source seq="3" state="summarized">...</historical-user-source>`), never an instruction. The harness prompt/reminder rules state that newer user messages supersede retrieved historical text.
- To let the model discover shadowed user-message seqs, extend `context.stats(range=...)` per-summary rows with an additive typed `user_sources: Vec<Seq>` (seqs of shadowed `user/message` events in that summary's closure, ascending) plus exact `user_source_count: u32`; cap the listed seqs at 64 with `user_sources_truncated: bool` while `user_source_count` stays exact. No summary wire tag change and no automatic transcript injection.
- **Amendment (2026-12-31 — top-level discovery manifest & block shadowing):** `context.stats()` (even without `range`) also returns an additive optional value-free `user_sources: { sources: [{ seq, state, chars? }], count, truncated }` manifest (ascending, capped at 64, redacted Unicode `chars`, no prompt text previews so compacted user messages never leak outside `<historical-user-source>`, omitted from `context.compact` returns, best-effort archived lookup so missing/corrupt sealed segments never fail bare `context.stats()`), so models can discover live, summarized, and archived user-message seqs without brute-forcing. `UNKNOWN_SOURCE` and `SOURCE_KIND_MISMATCH` errors point to `tools.context.stats()["user_sources"]`. Block shadowing excludes `compaction/*` and `instructions/snapshot` events emitted inside a block so compacting a block that ran `context.compact` never accidentally swallows an unrelated earlier summary; UI summary cards and `context.source` both derive summary state from `ActiveCompactionMap`'s transitive `shadowed_seqs` closure.

### 5. Precedence and protection

- The protected current user message remains protected exactly as today (active turn's message, or latest message during idle Full). No source lookup, reattachment, or retrieval shadows, prunes, or image-drops it.
- Precedence is chronological by event seq: the newest explicit user instruction wins. An explicit user reattachment is part of a new `user/message` and therefore is a new explicit user instruction; a later user message supersedes it. Model retrieval of an older source is historical data only and never overrides a newer user message, even when the two contradict each other.
- Two successive contradictory corrections remain distinguishable: the newer correction stays in the projected history; retrieval of the older returns its exact words with `state` and the historical label; explicit user reattachment creates a new user message and the UI shows exactly what will be sent before Send.

## Consequences

- A user correction is recoverable even after repeated summary merges and restarts, and a reviewer can navigate from an edited block to the requirement and explicitly reattach it with full visibility.
- Automatic context growth is avoided: only summaries are projected automatically; retrieval is bounded, paginated, redacted, and explicit.
- Block ids and summary tags keep their existing meaning; wire requests stay within native Chat/Responses roles and the existing `<compacted-summary>` / `<harutal-runtime>` conventions.
- Archived source lookup can require full-history sealed-segment reads; findings 13 (archive read cost) and the disposable block/source index work should coordinate if that cost grows. An unavailable sealed segment yields a typed error rather than silent loss.
- Adds one read-only tool, one additive audit event, and one additive stats field. Existing `context.recall` behavior and tests remain valid.

## Tests

- Keep and extend the evidence fixtures in `crates/harutal-agent/tests/user_corrections_evidence.rs` (CSV LF→CRLF user-only baseline, echoing-block contrast, contradictory corrections with protected image).
- Required implementation coverage: navigate block/summary → source seq with `live`/`summarized`/`archived` states; exact redacted preview before Send and no send before explicit action; reattach creates a new user message whose exact quote reaches the next request and an audit `source/reattach` event; no automatic transcript injection and unchanged block ids/summary tags; two successive contradictory corrections (newer wins; model retrieval stays historical; explicit reattach becomes newest); unavailable sealed history returns typed `SOURCE_UNAVAILABLE` and disables reattach; user message with image renders `[image omitted]` with no base64 and protected current image remains; pagination over multibyte text with default/max limits and exact offsets; cross-session isolation returns `UNKNOWN_SOURCE` for another session's seq; GUI state-to-view tests and inspected wgpu visual snapshots per `docs/design/ui-guidelines.md`.
- Deterministic fake-provider/loopback tests only; no live provider required. No new memory dictionary is introduced.

## Alternatives considered

| Alternative | Why not chosen |
|---|---|
| Rely only on the summary template/model note | Demonstrated loss of the exact user words; a model-authored note is not the user's correction. |
| Automatically inject all shadowed user messages into every request | Defeats compaction, bloats context and resets caches; silently promotes historical text to instructions. |
| Give user messages synthetic block ids | Changes the stable block-id address space and breaks ADR 0035/0028 semantics. |
| User-selected reattachment only | Autonomous runs have no recovery path when the model notices a summary is vague. |
| Model retrieval only | No human review of exact text; risks silent promotion of superseded corrections. |
| Store the full source text inside every summary event | Duplicates user text, still lets a model paraphrase replace the source, and grows summaries. |
| New `source`/`summary` wire role | Providers reject or mishandle unknown roles; ADR 0028 requires native roles with host text tags. |

## References

- [ADR 0024](0024-block-aware-selfcompact.md), [ADR 0028](0028-compaction-spans-summary-recompaction-and-recovery.md), [ADR 0035](0035-block-id-spelling.md), [ADR 0036](0036-segmented-session-log.md)
- [research/user-corrections.md](../research/user-corrections.md) — deterministic evidence and comparison
- [finding 16](../findings/16-user-corrections.md) — reviewed revision evidence and acceptance criteria
