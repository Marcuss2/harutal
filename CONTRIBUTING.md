# Contributing to Harutal

Harutal is in research/scaffolding. Read [AGENTS.md](AGENTS.md) first; it routes to the architecture, ADRs, and design specs. The same rules apply to humans and coding agents.

## Before you start

- Check [docs/open-questions.md](docs/open-questions.md) for decisions that need the user.
- Read the owning ADR/spec for the area you are changing. If none exists, write the decision first.
- Keep the scope explicit: desktop GUI only, code mode only, OpenAI-compatible APIs only, MITNC-1.0.

## Development

```sh
cargo fmt --all --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
cargo deny check
```

The workspace is empty of dependencies while the first implementation lands. When adding a dependency, justify it and check its license against MITNC-1.0.

## Pull requests

- One logical change per PR.
- Include tests for behavior, not just types.
- Update the relevant spec/README and add or supersede an ADR if a decision changes.
- Do not commit secrets, sessions, caches, or local XDG Harutal data (`~/.config/harutal`, `~/.local/share/harutal`, `~/.local/state/harutal`, `~/.cache/harutal`). Project `.agents/` content is tracked, but plugin hooks require explicit approval and never run in CI.
- Explain any new permission, network, or sandbox capability in the PR description.

## License

By contributing, you agree that your contribution is licensed under [MITNC-1.0](LICENSE).
