# ADR-0013: Agent-suggested skills, compaction deferral, and the skill browser

- **Status:** Proposed (direction set by the user; deferral bounds, default store, discovery opt-in, and bundled set await confirmation)
- **Date:** 2026-12-22
- **Deciders:** Harutal maintainers
- **Amends:** the self-authored-skills portion of [ADR 0005](0005-config-and-home-layout.md); compaction timing in [ADR 0007](0007-agents-rlm-teams-compaction.md)
- **Research:** [skill-handling.md](../research/skill-handling.md)

## Context

Harutal needs agent-authored skills without silently letting an agent rewrite its own future behavior. Research on Hermes Agent, OpenAI Codex/ChatGPT, Claude Code, Amp, OpenCode, goose, and Gemini CLI ([skill-handling.md](../research/skill-handling.md)) found that catalog-plus-on-demand loading is standard, but self-authoring is not: only Hermes runs a full self-improvement loop, and it defaults to writing skills freely with approval as an opt-in setting. Hermes does, however, show useful mechanics: procedural knowledge routed to skills rather than memory, patch-first and class-level skill hygiene, an advisory linter, read-before-write, and project directories kept repo-owned.

The user proposed a different authoring flow on 2026-12-22: while a turn is running, the agent can at any moment suggest a skill; a notification appears in the composer bottom bar (like the status/context bar in DSH); the user clicks it, sees the skill name and basic description, and decides. The suggestion suspends compaction until the next turn. The user also wants a skill browser analogous to the plugin manager (Global skills, Project skills, Discover Skills, Trash; provider and status filters; search) and a small set of bundled skills such as swarming and writing-for-agents.

## Decision

- **Suggest, never write directly.** In v1 the only agent authoring path is a host tool exposed in code mode, `tools.skills.suggest({...})`. A suggestion is an inert staged artifact; no live skill root, catalog, or bundled asset changes until the user approves it. Direct agent writes to live skill roots via `fs.*`, `shell.exec`, or MCP tools are rejected with a typed `use_skills_suggest` error (not overridable by standing grants); suggestions replace the earlier `skills.create`/`skills.update` authoring flow. `skills.agent_authoring` becomes `off` | `suggest` (default `suggest`); no auto-approval in v1.
- **Suggestion contents.** The model supplies a create or patch proposal: `name`, `description`, complete `SKILL.md` content (or a targeted patch against an existing skill), optional supporting files under `references/`, `scripts/`, and `assets/`, a short rationale, and a target-scope hint (`user` default; `project` only as a hint). For patches it names the existing skill and the base revision. The host validates frontmatter, names, paths, size, and symlink safety; runs an advisory linter (incident-log-shaped body, oversized body, reference sprawl, near-duplicate/overlap warnings); records provenance; and runs the content security scan.
- **Staging and duplicates.** Pending suggestions live at `~/.harutal/pending/skills/<suggestion-id>/` (metadata plus bundle) outside all discovery roots, survive restarts, and are listed by the skill browser. Limits prevent spam: at most 3 pending suggestions per turn by default and a configurable global pending cap; suggestions beyond the cap return a typed error. Patches record a base bundle hash; if the target changes before approval, promotion is refused as stale and the user can re-review or re-suggest. Approval binds to the bundle hash in `state/skill-approvals.jsonl`.
- **Bottom-bar notification.** When a suggestion is accepted by the host, the GUI shows a non-modal chip in the composer bottom bar (the bar also hosts permission mode, context pressure, model/agent, and send/stop): "A skill is available" (or "2 skills are available"), with the name and basic description revealed on click rather than in the bar. Clicking opens the review card: name, short description, target scope, rationale, provenance (agent/session/turn/step), full content preview or unified diff, supporting-file manifest, scan results, and advisory lint warnings. Actions: **Approve**, **Edit & Approve**, **Reject**, and **Later** (keep pending). The chip stays visible until resolved; a sidebar/session-row indicator also marks pending suggestions when the user is looking at another session, and an accessible live-region announcement is emitted. Native OS notifications remain opt-in.
- **Default target and safe roots.** Approval defaults to the user store `~/.harutal/skills`; the user may choose the project store `.harutal/skills` only in a trusted workspace. Approval never writes to bundled, `.agents/skills`, external, locked, pinned, or read-only roots; edits to project skills that a repository owns are a user choice, not an agent default. After approval the skill is atomically promoted and the catalog change is announced on the next model boundary. Rejected suggestions are removed from the queue (the bundle hash is recorded in the ledger); an approved skill deleted later can be restored from Trash.
- **Compaction deferral.** When a suggestion is created, the host defers automatic SelfCompact reminders and hard-push enforcement for that session for the remainder of the turn. Deferral ends early if the user resumes compaction, and otherwise at the earlier of (a) the next user turn, or (b) all suggestions from this turn being resolved. The suggestion is a durable artifact, so compaction never destroys the material needed to review it; later review is always possible. Deferral never disables the effective-input overflow guard, complete compaction at `complete_compact_tokens`, complete compaction forced by overflow, or manual `/compact` / "Full compaction". One deferral per turn; further suggestions do not extend it; the cap on pending suggestions bounds abuse. The host logs a `compaction/deferred` event (log-only) and the GUI shows "Compaction paused — skill suggestion pending" beside the context meter with a control to resume compaction or review the suggestion. Setting: `compaction.defer_on_skill_suggestion = true` (GUI-editable).
- **Skill browser.** A dedicated Skills page mirrors a plugin manager:
  - Tabs: **Global skills** (`~/.harutal/skills`, `~/.agents/skills`, custom `extra_paths`, bundled), **Project skills** (trust-gated project roots and ancestors; untrusted workspaces show a trust prompt), **Discover Skills** (network catalog), and **Trash** (recoverable archive).
  - Discover providers: **Git Repos**, **ClawHub**, **skills.sh** (provider interface; additional well-known endpoints later). Network discovery is opt-in and only runs on an explicit search/refresh; installs are scanned, pinned to a bundle hash, and recorded in the install ledger; refresh checks for updates without overwriting local edits and keeps backups.
  - A persistent **Pending suggestions** entry (`Suggested` status filter plus a count badge; the bottom-bar chip deep-links into it) shows unresolved proposals. Search and status filters (enabled, disabled, pending, stale, locked, archived) apply across lists.
  - Bundled skills carry a **Bundled** badge, are read-only, and offer "Copy to user skills" to edit. Trash items can be restored or permanently purged with confirmation. Updates show provenance and scan results.
- **Bundled skills.** Ship a small, curated, read-only set embedded with the app at the lowest precedence (rank 600): initial proposal `writing-for-agents`, `agent-swarming` (teams/RLM), `harutal-guide`, and `memory-usage`. They are versioned with the app, cannot be modified by agents, and can be disabled, overridden by a same-named user skill, or copied to the user store. No large bundled catalog like Hermes's.
- **Future loops produce suggestions.** Background review and a curator (usage tracking, stale/archive, optional consolidation) may be added later, but they only create suggestions through the same path and never write skill roots directly. No background review or LLM consolidation runs by default in v1. Trash is recoverable; no automatic deletion.

## Consequences

- Agents can capture reusable knowledge in the moment without being able to silently persist behavior changes. User review is cheap, non-blocking, and always available.
- A pending suggestion survives compaction, session restart, and the user not clicking during the turn. Deferral gives the current turn a short context window free of compaction nudges without creating an unbounded model-controlled brake.
- The suggestion queue, review card, approval ledger, skill browser, and Trash add UI and persistent state to `harutal-skills`; the `pending/` directory is part of the home layout.
- Discover adds network calls and third-party supply-chain risk. Opt-in, scan, pin, and install-record requirements must land before any remote provider is enabled.
- The old `skills.agent_authoring = "ask" | "project" | "user"` plan is replaced by `suggest` (default) or `off`; examples and config schema need migration. Project promotion is always an explicit user choice.
- Existing frontmatter/validation, trust-gated project roots, and bundle-hash ledger rules remain in force.

## Alternatives considered

| Alternative | Why not chosen |
|---|---|
| Hermes-style direct writes with opt-in approval | Default-free writes let a prompt-injected or mistaken agent persist instructions into future sessions; the user wants agency by default. |
| Blocking modal on every suggestion | Interrupts the turn and model work; the bottom bar is ambient and can be reviewed later. |
| No compaction deferral | A suggestion can be lost to compaction before the user reviews it; a bounded deferral keeps the current context intact. |
| Unbounded deferral until review | A model could spam suggestions to stall compaction indefinitely; bound it to the turn and cap suggestions. |
| User-only skill authoring (no agent suggestions) | Misses the main advantage of agentic skill capture: the model notices reusable procedures, pitfalls, and corrections while doing the work. |
| Large bundled skill library | Bloats the catalog, costs context, and increases review/supply-chain surface; keep a small curated core. |
| Decentralized discovery providers with default network | Untrusted remote content needs opt-in, scanning, pinning, and audit; network by default conflicts with Harutal's privacy posture. |

## References

- [skill-handling.md](../research/skill-handling.md) — accessed 2026-12-22
- [Hermes Skills System](https://hermesagent.com/docs/user-guide/features/skills) — accessed 2026-12-22
- [Hermes Curator](https://hermesagent.com/docs/user-guide/features/curator) — accessed 2026-12-22
- [OpenAI Codex / ChatGPT skills](https://developers.openai.com/codex/skills) — accessed 2026-12-22
- [Claude Code skills](https://code.claude.com/docs/en/skills) — accessed 2026-12-22
- [Agent Skills specification](https://agentskills.io/specification) — accessed 2026-12-21
- [ADR 0005](0005-config-and-home-layout.md), [ADR 0007](0007-agents-rlm-teams-compaction.md), [ADR 0008](0008-security-and-sandboxing.md)
