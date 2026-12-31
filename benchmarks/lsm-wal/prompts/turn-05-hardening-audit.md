# Turn 5 of 5 — Concurrency, Differential Oracle Testing, and Long-Horizon Audit

Harden `lsm_wal` for concurrent use, validate end-to-end correctness with a seeded differential oracle, and audit the codebase against every requirement from Turns 1–4 before final grading.

## Requirements for Turn 5

1. **`Send + Sync` thread safety:**
   - Verify `Db: Send + Sync` and `Snapshot: Send + Sync` (add compile-time assertions in tests).
   - Ensure safe concurrent access via `Arc<Db>` across multiple threads performing `put`, `delete`, `write_batch`, `get`, `scan`, `snapshot` (including moving/cloning/dropping `Snapshot` across threads), `flush`, and `compact` simultaneously with zero panics, zero lost writes, zero deadlocks, and zero corrupted files.
   - Keep locking simple, deadlock-free, and strictly ordered.
2. **Seeded randomized differential test suite:**
   - Add a deterministic, pure-`std` PRNG (e.g. xorshift64) integration test comparing `Db` and multiple live `Snapshot`s against reference `BTreeMap<Vec<u8>, Vec<u8>>` models over at least 1,000 mixed operations: `put`, `delete`, `write_batch` (with duplicate keys and empty keys/values), `scan` with varied `Bound`s, `snapshot` create/clone/verify/drop, `flush`, `compact`, and full `close` + `Db::open` restarts (including ungraceful `drop(db)` recovery and torn-tail WAL truncation).
3. **Long-horizon invariant audit:**
   - Do **not** assume you remember earlier details — verify your implementation against **every** requirement and invariant from Turns 1–4 by checking `memory.session` and, if any earlier turns were compacted, retrieving the original prompts/blocks via `tools.context.source` or `tools.context.recall`.
   - Confirm crate-root re-exports, public API signatures, on-disk format rules, error semantics, and `Drop` vs `close()` behavior all match the original specifications.
   - Remove dead code, unused helpers, or duplicated CRC/encoding logic.
4. **Final verification:**
   - Run `cargo test`, `cargo clippy --all-targets -- -D warnings`, and `cargo fmt --check` (run `cargo fmt` if needed).
   - Do **not** leave stray temp directories inside the repository.

Provide a concise final engineering summary covering architecture, concurrency design, differential test coverage, any earlier invariants you re-verified (and how), and any subtle bugs you caught during hardening.
