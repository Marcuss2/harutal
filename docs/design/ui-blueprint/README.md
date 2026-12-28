# Harutal UI Blueprint — Complete Agent-Verifiable Specification

This directory defines the **3-layer Agent-Verifiable UI Blueprint** for Harutal's native `egui`/`eframe` desktop interface:

1. **Layer 1 — Visual Ground Truth:** [prototype.html](prototype.html) — self-contained interactive desktop prototype covering all 8 UI parts across real Qt/KDE color schemes (*Breeze Dark*, *Breeze Light*, *Catppuccin Mocha*, *Gruvbox Dark*) and responsive viewports (`1440px`, `1280px`, `1024px`, `768px`, `480px`, `390px`), with URL state persistence. Export deterministic PNG images per scenario (`UI-01`..`UI-10`) as golden visual references.
2. **Layer 2 — Machine-Readable Tokens & Contracts:** [ui-tokens.toml](ui-tokens.toml) + this document — exact panel order, pixel bounds, Qt `kdeglobals` → `egui::Visuals` mappings, OS font scaling, macro-step grouping rules, and Paradox tooltip state machine.
3. **Layer 3 — Executable `egui_kittest` Verification Matrix:** Section 9 below — exact bounding-box geometry assertions + visual snapshot comparisons agents run against their Rust implementation.

> **Relationship to existing specs:** Preserves every v1 behavioral contract in [gui.md](../gui.md), [ADR 0017](../../adr/0017-v1-bootstrap-scope.md), [ADR 0018](../../adr/0018-v1-image-input.md), [ADR 0024–0028](../../adr/README.md), and [harutal-logo.svg](../branding/harutal-logo.svg) while fixing the layout, scannability, native theming, and ultrawide ergonomics surfaced during self-dogfooding (`b1424`).

---

## 1. App Shell & Chrome (`UI-01`, `UI-08`)

### Panel Mounting Order (Fixes Composer-in-Sidebar Bug)
In `crates/harutal-app/src/app.rs`, panels MUST be mounted in this exact outer-to-inner order:

```text
┌───────────────────┬──────────────────────────────────────────────┬───────────────────────────┐
│ LEFT SIDEBAR      │ TOP HEADER BAR (38 px, deduplicated)         │ RIGHT INSPECTOR DRAWER    │
│ (full height,     ├──────────────────────────────────────────────┤ (full height, collapsible │
│  244 px default)  │ ╷  CENTER TIMELINE (full central width with  │  380 px default, auto-    │
│                   │ │  a small horizontal margin)                 │  hidden below 1320 px)    │
│ [H] HARUTAL       │ ●                                            │                           │
│ [+ New session]   │ ▾  Turn minimap (18 px, left edge)           │ [Changes] [Context] [Raw] │
│                   ├──────────────────────────────────────────────┤                           │
│ NEEDS YOU         │ [HOST APPROVAL GATE — pinned when pending]   │                           │
│ ACTIVE            ├──────────────────────────────────────────────┤                           │
│ RECENT            │ COMPOSER (spans CentralPanel width)          │                           │
│                   │ [+]  Message Harutal…              [■ STOP]  │                           │
│ ───────────────── │ ──────────────────────────────────────────── │                           │
│ [Workspace ▾] [⚙] │ [mode ▾]  ▓▓▓▓░░ 26.2% · 91% hit  model      │                           │
└───────────────────┴──────────────────────────────────────────────┴───────────────────────────┘
```

- **Left Sidebar (`Panel::left("harutal_sidebar")`, full height):**
  - **Header:** `20×20` **Pinch H** logo painted directly via `egui::Painter` (rails = `Window.ForegroundNormal`, center core = `Selection.BackgroundNormal`) + tracked uppercase `HARUTAL`.
  - **Primary CTA:** Full-width `+ New session` button (disabled with clear tooltip when no workspace is open).
  - **Herdr-style Session Triage Groups (sentence-case headings):**
    1. **Needs attention** *(amber indicator, shown whenever ≥1 session is awaiting approval, failed, or needs log repair — always pinned at top)*
    2. **Active** *(sessions currently streaming / running / compacting / retrying, with elapsed time)*
    3. **Recent** *(idle sessions sorted by `updated_at` desc, showing relative time + sanitized 1-line preview)*
  - **Footer (pinned to bottom of sidebar):** Current workspace chip (`harutal`, hover tooltip shows full path + click opens folder picker) + `Settings` toggle button (`Ctrl+,`).
- **Contextual Top Header Bar (inside `CentralPanel`, `42 px` height, exception-only):**
  - On session screens: active session title + quiet status dot on the left; exception-only alerts (`Danger: Full Access` or `<1M window`) and `Changes 3` Inspector toggle on the right. Provider-side response state is not advertised as a top-bar pill; the Paradox card on a hovered model option in the composer model picker states `stateful / autodetect` vs `stateless` beside the menu. Loaded workspace instructions (`AGENTS.md`, Paradox-hoverable) live in the Inspector `Context` tab to keep the top bar sparse.
  - On Settings and States & Recovery screens: hides session-specific chrome and Right Inspector, displaying the view title and `Back to session`.
  - Below `880 px` (portrait monitors & narrow tiling splits down to `480 px` minimum window width): exposes a `☰` button to slide the sidebar over without crushing central content.
- **Unified Composer Footer (directly inside the composer card — replaces two stacked bottom bars):**
  - Single horizontal instrument row: `+ Image` · quiet borderless permission selector (`read-only` / `workspace-write` / `danger-full-access`) · **Calibrated mini context gauge** (`72×5 px` bar with `40/50/60/80%` ticks + `26%`; the cache rate lives on the top-bar Context Tape readout and its Paradox card) · muted model summary (`deepseek-v4p1-flash · high`; hovering an option in the model picker opens its Paradox protocol & `autodetect` card beside the menu) · **`■ Stop`** (solid danger) or **`Send ↵`** (accent).

---

## 2. Conversation Timeline & Macro-Step Cards (`UI-01`, `UI-07`)

### Zero "Boxitis" — Tonal Hierarchy Over Borders
- Reserve `1 px` uniform borders strictly for **code mutations (`Edited` diff cards)**, **the active Composer**, **selected sidebar/file rows**, and **modals**; reserve `2 px` semantic borders for **Host Approval Gates** and **Log-Repair / Corrupted log alerts**. Never use decorative colored left borders.
- Keep quiet rows **borderless**: `↑ Load earlier messages` (quiet link), `── ▸ Compacted blocks 0–1408  612k chars freed ──` (horizontal hairline divider), `▸ Explored 11 steps` (full-width clickable disclosure with `"Show more"` pagination for long runs), the `Turn Minimap` (floating borderless rail), and the active step (separated by a hairline top rule).
- **Never soft-wrap code or unified diffs** — `.diff-well` and `.code-well` use `white-space: pre` with horizontal scroll so syntax never breaks mid-expression.
- **Zero layout shift on selection:** Tabs and selectable rows never change `font-weight` between active and inactive states. Numeric table columns right-align with `tabular-nums`.
- **Demote internal plumbing out of the reading flow:** `response/chain-reset` diagnostics and `Context reminder` audit rows live cleanly in the Inspector (`Context` / `Log`) and Context Meter tooltip instead of interrupting the conversation with boxed banners.
- **Clean-at-rest Paradox tooltips:** Never paint permanent dotted underlines across resting main chrome (they create visual static). Reveal a subtle tonal highlight on hover, and show dotted recursive links **inside** opened tooltip layers.
- **Crafted Settings:** Dedicated **Providers** and **Models** tabs alongside Agent, Permissions, Compaction, Limits, and Data & About. Providers use hairline-divided typographic rows (no per-setting card boxes) with **human-readable units** (`10 MiB`, `300 sec`, `128k chars`, `1.05M tok`, `40%`) and **override-only provenance tags** (`discovered` and `user`; defaults stay quiet). Models use stacked collapsible **accordion model cards** (card headers show the local **Display name** alias, defaulting to the wire id's final `/` segment, with the exact wire id shown when expanded and different; 2-column Context window / Max output tokens, compact inline Input types & Capabilities with `?` hover tooltips, and a DeepSeek-style Reasoning levels toggle switch that reveals editable levels only when enabled).

### Four Visual Tiers for Timeline Entries (Solves the "Wall of Grey")

1. **Human & Assistant Prose:**
   - **User message:** Right-aligned `View.BackgroundAlternate` tonal bubble, clean Markdown body, and bounded image thumbnails (`≤ 240 px` tall, caption shows untrusted filename + size + dimensions; **clicking a thumbnail opens the Image Lightbox** with zoom, SHA-256, and dimensions).
   - **Assistant prose:** Subtle `View.BackgroundNormal` response surface with modest padding and a `2 px` radius (no "Assistant" heading boilerplate), clearly distinct from the canvas and the user bubble; crisp Markdown + monospace code blocks; trailing `streaming…` hint when live. Code/output/result windows scroll only after a larger bounded height (`420 px`; diffs `520 px`; reasoning `360 px`).
2. **Tier A — Auto-Grouped Exploration Runs (Quiet Hairline Fold):**
   - Any streak of `≥ 2` consecutive completed `run_code` blocks whose nested calls are purely read/probe operations (`fs.read`, `fs.list`, `fs.glob`, `fs.grep`, `context.stats`, `context.recall`, or `shell.exec` with `exit_code == 0` and no file edits/errors/assistant text) collapses into **one compact row**:
     - `▸ Explored · 11 steps (block 1409–1419) · 11 shell.exec · 82 ms`
   - Expanding the macro-row reveals individual compact `block N` rows (`Think · …`, `Read file · path · 4 ms`, `Run command · cmd · 3 ms`).
   - **Noise suppression:** Never print `Result: null` when a Python program returned `None`. Never print `timeout 300.0 s` on completed rows unless a custom timeout was set or elapsed time exceeded 75% of the timeout. Never duplicate raw JSON arguments immediately above `Command:`/`Cwd:` — keep raw JSON inside a collapsed `Raw args` toggle.
   - Fix singular/plural: `1 tool call` vs `2 tool calls`.
3. **Tier B — Mutations & Compaction Milestones (Always Elevated, Never Folded):**
   - **Edited files card:** Elevated `1 px` card (`View.BackgroundNormal`) with `2 px` `ForegroundPositive` left bar:
     - Header: `Edited · 1 file · +210 -0` + right-aligned `block 1420` chip.
     - Body: Clickable file row (`M crates/harutal-agent/tests/turn_sync.rs  +210 -0`) with inline collapsible unified diff **and** `[Open in Inspector ↗]` button.
   - **Compaction card:** Elevated `1 px` card with subtle dashed/solid structural top/bottom rule:
     - `[summary block 0–1408] · freed 612,400 chars · complete/range` — expandable summary text; failed/unclosed transactions remain visible only in Raw Events.
   - **Compaction reminder row:** Compact single-line audit card (`Context reminder · soft · 400,000 / 869,952 (46.0%) · 12 blocks`) expandable to exact aggregates.
   - **Collapsed diagnostics:** Contiguous `provider_items_dropped` collapse into one summary row (ADR 0032) whose plain-language text explains why replay items were omitted; clicking it expands per-record details (block, assistant-message seq, item kinds, reason), while legacy warnings without details show the aggregate count and a note. Recovered `response/chain-reset` renders as a quiet informational line, **never** as a red terminal `"Send your message again to retry"` failure card.
4. **Tier C — Active Step, Live Reasoning, Approvals & Failures:**
   - **Live reasoning (`ReasoningRow` — DeepSeek Harness pattern):** Stays collapsed on **one stable line** by default (never auto-expands or auto-collapses across step transitions, preventing vertical layout bounce). While actively streaming, displays an accent-tinted `Thinking` label + the **live tail of the latest non-blank line** (leading `…` / subtle left-edge fade when clipped). Once answer text begins or the thought commits, settles cleanly at the exact same height to muted `Think` + the **first non-blank line** (trailing `…`). Clicking anywhere on the row toggles a bounded scrollable prose body (`<= 360 px`), and manual expansion persists seamlessly across the streaming → committed transition.
   - **Active `run_code` block:** Separated by a hairline top rule, showing the running `run_code` Python + streaming stdout; auto-collapses into Tier A/B once the next step begins.
   - **Hover Block Badge:** Hovering any committed row reveals a crisp top-right monospace chip (`block 1420` or `before block 0`); clicking copies `block 1420` to clipboard and flashes `Copied`.

---

## 3. Composer & Host-Rendered Approval Gate (`UI-02`)

### Composer (Anchored at Bottom of `CentralPanel`)
- Full width of the centered composer column (`READING_MAX_WIDTH = 800 px`) inside `CentralPanel` — **never** squeezed into the left sidebar.
- **Draft-while-running:** Textarea stays editable while the agent works (with subtle placeholder *"Draft next message (press Stop or wait for idle to send)..."*); `Enter` sends only when idle (`Shift+Enter` inserts newline).
- **Action Button:**
  - Idle → `Send` button (`Selection.BackgroundNormal` fill, `Selection.ForegroundNormal` text).
  - Active (any streaming, retry wait, program/shell run, approval wait, compaction, discovery) → solid **`■ STOP`** breaker (`ForegroundNegative` fill, high-contrast text, enabled immediately, `Esc` triggers immediately without confirmation).
- **Image attachments:**
  - One `Attach images` button sits on the left of the composer footer (disabled with a reason pointing to `Settings → Provider & Model → image_input` when capability is false). Images also attach by drag-and-drop and `Ctrl+V` clipboard paste.
  - Sending an image to the configured provider is presumed: there is no privacy strip or secrets warning.

### Host-Rendered Approval Gate (`UI-02`)
- Pinned directly above the Composer inside `CentralPanel` whenever an approval is pending.
- Visually unspoofable by model output: **`2 px` `ForegroundNeutral` (amber) border**, `Approval required` badge, tool name (`shell.exec`), `Secrets redacted` note, full exact command + resolved `cwd`, and three visually distinct buttons (one filled primary action):
  - **`Allow once`** `[Enter]` *(filled primary accent)*
  - **`Allow for session`** *(secondary neutral; exact-call scope note: applies only to this identical command + directory; cleared on mode change or session end)*
  - **`Deny`** `[Esc]` *(danger outline, distinct from the solid red `■ Stop` breaker below)*

---

## 4. Collapsible Right Inspector Drawer (`UI-03`, `UI-04`)

Reclaims ultrawide dead space and adapts cleanly on smaller displays (auto-hidden `< 1320 px`, toggleable via top-bar button or `Ctrl+Shift+I`). Built as a clean **tabbed panel host** so post-v1 panels (file tree, git graph, subagent tree, memory browser) plug in without layout rewrites.

Three v1 tabs:
1. **`Changes`** *(Codex + `DSH-better-sidebar` inspired):*
   - `Diff scope` toggle: `This turn` (default; latest/active turn) or `Whole session`, filtering the aggregated file list (`M turn_sync.rs +210 -0`, `M actor.rs +42 -8`, `M projection.rs +18 -3`) derived purely from committed `fs.write`/`fs.edit` events in the session projection.
   - Clicking any file shows the unified diff for each contributing block (`block N · +A -R`) with syntax-tinted `+`/`-`/`@@` hunk lines and a `Jump to block ↗` link; per-block diffs are grouped from the recorded edit events and cached/virtualized.
2. **`Context & Blocks`:**
   - Live exact budget panel (`last_input_tokens`, `last_cached_input_tokens` + cache hit %, effective budget `E = W - O - M`, active tier, live summaries count/chars, staged/projected image bytes) + idle **`Run full compaction`** button.
   - Filterable table of live & shadowed blocks (`block 0`..`block 1424`) showing `measured_tokens`, `chars`, tool summary, turn boundary separator (`── protected current turn ──`), and click-to-copy block ID.
3. **`Raw Events`** *(replaces the top-of-timeline `Raw events · 20072` dump):*
   - Structured `.jsonl` card list (`seq`, UTC timestamp, event kind badge, expandable pretty JSON, quick filter by `all` / `compaction` / `errors` / `tools`) + `Open session folder` button.

---

## 5. Paradox-Style Nested Lockable Tooltips (`UI-05`)

Implements CK3 / Victoria 3's progressive disclosure while explicitly avoiding *Victoria 3*'s "tooltip maze":

### Strict Rules
1. **Live data on Layer 1, concepts/formulas on Layer 2.** Hovering `26.2%` immediately shows `241,017 / 918,528 tokens`, `91% cached`, and thresholds — never generic prose first.
2. **Configurable lock mode** (stored in UI preferences / Settings):
   - Default **`Timer (450 ms) + Middle-Click`**: initial `250 ms` open delay (prevents sweep spam) → thin `2 px` `Selection.BackgroundNormal` progress bar fills along the top edge over `450 ms` → locks open (or middle-click / click locks instantly).
   - Optional **`Manual lock only`**: never auto-locks on timer; middle-click or click locks.
3. **Stack discipline:**
   - Max depth **`3`**, strictly acyclic glossary graph.
   - Once Layer $k$ is locked (`2 px` left accent bar + `[×]` button), moving the cursor outside the stack **never** dismisses or overwrites it.
   - Hovering a dotted-underlined interactive token *inside* a locked tooltip opens Layer $k+1$ adjacent to it (`200 ms` pointer grace corridor).
   - `Esc` pops the topmost layer; clicking outside the stack closes all layers.
4. **Direct Settings Deep-Links:** Locked tooltips include a `[Settings → <Section> · <Field> ↗]` action button that opens Settings directly on that tab and flashes/focuses that exact control.

### Primary Wired Targets
- Context meter and top-bar Context Tape `% cache` readout (`26.2%` / `91% cache`) → thresholds, effective budget $E$, progressive cache-reset explanation (`CacheHit` child layer), instructions, `[Settings → Compaction ↗]`
- Top-bar badges (`STATEFUL`, `AUTODETECT`, `DANGER`, `AGENTS.md`, `<1M WINDOW`) → live details + `[Settings → Provider/Permissions ↗]`
- Settings provenance chips (`default` / `discovered` / `user`) → full resolution chain + `[Reset]`
- Timeline error/compaction chips (`PROTECTED_BOUNDARY`, `[summary block I–J]`, `block N`) → rule explanation + `[Open in Inspector ↗]`

---

## 6. Schema-Driven Settings View (`UI-06`)

Opens cleanly inside `CentralPanel` (preserving the full-height left sidebar so sessions remain visible and clickable; `Esc` or `Close Settings` returns to the timeline).

- **6 Left-Aligned / Top Sub-Tabs:** `Provider & Model` | `Agent` | `Permissions` | `Compaction` | `Limits` | `Data & About`.
- **Every setting row uses one uniform layout:**
  - Label + short 1-line help text (with Paradox-hoverable glossary terms)
  - Control + effective value
  - **Provenance badge** (`default` / `discovered` / `user`, Paradox-hoverable) + **Reset** button (enabled when overridden)
  - Inline validation error row (highlighted in `ForegroundNegative`; invalid edits never mutate `config.toml`)
- **Provider & Model highlights:**
  - `response_state` (`autodetect` default / `stateless` / `stateful`) showing live `"Autodetected: fireworks-nexus using stateless Responses"` cache readout when present.
  - `prompt_cache_key` toggle (ADR 0033).
  - Write-only credential box with masked preview, active source badge (`keychain` / `file (0600)` / `env:VAR`), and fallback warning.
- **Compaction highlights:**
  - Live visual preview bar showing the 4 ordered ratio ticks (`0 < reminder < hard_push < enforce < complete < 1`), `max_summary_chars`, `reminder_interval_tokens`, and sub-1M recomputed warning when applicable.
- **Data & About highlights:**
  - Resolved XDG paths, workspace session count, MITNC-1.1 license, `Open logs folder`, **plus a read-only "Desktop Appearance (OS/Qt)" provenance card** showing which theme source (`kdeglobals` / `qt6ct` / `xdg-portal`) and OS fonts (`UI` + `Mono` + sizes) Harutal detected, with a `Reload OS theme` button and the Paradox tooltip lock mode toggle.
- **Mid-Session Confirmation Modal:** Changing provider/model/protocol/`response_state` or compaction ratios during an active session opens a centered focus-trapped dialog warning about prompt cache, opaque reasoning items, and stateful chain invalidation (`Switch anyway` / `Cancel`).

---

## 7. Empty, Onboarding & Log-Repair States (`UI-07`)

1. **No Workspace Open:** Clean centered empty state with `32×32` **Pinch H** mark, `"Open a workspace folder to start a session"`, primary `Open workspace…` button, and secondary `Open Settings` link (Settings remains fully usable).
2. **No Provider/Model Configured:** Composer clearly disabled with a direct inline **`Configure provider in Settings →`** button (never a mysterious grayed-out dead end like DSH!).
3. **Truncated Trailing Log (Repairable Crash Artifact):** High-visibility amber banner showing filename, valid event count (`2,961 valid events`), trailing damaged byte count, exact explanation that damaged bytes are preserved verbatim in `events.jsonl.truncated` (no-clobber), and two buttons: **`Repair truncated log`** and **`Open logs`**.
4. **Mid-Log Corruption / Sequence Gap (Fatal):** Red banner naming exact line/sequence gap, `Open logs` button, and **no repair button** (strictly non-destructive).

---

## 8. Native Qt / OS Theme & Font Integration (`UI-08`)

- Implemented in `crates/harutal-app/src/os_theme.rs` (~150–200 lines of pure Rust, zero Qt C++ deps).
- Resolution precedence: `kdeglobals` → `qt6ct`/`qt5ct` → `org.freedesktop.portal.Settings` (`color-scheme`, `accent-color`, live `SettingChanged`) → `egui::Visuals` fallback.
- Exact color mapping follows `[os_theme.kdeglobals_map]` in [ui-tokens.toml](ui-tokens.toml).
- Contrast guard: after parsing any user theme, verify `text_primary` vs `canvas_bg` (`>= 4.5:1`) and `text_muted` vs `canvas_bg` (`>= 3.0:1`), nudging only derived hairlines/muted ink if a quirky custom theme would otherwise fail legibility.
- OS fonts resolve via `kdeglobals` `[General] font` & `fixed` → `qt6ct.conf` → `egui_system_font_provider` (zero bundled `.ttf` fonts).

---

## 9. Layer 3 — Executable `egui_kittest` Verification Matrix

Agents implementing or revising the GUI MUST pass **both** programmatic layout/geometry assertions in `egui_kittest` **and** visual snapshot review against Layer 1 (`prototype.html`).

| ID | Scenario & Fixture | Viewport | Mandatory `egui_kittest` Geometry & Behavioral Assertions |
|---|---|---|---|
| **UI-01** | Active run (`b1424`, 11 probe steps + 1 edit + 1 compaction + 1 streaming block, Breeze Dark) | `1440×900` | `composer.left() >= sidebar.right()`; `composer.width() >= central.width() * 0.85`; `sidebar.height() == window.height()`; timeline content spans the central width minus its small horizontal margin; assistant responses use the distinct `View.BackgroundNormal` surface; user messages use the right-aligned `View.BackgroundAlternate` bubble; 11 consecutive probe blocks render as **1** collapsed macro-row (`Explored · 11 steps`); `Edited · 1 file · +210 -0` visible without expanding; no `Result: null` or default `timeout 300.0 s`; `Raw events` NOT pinned above timeline; `Stop` button enabled. |
| **UI-02** | Pending Approval Gate (`shell.exec`, Breeze Dark) | `1280×800` | Approval card pinned above Composer inside `CentralPanel`; `approval.left() >= sidebar.right()`; displays full command, cwd, exact-call session-grant note; sidebar shows `NEEDS YOU (1)` above `ACTIVE`; `Enter` triggers `Allow once`, `Esc` triggers `Deny`. |
| **UI-03** | Right Inspector open — `Changes` & `Context & Blocks` tabs | `1600×900` | `inspector.right() == window.right()`; `inspector.left() >= central.right()`; clicking file row renders unified diff; `Context & Blocks` shows exact `u64` `last_input_tokens` and `last_cached_input_tokens` (zero estimates). |
| **UI-04** | Responsive auto-collapse on portrait / narrow split window | `480×800` & `900×600` | Inspector auto-collapsed `<1320px`; sidebar collapsed behind `☰` overlay drawer `<880px`; no horizontal overflow or clipped buttons in top bar or composer; all controls remain clickable down to `480px`. |
| **UI-05** | Paradox Nested Lockable Tooltip stack | `1280×800` | Hovering Context Meter opens Layer 1 with live numbers first; middle-click locks Layer 1; hovering child term opens Layer 2 without dismissing Layer 1; depth capped at 3; clicking `[Settings → Compaction ↗]` navigates to Compaction tab and closes tooltip stack; `Esc` pops one layer. |
| **UI-06** | Settings (all 6 tabs + mid-session modal) | `1280×800` | All 6 tabs render cleanly inside `CentralPanel` while sidebar stays visible; provenance badges (`default`/`discovered`/`user`) + validation errors render inline; mid-session protocol switch opens confirmation modal with focus trap; `Data & About` displays detected OS/Qt theme source & fonts. |
| **UI-07** | Empty, No-Provider, Truncated-Tail Repair, Fatal Corruption | `1280×800` | No-workspace shows welcome CTA; no-provider shows direct Settings link; truncated-tail shows `Repair truncated log` + `events.jsonl.truncated` explanation; fatal mid-log error shows `Open logs` and NO repair button. |
| **UI-08** | Native Qt Palette Parity (synthetic `kdeglobals` fixtures: Breeze Dark, Breeze Light, Gruvbox Dark) | `1280×800` | `os_theme` loads exact RGB values from synthetic `kdeglobals` & `qt6ct.conf`; light mode sets `visuals.dark_mode = false`; contrast ratio `>= 4.5:1` for primary text on all 3 fixtures; `Pinch H` logo renders with `Selection` accent. |
| **UI-09** | Composer Image Staging & Lightbox | `1280×800` | Privacy notice hidden when 0 images staged; appears inline when ≥1 image staged; clicking timeline thumbnail opens zoomable lightbox with filename, dimensions, and SHA-256. |
| **UI-10** | Scroll Stability & Hover Block Copy | `1280×800` | Expanding a macro-row or `Think` card keeps clicked header anchored (no jump); scrolling up disengages `following`; hovering committed row paints `block N` badge; clicking copies `block N`. |

### Visual Comparison Workflow for Agents
1. Open [prototype.html](prototype.html) in a headless browser (or inspect the exported reference PNG images for `UI-01`..`UI-08`).
2. Run Harutal's cross-platform `egui_kittest` (`wgpu`) visual-parity test suite with `HARUTAL_SNAPSHOT_DIR=target/ui-snapshots cargo test -p harutal-app --lib visual_parity` to verify pixel/geometry invariants and export lossless PNG captures (`01`..`12`).
3. Inspect both reference PNG and `egui_kittest` PNG side-by-side to catch alignment, contrast, truncation, and spacing discrepancies before finishing the milestone.
