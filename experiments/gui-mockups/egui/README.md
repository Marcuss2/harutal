# egui-mockup — Harutal GUI framework comparison (egui / eframe 0.38.1)

A standalone, native **egui/eframe 0.38.1** mockup of the Harutal / DeepSeek Harness scene described by `common/scene.json` in the GUI-framework comparison (ADR 0002). It renders the same 1600×1000 scene and three runtime themes as the GPUI mockup, with the deliverable screenshots, release-build measurements, and a native resizable window.

- Framework: **egui / eframe 0.38.1** + **egui-wgpu 0.38.1** + **wgpu 30.0.2** (Vulkan on this machine), standalone crate (empty `[workspace]` table in `Cargo.toml`; does not join the Harutal root workspace).
- Scene data: read from `../common/scene.json` at compile time (`include_str!`) — all content and theme tokens come from that file.
- Themes: `dsh` (DeepSeek Harness dark), `wagecage-dark`, `wagecage-light`; runtime switching via keyboard `T`, the top-bar theme control, or `--theme`.
- Native window: resizable from 720×480 up, initial 1600×1000, responsive layout (see [Responsive native layout](#responsive-native-layout)).
- Offscreen screenshots/benchmark: deterministic 1600×1000 via `egui_kittest` headless wgpu.

## Build and run

Prerequisites: Linux with a Wayland or X11 session and a Vulkan or GL driver (this machine: Arch Linux, Hyprland 0.57.2 / Wayland, AMD RX 9070 XT / RADV), Rust 1.100.1 (2021 edition).

`~sh
cd experiments/gui-mockups/egui
cargo build --release                      # binary: target/release/egui-mockup
./target/release/egui-mockup               # native window, DSH dark, 1600x1000
./target/release/egui-mockup --theme wagecage-dark
./target/release/egui-mockup --theme wagecage-light --size 1100x700
`~

### CLI

| flag | meaning |
|---|---|
| `--theme <t>` | initial theme: `dsh` (default), `wagecage-dark`, `wagecage-light`. Accepted aliases: dark/dsh-dark/deepseek/deepseek-harness → dsh; wagecage/wc/wc-dark → wagecage-dark; wc-light/light → wagecage-light |
| `--size <W>x<H>` | initial native window inner size in logical pixels (default 1600×1000); minimum is 720×480 |
| `--animate` | animate status pulses using wall-clock time (default: fixed frame for determinism) |
| `--screenshot <theme> --out <file>` | render one theme offscreen at exactly 1600×1000 and write a PNG |
| `--screenshot-all <dir>` | write `dsh-dark.png`, `wagecage-dark.png`, `wagecage-light.png` (1600×1000 each) into `<dir>` |
| `--bench [--warmup 30] [--frames 240] [--bench-backend hardware\|software] [--out <json>]` | offscreen wgpu render benchmark (30 warm-up + 240 measured frames), prints JSON and optionally writes it to a file |
| `--onscreen-bench <frames> [--out <json>]` | native eframe window benchmark: 30 warm-up frames + N measured frame intervals (vsync-paced), prints JSON |
| `--switch-after <s> --switch-to <theme>` | native mode: switch theme in-process after the window has been up for s seconds (used by the memory script) |

In the native window: press `T` to cycle DSH Dark → WAGECAGE Dark → WAGECAGE Light (ignored while the composer has keyboard focus, so typing “t” works), or click the small theme button at the right of the top bar. The composer accepts typing (single-line `TextEdit`); it does not send.

### Reproduce the artifacts

`~sh
cd experiments/gui-mockups/egui
cargo build --release
./target/release/egui-mockup --screenshot-all ../artifacts/egui

# offscreen benchmark (3 runs) + optional software request
for i in 1 2 3; do
  ./target/release/egui-mockup --bench --theme dsh --warmup 30 --frames 240 \
    --out ../artifacts/egui/bench/bench-dsh-hardware-run$i.json
done

# on-screen benchmark (3 runs)
for i in 1 2 3; do
  ./target/release/egui-mockup --theme dsh --onscreen-bench 240 \
    --out ../artifacts/egui/bench/onscreen-dsh-run$i.json
done

# native memory (3 idle launches + 3 in-process theme-switch runs)
python3 scripts/measure_memory.py --runs 3 --settle 2.5
`~

The screenshot, benchmark and memory commands write into `../artifacts/egui/` (already populated; see [Artifacts and measurements](#artifacts-and-measurements)).

## Themes and typography

All colors come from `common/scene.json`’s `themes` tokens (palette, radii, borders, shadows) through a shared token layer in `src/theme.rs`; widgets never hardcode a theme color.

| theme | palette / language | fonts |
|---|---|---|
| `dsh` | dark, quiet, dense; rounded 4/8/12/16/20 px corners, 1 px hairline borders, flat soft surfaces, blue-tinted selected outline, circular send button | Noto Sans (body), Montserrat Bold (brand), IBM Plex Mono (code/meta) |
| `wagecage-dark` | editorial/brutalist: square corners, 2 px hard borders, 4/4 px hard offset shadows in blue `#2d4be4`, ledger rows, hard-grid table, bordered transcript panels, uppercase condensed labels, blue primary buttons with offset shadow | Roboto (body), Roboto Condensed SemiBold/Bold (uppercase labels/buttons/section headings, tracked), IBM Plex Mono (meta/chips/code) |
| `wagecage-light` | same WAGECAGE language with the light palette; hard shadows and borders in ink `#272623`, blue `#2d4be4` accents | same |

Fonts: static TTF instances were generated from `../common/fonts` with fonttools `varLib.instancer` (Noto Sans 400/600/700, Montserrat Bold, Roboto 400/500/700, Roboto Condensed 600/700, IBM Plex Mono Regular/Medium) and committed under `assets/fonts/` together with the OFL license texts. IBM Plex Mono (Reserved Font Name) is unmodified. These are loaded explicitly in `theme::install_fonts`; egui’s default fonts are not relied on.

## Responsive native layout

**Bug report fixed:** the native window did not scale when resized — `main.rs` pinned `with_min_inner_size([1600, 1000])` and `AppState::draw` drew the scene into a fixed 1600×1000 rect. Now the native window is genuinely resizable and the layout uses the actual available viewport rect.

What changed:

- `main.rs`: minimum inner size relaxed to **720×480**; initial size defaults to 1600×1000 (or `--size WxH`); window stays resizable.
- `app.rs`: `AppState::draw` uses `ui.max_rect()` and `layout_regions(root)`:
  - sidebar width = `clamp(0.18 × w, 170, 255)`
  - inspector width = `clamp(0.27 × w, 260, 390)`
  - center column = remainder (flexes)
  - At 1600×1000 this is exactly 255 / 390 / 955, so the reference screenshots are unchanged.
- `center.rs`: `column_width(center_w) = min(760, center_w − 32)`. The virtualized transcript plan, markdown/table measure cache key, user bubble wrap, WAGECAGE assistant panel, composer card and bottom fade all use the computed column width, so resizing re-measures and reflows. The top bar lays out the theme toggle first and drops items in order **workspace crumb → Subagents → badges → Productivity Mode** until the remaining items fit. The composer drops right-cluster items (**model → speed → meter**) before they would cross the permission chip.
- `inspector.rs`: the tab strip has three width tiers (≥ 389 px: full labels + panel controls; ≥ 290 px: compact 8.4/8.0 px type, panel controls hidden; below: 7.2/7.0 px) so all four tabs plus `+` fit on the narrower rail at 1100 px window width. The main agent card height is computed from the wrapped description galley and its divider/footer offsets follow; the child card width is `clamp(main_w − 66, 120, 276)`; the title ellipsizes on one row; the meta row hides the member/task detail before it can collide with the right-aligned subagent count; the scroll area scrolls the workspaces list when height is short; bottom rows stay pinned.
- `sidebar.rs`: already draws relative to its rect (widths/heights of rows, scroll area); at 600 px height the workspaces list scrolls in its shortened viewport.

Region maths at the verified sizes:

| native window | sidebar | inspector | center | reading column |
|---|---|---|---|---|
| 900×600 (near minimum) | 170 | 260 | 470 | 438 |
| 1100×700 | 198 | 297 | 605 | 573 |
| 1600×1000 | 255 | 390 | 955 | 760 |
| 2000×1250 | 255 | 390 | 1355 | 760 |

**Verification performed.** The release binary was launched with `--theme …`, then made floating and resized to exact logical sizes with Hyprland 0.57.2 Lua dispatchers (`hl.dsp.window.float`, `hl.dsp.window.resize {x,y}`, `hl.dsp.window.move`; Hyprland tiles new windows by default and no longer accepts the classic `hyprctl dispatch resizewindowpixel` syntax). App content was captured with `grim -g "100,100 WxH"` at 1.5 scale and inspected visually. Raw captures are kept in `../artifacts/egui/resize/`:

| logical size | theme | capture (physical, 1.5×) | file |
|---|---|---|---|
| 900×600 | dsh | 1350×900 | `resize/native-900x600-dsh.png` |
| 1100×700 | dsh | 1650×1050 | `resize/native-1100x700-dsh.png` |
| 1100×700 | wagecage-dark | 1650×1050 | `resize/native-1100x700-wagecage-dark.png` |
| 1100×700 | wagecage-light | 1650×1050 | `resize/native-1100x700-wagecage-light.png` |
| 1600×1000 | dsh | 2400×1500 | `resize/native-1600x1000-dsh.png` |
| 2000×1250 | dsh | 3000×1875 | `resize/native-2000x1250-dsh.png` |

Observed in the captures and fixed during verification:

- 1100×700 (dsh and both WAGECAGE themes): sidebar 198 / inspector 297 / center 605; center title + Productivity Mode + Advisor + theme control on the top bar (crumb and Subagents dropped); transcript column 573 px with reflowed GFM table; composer keeps speed + model and drops the meter; inspector shows all four tabs + “+” in the compact tier; meta row shows “Team task board” and “9 subagents” with a clear gap; main card description wraps in 3 lines with divider/footer fitting.
- 2000×1250: rails stay 255 / 390; center grows to 1355 with the 760 px reading column centered; all top-bar items (crumb, Subagents 0/9, badges), all inspector content and all composer controls are visible; the agent tree is positioned in the extra vertical space without stretching.
- 900×600: inspector title ellipsizes (“Tasks · Rust AI harness …”), meta detail dropped, composer drops the model selector (keeps meter + speed + send), sidebar workspaces list scrolls in a short viewport; no overlapping regions.
- An earlier iteration overlapped “0 tasks” with “9 subagents” in the inspector meta row at 1100/900 px; that was found by inspecting the captures and fixed by measuring the meta groups and hiding the detail first (re-captured and re-inspected).
- 1600×1000 native capture matches the offscreen screenshot layout.

**Offscreen screenshots and benchmarks are still exactly 1600×1000**: they use an explicit 1600×1000 screen rect (`egui_kittest`) / wgpu texture, independent of the native window size. The native window remains runnable at 1600×1000 (its default).

## Libraries: needs → crates

All versions verified current on crates.io / docs.rs during this task; exact resolved versions are in `Cargo.lock`.

| need | crate | version | license | how it is used / notes |
|---|---|---|---|---|
| Native window, app loop, wgpu backend | `eframe` | 0.38.1 | MIT OR Apache-2.0 | `run_native` (features: wgpu, wayland, x11, default_fonts, accesskit, clipboard, links) |
| Immediate-mode UI, layout, painting, input | `egui` | 0.38.1 | MIT OR Apache-2.0 | all widgets, `Context`, galleys, `TextEdit`, scroll areas |
| Custom wgpu paint/bench state | `egui-wgpu` | 0.38.1 | MIT OR Apache-2.0 | `RenderState`, `Renderer`, headless `WgpuSetup` for the offscreen benchmark |
| Headless offscreen rendering + snapshot tests | `egui_kittest` | 0.38.1 | MIT OR Apache-2.0 | offscreen 1600×1000 wgpu rendering for PNG screenshots and UI tests (features: wgpu) |
| Markdown: paragraphs, lists, inline code/links/strong | `egui_commonmark` | 0.27.0 | MIT OR Apache-2.0 | `CommonMarkViewer` + `CommonMarkCache` for paragraph/list blocks (feature: pulldown_cmark; compatible with egui 0.38). Headings and the GFM table are custom (see gaps) |
| Icons (Phosphor) | `egui-phosphor` | 0.15.0 | MIT OR Apache-2.0 | icon font glyphs (regular set) for nav, buttons, chips, badges, git-style tree |
| Low-level GPU API | `wgpu` | 30.0.2 | MIT OR Apache-2.0 | used directly for the offscreen benchmark target texture and adapter info (features: std, vulkan, gles, dx12, metal) |
| PNG encoding for screenshots | `image` | 0.25.10 | MIT OR Apache-2.0 | PNG writer (feature: png only) |
| Scene data parsing | `serde` / `serde_json` | 1.0.230 / 1.0.157 | MIT OR Apache-2.0 | parse `scene.json` (theme tokens deserialized into typed structs; palette parsed from hex) |
| Blocking on async wgpu setup | `pollster` | 0.4.0 | Apache-2.0/MIT | `block_on` in screenshot/bench harness |
| Diagnostics | `log` / `env_logger` | 0.4.35 / 0.11.13 | MIT OR Apache-2.0 | optional logging |

Considered but not used (not needed for a single-scene visual mockup):

- `egui_extras` 0.38.1 (declared, image feature available): its `TableBuilder` was not used because the GFM table needed custom inline bold/code and WAGECAGE hard grids; retained for ecosystem completeness/future image support.
- `egui_dock` / `egui_tiles`: docking/tiling frameworks are for multi-panel workspaces; the scene is a fixed three-region layout that is simple to lay out directly and easier to make responsive.
- `egui_code_editor` / syntax-highlighting editors: the composer is a single-line input in this prototype.
- `egui-notify` / toast crates, `egui-file-dialog`: no notifications/file dialogs in the scene.
- `egui_commonmark` table support: evaluated and rejected for the scene table because its table overflowed horizontally at 1600 px and could not express the required DSH/WAGECAGE table treatments; a custom GFM table renderer is used instead.

## What was custom-built, and why

egui is an immediate-mode toolkit, not a widget library with an IDE shell. The look of the reference scene (DSH-style sidebar/top bar/inspector/composer, WAGECAGE editorial chrome) is therefore custom-painted on top of egui primitives; existing ecosystem crates cover windowing, GPU, markdown blocks, icons and offscreen rendering.

| module | role |
|---|---|
| `src/main.rs` | CLI parsing, native eframe launch, screenshot modes, bench modes, unit tests |
| `src/scene.rs` | `scene.json` structs + palette hex deserialization, theme aliases/cycle, layout constants |
| `src/theme.rs` | font installation (static TTF instances), egui `Style` per theme (text styles, spacing, markdown style), token helpers, rounded/hard boxes with shadows, text layout helpers |
| `src/sidebar.rs` | brand, New Session, nav rows, workspaces heading/icons, workspace/session ledger rows with ages, “Show 32 more sessions”, pinned bottom rows |
| `src/center.rs` | top bar (breadcrumb, Productivity Mode/Advisor pills, Subagents counter, theme control), chat/trajectory tab strip, virtualized transcript (only visible blocks are laid out), commonmark block rendering, custom headings, user bubble + meta, status row with animated pulse, composer with all controls |
| `src/table.rs` | custom GFM table: hard/hairline rules, header row, inline bold and code spans, per-row measured heights, wraps at the current column width |
| `src/widgets.rs` | hover-tracking clickable hit areas, text painting, word-wrapped text helpers |
| `src/inspector.rs` | tab strip (responsive tiers), panel controls, title/meta, wrapping filter chips, agent-tree cards (main card with measured description, connectors, “9 waiting” node, child card, Expand) |
| `src/app.rs` | `AppState`, theme cycling/shortcut, markdown block splitting, transcript height cache, responsive region split, unit tests |
| `src/offscreen.rs` | headless kittest wgpu screenshot renderer (1600×1000 PNG) and the custom full-scene wgpu benchmark loop |
| `scripts/measure_memory.py` | native memory measurement (/proc status + smaps_rollup, hyprctl window detection), writes `measurements/memory-raw.json` and stderr logs |

Notable deliberate details:

- **Virtualized transcript:** markdown blocks are split (headings, table, list/paragraph chunks) and measured once per `(theme, md_width)`; each frame only visible blocks are laid out/painted inside a `ScrollArea::show_viewport`, with a bottom fade into the composer.
- **Compact virtualized list:** dimensions are constants from the scene tokens (row heights 23 px, nav 28 px, etc.) so the 1600×1000 reference layout is reproducible; the transcript scrolls while the sidebar pins its bottom rows.
- **Theme switch is live and cheap:** switching theme re-applies egui style/font family choices and clears the transcript measure cache key (theme id is part of the key); no process restart, no memory growth observed.
- **WAGECAGE isn’t a recolor:** separate layout treatment for sidebar ledger rows, top-bar square labels, bordered user/assistant panels, hard-grid table, square chips/buttons with 4/4 offset shadows, hard-square tabs, square send button and square context ring.

## Known gaps / limitations

- **Markdown bold:** `egui_commonmark` (like egui’s default text layout) renders `**strong**` by brightening the color only; there is no synthetic bold weight. Headings and table inline bold are custom-painted with real bold/semibold font faces; `**strong**` inside paragraphs is color-emphasized only.
- **Table:** the scene’s GFM table is rendered by the custom `table.rs` (not `egui_commonmark`’s table) for the reasons above; generic markdown tables outside this scene are not styled by it.
- **Interaction scope:** the mockup is a visual prototype. Hover states work on clickable surfaces, the theme control and `T` cycle themes, the composer accepts typing, and inspector tabs are clickable to switch the active tab; navigation/sidebar/top-bar pills and the inspector’s “+ New task” etc. are static visuals (no backend, no session switching, no send). Text is painted via galleys, so text selection/copy is not implemented.
- **Accessibility:** AccessKit is enabled in eframe, but custom-painted widgets do not yet expose individual accessibility labels/roles beyond the hit areas and text fields; not audited with a screen reader.
- **CJK/IME:** the scene is English; no CJK fallback font is bundled. egui supports IME, but it was not exercised here.
- **GPU/driver coverage:** only the AMD RADV Vulkan adapter on this machine was available. No CPU Vulkan adapter (lavapipe/llvmpipe) exists, so the `--bench-backend software` request fell back to the hardware adapter and must not be read as a software-rendering number. RADV also prints a “not a conformant Vulkan implementation” warning on stderr.
- **egui on-screen vs offscreen:** the on-screen benchmark is vsync-capped at the compositor’s 120 Hz; it cannot measure raw render throughput. See caveats in `../artifacts/egui/measurements.md`.
- **Clippy:** `cargo clippy --release --all-targets` reports 18 style warnings (13 “identical blocks” in theme branches, 3 `too_many_arguments` on widget helpers, 2 minor lints); `cargo build --release` has zero warnings. `cargo fmt --all --check` passes and `cargo test --release` passes 10 tests.
- **Scope:** this crate intentionally does not touch the Harutal root workspace, `common/`, `docs/`, or the GPUI mockup.

## Artifacts and measurements

All under `experiments/gui-mockups/artifacts/egui/` (raw logs kept in `bench/` and `logs/`):

| artifact | what |
|---|---|
| `dsh-dark.png`, `wagecage-dark.png`, `wagecage-light.png` | 1600×1000 exact offscreen content captures (egui_kittest + wgpu), visually inspected |
| `measurements.json` / `measurements.md` | machine-readable + human-readable summary: environment, binary facts, raw/median memory and render numbers, resize verification, caveats |
| `measurements/memory-raw.json` | per-run native memory samples (VmRSS, VmHWM, PSS, anon/file Rss, window-visible time) |
| `bench/bench-dsh-hardware-run{1,2,3}.json` + logs | offscreen wgpu benchmark: 30 warm-up + 240 measured frames each |
| `bench/bench-dsh-software-requested-run1.json` + logs | requested CPU backend; actually fell back to the same AMD Vulkan adapter (see caveats) |
| `bench/onscreen-dsh-run{1,2,3}.json` + logs | native eframe on-screen frame intervals (vsync-paced) |
| `resize/native-*.png` | native window captures at 900×600, 1100×700 (dsh, wagecage-dark, wagecage-light), 1600×1000 and 2000×1250 (physical 1.5× pixels) |

Summary of the recorded release run (binary: 22,997,512 bytes / 21.93 MiB, sha256 `b7ded70ea5f10b03ad81d6d815df15a8b11e22be635de980a10d4923f53c33a9`; rebuilds produce a new hash — see `measurements.json` for the measured binary’s hash):

| metric | result (median of 3 runs) |
|---|---|
| idle native memory (dsh) | VmRSS **90,484 kB** (88.4 MiB), PSS **51,509 kB**, VmHWM 92,440 kB; anon RSS 21,824 kB, file RSS 68,644 kB; GPU/driver memory excluded |
| memory after in-process switch dsh → wagecage-dark | VmRSS **90,216 kB**, PSS **51,363 kB** — no meaningful change (within noise) |
| window visible after spawn (proxy) | 0.048 s median (not an in-app first-frame metric) |
| offscreen render (AMD RX 9070 XT RADV Vulkan, 1600×1000 Rgba8Unorm, no vsync/present/readback, 240 frames) | mean **0.2736 ms**, p50 **0.2672 ms**, p95 **0.2964 ms**, p99 **0.3024 ms**, min 0.2610 ms, max 0.3143 ms, stdev 0.0106 ms; implied **3,655 fps** mean; UI+tessellate 0.1312 ms, render+wait 0.1424 ms |
| on-screen native window (Hyprland 120 Hz, vsync) | mean **8.334 ms**, p50 8.332 ms, p95 **8.489 ms**, p99 8.615 ms, implied **120.0 fps** |

Details, per-run tables, commands and caveats: [../artifacts/egui/measurements.md](../artifacts/egui/measurements.md) and [../artifacts/egui/measurements.json](../artifacts/egui/measurements.json).

## Tests and validation

`~sh
cargo test --release        # 10 tests: scene parse/aliases/cycle, markdown split, table build/rows, region layout, kittest draw-all-themes + T cycle, kittest composer typing
cargo fmt --all --check
cargo build --release       # zero rustc warnings
`~

The kittest tests render the full scene offscreen for all three themes and assert the theme cycle and composer typing (including that typing “t” in the composer does not switch themes). Release smoke tests used the CLI screenshot/bench modes plus the native window on Hyprland.

## Production notes (what this framework would still need for Harutal)

egui/eframe is a strong fit for the dense, custom-painted Harutal shell shown here: one immediate-mode UI tree, wgpu rendering, small binary, fast offscreen screenshots/tests via `egui_kittest`, and straightforward responsive layout. For a production Harutal UI on this stack one would still want: accessible semantic widgets (or AccessKit integration for custom-painted cards/rows), text selection/copy and keyboard navigation across panels, virtualized lists for large session/workspace sets, CJK/IME font coverage, a real markdown table component (or upstreaming the table into `egui_commonmark` with bold weights), and a component/theme story for more than three themes. Native windowing, input, clipboard, and GPU acceleration are already covered by eframe/winit/wgpu on Linux/Wayland.
