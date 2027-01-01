# ADR-0056: Skill finding lints, Skills-page diagnostics, and Paradox finding tooltips

- **Status:** Accepted
- **Date:** 2027-01-01
- **Deciders:** Harutal maintainers
- **Amends:** [ADR 0013](0013-skill-suggestions-and-browser.md) (where advisory findings are surfaced), [ADR 0041](0041-turn-header-warning-summary.md) (App & Workspace diagnostics list and drawer card layout)
- **Related:** [design/gui.md](../design/gui.md), [design/host.md](../design/host.md), [design/ui-guidelines.md](../design/ui-guidelines.md), [research/skill-writing-lints.md](../research/skill-writing-lints.md)

## Context

The skill engine shipped with four advisory lints (`oversized_body`, `missing_when_to_use`, `reference_sprawl`, `near_duplicate_description`), a small secret scanner, and `warnings.app_diagnostics` mirrored skill lint/security findings into the top-bar Warnings drawer. That created three problems:

1. **The drawer duplicated every skill's issues on every session** as two extra warning cards per skill, drowning the genuinely actionable app diagnostics (credential fallback, unknown config keys, `CLAUDE.md`) and inflating the unread badge. The user asked for skill warnings to live only on the Skills page.
2. **The current lint set missed the common authoring failures** (placeholders, broken relative links, oversized reference files, unreferenced files, script portability, description quality) and the security scanner missed deterministic abuse patterns (hidden Unicode, instruction overrides, remote-pipe installs, encoded execution, credential uploads).
3. **The drawer's app-warning cards had content-sized widths** because the title row was not constrained, so each card ended at a different x and long titles overlapped the right-aligned source pill.

The user also asked for the Skills-page findings to become the flagship **Paradox tooltip** example: hovering an issue should explain what the warning is and how to fix it.

## Decision

- **Skill findings leave the Warnings drawer.** `warnings.app_diagnostics` returns only credential-fallback, unknown-config-key, and `CLAUDE.md` diagnostics. Skill `lint_findings` and `scan_findings` remain in `SkillsCatalogView` and render only on the Skills page. `AppWarningKind::SkillLint` / `SkillScan` and `AppWarningAction::OpenSkills` stay in the wire enums for compatibility with older daemons/clients but are no longer emitted.
- **Expand the deterministic linter (`harutal-skills/src/linter.rs`).** Add the low-noise, programmatically detectable checks documented in [research/skill-writing-lints.md](../research/skill-writing-lints.md): frontmatter typo and unquoted-colon portability, compatibility/description length, description placeholder and first-person wording, unfinished placeholders, broken relative links, unclosed code fences, empty body, duplicate headings, third-person/first-person voice, oversized/unreferenced reference files, hardcoded home paths, nested reference chains, incident-specific names, and script CRLF/shebang/empty/no-code checks. Keep every lint advisory (`Warning` or `Info`, never blocking) per ADR 0013. Duplicate-description checks run only on the effective model-routing set (model-invocable, enabled, deduplicated by name in precedence order) and separate identical (`duplicate_description`) from similar (`near_duplicate_description`) descriptions.
- **Expand the security scanner (`harutal-skills/src/scanner.rs`)** with deterministic abuse checks: credential-file/env upload exfiltration, encoded payload execution, destructive recursive deletes (blocking only inside `scripts/`), dynamic fetched-code eval, reverse shells, DNS secret exfiltration, chat-template control tokens, bidi/Unicode-tag/zero-width token obfuscation, hidden HTML-comment directives, description instruction overrides, plus advisory instruction-override/concealment phrasing, pipe-to-shell, remote code substitution, TLS verification disabled, and persistence-path writes. High-confidence malicious patterns block promotion/install; style/portability patterns are advisory.
- **One static explanation catalog for findings.** `harutal_core::skills::SkillFindingDoc` (`code`, `title`, `explanation`, `fix`) and `skill_finding_doc(code)` document every lint and scan code. The linter/scanner emit codes and messages; the GUI resolves the code to copy so warnings, docs, and tooltips stay consistent.
- **Skills page Paradox tooltips.** The `N issues` pill opens a Paradox card summarizing skill issues and pointing at the Skills page; each expanded finding row registers a Paradox trigger whose card shows the finding title, severity tone (`Note` / `Advisory` / `Security` / `Blocked`), the stable check code, and a `note` that explains what the finding means and how to fix it. Every finding card links recursively to a `Progressive disclosure` concept card, demonstrating nested Paradox tooltips.
- **Uniform warning cards.** Every app-warning and session-warning card in the Warnings drawer fills the drawer's inner width (`ui.set_width(ui.available_width())` inside the frame), and the title row uses `egui::Sides::new().shrink_left()` with a truncating title so long titles never overlap the source pill or widen a card. A kittest asserts all app-warning cards share one width.

## Consequences

- The Warnings drawer and its unread badge count only genuinely actionable app diagnostics plus durable session warnings; skill issues are discovered where skills are managed.
- Skill authors get concrete, actionable checks with a documented fix for every code; no check blocks promotion except high-confidence security patterns.
- Adding a new lint or scan code requires adding a `SkillFindingDoc` entry; a test asserts every emitted code is documented.
- The `AppWarningKind::SkillLint`/`SkillScan` wire variants remain but are dead in the current host; removing them later is a separate protocol cleanup.

## Alternatives considered

| Alternative | Why not chosen |
|---|---|
| Keep skill warnings in the Warnings drawer and add a filter | The drawer still accumulates one or two cards per installed skill; the Skills page already owns the per-skill detail. |
| Put fix text only in the GUI | Duplicates copy across linter messages, tests, and tooltips; a shared core catalog keeps them consistent. |
| Make every new scan pattern blocking | Pipe-to-shell installs are common in legitimate setup instructions, and `rm -rf ~` can appear in prose warnings; only high-confidence malicious patterns block. |
| Show findings only as flat text on the Skills page | The user explicitly asked for Paradox tooltips explaining what each warning is and how to fix it; hover cards also keep the skill card compact. |
| Let warning cards size to their content | Produces ragged card widths and lets long titles collide with the source pill. |
