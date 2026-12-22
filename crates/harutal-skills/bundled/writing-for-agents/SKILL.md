---
name: writing-for-agents
description: Author or revise a Harutal skill bundle from a completed task session. Use when a skill suggestion has been approved and you need to write its SKILL.md, references, scripts, or assets.
license: MITNC-1.0
metadata:
  harutal.origin: bundled
  harutal.version: "1"
---

# Writing for agents

The approved **name** and **description** are fixed inputs. Use them exactly as given in `SKILL.md` frontmatter and in the directory name.

## Before writing

1. Read the approved name and description, then inspect the suggestion's context snapshot and session prefix. Find the reusable procedure, the user corrections, and the pitfalls that actually cost time.
2. Check the destination store and the loaded skills for a same-name skill. If one exists, read it and merge the new knowledge into it instead of replacing it wholesale. If another skill already covers the workflow, extend it or choose a class-level name rather than adding a narrow duplicate.
3. Decide what belongs in `SKILL.md` and what belongs in supporting files. Complete this step when every claim in the new skill is supported by the session evidence or by the existing skill.

## Build the bundle

1. Create `SKILL.md` with valid frontmatter:
   - `name` follows the approved name; `description` follows the approved description.
   - Do not add secrets, credential values, customer data, or ephemeral task state.
2. In the body, state what the skill does and when to use it, then give the workflow as ordered steps. Each step ends with a clear completion condition (what must be true before moving on).
3. Add the failure knowledge that changes behavior: preconditions, common mistakes, recovery actions, and how to verify the result. Write instructions positively (what to do); reserve prohibitions for hard guardrails.
4. Move optional depth out of `SKILL.md`:
   - `references/` for detailed rules, examples, or domain notes reached by a relative pointer;
   - `scripts/` for deterministic helpers (they are instructions/code, never auto-run);
   - `assets/` for templates or static files.
   Keep each meaning in one place and link files with relative paths from the skill root.
5. Keep `SKILL.md` focused. Aim under ~24k characters, avoid more than ~60 reference files, and do not turn it into an incident log with PR/issue numbers or turn-by-turn narration. Distill the generalizable rule.
6. If the skill needs a check that can fail, say how to run it and what passing looks like. Do not claim commands were run unless they were.

## Verify before finishing

- The skill directory name is lowercase kebab-case and matches frontmatter `name`; `description` is present and states what + when.
- Every referenced file exists at its relative path; no secrets or private data were copied.
- The steps cover the real recovery paths found in the session, and the skill would still make sense to an agent that never saw this session.
- You wrote only inside the provided staging bundle. Do not promote, run scripts, or touch live skill roots; the host validates, scans, and promotes the bundle.

If the evidence is too thin for a reusable procedure, write the shortest honest skill that captures what is known rather than inventing steps.
