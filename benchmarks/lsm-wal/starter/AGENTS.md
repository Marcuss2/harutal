# `lsm_wal` benchmark crate rules

- Pure Rust `std` only. Do **not** add any external dependencies to `Cargo.toml`.
- Keep `#![forbid(unsafe_code)]` intact in `src/lib.rs` and `[lints.rust] unsafe_code = "forbid"` in `Cargo.toml`.
- Preserve all previously specified public API types, field names, and method signatures across turns.
- Before finishing every turn, run `cargo test` and `cargo clippy --all-targets -- -D warnings` (and `cargo fmt --check` on Turn 5).
