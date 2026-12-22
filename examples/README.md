# Examples

Copy these into the user roots (Linux XDG defaults) to start. They are illustrative and match the schemas in [docs/design/skills-and-config.md](../docs/design/skills-and-config.md).

- `config/config.toml` → `$XDG_CONFIG_HOME/harutal/config.toml` (default `~/.config/harutal/config.toml`)
- `config/agents/*.toml` → `$XDG_CONFIG_HOME/harutal/agents/`
- `config/mcp.toml` → `$XDG_CONFIG_HOME/harutal/mcp.toml`
- `skills/release-checklist/SKILL.md` → `$XDG_DATA_HOME/harutal/skills/release-checklist/SKILL.md` (default `~/.local/share/harutal/skills/...`)
- `user-AGENTS.md` → `$XDG_CONFIG_HOME/harutal/AGENTS.md` (user-global instructions)
- Bundled skill source: [crates/harutal-skills/bundled/writing-for-agents/SKILL.md](../crates/harutal-skills/bundled/writing-for-agents/SKILL.md) (embedded read-only; guides approved skill authoring and AGENTS.md write/rewrite offers)
- Session, memory, project-trust, and plugin data live under `$XDG_DATA_HOME/harutal/`; logs/approval ledgers live under `$XDG_STATE_HOME/harutal/`; models/search caches live under `$XDG_CACHE_HOME/harutal/`.

Project examples:

- Copy `project/AGENTS.md.example` to a repository root as `AGENTS.md`.
- Copy `project/.agents/skills/commit-review/SKILL.md` to `<repo>/.agents/skills/commit-review/SKILL.md`.
- Agent Plugins packages live in `<repo>/.agents/plugins/<plugin>/` and load only in a trusted workspace; hooks additionally require `plugins.enable_hooks = true`, explicit per-plugin approval, and a sandbox backend.
- Harutal never creates or reads `<repo>/.harutal/` or `<repo>/.harutal.toml`; project integration is `AGENTS.md`/`AGENTS.local.md` plus `.agents/`.

Never put API keys in these files. Use `credential:<name>` (OS keychain only; missing keychain is an error) or an explicit `env:<VAR>` reference, and save secrets through Settings.
