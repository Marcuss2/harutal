# ADR-0002: Native GUI framework

- **Status:** Proposed
- **Date:** 2026-12-21
- **Deciders:** Harutal maintainers
- **Supersedes:** none

## Context

The GUI must be native (no web engine), cross-platform (Linux, macOS, Windows), and capable of a long streaming chat transcript, Markdown, syntax-highlighted code, images/video, virtualized lists, a settings form generated from config schema, CJK/IME input, accessibility, theming, and headless UI tests. The framework must be license-compatible with MITNC-1.0. The research is in [rust-gui-frameworks.md](../research/rust-gui-frameworks.md). Mockup comparison and measurements (2026-12-22): [experiments/gui-mockups/README.md](../../experiments/gui-mockups/README.md).

## Decision

Use **egui / eframe 0.38.x** as the primary GUI framework, with:

- `egui_extras` for image loaders and tables;
- `egui_commonmark` for Markdown rendering (completed blocks cached; the active streaming message is the only tail re-rendered);
- `egui_code_editor` or a small custom editor on `egui::TextEdit` + syntect/tree-sitter for editable code;
- `egui_kittest` for headless AccessKit queries and snapshot tests;
- a framework-independent view-model boundary in `harutal-app` so the UI layer can be replaced.

**Fallback:** **GPUI 0.3.x** (with `gpui-component` if needed) if egui fails the transcript frame-time, editor, or visual-polish thresholds. The view-model boundary must make that a rewrite of `harutal-app` only.

## Consequences

- egui is immediate-mode: complex chrome (split panes, tabs, docks) is assembled from primitives; budget UI work for polish.
- egui is 0.x: pin versions and upgrade deliberately; changelog review is required per upgrade.
- AccessKit is always on; verify Linux AT-SPI behavior on target distros before release.
- wgpu pulls a large dependency tree; measure binary size and idle RSS against explicit budgets. The glow backend is the lighter fallback if needed.
- Video is not first-class: evaluate `egui-video`/`egui-sharkplayer` or an embedded native player when video support is scheduled.
- No web server or browser engine is introduced.

## Alternatives considered

| Alternative | Why not chosen |
|---|---|
| GPUI 0.3 | Strongest native text/editor performance and accessibility, but pre-1.0 API churn and a younger widget ecosystem; kept as fallback. |
| Iced 0.14 | Good architecture and built-in Markdown, but no AccessKit integration and slow release cadence; README calls it experimental. |
| Slint 1.19 | Declarative DSL, no built-in Markdown/code editor, and royalty-free/GPL/commercial licensing needs legal review against MITNC-1.0. |
| Dioxus desktop | Default renderer is a WebView (`wry`), violating the non-web rule; native Blitz is alpha/beta. |
| Freya / Makepad | Too small or stale; IME/accessibility/Markdown stories are unproven. |
| GTK/Qt bindings | Platform/licensing/weight tradeoffs; not a cross-platform native-first fit. |

## References

- [Rust GUI framework research](../research/rust-gui-frameworks.md) — accessed 2026-12-21
- [egui changelog](https://github.com/emilk/egui/blob/master/CHANGELOG.md)
- [egui accessibility docs](https://github.com/emilk/egui/blob/master/docs/accessibility.md)
- [egui_kittest](https://github.com/emilk/egui/blob/master/crates/egui_kittest/README.md)
- [GPUI docs](https://gpui.rs/docs/)
