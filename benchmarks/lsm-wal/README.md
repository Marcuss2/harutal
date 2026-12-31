# `lsm-wal` — 5-Turn Crash-Safe MVCC LSM-Tree Benchmark

A greenfield, single-session (`--no-rlm`), zero-external-dependency Rust benchmark for evaluating **tool count & batching**, **clean tool calls**, and **compaction / long-horizon invariant retention** across **5 chained turns in one Harutal session**.

## Layout

- `starter/` — standalone Rust 2024 crate (`[workspace]` isolated from Harutal's root workspace, `rust-version = "1.89"`, zero external crates, `#![forbid(unsafe_code)]`, local `.gitignore` for `/target/`) with the Turn 1 public API skeleton stubbed with `todo!()`.
- `prompts/turn-01-memtable-sstable.md` — Memtable, sorted immutable SSTable format, directory lock, binary/empty invariants, and crate-root re-exports (stated **once** here, not repeated in `AGENTS.md` or Turns 2–5).
- `prompts/turn-02-wal-recovery.md` — Single active append-only CRC32 WAL, atomic manifest/CURRENT, crash recovery & torn-tail handling.
- `prompts/turn-03-compaction-scans.md` — Multi-level compaction (L0 → L1 → L2+), forced tombstone reclamation, exact `Bound` range scans.
- `prompts/turn-04-mvcc-snapshots.md` — Cross-cutting requirement change: contiguous batch sequence numbers, atomic `WriteBatch`, `Snapshot` isolation (manual `Clone` + `Drop`), snapshot-safe compaction GC.
- `prompts/turn-05-hardening-audit.md` — `Send + Sync` concurrency, seeded differential oracle vs `BTreeMap`, long-horizon audit against Turns 1–4 via `memory.session` / `context.recall` / `context.source`.
- `grading/hidden_suite.rs` — external integration test suite copied into `<tmp_workspace>/tests/hidden_grading.rs` only **after** Turn 5 finishes and `cargo clippy` runs.
- `run.sh` — automated single-session `--no-rlm` runner using an isolated `mktemp -d` workspace outside this repo, grading against `hidden_suite.rs`, verifying hygiene invariants, and generating `scorecard.json` + `scorecard.md`.

## Public API Contract (re-exported at crate root `lsm_wal::*`)

Turns 1–3 implement:

- `Error`: `Io(std::io::Error)`, `Corrupt { context: String }`, `InvalidArgument(String)`, `Closed`
- `Options`: `memtable_max_bytes`, `block_size_bytes`, `l0_compaction_trigger`, `level_size_multiplier`, `l1_max_bytes`, `sync_writes`, `verify_checksums`, `paranoid_recovery` (all zero numeric options return `Error::InvalidArgument`)
- `Stats`: `memtable_bytes`, `wal_bytes`, `level_file_counts`, `level_bytes`, `total_compactions`, `recovered_wal_records` (1 per replayed WAL frame), `truncated_wal_bytes`, `active_snapshots`
- `Db`: `open`, `put`, `get`, `delete`, `scan`, `flush`, `compact`, `stats`, `close` (`Drop` releases `LOCK` without flushing or deleting WAL; `close` flushes/syncs and releases `LOCK`)

Turn 4 adds:

- `WriteBatch`: `new`, `put`, `delete`, `len` (exact queued op count incl. duplicates), `is_empty`, `clear`
- `Db::write_batch(&self, batch: WriteBatch) -> Result<(), Error>`
- `Snapshot` (manual `impl Clone` + `impl Drop`, `Send + Sync`, owned / no lifetime): `get`, `scan` (returns `Err(Error::Closed)` after `Db::close()`)
- `Db::snapshot(&self) -> Snapshot`

## Compaction Retention Design

To ensure compaction actually tests recall instead of letting the agent coast on pinned context:

- `starter/AGENTS.md` holds **only** build/style rules (zero external deps, `#![forbid(unsafe_code)]`, run `cargo test` / `cargo clippy`).
- All Turn 1 invariants (empty/binary/1 MiB limits, zero-option validation, `LOCK`, `Drop` vs `close()`, canonical `*.wal` / `*.sst` naming, CRC32 coverage, magic footer `"LSMWAL01"`) live **exclusively** in `prompts/turn-01-memtable-sstable.md`.
- Turns 2–4 avoid recapping Turn 1 invariants, and Turn 5 directs the model to cross-check earlier turns via `memory.session`, `context.recall`, or `context.source` if compaction occurred.

## Usage

```bash
./benchmarks/lsm-wal/run.sh \
  --provider fireworks-nexus \
  --model accounts/fireworks/models/kimi-k3p2-flash \
  --reasoning high \
  --timeout-secs 1200
```

Options:

- `--provider <ID>` (required)
- `--model <ID>` (required)
- `--reasoning <LEVEL>` (default: `high`)
- `--permission-mode <MODE>` (default: `danger-full-access`)
- `--harutal-cli <PATH>` (default: auto-detect `target/debug/harutal-cli`, `target/release/harutal-cli`, or `PATH`)
- `--worker-bin <PATH>` (optional `harutal-monty-worker` override)
- `--timeout-secs <N>` (per-turn timeout, default: `1200`)
- `--max-steps <N>` (per-turn max steps, default: `120`)
- `--grading-timeout-secs <N>` (timeout for grading `cargo test` and `clippy`, default: `300`)
- `--continue-on-error` (continue running later turns after a non-zero exit; default fails fast)
- `--out-dir <PATH>` (must be empty or nonexistent; default: `benchmarks/lsm-wal/runs/<UTC-timestamp>-<sanitized-model>`)

> Note: `run.sh` always passes `--no-rlm` to `harutal-cli`. Because `ShellEnvironment::from_host()` strips host env vars, the agent builds inside `<tmp_workspace>/target` and grading reuses that same `target/` directory so artifacts are never duplicated.

## Hidden Grading Tests (`grading/hidden_suite.rs`)

1. `t01_empty_and_binary_keys_values_and_large_payload`
2. `t02_exclusive_directory_lock_and_reopen`
3. `t03_wal_recovery_torn_tail_and_paranoid_mode` (includes mid-WAL bit-flip with `paranoid_recovery = false`)
4. `t04_sstable_checksum_corruption_detected` (corrupts a middle byte in **every** `*.sst` file)
5. `t05_multilevel_compaction_and_scan_bounds`
6. `t06_write_batch_atomicity_and_duplicate_keys` (includes torn `WriteBatch` WAL frame)
7. `t07_mvcc_snapshot_isolation_and_tombstone_gc` (includes `Snapshot::get` returning `Err(Error::Closed)` after `Db::close()`)
8. `t08_concurrent_arc_db_readers_writers_snapshots_and_compaction`
9. `t09_seeded_differential_oracle_with_restarts`

The scorecard (`scorecard.json` + `scorecard.md`) reads all sealed `segments/*.jsonl.zst` plus active `events.jsonl` (deduplicated by `seq`, skipping `context/checkpoint` inner duplicates) using the exact `log:` path printed by `harutal-cli`, and reports:

- `overall_pass`, `hidden_tests_compiled`, per-test `t01..t09` map, `clippy_passed` (run *before* copying hidden tests), `unsafe_forbid_ok`, `zero_external_deps_ok`, `src_loc`
- **Tool count & batching:** `outer_run_code_calls`, `programs`, `steps`, `avg_host_calls_per_program`, `multi_call_program_pct`, `max_batch_size`, `native_tool_calls`, `shell_exec_calls`, per-tool counts
- **Clean tool calls:** `tool_errors_by_tool`, `tool_errors_by_code`, `tool_error_rate_pct`, `after_context_errors`, `program_outcomes`, `runtime_resets`
- **Compaction:** `self_compactions_ok` (`model_blocks`), `auto_compactions_ok`, failed/cancelled compactions, `compaction_reminders_by_tier`, `compaction_violations`, `context_stats_calls`, `context_compact_calls`, `context_recall_calls` + `recalled_chars`, `context_source_calls`, `memory_commits` / `rejections` / `reminders`, and separate `summarizer_usage`
- **Per-turn breakdown:** `turns` array with exit code, steps, programs, host calls, errors, compactions, and token usage per turn
