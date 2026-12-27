# GUI specification (v1)

The GUI is a native egui/eframe desktop window. It renders projections of app/session state and sends typed commands; it does not own policy, credentials, or session history. Post-v1 UI (skill/memory/plugin/MCP/team panels, audio/video media, custom theme engines, analytics, trajectory view) is not part of v1. User image attachments are part of v1.

The visual geometry, design tokens, and responsive breakpoints are owned by [docs/design/ui-blueprint/README.md](ui-blueprint/README.md) and [docs/design/ui-blueprint/ui-tokens.toml](ui-blueprint/ui-tokens.toml).

## Native OS/Qt appearance and window sizing

- **OS palette & typography inheritance:** Harutal does not bundle a custom color scheme or font pack. At startup (and on demand via **Reload OS theme** in **Settings → Data & About**), it resolves the user's Linux desktop palette and font sizes from `$XDG_CONFIG_HOME/kdeglobals`, falling back to `$XDG_CONFIG_HOME/qt6ct/qt6ct.conf` / `qt5ct/qt5ct.conf`, and finally calibrated Breeze Dark / Breeze Light defaults. A WCAG contrast guard ensures primary and muted text meet `>= 4.5:1` contrast against the resolved window background. System fonts are provided by `egui_system_font_provider` (preserving CJK/IME glyphs).
- **Window floor & breakpoints:** Default viewport is `1360×840`, with minimum window size **`480×600`** to support portrait side monitors and narrow tiling window manager splits:
  - `>= 1320 px`: left Sidebar docked (`236 px`) + central workspace column + right Inspector docked (`368 px`) on active session views.
  - `880–1319 px`: left Sidebar docked; right Inspector auto-collapses and opens as a click-away slide-over overlay drawer via the top-bar toggle or `Ctrl+Shift+I`.
  - `< 880 px`: left Sidebar collapses behind a top-bar `☰` button and opens as a click-away overlay drawer.
  - `< 560 px`: timeline turn minimap hides automatically to maximize reading width.

## Window layout

```text
┌──────────────┬─────────────────────────────────────────┬──────────────────┐
│ [H] Harutal  │ ■ Session title  [Alerts]  [Changes N]  │ Changes|Ctx|Log  │
│ + New session├─────────────────────────────────────────┼──────────────────┤
│ Needs attn   │  Centered timeline (<= 800 px)          │ Active Inspector │
│ Active       │   user message (view_alt fill)          │  Changes: diffs  │
│ Recent       │   assistant Markdown prose              │  Context: E,     │
│              │   grouped read-only probes / edits      │   AGENTS.md,     │
│              ├─────────────────────────────────────────┤   blocks table   │
│              │  [Approval gate (2 px warn border)]     │  Log: verbatim   │
│              ├─────────────────────────────────────────┤   events.jsonl   │
│ Workspace    │  Unified Composer (<= 800 px)           │                  │
│ Settings     │   Attach · Mode · Ctx · Send/■           │                  │
└──────────────┴─────────────────────────────────────────┴──────────────────┘
```

- **Full-height Sidebar (`236 px` default):** `42 px` brand header with the Pinch H vector mark and `"Harutal"`, full-width `+ New session`, Herdr-style triage groups (**Needs attention**, **Active**, **Recent**) using uniform `1 px` borders (no decorative colored left borders), and a bottom-pinned workspace switcher + **Settings** control. At most one workspace is open at a time in v1. Every session row carries a red trash delete control at its top right: pressing and holding fills the control from the bottom with danger red, and the session is deleted only when the fill completes; releasing early cancels the hold. Double-clicking a session row's name opens an inline single-line title editor; `Enter` or focus loss commits the rename, `Escape` cancels, and clearing the field restores the derived preview/workspace title.
- **Contextual `42 px` Top Bar (inside the central pane):** Displays only the status indicator, session title, active status pill (hidden when idle), exception-only alerts (`Danger: Full Access`, `<1M window`, `0 budget`, or clickable `Configure provider`), and the Inspector toggle (`Changes N` / `Inspector`). Loaded `AGENTS.md` instructions live in the Inspector **Context** tab rather than cluttering the top bar.
- **Collapsible Right Inspector (`368 px` default):** Visible only on active session views (hidden completely on **Settings**, **No Workspace**, and **Load Error** screens). Three uniform underline tabs:
  - **Changes:** Session-wide list of created/edited files (`+A -R`) and horizontal-scroll, non-wrapping unified diff viewer.
  - **Context:** Provider-reported exact usage vs effective input budget `E`, calibrated threshold bar (`40/50/60/80%` ticks), cached prefix rate, summary totals, loaded `AGENTS.md` instructions (with Paradox tooltip), **Run full compaction** / **Stop compaction** control, and tabular completed-block table (click block id to copy).
  - **Log:** Verbatim read-only `events.jsonl` browser with filter pills (`All`, `Tool`, `Compaction`, `Error`) and JSON copy.
- **Center timeline:** Virtualized list centered in a `<= 800 px` reading column that renders only visible items; streaming updates affect only the active item. It loads progressively: the newest rows are shown first (a bounded trailing window), and older rows load in chunks when the user scrolls to the top (or presses **Load earlier messages**), with the view anchored on the same row so nothing jumps; the chunk starts at 40 rows and grows with the loaded window (half the window, capped at 320). The scroll viewport stays pinned to the bottom ("following the conversation") until the user scrolls up; while following, the single live item (streaming reasoning or the running `run_code` program card) is expanded so it streams in view, and it collapses when the next reasoning starts. A narrow **turn minimap** strip at the left of the timeline (hidden below `560 px` width) draws one vertical guide line through one rounded marker per user message, highlights the turn at the viewport center, previews the message on hover, and jumps to that turn on click; the guide line ends in a teardrop marker at the bottom that jumps to the newest message and resumes following.

## Conversation timeline

- **User messages:** Calm `view_alt` tonal surface (`2 px` radius, `1 px` hairline border) with Markdown text plus attached images. Images render as bounded thumbnails from session blobs (no external fetch); clicking a loaded thumbnail opens an in-app **Image Lightbox** modal showing the zoomed image, filename, dimensions, byte size, and SHA-256 digest (`Esc` closes). Missing/corrupt blobs show a warning placeholder; captions show the untrusted filename, size, and dimensions.
- **Assistant messages:** Flat transcript text (no card frame or heading) rendered incrementally as Markdown, with inline code as monospace chips and code blocks monospaced; a small `streaming…` hint trails the live text. Reasoning deltas stream into the collapsed `Think · …` row (expandable; not shown as answer). Only completed content is committed to the log. Expanding or collapsing any row keeps the clicked header where it is and pushes the rest of the log down under it.
- **Auto-grouped exploration runs (Tier A):** Streaks of `>= 2` consecutive completed read-only probe `run_code` steps (`fs.read`/`fs.list`/`fs.glob`/`fs.grep`/`context.stats`/`context.recall` or clean `exit_code == 0` `shell.exec` with no edits or errors) automatically collapse into one borderless row (`Explored N steps · blocks X–Y · duration`). Expanding reveals the first 4 steps initially plus a **Show M more steps** pagination button.
- **Program cards:** One compact collapsible line (`run_code · ok · 1.5 s · block 0 · 2 tool calls (fs.edit ×1, shell.exec ×1)`) with accurate singular/plural grammar (`1 tool call`), suppressed default timeout metadata unless the step nears/hits its timeout, and omitted `Result: null` when Python returned `None`. Expanding shows horizontal-scroll non-wrapping Python source, live/complete stdout/stderr, duration, non-null final JSON value or typed error. Failures show the error kind and log excerpt.
- **Reasoning and tool rows:** Reasoning is one compact line (`Think · <first line preview>`) that expands to the full text; each nested host tool is one compact line (`Read file · src/lib.rs · ok · 20 ms`, `Find text · pattern · ok`, `Run command · cmd · ok`) that expands to arguments and result. Long previews are truncated to one line.
- **Edited files summary (Tier B):** A program step whose nested tools edited or wrote files adds one bordered mutation card (`Edited · 2 files · +12 -3`) after the program card (uniform `1 px` border, no decorative colored left bar); expanding lists each file with `+added -removed` counts, a horizontal-scroll non-wrapping unified diff, and an **Inspector ↗** button that opens that file directly in the Inspector **Changes** tab.
- **Hover block badge:** Hovering any row paints a small monospace chip (`2 px` radius) at its top-right naming the block the row belongs to (`block 14`), including the assistant's response message, so the user can name it for `context.recall`; clicking the chip copies the block id to the clipboard and its hover hint reads `Click to copy block 14 · context.recall(block_id="block 14")`. Content before `block 0` — the pre-block-0 header (instructions, leading user messages, runtime resets) — shows `before block 0`; rows with no block (notices, live streaming row, compaction cards) show nothing.
- **Compaction reminder rows:** Each `compaction/reminder` audit entry is its own compact block (`Context reminder · soft · 400000/869952 tokens (45%) · 2 blocks / 1200 chars · 0 summaries`) that expands to tier, exact input/effective tokens, compactable/summary aggregates, and the log-only note.
- **Approval gate:** Pinned directly above the composer inside the central pane (`<= 800 px`) with a crisp `2 px` warning border (no decorative left bar); shows the `Approval required` badge, exact monospace tool name, `Secrets redacted`, plain-language reason, full untruncated arguments in a horizontal-scroll code well, no-OS-sandbox caveat, exact-call session-grant scope, and one filled primary action (**Allow once**) beside neutral **Allow for session** and danger-outline **Deny** (visually distinct from solid red **Stop**). Keyboard: `Enter` = Allow once, `Escape` = Deny, `Tab`/`Shift+Tab` cycle buttons while the card traps focus and restores previous focus upon exit. Stop cancels and denies. Cards are host-rendered, never built from model/tool text.
- **Compaction markers:** Quiet `view_alt` divider cards showing trigger, status, and sequence range (`Compaction · manual complete · committed · seq 0–3`), expandable for prune actions, `[summary block I–J]` summaries, `block_range`, and exact characters freed. Read-only originals remain inspectable in the Inspector **Log** tab.
- **Retry/failure entries & diagnostics:** Inline `Retrying request (2/3) · 4s` and final failure entries with expandable details + copy; no Resume button in v1. Streams without a terminal event are labelled interrupted and never auto-retried. Contiguous `provider_items_dropped` diagnostics collapse into one summary warning row (ADR 0032).

## Unified composer and instrument footer

- Mounted inside the central pane (`<= 800 px`, never spanning beneath the left sidebar) as one crisp bordered card (`view_bg`, accented on focus) with a recessed `view_alt` instrument footer bar.
- Multi-line Markdown text input; `Enter` sends when idle, `Shift+Enter` inserts a newline; no @-mentions, audio, or video. While work is active, the user may continue drafting the next message (`Draft next message…`), while `Enter` does not send until idle and `Escape` stops active work immediately.
- **Image attachments:** File picker (**Attach images**), drag-and-drop, and `Ctrl+V` clipboard paste (`egui::Event::PasteImage`) accept PNG/JPEG/WebP images; staged images render as compact chips with thumbnail, name, size, dimensions, format, and **Remove**. Sending an image to the configured provider is presumed, so there is no privacy strip or secrets warning. When the active model's `image_input` capability is false, the attach control is disabled with a short reason pointing to Settings; Send re-validates capability and limits.
- **Per-session work:** every session owns its own composer state, actor, and Stop, so several sessions run at the same time. The composer reflects only the viewed session: an idle session offers **Send** even while another session is streaming, and **Stop** settles only the viewed session's work (plus any running model discovery). The sidebar keeps showing which sessions are running.
- **Primary button:** Filled primary **Send** when idle becomes solid red **Stop** whenever any work is active (streaming, retry wait, program execution, shell process, approval wait, compaction, model discovery). Stop is enabled immediately and interrupts without confirmation.
- **Integrated footer instruments:** Permission mode selector (`read-only` / `workspace-write` / `danger-full-access`; hovering the closed selector only states the current mode, and the `danger-full-access` explanation card opens only while the dropdown is open and the user hovers that option), calibrated compact **Context meter** (`68×5 px` threshold bar with `40/50/60/80%` ticks, exact `Context NN%` popover trigger, and green `NN% cached` readout when cached input tokens > 0), and compact active model/reasoning readout. Clicking the context meter opens the **Context details** popover with exact `u64` token counts, `W / O / B / E`, ratios/thresholds, live summaries, compactable block span, projected images, visible `<1M` or `0 budget` warnings, and **Full compaction** (enabled when idle; **Stop** cancels).
- **Paradox nested lockable tooltips:** Technical indicators (context meter, cache hit rate, the composer model readout — including the Responses stateful/stateless state, the persistent stateful indicator — `AGENTS.md`, workspace switcher, exact session grants) remain clean at rest and reveal progressive lockable tooltips on hover (`250 ms` delay, `450 ms` dwell lock bar or middle-click; configurable manual-only lock mode in **Settings → Data & About**). Up to 3 acyclic layers deep, with direct navigation links to the relevant Settings tab or Inspector **Context** tab; `Esc` pops one layer at a time.
- Drafts are preserved per session while switching sessions in the run; restart persistence of drafts is not required.

## Settings

Settings are centered (`<= 820 px`) with a uniform underline tab bar (zero font-weight shift on selection) and hairline-divided typographic rows (no per-setting card boxes). Every row is generated from the config schema and shows label, override-only provenance pill (`user`, `discovered`; quiet muted `default`), help text, control, effective value, reset-to-default, default metadata, and inline validation errors. Saving writes atomically through `toml_edit` and applies to the next request. All v1 fields are live (no restart-only settings). The right Inspector is hidden while Settings is open.

Sections:

1. **Provider & model** — provider selector/add/edit/delete, `display_name`; `base_url`, `api` (`responses` default / `chat_completions`), `prompt_cache_key` (ADR 0033), `response_state` (`autodetect` default / `stateless` / `stateful`, pinned `stateless` for Chat Completions), `credential` (write-only key entry, masked preview, effective source `keychain`/`file`/`env`, fallback/retention warning, stale-store cleanup; or explicit `env:VAR`), `timeout_ms`, `max_retries`; model list with **Refresh models** / manual model add, `context_window`, `max_output_tokens`, `tool_calling`, `image_input`, reasoning `supported`/ordered levels/default.
2. **Agent** — `provider`/`model`, `reasoning`, `system_prompt` (multi-line), `output_limit_tokens`, `max_steps_per_turn`.
3. **Permissions** — `mode` (`read-only` / `workspace-write` / `danger-full-access`) with clear warning for `danger-full-access`.
4. **Compaction** — `auto`, `reminder_ratio`, `hard_push_ratio`, `enforce_ratio`, `complete_ratio`, `retain_ratio`, `safety_margin_tokens`, `max_summary_chars` (`128,000` default), `reminder_interval_tokens` (`50,000` default), visual threshold bar preview, sub-1M window warning, and recomputed exact token thresholds.
5. **Limits** — program timeout/max timeout, max output bytes, memory, tool calls, shell timeout, shell output cap, `max_image_bytes`, `max_images_per_message`, `max_message_image_bytes`.
6. **Data & About** — **Desktop appearance (OS / Qt)** palette & font provenance with **Reload OS theme** and Paradox tooltip lock-mode toggle, plus resolved XDG paths, workspace session count, app version, MITNC-1.1 license, and **Open logs**. No telemetry/update checks in v1.

Changing provider/model/protocol/`response_state` or compaction ratios mid-session opens a confirmation modal warning that the prompt cache/prefix, opaque reasoning items from the old origin, and any stateful Responses chain are invalidated (**Switch anyway** / **Cancel**). Settings changes never abort an in-flight request.

## Empty, loading, and error states

- **No workspace:** Centered welcome canvas (`40×40` Pinch H logo, `"Open a workspace"`, filled primary **Open workspace…**, secondary **Open Settings**); Inspector hidden.
- **No provider/model configured:** Composer disabled with inline reason and **Open Settings** action; top bar shows clickable `Configure provider` alert.
- **Empty session:** Composer focused, no placeholder assistant message.
- **Session load/replay error:** Centered `<= 520 px` card with `2 px` warning border (repairable truncated trailing record) or `2 px` danger border (fatal mid-log corruption); shows sanitized filename, diagnostic in a recessed code well, and **Open logs** without modifying the log. For repairable trailing truncation, also offers filled primary **Repair truncated log** that first preserves unreadable trailing bytes in `events.jsonl.truncated` (never overwriting an existing artifact), truncates only those trailing bytes, reports the preserved artifact, and reloads the session.
- **Saving errors:** Inline field error; config file unchanged.
- **App start:** Load config, OS/Qt theme, and sessions; no network calls until the user sends a message or presses Refresh models.

## Accessibility and keyboard

- Logical focus order; every interactive control (including icon buttons and footer comboboxes) has an accessible label; dialogs/cards trap focus and restore it.
- Keyboard shortcuts: `Ctrl+N` (new session), `Ctrl+K` (focus composer), `Ctrl+,` (toggle Settings), `Ctrl+Shift+I` (toggle Inspector), `Enter` / `Shift+Enter` (send / newline), and `Escape` priority chain (Approval Deny when approval focused → Stop active work when idle focus → close Image Lightbox → cancel Settings confirmation → pop Paradox tooltip layer → close overlay drawer → cancel active model refresh / exit Settings).
- IME/CJK input works through egui's text input; high-DPI scaling is supported; idle frames never request continuous repaints. Full screen-reader/AT-SPI certification, localization, and custom user theme editors are post-v1.

## Not in v1

Skill browser/suggestions, memory browser, MCP/plugin settings, audio/video and other non-image attachments, image tools/output/generation, agent tree/task board, trajectory/audit timeline, cost/analytics dashboards, search index, custom theme editors/docking/multi-window, and export/import are post-v1. See [ADR 0017](../adr/0017-v1-bootstrap-scope.md) and [ADR 0018](../adr/0018-v1-image-input.md).

## Tests

- Native OS/Qt palette parser (`kdeglobals`, `qt6ct`/`qt5ct`, Breeze Dark/Light fallbacks, WCAG AA `>= 4.5:1` contrast guard).
- Paradox nested tooltip controller (dwell & middle-click locking, cycle rejection, max depth 3, single-layer `Esc` pop).
- Layout geometry & responsive matrix (`1440×900`, `1280×800`, `768×800`, `480×800` portrait floor): full-height sidebar, composer strictly inside central pane (`composer.left > sidebar.right`), docked vs overlay Inspector, Inspector hidden on Settings & No Workspace, `AGENTS.md` in Inspector `Context` tab, conditional image privacy notice, and `2.0x` HiDPI drawer collapse.
- State-to-view mapping, auto-grouped exploration probes with pagination, approval card focus trap & exact-call grants, Send/Stop transitions, settings schema validation & atomic `toml_edit` saves, image attachments & lightbox, compaction markers & exact context meter, and crash/truncation recovery.
