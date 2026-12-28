# Harutal UI development guidelines

Concrete engineering and visual design rules for `crates/harutal-app`. Follow this document alongside [gui.md](gui.md) whenever adding, modifying, or reviewing any GUI surface.

Every visible element must justify its existence. If a label, border, badge, separator, or card does not help the user read state or act faster, delete it.

---

## 1. Anti-slop visual rules

### No decorative text separators (`·`, `|`, `•`)
Never concatenate distinct pieces of UI metadata with middle dots (`·`), vertical pipes (`|`), bullets (`•`), or decorative dashes inside a single string. Replace them with native layout and indicators:

| Instead of... | Use... |
|---|---|
| `workspace · Active · 2m ago` | `egui::Sides::new().shrink_left()`: left = workspace + native tinted status pill (`Active`), right = right-aligned `2m ago` |
| `run_code · ok · 18 ms · block 5` | `LayoutJob` with `leading_space = 8.0` between typed atoms (`row_atoms`) |
| `photo.png · 160×96 · 682 B · PNG` | Filename + `ui.horizontal_wrapped` rounded monospace chips (`theme.code_bg` + `theme.hairline`) |
| `Enter: Allow once · Esc: Deny · Tab: cycle` | Painted `<kbd>` keycap chips (`paint_kbd_hint`) |
| `26.5% · hard` | Percentage + native tinted tier pill beside the bar |
| `Effective: 40% · Default: 40%` | `render_effective_default_meta` (spaced label/value pairs) |
| `Retrying request (2/3) · 4s` | Natural phrasing: `Retrying request (2/3) in 4s` |
| `provider · model · reasoning: high` | `provider / model (reasoning: high)` |

### Minimal chrome, zero visual noise
- **No cards inside cards.** Avoid nested bordered frames; separate related sections with `theme.hairline` rules and consistent vertical spacing.
- **No decorative colored left borders, gradients, glows, or pulsing dots.** Reserve accent/status color for state that changes user decisions.
- **Reserve badges for exceptions.** Never render pills for ordinary default states (e.g., `workspace-write`, `stateless`, `idle`). Show pills only for active exceptions or warnings the user must act on (`Danger: Full Access`, `Approval`, `Repair`, `Active`, active compaction reminder tier). Provider-side response state is a configuration fact, not an alert: it lives in the composer model readout's hover card, not in the top bar.
- **Cut unnecessary copy.** Remove marketing slogans, explanatory paragraphs users do not need to act, redundant sublabels, and status banners that state the obvious (e.g., never render `"Locked — hover underlined terms or press Esc"`).
- **Hide internal wire/config syntax.** Never surface raw config encodings like `credential:provider` or `env:PROVIDER_API_KEY` in primary controls. Present user concepts directly (e.g., an API key field + a `Use environment variable` checkbox displaying the deterministically derived `<PROVIDER_ID>_API_KEY`).
- **One interaction per control.** Never attach both a hover popover and a separate click popover to the same button. Hover opens the informational card; left-click performs one direct action (e.g., clicking the context meter toggles the Inspector `Context` tab).

---

## 2. Native OS theming, layout, and typography

- **Inherit the OS palette and fonts (`os_theme.rs`).** Harutal reads the Linux Qt/KDE color palette (`kdeglobals`, `qt6ct`, `qt5ct`) and OS UI/monospace font sizes, with AA-contrast-verified Breeze Dark and Breeze Light fallbacks. Never hardcode arbitrary hex/RGB colors in widgets; always pull semantic tokens from `HarutalTheme::from_ctx_arc(ui.ctx())` (`win_bg`, `win_alt`, `view_bg`, `view_alt`, `fg`, `fg_sec`, `fg_muted`, `accent`, `accent_soft`, `hover_surface`, `block_hover_surface`, `response_surface`, `hairline`, `border`, `border_strong`, `pos`/`pos_soft`, `warn`/`warn_soft`, `danger`/`danger_soft`, `tip_bg`, `tip_fg`).
- **Hover tone never outranks content — and never disappears.** `hover_surface` is for small controls (tabs, quiet buttons, list rows). A whole-message highlight behind timeline prose uses `block_hover_surface`, which recesses *below* the canvas on dark schemes (`mix(win_bg, black, 0.45)`) instead of lifting toward the foreground; lifting makes a hovered assistant response as bright as a user bubble. Derive it from `win_bg` itself, never from `win_alt`: Qt schemes routinely place `Window.BackgroundAlternate` a hair below `Window.BackgroundNormal`, which makes a mix toward it land exactly on the canvas. The band must stay visibly distinct from both `win_bg` and `response_surface` (guard tests assert a channel distance of at least `24`). Give hovered blocks a top margin so the band reads as its own message.
- **Consistent geometry.** Use `CORNER_RADIUS_PX` (`2 px`) for panels, buttons, inputs, and cards (`3 px` for compact metadata chips and keycaps). Reuse `theme.primary_button`, `theme.secondary_button`, `theme.quiet_button`, `theme.danger_outline_button`, and `theme.paint_pill` rather than ad-hoc styled buttons.
- **Prevent vertical button stretching.** Inside header bars and horizontal strips, keep controls centered at their intrinsic height (`egui::Layout::left_to_right(egui::Align::Center)`); never let toggle buttons stretch to fill a `42 px` top bar.
- **Typography discipline.** Use the OS proportional font for labels, prose, and menus; reserve monospace strictly for code, diffs, commands, paths, numeric readouts, and `<kbd>` keycaps. Never change font weight on hover or selection if it causes horizontal layout shift.
- **Responsive narrow & portrait widths.** Every primary view must stay usable down to `480 px` width (portrait side monitors): collapse the sidebar into a drawer, truncate secondary titles with `egui::Sides::new().shrink_left()`, and ensure footer controls (composer model label vs. Send button, sidebar Settings footer) never clip or overlap.
- **Scale interactive geometry for 4K and HiDPI.** Never hardcode tiny pixel widths/radii for hit targets like the session minimap rail (`16 px` is unusable on 4K). Derive strip widths, marker pills, and icons from both viewport size and `theme.body_px()` (clamped cleanly, e.g., `1.0..=2.0`, as in `MinimapMetrics::for_viewport`).

---

## 3. Tooltips and hover cards

### Paradox recursive tooltips (`paradox_tooltip.rs`)
- **Dwell or middle/right-click to enter.** Hovering a trigger opens its card; dwelling (`450 ms`) or middle/right-clicking locks it so the pointer can move into the card and hover underlined sub-terms recursively.
- **Auto-dismiss on hover-out, no `×` button.** Moving the pointer outside the active card chain **and** outside every safe hover triangle dismisses the chain automatically. Do not add closing `×` buttons or instructional footer banners.
- **Safe hover triangles.** Every parent-to-child transition computes a pointer-to-edge safe triangle (`point_in_triangle` across all 8 directions) so diagonal mouse travel toward a child tooltip never closes it mid-flight.
- **Zero layout jump on lock-in.** Border thickness, padding, and typography must stay identical between unlocked and locked states; indicate lock state only by color or subtle fill, never by changing stroke width or adding/removing rows.
- **Auto-sized headers.** Compute card width from both the title and right-aligned value (`compute_tip_width`) and lay out headers with `egui::Sides::new().shrink_left()` so long provider/model names never collide.

### Floating contextual previews
- **Stay inside the owning pane.** Clamp floating preview cards (e.g., the session minimap turn-message preview) to the owning pane's bounds (`rail_rect.top()..rail_rect.bottom()`), never covering top bars or adjacent chrome.
- **Live input tooltips.** When an input accepts multiple formats (such as compaction thresholds accepting `%`, `0.xx`, or exact token counts), display a non-blocking `Order::Tooltip` card directly above the focused input with live parsed resolution and monospace example chips.

---

## 4. `egui` performance, stability, and correctness pitfalls

- **Zero scroll jitter on long timelines.** Use `egui_virtual_list` with cached height estimation for long timelines, and keep scroll frame time under budget (`scroll_frame_budget_stays_fast_with_100_files_and_1200_line_diff`). Never trigger per-frame full-diff re-parsing or uncached layout rebuilds while scrolling.
- **Never let user-sized content size a `Panel`.** `egui::Panel::top`/`bottom` are content-sized and default to an unbounded size range, so a `TextEdit` (or any scrolling region) holding pasted text will grow the panel past the viewport, push itself off-screen, and leave the neighbouring pane with zero height. Cap the panel with `.size_range(0.0..=max)` and bound the content (`ScrollArea::vertical().max_height(..)`) — see the composer card (`composer.rs` draft area + `app/render.rs` `harutal_composer` panel).
- **Markdown tables (`egui_commonmark`).** Always reset `ui.style_mut().wrap_mode = None` immediately around `CommonMarkViewer::show` inside horizontal scroll areas; inheriting `TextWrapMode::Wrap` causes `egui_commonmark` tables to crush column 0 into 1-character vertical strips.
- **Unified diffs never wrap.** Render unified diffs in horizontal scroll areas with non-wrapping full-width background stripes so `+`/`-` gutters and code columns stay aligned.
- **Unique IDs (`egui 0.38+`).** `egui::Id::new` is deprecated; always use `egui::Id::unique(...)` (remember it carries `#[track_caller]`) or explicit `.id_salt(...)` keyed by stable domain identity (`seq`, `call_id`, `compaction_id`) so sibling rows/cards never collide.
- **Clean accessibility trees.** Give custom-painted interactive widgets (`ui.allocate_exact_size`) explicit `response.widget_info(|| egui::WidgetInfo::labeled(...))`. Conversely, do not emit passive `ui.label("Allow once")` / `ui.label("Deny")` hints beside identically named buttons — paint passive keycap hints directly so screen readers and `egui_kittest` queries stay unambiguous.
- **Phosphor PUA icons must use `os_theme::phosphor_family()`.** Never render `egui_phosphor` Private Use Area codepoints inside `FontFamily::Proportional`: Linux Nerd Fonts and patched desktop UI fonts occupy the exact same PUA range (for example, turning `PAPER_PLANE_RIGHT` into a weather crescent). Always bind Phosphor glyphs to `os_theme::phosphor_family()` or paint critical icons (like `VectorIcon::Send`) as crisp vector shapes via `egui::Painter`.
- **Native dialogs need the Tokio runtime.** `rfd`'s blocking file/folder dialogs drive an `ashpd` portal request through `zbus`, which spawns tasks on the Tokio runtime; called straight from the egui thread they panic with "there is no reactor running". Always wrap them in `portal::with_portal_runtime(&runtime, …)` (`crates/harutal-app/src/portal.rs`).
- **Use maintained ecosystem crates.** Prefer established crates (`egui_commonmark`, `egui_virtual_list`, `egui_extras`) over hand-rolled markdown renderers, virtual scrollers, or table layouts.
- **Never run image codecs, hashing, or session scans on the UI thread for large inputs.** PNG/JPEG/WebP encoding and decoding take hundreds of milliseconds for a screenshot in an unoptimized dev build, so large clipboard pastes and thumbnail decodes run on worker threads that write into a shared slot and call `Context::request_repaint()` (`composer.rs`); hashes are computed once per attachment, not per frame; and sidebar summaries read bounded windows (`read_session_summary`) instead of replaying the log.

---

## 5. Verification workflow for every GUI change

1. **Deterministic state-to-view tests (`egui_kittest`).**
   - Drive animating or follow-scroll views with bounded `harness.step()` loops rather than `harness.run()`, which panics when frames keep requesting repaints.
   - Assert layout invariants directly on node `Rect`s (no overlap, no clipping, intrinsic button height, expected right/left positioning, 4K scaling).
2. **`wgpu` visual snapshot verification.**
   - Run the visual parity suite with snapshot export enabled:
     ```bash
     HARUTAL_SNAPSHOT_DIR=/tmp/harutal-snapshots cargo test -p harutal-app --lib visual_parity
     ```
   - **Visually inspect every affected PNG** before declaring work done. Check alignment, contrast, hover states, clipping, border stability, and both dark/light + narrow (`480 px`) and wide (`1440 px` / `4K`) viewports.
   - Add a new visual scenario in `crates/harutal-app/src/visual_parity_tests.rs` whenever introducing a new surface, tooltip, or interactive state.
3. **Full repository gate and live smoke check.**
   - Run `mise run check` (`mise-fmt`, `fmt`, `typos`, `clippy`, workspace tests, `rustdoc`, `cargo deny`, `cargo machete`).
   - Run `mise run app` to smoke-check the real desktop window when changing windowing, input, or GPU rendering behavior.
