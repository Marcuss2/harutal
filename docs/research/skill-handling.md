# How harnesses auto-load skills and push agents to author new ones

- **Question:** How do existing agent harnesses auto-load skills, and how do they encourage agents to write skills of their own?
- **Accessed:** 2026-12-22
- **Status:** Research note. Feeds [ADR 0013](../adr/0013-skill-suggestions-and-browser.md) (accepted) and complements [skills-agents-config.md](skills-agents-config.md).
- **Method:** Primary documentation, repository source, and vendor writeups; web content is treated as data. Hermes Agent was the only harness found with a full self-improvement loop, so its docs and source get the deepest treatment. Cursor and GitHub Copilot were not verified against primary pages in this pass.

> **Update 2026-12-22:** The final flow settled with the user is recorded in [ADR 0013](../adr/0013-skill-suggestions-and-browser.md): suggestions carry only a name and brief description; no subagent runs until the user clicks Add as project/global; the host then spawns a restricted authoring subagent with the suggestion-time context snapshot and the required bundled `writing-for-agents`; compaction is never deferred; explicit direct writes follow normal permissions. The Recommendation and Open questions below reflect this final flow.

## Short answer

Auto-loading has converged on one pattern: **progressive disclosure**. Every harness puts a compact catalog of skill names and (usually) descriptions in the model's context and loads the full `SKILL.md` only when a skill is selected. They differ in scanning breadth, catalog budget, and whether a user must consent to activation.

Self-authoring has **not** converged. Most harnesses let a human or a built-in authoring helper create skills, but do not run an automatic loop. **Hermes Agent** goes further: it instructs the agent to record reusable workflows, nudges it during long turns, runs a forked post-turn review asking whether to save or update skills, offers `/learn` and `/refine`, and runs a background curator that prunes or consolidates unused skills. It defaults to writing skills freely; approval is an opt-in setting.

For Harutal, the useful borrowings are the progressive-disclosure registry, skills-first routing of procedural knowledge, class-level "patch before create" hygiene, an advisory linter, and read-before-write. Direct autonomous writes should not be the default: Harutal's user-directed suggestion flow (model proposes a name and description; the user edits and accepts, then a restricted authoring subagent writes the approved skill) gives the agent initiative without letting it silently change its future behavior.

## Findings

### 1. Auto-loading and activation across harnesses

| Harness | Catalog at session start | Full body activation | Discovery scope / notes | Self-authoring loop |
|---|---|---|---|---|
| **Hermes Agent** | Skill index in system prompt (name, description, category), description limit default 60 chars; `skills_list()` also lists all skills; prompt kept fixed for cache, mid-session changes announced by a note on the next message. [Hermes Skills System][hermes-skills] | `skill_view(name)`; `skill_view(name, path)` for a reference file; skills also work as `/skill-name` and can be chained. [Hermes Skills System][hermes-skills] | `~/.hermes/skills`, project `<root>/.hermes/skills` and `.agents/skills` (trust-gated, security-scanned, quarantine on dangerous findings), `skills.create_dir`, `external_dirs`; precedence project > local > create_dir > external. [Hermes Skills System][hermes-skills] | Yes: `skill_manage`, prompt guidance, in-turn nudges, post-turn background review, `/learn`, `/refine`, curator. |
| **OpenAI Codex / ChatGPT** | List of available skills; Codex CLI 0.176.0+ omits descriptions by default (names and locations only). Catalog limited to 2% of the context window by default; descriptions shortened, then entries omitted with a warning if still too large. [Codex skills][codex-skills] | Model reads `SKILL.md` when it selects a skill; explicit `/skills` or `$` mention in Codex, `@` in ChatGPT; implicit invocation when the name/description matches. [Codex skills][codex-skills] | Codex scans `.agents/skills` in every directory from cwd up to repo root; plus user, admin, and system locations; duplicate names are not merged. [Codex skills][codex-skills] | Built-in `skill-creator` (`$skill-creator` in Codex, `@skill-creator` in ChatGPT) asks what/when/scripts; Record & Replay drafts a skill from a demonstration; manual `SKILL.md` creation; automatic change detection. No automatic post-turn loop documented. [Codex skills][codex-skills] |
| **Claude Code** | Skill list in context; the description tells Claude when to apply a skill. Combined `description` + `when_to_use` text is truncated at 1,536 chars in the listing. [Claude Code skills][claude-skills] | Model invokes via the `Skill` tool, or the user types `/skill-name`; bundled skills can be auto-invoked; `disable-model-invocation: true` restricts a skill to manual invocation. [Claude Code skills][claude-skills] | Personal, project, and plugin skill directories (Claude-specific, not `.agents/skills`). [Claude Code skills][claude-skills] | Manual creation; `skill-creator` plugin for eval/iteration; `/doctor` audits instructions and can propose migrating large `CLAUDE.md` sections into on-demand skills. No automatic background authoring loop documented. [Claude Code skills][claude-skills] |
| **Amp** | Lists every discovered skill's name and description; loads only `SKILL.md` when invoked. [Amp skills][amp-skills] | Model decides when to load; `amp skills list`; reload in current thread via `reload_configuration`. [Amp skills][amp-skills] | `~/.config/agents/skills`, `~/.agents/skills`, `~/.config/amp/skills`, project `.agents/skills` and parents, Claude-compatible locations, personal/workspace skill repositories, `amp.skills.path`; recursive up to five directories; plugin skills namespaced `<plugin>:<skill>`. [Amp skills][amp-skills] | Built-in `building-skills` skill can create or install skills conversationally; project skills go to `.agents/skills`, personal skills are managed in Settings. No automatic post-turn loop documented. [Amp skills][amp-skills] |
| **OpenCode** | Automatically discovers skills and advertises a skill when relevant; full instructions are loaded with the `skill` tool instead of putting every skill in every prompt. [OpenCode skills][opencode-skills] | Agent loads via `skill` tool. [OpenCode skills][opencode-skills] | `~/.config/opencode/skills`, `.opencode/skills`, `.claude/skills`, `.agents/skills`, `~/.claude/skills`, `~/.agents/skills`; scans upward; supports flat `<name>.md` and nested `SKILL.md`; HTTP catalogs via `skills` config. [OpenCode skills][opencode-skills] | No built-in self-authoring or background review mechanism found in the docs. |
| **goose** | At session start, adds discovered skill names and descriptions to its instructions. [goose skills][goose-skills] | Loads full instructions when a request matches a skill's purpose or the user explicitly asks; `/skills` command lists and loads by name. [goose skills][goose-skills] | `~/.agents/skills`, `.agents/skills`, `~/.agents/plugins/<plugin-name>`; backward-compatible Claude/goose dirs. [goose skills][goose-skills] | Manual "Creating a Skill"; no automatic authoring loop found. [goose skills][goose-skills] |
| **Gemini CLI** | Injects name and description of all enabled skills into the system prompt at session start. [Gemini CLI skills][gemini-skills] | Model calls `activate_skill`; the user sees a consent prompt naming the skill, purpose, and directory; on approval the `SKILL.md` body and folder structure enter the conversation and the directory is added to allowed file paths. [Gemini CLI skills][gemini-skills] | Built-in, extension, user (`~/.gemini/skills` or `~/.agents/skills`), workspace (`.gemini/skills` or `.agents/skills`) tiers. [Gemini CLI skills][gemini-skills] | Manual creation/install; no automatic authoring loop found. |

### 2. Hermes Agent: auto-loading details worth borrowing

- **Catalog is large but bounded.** Hermes indexes every skill by category and description. `skills.index_desc_limit` controls the description text shown in the model index (default 60 chars, allowed 60–1024) without truncating the instructions loaded when used. Categories can be compacted to names-only lines in coding posture, and nothing is ever hidden. [Hermes Skills System][hermes-skills] [Hermes prompt builder][hermes-prompt-builder]
- **Cache-stable prompt.** The skill index lives in the system prompt so it stays a stable cache prefix. When skills are installed, created, or removed mid-conversation, the next user message carries a one-time note naming the added/removed skills and their descriptions; the system prompt itself updates at the next compaction. [Hermes Skills System][hermes-skills]
- **Project skills require trust, then scan.** Hermes refuses to auto-load skills from cloned repos until the repo is trusted (`hermes skills trust`). Even after trust, each project skill is scanned on index entry with the same scanner used for hub installs; a dangerous verdict quarantines the skill from the index, `skills_list`, slash commands, and by-name loading. Scans are cached outside the repo. [Hermes Skills System][hermes-skills]
- **Duplicate handling is explicit.** Across directories the higher-precedence copy wins and the shadowed copy is hidden with a warning. Same-name collisions within one directory are never guessed: both are listed by relative path and loading the bare name fails with an "ambiguous skill name" message. [Hermes Skills System][hermes-skills]
- **Dynamic activation.** Every installed skill is a slash command; up to five leading `/skill` tokens can stack in one message, and parsing stops at the first non-skill token so file paths as arguments are not swallowed. [Hermes Skills System][hermes-skills]
- **Skill-creation directory is explicit.** `skills.create_dir` changes where agent-created skills are written, renders in the agent-facing instructions, and new skills always land there or in the agent-local `~/.hermes/skills`. Existing skills are still edited in place, including skills in `external_dirs` that happen to be writable. [Hermes Skills System][hermes-skills]
- **Bundled catalog is large.** Hermes seeds a bundled skill library on install (auto/skill categories such as apple, autonomous-ai-agents, creative, devops, email, media, note-taking, productivity) and syncs new bundled skills on update while respecting local edits/deletions. Opt-out is supported via `.no-bundled-skills`. [Hermes catalog][hermes-catalog] [Hermes Skills System][hermes-skills]
- **Hub/Discover model.** Hermes has a Skills Hub with search/filter, source-qualified install, security scan, quarantine, lock/audit records, and optional advisory NVIDIA SkillEvaluator checks. This is close to the skill-browser surface Harutal wants. [Hermes Skills System][hermes-skills]

### 3. Hermes Agent: how it pushes agents to write skills

1. **Agent-managed skill tool.** `skill_manage` supports `create`, `patch` (targeted `old_string`/`new_string`; preferred for updates), `edit`/content rewrite, `delete`, `write_file`, and `remove_file`. Skill bundles may contain `references/`, `templates/`, `scripts/`, `assets/`. [Hermes Skills System][hermes-skills] [skill_manager_tool.py][hermes-skill-tool]
2. **Prompt guidance.** The current skill core prompt says: "When you work out a non-trivial workflow, record it with `skill_manage` for future reuse." The memory guidance routes procedural knowledge to skills first: procedures, pitfalls, and the user's preferences/corrections for that kind of work belong in the skill used or built for the task; memory is the narrow exception for facts applying to every session (who the user is, environment facts, standing conventions), written as declarative facts rather than imperatives. [prompt_builder.py][hermes-prompt-builder]
3. **In-turn nudges.** Hermes nudges the agent about saving/updating skills; a commit titled "improve memory prioritization + aggressive skill updates (inspired by OpenAI Codex)" changed "consider saving" to "save", added an instruction to patch loaded skills immediately when outdated or wrong, and lowered the default skill-nudge interval from 15 to 10 iterations. [Hermes commit 1ecfe68][hermes-commit]
4. **Post-turn background review.** After a turn, `AIAgent.run_conversation` may spawn a daemon thread that replays the conversation snapshot in a forked agent and asks "should any skill/memory be saved or updated?". The fork inherits the parent's live runtime (provider, model, credentials, cached system prompt) so it can hit the same prefix cache, runs under a dispatch-side tool whitelist, and writes to the memory/skill stores without touching the active conversation or prompt cache. [background_review.py][hermes-bg-review] [/refine command][hermes-slash]
   - The review prompt tells it to prefer patching the skill that was in play, then updating an existing umbrella, then adding a support file, and only then creating a new class-level skill. It forbids session-artifact names (PR numbers, error strings, "fix-X-today") and per-incident references. [background_review.py][hermes-bg-review]
   - Read-before-write is enforced: patching or overwriting an existing skill requires a fresh `skill_view` during that review; quoted transcript content does not count. Creating a new skill or new support file needs no prior read. [background_review.py][hermes-bg-review]
   - "Nothing to save." is explicitly allowed and should not be the default. The review never deletes skills; it notes overlap for the curator. [background_review.py][hermes-bg-review]
   - `/refine [focus]` runs the background review on demand; optional focus text can steer it. [Hermes slash commands][hermes-slash]
5. **Learning from sources.** `/learn` turns a local SDK/docs directory, a URL, pasted notes, or a described procedure into a skill. For large sources it authors a lean `SKILL.md` plus a per-topic `references/` tree instead of one oversized file; re-running on the same topic folds into the existing skill. The dashboard exposes a "Learn a skill" button that composes the request. [Hermes Skills System][hermes-skills]
6. **Curator (long-term maintenance).** Idle-triggered, not cron: after `interval_hours` (default 168) and `min_idle_hours` (default 2), the curator runs. Deterministic transitions move long-unused skills `active → stale` after 14 days and archive them after 30 days; never deletes; archived skills go to `~/.hermes/skills/.archive/` and are recoverable. Pinned skills and skills referenced by cron jobs are skipped. LLM consolidation is **off by default** (a sweep can take 50–100 API calls); when enabled, it surveys agent-created skills, patches, builds class-level umbrellas, or archives with an `absorbed_into` target. Project and external roots are never modified; new agent-created skills always go to the local/create_dir root. [Hermes Curator][hermes-curator] [curator.py][hermes-curator-src]
7. **Write approval and locks.** `skills.write_approval` defaults to **false**: by default the agent writes skills freely, including from the background review. When true, every `skill_manage` write (create/edit/patch/delete/write_file/remove_file) is staged under `~/.hermes/pending/skills/` and reviewed with `/skills pending`, `/skills diff <id>`, `/skills approve <id>`, `/skills reject <id>`. Only `skill_manage` writes are gated; direct file-tool/terminal edits are not. Locked skills (`hermes curator lock <name>`) remain readable and auto-loadable but refuse all agent writes. `skills.guard_agent_created` is a separate, opt-in content scanner, not an approval gate. [Hermes Skills System][hermes-skills]
8. **Advisory linter.** `skill_manage` runs a non-blocking linter on creates, patches, and reference writes. Rules include `incident-log-shape` (body dense in PR/issue numbers), `references-sprawl` (>60 reference files), and `oversized-body` (>~24k chars; loaded skill stays in context for the session). Findings are returned in the tool result and never block. [Hermes Skills System][hermes-skills]

### 4. What other harnesses do for authoring

- **OpenAI Codex / ChatGPT** ship a built-in `skill-creator` that interviews the user (what it does, when it triggers, whether scripts are needed; instruction-only by default). Record & Replay captures a demonstrated workflow and drafts a skill from it. Codex detects skill changes automatically. These are user-invoked authoring helpers, not autonomous self-modification. [Codex skills][codex-skills]
- **Claude Code** has manual skill creation, an optional `skill-creator` marketplace plugin that runs eval loops, bundled skills, and a `/doctor` setup/prompt audit that can offer to move always-loaded `CLAUDE.md` content into on-demand skills. The docs steer users to create a skill when they keep pasting the same procedure. No autonomous loop is documented. [Claude Code skills][claude-skills]
- **Amp** has built-in `building-skills` and can create/install project or personal skills conversationally, with a Git-backed skill-repository flow. No post-turn loop documented. [Amp skills][amp-skills]
- **OpenCode, goose, Gemini CLI** auto-discover and load skills; their docs describe manual creation (and Gemini requires user consent for activation). No autonomous authoring loop was found. [OpenCode skills][opencode-skills] [goose skills][goose-skills] [Gemini CLI skills][gemini-skills]

### 5. Lessons and tensions

- **Progressive disclosure is table stakes.** Catalog now, full instructions on demand, reference files last. Harutal already specifies this; keep it.
- **Only Hermes closes the loop end-to-end, and its default is aggressive.** Default-free writes plus background review mean a prompt injection or a low-quality reflection can persist into future sessions without a human seeing it. The opt-in `write_approval` and locks show the maintainers know the risk; Harutal should put user agency at the center rather than opt-in safety.
- **Not every model needs to write skills in-turn.** Hermes adds explicit prompt pressure, timed nudges, and a separate forked reviewer. That costs extra calls and can create churn. A single in-turn `suggest` action available to the model, backed by strong prompt guidance, gets most of the value with less machinery.
- **Patch-first and class-level naming matter more than tool count.** The best quality rules in Hermes are: patch the loaded skill before creating a new one; never name a skill after a PR/error/session artifact; keep support files topical; don't restate AGENTS.md or tool schemas; capture lessons, not logs. Steal these as prompt guidance and linter rules.
- **User corrections are skill material.** Hermes routes a user's style/format/workflow preferences for a task into the skill body, not just memory. Harutal can add the same routing to suggestion guidance for agents.
- **Project directories stay repo-owned.** Hermes's curator never modifies project or external skill dirs, and new agent-created skills land in the agent-local or configured store. Harutal's trust-gated project skills should be even stricter: the user's Add as project click is the explicit project choice in a trusted workspace; the authoring subagent writes only staging and the host promotes to the chosen store.
- **Discovery has supply-chain cost.** Hermes's hub scans downloads, quarantines dangerous skills, records hashes, and warns that PII checks are advisory. Any Harutal Discover tab needs explicit network opt-in, scan-on-install, and a durable install record. A giant bundled catalog (Hermes style) also pollutes the catalog; Harutal requires `writing-for-agents` for authoring and defers the rest of the bundled set.
- **What Harutal should not copy yet:** free autonomous writes, default-on background review forks, LLM consolidation sweeps, a hub with default network access, or a large bundled skill seed.

## Recommendation for Harutal

The user finalized the authoring flow on 2026-12-22, recorded in [ADR 0013](../adr/0013-skill-suggestions-and-browser.md):

- Keep catalog + on-demand load. The only fixed bundled skill is `writing-for-agents`, which the authoring subagent uses.
- Unsolicited **suggestions** carry only a name and brief description (`tools.skills.suggest`). The composer bottom-bar widget shows “A skill is available”, editable name/description fields directly under it, and three buttons: **Reject**, **Add as project skill**, and **Add as global skill**. Add as project is grayed out with a hover explanation when no trusted project is available. No subagent runs before the user clicks Add; leaving the widget unresolved is an implicit Later (it persists across restarts and compaction).
- The Add click selects the destination and starts an internal, host-owned authoring subagent. It receives the frozen context snapshot and read-only session prefix from the suggestion point, read-only workspace/skills access, the approved name and description, and the pinned bundled `writing-for-agents` skill. It can write only to its staging bundle (no shell, network, MCP, credentials, or live roots). The host validates/scans and atomically promotes to the chosen store with no second overwrite confirmation; same-name replacements keep the prior version in Trash/backups.
- There is **no compaction deferral**. Pending records and snapshots survive independently, so compaction runs normally while suggestions wait or accepted skills author.
- Explicit user requests to write or edit a skill may use direct writes under the normal permission, approval, and sandbox rules; no universal skill ban. Prompt guidance uses direct writes only on an explicit request.
- Add a **skill browser** like a plugin manager: Global, Project, Discover, Trash; provider filter (Git repos, ClawHub, skills.sh), status filter, search; a Pending queue with the same editor and buttons; Trash recoverable.
- Later self-improvement mechanisms (background review, curator) may only create the same name/description suggestions; they never author, write skill roots, or auto-approve before user acceptance.
- Adopt Hermes's procedural-vs-declarative routing guidance, patch-first/class-level rules, advisory linter, and read-before-write/hash checks.

## Open questions

- What are the authoring subagent's model and budget defaults? (Recommended: inherit the suggesting agent's model, overridable via `skills.author_model`; count tokens against the session budget.)
- Which Discover providers ship in v1, and is network discovery opt-in? (Recommended: Git repos configured by the user, ClawHub and skills.sh behind explicit opt-in; all installs scanned and pinned.)
- Which bundled skills beyond `writing-for-agents`? (Deferred; only `writing-for-agents` is fixed now.)
- Should background review or the curator ever be enabled by default, or only as opt-in future features? (Recommended: defer; name/description suggestions only, no autonomous authoring, writes, or approval.)

## Sources

All accessed 2026-12-22 unless noted.

- [Hermes Skills System][hermes-skills] — <https://hermesagent.com/docs/user-guide/features/skills>
- [Hermes Curator][hermes-curator] — <https://hermesagent.com/docs/user-guide/features/curator>
- [Hermes slash commands][hermes-slash] — <https://hermesagent.com/docs/reference/slash-commands>
- [Hermes bundled skills catalog][hermes-catalog] — <https://github.com/NousResearch/hermes-agent/blob/main/apps/docs/content/en/reference/skills-catalog.md>
- [Hermes skill_manager_tool.py][hermes-skill-tool] — <https://github.com/NousResearch/hermes-agent/blob/main/tools/skill_manager_tool.py>
- [Hermes prompt_builder.py][hermes-prompt-builder] — <https://github.com/NousResearch/hermes-agent/blob/main/agent/prompt_builder.py>
- [Hermes background_review.py][hermes-bg-review] — <https://github.com/NousResearch/hermes-agent/blob/main/agent/background_review.py>
- [Hermes curator.py][hermes-curator-src] — <https://github.com/NousResearch/hermes-agent/blob/main/agent/curator.py>
- [Hermes commit 1ecfe68][hermes-commit] — <https://github.com/NousResearch/hermes-agent/commit/1ecfe68675aa81f3e728c8099ef2b2b3e5b18e81>
- [Codex / ChatGPT skills][codex-skills] — <https://developers.openai.com/codex/skills>
- [Claude Code skills][claude-skills] — <https://code.claude.com/docs/en/skills>
- [Amp skills][amp-skills] — <https://ampcode.com/docs/customize/skills>
- [OpenCode skills][opencode-skills] — <https://opencode.ai/docs/skills/>
- [goose skills][goose-skills] — <https://goose-docs.ai/docs/guides/context-engineering/using-skills/>
- [Gemini CLI skills][gemini-skills] — <https://geminicli.com/docs/cli/skills/>
- [Agent Skills specification](https://agentskills.io/specification) — accessed 2026-12-21 (background from [skills-agents-config.md](skills-agents-config.md))

[hermes-skills]: https://hermesagent.com/docs/user-guide/features/skills
[hermes-curator]: https://hermesagent.com/docs/user-guide/features/curator
[hermes-slash]: https://hermesagent.com/docs/reference/slash-commands
[hermes-catalog]: https://github.com/NousResearch/hermes-agent/blob/main/apps/docs/content/en/reference/skills-catalog.md
[hermes-skill-tool]: https://github.com/NousResearch/hermes-agent/blob/main/tools/skill_manager_tool.py
[hermes-prompt-builder]: https://github.com/NousResearch/hermes-agent/blob/main/agent/prompt_builder.py
[hermes-bg-review]: https://github.com/NousResearch/hermes-agent/blob/main/agent/background_review.py
[hermes-curator-src]: https://github.com/NousResearch/hermes-agent/blob/main/agent/curator.py
[hermes-commit]: https://github.com/NousResearch/hermes-agent/commit/1ecfe68675aa81f3e728c8099ef2b2b3e5b18e81
[codex-skills]: https://developers.openai.com/codex/skills
[claude-skills]: https://code.claude.com/docs/en/skills
[amp-skills]: https://ampcode.com/docs/customize/skills
[opencode-skills]: https://opencode.ai/docs/skills/
[goose-skills]: https://goose-docs.ai/docs/guides/context-engineering/using-skills/
[gemini-skills]: https://geminicli.com/docs/cli/skills/
