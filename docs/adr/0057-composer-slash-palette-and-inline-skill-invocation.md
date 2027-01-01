# ADR-0057: Composer slash palette and inline skill invocation

- **Status:** Accepted
- **Date:** 2027-01-01
- **Deciders:** Harutal maintainers
- **Amends:** [ADR 0013](0013-skill-suggestions-and-browser.md) (explicit `/skill-name` invocation ergonomics)
- **Related:** [design/gui.md](../design/gui.md), [design/ui-guidelines.md](../design/ui-guidelines.md), [ADR 0056](0056-skill-finding-lints-and-skills-page-diagnostics.md)

## Context

The backend already supported leading `/skill-name` invocation in `SessionActor`, but the desktop composer offered no way to discover, search, or autocomplete skills when typing `/`. In practice, users expect:

1. Typing `/` in the composer to pop up an anchored picker showing available skills (and, at the start of a draft, built-in commands), similar to DSH and Antigravity.
2. Searching across both **names** and **descriptions** with clear match highlighting (centering description snippets around the matched substring so the match stays visible).
3. Referencing skills **anywhere in a message** (for example, `"Please review AGENTS.md using /writing-for-agents."`) as well as at the beginning, without filesystem paths (`/home/user/foo`) or URLs (`https://example.com/foo`) falsely triggering either the UI palette or skill loading.

## Decision

- **Universal composer slash palette (`crates/harutal-app/src/slash_palette.rs`).** Decouple slash-item modeling, trigger detection, search/ranking, highlighting, token replacement, and popup rendering from `composer.rs` using typed `SlashItemCategory` (`Skills`, `Commands`, extensible for future providers).
- **Trigger & positioning rules.** The palette triggers when the cursor is inside a `/query` token whose `/` is at byte 0 or immediately preceded by whitespace, and contains no whitespace or second `/` before the cursor. Paths like `/home/user/foo` and URLs like `https://example.com/mi` never trigger. The palette floats directly above the composer card matching its width.
- **Scoping & filtering.**
  - Enabled user-invocable skills (`user_invocable && status != Disabled && status != Archived`, deduplicated by precedence rank, marking `!model_invocable` rows with `user-only · `) are offered anywhere in the draft.
  - Built-in immediate commands (`/compact`, `/new`, `/skills`, `/settings`, `/warnings`) are offered only when `/` is at the start of the draft so mid-sentence `/` never triggers accidental navigation.
- **Ranking & match highlighting.** Case-insensitive ranking order: exact name → name prefix → name substring → ordered name subsequence → description substring. Empty `/` groups items by category (`Skills` then `Commands`) with section headers; non-empty queries sort by match tier so the strongest match sits on row 0. Matched characters render bold in the theme accent color, and long descriptions center their snippet around the match with a leading `…`.
- **Keyboard & mouse UX.** `ArrowUp`/`ArrowDown` move selection, `Enter`/`Tab` or click accepts (inserting `/{name} ` and restoring composer focus/cursor for skills without sending prematurely, or executing and clearing the token for built-in commands), and `Escape` dismisses the palette for that trigger without stopping active work or closing other overlays. Pointer-click retention via the previous frame's `palette_rect` guarantees clicks work even though `TextEdit` loses focus on pointer-down.
- **Inline `/skill-name` expansion (`harutal-agent`).** `apply_explicit_skill_invocation` scans the message for deduplicated whitespace-delimited `/skill-name` tokens at byte 0 or after whitespace (skipping tokens containing `/` and stripping trailing sentence punctuation). Unknown names stay untouched; disabled or non-user-invocable skills emit `[Skill \`/{name}\` was not invoked: ...]`. A single leading `/skill-name [remainder]` preserves the existing `User command: ...` format for backward compatibility; inline/multiple invocations append each `<skill name="...">` block after the original message.

## Consequences

- Users can discover, search, and invoke skills directly from the composer anywhere in a prompt without memorizing exact skill names.
- Built-in workspace actions (`/compact`, `/new`, `/skills`, `/settings`, `/warnings`) share the exact same universal palette infrastructure at draft start, keeping future slash providers easy to plug in.
- Filesystem paths and URLs remain safe and never trigger the palette or load skills.
- Keyboard users can type `/query`, press `Enter` or `Tab` to insert the skill, keep writing, and press `Enter` again to send.

## Alternatives considered

| Alternative | Why not chosen |
|---|---|
| Leading `/` only | Forces users to put skill names before their prompt instead of naturally writing `"review this with /writing-for-agents."`. |
| Name-only prefix matching | Users often remember what a skill does rather than its exact kebab-case name; searching descriptions and subsequences matches DSH/Antigravity usability. |
| Inline panel inside `composer.rs` | Would further bloat `composer.rs` and push the timeline upward while typing; a floating anchored `Area` in `slash_palette.rs` avoids layout shift. |
| Keep built-in commands visible mid-sentence | Typing `/` mid-sentence is almost always referencing a skill, never asking to navigate away to Settings. |
