# ADR-0035: Block ids are written `block N`

- **Status:** Accepted
- **Date:** 2026-12-26
- **Deciders:** Harutal maintainers
- **Amends:** [ADR 0024](0024-block-aware-selfcompact.md), [ADR 0028](0028-compaction-spans-summary-recompaction-and-recovery.md)
- **Related:** [design/agent-runtime.md](../design/agent-runtime.md), [design/sessions.md](../design/sessions.md), [design/tools.md](../design/tools.md), [plans/dogfood-findings.md](../plans/dogfood-findings.md)

## Context

ADR 0024/0028 spelled block ids `b0`, `b1`, … everywhere the model saw them: the footer `[block b0]`, the summary tag `[summary b0–b39]`, the dropped-result placeholder, reminder text (`blocks b601..b1022`), `context.stats` rows (`id`, `block_range`), and every tool argument.

Two problems showed up in the long live session:

1. **Decode.** `b14` is an opaque token: the model has to carry the mapping "b = block" from the prompt, and the recall maps it now writes (`b14: full read of docs/design/gui.md`) are unreadable to a human reading the transcript. The hover badge, the clipboard copy and what the user says out loud all use the same opaque form.
2. **Redundancy.** The footer already said "block", so `[block b14]` carried the word twice.

The tokenizer argument does *not* support a change: `b14` and `block 14` are both two tokens in common BPE vocabularies, and `[block 14]` is only one token shorter than `[block b14]` (about 1k tokens over a 1,000-block session). This is a legibility decision, not a token-budget one.

## Decision

- **Canonical form is `block N`** (with a space): `block 0`, `block 1`, `block 14`. `BlockId`'s `Display` and its serialized form are both `block N`.
- **Model-facing text uses the canonical form everywhere**: footer `[block 14]`, summary tag `[summary block 0–39]` (and `[summary block 14]` for a single-block summary), dropped-result placeholder `[block 14 · tool result dropped (call …, seq 43); use context.recall(block_id="block 14")]`, reminder text `blocks 601..1022 (422 blocks, …)`, `context.stats` rows (`id`, `block_range`, `compactable.from/to`), tool arguments (`from`, `to`, `block_id`, `drop_images_before`), error messages, the prompt and the rubric.
- **Parsing is tolerant.** `BlockId::parse` accepts `block 14`, `block14`, `b14`, any letter case, and surrounding whitespace; leading zeros (`block 01`), a missing prefix, bare numbers (`14`), non-digits and overflow are still rejected. A legacy `bN` id in an existing session log, a recorded footer inside a tool result, or a model that still writes `b14` keeps working.
- **The GUI uses the same vocabulary.** The hover badge, its clipboard copy and the context-meter/timeline labels show `block 14`; the pre-block-0 header badge reads `before block 0`.
- **No migration.** Existing logs keep their `bN` strings and decode through the alias; footers are frozen inside recorded tool results, so a session that spans the change shows both spellings, which is harmless because both parse.

## Consequences

- A block reference in a summary, a footer or a tool argument reads the same way the user says it, and a recall map (`block 14: full read of docs/design/gui.md`) is readable without a key.
- The serialized log field grows from `"b14"` to `"block 14"` (6 bytes per block reference) and the footer shrinks by one character; neither is material.
- Every recorded test literal, prompt rule, tool description and design doc that named `bN` had to be renamed; the diff is mechanical but broad.
- Bare numbers stay rejected, so a model cannot confuse a block id with a seq or a count.

## Alternatives considered

| Alternative | Why not chosen |
|---|---|
| Keep `bN` | Opaque in prose and summaries; the `b` in `[block bN]` is redundant. |
| Change only the display wrappers, keep `b14` in tool arguments | Two spellings for one id is exactly what makes the model pass the wrong one and get `UNKNOWN_BLOCK`. |
| Use `block-14` or `block14` | `block 14` reads as English and still round-trips through tolerant parsing; a hyphenated or squashed form is no shorter to tokenize and less natural to write. |
| Accept only `block N` (drop the `bN` alias) | Breaks replay of every existing session log and every frozen footer already in a tool result. |

## References

- [dogfood-findings.md](../plans/dogfood-findings.md) — the live session that motivated the rename.
