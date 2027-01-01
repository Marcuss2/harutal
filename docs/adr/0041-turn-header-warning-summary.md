# ADR-0041: Warnings summarize on the turn header instead of pinning bottom notices

- **Status:** Accepted
- **Date:** 2026-12-28
- **Amended:** 2027-01-01 (added top-bar Warnings & Diagnostics button + non-modal right-anchored drawer as a read-only projection over durable session warnings and active app/workspace diagnostics, with UI-only unread tracking and click-to-jump; skill lint/security findings moved to the Skills page and warning cards made uniformly full-width per [ADR 0056](0056-skill-finding-lints-and-skills-page-diagnostics.md))
- **Deciders:** Harutal maintainers
- **Amends:** [ADR 0032](0032-warning-storm-watchdog.md)
- **Related:** [design/gui.md](../design/gui.md), [design/sessions.md](../design/sessions.md), [agent-handbook.md](../agent-handbook.md)

## Context

A live warning reached the GUI twice. The actor appended it as a durable `diagnostic/warning` event (rendered as a `Warning` card at its position in the timeline flow) and also emitted `UiEvent::Warning`; the view model turned every `UiEvent::Warning` into a session `Notice`, and session notices render as rows at the end of the timeline until the view is rebuilt. One stateful-detection warning (or one `Settings updated` notice, which is appended for every session when settings change) therefore stayed pinned under the conversation for the rest of the session, while its card copy scrolled away in the flow. The duplicate, pinned card also pushed the conversation away from the bottom edge on every new step.

## Decision

- **Warnings belong to the turn that recorded them.** `diagnostic/warning` events inside an open turn are collected into that turn instead of occupying their own timeline row. A warning recorded after a turn's last step (for example an idle settings update) attaches to the latest turn.
- **The turn header carries the summary.** The `Completed in 4m 18s` / `Working Ns` header row shows a small right-aligned `1 warning` / `N warnings` label (same 11.5 px proportional size as the header text, warning color) when the turn recorded warnings. Clicking the label expands the warnings in place under the header, using the same warning cards as before (including the grouped `provider_items_dropped` summary with its click-to-expand record list); clicking again collapses them. Clicking the header text still toggles the turn's intermediate activity, and the two disclosures are independent: expanding warnings never hides activity, and collapsing activity keeps expanded warnings visible.
- **Contiguous `provider_items_dropped` warnings group inside a turn.** They collapse into one warning entry with the plain-language explanation, total item count, record count, per-reason counts, and per-record details, exactly as ADR 0032 specifies for the standalone row.
- **Warnings with no turn keep a standalone row.** Diagnostics recorded before the first `user/message` (session-start instructions, config) still render at their position at the top of the timeline; they are never pinned at the bottom.
- **Live `UiEvent::Warning` no longer pins a bottom notice.** The view model ignores the live warning event because the durable `diagnostic/warning` event is the source of truth and arrives in the same batch. Session notices remain for errors, command errors, and success/progress messages.
- **Live-only warnings become durable.** The three warnings that had no durable event (stateful-detection cache write failure on the probe and on the autodetect record, and a threshold complete compaction that found nothing eligible to summarize) now also append a `diagnostic/warning { kind: "runtime_notice" }` event next to their `UiEvent::Warning`, so the header summary never drops a warning.
- **Top-bar Warnings & Diagnostics button and non-modal drawer (2027-01-01 amendment).** To give users one place to inspect every warning across long sessions without re-introducing bottom-pinned timeline notices or toast popups, the session top bar adds a compact **Warnings button** (`⚠ N` with amber styling when unread, muted when read or zero). Clicking opens a non-modal right-anchored drawer that is a pure read-only projection over:
  - **App & Workspace diagnostics** (`warnings.app_diagnostics` over `HostClient`): credential fallback file in use (0600), unknown `config.toml` keys, and `CLAUDE.md` detected (never auto-loaded). Skill lint/security findings are **not** emitted here; they stay on the Skills page ([ADR 0056](0056-skill-finding-lints-and-skills-page-diagnostics.md)).
  - **Current Session warnings**: durable `diagnostic/warning` events grouped into *Session start* and *Turn N* (preserving ADR 0032 `provider_items_dropped` grouping and expandable per-record details), with `Jump to Turn N` scrolling/flashing the target turn and opening its inline warning list.
  - Seen/unread tracking is **UI-only** (never mutates the append-only session log); `Mark all read` clears the amber badge until a new warning arrives. Filter pills toggle `All` / `App & Workspace` / `This Session`. The drawer never mixes in actionable **skill suggestions** (composer bottom-bar pill, ADR 0013) or **tool approvals** (pinned approval gate). ADR 0041's per-turn inline `N warnings` toggle remains intact and independent of the drawer.

## Consequences

- A warning is visible exactly once, summarized on the turn header it belongs to, and never occupies bottom space or duplicates into the timeline flow.
- The expanded warnings are opt-in: the timeline stays calm, and users who need the text (for example the cache-key hint in the stateful-detection warning) click the count.
- Warning-storm accounting is unchanged; the watchdog still gates the durable warning events, and the three newly durable notices count against the per-turn budget like any other warning.
- Existing session logs render the new summary without migration: their `diagnostic/warning` events are grouped into the turn headers by the row builder, and older sessions show the same counts.
- A turn whose only activity is a warning now gets a turn header row (`Completed in …` with the count); this is additive to the existing activity rows.

## Alternatives considered

| Alternative | Why not chosen |
|---|---|
| Keep the bottom notice and only dismiss it after one frame/turn | Still duplicates the warning, and a dismissible transient notice loses the durable record's discoverability. |
| Leave the warning card in the timeline flow and add the count as well | The warning still pushes the conversation around and appears twice. |
| Show only the count without expansion | Hides the message text (for example the prompt-cache hint) behind a hover tooltip that cannot be selected. |
| Drop the standalone pre-turn warning rows | Session-start diagnostics have no turn header to attach to and would vanish. |
| Keep live-only warnings as bottom notices | Leaves one class of warnings pinned at the bottom, contradicting the rule. |

## References

- [ADR 0032](0032-warning-storm-watchdog.md) — aggregated provider-item drop diagnostics, GUI collapse, warning-storm watchdog
- [design/gui.md](../design/gui.md) — timeline turn headers, disclosure grammar, diagnostics
- [design/sessions.md](../design/sessions.md) — `diagnostic/warning` events
