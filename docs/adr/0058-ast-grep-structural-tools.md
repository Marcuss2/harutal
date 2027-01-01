# ADR 0058: Thin `tools.ast.{search,replace}` structural tools via `ast-grep`

- **Status:** Accepted
- **Date:** 2027-01-01
- **Amends:** [ADR 0017](0017-v1-bootstrap-scope.md) (adds optional structural AST host tools), [ADR 0054](0054-readonly-git-tools-and-fs-read-grep-ergonomics.md) (extends native inspection/edit surface)

## Context

We want to evaluate empirically whether Tree-sitter AST search and rewrite tools (`ast-grep`) improve pass rate, token efficiency, and tool cleanliness over `fs.grep` + `fs.edit` — both on multi-file structural refactors and on long-horizon coding benchmarks (`lsm-wal`).

Embedding `ast-grep-core` and `ast-grep-language` directly pulls roughly two dozen `tree-sitter-*` C/C++ grammar crates, increases clean build time and binary size, and requires reviewing every transitive grammar license before knowing whether the tool earns its prompt-token and complexity cost.

## Decision

1. **Backend-agnostic `tools.ast.*` SDK contract.** Add typed domain contracts in `crates/harutal-core/src/tools/ast.rs` for two host tools:
   - `tools.ast.search(pattern, lang?, path?, paths?, glob?, strictness?, selector?, limit?) -> AstSearchOutput` (read-only).
   - `tools.ast.replace(pattern, rewrite, lang?, path?, paths?, glob?, strictness?, selector?, dry_run?, limit?) -> AstReplaceOutput` (read-only when `dry_run=True`, mutating write when `dry_run=False`).
   Because the Python SDK and event-log types are independent of the engine, an embedded `ast-grep-core` backend can later replace the subprocess backend without changing the model-facing API.
2. **Thin `ast-grep` CLI backend first.** Execute the external `ast-grep` binary (or `sg` only when `sg --version` identifies itself as `ast-grep`, never Linux shadow-utils `/usr/bin/sg`) with `--json=stream`, `--color=never`, `--pattern=<val>` / `--rewrite=<val>` (preventing leading-hyphen flag injection), and `--` before all path arguments. Never pass `--follow` or `--interactive`. Kill the process group immediately on Stop or timeout (`30 s`), cap stdout (`8 MiB`) and stderr (`64 KiB`), treat `exit == 1` with empty stderr as zero matches, and convert 0-based `ast-grep` line/column numbers to 1-based positions matching `fs.grep` and `fs.read`.
3. **Two-phase `ast.replace`.** Always run a non-mutating `--json=stream` pass first to compute exact `before`/`after` previews, `files_changed`, `replacements`, and `truncated`. Only when `dry_run` is `false`, `replacements > 0`, and cancellation has not fired does a second `--update-all --color=never` pass apply edits.
4. **Opt-out auto-detection & A/B flags.** Add `agent.ast_tools_enabled: bool` (default `true`) plus `--ast` / `--no-ast` overrides on `harutal-cli` (and `benchmarks/lsm-wal/run.sh`). Advertise `tools.ast.*` and mention it in the system prompt **only** when `agent.ast_tools_enabled` is `true` and an `ast-grep` binary is found on `PATH`.
5. **Policy, confinement, and redaction.** Every target path passes through `PolicyEngine::resolve_confined_path`. `ast.search` and `ast.replace(dry_run=True)` check `PathAccess::Read`; mutating `ast.replace` checks `PathAccess::Write` (denied in `read-only`, allowed inside workspace in `workspace-write`/`danger-full-access`). Protected credential files and escapes are denied in all modes. Patterns, rewrites, matched snippets, metavariables, and `before`/`after` previews are redacted through `SecretRedactor` in both live events and session exports.

## Consequences

- Zero new Cargo dependencies or license exceptions are required to run controlled A/B evaluations.
- On machines without `ast-grep` installed, the toolset stays absent and adds zero prompt tokens.
- If A/B benchmarks justify the complexity, the executor can swap to embedded `ast-grep-core` behind the exact same `HostToolCall` / `HostToolOutput` contract.
