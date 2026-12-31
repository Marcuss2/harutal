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

Harutal resolves each compaction tier as `min(ratio * W, E)` where `W` is the model's `context_window`, `O` is `max_output_tokens`, `B = 2048` is the safety buffer, and `E = max(0, W - O - B)` is the effective input budget (default ratios: `0.40` soft / `0.50` hard / `0.60` enforced / `0.80` complete):

- `W = 1,000,000, O = 128,000` → `E = 869,952` (tiers: `400k / 500k / 600k / 800k`).
- `W = 400,000, O = 65,536` → `E = 332,416` (tiers: `160k / 200k / 240k / 320k`; gives high-reasoning models room without hitting `max_output_tokens`).
- `W = 200,000, O = 65,536` → `E = 132,416` (tiers: `80k / 100k / 120k / 132,416` capped at `E`).

On a 1M context window, a single run may finish below the 40% soft reminder threshold (`400k`). To trigger compaction reliably without truncating long reasoning steps, configure the tested model in a test Harutal `config.toml`:

```toml
[providers.<id>]
# ... provider settings ...

[providers.<id>.models.<model-key>]
context_window = 400_000
max_output_tokens = 65_536
```

## Artifacts & Scoring

Each run executes the agent in an isolated temporary directory created with `mktemp -d` outside the Harutal repository (so `shell.exec` cannot inspect `grading/hidden_suite.rs`), then copies the final workspace (excluding `target/`) along with logs, hidden-test results, `clippy` output, and `scorecard.json` / `scorecard.md` into `benchmarks/<suite>/runs/<timestamp>-<model>/` (gitignored).
