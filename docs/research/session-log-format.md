# Session event-log storage format and compression

- **Date:** 2026-12-24
- **Status:** Decided (2026-12-24): keep `events.jsonl` for v1; revisit optimizations (sidebar index cache, > 32 KiB text blob spill, cold `.zst`) only if parsing/startup becomes a problem in practice ([sessions.md](../design/sessions.md))
- **Question:** If `events.jsonl` becomes a parsing or startup bottleneck, what append-only storage format (with or without compression) is fast to parse in Rust while staying readable by external tools?

---

## 1. Harutal's actual workload and bottlenecks

Before replacing a format, separate the three distinct workloads `harutal-store` faces:

1. **Single-session replay (open / resume one session).**
   - Image bytes already live out-of-line in `blobs/<sha256>` (never base64 in `events.jsonl`), and tool results are capped at 1 MiB.
   - A heavy 1M-token coding session with 500–2,000 events is typically **5–30 MiB** of JSONL (worst case ~100–200 MiB if dozens of 1 MiB tool outputs accumulate).
   - `serde_json` parses typed Rust structs at ~300–500 MB/s on a single core (~20–30 ms for 10 MiB); SIMD-accelerated **`sonic-rs`** (Apache-2.0, stable Rust since `0.3.x`) parses ~1.2×–2× faster on typed structs and untyped `Value` trees (~10–15 ms for 10 MiB).
2. **Startup sidebar scan (THE real bottleneck).**
   - [sessions.md](../design/sessions.md) currently derives sidebar metadata (`workspace`, `updated_at`, `last_message`) from each session's header and log.
   - Full-parsing 500 sessions × 10 MiB = **5 GiB** at startup takes **10–15 seconds** even with a fast parser.
   - This is an **indexing / I/O problem**, not a JSON-vs-binary problem: reading line 1 (header) + reverse-seeking the last ~64 KiB, paired with a rebuildable cache under `$XDG_CACHE_HOME/harutal/` keyed by `(file_len, mtime)`, drops 500-session startup to **< 10 ms** regardless of log format.
3. **Large inline `tool/result` / `program/output` payloads (up to 1 MiB each).**
   - Embedding 1 MiB of code/logs as JSON-escaped strings (`\n`, `\"`, `\\`) bloats file size ~15–20% and forces full deserialization of shadowed/pruned tool outputs on session open even when projection skips them and only `context.recall` or UI card expansion needs them.

---

## 2. Candidate formats compared

| Format | Append-only & `SIGKILL` crash safety | Single-session parse speed (10 MiB) | Sidebar / random access | External-tool readability | Compression behavior |
|---|---|---|---|---|---|
| **Plain `events.jsonl`** (`serde_json` / `sonic-rs`) | Good (single write + `\n`, longest valid prefix recovery) | ~10–30 ms (`sonic-rs` / `serde_json`) | $O(n)$ scan unless head+tail seek or rebuildable cache | **10/10** (`jq`, `rg`, `tail -f`, Python, editors, DuckDB `read_json_auto`) | None on hot file; cold archiving trivial (`zstd`) |
| **`events.jsonl` + out-of-line large text blobs** (`blobs/<sha256>[.zst]` for payloads > 32 KiB) | Good (write blob atomically first, then append small JSON line — same pattern as images) | **~2–5 ms** (log shrinks 5–10×; shadowed/pruned blobs stay unloaded) | Fast with head+tail seek or rebuildable cache | **9/10** (`jq` reads all events; `cat` / `zstdcat` reads referenced blob) | **Strong** where it counts (large outputs compress 5–10× with zero framing overhead) |
| **Zstd-framed `events.jsonl.zst`** (concatenated RFC 8878 frames per flush) | Good (truncated trailing frame recoverable) | Slightly *slower* on hot page-cache reads (decompress + JSON parse) | $O(n)$ sequential unless external index | **8/10** (`zstdcat \| jq`, DuckDB reads `.jsonl.zst` natively) — **breaks to 3/10** if using a custom Zstd dictionary | **Poor** per-event (~1.2–1.5× on 200–500 B events + 6–22 B frame headers); good only with batching (hurts durability) or custom dict (hurts external tools) |
| **Seekable Zstd JSONL** (`zeekstd` / `seekzstdsep`) | **Weaker** (seek table lives in a trailing skippable frame; every append rewrites the tail) | Fast random frame access once indexed; still JSON parse | Frame-level seek | **7/10** (`zstdcat` ignores seek table; random seek needs `seekzstdsep`) | Good for sealed chunks; awkward for live per-event appends |
| **SQLite WAL** (`events.db`, JSON `TEXT` `data` column) | **10/10** (ACID WAL, no partial-line truncation recovery) | ~10–30 ms full scan; **$O(\log n)$** indexed lookup (`context.recall`, sidebar, tail) | **10/10** (indexed SQL queries) | **8/10** (`sqlite3`, Python stdlib `sqlite3`, DuckDB, DB Browser) — no `grep`/`jq`/`tail -f` | SQLite `JSONB` saves only ~5–10% and becomes an opaque `BLOB` in external tools; zstd-compressed blobs also hurt readability |
| **CBOR Sequences (RFC 8742)** (`ciborium` / `minicbor`) / **MessagePack** (`rmp-serde`) | Good (self-delimiting concatenated items) | **~4–12 ms** (2–4× faster than `serde_json`, 30–50% smaller, no string escaping) | $O(n)$ scan | **3/10** (binary; requires `cbor2`/`cbor-diag`/`msgpack` CLI; no native `jq`/`grep`/editor inspection) | Moderate native compactness; same per-event zstd framing tradeoffs |
| **Arrow IPC Stream / Parquet** | Parquet: **not append-only**; Arrow IPC: batch-appendable | Very fast for homogeneous numeric tables | Columnar | **6/10** (DuckDB/Polars/PyArrow; poor for text CLI) | Good on large batches; **poor fit** for 1-row appends and polymorphic event schemas (`ContentBlock`, `ProviderItem` end up as JSON string columns anyway) |

---

## 3. Why compression on the hot append-only log rarely helps parse speed

Compression is a **disk-space optimization**, not a parsing speedup for local desktop logs:

1. **Per-event Zstd frames lose cross-event history.** Zstandard's RFC 8878 concatenated-frame format makes `events.jsonl.zst` readable by `zstdcat | jq`, but flushing one independent frame per event (needed so `SIGKILL` never loses committed events) resets the sliding window every 200–500 bytes and pays 6–22 bytes of frame header/checksum overhead per event.
2. **Trained Zstd dictionaries break external tools.** A pre-trained dictionary recovers compression ratio on small per-event frames, but `zstdcat` and DuckDB can no longer decompress the file without the matching `.dict` file.
3. **Buffered Zstd frames trade away crash durability.** Buffering 64 KiB before emitting a frame gives 5–8× compression, but a crash loses every buffered event.
4. **Decompression adds CPU cost on warm reads.** C-backed `zstd` (BSD-3-Clause, links `zstd-sys` C code) decompresses at ~1–2 GB/s, while pure-Rust `ruzstd` (MIT, decoder-only) is ~1.4×–3.5× slower; in both cases the JSON parser still has to parse the decompressed bytes afterward. On local NVMe/page cache, uncompressed JSONL + fast parsing is faster to read than compressed JSONL.
5. **Where Zstd *does* shine:** compressing **immutable whole payloads or closed/cold sessions** (one frame per >32 KiB text blob or per archived session file → 6–10× disk savings, standard `zstdcat` with no dictionary, zero live-append durability risk).

---

## 4. What peer coding harnesses do

- **Claude Code:** one append-only JSONL file per session (`~/.claude/projects/<cwd>/<session-id>.jsonl`).
- **Codex CLI:** one append-only JSONL rollout file per session (`~/.codex/sessions/YYYY/MM/DD/rollout-*.jsonl`).
- **OpenCode:** single SQLite database (`~/.local/share/opencode/opencode.db`) with `session`, `message`, and `part` tables (migrated from a loose JSON file tree).

---

## 5. Recommendations

### Option A (Recommended for v1): Keep `events.jsonl`, fix the two real bottlenecks

Keep `events.jsonl` as the authoritative append-only log so external tools (`jq`, `rg`, `tail -f`, DuckDB, editors, and Harutal's behavioral tests) work with zero friction, and add three targeted improvements inside `harutal-store`:

1. **Fast parser behind `harutal-store`:** start with `serde_json` (already in `Cargo.toml`); swap in **`sonic-rs`** (Apache-2.0, stable Rust, immutable `&[u8]` input) inside `harutal-store` if profiling on real 1M-token sessions shows JSON parsing taking > 30 ms.
2. **Fast sidebar startup:** read line 1 (header) + reverse-seek the tail of `events.jsonl`, backed by a rebuildable metadata cache in `$XDG_CACHE_HOME/harutal/sessions-index.json` keyed by `(size, mtime)` (same pattern as `models.json`).
3. **Optional out-of-line text blobs + cold session archiving (v1 or post-v1):**
   - Spill large text payloads (> 32 KiB in `tool/result` or `program/output`) to content-addressed `blobs/<sha256>.txt` (or `.txt.zst`, readable with `cat`/`zstdcat`), storing a short preview + `{ blob_sha256, bytes, lines }` reference in `events.jsonl` — identical to how image blobs already work. This keeps `events.jsonl` small (~1–3 MiB even on long sessions), avoids loading shadowed/pruned 1 MiB tool outputs on open (load lazily on `context.recall` or UI expand), and cuts replay time to **< 5 ms**.
   - Optionally compress inactive/old sessions as whole-file `events.jsonl.zst` (6–10× smaller on disk; readable with `zstdcat | jq` and DuckDB; unpacked to `events.jsonl` if resumed).

### Option B (Strong alternative if SQL querying & built-in ACID outweigh `jq`/`grep`): Per-session SQLite WAL (`events.db`)

Store each session in a SQLite WAL database with typed envelope columns (`seq INTEGER PRIMARY KEY`, `ts TEXT`, `type TEXT`, `turn_id TEXT`, `step_id TEXT`, `block_id TEXT`) and a plain JSON `TEXT` `data` column (avoiding `JSONB` blobs so `sqlite3` / DB Browser / Python `sqlite3` / DuckDB inspect payloads as readable JSON).
- **Pros:** ACID `SIGKILL` safety with no partial-line truncation parser, instant $O(\log n)$ lookups for `context.recall` and sidebar queries, built-in concurrent reader + single-writer semantics.
- **Cons for Harutal v1:** loses `grep`/`jq`/`tail -f`; `rusqlite` pulls bundled C SQLite (which ADR 0012 explicitly avoided in favor of pure-Rust `turso`), while pulling pre-1.0 `turso 0.8.4` into Milestone 1 drags `aegis`/`simsimd`/`bindgen`/`clang-sys` into `harutal-store` before v1 ships (ADR 0012/0017 deferred Turso to post-v1).

### Formats ruled out
- **CBOR Sequences / MessagePack:** faster raw parse (~2–4×), but poor external-tool readability for a ~15 ms gain on a 10 MiB session.
- **Parquet / Arrow IPC:** wrong fit for 1-event-at-a-time appends and polymorphic event payloads.
- **Per-event Zstd frames / Seekable Zstd on the hot file:** hurts either compression ratio, external readability (custom dict), or append-only crash safety (rewriting trailing seek table).

---

## 6. Open questions

1. Keep `events.jsonl` with Option A (rebuildable sidebar index cache + optional > 32 KiB out-of-line text blobs and/or cold `.jsonl.zst` archiving), or switch sessions to SQLite/Turso WAL (Option B)?
2. If choosing Option A, should > 32 KiB tool-result blob spilling go into v1 Milestone 1 (`harutal-store`) now, or stay deferred until dogfooding profiles real session sizes?

---

## 7. Sources (accessed 2026-12-24)

- [`sonic-rs` (CloudWeGo) — crates.io / GitHub](https://github.com/cloudwego/sonic-rs) — Apache-2.0, stable Rust SIMD JSON parser benchmarks vs `serde_json` / `simd-json`.
- [RFC 8878 — Zstandard Compression and the `application/zstd` Media Type](https://www.rfc-editor.org/rfc/rfc8878) — concatenated frames and skippable frames.
- [Zstandard Seekable Format (`contrib/seekable_format`)](https://github.com/facebook/zstd/blob/dev/contrib/seekable_format/zstd_seekable_format.md) — skippable tail seek table design.
- [`zstd` crate](https://crates.io/crates/zstd) (BSD-3-Clause, C bindings) and [`ruzstd` crate](https://crates.io/crates/ruzstd) (MIT, pure-Rust decoder).
- [RFC 8742 — Concise Binary Object Representation (CBOR) Sequences](https://www.rfc-editor.org/rfc/rfc8742) and [`rust_serialization_benchmark`](https://github.com/djkoloski/rust_serialization_benchmark).
- [SQLite WAL mode](https://www.sqlite.org/wal.html) and [SQLite JSONB documentation](https://www.sqlite.org/jsonb.html).
- [ADR 0012](../adr/0012-memory-storage-engine.md) — Harutal's pure-Rust Turso decision and C SQLite tradeoff.
