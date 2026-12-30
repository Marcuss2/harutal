# Contributing to Harutal

V1 is complete; post-v1 work follows [docs/roadmap.md](docs/roadmap.md) and the owning ADRs and design specs. Read [AGENTS.md](AGENTS.md) first; it routes to the roadmap, architecture, ADRs, and design specs. The same rules apply to humans and coding agents.

## Before you start

- Check [docs/open-questions.md](docs/open-questions.md) for decisions that need the user.
- Read the owning ADR/spec for the area you are changing. If none exists, write the decision first.
- Keep the core invariants explicit: desktop GUI default (with opt-in local `harutald` daemon and thin `harutal-cli` client), code mode only, OpenAI-compatible APIs only, and GNU GPL v3 (`GPL-3.0-only`). Post-v1 `harutal-{skills,mcp,memory,web}` scaffolds stay outside the workspace until their feature has an owning spec.

## Development

Managed via [`mise`](https://mise.jdx.dev) (`mise.toml`) with the latest stable Rust toolchain (workspace MSRV `1.100.1`; pinned eframe 0.38.1 and Monty 1.7.0 need at most 1.98). All dependency versions and lints are inherited from the root workspace `Cargo.toml`.

```sh
mise install
mise run hooks    # installs pre-commit and pre-push hooks from prek.toml
mise run check    # runs mise-fmt, fmt, typos, clippy, test, doc, deny, machete
```

The workspace's only direct dependencies for `harutal-llm` are `reqwest` and `serde_json` (own wire layer; ADR 0019). When adding a dependency, justify it and check its license compatibility with GNU GPL v3 (`GPL-3.0-only`). Never add any crate/SDK that includes Anthropic API code or provider wire modules/extensions; Harutal owns its API-only wire layer.

## Pull requests

- One logical change per PR.
- Include tests for behavior, not just types.
- Update the relevant spec/README and add or supersede an ADR if a decision changes.
- Do not commit secrets, sessions, caches, or local XDG Harutal data (`~/.config/harutal`, `~/.local/share/harutal`, `~/.local/state/harutal`, `~/.cache/harutal`).
- Explain any new permission, network, or sandbox capability in the PR description.

## Pull Request Template & AI Authorship Disclosure

AI-generated contributions are welcome and are **not a disqualifier**. Please disclose whether all code in your pull request was written by an AI model. Under U.S. copyright law, copyright requires human authorship, so noting AI-only code makes licensing and copyright provenance much simpler (while any human-authored code is contributed under GNU GPL v3).

GitHub uses [`.github/PULL_REQUEST_TEMPLATE.md`](.github/PULL_REQUEST_TEMPLATE.md) automatically; if you open a PR elsewhere, use this template:

```markdown
## Summary
<!-- Briefly describe what changed and why. -->

## Owning ADR / spec
<!-- Link the relevant ADR or design spec, or explain why none is needed. -->

## Verification
- [ ] `mise run check` passes (or explain why a check was skipped)
- [ ] Added or updated deterministic tests for new behavior
- [ ] For GUI changes: inspected `wgpu` snapshots and ran `mise run app`

## Authorship & AI disclosure
<!-- AI-written code is welcome and not a disqualifier; disclosing it simplifies licensing. -->
- [ ] All code in this PR was written by an AI model (no human-authored copyrightable code).
- [ ] This PR includes human-authored code (with or without AI assistance), and I agree to license my human-authored contributions under GNU GPL v3 (GPL-3.0-only).

Model(s) / tools used (optional):
```

## License

By contributing human-authored code, you agree that your contribution is licensed under [GNU GPL v3 (`GPL-3.0-only`)](LICENSE).
