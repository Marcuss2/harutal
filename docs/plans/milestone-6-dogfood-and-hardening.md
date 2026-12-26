# Milestone 6 — Dogfooding and v1 Hardening

- **Goal:** Use Harutal itself to work on the Harutal repository, fix every real-world rough edge uncovered, audit security/reliability/dependencies, and sign off on v1 exit criteria ([roadmap.md](../roadmap.md#L65-L73)). Follow the shared rules and Single Semantic Owner Map in [docs/plans/README.md](README.md).
- **Crates:** All 7 v1 crates (`harutal-core`, `harutal-config`, `harutal-store`, `harutal-llm`, `harutal-runtime`, `harutal-agent`, `harutal-app`).
- **Prerequisites:** Milestone 5 merged & green. Live findings are tracked in [dogfood-findings.md](dogfood-findings.md).

---

## Wave 1 — Parallel Hardening Audits (Parallel · 4 Subagents)

Run four independent specialist subagents across disjoint audit axes; each files concrete reproducer tests and a prioritized fix list before Wave 2 patches them.

### Subagent M6-W1A: Security, Credential & Policy Penetration Audit
- **Scope:** Read-only audit + new adversarial regression tests in `crates/harutal-agent/tests/security_hardening.rs` and `crates/harutal-config/tests/credential_hardening.rs`.
- **Verify:**
  - Secret redaction canaries across provider HTTP errors, `shell.exec` stdout/stderr, `fs.read` output, `context.recall` output, diagnostics, and tracing logs.
  - Credential fallback file `0600`-at-open (`O_CREAT|O_EXCL`), symlink/broad-permission refusal, latest-write-wins precedence, stale cleanup failure reporting, and file-tool access denial to `credentials.toml` in all 3 modes (including `danger-full-access`).
  - Path containment against nested symlinks, dangling symlinks, `..` traversal, `.git` write protection across all modes, and exact-call `shell.exec` session grant isolation (changed command/args/cwd re-prompts; cleared on mode change/session end; `/bin/bash --noprofile --norc` verified not sourcing `~/.bashrc`/`~/.profile`).
  - Image safety: malformed headers, polyglot/SVG/GIF disguised as `.png`, > 40M pixel decompression bomb rejected cleanly before allocation, zero base64 in `events.jsonl`, zero image bytes reaching Monty.

### Subagent M6-W1B: Long-Session Compaction & Stateful Responses Stress Audit
- **Scope:** New stress tests in `crates/harutal-agent/tests/compaction_stress.rs`.
- **Verify:**
  - Simulated ~700-block (live dogfood session reached 723 blocks / 14.7 MB, see [dogfood-findings.md](dogfood-findings.md)), multi-turn, image-heavy coding session crossing every tier (`0.40` → `0.50` → `0.60` Option A violation + recovery → `0.80` complete compaction → multiple summary merges → `from == "b0"` head absorption + `AGENTS.md` edit/refresh → idle Full compaction).
  - Verify monotonic memory/token bounds, strict mock-server HTTP 200 on every single request (both Chat Completions and Stateful/Stateless Responses), zero orphaned user messages, zero silent summary loss when compacting after a leading summary, and exact replay parity after close & reopen.
  - Measure `events.jsonl` replay latency & sidebar scan time on a ~700-block session (to check empirically whether any optimization from [session-log-format.md](../research/session-log-format.md) is actually needed).

### Subagent M6-W1C: Fault Injection, Stop Latency & Crash Recovery Audit
- **Scope:** New fault-injection tests in `crates/harutal-agent/tests/fault_injection.rs`.
- **Verify:**
  - Controlled-clock/gate Stop latency tests across all 7 active wait states (streaming, retry backoff, Monty infinite loop, nested `shell.exec` spawning grandchild background process, approval wait, complete compaction summarization, `GET /models` discovery) — confirm prompt unblock and zero leaked child processes (`ps`/`pgid` check).
  - Real `SIGKILL` tests across every write boundary (`tool/call`, `tool/result`, mid-compaction, mid-JSONL-line truncated write) followed by writer restart + repeated opens (idempotence) + strict mock server next-turn acceptance.

### Subagent M6-W1D: Dependency, License, Scope & Hygiene Audit
- **Scope:** Audit `Cargo.toml`, `Cargo.lock`, `deny.toml`, `.github/workflows/ci.yml`, and crate `src/` trees.
- **Verify:**
  - `cargo deny --all-features check` passes with zero warnings/errors.
  - Zero Anthropic crates/endpoints, zero third-party OpenAI wire SDKs, zero bundled model catalogs.
  - Zero references from the 7 v1 crates into post-v1 scaffolds (`harutal-skills`, `harutal-mcp`, `harutal-memory`, `harutal-web`) and zero dead post-v1 features in v1 code paths.
  - Verify `harutal-core` has zero internal crate deps and `harutal-llm` leaks no `reqwest`/`serde_json` wire types in its public API.

---

## Wave 2 — Bug Fixes & Real Dogfooding Session (Serial + Targeted Parallel Fixes)

1. **Fix Wave:** Partition any defects discovered in Wave 1 by crate (`core`/`store`/`config`/`llm`/`runtime`/`agent`/`app`) and dispatch parallel fix subagents with regression tests for each issue.
2. **Real Dogfood Run (User + Live Provider in the GUI):**
   - Launch `harutal-app` against `/home/vrbkam/Projects/harutal`.
   - Execute a real coding task end-to-end:
     - Configure a real OpenAI-compatible provider (test both stateless and stateful Responses, plus Chat Completions).
     - Attach a real UI screenshot (PNG) and verify the model inspects it accurately.
     - Have Harutal search the repo (`fs.glob`/`fs.grep` verifying `target/` and `.git/` are skipped while `.github/` is visible), edit a Rust source file (`fs.edit`), approve and run `cargo test` (`shell.exec`), observe and fix a failure, and complete the task within budget using `context.compact` / `context.recall`.
     - Trigger Stop mid-run, restart Harutal, reopen the session, and verify replay matches the live transcript.
   - Fix any prompt/rubric/UX/text-selection/compaction friction observed during dogfooding (updating specs/ADRs if any behavior changes).

---

## Wave 3 — Final v1 Release Gate

Confirm every v1 exit criterion ([ADR 0017](../adr/0017-v1-bootstrap-scope.md), [roadmap.md](../roadmap.md#L73)):
- [x] All behavioral test cases **A1–A9, B1–B5, C1–C6, D1–D5, E1–E5** pass with zero deferred cases.
  - Verified at `e609534`: `behavioral_ab`, `behavioral_cd`, `behavioral_e`, `behavioral_missing_ab`, `behavioral_missing_ce` suites all pass; M4 independent review closed with no blockers.
- [x] All Wave 1 security, stress, fault-injection, and dependency checks pass.
  - Verified at `e609534`: `security_hardening`, `compaction_stress`, `fault_injection`, and `credential_hardening` pass; `cargo deny --all-features check` and `cargo machete` green; M6 independent review verdict PASS.
- [x] Real dogfooding run succeeded on Harutal itself (edit + `cargo test` + screenshot + compaction + Stop + restart replay).
  - Verified live in session `01a2b21e-0849-74d4-8440-6345eb9cf774` (1,125 blocks, 16k events): Rust edits via `fs.edit`, `cargo test` via `shell.exec` with failure/fix iterations, 4 attached screenshots inspected by the model, 4 model-block compactions (soft → hard → enforced reminders, one audit-only `compaction/violation` followed by a committed compaction), 2 cancelled turns (Stop), and restart replay across `app_restart` resets. Findings and their fixes are tracked in [dogfood-findings.md](dogfood-findings.md).
- [x] Full CI gate green (verified at `e609534` via `mise run check`, all 8 checks exit 0):
  ```bash
  cargo fmt --all --check
  cargo clippy --workspace --all-targets -- -D warnings
  cargo test --workspace
  cargo deny --all-features check
  ```
- [x] Commit final hardening & dogfood fixes to `main` and push to `origin` (all session fixes committed and pushed through ADR 0035).
