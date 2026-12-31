# Turn 4 of 5 — MVCC Sequence Numbers, Atomic `WriteBatch`, and `Snapshot` Isolation

**Requirement change:** evolve the storage engine to support full MVCC snapshot isolation and atomic multi-operation write batches while keeping all existing public API signatures unchanged.

## New Public API (re-exported at crate root `lsm_wal::*`)

```rust
/// Atomic batch of puts and deletes applied in order as one WAL frame.
#[derive(Debug, Default, Clone)]
pub struct WriteBatch { /* ... */ }

impl WriteBatch {
    pub fn new() -> Self;
    pub fn put(&mut self, key: impl Into<Vec<u8>>, value: impl Into<Vec<u8>>);
    pub fn delete(&mut self, key: impl Into<Vec<u8>>);
    /// Exact number of queued operations in this batch, including duplicates.
    pub fn len(&self) -> usize;
    pub fn is_empty(&self) -> bool;
    pub fn clear(&mut self);
}

impl Db {
    /// Atomically applies all operations in `batch` (no-op if empty).
    pub fn write_batch(&self, batch: WriteBatch) -> Result<(), Error>;

    /// Acquires an owned, immutable MVCC point-in-time snapshot of all committed writes.
    pub fn snapshot(&self) -> Snapshot;
}

/// Owned, immutable point-in-time view of the database (no lifetime parameter).
///
/// Implement `Clone` and `Drop` manually so `active_snapshots` is updated atomically.
/// Do NOT use `#[derive(Clone)]`, which would skip incrementing the active counter.
pub struct Snapshot { /* ... */ }

impl Clone for Snapshot { /* increments active snapshot tracking */ }

impl Snapshot {
    pub fn get(&self, key: &[u8]) -> Result<Option<Vec<u8>>, Error>;
    pub fn scan(
        &self,
        start: Bound<&[u8]>,
        end: Bound<&[u8]>,
    ) -> Result<Vec<(Vec<u8>, Vec<u8>)>, Error>;
}

impl Drop for Snapshot { /* decrements active snapshot tracking */ }
```

## Detailed Semantics

1. **Monotonic MVCC sequence numbers:**
   - Assign strictly increasing `u64` sequence numbers across the memtable, WAL, SSTables, and manifest (persisted/restored across `Db::open` so sequence numbers never regress after restart).
   - Store internal entries keyed by `(user_key ASC, seq DESC)` so the newest visible version at or below any `read_seq` is immediately adjacent and deterministic.
   - `Db::get` and `Db::scan` read at the latest committed sequence number.
2. **Atomic `WriteBatch`:**
   - `WriteBatch::len()` returns the exact count of queued operations (including duplicate keys).
   - Validate every key and value against the size limit **before** writing anything (atomic rejection with `Error::InvalidArgument`).
   - Allocate contiguous sequence numbers `base_seq .. base_seq + N` for the `N` operations in order, encode the entire batch in **one atomic CRC32-framed WAL record**, write/sync it, apply all entries to the memtable, and only then advance the visible committed sequence number to `base_seq + N - 1` (so concurrent readers see either the whole batch or none of it, and duplicate keys follow last-write-wins under `(user_key ASC, seq DESC)`).
   - `Stats::recovered_wal_records` counts **1 per replayed WAL frame** (`put`, `delete`, or `write_batch`).
   - A crash or torn tail inside a `WriteBatch` WAL frame replays either **all** operations in the batch or **none** of them (never partial).
   - Empty batches are a no-op (`Ok(())`).
3. **Immutable `Snapshot` isolation:**
   - `Db::snapshot()` captures the current committed sequence number and registers it with the database's active snapshot tracker.
   - Implement `Clone` and `Drop` manually (never `#[derive(Clone)]`) so `Stats::active_snapshots` always equals the exact number of live `Snapshot` handles.
   - Writes, overwrites, deletes, `write_batch`, `flush()`, and `compact()` after acquiring a `Snapshot` must **never** alter what `snapshot.get(...)` or `snapshot.scan(...)` observes.
   - Calling `snapshot.get(...)` or `snapshot.scan(...)` after `Db::close()` **must return `Err(Error::Closed)`**.
4. **Snapshot-safe compaction & tombstone GC:**
   - Track active snapshot sequence numbers (`min_snap_seq`).
   - During compaction, **never** drop an older value version or tombstone that could still be visible to any active snapshot (specifically, preserve the newest version `<= snap_seq` for each active snapshot, and preserve tombstones needed to hide older versions visible to any snapshot or older level).
   - Once older snapshots are dropped, a subsequent `Db::compact()` **must** reclaim superseded versions and obsolete bottom-level tombstones even if levels are already within byte budgets, so `level_bytes` shrinks.
5. **Consistency & verification:**
   - Update `memory.session` with the internal key encoding, contiguous batch sequence allocation, WAL batch framing, and snapshot GC rules.
   - Add thorough unit/integration tests for sequence persistence across restart, `WriteBatch` `len()`, duplicate keys, torn-batch crash atomicity, `Snapshot` isolation across overwrites/deletes/flushes/compactions, manual `Clone`/`Drop` `active_snapshots` accounting, `Err(Error::Closed)` after `Db::close()`, and post-drop GC reclamation.
   - Pass `cargo test` and `cargo clippy --all-targets -- -D warnings`.

Summarize the MVCC changes, refactoring decisions, and test results.
