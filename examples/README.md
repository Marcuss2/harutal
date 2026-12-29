# Examples (v1)

Copy these into the XDG config root (Linux default `~/.config/harutal/`). They match the v1 schema in [docs/design/skills-and-config.md](../docs/design/skills-and-config.md) and the scope in [ADR 0017](../docs/adr/0017-v1-bootstrap-scope.md).

- `config/config.toml` → `$XDG_CONFIG_HOME/harutal/config.toml`
- `user-AGENTS.md` → `$XDG_CONFIG_HOME/harutal/AGENTS.md` (optional user-global instructions)
- `project/AGENTS.md.example` → copy to a repository root as `AGENTS.md` (optional project instructions; `AGENTS.local.md` beside it is also loaded)

Runtime data lives under `$XDG_DATA_HOME/harutal/sessions/`, diagnostics under `$XDG_STATE_HOME/harutal/logs/`, and the rebuildable discovery cache at `$XDG_CACHE_HOME/harutal/models.json`.

V1 has no skills, Agent Plugins/hooks, MCP config, named agent files, memory, web-search, audio/video or other non-image media, image tools/output, or project `.harutal/` files. User image attachments are part of v1 (ADR 0018) and need no extra config beyond model `image_input` and `[limits]`. The example sets `response_state = "stateful"` for OpenAI Responses because it is recommended for media-heavy sessions; the schema default is `autodetect`, which starts stateful with a one-token preflight probe and falls back to stateless when the provider rejects or ignores stateful continuation (cached per provider). Explicit `stateless` sends `store: false` with full history and no probe or `previous_response_id` and remains available for privacy/ZDR-sensitive use; Chat Completions is always stateless. Audio/video and the rest are post-v1; see the [ADRs](../docs/adr/README.md) and [design index](../docs/design/README.md).

Never put API keys in these files. Use `credential:<name>` (OS keychain, or a user-only 0600 fallback file when the keychain is unavailable; latest explicit save wins) or an explicit `env:<VAR>` reference, and save credentials through Settings.
