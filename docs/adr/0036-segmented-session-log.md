# ADR-0036: Segmented session logs with self-contained context checkpoints

- **Status:** Accepted
- **Date:** 2026-12-27
- **Deciders:** Harutal maintainers
- **Supersedes:** none

## Context

Long dogfood sessions produced multi-megabyte `events.jsonl` files (one session reached 31 MB and 20,510 events). Per-record SHA-256 checksums and streaming scans detect corruption and avoid loading raw bytes, but a single large file still has a wide corruption blast radius and grows without bound. The user asked for splitting on context compression, compressing the old file, and making the new file sufficient to reconstruct the live context so old data can be loaded lazily.

## Decision

- Keep the append-only event log as the source of truth. After a committed compaction, when the active segment has at least 20,000 top-level events, split it.
- Seal the old active bytes with zstd into an immutable content-addressed segment at `segments/<first>-<last>-<compressed-sha256>.jsonl.zst`. Record compressed and uncompressed SHA-256 digests, first/last sequence, and top-level event count in the new header's `segment.previous` reference.
- Write the new active file with format 2, the same session metadata, `segment.index` incremented, `segment.first_seq` equal to the previous segment's last sequence plus one, and a `context/checkpoint` event at that first sequence.
- The checkpoint embeds the live events needed to reconstruct the current context: the latest rendered `system/message` (harness prompt, agent prompt, generated SDK), the latest `instructions/snapshot` (the `AGENTS.md` chain), every non-shadowed event, live block/summary metadata, and committed compaction transactions. Embedded events retain their original sequence numbers and are not top-level records; shadowed history stays only in sealed segments.
- Active-only reads expand the checkpoint and reconstruct the same live projection without decompressing older segments. Full-history reads verify each sealed segment (hash, event count, sequence range, chain) and combine old events with the active segment; checkpoints are inert when source events are already present. Full-history reads report `CorruptSegment` on missing or damaged sealed data.
- Appends, `JsonlWriter` validation, and tail repair operate on the active segment only, so a damaged sealed segment cannot block new writes. Sealed segments are never rewritten or truncated.
- Split atomically: compress and durably place the sealed segment first, then atomically replace `events.jsonl` with header plus checkpoint. A crash leaves either the old intact active file (plus an unreferenced segment) or the new complete active file; a referenced segment is verified before use.

## Consequences

- Format 2 active headers are rejected by older builds; format 1 single-file logs remain readable and new sessions still start as format 1.
- Explicit full-history reads (`read_valid_prefix`, `read_full_history_context_prefix`, `context.recall` for shadowed blocks) decompress old segments; routine active-only reads avoid that cost and remain usable when a sealed segment is corrupt.
- `JsonlLog::read_context_prefix()` reads only the active segment, so routine active-context loads (including GUI open/reload) never decompress sealed segments. `JsonlLog::read_full_history_context_prefix()` explicitly tries the full chain and falls back to the active checkpoint on `CorruptSegment`, returning `sealed_history_error`; explicit full-history callers preserve that integrity error. The session actor, turn-loop event cache, recovery, and compaction use active-only reads so a damaged sealed segment does not prevent resuming or appending. Compaction and recovery expand the checkpoint before planning.
- Old data is loaded only when full history or an explicit segment load is requested; the active file remains self-contained for live model context.
- Adds the zstd crate (BSD-3-Clause, allowed by `deny.toml`) and deterministic tests for split, checkpoint reconstruction, multi-segment chains, corruption, and the sink trigger.
- Compaction semantics, append-only history, and shadowing are unchanged; a checkpoint is a storage/read aid, never a replacement for the event log.

## Alternatives considered

| Alternative | Why not chosen |
|---|---|
| Keep one unbounded `events.jsonl` | Growing corruption blast radius and full-file reads; no self-contained recovery unit. |
| Delete or truncate shadowed events | Violates the append-only invariant and loses `context.recall` history. |
| Store only a projected-history snapshot | Projection also needs live block/summary metadata and compaction transactions to continue correctly; embedding live events preserves the existing deterministic projection. |
| Lazy-load all old segments for context | A corrupt or missing old segment would prevent resuming; the checkpoint must be self-contained. |

## References

- [Session and event log](../design/sessions.md)
- [Session log storage research](../research/session-log-format.md)
- [ADR-0032](0032-warning-storm-watchdog.md)
