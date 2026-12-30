---
name: writing-for-agents
description: Write or revise AGENTS.md instructions and Harutal skill bundles with progressive disclosure. Use when creating or rewriting AGENTS.md, or when an approved skill suggestion needs its SKILL.md, references, scripts, or assets authored.
license: GPL-3.0-only
metadata:
  harutal.origin: bundled
  harutal.version: "2"
---

# Writing for agents

Progressive disclosure is the core rule for both AGENTS.md and skills:

- **AGENTS.md is always-loaded context.** It is a short map of project-specific rules, commands, and pointers — not a manual, tutorial, or changelog.
- **A skill is loaded on demand.** Its `description` routes the model; its `SKILL.md` body gives a focused workflow; its `references/`, `scripts/`, and `assets/` hold optional depth.
- **Every meaning has one home.** Point to existing docs or skills instead of duplicating rules in both AGENTS.md and a skill.

## Mode A: author or rewrite AGENTS.md

Use this mode when asked to write, revise, or shrink an `AGENTS.md` (or `AGENTS.local.md`). Preserve the user's existing rules unless they are clearly stale or contradicted; never silently drop unique constraints.

### 1. Gather the current source of truth

1. Read the existing `AGENTS.md` (if any), README/CONTRIBUTING, CI config, build manifests, and existing `AGENTS.local.md` / `.agents/skills/` / docs.
2. Identify facts an agent cannot discover from the code in a few commands: required workflow, exact verification commands, environment constraints, non-obvious pitfalls, protected files, and project conventions.
3. Identify anything procedural, conditional, or lengthy. It belongs in a skill or a referenced doc, not verbatim in AGENTS.md.
4. Complete when you can list the few rules that must be loaded every turn and the separate documents that can hold the rest.

### 2. Apply progressive disclosure

Keep in AGENTS.md:

- one short orientation of the repository and where work happens;
- the non-obvious commands that change behavior (verify, lint, test, generate) and any order/preconditions;
- hard guardrails and project-specific constraints that apply broadly;
- brief pointers to deeper docs and skills: a name, when to use it, and how to load it. Do not copy the procedure into AGENTS.md.

Move out of AGENTS.md:

- multi-step or conditional workflows;
- long reference tables, API inventories, and domain notes;
- historical incidents or turn-by-turn narratives;
- rules that apply only in a nested subdirectory (place them in that directory's AGENTS.md, if one exists, and keep them local).

If a section clearly deserves a new skill, do not create it silently during a rewrite: either ask the user or use the approved skill-authoring flow. Point to an existing skill/doc when one already covers the content. If the detail must remain in the repository, leave a short link to the referenced file.

### 3. Draft and verify

1. Write the smallest version that still answers: what must I know before working here, how do I verify work, and where does deeper guidance live? Prefer positive instructions; reserve prohibitions for hard boundaries.
2. Keep the file under the configured warning threshold (default 16 KiB per file). It is fine to be much shorter. Shrink duplicates and move depth instead of compressing it into dense walls of text.
3. Check that every path, command, skill name, and doc link you mention exists and matches the repository.
4. Exclude secrets, credentials, customer data, stale task state, and generic agent advice that belongs to the harness.
5. Before overwriting, show the user the proposed content or diff and obtain approval under normal permissions. Keep important removed text available by moving it to an appropriate referenced file or when the user requests it.

### 4. AGENTS.md completion criteria

- A new agent can read it once and know the essential entry points and guardrails.
- Detailed procedures live in skills/docs, linked from AGENTS.md and loaded only when relevant.
- No duplicated procedures, secrets, stale paths, or unsupported commands.
- The file is shorter or clearly more scannable than the large document it replaces unless the user asked to add a missing essential rule.

## Mode B: author or revise a skill bundle

Use this mode when the host approved a skill name and description and supplied a staging bundle. The approved **name** and **description** are fixed inputs: use them exactly in `SKILL.md` frontmatter and as the directory name.

### 1. Inspect before writing

1. Read the approved name and description, then inspect the suggestion context snapshot/session prefix for the reusable procedure, user corrections, and pitfalls that cost time.
2. Check the destination and loaded skills for a same-name skill. Read it and merge new knowledge instead of replacing it wholesale. If another skill covers the workflow, extend it or use a class-level name rather than adding a narrow duplicate.
3. Decide what belongs in `SKILL.md` and what belongs in supporting files. Complete this step when every claim is supported by session evidence or the existing skill.

### 2. Build the bundle with progressive disclosure

1. Create `SKILL.md` with valid frontmatter: `name` matching the directory and approved name, `description` matching the approved description. No secrets, customer data, or ephemeral state.
2. Make the catalog description carry the routing signal: what the skill does and when to use it. Keep the body focused on the workflow: ordered steps, completion conditions, preconditions, common failure/recovery paths, and verification.
3. Keep `SKILL.md` concise (aim under ~24k characters and well under the limit; shorter is better). Do not paste long references, API inventories, or case histories into it.
4. Put optional depth in supporting files reached by relative pointers: `references/` for detailed rules/examples, `scripts/` for deterministic helpers (never auto-run; executed only under normal code-mode policy/sandbox), `assets/` for templates/static files. Avoid more than ~60 reference files.
5. Keep each meaning in one place. Link files with paths relative to the skill root and verify every link exists.
6. If the skill needs a check that can fail, state the exact command and what passing looks like. Do not claim commands ran unless they did.

### 3. Skill completion criteria

- Directory name is lowercase kebab-case and matches frontmatter `name`; `description` is present and states what + when.
- Wording is general and reusable; do not embed session ids, turn narration, or provenance the host did not ask for.
- Every referenced file exists; no secrets or private data copied.
- Steps cover real recovery paths and still make sense to an agent that never saw the source session.
- You wrote only inside the provided staging bundle. Do not promote, run scripts, or touch live skill roots; the host validates, scans, and promotes the bundle.

If the evidence is too thin for a reusable procedure, write the shortest honest skill that captures what is known rather than inventing steps.

## Final check

- AGENTS.md or skill content: progressive disclosure (always-loaded map vs on-demand detail), no duplication, valid paths, no secrets.
- Only the permitted files were changed; approval was obtained before overwriting AGENTS.md.
