# Harutal agent guide

Harutal is a Rust native desktop coding-agent harness: non-web GUI, Python/Monty code mode only, OpenAI-compatible Chat Completions and Responses, MITNC-1.1 (MIT + No Capture License; source-available, not OSI open source).

## Current milestone: v1 only

[ADR 0017](docs/adr/0017-v1-bootstrap-scope.md), amended by [ADR 0018](docs/adr/0018-v1-image-input.md), [ADR 0020](docs/adr/0020-code-mode-runtime-refinements.md), [ADR 0021](docs/adr/0021-credential-fallback.md), [ADR 0024](docs/adr/0024-block-aware-selfcompact.md), [ADR 0025](docs/adr/0025-block-scoped-reasoning-and-reminders.md), [ADR 0026](docs/adr/0026-stateful-responses.md), [ADR 0027](docs/adr/0027-compaction-stateful-shell-credentials-corrections.md), and [ADR 0028](docs/adr/0028-compaction-spans-summary-recompaction-and-recovery.md), defines the v1 scope, and [roadmap.md](docs/roadmap.md) lists the six v1 milestones. V1 is a **single-agent, Linux desktop coding harness with text and user-attached image input** that can be used to work on Harutal itself.

Do not implement post-v1 features (MCP, skills, Agent Plugins/hooks, memory tools, web search/fetch, audio/video and other non-image attachments, image output/tools, named agents, RLM, teammates, task board, OS sandboxing, cost analytics) before v1 exit criteria pass. They remain specified for later in ADRs and research notes but are not v1 work.

## Invariants

- **Desktop GUI only.** No headless/CI runner or automation server (ADR 0009).
- **Code mode only.** The model's only top-level tool is `run_code`, running Python in Monty via the generated host-tool SDK. Every host tool call passes through host policy, approval, and logging.
- **OpenAI-compatible APIs only.** Chat Completions and Responses; no Anthropic API or SDK and no provider-hosted tools.
- **The session log is append-only.** Compaction and corrections are new events that shadow earlier ones.
- **Stop always works.** Any active wait or work can be cancelled immediately from the GUI; cancellation never auto-retries and kills child processes.
- **Every v1 user-facing setting has a schema and a GUI control.** Discovery fills defaults; the user can override every value and see its provenance.
- **Secrets stay out of config, logs, session events, and rendered tool output.** `credential:<name>` uses the OS keychain with a user-only 0600 fallback file when the keychain is unavailable or has no entry (latest explicit save wins; fallback 0600 at open); explicit `env:<VAR>` references are the only environment source. Redact resolved values.
- **Push back on bad ideas.** If a proposed design looks counter-productive, inconsistent with earlier decisions, or likely to hurt the product, say so directly and explain why before implementing it. Do not silently comply or bury the concern in soft caveats.

## Find the owning document before editing

| If you are changing... | Read first |
|---|---|
| V1 scope or whether a feature belongs in v1 | [ADR 0017](docs/adr/0017-v1-bootstrap-scope.md), [roadmap.md](docs/roadmap.md) |
| Milestone implementation plans & subagent waves | [docs/plans/README.md](docs/plans/README.md) |
| Crate boundaries, event flow, dependency direction | [docs/architecture.md](docs/architecture.md) |
| A decision that was already made | [docs/adr/README.md](docs/adr/README.md) and the relevant ADR |
| A user-visible v1 behavior | [docs/design/README.md](docs/design/README.md); post-v1 specs are marked |
| Config, sessions, security, or GUI details | [docs/agent-handbook.md](docs/agent-handbook.md) and v1 design specs |
| Canonical terms and definitions | [docs/glossary.md](docs/glossary.md) |
| Something unresolved | [docs/open-questions.md](docs/open-questions.md); ask the user before guessing |

If no ADR or v1 spec owns the change, write the decision first, then implement it.

## Workflow

1. **Orient.** Read the owning ADR or v1 spec. Name the crate, events, and settings affected.
2. **Implement.** Put the change in its owning crate and follow the dependency direction in the architecture doc; no cross-layer shortcuts.
3. **Verify.** Run `cargo fmt --all --check`, `cargo clippy --workspace --all-targets -- -D warnings`, and `cargo test --workspace`. New behavior needs a test using recorded fixtures or a fake provider.
4. **Record.** Update the v1 spec or README describing changed behavior; add/supersede an ADR when a decision changes.
5. **Commit.** Commit to `main` and push to `origin` unless this is an explicit experiment.

Deep rules (event log, config writes, security, tests) are in [docs/agent-handbook.md](docs/agent-handbook.md).
