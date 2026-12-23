# ADR-0005: Configuration, XDG home layout, skills, and instructions

- **Status:** Accepted

> **V1 scope (ADR 0017; credentials amended by ADR 0021/0027):** only XDG config/data/state/cache roots with `config.toml`, user/project `AGENTS.md`, sessions, logs, and `models.json`; OS-keychain / user-only fallback file / `env:` credentials. Skills, Agent Plugins, trust ledger, MCP config, shared roots, named agent files, UI state file, backups, and migrations beyond version refusal are post-v1.
- **Date:** 2026-12-21
- **Decided:** 2026-12-22
- **Deciders:** Harutal maintainers
- **Supersedes:** none
- **Amended by:** [ADR 0013](0013-skill-suggestions-and-browser.md) (self-authored skills), [ADR 0014](0014-agent-plugins-and-hooks.md) (Agent Plugins, project `.agents` root, hooks), [ADR 0021](0021-credential-fallback.md) (credential fallback), [ADR 0027](0027-compaction-stateful-shell-credentials-corrections.md) (credential latest-write-wins and stale-store cleanup)
- **Research:** [skills-agents-config.md](../research/skills-agents-config.md), [agent-plugins-and-hooks.md](../research/agent-plugins-and-hooks.md), [model-discovery-capabilities-settings.md](../research/model-discovery-capabilities-settings.md)

> **Update 2026-12-23:** the keychain-only rule is amended by [ADR 0021](0021-credential-fallback.md). The OS keychain stays primary; when it is unavailable, a host-owned user-only file under Data provides the fallback, with explicit warnings and no automatic environment fallback.

## Context

Harutal needs predictable locations for configuration, skills, agents, MCP servers, sessions, project records, caches, and credentials. On Linux it must respect freedesktop XDG locations instead of owning a single dot directory. It must interoperate with Agent Skills (`.agents/skills`), Agent Plugins, and `AGENTS.md`, let the GUI edit every setting without destroying hand-written comments, and treat cloned repositories as untrusted.

On 2026-12-22 the user decided: use XDG base directories on Linux; keep project and session data under the Data root; drop `--home`; add `~/.skills` as a user skill root; adopt Agent Plugins and place project skills in `.agents/skills`; do not create `.harutal/` or `.harutal.toml` project files; warn when trusting projects; handle large/missing `AGENTS.md` and presence of `CLAUDE.md` with specific warnings and offers; and make a missing OS keychain an error.

## Decision

### Paths and config

- **Linux home uses XDG base directories** (absolute environment paths; unset, empty, or relative values fall back to the documented default):
  - **Config root** `$XDG_CONFIG_HOME/harutal` (default `~/.config/harutal`): `config.toml`, `AGENTS.md`, `agents/<name>.toml`, `prompts/<name>.md`, `mcp.toml`.
  - **Data root** `$XDG_DATA_HOME/harutal` (default `~/.local/share/harutal`): `skills/` (Harutal-native user skills), `pending/skills/<suggestion-id>/`, `sessions/<session-id>/`, `credentials.toml` (fallback credential store), `memory/memory.db`, `projects/trusted-workspaces.toml`, `plugin-data/<plugin-id>/`, `backups/`.
  - **State root** `$XDG_STATE_HOME/harutal` (default `~/.local/state/harutal`): `gui.toml`, `skill-approvals.jsonl`, `skill-installs.jsonl`, `plugin-approvals.jsonl`, `logs/`.
  - **Cache root** `$XDG_CACHE_HOME/harutal` (default `~/.cache/harutal`): `models.json`, search index, temp files.
  - All resolved paths are shown in Settings. There is no `--home` CLI override in v1 and no `HARUTAL_HOME` variable; tests override the XDG variables. Non-Linux home mapping is decided separately when those targets are supported.
  - Project trust and session data live under the Data root. Build caches and model metadata live under Cache and are rebuildable; state ledgers and logs live under State.
- **TOML is the single config format.** Files carry a mandatory `version` per file kind (`config.toml`, `agents/<name>.toml`, `mcp.toml`). GUI writes use `toml_edit` with atomic replacement, content-hash conflict detection, unknown-key preservation, and no default materialization. Migrations run on read, back up the original under Data `backups/`, and are lossless; files from a newer version open read-only.
- **Precedence:** built-in default < user config < named agent record < session override. There is no project config layer. Every resolved value carries provenance (`default`, `user`, `agent`, or `session`). Environment variables are limited to the XDG base directories and explicit `env:<VAR>` credential references.
- **Credentials use the OS keychain with a user-only fallback file.** `credential:<name>` uses the OS keychain, or a host-owned `$XDG_DATA_HOME/harutal/credentials.toml` (mode 0600, atomic writes, temp file mode set at open; see ADR 0021/0027). Latest explicit save wins: a present fallback entry overrides a stale keychain entry until a later keychain save removes it; a missing entry in both is a typed error; there is no automatic environment fallback. Explicit `env:<VAR>` references remain an intentional source choice. The GUI shows the effective source, warns when the fallback file is used, and never reads keys back.

### Projects, instructions, and trust

- **No project Harutal directory or config file.** Projects contribute only `AGENTS.md` (optional `AGENTS.local.md`) and `.agents/` (standalone skills in `.agents/skills/`, Agent Plugins packages in `.agents/plugins/` per [ADR 0014](0014-agent-plugins-and-hooks.md)). Harutal never creates `.harutal/` or `.harutal.toml`; there are no project config or project named-agent layers.
- **Project trust warning.** The first time a workspace is opened, a clear trust prompt warns that trusting a repository allows its instructions, skills, MCP definitions, and (after separate approvals) executable plugins/hooks to influence the agent; it offers **Trust** or **Keep untrusted**. The trusted state is stored in Data `projects/trusted-workspaces.toml`, logged, shown as a persistent indicator, and revocable. Untrusted workspaces load none of the project layer. Project MCP servers still need per-server approval, and project plugin hooks need trusted workspace plus hook approval.
- **Instruction chain.** User-global `$XDG_CONFIG_HOME/harutal/AGENTS.md`, then `~/.agents/AGENTS.md`; project chain from nearest `.git` root (else cwd) to cwd, loading `AGENTS.md` then `AGENTS.local.md` broad-to-specific. One durable user-role message with explicit path headers; literal reminder delimiters are escaped. Budget 64 KiB per chain and 1 MiB per source file; over-budget files are omitted or truncated with a visible notice.
- **`CLAUDE.md` is never read, loaded, or edited.** Harutal only checks for its presence when `AGENTS.md` is missing and warns; it never interprets `CLAUDE.md` as instructions. The user may explicitly choose **Move to AGENTS.md**, which renames the file; nothing happens without that click.
- **Instruction guidance.** When `AGENTS.md` is missing and no `CLAUDE.md` exists, warn and offer **Write AGENTS.md** in a new session invoking the bundled `writing-for-agents` skill. When `AGENTS.md` exceeds `instructions.large_file_warning_bytes` (default 16,384 bytes per file), warn and offer **Rewrite AGENTS.md** in a new session invoking the same skill. The new session proposes edits under normal permissions; nothing is overwritten without user approval. The bundled skill is updated to cover `AGENTS.md` with progressive-disclosure emphasis.
- **Refresh.** Touch-driven refresh on successful file operations plus session resume and a GUI Reload action; no continuous watcher in v1.

### Skills

- **Agent Skills format.** Directory bundles with `SKILL.md`; required `name` and `description`; optional `license`, `compatibility`, `metadata`, `allowed-tools` (informational), `disable-model-invocation`, `user-invocable`. Flat `<name>.md` is out of v1; unknown frontmatter fields are ignored with a warning.
- **Roots and precedence:** project `.agents/skills` > project plugin skills `.agents/plugins/<plugin>/skills` > custom `extra_paths` > user-native Data `skills/` > `~/.agents/skills` > `~/.skills` > user plugin skills `~/.agents/plugins/<plugin>/skills` > bundled skills. Project wins over user; shadowed names warn. Project roots are trust-gated; shared roots are read-only to Harutal. Monorepo ancestor scanning is bounded and enabled by default.
- **Self-authored skills** follow [ADR 0013](0013-skill-suggestions-and-browser.md), with updated destinations: **Add as project skill** writes `<active-workspace>/.agents/skills/<name>/` (trusted workspace only); **Add as global skill** writes the Data-root `skills/<name>/`. Pending suggestions live at Data `pending/skills/<suggestion-id>/`; the approval ledger is State `skill-approvals.jsonl`. Suggestions never defer compaction. `skills.agent_authoring` remains `suggest` (default) or `off`.
- **Plugin packages** follow [ADR 0014](0014-agent-plugins-and-hooks.md): Agent Plugins 1.1.0, explicit installs, trust-gated project packages, pinned hashes, and opt-in sandboxed hooks.
- **Bundled `writing-for-agents`** is embedded, read-only, versioned with the app, and covers both skill-bundle authoring and `AGENTS.md` writing/rewriting with progressive disclosure.

## Consequences

- Linux installations follow XDG conventions and allow separate config, data, state, and cache locations; project and session data share the Data root. Users cannot relocate via one CLI flag yet, but environment-driven XDG paths cover portable/test setups.
- Hand edits and GUI edits share one source of truth; unknown keys/comments survive and migrations are inspectable.
- Projects stay clean: portable content lives under `.agents/` and instructions in `AGENTS.md`. There is no project-level Harutal config or agent definition; teams that need those keep them at user scope or in Agent Plugins packages.
- Trust is explicit and revocable, with a warning before any project content loads; executable hooks remain separately opt-in.
- Instruction guidance helps avoid stale or monolithic `AGENTS.md` files without reading `CLAUDE.md` or touching it unless the user confirms a move.
- When the OS keychain is missing, credentials still work through a permission-checked fallback file, at the cost of storing them unencrypted under user-only file permissions.

## Alternatives considered

| Alternative | Why not chosen |
|---|---|
| Single `~/.harutal` directory | Ignores freedesktop XDG locations; mixes config, data, state, and cache. |
| `--home` CLI flag / `HARUTAL_HOME` | User deferred it; XDG variables already allow overrides and test profiles. |
| Project `.harutal/` directory or `.harutal.toml` | Duplicates `.agents/` and the user explicitly rejected project-specific files. |
| YAML/JSON config | Comments/formatting and hand-edit ergonomics; TOML with `toml_edit` fits better. |
| Reading `CLAUDE.md` as a fallback | User directive: never read/load it; detect only and offer an explicit move. |
| Plaintext secrets in `config.toml` or an open-ended `secrets/` tree | Keeps secrets out of config and avoids a hidden secrets directory; the keychain remains primary, with one explicit fallback file when no keychain is available (ADR 0021). |
| Auto-trusting cloned repositories | A repository could inject instructions, MCP definitions, or executable plugins. |
| Flat `<name>.md` skills | Not part of Agent Skills; directory bundles keep resource paths and provenance consistent. |

## References

- [skills-agents-config.md](../research/skills-agents-config.md) — accessed 2026-12-21
- [agent-plugins-and-hooks.md](../research/agent-plugins-and-hooks.md) — accessed 2026-12-22
- [Agent Skills specification](https://agentskills.io/specification) — accessed 2026-12-21
- [Agent Skills client implementation guide](https://agentskills.io/client-implementation/adding-skills-support) — accessed 2026-12-21
- [XDG Base Directory Specification](https://specifications.freedesktop.org/basedir-spec/latest/) — accessed 2026-12-22
- [OpenAI Codex AGENTS.md guide](https://developers.openai.com/codex/guides/agents-md) — accessed 2026-12-21
- [ADR 0013](0013-skill-suggestions-and-browser.md), [ADR 0014](0014-agent-plugins-and-hooks.md), [design/skills-and-config.md](../design/skills-and-config.md)
