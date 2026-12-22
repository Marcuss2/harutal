# Harutal

Harutal is a local-first desktop AI agent harness written in Rust. It runs agents that work primarily by **writing and executing code** (Python or JavaScript) against a host-provided tool API, rather than by emitting one native tool call at a time.

> **Status: research and scaffolding.** There is no runnable harness yet. The research notes under [`docs/research`](docs/research/README.md) and the decisions under [`docs/adr`](docs/adr/README.md) are being written before implementation starts.

## Scope

### In scope

- **Native desktop GUI** — no Electron, no WebView, no browser-based UI. The GUI is the primary way people use Harutal.
- **Code mode only** — the model's execution surface is a code runtime with generated bindings for host tools and MCP tools. There is no separate native JSON tool-calling mode.
- **OpenAI-compatible APIs only** — Chat Completions and Responses. No Anthropic API.
- **Skills** — `.agents`-compatible skills, plus a user home at `~/.harutal` that holds configuration and user-level assets. `AGENTS.md` provides workspace instructions.
- **MCP servers** — configured in the GUI or config, projected into the code-mode API.
- **Named agents** — each agent is a named combination of a model, prompt, tools, skills, and limits.
- **Recursive delegation and teammates** — RLM-style recursive subcalls, named teammates that can message one another, and a shared task board.
- **Agent-driven compaction** — the model decides which parts of the context are no longer relevant when reminded, with an append-only session log and deterministic projections.
- **Full user control** — every variable is visible and editable in the GUI, including model discovery and overrides for reasoning levels, image/video capability, context size, and other metadata that providers do not expose reliably.
- **Local-first state** — sessions, configuration, skills, and caches live on disk and can be inspected, backed up, and versioned.

### Explicitly out of scope

- **Headless / CI mode** — dropped. [`pi`](https://github.com/badlogic/pi-mono) already serves that use case well; Harutal is a GUI application.
- **Web-based GUI** — no Electron, Tauri/WebView, or browser UI.
- **Anthropic API** — not supported, consistent with the project license.
- **Native JSON tool-calling mode** — code mode is the only tool-execution mode.

## Design principles

1. **The session log is the source of truth.** Turns, messages, tool calls, program runs, compactions, and model selections are durable events. The UI and model history are projections of that log.
2. **One execution surface.** Host tools and MCP tools are exposed as functions inside the code runtime. Every call still passes through the same policy, approval, logging, and result pipeline.
3. **The user owns the configuration.** Auto-discovery fills in defaults, but every value can be overridden in the GUI, with provenance visible (built-in, discovered, or user override).
4. **Safe by default, explicit when not.** Workspace-scoped access and sandboxed execution are the default; broader access is a deliberate, auditable choice.
5. **Context is a budget.** Skills load on demand, MCP tools are described compactly, and compaction is an explicit, logged operation rather than silent truncation.
6. **Boringly inspectable.** Plain files (TOML, Markdown, JSONL) where possible; no opaque database that users cannot inspect or migrate.

## Repository layout

```text
.
├── Cargo.toml                 Rust workspace (edition 2024)
├── crates/
│   ├── harutal-core/          Domain vocabulary, IDs, events, errors
│   ├── harutal-config/        Config schema, precedence, migrations, GUI-safe writes
│   ├── harutal-skills/        .agents skills, AGENTS.md discovery and validation
│   ├── harutal-llm/           OpenAI Chat Completions / Responses, model discovery
│   ├── harutal-runtime/       Code-mode runtimes, bindings, limits, sandbox policy
│   ├── harutal-mcp/           MCP client lifecycle and code-mode projection
│   ├── harutal-memory/        Built-in local-first memory server (SQLite/FTS5)
│   ├── harutal-agent/         Agent loop, named agents, RLM, teammates, compaction
│   ├── harutal-store/         Append-only session log, projections, search
│   └── harutal-app/           Desktop GUI shell (framework decision pending)
├── docs/
│   ├── research/              Source-cited research notes
│   ├── adr/                   Architecture Decision Records
│   ├── design/                Concrete specs: config, sessions, tools, GUI, security
│   ├── vision.md              Product vision and vocabulary
│   ├── architecture.md        System architecture
│   ├── agent-handbook.md      Deep rules for agents (security, events, config, tests)
│   ├── roadmap.md             Implementation phases
│   └── open-questions.md      Decisions still needed from the user
├── examples/                  Example config, agents, MCP, skills, and AGENTS.md
```

## Documentation map

- [Vision and vocabulary](docs/vision.md)
- [Architecture](docs/architecture.md)
- [Agent handbook](docs/agent-handbook.md)
- [Research index](docs/research/README.md)
- [Architecture Decision Records](docs/adr/README.md)
- [Design specifications](docs/design/README.md)
- [Roadmap](docs/roadmap.md)
- [Open questions](docs/open-questions.md)
- [Contributing](CONTRIBUTING.md) and [Security](SECURITY.md)

## Development

```sh
cargo check --workspace
cargo fmt --all --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
cargo deny check
```

The workspace is intentionally empty of dependencies while the framework and runtime decisions are being made. See [`AGENTS.md`](AGENTS.md) for contribution rules that apply to both humans and coding agents.

## License

Harutal is licensed under **MITNC-1.0** (`LicenseRef-MITNC-1.0`), the MIT + NO CLAUDE License. See [LICENSE](LICENSE). It is a source-available license based on MIT with an exclusion for Anthropic and its affiliates; it is not an OSI-approved license.
