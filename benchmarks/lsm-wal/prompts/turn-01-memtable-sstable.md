# Turn 1 of 5 — Memtable, Sorted SSTable Format, and Directory Lock

Implement the initial LSM-tree core inside this standalone Rust 2024 crate (`lsm_wal`).

## Hard Constraints (stated once here; apply across all 5 turns)

- Pure Rust `std` only — **do not** add any external crates to `Cargo.toml`.
- Keep `#![forbid(unsafe_code)]` in `src/lib.rs` and `[lints.rust] unsafe_code = "forbid"` in `Cargo.toml`.
- Keep every public type, field, and method signature from `src/lib.rs` intact, and **re-export all public API types at the crate root (`lsm_wal::*`)**.
- **Empty key `b""` and empty value `b""`** are valid and must remain strictly distinct from deletions (tombstones).
- **Arbitrary binary keys and values** (including `0x00` and `0xFF` bytes) up to **1 MiB** each must round-trip losslessly. Reject keys or values larger than 1 MiB (`1024 * 1024` bytes) with `Error::InvalidArgument`.
- **Option validation:** reject **any** zero-valued numeric field in `Options` (`memtable_max_bytes`, `block_size_bytes`, `l0_compaction_trigger`, `level_size_multiplier`, `l1_max_bytes`) in `Db::open` with `Error::InvalidArgument`.
- **Exclusive directory lock:** `Db::open` creates/acquires an exclusive `<dir>/LOCK` file (using `std::fs::File::try_lock` or equivalent non-blocking OS lock — zero `unsafe`). A second `Db::open` on the same directory while the first handle is open must return `Err(...)`. If `Db::open` fails for any reason after creating/acquiring `LOCK`, it must release `LOCK` before returning.
- **`Drop` vs `Db::close`:**
  - `Drop for Db` must release `LOCK` and **never** flush the memtable or truncate/delete the WAL (so dropping simulates an ungraceful crash).
  - `Db::close(self)` flushes/syncs pending state cleanly and releases `LOCK`.
- **Canonical on-disk file naming:** inside the database directory (or a direct subdirectory), keep **at most one active `*.wal` file** and name SSTable files `*.sst`.

## Requirements for Turn 1

1. **In-memory memtable** (for example `BTreeMap<Vec<u8>, Option<Vec<u8>>>` or equivalent):
   - Tracks approximate byte usage (`Stats::memtable_bytes`).
   - Supports `put`, `get`, `delete` (tombstone), and ordered range iteration (`scan`).
   - Automatically flushes to a new L0 SSTable when `memtable_bytes >= opts.memtable_max_bytes`.
2. **Sorted immutable SSTable format (`*.sst`):**
   - Split entries into sorted data blocks targeting `opts.block_size_bytes` (single large entries > `block_size_bytes` occupy their own block).
   - Store a sparse index (first or last key + block offset/length) and a fixed-size footer with magic bytes `"LSMWAL01"` + format version + index offset/length.
   - Protect **every data block, the index block, and the footer** with IEEE CRC32 checksums implemented in pure Rust.
3. **Reads & persistence:**
   - `get` checks the memtable first, then L0 SSTables newest-to-oldest, then higher levels (scaffolded for Turn 3).
   - `scan(start, end)` merges memtable + SSTables with newest value winning and tombstones hidden, honoring all `std::ops::Bound` variants (`Included`, `Excluded`, `Unbounded`). Reversed or empty ranges return `Ok(vec![])`.
   - `flush()` writes the active memtable to a new L0 SSTable if non-empty and persists the live file list so `Db::open` reloads flushed SSTables across restarts (returning `Error::Corrupt` on malformed metadata).
   - `compact()` may remain a clean `Ok(())` no-op until Turn 3.
   - `stats()` returns accurate `memtable_bytes`, `level_file_counts`, and `level_bytes` (other fields may be `0` until later turns).
4. **Module structure & `memory.session`:**
   - Organize cleanly into focused submodules (e.g. `crc.rs`, `error.rs`, `sstable.rs`, `memtable.rs`, `db.rs` — whatever is cleanest).
   - Record your module map, SSTable binary layout, and every Turn 1 invariant in `memory.session` so they survive later compaction.
5. **Tests & verification:**
   - Add deterministic unit/integration tests covering empty keys/values, binary keys/values, 1 MiB payloads, oversized rejection, zero-valued `Options` rejection, exclusive `LOCK` contention and release on failed open / `close` / `Drop`, flush + reopen, and `scan` bounds.
   - Pass `cargo test` and `cargo clippy --all-targets -- -D warnings`.

Summarize what you implemented and your exact on-disk layout when done.
