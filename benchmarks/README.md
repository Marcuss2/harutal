# Harutal Long-Horizon Benchmarks

This directory contains self-contained, zero-Docker, zero-external-dependency Rust benchmarks designed for **single-session, long-horizon coding-agent runs** (`--no-rlm` only) rather than short single-file puzzles.

Unlike saturated algorithmic benchmarks, these tasks chain multiple evolving turns in a single `harutal-cli --no-rlm --session <UUID>` session so you can evaluate three core harness metrics:

- **Tool count & batching:** outer `run_code` calls, host tool calls per program (`avg_host_calls_per_program`, `multi_call_program_pct`, `max_batch_size`), native `fs.*` / `git.*` usage vs `shell.exec`, and total steps.
- **Clean tool calls:** per-tool and per-code error rates, `after_context` errors, Monty `program/end` outcomes, and `runtime/reset` counts.
- **Compaction & long-horizon retention:** `self_compactions_ok` (`model_blocks`) vs `auto_compactions_ok`, `compaction/reminder` tiers, `compaction/violation`, `context.stats` / `context.compact` / `context.recall` (including recalled chars) / `context.source`, `memory.session` commits/rejections/reminders, separate `compaction/summarizer` token usage, and whether Turn 1 invariants survive later turns without being repeated in `AGENTS.md` or Turns 2–5.

## Suites

| Suite | Language / Deps | Turns | Focus |
|---|---|---|---|
| [lsm-wal](lsm-wal/README.md) | Pure Rust `std` (`edition = "2024"`, zero external crates) | 5 | Crash-safe WAL + leveled compaction + MVCC snapshots + concurrent differential testing |

## Forcing Compaction

Harutal computes the effective input budget as `E = max(0, W - O - B)` where `W` is the model's `context_window`, `O` is `output_limit_tokens`, and `B = 2048` is the safety buffer:

- `W = 1,000,000, O = 128,000` → `E = 869,952` (40% ≈ `348k`, 50% ≈ `435k`, 60% ≈ `522k`, 80% ≈ `696k`).
- `W = 200,000, O = 32,768` → `E = 165,184` (40% ≈ `66k`, 50% ≈ `83k`, 60% ≈ `99k`, 80% ≈ `132k`).

On a 1M context window, a single run may finish below the 40% soft reminder threshold (~`348k`). To guarantee **2–3 real compaction cycles** per run, configure the tested model in a test Harutal `config.toml`:

```toml
[providers.<id>]
# ... provider settings ...

[providers.<id>.models.<model-key>]
context_window = 200_000
output_limit_tokens = 32_768
```

## Artifacts & Scoring

Each run executes the agent in an isolated temporary directory created with `mktemp -d` outside the Harutal repository (so `shell.exec` cannot inspect `grading/hidden_suite.rs`), then copies the final workspace (excluding `target/`) along with logs, hidden-test results, `clippy` output, and `scorecard.json` / `scorecard.md` into `benchmarks/<suite>/runs/<timestamp>-<model>/` (gitignored).
