# ADR-0013: Agent-suggested skills, authoring subagents, and the skill browser

- **Status:** Accepted

> **Post-v1 (ADR 0017):** skills, suggestions, authoring, and the skill browser are not implemented in v1.
- **Date:** 2026-12-22
- **Deciders:** Harutal maintainers
- **Amends:** the self-authored-skills portion of [ADR 0005](0005-config-and-home-layout.md)
- **Amended by:** [ADR 0014](0014-agent-plugins-and-hooks.md) (project skill root is `.agents/skills`; user/state roots use XDG, ADR 0005)
- **Research:** [skill-handling.md](../research/skill-handling.md)

## Context

Harutal needs agent-authored skills without silently letting an agent rewrite its own future behavior. Research on Hermes Agent, OpenAI Codex/ChatGPT, Claude Code, Amp, OpenCode, goose, and Gemini CLI ([skill-handling.md](../research/skill-handling.md)) found that catalog-plus-on-demand loading is standard, but self-authoring is not: only Hermes runs a full self-improvement loop, and it defaults to writing skills freely with approval as an opt-in setting. Hermes does, however, show useful mechanics: procedural knowledge routed to skills rather than memory, patch-first and class-level skill hygiene, an advisory linter, read-before-write, and project directories kept repo-owned.

The user directed the authoring flow on 2026-12-22: while a turn is running, the model may at any moment suggest a skill with only a **name and brief description**. A non-modal widget in the composer bottom bar shows **“A skill is available”**; the name and description are editable directly under it, with three buttons: **Reject**, **Add as project skill**, and **Add as global skill**. No authoring subagent runs before the user accepts. When the user accepts, the host spawns a permission-limited internal authoring subagent that receives a frozen snapshot of the context at suggestion time, can read the session prefix and workspace, applies the bundled `writing-for-agents` skill with the user-set name and description, and writes the finished skill to the selected store. Main-session compaction is independent of suggestions and continues normally. The user also wants a skill browser like a plugin manager (Global skills, Project skills, Discover Skills, Trash; provider and status filters; search). Explicit user-requested direct skill writes are allowed when the agent has permission for the target; they are not categorically banned.

## Decision

- **Two authoring paths.** Unsolicited reusable knowledge goes through `tools.skills.suggest({ name, description })`; the model supplies only a name and brief description, never skill content. When the user explicitly asks the agent to write or edit a skill, the agent may write directly through normal tools under the ordinary permission, approval, and sandbox rules (see below).
- **Suggestion record and snapshot.** The host validates the name and description, records the suggestion, and captures a reproducible context snapshot at the suggestion point: `snapshot_seq` in the append-only session log plus the frozen projection of the suggesting agent's context at that point. Nothing is authored yet. Pending suggestions live at Data `pending/skills/<suggestion-id>/suggestion.json` (name, edited description, provenance, `snapshot_seq`, state) outside every discovery root; no subagent exists and no bundle is written before acceptance. Suggestions survive restarts and compaction.
- **Bottom-bar widget.** During or after a turn, a valid pending suggestion shows a non-modal widget anchored to the composer bottom bar: **“A skill is available”** (or “2 skills are available”). Directly under it are editable **Name** and **Description** fields and exactly three buttons: **Reject**, **Add as project skill**, and **Add as global skill**. Edits persist to the suggestion record and are used verbatim by the authoring subagent. Validation follows Agent Skills frontmatter rules (name 1–64 chars lowercase letters/digits/hyphens, description 1–1024 chars); invalid fields show an inline error and disable both Add buttons. The widget never steals focus or opens a modal; it has no default target and no Later button (leaving it untouched is later; it persists).
- **Three buttons.** **Reject** removes the pending suggestion and records the rejection in the ledger. **Add as global skill** is always available and targets the Data-root `skills/<name>/` (`$XDG_DATA_HOME/harutal/skills/`). **Add as project skill** is disabled (grayed out) with a hover/tooltip explanation when there is no active project workspace, the workspace is not trusted, or the project skill root is otherwise unavailable (for example read-only); it targets `<active-workspace>/.agents/skills/<name>/`. Trust and store checks happen before enabling the button, not after.
- **Approval spawns the authoring subagent.** Only when the user clicks **Add as project skill** or **Add as global skill** does the host spawn an internal, host-owned `skill-author` subagent; the clicked target is the user's explicit approval of both authoring and destination. The subagent is not a teammate, is not listed on the task board, cannot be messaged, and cannot spawn agents. It receives:
  - the frozen context snapshot from the suggestion point (the suggesting model's messages/context at `snapshot_seq`) and read-only access to the session event log and blobs up to `snapshot_seq` (already redacted; never future events or credentials);
  - read-only access to the current workspace, the active skills catalog, and the target store's existing skills (so it can update a same-name skill rather than duplicate it);
  - the approved name and description and the bundled **`writing-for-agents`** skill as its pinned authoring guide; user overrides or copies of that skill do not change the authoring guide;
  - write access only to its staging directory Data `pending/skills/<suggestion-id>/bundle/`, and to nothing else — no live skill roots, workspace, config, memory, or session writes; no shell, network, MCP, credentials, user messaging, or further subagents. The host enforces this policy, not just the prompt.
  The subagent's token use counts against the session budget and is logged. Its output is a complete Agent Skills bundle (`SKILL.md` plus optional `references/`, `scripts/`, and `assets/`), not just a patch: it merges an update into the existing skill content when the target already has that name.
- **Validation, promotion, and overwrite.** The host validates the finished bundle (frontmatter, name/directory match, paths/symlink safety, size limits, supported file types), runs a secret/content security scan, and runs advisory lint (incident-log shape, oversized body, reference sprawl, missing when-to-use, near-duplicate). Validation, security, or policy failures block promotion, leave the destination untouched, and show the failure in the widget; the suggestion remains pending so the user can retry or reject. On success the host atomically promotes the staged bundle to the chosen target store. Once the user accepted, the skill goes there without a second confirmation: if a same-name skill already exists at the destination, the accepted result replaces it, with the prior version retained in Trash/backups. The approval ledger (State-root `skill-approvals.jsonl`) records suggestion id, target path/scope, bundle hash, previous hash when replacing, approver, and timestamp. Advisory lint findings never block promotion; they are recorded and shown on the installed skill row.
- **No compaction deferral.** Suggestions do not pause, defer, or otherwise alter automatic compaction reminders, hard-push enforcement, complete compaction, overflow recovery, or manual compaction. A pending suggestion is a tiny record with a saved `snapshot_seq`; the authoring subagent runs only after approval and gets its own frozen snapshot. `compaction.defer_on_skill_suggestion`, the `compaction/deferred` event, and the paused-compaction indicator are removed.
- **Direct authoring follows normal permissions.** There is no universal `use_skills_suggest` rejection of direct writes. When the user explicitly asks the agent to create or edit a skill, `fs.*`, `shell.exec`, MCP, or skill tools may write a live skill root if the agent has the required permission/approval for that path under the normal permission, approval, and sandbox rules. Skill writes are never auto-approved; an explicit target-path approval or standing grant is still required. Prompt guidance tells the agent to write directly only on an explicit user request and to use `skills.suggest` for unsolicited reusable knowledge. Directly written skills are validated when discovered or loaded; lint/scan results appear in the browser.
- **Skill browser.** A dedicated Skills page mirrors a plugin-manager layout: title, subtitle, tabs, filters, search, and list.
  - Tabs: **Global skills** (Data-root `skills/`, `~/.agents/skills`, `~/.skills`, custom `extra_paths`, and bundled skills), **Project skills** (trust-gated `.agents/skills` and plugin-bundled skills; ancestors when enabled; untrusted workspaces show a trust prompt), **Discover Skills**, and **Trash**.
  - A **Pending** count/badge and queue list unresolved suggestions, including those currently being authored after acceptance. Pending entries expose the same editable name/description and three buttons, plus a progress/error state while authoring. Store rows use statuses Enabled, Disabled, Stale, Locked, and Archived; search matches name, description, and tags.
  - Discover providers: **Git Repos**, **ClawHub**, **skills.sh** (provider interface; more later). Network discovery is off by default and only runs on an explicit search/refresh; installs are scanned, pinned to a bundle hash, and recorded in State-root `skill-installs.jsonl`; refresh checks for updates without overwriting local files.
  - Trash contains replaced or deleted user/project skills with restore and permanent delete (confirmation required). Prior versions replaced by an accepted suggestion are restorable.
  - Actions on installed rows: enable/disable, reload, open folder, reveal, export, lock/pin, change invocation policy, move to Trash, restore, review lint/scan results.
- **Bundled skills.** Foundation includes the embedded, read-only, versioned skill **`writing-for-agents`** at lowest precedence (rank 600). The authoring subagent uses the bundled copy, pinned by the host, together with the approved name and description; a user copy cannot replace it for authoring. Users can view or copy it to user skills but cannot edit the bundled asset. The rest of the bundled set is deferred and not part of this decision.
- **Future loops produce suggestions.** Background review and a curator (usage tracking, stale/archive, optional consolidation) are deferred. If added, they may only create the same suggestion records (name and description) through this flow and never start authoring, write skill roots, or auto-approve. No automatic deletion; Trash is recoverable.

## Consequences

- Agents can capture reusable knowledge in the moment without being able to silently persist behavior changes; the user controls both whether a skill is authored and where it lands. Rejected suggestions cost no authoring-subagent tokens.
- No compaction exception exists: the main session can compact while a suggestion waits or while an accepted skill is being authored, because the snapshot and accepted name/description are durable.
- The first authoring action happens only after explicit user acceptance. Once accepted, the result is placed in the chosen store, with no extra review step; prior versions remain recoverable.
- The host needs reproducible context snapshots from the append-only session log and an internal, tightly scoped authoring subagent with its own budget accounting.
- Direct user-requested writes keep the normal permission model honest: no separate skill prohibition, but no bypass of approvals or the sandbox.
- Shared and external skill roots remain read-only to the authoring subagent; only the host promotes to the explicitly chosen user/project native store.

## Alternatives considered

| Alternative | Why not chosen |
|---|---|
| Run the authoring subagent at suggestion time, before approval | Spends model cost and creates drafts the user did not ask for; the user wants only name and description until they accept. |
| Defer compaction while a suggestion is pending | Unnecessary once the suggestion is a small durable record with a saved snapshot and authoring runs after approval; avoids a model-controllable compaction brake and extra scheduler/UI states. |
| Main agent drafts the skill inline | Adds authoring tokens and latency to the main task context and forces either context preservation or deferral; the dedicated subagent reads the snapshot/session at its own cost. |
| Default target store with two buttons | Hides where the skill will live; project availability and trust differ by workspace. Explicit project/global buttons keep the user's choice visible. |
| Edit & Approve / preview before install | No content exists until after approval; the user can edit name/description first and inspect or edit the installed skill afterward. |
| Second overwrite confirmation | The Add click already authorizes the chosen destination; a prompt would add friction. Prior versions go to Trash/backups. |
| Permanently ban direct agent writes | Paternalistic and conflicts with an explicit user request; normal permissions and approvals can govern the write. |
| Large bundled skill library | Catalog/supply-chain cost; only `writing-for-agents` is required now, and the rest can be decided later. |

## References

- [skill-handling.md](../research/skill-handling.md) — accessed 2026-12-22
- [Hermes Skills System](https://hermesagent.com/docs/user-guide/features/skills) — accessed 2026-12-22
- [Hermes Curator](https://hermesagent.com/docs/user-guide/features/curator) — accessed 2026-12-22
- [OpenAI Codex / ChatGPT skills](https://developers.openai.com/codex/skills) — accessed 2026-12-22
- [Claude Code skills](https://code.claude.com/docs/en/skills) — accessed 2026-12-22
- [Agent Skills specification](https://agentskills.io/specification) — accessed 2026-12-21
- [ADR 0005](0005-config-and-home-layout.md), [ADR 0007](0007-agents-rlm-teams-compaction.md), [ADR 0008](0008-security-and-sandboxing.md)
