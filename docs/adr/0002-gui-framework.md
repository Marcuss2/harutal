# ADR-0002: Native GUI framework

- **Status:** Accepted
- **Date:** 2026-12-21
- **Decided:** 2026-12-22
- **Deciders:** Harutal maintainers
- **Supersedes:** none

## Context

The GUI must be native (no web engine), cross-platform (Linux, macOS, Windows), and capable of a long streaming chat transcript, Markdown, syntax-highlighted code, images/video, virtualized lists, a settings form generated from config schema, CJK/IME input, accessibility, theming, and headless UI tests. The framework must be license-compatible with MITNC-1.0. The research is in [rust-gui-frameworks.md](../research/rust-gui-frameworks.md). Mockup comparison and measurements (2026-12-22): [experiments/gui-mockups/README.md](../../experiments/gui-mockups/README.md).

## Decision

Use **egui / eframe 0.38.x** as the single primary GUI framework, with:

- `egui_extras` for image loaders and virtualized tables;
- `egui_commonmark` 0.27 for paragraph, list, and inline-code blocks (completed blocks cached; the active streaming message is the only tail re-rendered). Headings and GFM tables are custom-painted: the mockup found the commonmark table overflowed at 1600 px and lacked synthetic bold. Revisit upstream/commonmark support after v1;
- `egui-phosphor` 0.15 for icons;
- `egui_kittest` 0.38.1 + `egui-wgpu`/`wgpu` for deterministic headless screenshots, UI tests, and rendering;
- **Renderer:** `egui-wgpu` on `wgpu` (Vulkan on Linux, Metal on macOS, DX12 on Windows) is selected; `glow` is not a maintained second renderer. Performance and memory budgets are deferred to implementation; the mockup baseline is the starting receipt, not a target;
- `egui_code_editor` or a small custom editor on `egui::TextEdit` + syntect/tree-sitter when editable code is scheduled (not in the v1 composer);
- a framework-independent view-model boundary in `harutal-app` so the UI layer stays replaceable;
- a token-driven theme system for built-in and user theme files (colors, radii, fonts, borders, shadows, component variants, label transforms/tracking, density, motion). Design-language behavior is data, not `is_wagecage`-style code branches;
- one UI implementation only: no parallel GPUI code. **GPUI 0.3.x + gpui-component 1.1.x** remains the documented contingency if egui fails a hard gate (transcript frame time, editor quality, accessibility, IME/CJK); switching would be a new ADR using the view-model boundary.

**Mockup validation (2026-12-22).** Both frameworks rendered the same 1600×1000 DSH/WAGECAGE scene and three themes; measurements and receipts are in [experiments/gui-mockups/README.md](../../experiments/gui-mockups/README.md). egui delivered a 21.93 MiB release binary, 88.4 MiB idle VmRSS / 50.3 MiB PSS, 0.274 ms mean offscreen full-scene frame (GPU wait, no readback), and clean 120 fps vsync runs; GPUI measured 65.93 MiB, 114.0 MiB RSS / 69.2 MiB PSS, 0.979 ms submit-only / 2.943 ms with readback, and 120 fps vsync with sporadic shared-host stalls. Build profiles and offscreen methods differ; see the README caveats. egui's resize bug found during the mockup was fixed and verified at 720×480 minimum and up to 2000×1250.

## Consequences

- egui is immediate-mode: complex chrome (split panes, tabs, docks) and mostly custom-painted widgets are assembled from primitives; budget UI work for polish and priority fixes.
- egui is 0.x: pin versions and upgrade deliberately; changelog review is required per upgrade.
- AccessKit is always on in eframe, but custom-painted transcript blocks, rows, and cards must register roles and accessible names; verify Linux AT-SPI behavior on target distros before release. Transcript text selection/copy, synthetic bold in paragraphs, and CJK/IME font coverage remain explicit release work items from the mockup.
- Rendering uses egui-wgpu/wgpu; its dependency tree is accepted. Performance budgets are deferred and will be set from measured feature slices during implementation; the mockup baseline (21.93 MiB binary, 88.4 MiB idle RSS / 50.3 MiB PSS, 0.274 ms mean offscreen frame, 120 fps vsync) is the starting reference.
- Video is not first-class: evaluate `egui-video`/`egui-sharkplayer` or an embedded native player when video support is scheduled.
- No web server or browser engine is introduced.
- Android is technically supported by eframe 0.38 (winit Android backend; `android-native-activity`/`android-game-activity` features; AccessKit requires game-activity), but it is outside v1's Linux/macOS/Windows scope. An Android port would need touch UI, soft-keyboard/IME, packaging, storage, credential, runtime, and sandbox decisions of its own.

## Alternatives considered

| Alternative | Why not chosen |
|---|---|
| GPUI 0.3 + gpui-component 1.1 | Closest alternative and stronger native text/editor/accessibility substrate, but the mockup measured ~3× binary size, ~29% more idle RSS, higher render cost, and pre-1.0 API churn; the component library still left most scene chrome custom. Not dual-maintained; contingency only. |
| Iced 0.14 | Good architecture and built-in Markdown, but no AccessKit integration and slow release cadence; README calls it experimental. |
| Slint 1.19 | Declarative DSL, no built-in Markdown/code editor, and royalty-free/GPL/commercial licensing needs legal review against MITNC-1.0. |
| Dioxus desktop | Default renderer is a WebView (`wry`), violating the non-web rule; native Blitz is alpha/beta. |
| Freya / Makepad | Too small or stale; IME/accessibility/Markdown stories are unproven. |
| GTK/Qt bindings | Platform/licensing/weight tradeoffs; not a cross-platform native-first fit. |

## References

- [Rust GUI framework research](../research/rust-gui-frameworks.md) — accessed 2026-12-21
- [GUI mockup comparison and measurements](../../experiments/gui-mockups/README.md) — 2026-12-22
- [eframe 0.38.1 crate docs](https://docs.rs/eframe/0.38.1/eframe/) — Android feature flags and platforms
- [egui changelog](https://github.com/emilk/egui/blob/master/CHANGELOG.md)
- [egui accessibility docs](https://github.com/emilk/egui/blob/master/docs/accessibility.md)
- [egui_kittest](https://github.com/emilk/egui/blob/master/crates/egui_kittest/README.md)
- [GPUI docs](https://gpui.rs/docs/)
