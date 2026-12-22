# Harutal agent guide

Harutal is a Rust desktop AI agent harness: native non-web GUI, code mode only, OpenAI-compatible Chat Completions and Responses, MITNC-1.0 (Anthropic excluded).

## Invariants

These hold in every branch; the reasoning is in [docs/vision.md](docs/vision.md).

- **Desktop GUI only.** Headless and CI use belongs to `pi`; do not add a CLI runner, server mode, or automation endpoint.
- **Code mode only.** The model runs Python through the generated tool API in Monty. Every host or MCP tool call passes through the same policy, approval, and session log.
- **OpenAI-compatible APIs only.** Chat Completions and Responses. No Anthropic API or SDK.
- **The session log is append-only.** Compaction, pruning, and edits are new events that shadow earlier ones.
- **Stop always works.** Any active work can be interrupted from the GUI; cancellation covers retry waits, streams, programs, tools, approvals, compaction, authoring, and network waits, and is covered by tests.
- **Every user-facing setting has a schema and a GUI control.** Discovery fills defaults; the user can override every value and see its provenance.
- **Secrets stay out of config, logs, session events, and rendered tool output.** Use credential references and redact resolved values.

## Find the owning document before editing

| If you are changing... | Read first |
|---|---|
| Crate boundaries, event flow, dependency direction | [docs/architecture.md](docs/architecture.md) |
| A decision that was already made | [docs/adr/README.md](docs/adr/README.md) and the relevant ADR |
| A user-visible behavior | The matching spec in [docs/design/README.md](docs/design/README.md) |
| Config, skills, sessions, security, or GUI details | [docs/agent-handbook.md](docs/agent-handbook.md) |
| Something unresolved | [docs/open-questions.md](docs/open-questions.md); ask the user before guessing |

If no ADR or spec owns the change, write the decision first, then implement it.

## Workflow

1. **Orient.** Read the owning ADR/spec. Done when you can name the crate, the event(s), and the setting(s) affected.
2. **Implement.** Put the change in its owning crate and follow the dependency direction in the architecture doc. Done when the change has no cross-layer shortcut.
3. **Verify.** Run `cargo fmt --all --check`, `cargo clippy --workspace --all-targets -- -D warnings`, and `cargo test --workspace`. Done when all three pass and new behavior has a test.
4. **Record.** Update the spec or README that describes changed behavior; add or supersede an ADR when a decision changes. Done when docs and code agree.
5. **Commit.** Commit to `main` and push to `origin` unless this is an explicit experiment.

## Deep rules

Security, event-log, config-write, dependency, and test conventions live in [docs/agent-handbook.md](docs/agent-handbook.md). Read it before touching those areas.
