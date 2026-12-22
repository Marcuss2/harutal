# Skills, AGENTS.md, and configuration layout

Research for [ADR 0005](../adr/0005-config-and-home-layout.md) and [docs/design/skills-and-config.md](../design/skills-and-config.md).

> **Update 2026-12-22:** The agent-authored-skills recommendation below (staged `skills.create`/`skills.update`, approval, project-native default) is superseded by [ADR 0013](../adr/0013-skill-suggestions-and-browser.md) and [skill-handling.md](skill-handling.md): name/description suggestions in a bottom-bar widget with editable fields, user-chosen Add as project/global or Reject, an internal authoring subagent spawned only after acceptance, no compaction deferral, direct writes on explicit user request under normal permissions, and the required bundled `writing-for-agents` skill. The format, roots, AGENTS.md, precedence, and trust findings remain current with these further 2026-12-22 decisions (ADR 0005, ADR 0014): Linux XDG config/data/state/cache roots replace `~/.harutal`; project integration is `AGENTS.md` + `.agents/skills` + Agent Plugins `.agents/plugins` in trusted workspaces, with no `.harutal/` or `.harutal.toml`; no project config or project named agents; OS keychain only (unavailable keychain is an error; no `secrets/` fallback; explicit `env:` refs allowed); `~/.skills` and `~/.agents/plugins` are shared read-only user roots; missing/large `AGENTS.md` warns and offers new-session `writing-for-agents`, and `CLAUDE.md` is never read (explicit **Move to AGENTS.md** offer only when `AGENTS.md` is absent). The home/project layout, precedence, root ranks, and project `.harutal/` text below are historical proposals.

- **Researched:** 2026-12-21.
- **Primary web sources:** [Agent Skills specification](https://agentskills.io/specification) (last modified 2026-08-04 per its sitemap), [Agent Skills client implementation guide](https://agentskills.io/client-implementation/adding-skills-support), [agents.md](https://agents.md/), [OpenAI Codex AGENTS.md guide](https://developers.openai.com/codex/guides/agents-md), [Codex skills](https://developers.openai.com/codex/skills), [Codex config basics](https://developers.openai.com/codex/config-basic), [Claude Code memory](https://code.claude.com/docs/en/memory), [Claude Code skills](https://code.claude.com/docs/en/skills), [OpenCode instructions](https://opencode.ai/docs/rules/), [toml_edit](https://docs.rs/toml_edit/latest/toml_edit/), [notify](https://docs.rs/notify/latest/notify/). All accessed 2026-12-21.
- **Local reference implementation:** DeepSeek Harness (DSH) packages `@deepseek-ai/dsh-skill`, `dsh-skill-filesystem`, `dsh-tool-skill`, `dsh-agent-instructions`, `dsh-home-paths`, version `0.2.2-rc.5`, under `/usr/lib/node_modules/@deepseek-ai/dsh/node_modules/@deepseek-ai/`, plus `docs/subsystems/skills.md`. Inspected 2026-12-21.
- **Project constraints taken as given:** TOML config at `~/.harutal/config.toml` with mandatory `version` and lossless migrations; GUI writes through `toml_edit` or equivalent; precedence `built-in default < user config < optional project config < session override`; secrets are credential references, never config values ([docs/agent-handbook.md](../agent-handbook.md), [docs/architecture.md](../architecture.md)). This note fills in the unresolved details and proposes concrete layouts.

## 1. The `.agents` skill format

### 1.1 Format (Agent Skills specification)

A skill is a directory containing at minimum `SKILL.md`; the optional subdirectories are conventions, not requirements ([specification](https://agentskills.io/specification)):

```text
skill-name/
├── SKILL.md          # Required: YAML frontmatter + Markdown instructions
├── scripts/          # Optional: executable code
├── references/       # Optional: documentation loaded on demand
├── assets/           # Optional: templates, images, data files
└── ...               # Any additional files or directories
```

`SKILL.md` must start with YAML frontmatter between `---` delimiters, followed by the Markdown body. The spec's fields:

| Field | Required | Constraints and meaning |
|---|---|---|
| `name` | Yes | 1–64 chars, lowercase `a-z`, `0-9`, `-` only; no leading/trailing hyphen, no `--`; must match the parent directory name. Kebab-case identifier. |
| `description` | Yes | 1–1024 chars, non-empty; must describe **what** the skill does and **when** to use it. This is the routing signal. |
| `license` | No | License name or bundled license file. |
| `compatibility` | No | ≤500 chars; environment requirements (intended product, packages, network). Informational; most skills omit it. |
| `metadata` | No | Map of string keys to string values for client-specific data; use unique key names. |
| `allowed-tools` | No | Space-separated pre-approved tools (experimental; support varies by client). |

Additional fields used by major implementations are extensions, not part of the standard: `disable-model-invocation`, `user-invocable`, `when_to_use`, `argument-hint`, `arguments`, `model`, `disallowed-tools`, `context`, `paths` in [Claude Code](https://code.claude.com/docs/en/skills#frontmatter-reference); `whenToUse` and strict `disable-model-invocation` / `user-invocable` in [DSH](/usr/lib/node_modules/@deepseek-ai/dsh/docs/subsystems/skills.md).

### 1.2 Progressive disclosure

The standard defines three load tiers ([specification § Progressive disclosure](https://agentskills.io/specification#progressive-disclosure); [client guide](https://agentskills.io/client-implementation/adding-skills-support)):

| Tier | What loads | When | Budget |
|---|---|---|---|
| 1. Catalog | `name` + `description` (optionally location) | Session start, for every skill | ~50–100 tokens per skill |
| 2. Instructions | Full `SKILL.md` body | When the skill is activated | <5,000 tokens recommended; keep `SKILL.md` <500 lines |
| 3. Resources | Files under `scripts/`, `references/`, `assets/` | Only when instructions reference them | Loaded individually on demand |

File references should use paths relative to the skill root and stay one level deep from `SKILL.md`; the activation result should give the model the skill's base directory so it can resolve `scripts/...` and `references/...` ([specification § File references](https://agentskills.io/specification#file-references); [client guide § Structured wrapping](https://agentskills.io/client-implementation/adding-skills-support)). The client guide also recommends: protect skill content from compaction/pruning, deduplicate repeated activations, and allowlist skill directories for read access so reading bundled references does not trigger a permission prompt for every file.

### 1.3 Discovery conventions and validation

The Agent Skills spec deliberately does **not** mandate where skills live; the client guide documents the de-facto convention ([client guide § Where to scan](https://agentskills.io/client-implementation/adding-skills-support)):

| Scope | Native path | Cross-client path |
|---|---|---|
| Project | `<project>/.<your-client>/skills/` | `<project>/.agents/skills/` |
| User | `~/.<your-client>/skills/` | `~/.agents/skills/` |

- `.agents/skills/` is described as "a widely-adopted convention for cross-client skill sharing" ([client guide](https://agentskills.io/client-implementation/adding-skills-support)). VS Code's Agent Skills quickstart uses `.agents/skills/` by default ([quickstart](https://agentskills.io/skill-creation/quickstart)).
- Discovery looks for **subdirectories containing a file named exactly `SKILL.md`**; skip `.git/` and `node_modules/`; optionally respect `.gitignore`; bound depth (4–6) and directory count (e.g. 2000) ([client guide § What to scan for](https://agentskills.io/client-implementation/adding-skills-support)).
- Collision rule: **project-level skills override user-level skills**; within one scope pick a consistent order and log a warning when a skill is shadowed ([client guide § Handling name collisions](https://agentskills.io/client-implementation/adding-skills-support)).
- Trust: project skills come from a possibly untrusted repository; the guide recommends gating project-level skill loading on a user trust check ([client guide § Trust considerations](https://agentskills.io/client-implementation/adding-skills-support)). Codex applies the same rule to project `.codex/` config layers: they load only when the project is trusted ([Codex config basics](https://developers.openai.com/codex/config-basic)).
- Validation: the reference validator `skills-ref validate ./my-skill` checks frontmatter and naming conventions ([specification § Validation](https://agentskills.io/specification); [skills-ref README](https://github.com/agentskills/agentskills/tree/main/skills-ref)). The client guide recommends **lenient loading**: warn but load for name/dir mismatch or name >64 chars; skip only when YAML is unparseable or `description` is missing/empty; consider a fallback that quotes unquoted colon-containing YAML values ([client guide § Lenient validation](https://agentskills.io/client-implementation/adding-skills-support)).

### 1.4 How major implementations handle skills

| Implementation | Roots scanned | Invocation policy | Notable details |
|---|---|---|---|
| **OpenAI Codex** | Repo: `.agents/skills` in every directory from cwd up to repo root; user `~/.agents/skills`; admin `/etc/codex/skills`; system bundled ([Codex skills](https://developers.openai.com/codex/skills)). | Explicit (`/skills`, `$` mention) or implicit by model. | Same-name skills are not merged; both may appear. Since 0.176.0 the initial list omits descriptions by default; initial skill list capped at 2% of context (8,000 chars if unknown), configurable via `skills.max_context_tokens`. Skills can be disabled via `[[skills.config]]` in `~/.codex/config.toml`. |
| **Claude Code** | Personal `~/.claude/skills`, project `.claude/skills`, plugins ([Claude Code skills](https://code.claude.com/docs/en/skills)). | `disable-model-invocation` (default false), `user-invocable` (default true), `allowed-tools`, `disallowed-tools`. | All frontmatter fields are optional; `description` recommended; unknown fields are ignored; YAML parse failure still loads with no fields. Follows the Agent Skills standard; `when_to_use` is appended to `description` and the combined listing is truncated at 1,536 chars. |
| **DSH** | `<project>/.dsh/skills`, `<project>/.agents/skills`, custom dirs, `<dshHome>/skills`, `<agentsHome>/skills`, bundled; flat `<name>.md` accepted; nested `**/SKILL.md` not scanned ([skill-filesystem README](/usr/lib/node_modules/@deepseek-ai/dsh/node_modules/@deepseek-ai/dsh-skill-filesystem/README.md)). | `disable-model-invocation`, `user-invocable`; strict boolean grammar; legacy camelCase keys rejected; both default to permitted ([skills subsystem](/usr/lib/node_modules/@deepseek-ai/dsh/docs/subsystems/skills.md)). | Ranked roots (100 project-dsh, 200 project-agents, 300 custom, 400 user-dsh, 500 user-agents, 600 bundled). One level deep. Catalog shows name + capped description (default 500 chars); body reread on every load. |

**Harutal recommendation:** implement the Agent Skills format as the single skill format. Read both `~/.harutal/skills` (native) and `~/.agents/skills` (cross-client) plus project `.harutal/skills` and `.agents/skills`. Accept directory bundles as the canonical form; accept flat `<name>.md` as an optional DSH-compatibility extension (see Open questions). Support standard fields plus the DSH/Claude invocation keys `disable-model-invocation` and `user-invocable`. Treat `allowed-tools` as informational only; Harutal's policy/approval/sandbox layer remains the authority.

## 2. The `AGENTS.md` convention

### 2.1 What the convention says

`AGENTS.md` is "a simple, open format for guiding coding agents": plain Markdown, no required fields, "a README for agents" ([agents.md](https://agents.md/)). The site's FAQ states: the closest `AGENTS.md` to the edited file wins; explicit user chat prompts override everything; nested `AGENTS.md` files in monorepos let each subproject ship tailored instructions; migrate existing docs by renaming and symlinking (`mv AGENT.md AGENTS.md && ln -s AGENTS.md AGENT.md`) ([agents.md FAQ](https://agents.md/)). The format emerged from work across Codex, Amp, Jules, Cursor, and Factory and is stewarded by the Agentic AI Foundation under the Linux Foundation ([agents.md](https://agents.md/)). The repository contains only a sample file and the website ([agentsmd/agents.md](https://github.com/agentsmd/agents.md)).

### 2.2 How implementations load it

| Implementation | Global | Project chain | Precedence / merge | Budget and refresh |
|---|---|---|---|---|
| **OpenAI Codex** ([guide](https://developers.openai.com/codex/guides/agents-md)) | `$CODEX_HOME/AGENTS.override.md` else `AGENTS.md` (default `~/.codex`); first non-empty file only. | From project root (usually Git root) down to cwd; per directory checks `AGENTS.override.md`, `AGENTS.md`, then `project_doc_fallback_filenames`; at most one file per directory. | Concatenated root → cwd; closer files appear later and override earlier guidance. | Stops at `project_doc_max_bytes` (32 KiB default); rebuilt once per run/session. |
| **Claude Code** ([memory](https://code.claude.com/docs/en/memory)) | Managed policy, then user `~/.claude/CLAUDE.md`. | Project `./CLAUDE.md` or `./.claude/CLAUDE.md`, local `./CLAUDE.local.md`; subdirectory files load on demand when files there are read. | Load order broad → specific (managed → user → project → local). | Reads `AGENTS.md` only when no `CLAUDE.md`/`CLAUDE.local.md` exists in cwd or above (unless configured to read both); `@path` imports expand; `.claude/rules/` for path-scoped rules; `claudeMdExcludes` filters. |
| **OpenCode** ([instructions](https://opencode.ai/docs/rules/)) | `~/.config/opencode/AGENTS.md`; falls back to `~/.claude/CLAUDE.md` when absent. | Every `AGENTS.md` from workspace toward home (stops at project root for workspaces outside home); nested files load when a file/directory there is read. | Global then nearest-first; files are combined, not conflict-resolved; a directory's `AGENTS.md` wins over its `CLAUDE.md`. | Nested files added to history in discovery order; edits not detected automatically after load. |
| **DSH** ([agent-instructions README](/usr/lib/node_modules/@deepseek-ai/dsh/node_modules/@deepseek-ai/dsh-agent-instructions/README.md)) | `$DSH_HOME/AGENTS.md`, then `<agentsHome>/AGENTS.md` (`~/.agents`). | Every existing candidate from project root (nearest `.git`) down to session cwd, broad → specific. Candidates: `AGENTS.md`, `CLAUDE.md`; local overlays `AGENTS.local.md`, `CLAUDE.local.md`. | Within a candidate group, byte-identical (trimmed) files render once. More specific files take precedence; system/developer/user instructions still win. | Per-chain byte budget (default 65,536 bytes each for user-global and project); broader files omitted before most-specific truncated. Touch-driven refresh on successful `read`/`write`/`edit`, plus resume reconciliation; no watcher. |

### 2.3 Harutal recommendation for `AGENTS.md`

1. **Primary file name is `AGENTS.md`**; per directory load `AGENTS.md` then `AGENTS.local.md` (gitignored overlay). Read `CLAUDE.md` / `CLAUDE.local.md` only as a fallback when no `AGENTS.md` exists in that directory (avoids duplicate chains; configurable via schema).
2. **User-global chain:** `~/.harutal/AGENTS.md` first, then `~/.agents/AGENTS.md` if present (shared cross-client root). Deduplicate byte-identical content so a symlinked/shared file does not load twice.
3. **Project chain:** from the project root (nearest ancestor containing `.git`, else cwd) down to the session cwd, broad → specific. Nested files below cwd are discovered when structured file operations (`read`, `write`, `edit`) touch a deeper directory — not from shell navigation, which DSH documents as an unreliable filesystem seam ([agent-instructions README](/usr/lib/node_modules/@deepseek-ai/dsh/node_modules/@deepseek-ai/dsh-agent-instructions/README.md)). Reconcile on session resume.
4. **Injection:** one durable sourced user-role message wrapped in `<system-reminder>` with explicit "Instructions from: <path>" headers; state that more specific instructions take precedence and never override system/developer/user instructions. Escape literal `</system-reminder>` in file content so repository text cannot close the harness frame (DSH does this; see [agent-instructions README](/usr/lib/node_modules/@deepseek-ai/dsh/node_modules/@deepseek-ai/dsh-agent-instructions/README.md)).
5. **Budget:** cap each chain separately (default 65,536 bytes per chain, 1 MiB per source file), keep the most specific file when over budget, and surface a visible budget notice naming omitted/truncated paths. A message containing both chains is at most twice the per-chain budget.
6. **Refresh:** touch-driven + resume reconciliation is cheaper and avoids watcher churn; if a file watcher is added later, keep the same durable replacement/removal semantics (DSH's append-only updates avoid invalidating the prompt prefix; see "KV Cache effect" in the [agent-instructions README](/usr/lib/node_modules/@deepseek-ai/dsh/node_modules/@deepseek-ai/dsh-agent-instructions/README.md)).

## 3. DSH reference implementation: what to copy and what to fix

### 3.1 Skills registry and filesystem provider

- **Layered registry, provider seam.** `ctx.skills` merges provider catalogs across host and per-agent-scope layers; nearest scope wins duplicate names outright; within a layer, duplicates resolve by rank, provider order, then local order; summaries sort by name ([skills subsystem](/usr/lib/node_modules/@deepseek-ai/dsh/docs/subsystems/skills.md)). Harutal's `harutal-skills` can keep the same separation: discovery/merge in one module, sources as providers.
- **Rank table** (local provider, lower wins): 100 `project-dsh` `<projectRoot>/.dsh/skills`; 200 `project-agents` `<projectRoot>/.agents/skills`; 300 `custom` (`customSkillDirs`); 400 `user-dsh` `<dshHome>/skills`; 500 `user-agents` `<agentsHome>/skills`; 600 `bundled`. The project root is the nearest ancestor containing `.git`; without one, cwd ([skill-filesystem README](/usr/lib/node_modules/@deepseek-ai/dsh/node_modules/@deepseek-ai/dsh-skill-filesystem/README.md)).
- **Catalog vs body lifecycle.** Discovery parses frontmatter into a catalog summary; every `get()` re-reads the file, so body edits need no cache invalidation or hash. Definitions are never cached; if the loaded name no longer matches the candidate, discovery is invalidated ([skills subsystem](/usr/lib/node_modules/@deepseek-ai/dsh/docs/subsystems/skills.md)).
- **Watching.** Chokidar at depth 1; relevant events are direct bundle add/remove, flat `.md` add/remove, and direct `SKILL.md` add/remove/change; resource-subtree edits are ignored. Events coalesce into one invalidation per microtask; a missing root is followed one path segment at a time from the nearest existing ancestor with `fs.watchFile`; first-party `write`/`edit` tools invalidate synchronously; watcher failures make the observation incomplete without hiding readable candidates ([skill-filesystem README](/usr/lib/node_modules/@deepseek-ai/dsh/node_modules/@deepseek-ai/dsh-skill-filesystem/README.md)).
- **Validation.** Name regex `^[a-z0-9]+(?:-[a-z0-9]+)*$`; required non-empty `name` and `description`; optional `whenToUse`; `metadata` object; strict boolean parsing for `disable-model-invocation` and `user-invocable` accepting `true/false`, `yes/no`, `on/off`, `1/0`; legacy keys `disableModelInvocation`, `modelInvocable`, `userInvocable` rejected with an error; malformed entries are skipped with a warning ([skill-filesystem source](/usr/lib/node_modules/@deepseek-ai/dsh/node_modules/@deepseek-ai/dsh-skill-filesystem/src/index.ts)).
- **Model surface.** `dsh-tool-skill` injects a durable user-role `<system-reminder>` catalog at the first pre-step when skills exist or discovery is incomplete; the catalog contains only sorted `name` and XML-escaped, capped `description` (default 500 chars), never bodies, paths, sources, or providers. Changes append a replacement catalog; removing all skills appends an empty catalog; incomplete discovery publishes confirmed entries with a warning. The `skill({ name })` tool validates the name, rejects non-model-invocable skills, rereads the definition, and returns `<skill_content name="..."><skill_resources>...base directory...</skill_resources><skill_instructions>...</skill_instructions></skill_content>`; `/name` in user input injects the same rendering for user-invocable skills ([tool-skill README](/usr/lib/node_modules/@deepseek-ai/dsh/node_modules/@deepseek-ai/dsh-tool-skill/README.md)).

### 3.2 Home paths and credentials

DSH resolves its home as explicit override → `$DSH_HOME` → `~/.dsh`, with blank env values ignored; the shared agents root is separate (`$DSH_AGENTS_HOME` → `~/.agents`) "because other agent tools share it" ([home-paths README](/usr/lib/node_modules/@deepseek-ai/dsh/node_modules/@deepseek-ai/dsh-home-paths/README.md)). Its local credential file (`~/.dsh/.credentials.yaml`, inspected 2026-12-21) has a top-level `version`, a `refs` map of named references, and `records`; Harutal should mirror the versioned reference model while using the OS keychain as primary storage per [docs/agent-handbook.md](../agent-handbook.md).

### 3.3 DSH limitations Harutal should fix

- Project skills are not trust-gated in DSH; Harutal should gate project config, project agents, project MCP, and project skills on workspace trust (see § 5.1).
- DSH's project skill scan is one level at the project root, so monorepo subproject skills under `.agents/skills` are invisible; Codex scans every directory from cwd to repo root. Harutal should decide between these (see Open questions).
- DSH's model catalog has no per-skill diagnostic for invalid files; the model cannot distinguish absent from invalid. Harutal should surface invalid-skill diagnostics in the GUI (and optionally a compact warning).
- DSH has no skill-body revision protocol; body edits affect later calls but old tool results are not rewritten or announced. Harutal's approval ledger (for agent-authored skills) should hash the content and require re-approval on change.

## 4. Proposed `~/.harutal` layout

```text
~/.harutal/
├── config.toml              # user configuration; mandatory version = 1; no secrets
├── AGENTS.md                # user-global instructions (loaded before project chain)
├── skills/                  # user skills, Agent Skills format
│   └── <skill-name>/
│       ├── SKILL.md
│       ├── scripts/
│       ├── references/
│       └── assets/
├── agents/                  # named agent records
│   └── <agent-name>.toml    # model, prompt (or prompt_file), tools, skills, limits
├── prompts/                 # optional Markdown prompt files referenced by agents
│   └── <agent-name>.md
├── mcp.toml                 # MCP server definitions; credential references only
├── sessions/                # append-only source of truth
│   └── <session-id>/
│       ├── meta.json        # title, workspace, agent, parent, timestamps
│       └── events.jsonl     # append-only event log
├── cache/                   # rebuildable only; safe to delete
│   ├── models.json          # provider /models discovery cache
│   ├── skills-index.json    # optional discovery cache
│   └── search.sqlite        # rebuildable session search index
├── state/                   # GUI/trust state; not session authority
│   ├── gui.toml             # window layout, theme overrides, recent workspaces
│   ├── trusted-workspaces.toml
│   └── skill-approvals.jsonl
├── secrets/                 # fallback credential store when OS keychain unavailable
│   └── credentials.toml     # version, refs, records; dir 0700, file 0600
├── logs/                    # redacted local diagnostics
└── backups/                 # pre-migration and manual config backups
```

- **Home resolution:** explicit override (tests/portable profile) → `$HARUTAL_HOME` → `~/.harutal`, ignoring blank env values; expose the resolved path in the GUI (DSH pattern, [home-paths README](/usr/lib/node_modules/@deepseek-ai/dsh/node_modules/@deepseek-ai/dsh-home-paths/README.md)).
- **Shared interop roots (read-only):** `~/.agents/skills` and `~/.agents/AGENTS.md`. Harutal reads them for cross-client compatibility but writes its own assets under `~/.harutal`.
- **Secrets:** primary store is the OS keychain; `secrets/` is the documented fallback (e.g. Linux without a Secret Service). Config and MCP files refer to `credential:<name>` or `env:<VAR>` references only; resolved values are redacted everywhere ([agent-handbook.md](../agent-handbook.md)).
- **Source of truth vs rebuildable:** TOML, Markdown, and JSONL are authoritative; `cache/` (including SQLite search index) is rebuildable. `state/` is not session authority — session state is projected from `sessions/*/events.jsonl`.
- **Named agents:** one TOML file per agent keeps GUI editing and versioning simple; long prompts can live in `prompts/<name>.md` via `prompt_file`. Project-scoped agents live under `<project>/.harutal/agents/` and shadow user agents of the same name only when the project is trusted.

## 5. Project layout, trust, and precedence

### 5.1 Project layout

```text
<project>/
├── AGENTS.md                      # project instructions
├── AGENTS.local.md                # optional local overlay (gitignored)
├── .agents/skills/<name>/SKILL.md # cross-client project skills
├── .harutal/
│   ├── config.toml                # optional project config (trusted only)
│   ├── agents/<name>.toml         # optional project agents (trusted only)
│   ├── mcp.toml                   # optional project MCP servers (trusted only)
│   └── skills/<name>/SKILL.md     # native project skills, highest project precedence
└── .harutal.local.toml            # optional untracked local project override (optional)
```

**Relationship to [architecture.md](../architecture.md):** the earlier architecture sketch listed `project/.harutal.toml` for project config (the architecture now uses a trust-gated `.harutal/` directory). Recommendation: use the symmetric `.harutal/` directory so project config, agents, MCP, and native skills follow the same shape as `~/.harutal`, and keep `.agents/skills/` as the primary cross-client project skills root. If a single file is preferred, `.harutal.toml` works for config, with project agents/MCP as inline tables; record the choice in ADR 0005 (Open question 1).

### 5.2 Trust gating

Workspace trust is a GUI-managed decision stored in `~/.harutal/state/trusted-workspaces.toml` keyed by canonical project root (and recorded as a session event for audit).

| Artifact | Untrusted workspace | Trusted workspace |
|---|---|---|
| Project `AGENTS.md` | Not auto-loaded (or shown only in an explicit review view) | Loaded into project chain |
| Project `.harutal/config.toml` | Ignored | Merged at project layer |
| Project `.harutal/agents/`, `mcp.toml` | Ignored | Available; MCP servers still require per-server approval to launch |
| Project skills (`.harutal/skills`, `.agents/skills`) | Not model-invocable; not in catalog | Discovered; agent-authored ones still need approval (§ 9) |

Rationale: Codex loads project `.codex/` layers only when the project is trusted ([Codex config basics](https://developers.openai.com/codex/config-basic)); the Agent Skills client guide recommends a trust check before loading project skills ([client guide](https://agentskills.io/client-implementation/adding-skills-support)); and Harutal's security model already classifies skill bodies and workspace files as untrusted ([architecture.md](../architecture.md#security-architecture)). Project MCP config can launch arbitrary commands, so it must never load before trust.

### 5.3 Skills discovery precedence

| Rank | Scope | Root | Notes |
|---|---|---|---|
| 100 | Project native | `<nearest-dir>/.harutal/skills` | Trusted only; highest project priority |
| 200 | Project shared | `<nearest-dir>/.agents/skills` | Trusted only; cross-client |
| 300 | User custom | `skills.extra_paths` from user config | Ordered list; read-only roots |
| 400 | User native | `~/.harutal/skills` | User default write target |
| 500 | User shared | `~/.agents/skills` | Cross-client, read-only from Harutal |
| 600 | Bundled | packaged assets | Shipped skills; lower than user overrides |

Within a rank, duplicate names resolve first-wins with a warning; summaries sort by name. For monorepos, either scan only the project root (DSH) or walk from cwd up to project root with the nearest directory winning (Codex); if scanning ancestors, rank by distance from cwd first, then native before shared within the same directory (Open question 2). Discovery reads only frontmatter; the body is read at activation. The catalog is a durable message in session history; changes append a replacement catalog; body-only edits need no catalog update.

### 5.4 Config and agent precedence

Per [docs/agent-handbook.md](../agent-handbook.md), config precedence is `built-in default < user config < optional project config < session override`. The concrete table:

| Layer | Location | Applies to | Notes |
|---|---|---|---|
| Built-in defaults | compiled schema | Everything | Lowest; every setting has a default |
| User config | `~/.harutal/config.toml` | All workspaces | GUI's default write target |
| Project config | `<project>/.harutal/config.toml` | Trusted project only | Overrides user config |
| Named agent record | `~/.harutal/agents/<name>.toml`, shadowed by `<project>/.harutal/agents/<name>.toml` | Sessions selecting that agent | Only agent-scoped fields: model/route, reasoning effort, prompt, tools, skills, MCP servers, permission mode, limits |
| Session override | In-memory; logged as session event (e.g. model or permission change) | One session | Highest; reset returns to the next layer |

Environment variables are **not** a general config layer: `HARUTAL_HOME` affects path resolution only, and secrets are `credential:<name>` / `env:<VAR>` references resolved by the credential store. Every resolved value carries provenance (`default`, `user`, `project`, `agent`, `session`) so the GUI displays where it came from; "reset" deletes the key from the writable layer rather than writing the default value.

### 5.5 AGENTS.md chain precedence

| Order | Source | Scope |
|---|---|---|
| 1 | `~/.harutal/AGENTS.md` | User-global (broader) |
| 2 | `~/.agents/AGENTS.md` | Shared user-global, deduped if identical |
| 3 | `<projectRoot>/AGENTS.md`, then `AGENTS.local.md` | Project root |
| 4 | Each intermediate directory from project root down to cwd, `AGENTS.md` then `AGENTS.local.md` | More specific overrides broader |
| 5 | Nested `AGENTS.md` under cwd discovered on file operations | Added to history when relevant |

`CLAUDE.md` / `CLAUDE.local.md` are used only when no `AGENTS.md` exists in that directory, unless configured otherwise. Explicit user instructions override all of these.

## 6. Config file format

| Format | Comments | Hand editing | Typed schema | Rust support | Fit for Harutal |
|---|---|---|---|---|---|
| **TOML** | Yes | Excellent for flat/tabular config | Yes (`serde` + `toml`) | First-class: `toml`, `toml_edit` | **Recommended** for config, agents, MCP |
| YAML | Yes | Good, but whitespace/significant indentation and implicit typing footguns (e.g. unquoted colons) | Yes | Mature, but no format-preserving editor as strong as `toml_edit` | Required only for `SKILL.md` frontmatter (standard); DSH uses YAML for plugin config (`cordis.yml`) |
| JSON | No | Poor (no comments, trailing commas) | Yes | Good | Only where a tool requires it; not for hand-edited config |

TOML is also what [docs/agent-handbook.md](../agent-handbook.md) and [docs/vision.md](../vision.md) already require ("Configuration is plain TOML"), and Codex's user config is TOML (`~/.codex/config.toml`) ([Codex config basics](https://developers.openai.com/codex/config-basic)). Skills frontmatter stays YAML because the Agent Skills standard mandates it; sessions stay JSONL.

`~/.harutal/config.toml` (illustrative, not a complete schema):

```toml
version = 1

[skills]
extra_paths = []
scan_ancestors = true
agent_authoring = "ask"          # "off" | "ask" | "project" | "user"
description_max_chars = 500
max_skill_bytes = 1048576

[instructions]
max_bytes = 65536
max_source_bytes = 1048576
files = ["AGENTS.md"]
local_files = ["AGENTS.local.md"]
fallback_files = ["CLAUDE.md", "CLAUDE.local.md"]

[providers.openai]
base_url = "https://api.openai.com/v1"
credential = "credential:openai-api-key"

[runtime]
permission_mode = "workspace-write"
```

`~/.harutal/agents/<name>.toml`:

```toml
version = 1
description = "Implements features in the workspace"
model = "openai/gpt-5"            # route/model id from the model registry
prompt_file = "prompts/implementer.md"  # or prompt = """..."""
skills = ["*"]                    # allow list or "*"
mcp_servers = ["github"]
permission_mode = "workspace-write"

[limits]
max_steps = 50
max_program_seconds = 120
```

`~/.harutal/mcp.toml`:

```toml
version = 1

[servers.github]
transport = "stdio"
command = "npx"
args = ["-y", "@modelcontextprotocol/server-github"]
env = { GITHUB_TOKEN = "credential:github-token" }

[servers.docs]
transport = "http"
url = "https://example.com/mcp"
```


## 7. GUI edits and hand edits coexisting

The file on disk is the single source of truth; the GUI is a structured editor over the same TOML documents.

1. **Format-preserving writes.** Load and mutate with `toml_edit` (`DocumentMut`), which "allows you to parse and modify toml documents, while preserving comments, spaces and relative order of items" ([toml_edit docs](https://docs.rs/toml_edit/latest/toml_edit/)). Change only the keys the user touched; never serialize the full config from structs back to disk. Preserve unknown keys so a newer config or hand-added experimental key is not deleted. Known limitation: `toml_edit` does not preserve dotted-key order or a missing trailing newline ([toml_edit limitations](https://docs.rs/toml_edit/latest/toml_edit/#limitations)).
2. **Atomic writes.** Write to a temporary file in the same directory, fsync, rename over the target, fsync the directory; preserve file mode. Create `config.toml` with only `version = 1` plus the changed key when it does not exist.
3. **Optimistic concurrency.** Remember the SHA-256 of the bytes (and mtime) last read. On save, re-read the file:
   - unchanged hash → apply the pending key edits with `toml_edit`, write atomically, update hash;
   - changed hash, disjoint keys → re-parse the latest document, re-apply the pending single-key edits, write;
   - changed hash, same key changed externally → do not overwrite; show a conflict (keep hand edit, keep GUI edit, or open both in a diff).
4. **External-edit watching.** Watch the config file's parent directory (not just the file, because atomic replace changes the inode) and project config/skills roots with the `notify` crate and a debouncer; ignore events whose resulting hash equals the GUI's own last write. On a parse/validation error, keep the last-good config in memory, show the error in the GUI, and never overwrite the broken file. `notify` documents platform caveats (network filesystems, WSL2, `/proc`/`/sys`, large directories) where `PollWatcher` is the fallback ([notify docs](https://docs.rs/notify/latest/notify/)).
5. **Defaults are not materialized.** "Reset to default" removes the key from the writable layer; untouched settings stay absent from the file so hand-written files stay minimal. The GUI renders provenance per value from the resolution engine.
6. **Live vs restart.** Each schema field declares whether it applies live or needs a restart (handbook requirement). Live fields (theme, default model selection, skill paths, permission default) apply on reload; restart fields (home path, runtime binary location) show a pending-restart badge. Config write failures are surfaced as typed, actionable errors.
7. **Project config edits.** The GUI writes to `~/.harutal/config.toml` by default. Editing project config is an explicit action available only in a trusted workspace; it uses the same `toml_edit` path on `<project>/.harutal/config.toml`.

## 8. Schema, versioning, and migrations

- **Mandatory `version = 1`** at the top of every standalone Harutal TOML document (`config.toml`, each `agents/<name>.toml`, `mcp.toml`). This follows the handbook rule for `config.toml` and gives each file kind an independent migration chain. A missing `version` is a load error with a hint to add `version = 1`.
- **Future versions are refused, not guessed.** If `version > current`, load the file read-only (or refuse to load with a clear message) and disable GUI writes to it so an older app never truncates a newer config. Show "created by a newer version of Harutal".
- **Migrations run on read.** Parse the minimal document, run pure functions `vN -> vN+1` on `DocumentMut` so comments, ordering, and unknown keys survive, set `version` to the new value, validate, back up the original to `~/.harutal/backups/` with a timestamp, then atomically write. Log the migration in diagnostics; never run a migration on a file that fails validation.
- **Lossless by construction.** Migrations may rename, move, or add keys, but must not drop unknown keys or user data. Keep a fixture test per migration with an exact round-trip/expected output, plus tests that a current-version file is untouched. Do not auto-downgrade.
- **One schema source of truth.** Each setting carries: type, default, scope (global/agent/session), description, validation, live/restart flag, and GUI control metadata. The GUI renders settings from this schema; the parser/validator and the GUI do not maintain separate lists ([agent-handbook.md](../agent-handbook.md); [architecture.md](../architecture.md)).
- **Unknown keys.** Preserve them on write and surface them as warnings in diagnostics ("unrecognized key `x.y`") rather than silently ignoring or deleting them. A typo must not be silently dropped.

## 9. Agent-authored skills

Self-authored skills are a supported workflow but not an automatic trust grant ([architecture.md](../architecture.md#skills-and-instructions)). Proposed model:

### 9.1 Authoring flow

1. **Write request.** The agent calls a host binding `skills.create` / `skills.update` (or writes files under a skill root). The host intercepts writes to skill roots and treats new/modified skills from an agent as **staged**, never immediately active.
2. **Validation gate.** Reject (with an actionable error) on: unparseable YAML frontmatter; missing/empty `name` or `description`; name not kebab-case; name not matching directory; invalid invocation booleans; path traversal or symlink escaping the skill directory; oversized files/bundles (e.g. `SKILL.md` >1 MiB, bundle >10 MiB, >200 files); disallowed file types (executables flagged, not executed). Warn (do not reject) on: `description` >1024 chars, `SKILL.md` >500 lines or >5,000 tokens recommended, unknown frontmatter fields, name >64 chars. The validator should mirror the Agent Skills spec and `skills-ref` checks ([specification](https://agentskills.io/specification); [skills-ref](https://github.com/agentskills/agentskills/tree/main/skills-ref)).
3. **Staging.** Write the validated bundle to a staging area outside the active discovery roots: `~/.harutal/skills/.staging/<name>/` for user scope or `<project>/.harutal/skills/.staging/<name>/` for project scope (skipped by discovery, like DSH skips `.system`). Record a provenance row.
4. **User approval.** The GUI shows a notification with the full `SKILL.md`, a list of bundled scripts/references/assets (scripts highlighted), and the provenance (which agent/session authored it). The user chooses the target scope (project native `.harutal/skills` or user `~/.harutal/skills`), can edit the content, then approves or rejects. Approval is a logged session/app event.
5. **Promotion.** On approval, atomically rename the staged directory into the chosen active root. The skill watcher invalidates the catalog; the next step appends a replacement catalog message. The approval ledger records the skill's canonical path, content hash (of `SKILL.md` plus a manifest hash of bundle files), scope, approver, and timestamp in `~/.harutal/state/skill-approvals.jsonl`.
6. **Re-approval on change.** Any later content change (agent or human) changes the hash. For agent-authored skills, a mismatched hash returns the skill to **pending** (excluded from model-invocable catalog) until re-approved; the GUI marks it "modified since approval". Hand-authored skills in trusted roots are active without this ledger.

### 9.2 Provenance

Store machine-readable provenance in the standard `metadata` map using unique flat keys (the spec allows a string-to-string map; flat keys stay spec-compliant) ([specification § metadata](https://agentskills.io/specification#metadata-field)):

```yaml
---
name: release-checklist
description: Produce release notes and a checklist for a version bump. Use when preparing a release.
metadata:
  harutal.origin: agent
  harutal.created-by: implementer
  harutal.session: 01J...
  harutal.created-at: "2026-12-21T22:00:00Z"
---
```

Do not make provenance fields required for hand-written or third-party skills; absence means "human/external".

### 9.3 Scope and permission rules

- **Default target scope:** project native `.harutal/skills` (workspace-local, reviewable in git); user may promote to `~/.harutal/skills` in the approval dialog. Agent authoring to user scope requires an explicit setting (`skills.agent_authoring = "user"` or per-approval choice), never silent.
- **Config switch:** `skills.agent_authoring` = `off` (agent writes rejected), `ask` (default; stage + approval), `project` (auto-approve project-scope skills in a trusted workspace), `user` (allow user-scope staging with approval). The setting is schema-defined and visible in the GUI.
- **Existing skills:** agents cannot silently overwrite user or bundled skills; writes to them are staged/denied and require explicit user approval. A write to a project skill follows workspace-write permission, but if the agent is the author, the approval rule above still applies before model invocation.
- **Scripts and tools:** bundled scripts never run automatically; they execute through the normal code-mode tool pipeline with policy, approval, and sandbox. `allowed-tools` is experimental and must not bypass Harutal policy. `compatibility` is informational.
- **Prompt-injection boundary:** skill bodies are instructions to the model, but Harutal's system/developer/user instructions and policy rules outrank them; wrap loaded skill bodies in `<skill_content>` with escaped attributes/descriptions, keep skill content out of permission decisions, and protect activated skill content from compaction where the compaction policy allows ([client guide § Step 5](https://agentskills.io/client-implementation/adding-skills-support)).

## 10. Recommendations summary

1. Adopt the Agent Skills format unchanged for `SKILL.md` and directory bundles; support standard fields plus `disable-model-invocation` and `user-invocable`.
2. Scan project `.harutal/skills` and `.agents/skills`, user `~/.harutal/skills` and `~/.agents/skills`, custom paths, and bundled skills with the rank table in § 5.3; project wins over user; warn on shadowed names.
3. Load `AGENTS.md` as a user-global chain (`~/.harutal/AGENTS.md`, `~/.agents/AGENTS.md`) plus a project chain from nearest `.git` root to cwd; per-chain 64 KiB budget; touch-driven nested refresh; escape reminder delimiters.
4. Use `~/.harutal/config.toml` (TOML, `version = 1`), separate `agents/<name>.toml` and `mcp.toml`, OS-keychain credentials with `secrets/` fallback, JSONL sessions, and a rebuildable `cache/`.
5. Gate project config, project agents, project MCP, and project skills on workspace trust.
6. Edit TOML through `toml_edit` only, with atomic writes, hash-based conflict detection, file watching, unknown-key preservation, and no default materialization.
7. Run versioned, lossless migrations on read with backups; refuse future versions read-only.
8. Stage agent-authored skills with validation, provenance, GUI approval, and content-hash-bound approval records; default to project scope.

## Open questions

1. **Project config filename:** adopt `.harutal/config.toml` (symmetric with home) or keep the architecture sketch's single `.harutal.toml`? If the latter, do project agents/MCP live in inline tables or in `.harutal/` anyway?
2. **Monorepo skill discovery:** scan only the project root (DSH behavior) or walk every directory from cwd up to the repo root (Codex behavior)? Ancestor scanning is more useful but increases watcher/path count.
3. **Flat `<name>.md` skills:** support DSH's flat-file extension for compatibility, or directory bundles only (Agent Skills spec)?
4. **`CLAUDE.md` fallback:** default on (when no `AGENTS.md` in that directory) or off? Should `AGENTS.local.md` be on by default?
5. **`AGENTS.md` refresh:** touch-driven + resume reconciliation (DSH) only, or also watch files with `notify` for external edits?
6. **Agent-authored skill approval:** always require approval, or allow auto-activation of project-scope skills in trusted workspaces (`skills.agent_authoring = "project"`)? What is the default target scope?
7. **Approval ledger format/location:** `~/.harutal/state/skill-approvals.jsonl` vs a TOML ledger; should approvals be per-machine only (recommended) or exportable?
8. **Config versioning granularity:** one `version` per file kind (`config`, `agent`, `mcp`) or a single shared schema version across all Harutal TOML files?
9. **Native project skills:** support `.harutal/skills` in addition to `.agents/skills`, or only the cross-client root at project level?
10. **Claude/DSH frontmatter aliases:** accept `whenToUse` (DSH) and `when_to_use` (Claude), and which Claude-specific fields (e.g. `argument-hint`, `model`) should Harutal interpret vs ignore?
