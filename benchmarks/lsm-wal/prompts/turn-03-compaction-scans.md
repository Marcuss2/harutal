# Turn 3 of 5 — Leveled Multi-File Compaction and Exact Range Scans

Extend `lsm_wal` with leveled compaction (`L0 -> L1 -> L2+`), tombstone reclamation, and exact multi-level range scans.

## Requirements for Turn 3

1. **Level invariants & compaction triggers:**
   - **L0:** SSTables may have overlapping key ranges (newest wins).
   - **L1, L2, ...:** SSTables within each non-L0 level must have strictly **non-overlapping**, sorted key ranges (`max_key(file_i) < min_key(file_{i+1})`).
   - Level byte budgets:
     - L0 trigger: `level_file_counts[0] >= opts.l0_compaction_trigger`
     - Non-L0 target for level `L >= 1`: `opts.l1_max_bytes * opts.level_size_multiplier.pow((L - 1) as u32)` (saturating arithmetic).
   - Trigger automatic compaction when a flush pushes L0 to or past `opts.l0_compaction_trigger` (and cascade if L1, L2, ... exceed their target bytes).
   - **Explicit `Db::compact(&self) -> Result<(), Error>`:**
     - Flush non-empty memtable if needed.
     - Compact levels until L0 has fewer than `l0_compaction_trigger` files and every non-L0 level is within budget.
     - **Even when every level is already within byte budgets and L0 is below `l0_compaction_trigger`**, `Db::compact()` must still merge any remaining L0 files and rewrite bottom-level SSTables that contain tombstones or superseded versions so callers can force space reclamation.
   - Update `Stats::total_compactions` (increment per compaction), `Stats::level_file_counts`, and `Stats::level_bytes` accurately.
2. **Atomic manifest update & garbage collection:**
   - Write new output SSTable(s), `sync_all`, atomically commit the updated manifest (removing input SSTables and adding output SSTables), and **only then** delete obsolete `*.sst` files from disk so a crash never leaves the manifest pointing to missing files.
3. **Tombstone reclamation:**
   - A tombstone must shadow older values for the same key across all older files/levels.
   - During compaction into the bottom-most level (where no older level has overlapping keys for that key range), tombstones with no older visible versions are dropped so dead keys do not accumulate forever.
4. **Exact `scan(start, end)`:**
   - Merge memtable + all live SSTables across all levels cleanly with newest value winning and tombstones excluded.
   - Support every `std::ops::Bound` combination: `(Unbounded, Unbounded)`, `(Included, Included)`, `(Included, Excluded)`, `(Excluded, Included)`, `(Excluded, Excluded)`, `(Unbounded, Included/Excluded)`, `(Included/Excluded, Unbounded)`.
   - Reversed ranges (e.g. `Included(b"z")..Included(b"a")`) and degenerate excluded equal bounds (`Excluded(b"a")..Excluded(b"a")`) return `Ok(vec![])`.
   - Ensure `get()` and `scan()` stay fast and exact on multi-level databases with heavy overwrites and deletes.
5. **Tests & verification:**
   - Add tests verifying L0 → L1 → L2+ compaction populates multiple levels (`level_file_counts.len() >= 2`, `total_compactions > 0`), non-overlapping key ranges within L1+, tombstone shadowing + forced reclamation (bytes shrink and obsolete `*.sst` files disappear after deleting keys and calling `compact()`), crash/reopen after compaction, and exhaustive `scan` `Bound` combinations.
   - Pass `cargo test` and `cargo clippy --all-targets -- -D warnings`.

Summarize your compaction algorithm, manifest commit ordering, and observed level stats from tests.
