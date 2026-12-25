# Contributing to Harutal

Harutal's v1 scope is fixed ([ADR 0017](docs/adr/0017-v1-bootstrap-scope.md)) and implementation is starting from the scaffold. Read [AGENTS.md](AGENTS.md) first; it routes to the roadmap, architecture, ADRs, and v1 design specs. The same rules apply to humans and coding agents.

## Before you start

- Check [docs/open-questions.md](docs/open-questions.md) for decisions that need the user.
- Read the owning ADR/spec for the area you are changing. If none exists, write the decision first.
- Keep the scope explicit: v1 is a single-agent Linux desktop coding harness with text and user-attached image input; desktop GUI only, code mode only, OpenAI-compatible APIs only, MITNC-1.0. Post-v1 features (MCP, skills, plugins/hooks, memory, web, audio/video and other non-image media, image output/tools, named agents/RLM/teams, OS sandboxing) must not enter the v1 milestones.

## Development

Managed via [`mise`](https://mise.jdx.dev) (`mise.toml`) with the latest stable Rust toolchain (workspace MSRV `1.100.1`; pinned eframe 0.38.1 and Monty 1.7.0 need at most 1.98). All dependency versions and lints are inherited from the root workspace `Cargo.toml`.

```sh
mise install
mise run hooks    # installs pre-commit and pre-push hooks from prek.toml
mise run check    # runs mise-fmt, fmt, typos, clippy, test, doc, deny, machete
```

The workspace's only direct dependencies for `harutal-llm` are `reqwest` and `serde_json` (own wire layer; ADR 0019). When adding a dependency, justify it and check its license against MITNC-1.0. Never add any crate/SDK that includes Anthropic API code or provider wire modules/extensions; Harutal owns its API-only wire layer.

## Pull requests

- One logical change per PR.
- Include tests for behavior, not just types.
- Update the relevant spec/README and add or supersede an ADR if a decision changes.
- Do not commit secrets, sessions, caches, or local XDG Harutal data (`~/.config/harutal`, `~/.local/share/harutal`, `~/.local/state/harutal`, `~/.cache/harutal`). Project integration in v1 is only `AGENTS.md`/`AGENTS.local.md`; no project config files, skills, or plugin packages are loaded in v1.
- Explain any new permission, network, or sandbox capability in the PR description.

## License

By contributing, you agree that your contribution is licensed under [MITNC-1.0](LICENSE).
