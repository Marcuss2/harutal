# ADR-0023: Skill-name collision warning in authoring UI

- **Status:** Accepted
- **Date:** 2026-12-23
- **Deciders:** Harutal maintainers
- **Amends:** [ADR 0013](0013-skill-suggestions-and-browser.md)
- **Related:** [design/skills-and-config.md](../design/skills-and-config.md), [design/gui.md](../design/gui.md)

## Context

ADR 0013 lets users edit the name of a pending skill suggestion before Add, and allows an accepted same-name skill to replace the prior version. Users should be warned before they enter a name that collides with an existing skill, including near-collisions in capitalization or separator style.

## Decision

- **Normalized collision check.** For the check, normalize a skill name by trimming leading/trailing whitespace, lowercasing (Unicode-aware case fold), and replacing `_` with `-`. Names that compare equal after normalization collide (`My_Skill`, `my-skill`, and `MY_SKILL` are treated as the same).
- **UI behavior.** In the skill-suggestion bottom-bar widget's editable **Name** field (and any future new-skill name field), a live check compares the entered name against all currently loaded/existing skill names across visible scopes (global, project, plugin, bundled, and configured extra roots). On a match, the textbox is highlighted yellow (warning styling, not a red validation error) and helper text explains the collision: names the existing skill(s) and scope(s), explains that comparison ignores case and treats `-` and `_` as equivalent, and notes when approving would replace/shadow the existing skill (prior version retained in Trash/backups per ADR 0013).
- **Non-blocking.** This is an advisory warning; it does not disable Add buttons and does not replace format validation or target-availability checks. No extra confirmation is required. The approval ledger may record that a collision warning was shown; promotion still follows ADR 0013's validation and replacement rules.
- **Accessibility.** The warning is conveyed by an icon/text helper message in addition to the yellow highlight, not color alone.

## Consequences

- Users see likely collisions immediately while typing, reducing accidental shadowing/duplicates.
- The normalized comparison is a UI prompt only; actual stored names remain as validated per Agent Skills rules.

## Alternatives considered

| Alternative | Why not chosen |
|---|---|
| Block approval on any collision | User may intentionally update/replace an existing skill; ADR 0013 already allows it. |
| Exact-string comparison only | Misses trivial case/underscore variants that would shadow or confuse. |
| Modal confirmation | Heavier than requested; a local yellow warning with explanation is enough. |

## References

- [ADR 0013](0013-skill-suggestions-and-browser.md)
- [design/skills-and-config.md](../design/skills-and-config.md), [design/gui.md](../design/gui.md)
