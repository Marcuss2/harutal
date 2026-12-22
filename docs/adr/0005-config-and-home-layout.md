# ADR-0005: Configuration, `~/.harutal`, skills, and instructions

- **Status:** Proposed (self-authored skills and skill flow amended by [ADR 0013](0013-skill-suggestions-and-browser.md))
- **Date:** 2026-12-21
- **Deciders:** Harutal maintainers
- **Supersedes:** none

## Context

Harutal needs a predictable home for configuration, skills, agents, MCP servers, sessions, caches, and credentials. It must interoperate with the `.agents` skill convention and `AGENTS.md`, let the GUI edit every setting without destroying hand-written comments, and treat cloned repositories as untrusted. Research: [skills-agents-config.md](../research/skills-agents-config.md), [model-discovery-capabilities-settings.md](../research/model-discovery-capabilities-settings.md).

## Decision

- **Home:** `~/.harutal` (or `$HARUTAL_HOME`, or an explicit override). Layout: `config.toml`, `AGENTS.md`, `skills/`, `agents/<name>.toml`, `prompts/`, `mcp.toml`, `pending/skills/` (added by ADR 0013), `sessions/`, `cache/`, `state/`, `secrets/`, `logs/`, `backups/`.
- **Config format:** TOML with a mandatory `version` per file kind. GUI writes use `toml_edit` with atomic writes, content-hash conflict detection, unknown-key preservation, and no default materialization. Migrations run on read, back up the original, and are lossless; future versions open read-only.
- **Precedence:** built-in default < user config < project config (trusted workspace only) < named agent record < session override. Every resolved value carries provenance. Environment variables are limited to `HARUTAL_HOME` and explicit `env:<VAR>` credential references.
- **Project side:** `AGENTS.md`, `AGENTS.local.md`, `.agents/skills`, and optional `.harutal/` (`config.toml`, `agents/`, `mcp.toml`, `skills/`). Project config, agents, MCP, and skills are trust-gated until the user marks the workspace trusted; project MCP servers still require per-server approval.
- **Skills:** Agent Skills specification; directory bundles with `SKILL.md`; required `name` and `description`; optional `license`, `compatibility`, `metadata`, `allowed-tools`, `disable-model-invocation`, `user-invocable`. Roots ranked project native > project shared > custom > user native > user shared > bundled; project wins over user. Monorepo ancestor scanning is enabled by default (bounded). Flat `<name>.md` is not part of v1.
- **`AGENTS.md`:** user-global `~/.harutal/AGENTS.md` then `~/.agents/AGENTS.md`; project root to cwd, `AGENTS.md` then `AGENTS.local.md`; 64 KiB per chain; touch-driven refresh plus session resume and a GUI reload action. Fallback names such as `CLAUDE.md` are opt-in and off by default.
- **Self-authored skills:** **Amended by ADR 0013.** Unsolicited suggestions carry only a name and description, appear in a composer bottom-bar widget with editable name/description and **Reject / Add as project skill / Add as global skill**, and spawn no authoring subagent until the user clicks Add. The click sets the destination and starts an internal `skill-author` subagent using the suggestion-time context snapshot, read-only session/workspace access, the approved name/description, and the pinned bundled `writing-for-agents`; it writes only a staging bundle, and the host validates/scans and atomically promotes it to `~/.harutal/skills` or the trusted project's `.harutal/skills`. Accepted results go to the selected store without a second overwrite confirmation; prior versions remain in Trash/backups. Compaction is never deferred. Explicit user-requested direct skill writes are allowed under the normal permission, approval, and sandbox rules. `skills.agent_authoring` is `suggest` (default) or `off`; the earlier `ask`/`project`/`user` modes and project-native default are superseded.
- **Credentials:** OS keychain primary; `~/.harutal/secrets/` is an explicit, labelled weak fallback (0700/0600); `credential:<name>` and `env:<VAR>` pin the source; omitted defaults to keychain then environment; the effective source is shown in the GUI.

## Consequences

- The GUI and hand editors share one source of truth; unknown keys and comments survive GUI saves.
- Project configuration is useful for teams but never loads silently from a cloned repo.
- Skills from other clients work under `.agents/skills`; Harutal writes its own assets under `~/.harutal`.
- Every config field needs type, default, scope, validation, live/restart flag, and GUI metadata. Code and UI do not maintain separate setting lists.
- A missing or future config version is handled explicitly; never silently rewritten.

## Alternatives considered

| Alternative | Why not chosen |
|---|---|
| One giant `config.toml` for agents and MCP | Harder to version, review, and share per agent/server; separate files keep diffs small and GUI writes targeted. |
| YAML config | Whitespace/implicit-typing footguns and weaker format-preserving editing; YAML is kept only for skill frontmatter. |
| JSON config | No comments, poor hand-editing. |
| No project config | Loses team-shareable agents/MCP; trust-gating gives the benefit with explicit consent. |
| Trust project content by default | A cloned repo could execute MCP commands or inject instructions; trust must be explicit. |

## References

- [Agent Skills specification](https://agentskills.io/specification) — accessed 2026-12-21
- [Agent Skills client implementation guide](https://agentskills.io/client-implementation/adding-skills-support) — accessed 2026-12-21
- [agents.md](https://agents.md/) — accessed 2026-12-21
- [OpenAI Codex AGENTS.md guide](https://developers.openai.com/codex/guides/agents-md) — accessed 2026-12-21
- [toml_edit](https://docs.rs/toml_edit/latest/toml_edit/) — accessed 2026-12-21
- [notify](https://docs.rs/notify/latest/notify/) — accessed 2026-12-21
- [Model capability research](../research/model-discovery-capabilities-settings.md)
