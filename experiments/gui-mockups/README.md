# Harutal GUI framework mockups — egui/eframe vs GPUI + gpui-component

This directory contains the decision-grade mockup comparison for [ADR 0002](../../docs/adr/0002-gui-framework.md). Two independent standalone crates render the same 1600×1000 scene from [`common/scene.json`](common/scene.json) in three runtime-switchable themes: DeepSeek Harness dark, WAGECAGE.WTF dark and WAGECAGE.WTF light.

- **egui/eframe 0.38.1** mockup: [`egui/`](egui/README.md)
- **GPUI 0.3.0 + gpui-component 1.1.0** mockup: [`gpui/`](gpui/README.md)
- **Shared brief and measurement protocol:** [`common/SPEC.md`](common/SPEC.md)
- **Reference images:** [`reference/`](reference/) (DSH screenshot + live wagecage.wtf dark/light screenshots)
- **Comparison images:** [`artifacts/comparisons/`](artifacts/comparisons/)
- **Raw measurements:** [`artifacts/egui/measurements.md`](artifacts/egui/measurements.md) and [`artifacts/gpui/measurements.md`](artifacts/gpui/measurements.md)

![Overview comparison](artifacts/comparisons/overview.png)

## Headline results

![Benchmark charts](artifacts/comparisons/benchmarks.png)

| Metric (release build, Linux/Wayland, 1600×1000) | egui / eframe 0.38.1 | GPUI 0.3.0 + gpui-component 1.1.0 |
|---|---:|---:|
| Idle native VmRSS (DSH dark) | **88.4 MiB** (90,484 kB) | 114.0 MiB (116,748 kB) |
| Idle native PSS | **50.3 MiB** (51,509 kB) | 69.2 MiB (70,832 kB) |
| VmHWM (peak so far) | 92,440 kB | 116,748 kB |
| After in-process switch DSH → WAGECAGE dark | 90,216 kB RSS / 51,363 kB PSS | 117,644 kB RSS / 71,728 kB PSS |
| Release binary size | **21.93 MiB** (22,997,512 B) | 65.93 MiB (69,130,520 B) |
| Offscreen bench, 30 warm-up + 240 frames | mean **0.2736 ms**, p50 0.2672, p95 0.2964, p99 0.3024 (full frame incl. GPU wait; no readback) | submit mean 0.979 ms (p95 1.102); submit+GPU sync+readback mean **2.943 ms**, p50 2.112, p95 5.820, p99 6.288 |
| On-screen benchmark, 120 Hz vsync | p50 **8.332 ms**, p95 8.489 ms ≈ 120 fps | p50 **8.325 ms**, p95 8.657 ms ≈ 120 fps (median of 3 run stats; clean run mean 8.333 ms; 2/3 runs had sporadic OS/compositor stalls) |
| Desktop resize | Fixed; now responsive 720×480 → 2000×1250 (see captures) | Flex layout; responsive |
| Themes | DSH dark, WAGECAGE dark, WAGECAGE light (runtime switch) | DSH dark, WAGECAGE dark, WAGECAGE light (runtime switch) |

**Reading the numbers honestly:**

- Both are fast enough to saturate the 120 Hz display with this scene; on-screen numbers are vsync-bound, not raw render cost.
- The offscreen protocols are **not directly equivalent**. egui measures UI + tessellation + render pass + `device.poll(Wait)` without a readback. GPUI reports draw submit (layout/paint/encode/submit) separately and its `total` adds full GPU completion + a 1600×1000 RGBA readback each frame. Even against GPUI's submit-only figure, egui's full frame is ~3.6× lower; the readback-inclusive figure is ~10.8× higher, but that gap partly reflects the readback.
- Memory is process VmRSS/PSS only; GPU/driver allocations (VRAM, GEM, Vulkan device memory) are not included. PSS is the better proportional comparison. Both used three launches; numbers are medians.
- Binary profiles differ: egui's crate uses `strip = "symbols"`, `lto = "thin"`, `panic = "abort"`; GPUI uses the default release profile. GPUI also embeds the full 1830-icon `gpui-kit-assets` catalog. The binary comparison is real for these builds, but not a pure framework-only measurement.
- Single machine: Ryzen 9 9950X3D, 62 GiB RAM, AMD RX 9070 XT (RADV/Mesa), Linux 7.3.6, Hyprland 0.57.2/Wayland at 120 Hz, rustc 1.100.1. macOS/Windows were not measured.
- The GPUI on-screen runs had occasional stalls (one 548 ms spike) while sharing the machine with the other build; its clean run was 8.333 ms mean. The egui on-screen runs were three clean runs at 120 fps.
- Both mockups are visual prototypes; only theme switching, composer text entry and basic tab clicks are interactive. Long-session virtualization, full text selection/copy, accessibility trees, CJK/IME and editor quality were not exercised in this pass.

## Full-size comparison images

- [egui vs GPUI — DeepSeek Harness dark](artifacts/comparisons/egui-vs-gpui-dsh-dark.png) (1600×1000 each side)
- [egui vs GPUI — WAGECAGE.WTF dark](artifacts/comparisons/egui-vs-gpui-wagecage-dark.png)
- [egui vs GPUI — WAGECAGE.WTF light](artifacts/comparisons/egui-vs-gpui-wagecage-light.png)
- Individual 1600×1000 captures: [`artifacts/egui/`](artifacts/egui/), [`artifacts/gpui/`](artifacts/gpui/)
- Native resize evidence (egui fix): [`artifacts/egui/resize/`](artifacts/egui/resize/)

## Visual and interaction assessment

Both frameworks reproduced the DSH scene closely in both design languages, at 1600×1000, with all three themes switching at runtime. Neither was blocked by its framework.

- **egui**: matched the reference density and included the reference's Chat/Trajectory/Context/Fleet strip; tables, headings and WAGECAGE hard grids were custom-painted. It needed custom-painted rows/cards regardless of framework. The earlier resize bug is fixed and verified at 900×600, 1100×700, 1600×1000 and 2000×1250. The main gaps are product-engineering work: synthetic bold missing in `egui_commonmark`, custom table renderer, no text selection/copy in the custom-painted transcript, and custom widgets not yet exposing full AccessKit roles/labels.
- **GPUI + gpui-component**: used `Button`, `Input`, `Tag`, `TabBar`/`Tab`, `TextView::markdown` (GFM table included), `Icon` and `Theme` from gpui-component, with a token bridge. It still needed custom chrome for sidebar/topbar/cards and WAGECAGE hard-shadow/uppercase/mono treatment. GPUI provides the stronger out-of-the-box text/editor and accessibility platform (it powers Zed), at the cost of a larger footprint and pre-1.0 API churn. Its `gpui-component` theme model is less granular for per-component restyling than egui's fully custom painting.
- **Theming**: both mockups consume color/radius/font/border/shadow tokens from `common/scene.json` (embedded at compile time) and can switch themes live. Design-language decisions beyond tokens (uppercase labels, tracking, hard shadows, square corners, tab/chip variants) are currently code branches (`is_wagecage`/`ThemeKind`) in both, not data. Making design-language behavior fully configurable is possible in either framework by moving those branches into a richer theme schema; external runtime theme file loading is app-level and currently absent from both mockups. See "Theme files" below.
- **Component inventory — what was actually reused**

| Need | egui/eframe | GPUI + gpui-component |
|---|---|---|
| Native window / GPU | `eframe` 0.38.1, `egui-wgpu`, `wgpu` 30.0.2 | `gpui` 0.3.0, `gpui_platform` 0.3.0, `gpui_renderer_wgpu`, `wgpu` 31.0.1 |
| Headless capture / tests | `egui_kittest` 0.38.1 (wgpu offscreen) | `gpui` `test-support` + `HeadlessAppContext` / `WgpuHeadlessRenderer` |
| Markdown | `egui_commonmark` 0.27.0 (paragraphs/lists/inline); headings + table custom because commonmark table overflowed and lacked bold weights | `gpui-component` `TextView::markdown` (GFM table, headings, bold, inline code); heavier table styling than reference |
| Icons | `egui-phosphor` 0.15.0 | `gpui-kit-assets` 1.1.0 + `AllAssets` (1830 Lucide icons) |
| Inputs / buttons / tabs / chips | Built on egui primitives; custom painter | `gpui-component` `Button`, `Input`, `Tag`, `TabBar`/`Tab`, `Icon` |
| Virtualized transcript | Custom virtualized block list (`ScrollArea::show_viewport`) | Scroll container (not virtualized at this scale); gpui-component's virtual list is available for production |
| Code editor | Not needed for this scene; `egui_code_editor` exists, not wired | gpui-component tree-sitter/syntect editor available, not wired |
| Theme engine | Custom token-to-egui `Style` + custom painting | `Palette::from_scene` mirrored into `gpui_component::theme::Theme` + custom chrome |
| Fonts | OFL static instances generated from `common/fonts`; `include_bytes!` | OFL variable TTFs; `include_bytes!` + `add_fonts` |

## Theme files

Current state in both mockups: token-driven palette/radii/fonts/borders/shadows, embedded at compile time from `common/scene.json`; fixed three-theme enum/cycle/aliases; no `--theme-file`, directory scan or runtime file read. Adding a fourth theme or changing design-language behavior requires a rebuild and (for GPUI, and for behavior in both) code changes.

Production recommendation (framework-independent): put themes in `~/.harutal/themes/<id>.toml`, validate against a schema and load them at runtime; express design-language behavior as tokens (label transform, tracking, radius, border, shadow, component variants, density, motion), and keep layout invariants in code. Both egui and GPUI can support this; it is not a differentiator between them. A small proof would be adding `--theme-file <path>` to both mockups and removing the `is_wagecage` shortcuts.

## Component scope — v1 vs later

Terminal is dropped permanently. "Everything else eventually" breaks down as follows (recommended scope; primary-framework choice is still pending):

### v1

- App shell: native resizable 3-pane window, top bar, sidebar, right inspector; keyboard shortcuts and command palette.
- Sidebar: workspaces, sessions, new session, search, recents.
- Transcript: virtualized timeline; streaming Markdown (headings, paragraphs, lists, GFM tables, inline code, bold); syntax-highlighted code blocks; collapsible reasoning; user/assistant messages, timestamps, status line, errors.
- Composer: multiline input, send/stop/queue, attachments, agent/model/reasoning/permission selectors, context meter, runtime/language indicator.
- Agent/tool UI: `run_code` program cards (source, stdout/stderr, nested calls), tool cards, approval cards (allow once/session/always, deny), notifications.
- Agent features UI: agent tree, task board, compaction markers with trajectory/shadowed-event view, skill suggestion widget + pending queue, memory browser, basic settings page.
- Inspector: files tree, file viewer (Markdown/code/text), image preview, read-only diff view.
- Settings: generated from config schema with provenance, reset-to-default and restart badges for every setting.
- Themes: built-in DSH dark + WAGECAGE dark/light; configurable design-language tokens; external theme files loaded at runtime (TOML) with schema validation and a GUI selector/editor.
- Usage/limits visible: token/cost/tree rollups, stop reasons.

### Later (post-v1)

- Dockable/tabbed multi-panel layouts, layout presets, multi-window.
- Full editable code/IDE editor (LSP, tree-sitter, inline diff editing).
- PDF preview (native pdfium dependency), audio/video playback; image/video generation outputs.
- Rich board interactions (drag/drop, advanced lease/scheduling UI) and richer trajectory visualizations.
- Plugin/extension UI, onboarding/tour, localization UI, advanced motion polish, remote sessions.

## Decision needed

**Primary GUI framework:** choose egui/eframe or GPUI. The evidence favors **egui/eframe** for v1 if footprint, raw speed, fast headless testing and lower dependency risk dominate: 88.4 vs 114.0 MiB RSS, 21.9 vs 65.9 MiB binary, much lower raw frame cost, comparable visual fidelity. Choose **GPUI + gpui-component** if the stronger native text/editor stack and first-class accessibility from Zed's ecosystem are worth the larger binary/memory, pre-1.0 API churn and fewer per-component theming knobs. A fallback second framework adds little unless a concrete stop condition is agreed.

Once chosen, [ADR 0002](../../docs/adr/0002-gui-framework.md) can be accepted/superseded and the component scope above folded into the GUI spec/roadmap. The mockups are prototype visual evidence, not production UI code; both crates are standalone and do not touch the root workspace.

## Reproduce

```bash
# screenshots / benchmark artifacts
python3 scripts/make_comparisons.py
python3 scripts/make_metrics_chart.py

# egui
cd egui && cargo build --release
./target/release/egui-mockup               # native window (resizable; T cycles themes)
./target/release/egui-mockup --screenshot-all ../artifacts/egui
./target/release/egui-mockup --bench --theme dsh --warmup 30 --frames 240 --out /tmp/egui-bench.json

# GPUI
cd ../gpui && cargo build --release
./target/release/gpui-mockup                 # native window (T or button cycles themes)
./target/release/gpui-mockup --screenshot /tmp/gpui.png --theme dsh
./target/release/gpui-mockup --bench --warmup 30 --frames 240 --bench-out /tmp/gpui-bench.json
```

See each crate README and `artifacts/*/measurements.md` for full commands, environment, caveats and raw data.
