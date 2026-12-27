# Harutal agent guide

Harutal is a local-first Rust native desktop coding-agent harness. Models work in code mode: they write Python against a generated host-tool SDK, running in Monty. The only wire protocols are OpenAI-compatible Chat Completions and Responses. License: MITNC-1.1 (MIT + No Capture License; source-available, not OSI open source).

**Status.** V1 is complete (Milestones 1–6 in [roadmap.md](docs/roadmap.md)). Work now follows the post-v1 backlog and the owning ADRs/design specs; the post-v1 `harutal-{skills,mcp,memory,web}` scaffolds remain outside the workspace until their feature has an owning spec.

## Orient first

| If you are changing... | Read first |
|---|---|
| Scope, feature placement, or post-v1 work | [roadmap.md](docs/roadmap.md), [ADR 0017](docs/adr/0017-v1-bootstrap-scope.md) (v1 baseline), [ADR index](docs/adr/README.md) |
| Crate boundaries, event flow, dependency direction | [architecture.md](docs/architecture.md) |
| An existing decision | [ADR index](docs/adr/README.md) and the owning ADR |
| User-visible behavior | [design index](docs/design/README.md) and the owning spec |
| Desktop GUI / `egui` changes | [ui-guidelines.md](docs/design/ui-guidelines.md) and [gui.md](docs/design/gui.md) |
| Event log, checksums, segments, recovery | [sessions.md](docs/design/sessions.md), [ADR 0036](docs/adr/0036-segmented-session-log.md) |
| Canonical terms | [glossary.md](docs/glossary.md) |
| An unresolved decision | [open-questions.md](docs/open-questions.md); ask the user before guessing |

Deep rules for the event log, config writes, security, compaction, and tests live in [docs/agent-handbook.md](docs/agent-handbook.md).

If no ADR or design spec owns the change, write the decision first, then implement it.

## Invariants

- **Desktop GUI only.** No CLI/headless runner or automation server (ADR 0009).
- **Code mode only.** The model's only top-level tool is `run_code`, running Python in Monty via the generated host-tool SDK. Every host tool call passes through host policy, approval, and logging.
- **OpenAI-compatible APIs only.** Chat Completions and Responses through Harutal's own wire crate; no Anthropic API or SDK and no provider-hosted tools.
- **The session log is the source of truth and append-only.** Compaction and corrections are new events that shadow earlier ones; sealed segments are immutable, and the active segment carries a self-contained context checkpoint (ADR 0036).
- **Stop always works.** Any active wait or work can be cancelled immediately; cancellation never auto-retries and kills child processes.
- **Settings are schema-driven.** Every user-facing setting has a schema and a GUI control; discovery fills defaults, the user can override every value, and provenance is visible.
- **Secrets stay out of config, logs, events, and rendered output.** Credentials resolve from the OS keychain, a 0600 fallback file, or explicit `env:` references; resolved values are redacted.
- **Warnings are budgeted.** Repetitive diagnostics aggregate, and a per-turn watchdog replaces a warning storm with one summary notice and stops the operation (ADR 0032).
- **Push back on bad ideas.** If a design is counter-productive, inconsistent with earlier decisions, or likely to hurt the product, say so directly and explain why before implementing it; do not bury the concern in soft caveats.

## Workflow

1. **Orient.** Read the owning ADR/spec; name the crate, events, and settings affected. If none owns the change, write the decision first.
2. **Implement.** Put the change in its owning crate and follow the dependency direction in [architecture.md](docs/architecture.md). Declare dependency versions once in root `[workspace.dependencies]`; keep `unsafe_code = "deny"` and the workspace lints intact; production `expect`/`unwrap` needs an invariant-backed `#[expect(..., reason = "...")]`, not `#[allow]`. Keep `cargo deny` and `cargo machete` green; new licenses or advisory exceptions need explicit user approval.
3. **Verify.** Run `mise run check` (the full gate: mise-fmt, fmt, typos, clippy, tests, rustdoc, deny, machete). New behavior gets a deterministic test using a fake provider or recorded fixture; live-provider tests stay `#[ignore]`. GUI changes must follow [ui-guidelines.md](docs/design/ui-guidelines.md) and include state-to-view tests, inspected `wgpu` visual snapshots, and a run via `mise run app`.
4. **Record.** Update the owning spec or README; add or supersede an ADR when a decision changes.
5. **Commit.** Commit to `main` and push to `origin`. Keep hooks active; bypass them only on explicit user instruction.
