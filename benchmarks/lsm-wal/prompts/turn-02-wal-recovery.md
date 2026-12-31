# Turn 2 of 5 — Append-Only WAL, Atomic Manifest, and Crash Recovery

Extend `lsm_wal` with full crash safety and corruption detection.

## Requirements for Turn 2

1. **Active WAL & atomic manifest:**
   - Maintain **at most one active `*.wal` file** (inside the database directory or a direct subdirectory).
   - Persist metadata atomically (e.g. `MANIFEST` + `CURRENT`, written via temp file + `sync_all` + atomic `rename` + parent dir sync).
2. **Append-only WAL (`*.wal`):**
   - Every `put` and `delete` appends a framed, CRC32-checksummed record to the active `*.wal` file before updating the memtable.
   - Include a record header with magic/type/length/CRC32 so torn writes and mid-file bit flips are cleanly distinguishable.
   - Call `sync_data`/`sync_all` when `opts.sync_writes` is `true`.
   - Track active WAL file size in `Stats::wal_bytes` (`0` after a clean flush resets the WAL).
   - When the active memtable flushes to an L0 SSTable, persist the updated manifest atomically **before** retiring/truncating the flushed WAL (so a crash mid-flush never loses committed writes).
   - Dropping `Db` must **not** flush the memtable or truncate/remove the WAL.
3. **Crash recovery on `Db::open`:**
   - Load the latest valid manifest and SSTable metadata (malformed metadata returns `Err(Error::Corrupt { .. })`).
   - Replay all valid WAL frames in order into the memtable without requiring a prior `close()` or `flush()`.
   - Record the count of replayed WAL frames in `Stats::recovered_wal_records` (1 per replayed frame).
   - **Torn trailing bytes (EOF truncation / partial frame):**
     - If `opts.paranoid_recovery == false`: truncate the WAL back to the end of the last complete valid record, persist the truncation (`sync_all`), record the exact number of discarded bytes in `Stats::truncated_wal_bytes`, and open cleanly.
     - If `opts.paranoid_recovery == true`: return `Err(Error::Corrupt { .. })` without modifying the WAL.
   - **Mid-file corruption (bad CRC or corrupt framing/lengths anywhere before EOF, even when `paranoid_recovery == false`):**
     - Return `Err(Error::Corrupt { .. })` when `opts.verify_checksums == true` — never panic and never wrap corrupt framing/lengths as `Error::Io`.
4. **SSTable integrity verification:**
   - When `opts.verify_checksums == true`, verify CRC32 checksums on SSTable footer/index on open and on data blocks when read (returning `Err(Error::Corrupt { .. })` on any bit flip).
5. **Tests & verification:**
   - Add fault-injection tests covering:
     - Reopen after unflushed `put`s and `delete`s (verifying `recovered_wal_records > 0` and exact state).
     - Torn trailing WAL bytes with `paranoid_recovery = false` (truncates, `truncated_wal_bytes > 0`, earlier records intact) and `paranoid_recovery = true` (returns `Error::Corrupt`).
     - Mid-WAL byte flip returns `Error::Corrupt` even when `paranoid_recovery = false`.
     - Corrupt framing/length fields return `Error::Corrupt` (never panic or `Error::Io`).
     - SSTable byte flip detected as `Error::Corrupt` on open or read/scan when `verify_checksums = true`.
   - Update `memory.session` with the WAL frame format, manifest layout, and recovery rules.
   - Pass `cargo test` and `cargo clippy --all-targets -- -D warnings`.

Summarize the WAL/manifest format, recovery state machine, and test results.
