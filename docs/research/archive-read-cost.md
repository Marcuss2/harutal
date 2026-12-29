# Archive read cost as sealed history grows

- **Date:** 2026-12-29
- **Status:** Measured; implemented active-only reads for live-context paths and lazy verified sealed-segment reads for `context.recall` (finding 13)
- **Question:** Does `context.stats` / `context.recall` / restart continuation cost grow materially as immutable sealed session history grows, and should the store add a disposable block-to-segment index?

## Fixture

`crates/harutal-agent/tests/archive_read_cost.rs` is a deterministic, offline, `#[ignore]` benchmark fixture:

```bash
cargo test --release -p harutal-agent --test archive_read_cost -- --ignored --nocapture
```

It builds synthetic format-1 sessions that split into 1, 10, and 100 sealed format-2 segments. Every session has the same live model context (system prompt, one merged live summary, and one recent live block) and a 9,026-character oldest block containing a redaction canary. Actual fixture sizes:

| Segments | Active `events.jsonl` | Sealed compressed | Sealed uncompressed | Old block chars |
|---:|---:|---:|---:|---:|
| 1 | 2,817 B | 1,130 B | 11,636 B | 9,026 |
| 10 | 9,666 B | 15,650 B | 75,797 B | 9,026 |
| 100 | 78,948 B | 358,977 B | 4,176,493 B | 9,026 |

The active checkpoint grows with the retained block/completed metadata, not shadowed content; this is reported rather than hidden. The fixture validates that `stats` matches full-reconstruction projection fields, that recent/old recall match the full rendered block, that old recall is redacted, and that pages concatenate back to the full redacted text before timing.

**Environment:** AMD Ryzen 9 9950X3D 16-Core Processor (32 logical CPUs), Linux x86_64, Rust release profile, local filesystem.

**Method:** cold = first operation after fixture construction in the same process (OS page cache is warm; no root cache drop was available). Warm = median and p95 of 21 samples after the cold call. `cold_read_bytes` is the `/proc/self/io` `rchar` delta for the cold call. Peak RSS is `VmHWM` from a separate single-case process run (includes fixture construction and one full-reconstruction validation). `segments_visited` is the number of sealed segments whose data is read for that operation; `old_recall` traverses newer segment headers and fully verifies the one target segment.

## Results (release, ms)

| Operation | 1 segment | 10 segments | 100 segments |
|---|---:|---:|---:|
| `active_open` median / p95 | 0.037 / 0.039 | 0.173 / 0.201 | 2.065 / 2.083 |
| `full_open` (`read_valid_prefix`) median / p95 | 0.073 / 0.077 | 1.274 / 1.361 | 83.230 / 113.970 |
| `restart_request` (active read + projection) median / p95 | 0.039 / 0.040 | 0.178 / 0.185 | 1.618 / 1.666 |
| `stats` median / p95 | 0.040 / 0.041 | 0.178 / 0.248 | 1.627 / 1.647 |
| `recent_recall` median / p95 | 0.040 / 0.040 | 0.180 / 0.255 | 1.643 / 1.758 |
| `old_recall` median / p95 | 0.087 / 0.112 | 0.285 / 0.337 | 2.910 / 3.204 |
| `consecutive_pages` (two pages) median / p95 | 0.163 / 0.170 | 0.565 / 0.630 | 5.787 / 5.983 |

Cold `rchar` bytes and segment visits:

| Operation | 1 segment | 10 segments | 100 segments |
|---|---:|---:|---:|
| `active_open` / `stats` / `recent_recall` | 2,924 B, 0 seg | 9,777 B, 0 seg | 79,064 B, 0 seg |
| `full_open` | 4,054 B, 1 seg | 25,427 B, 10 seg | 438,041 B, 100 seg |
| `old_recall` | 6,871 B, 1 seg | 33,619 B, 10 seg | 446,233 B, 100 seg |
| `consecutive_pages` | 13,635 B, 1 seg | 67,127 B, 10 seg | 892,350 B, 100 seg |

Peak `VmHWM`: 9,192 KiB (1 segment) to 29,568 KiB (100 segments, fixture + full validation).

## Findings and go/no-go

- **Material growth confirmed for the old full-prefix path.** At 100 sealed segments, `stats` and recent recall took the full 83 ms / 438 KiB path because `ContextTools` called `read_valid_prefix`; sealed history made a small model-facing result scale linearly with all historical bytes (4.18 MB uncompressed here, and far more at the real 20,000-event split threshold).
- **GO: live checkpoint reads for `stats` and continuation.** `context.stats`, the session actor open, turn-loop `EventCache`, writer recovery, compaction planning, and `context.compact` now use `read_active_prefix()` and expand the self-contained checkpoint. `stats` matches full reconstruction exactly (including `session_cache`, summaries, blocks, and range rows), stays usable when sealed history is damaged, and avoids touching sealed segments. Restart request cost fell from the full 83 ms path to 1.6 ms at 100 segments.
- **GO: lazy verified segment lookup for `context.recall`.** Recall reads the active checkpoint first. Live blocks (and all format-1 single-file blocks) render from active events. Shadowed blocks use their retained `block/completed` sequence range to locate the containing sealed segment, verify that segment's compressed/uncompressed SHA-256, count, sequence range, and header metadata, then render the original events. At 100 segments old recall took 2.9 ms vs 83 ms full reconstruction. Consecutive pages repeat the same verified lookup and produce exact Unicode page boundaries; a small cache could be added if real-world header traversal proves material.
- **NO-GO: a second authoritative store or persistent index on speculation.** The lookup is disposable per call: the active header is the only chain root, a split replaces that header so the next lookup sees the new chain, and tail repair touches only the active segment so sealed references cannot become stale. Missing, damaged, cyclic, or non-covering sealed history returns `StoreError::CorruptSegment` (surfaced as a typed tool I/O error); it is never treated as empty history or `UNKNOWN_BLOCK`. If production-sized 20,000-event segments later show header traversal bytes matter, add a disposable cache keyed by the active header's segment metadata with rebuild-on-mismatch, not a new authority.
- **Integrity and legacy checks.** Format-1 single-file sessions remain fully readable through the active read. Multiple summary merges retain all `block/completed` metadata in the checkpoint while old content stays sealed. Tests cover exact page boundaries, redaction parity with full reconstruction, missing/damaged sealed segments, active-segment blocks compacted before the next split, and the store-level lazy segment lookup. GUI open/reload uses the active-only `read_context_prefix()`; explicit full-history reads use `read_full_history_context_prefix()` and still report `sealed_history_error` / `CorruptSegment`.

## Related

- [Finding 13](../../findings/13-archive-read-cost.md)
- [ADR 0036](../adr/0036-segmented-session-log.md)
- [Session and event log](../design/sessions.md)
