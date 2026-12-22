# Examples

Copy these into `~/.harutal/` to start. They are illustrative and match the schemas in [docs/design/skills-and-config.md](../docs/design/skills-and-config.md).

- `config/config.toml` → `~/.harutal/config.toml`
- `config/agents/*.toml` → `~/.harutal/agents/`
- `config/mcp.toml` → `~/.harutal/mcp.toml`
- `skills/release-checklist/SKILL.md` → `~/.harutal/skills/release-checklist/SKILL.md`
- `user-AGENTS.md` → `~/.harutal/AGENTS.md` (user-global instructions)
- Bundled skill source: [crates/harutal-skills/bundled/writing-for-agents/SKILL.md](../crates/harutal-skills/bundled/writing-for-agents/SKILL.md) (embedded read-only; required as the authoring subagent's guide)

Project examples:

- Copy `project/AGENTS.md.example` to a repository root as `AGENTS.md`.
- Copy `project/.agents/skills/commit-review/SKILL.md` to `<repo>/.agents/skills/commit-review/SKILL.md`.
- A project `.harutal/` directory is optional and loads only in a trusted workspace.

Never put API keys in these files. Use `credential:<name>` and add the secret through Settings (OS keychain).
