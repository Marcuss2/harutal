# GPUI + gpui-component mockup — Harutal / DeepSeek Harness scene

A standalone native mockup of the Harutal (DSH-style) 1600×1000 screen built
with **gpui 0.3.0** and **gpui-component 1.1.0**, rendering from the shared
`../common/scene.json` with runtime switching between three themes: DeepSeek
Harness (`dsh`), WAGECAGE.WTF Dark and WAGECAGE.WTF Light.

- Crate: `gpui-mockup` (edition 2024, Rust 1.100.1, Cargo 1.100.1), an isolated
  Cargo workspace (empty `[workspace]` table in `Cargo.toml`).
- Binary: `target/release/gpui-mockup` (65.93 MiB, 69,130,520 bytes).
- Renderer: GPUI's native Wayland window (wgpu/Vulkan, AMD RADV on this box) for
  the app run; `HeadlessAppContext` + `WgpuHeadlessRenderer` for deterministic
  1600×1000 screenshots and the offscreen benchmark.

## Build and run

```bash
cd experiments/gui-mockups/gpui
cargo build --release
./target/release/gpui-mockup                    # native window, DSH Dark
./target/release/gpui-mockup --theme wagecage-dark
./target/release/gpui-mockup --theme wagecage-light
```

Runtime theme switching:

- Press **`T`** (cycles DSH Dark → WAGECAGE Dark → WAGECAGE Light → DSH Dark).
  The handler is on the root view; it is ignored while the composer input has
  focus so typing `t` in the composer inserts text instead of switching.
- Click the small **theme button** in the top bar (shows the current theme;
  tooltip “Cycle theme (T)”). It is a `gpui-component` `Button` with an icon,
  label and tooltip.

On this Hyprland session new windows are **tiled** and the compositor ignores the
requested 1600×1000 bounds (the window opens at the tiled size; the layout is
responsive and stretches). To get an exact 1600×1000 floating window:

```bash
# find the window address
hyprctl clients -j | python3 -c "import sys,json;print(next(c['address'] for c in json.load(sys.stdin) if c['class']=='harutal-gpui-mockup'))"
# Hyprland 0.57 uses its Lua dispatcher API:
hyprctl dispatch "hl.dsp.window.float({ action = 'enable', window = 'address:<ADDR>' })"
hyprctl dispatch "hl.dsp.window.resize({ x = 1600, y = 1000, window = 'address:<ADDR>' })"
```

`scripts/measure.py` contains the exact commands used for the measurements.
The window title is “Harutal — GPUI mockup”; app id/class `harutal-gpui-mockup`.

### CLI

```
gpui-mockup [--theme dsh|wagecage-dark|wagecage-light]   native 1600x1000 window (T / button switches)
gpui-mockup --screenshot <path.png> [--theme ...]        deterministic offscreen 1600x1000 PNG
gpui-mockup --bench [--bench-out <path>] [--warmup 30] [--frames 240]
                                                           offscreen full-scene redraw benchmark (JSON)
gpui-mockup --bench-window [--bench-out <path>]          on-screen benchmark (request_animation_frame, vsync)
gpui-mockup --theme dsh --auto-theme-cycle-ms 5000        switches to wagecage-dark after 5 s (memory protocol)
```

Environment hooks: `GPUI_BENCH_SETTLE_MS` (on-screen benchmark pre-roll, default
1500 ms; the harness uses 3000), `GPUI_BENCH_OUT` (output path for
`--bench-window`), `GPUI_FOCUS_COMPOSER=1` (start with the composer focused; used
to verify typing from an external tool).

## Artifacts

All deliverables live in `../artifacts/gpui/`:

| file | what |
|---|---|
| `dsh-dark.png` | 1600×1000 exact, DSH Dark (offscreen capture) |
| `wagecage-dark.png` | 1600×1000 exact, WAGECAGE.WTF Dark |
| `wagecage-light.png` | 1600×1000 exact, WAGECAGE.WTF Light |
| `measurements.json` | machine-readable environment, raw runs, medians (all numbers below) |
| `measurements.md` | human-readable tables + method + caveats |
| `bench/` | raw benchmark JSON, per-run logs, memory snapshots, build info |

Screenshots are produced by `--screenshot`: headless window 1600×1000 logical,
`simulate_window_scale_factor_change(..., 1.0)` (the headless platform defaults
to scale 2.0, which would give a 3200×2000 image), one `window.draw`, then
`Window::render_to_image()` → `image::RgbaImage` → PNG. They are deterministic:
all three themes hash identically across re-runs.

## Scene and layout

`src/scene.rs` embeds `../common/scene.json` at compile time (`include_str!`), so
the binary is standalone. Every string, badge, chip, workspace, session, card
and label is read from the scene; the theme palette, radii, border width,
hard-shadow flag and font families are read from `scene.themes`.

Layout at 1600×1000, per SPEC.md: sidebar **255 px** + centre **955 px** + right
inspector **390 px**, top bar 44 px, composer 740 px content column, transcript
content column 740 px. The supplied reference image (2856×1468 at ~1.785×)
corresponds to a ~176 px sidebar and ~382 px inspector at 1600-equivalent; I
followed the SPEC's ~255 px / ~390 px requirement, so the centre column is
narrower than in the reference and text wraps a little earlier. The scene
content and ordering match the reference / `scene.json`.

## Libraries considered and used

| Need | Crate | Version | License | Notes / why |
|---|---|---|---|---|
| Native GPU UI framework | `gpui` | 0.3.0 | Apache-2.0 | Retained entities, GPU text/glyph rasterisation, Wayland/X11, `test-support` feature gives `HeadlessAppContext` + `Window::render_to_image`. Pre-1.0. |
| Styled component library | `gpui-component` | 1.1.0 | Apache-2.0 | Used: `Root`, `Button` (+tooltip), `Input`/`InputState`, `Tag`, `TabBar`/`Tab`, `TextView::markdown`, `Icon`, `IconName` fallback. Requires its global `Theme`; synced from our tokens. |
| Icons / assets | `gpui-kit-assets` | 1.1.0 (`bundled`) | Apache-2.0 (icons: Lucide ISC) | `AllAssets` embeds the full 1830-icon Lucide catalog. `Assets` only carries the ~107 default component icons. |
| Platform bootstrap + headless renderer | `gpui_platform` | 0.3.0 (`test-support`, `wayland`, `x11`) | Apache-2.0 | `application()` for the native window; `current_headless_renderer()` → `WgpuHeadlessRenderer`. |
| Behaviour/base layer (transitive) | `gpui-base` | 1.1.0 | Apache-2.0 | `Root`, text view/markdown engine, input engine; pulled by `gpui-component`. |
| Wgpu backend (transitive) | `gpui_renderer_wgpu` | 0.3.0 | Apache-2.0 | Headless target and text shaping (`CosmicTextSystem`). |
| GPU API (transitive) | `wgpu` | 31.0.1 | MIT OR Apache-2.0 | Vulkan/RADV on this machine. |
| Markdown (transitive) | `markdown` | 1.0.0 | MIT | Used inside the gpui-base text view that `TextView::markdown` wraps. |
| Scene parsing | `serde`, `serde_json` | 1.0.230, 1.0.157 | MIT OR Apache-2.0 | Deserialize `scene.json`. |
| PNG output | `image` | 0.25.10 | MIT OR Apache-2.0 | Save `RgbaImage`; PNG feature only. |
| Errors / JSON output | `anyhow` | 1.0.105 | MIT OR Apache-2.0 | CLI error reporting and `json!` for benchmark reports. |
| Fonts | embedded from `../common/fonts` | — | OFL / Apache-2.0 files included there | Noto Sans (body), Montserrat (brand), IBM Plex Mono (code/meta), Roboto (WAGECAGE body), Roboto Condensed (WAGECAGE labels), all variable TTFs via `include_bytes!` + `App::text_system().add_fonts`. |

Considered but not used: the `gpui-kit` 1.1.0 umbrella crate (it re-exports
`gpui`, `gpui-base`, `gpui-component`, `gpui-kit-assets`; wiring the assigned
crates directly keeps the pinned versions explicit and avoids a facade), the
`gpui-component` tree-sitter/syntect features and dock/table/editor/list widgets
(not needed for this static single-screen scene; added compile time and API
surface). `gpui-component`'s `v_virtual_list` / table virtualisation is the
right building block for a real long transcript, but this mockup renders a
single static transcript inside a normal scroll container.

### What actually comes from gpui-component

- `Root::new(view, window, cx)` wraps the app view (required for dialogs,
  tooltips, etc.).
- **Button** — top-bar theme control (`.secondary().small().icon(Palette).label(...).tooltip(...)`).
- **Input / InputState** — the composer text field (`.appearance(false).bordered(false)`); accepts typing
  and exposes its focus handle to the theme-key guard.
- **Tag** — top-bar pills (Productivity Mode, Advisor) and all eleven inspector filter chips
  (`Tag::custom(...)`, rounded-full in DSH, 0-radius 2 px-bordered in WAGECAGE).
- **TabBar / Tab** — the inspector tab strip (`.underline()` for DSH, `.outline()` for WAGECAGE),
  with click handling that moves the selected index. Icons are passed via `Tab::prefix`.
- **TextView::markdown** — the complete assistant message: bold, inline code, `##` heading,
  GFM 4-column table, bullet list and paragraphs. Heading sizes pinned with `TextViewStyle::heading_font_size`
  (h1 23 / h2 19 / h3 16 px), paragraph gap 0.6 rem.
- **Icon / IconName** — every icon in the UI (from `gpui_kit_assets::IconName`).
- **Theme** — our palette is mirrored into the global `gpui_component::theme::Theme` (colors, tokens,
  radius, fonts, focus ring) through `Theme::update`, so the components above follow runtime theme switches.

### What is custom-built and why

- All chrome and layout: sidebar brand/header/nav rows/workspace tree/session rows,
  top bar breadcrumbs/pills, transcript user bubble + timestamp row + “Completed in …” line,
  composer card + control row, inspector header/meta/chips/empty state/new-task button,
  agent-tree cards and dotted connector. The scene's fidelity needs DSH's soft rounded surfaces
  and WAGECAGE.WTF's square 2 px hard borders, 4 px offset shadows, Roboto Condensed uppercase
  labels and IBM Plex Mono metadata — design-language switches that a single styled-widget set
  does not expose. The custom code reads tokens from `Palette` only (no hard-coded colours except
  the fixed `#2d4be4`/ink shadow colours, which themselves come from the theme's `shadow` token).
- Theme bridge and `Palette` (`src/theme.rs`): parse `#rrggbb[aa]` from `scene.json`, derive the
  full `ThemeColor` mirror, 4 px/3 px hard shadow helpers, radius-collapse helper (`p.r(..)` → 0
  for WAGECAGE), chip/tag colour policy.
- `plain_preview()`: strips markdown markers from the first assistant paragraph for the Main-agent
  card snippet (the card shows ~3 lines with an ellipsis).
- Offscreen screenshot / benchmark plumbing and on-screen frame benchmarking.

### gpui-component API notes discovered while building

- `gpui-component 1.1.0` is built on `gpui-base 1.1.0` + `gpui 0.3.0`; `Root`, text view and input
  engine live in `gpui-base`. `gpui-component::init(cx)` is still required before opening windows.
- `gpui_kit_assets::IconName` is the complete 1830-icon enum; `gpui_component::IconName` is only the
  ~107 default subset. Use `AllAssets` (not `Assets`) and the `gpui_kit_assets::IconName` enum for
  icons such as ChartLine / ListTodo / Sparkles / Database.
- `Tab::icon(..)` switches a tab to icon-only rendering (the label is not painted). For a labelled
  tab use `.prefix(icon)` + `.label(..)`.
- `Theme::update` is the safe write path: it reconciles `colors` and `tokens` and rebuilds the
  projection gpui-base components draw with; setting `Theme::mode` first loads the registered mode
  theme, so the code calls `Theme::change` first and then assigns the palette in a second update.
- `Window::render_to_image` and `HeadlessAppContext` are behind gpui's `test-support` feature;
  `gpui_platform::current_headless_renderer()` is behind its `test-support` feature (plus
  `bench-support`).

## Theme system

`ThemeKind::{Dsh, WagecageDark, WagecageLight}`; `Palette::from_scene(scene, kind)` resolves all
27 palette keys + radii + fonts + `border_width`/`hard_shadow` from `scene.json`. Tokens drive:

- DSH: hairline 1 px low-contrast borders, radii 4/8/12/16/20/999, rounded pills and chips,
  accent-tinted chip selection and selected-card outline, soft focus glow on the Main-agent card,
  square outline-less surfaces, editable rich text colours.
- WAGECAGE.WTF: 2 px solid borders, 0 radii, 4 px 4 px 0 hard shadows in the theme's `shadow`
  colour (blue `#2d4be4` dark / ink `#272623` light), blue primary buttons with hard border,
  uppercase Roboto Condensed labels, mono metadata, ledger-style sidebar rows with an active
  blue marker + hard border, bordered user bubble and assistant panel, bordered tag chips,
  outlined square tabs, hard-bordered composer with offset shadow and square send button.
- Runtime `set_theme(kind)` updates the palette, mirrors it to gpui-component's `Theme`, logs
  `[gpui-mockup] theme -> <key>` to stderr, notifies the view and refreshes windows. The palette and
  mirror are swapped together, so component widgets and custom chrome change in the same frame.

## Measurements (release build, this machine)

Full method, raw data and caveats: `../artifacts/gpui/measurements.md` and `measurements.json`.
Environment: AMD Ryzen 9 9950X3D (32 threads), 62 GiB RAM, Linux 7.3.6, Wayland session on
Hyprland 0.57.2, 3840×2160 @120 Hz scale 1.5 (Samsung Odyssey G7), AMD Radeon RX 9070 XT
(RADV, Mesa 26.3.2), rustc/cargo 1.100.1. Release profile: `opt-level = 3`, `debug = false`.

| metric | result (median of 3 runs unless noted) |
|---|---|
| Binary | 69,130,520 bytes (65.93 MiB), sha256 `a1c2070d…6d2132c6` |
| Screenshots | 3 × 1600×1000 RGBA PNG, deterministic (identical hashes on re-render) |
| Offscreen `--bench` (30+240 frames, no vsync/present) | **total 2.943 ms mean**, p50 2.112 ms, p95 5.820 ms, p99 6.288 ms → ~340 FPS implied. Split: `draw` submit (CPU layout+paint+encode+submit) 0.979 ms mean (p95 1.102); GPU sync + 1600×1000 readback 1.993 ms mean (p95 4.872). |
| Frame-change check | 240/240 measured frames per run differed from the previous read-back image (48 unique images, a 48-frame pulse of the live indicator) |
| On-screen `--bench-window` (1600×1000 logical, scale 1.5, 120 Hz vsync) | p50 8.325 ms, p95 8.657 ms → vsync-locked ~120 FPS. Clean run: mean 8.333 ms (p99 8.820). Two of three runs had sporadic 25–42 ms stalls (one 548 ms stall in run 1), so median-of-run-means is 8.993 ms and median p99 41.46 ms — see caveats. |
| Idle memory, native window 1600×1000 logical after 2 s settle (3 launches) | **VmRSS 116,748 kB (114.0 MiB)**, VmHWM 116,748 kB, **Pss 70,832 kB (69.2 MiB)**, Pss_Anon 26,132 kB, 52 threads |
| After switching to WAGECAGE Dark, 1.5 s settle | VmRSS 117,644 kB (114.9 MiB), VmHWM 117,644 kB, Pss 71,728 kB (70.0 MiB), Pss_Anon 26,896 kB — +≈896 kB RSS / +≈896 kB Pss, no leak trend |

Honest caveats: GPU/driver memory is excluded (RSS/Pss are process mappings only). On-screen
measurement includes vsync + compositor presentation and renders 2400×1500 physical pixels
(2.25× the offscreen pixel count), so the ~120 FPS figure is vsync-bound, not a throughput
ceiling. The offscreen `total` deliberately includes a full 1600×1000 GPU readback every frame
to force completion (CPU submit alone understates GPU time; total overstates a hypothetical
present path) — both components and the total are reported. Hyprland tiles new windows, so the
harness floats/resizes via `hyprctl dispatch` Lua commands before each on-screen run and memory
sample (the app's own layout is responsive and does not depend on compositor placement).

### Reproduce

```bash
cd experiments/gui-mockups/gpui
cargo build --release
python3 scripts/measure.py     # ~50 s: screenshots, 3 offscreen + 3 on-screen runs, 3 memory launches
```

The script is stdlib-only Python 3; it overwrites `../artifacts/gpui/` and needs the Hyprland
session (for window float/resize and `hyprctl clients`) to run the on-screen and memory parts.
Offscreen benchmarks and screenshots only need the binary.

## Verification performed

- Headless screenshot mode: all three themes rendered, inspected visually, exact 1600×1000;
  repeated runs produce byte-identical PNGs.
- Native window run on the session's Wayland compositor: window maps, renders the same scene;
  `T` key cycling verified with `wtype` (sidebar background pixel sampled from grim captures went
  DSH #1b1b1c → WAGECAGE dark #111015 → WAGECAGE light → DSH).
- Composer typing verified with `GPUI_FOCUS_COMPOSER=1` + `wtype` (text inserted, `t` did not
  trigger a theme switch while the input was focused).
- Offscreen benchmark validates every measured frame differs from the previous one.
- Memory: raw `/proc/<pid>/status` and `smaps_rollup` snapshots saved for before/after each launch;
  the app log shows the theme switch line for every run.

## Known gaps / limitations

- Static mockup: no backend, no streaming, no send action. Clicking a non-Tasks inspector tab
  moves the selection but the body remains the Tasks panel; chips/pills are display-only.
- Top-bar “Chat / Trajectory / Context / Fleet” tabs, the bottom status line and the tree
  zoom/minimap controls visible in the reference screenshot are not in `scene.json`/SPEC scene
  description and are not drawn.
- The transcript is a normal `overflow_y_scroll` container, not a virtualised list
  (`gpui-component` has `v_virtual_list`/table virtualisation for production). The sidebar
  workspace list is also a plain scroll container. This static 1600×1000 scene fits without
  needing virtualisation.
- Markdown table rendering comes from gpui-base's GFM table: it draws rounded corner/bordered
  grid cells with a header fill and 7 px vertical padding. It is close to the reference's GFM
  table but heavier than DSH's hairline-only table, and rows are taller at 13 px body text, so
  the paragraphs after the table sit below the fold (scroll to see them).
- `Root`/GPUI accessibility (AccessKit) is present but not separately audited here; no keyboard
  Tab order beyond the controls GPUI/gpui-component provide for the composer and theme button.
- Fonts are the provided variable TTFs; rendering uses cosmic-text via the wgpu renderer. Font
  weight selection for variable instances is handled by the text system (visually checked).
- Window size requests are ignored by this Hyprland session's tiling; the window is usable tiled
  or can be floated/resized as shown above. On a compositor honouring xdg_toplevel bounds the
  window opens at 1600×1000 directly.
- `measurements.json` records the median-of-runs; raw per-run arrays (240 frames each) are kept
  in `artifacts/gpui/bench/`. The binary hash recorded was the binary measured; rebuilds change it.
- Licences: all crates used are Apache-2.0 or MIT/Apache-2.0 (MITNC-1.0 compatible); fonts are
  OFL with their licence files in `../common/fonts/`.

## Source layout

```
Cargo.toml, Cargo.lock        standalone crate (gpui, gpui-component, gpui-kit-assets, gpui_platform, image, anyhow, serde, serde_json)
src/main.rs                   CLI, fonts/init, headless screenshot, offscreen bench, native window + on-screen bench
src/scene.rs                  serde model of ../common/scene.json (include_str!)
src/theme.rs                  ThemeKind, Palette tokens, hex parsing, gpui-component Theme mirror + apply
src/ui.rs                     MockupApp view: sidebar, topbar, transcript/composer, inspector/tree, theme cycling, bench tick
src/fonts.rs                  embedded font registration
scripts/measure.py            reproducible screenshots + benchmarks + memory samples (stdlib only)
```
