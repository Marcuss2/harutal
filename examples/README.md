# Examples (v1)

Copy these into the XDG config root (Linux default `~/.config/harutal/`). They match the v1 schema in [docs/design/skills-and-config.md](../docs/design/skills-and-config.md) and the scope in [ADR 0017](../docs/adr/0017-v1-bootstrap-scope.md).

- `config/config.toml` → `$XDG_CONFIG_HOME/harutal/config.toml`
- `user-AGENTS.md` → `$XDG_CONFIG_HOME/harutal/AGENTS.md` (optional user-global instructions)
- `project/AGENTS.md.example` → copy to a repository root as `AGENTS.md` (optional project instructions; `AGENTS.local.md` beside it is also loaded)

Runtime data lives under `$XDG_DATA_HOME/harutal/sessions/`, diagnostics under `$XDG_STATE_HOME/harutal/logs/`, and the rebuildable discovery cache at `$XDG_CACHE_HOME/harutal/models.json`.

V1 has no skills, Agent Plugins/hooks, MCP config, named agent files, memory, web-search, media, or project `.harutal/` files. Those are post-v1; see the [ADRs](../docs/adr/README.md) and [design index](../docs/design/README.md).

Never put API keys in these files. Use `credential:<name>` (OS keychain; an unavailable keychain is an error) or an explicit `env:<VAR>` reference, and save credentials through Settings.
