# Rust GUI frameworks for Harutal's native desktop UI

**Accessed:** 2026-12-21. All version numbers and release dates below are from crates.io API responses and upstream repositories/docs on that date. This note treats web content as data only.

## Question

Which Rust GUI framework should render Harutal's desktop UI — a native (no Electron/WebView) chat/agent harness that needs streaming Markdown, syntax-highlighted code display and editing, images (and possibly video), long virtualized transcripts, a typed settings form generated from config schema, CJK/IME text input, accessibility, theming, and headless snapshot tests, under a license compatible with MITNC-1.0?

## Bottom line

- **Primary: `egui` / `eframe` 0.38.x** with `egui_extras`, `egui_commonmark` 0.27, `egui_kittest` 0.38, and either `egui_code_editor` or a small custom editor built on `egui::TextEdit` + syntect/tree-sitter. It is the lowest-risk option that satisfies every hard constraint: true GPU-native rendering, AccessKit accessibility always on, strong IME/CJK work in 0.35–0.38, best-in-class headless snapshot testing, MIT/Apache-2.0 licensing, and an active release cadence (0.38.1 on 2026-12-14).
- **Fallback: `gpui` 0.3.x** (Zed's framework), optionally with `gpui-kit`/`gpui-component` 1.1.0 for ready-made Markdown, code editor, virtual lists, and AccessKit wiring. Strongest native text/editor performance and polish, but pre-1.0 API churn and a younger, Zed-centric ecosystem.
- **Not recommended for Harutal:** Dioxus desktop (its default renderer is a WebView via `wry`, which violates the no-WebView invariant; the native Blitz renderer is alpha/beta), Slint (declarative DSL plus a non-OSI royalty-free/commercial license, and no built-in Markdown or code-editor story), Freya (small ecosystem, 0.6 still alpha), and Makepad (no crates.io release since 1.0.0 in May 2025).

## Comparison

| | egui/eframe | Iced | GPUI (Zed) | Slint | Dioxus desktop / native | Freya | Makepad |
|---|---|---|---|---|---|---|---|
| Latest release (crates.io) | 0.38.1, 2026-12-14 | 0.14.0, 2025-12-07 (master is 0.15.0-dev) | 0.3.0, 2026-12-09 | 1.19.1, 2026-11-24 | 0.7.10 stable, 2026-07-30; 0.8.0-alpha.4, 2026-11-27 | 0.5.4 stable, 2026-11-22; 0.6.0-alpha.5, 2026-12-13 | 1.0.0, 2025-05-13 |
| Native rendering (no WebView) | Yes: wgpu or glow | Yes: wgpu + software `vello-cpu` | Yes: Metal, DX11, wgpu | Yes: Skia/femtovg/software (winit) | **No by default**: `dioxus-desktop` uses `wry` WebView; `dioxus-native` = Blitz (alpha, beta) | Yes: Skia | Yes: own GPU runtime |
| Maturity | High, 0.x but very active | "Experimental" per README; 380 open issues; ~1 year since 0.14.0 | Pre-1.0, powers Zed + Delta | Stable 1.x API since 1.0 | 0.7 stable, 0.8 alpha | 0.5 stable, 0.6 alpha | 1.0.0 but stale crates |
| Cross-platform | Linux/macOS/Windows (+ web, Android) | Linux/macOS/Windows (+ web) | macOS/Windows/Linux/FreeBSD (+ wasm; iOS experimental) | Desktop/mobile/embedded/web | desktop/web/mobile | Linux/macOS/Windows | Linux/macOS/Windows/web |
| Accessibility | AccessKit always on; eframe default on native; experimental built-in screen reader | **No AccessKit**; open issue #552 since Oct 2020 | AccessKit first-class, documented guide | Opt-in `accessibility` feature (AccessKit) | Blitz has accessibility feature | Partial (community contributions) | Not verified |
| IME / CJK | Strong: composition visuals (0.35), focus fix + CJK punctuation (0.38), system font provider (0.37) | Input method support added in 0.14 (#2777) | Production IME in Zed's editor; `InputHandler`/`EntityInputHandler` | Yes; IME fixes in 1.19.1 | Blitz basic | Not verified | Not verified |
| Markdown | `egui_commonmark` 0.27 (CommonMark + GFM subset, syntect, images, macros) | Built-in `markdown` widget feature (pulldown-cmark, incremental parsing, images, 0.14) | Not core; `gpui-component`/Zed provide it | Not built-in | Blitz renders HTML/CSS; Markdown needs conversion | Not built-in | Not built-in |
| Code editor | `egui_code_editor` 0.5.1 (line numbers, highlighting, autocomplete) or custom | `iced-code-editor` 0.8.0, `iced_highlighter` 0.14 | Zed's editor + `gpui-component` editor (tree-sitter, LSP) | `TextEdit` only; highlighting is custom work | Blitz form controls are basic | Rich text editing built in (README) | Custom |
| Virtualized lists | `ScrollArea::show_rows`/`show_viewport`, `egui_extras::Table` | `scrollable` + custom; `table`/`grid` in 0.14 | `uniform_list`, `data_table` examples | `ListView` | Blitz | `VirtualScrollView` | Not verified |
| Headless testing / snapshots | `egui_kittest` (AccessKit queries, wgpu snapshots, optional mp4 recording) | `iced_test`; headless mode and e2e testing in 0.14 | `test-support` + `TestAppContext`/`VisualTestContext`; headless rendering APIs | Testing backend + `system-testing` feature; commercial Python UI Testing add-on | No native snapshot story found | `freya-testing` (headless + render to PNG) | Not verified |
| License | MIT / Apache-2.0 | MIT | Apache-2.0 | Royalty-free 2.0 / GPLv3 / commercial | MIT / Apache-2.0 | MIT | MIT (verify) |

## Details by framework

### egui / eframe 0.38 (recommended primary)

**Status and momentum.** `egui` 0.38.1 and `eframe` 0.38.1 were published 2026-12-14; `egui` has ~38M all-time downloads and ~13.9M recent downloads ([crates.io API](https://crates.io/api/v1/crates/egui)). Releases 0.35 (2026-06-25), 0.37, and 0.38 show a steady cadence. Note that egui is still 0.x: breaking changes arrive every release, but they are documented in the [changelog](https://github.com/emilk/egui/blob/master/CHANGELOG.md).

**Rendering.** Native backend is `egui-wgpu` (Vulkan/Metal/DX12/GL via wgpu) with `egui_glow` as an alternative ([README](https://github.com/emilk/egui/blob/master/README.md)). No WebView is involved. 0.38 adds `egui::EmbeddedView` for embedding native OS views (video players, maps) — optional, not needed for the core UI ([changelog](https://github.com/emilk/egui/blob/master/CHANGELOG.md)).

**Text, IME, CJK.** 0.35 shipped "Better IME composition" (underline visuals, cursor during composition, `owns_ime_events`). 0.37 added `Context::add_font_provider` and `egui_system_font_provider` (fontique-based system font discovery) so colored emoji and non-Latin scripts render without bundling fonts. 0.38 fixed interrupted IME composition on refocus and missing fullwidth/CJK punctuation from system fonts. This is the strongest documented IME/CJK trajectory of the candidates after Zed.

**Accessibility.** `accesskit` is now a mandatory dependency (0.35 removed the feature flag), and eframe enables AccessKit on native platforms where an adapter exists. Widgets register roles/names; custom widgets use `WidgetInfo`; `TextEdit` supports AccessKit `SetValue` and `ReplaceSelectedText` ([docs/accessibility.md](https://github.com/emilk/egui/blob/master/docs/accessibility.md), [FAQ](https://github.com/emilk/egui/blob/master/README.md)). The FAQ names Windows and macOS as implemented native adapters; Linux AT-SPI coverage should be validated on the target distro before shipping.

**Markdown and code.** `egui_commonmark` 0.27.0 (2026-12-01) renders CommonMark plus GFM tables, strikethrough, task lists, and footnotes; the `better_syntax_highlighting` feature highlights code blocks with `syntect` 5.3, and it supports images and compile-time macros ([README](https://github.com/lampsitter/egui_commonmark/blob/master/README.md), [crates.io](https://crates.io/api/v1/crates/egui_commonmark)). It is cache-based rather than an incremental streaming parser, so Harutal should parse/render completed blocks and keep a single growing block as the streaming tail (or re-render the tail at frame cadence). `egui_code_editor` 0.5.1 (2026-12-11) provides line numbers, syntax highlighting, and autocomplete for editable code ([crates.io](https://crates.io/api/v1/crates/egui_code_editor)).

**Images and video.** `egui_extras` provides image loaders (`file`, `image`, `svg`, `gif`, `webp`, optional `ehttp`) ([Cargo.toml](https://github.com/emilk/egui/blob/master/crates/egui_extras/Cargo.toml)). Video is not in core: `egui-video` 0.9.0 and `egui-sharkplayer` 0.5.1 wrap FFmpeg/libmpv, and 0.38's `EmbeddedView` can host a native player surface.

**Layout, theming, virtual lists.** Immediate mode: simple to wire to Harutal's state, but complex chrome (split panes, tabs, resizable docks) must be assembled from `egui`/`egui_extras`/`egui_dnd` primitives. `Style` controls spacing/colors/fonts; 0.37 adds an experimental theme-plugin system. `ScrollArea::show_rows`/`show_viewport` and `egui_extras::Table` virtualize long lists; 0.38 improved `Table`/`Grid` styling.

**Testing.** `egui_kittest` 0.38.1 is the strongest headless story here: AccessKit-based queries (`get_by_label`, roles), wgpu image snapshot tests with pixel thresholds, automatic accessible-name checks, and optional mp4 recording of tests via ffmpeg (0.37) ([README](https://github.com/emilk/egui/blob/master/crates/egui_kittest/README.md)).

**Streaming performance.** Immediate-mode means the visible frame is re-laid out each frame, but egui caches text galleys and only lays out visible virtualized rows. For a chat transcript, virtualize rows and cache Markdown layout per completed message; the streaming tail is the only thing re-laid out. Expect to profile long single messages.

**Binary size / memory.** No primary benchmark was found; treat any number as an estimate to measure. Qualitatively, wgpu pulls a large dependency tree (expect a release binary in the low tens of MB and RSS in the low hundreds of MB with wgpu + assets); the glow backend is lighter. This is an evidence gap (see Open questions).

**Risk.** Low. Main risks: 0.x API churn, visual polish cost of an immediate-mode toolkit, and Linux accessibility adapter coverage.

### Iced 0.14

**Status.** 0.14.0 was released 2025-12-07; master is now `0.15.0-dev` and commits continued through December 2026, so a year of changes is unreleased. The README still says "Iced is currently experimental software" ([README](https://github.com/iced-rs/iced/blob/master/README.md)); the repository shows 380 open issues.

**Strengths.** Built-in `markdown` widget (pulldown-cmark, incremental parsing, images, 0.14), `iced_highlighter` 0.14, input-method support (#2777), headless mode testing and first-class e2e testing (#2698, #3059), reactive rendering, `table`/`grid`/`float` widgets, system theme reactions. Renderers are wgpu and a software `vello-cpu` renderer; the README's tiny-skia mention is stale relative to the workspace ([renderer Cargo.toml](https://github.com/iced-rs/iced/blob/master/renderer/Cargo.toml)). License MIT.

**Weaknesses for Harutal.** No AccessKit integration: no accessibility crate in the workspace Cargo manifests, and "Implement accessibility support" has been open since 2020 ([issue #552](https://github.com/iced-rs/iced/issues/552), via the issue search). Code-editor support is third-party and thin (`iced-code-editor` 0.8.0, ~7k downloads). The Elm architecture requires a message/update split that fits Harutal's event log well, but the slow release cadence (one release in 12 months) is a planning risk.

### GPUI 0.3 (recommended fallback)

**Status.** Published as `gpui` 0.3.0 (2026-12-09) plus `gpui_platform`, Apache-2.0, with its own docs site ([gpui.rs](https://gpui.rs/docs/)) and a release-notes/migration guide. It powers Zed and Delta; the README is explicit that it is pre-1.0 and releases can break APIs ([README](https://github.com/zed-industries/gpui/blob/main/README.md)).

**Strengths.** Native rendering via Metal, DirectX 11, and wgpu; flexbox-style layout and Tailwind-like method-call styling; entities + `cx.notify()` retained-style views. Accessibility is first-class and documented: stable element IDs, `Role`, `.aria_label()`, AccessKit actions ([accessibility docs](https://gpui.rs/docs/app/accessibility/)). Text input is production-grade: `InputHandler`/`EntityInputHandler` support marked text, selection, and virtual keyboards ([input.rs](https://github.com/zed-industries/gpui/blob/main/crates/gpui/src/input.rs)). Testing is documented: `test-support` feature, `TestAppContext` and `VisualTestContext`, simulated input, deterministic executor ([testing docs](https://gpui.rs/docs/concepts/testing/)). Core examples include `uniform_list`, `data_table`, `input`, `a11y`, `image`, `gif_viewer`, `svg` ([example gallery](https://gpui.rs/docs/examples/)).

**Ecosystem.** The gap is Markdown and a full editor/widget set. `gpui-kit`/`gpui-component` 1.1.0 (published 2026-12-21, ~1.46M downloads) supplies 75+ components, native Markdown/HTML rendering, a tree-sitter code editor with LSP diagnostics, virtual lists and data tables, AccessKit, and headless UI integration testing; the README says it is used by Longbridge Pro ([README](https://github.com/longbridge/gpui-component/blob/main/README.md), [crates.io](https://crates.io/api/v1/crates/gpui-component)). It is Apache-2.0 and pins the matching GPUI release.

**Risks.** Pre-1.0 churn in GPUI itself (the release notes list many breaking changes), a single-vendor core (Zed), Linux needs Vulkan/GL drivers, and the rich-widget layer is community/commercial (Longbridge) rather than upstream. Docs and ecosystem are younger than egui's.

### Slint 1.19

**Status.** 1.19.1 on 2026-11-24; stable 1.x API promise ([README](https://github.com/slint-ui/slint/blob/master/README.md)); winit backend by default with Skia/femtovg/software renderers (Vello experimental) ([backends doc](https://docs.slint.dev/latest/docs/slint/guide/backends-and-renderers/backends_and_renderers.md)).

**Fit issues.** UI is written in the `.slint` DSL and compiled; Harutal's typed config schema would have to be mirrored in Slint properties/models. There is no built-in Markdown widget and `TextEdit` has no syntax highlighting, so a chat transcript and code view would need substantial custom rendering. Accessibility is opt-in via the `accessibility` feature (AccessKit) ([Cargo.toml](https://github.com/slint-ui/slint/blob/master/api/rs/slint/Cargo.toml)). Testing exists via the testing backend and `system-testing` feature; the documented "UI Testing" product is a licensed Python add-on ([UI Testing doc](https://docs.slint.dev/latest/docs/slint/guide/development/ui-testing/)).

**License.** Three options: Royalty-free 2.0 (free for proprietary desktop/mobile/web apps), GPLv3, or commercial ([README](https://github.com/slint-ui/slint/blob/master/README.md)). This is not an OSI license; whether Slint's royalty-free terms are acceptable for a MITNC-1.0 project is a legal question, not a technical one. Treat as a blocker until reviewed.

### Dioxus desktop / native

`dioxus-desktop` depends on `wry` with the `os-webview` feature ([Cargo.toml](https://github.com/DioxusLabs/dioxus/blob/main/packages/desktop/Cargo.toml)) — that is a system WebView, so it fails Harutal's non-negotiable native-rendering rule. `dioxus-native` 0.8.0-alpha.4 renders through Blitz ([Cargo.toml](https://github.com/DioxusLabs/dioxus/blob/main/packages/native/Cargo.toml)), and the Blitz README describes itself as **beta**, with "many bugs and missing features" ([README](https://github.com/DioxusLabs/blitz/blob/main/README.md)). Dioxus 0.7.10 is stable and 0.8 is alpha. Not a viable primary today.

### Freya 0.5 / 0.6-alpha

Native Skia-based, MIT, component model with signals, rich text editing, `VirtualScrollView`, and `freya-testing` headless tests with PNG render ([README](https://github.com/freya-rs/freya/blob/main/README.md)). Stable 0.5.4 (2026-11-22), with 0.6.0-alpha.5 (2026-12-13) in progress. Small ecosystem (~62k downloads), and IME/accessibility maturity is not documented. Worth watching, not recommending.

### Makepad

`makepad-widgets` 1.0.0 was published 2025-05-13 with no newer crates.io release as of 2026-12-21 ([crates.io versions](https://crates.io/api/v1/crates/makepad-widgets/versions)). The repo describes an AI-accelerated studio workflow and a custom UI/shader DSL ([README](https://github.com/makepad/makepad/blob/master/README.md)). Documentation, accessibility, and Markdown/editor stories are unverified. High risk.

## Cross-cutting: Harutal-specific recommendations

1. **Keep the UI layer behind a view-model boundary.** Derive a plain `ViewModel` from the append-only session log and typed config, and render it in the chosen framework. This makes an egui → GPUI migration a rewrite of one crate rather than the app.
2. **Streaming Markdown.** Render completed messages as cached, virtualized blocks; keep only the active streaming message as a growing tail. In egui, cache `CommonMarkCache` per message and invalidate only the tail. In Iced, the built-in markdown widget has incremental parsing; in GPUI, use `gpui-component`'s Markdown renderer.
3. **Code display vs code editing.** For read-only code blocks, `egui_commonmark` + syntect covers it. For editing the Python/JS the agent wrote, budget for `egui_code_editor` or a custom `egui::TextEdit` with a syntect/tree-sitter `Layouter`; do not assume a full IDE editor comes free.
4. **Virtualize the transcript from day one.** Session logs will be long. Use `ScrollArea::show_rows` (egui) or `uniform_list`/`data_table` (GPUI).
5. **Test the UI headlessly in CI.** `egui_kittest` snapshot tests + AccessKit label assertions fit Harutal's test culture; keep a small smoke suite of settings form, transcript, and code block rendering.
6. **CJK/IME validation.** egui's 0.37–0.38 work is promising, but add a manual test matrix (Chinese, Japanese, Korean IME on Linux/Wayland, macOS, Windows) before release.
7. **License check.** egui (MIT/Apache-2.0), Iced (MIT), GPUI (Apache-2.0), Freya (MIT) are permissive. Slint's royalty-free terms need legal review; Dioxus native is permissive but technically immature.

## Mapping to `docs/design/gui.md`

The spec asks for: native rendering without a web engine; Linux/macOS/Windows; custom widgets for a virtualized timeline and code editor; Unicode/IME; image/video display; theming; keyboard shortcuts; accessible labels; async integration with a Rust backend; headless test strategy; 60 fps streaming with incremental Markdown/highlighting and no full-timeline re-render per token; a 10,000-event session scrolling smoothly; offscreen media unloaded; plus settings generated from schema, inspector tabs (files, diff, agent tree, task board, terminal, Markdown/image/video/PDF preview), command palette, and light/dark/system themes.

With **egui/eframe**:

| Spec need | egui approach | Evidence / gap |
|---|---|---|
| Virtualized timeline (10k events) | `ScrollArea::show_rows`/`show_viewport`; cache layout per completed message; re-layout only the streaming tail | `ScrollArea` APIs in egui; immediate mode makes "only active item updates" a matter of caching, not framework magic |
| Streaming Markdown, 60 fps | `egui_commonmark` `CommonMarkCache` per message; parse on block boundaries; highlight code with syntect | `egui_commonmark` 0.27 ([README](https://github.com/lampsitter/egui_commonmark/blob/master/README.md)) — cache-based, not incremental, so Harutal owns the block-boundary logic |
| Code editor / code cards | `egui_code_editor` 0.5.1 (line numbers, highlighting, autocomplete) or custom `TextEdit` + syntect/tree-sitter `Layouter` | [crates.io](https://crates.io/api/v1/crates/egui_code_editor) |
| Dockable inspector tabs | `egui_dock` 0.23.0 (2026-12-02) | [crates.io](https://crates.io/api/v1/crates/egui_dock) |
| Diff view | No dedicated egui diff crate found; render with `similar`/imara-diff + custom widget or a read-only `TextEdit` layouter | Gap to build |
| Terminal panel | `egui_term` 0.1.0 (2025-04-24) wraps `alacritty_terminal`; low download count and no release in 20 months — plan a thin custom widget over `alacritty_terminal` or `portable-pty` | [crates.io](https://crates.io/api/v1/crates/egui_term) — risk |
| Image preview | `egui_extras` image loaders (png/jpeg/gif/webp/svg) | [Cargo.toml](https://github.com/emilk/egui/blob/master/crates/egui_extras/Cargo.toml) |
| Video preview | No core support; `egui-video` 0.9.0 (2024-10-28, FFmpeg) or `egui-sharkplayer` 0.5.1 (libmpv), or 0.38 `EmbeddedView` with a native player | [crates.io](https://crates.io/api/v1/crates/egui-video) — codec/FFmpeg licensing and dependency weight to check |
| PDF preview | `pdfium-render` 0.9.8 (2026-12-19) renders pages to bitmaps shown as egui textures | [crates.io](https://crates.io/api/v1/crates/pdfium-render) — bundles/links Pdfium (native binary) |
| Notifications | `egui_notify` 0.24.0 (2026-10-30); OS notifications via `notify-rust` (opt-in per spec) | [crates.io](https://crates.io/api/v1/crates/egui_notify) |
| Settings from schema | Generate rows from the typed schema; widgets are plain functions over config fields; provenance badge/reset are local widgets | Straightforward in immediate mode |
| Accessibility | AccessKit roles/names; `egui_kittest` asserts every input has an accessible name | [docs/accessibility.md](https://github.com/emilk/egui/blob/master/docs/accessibility.md) |
| i18n | Framework-agnostic (`fluent`/`rust-i18n`); no built-in egui i18n | Build in app layer |
| Headless tests | `egui_kittest` queries + wgpu snapshots + optional video | [README](https://github.com/emilk/egui/blob/master/crates/egui_kittest/README.md) |
| Async backend integration | Keep the UI thread non-blocking; communicate via channels/`tokio::sync::watch` (FAQ pattern) | [README FAQ](https://github.com/emilk/egui/blob/master/README.md) |

With **GPUI**: timeline via `uniform_list`/`data_table`; Markdown, code editor (tree-sitter + LSP), virtual lists, dock layout, charts, and AccessKit through `gpui-component` 1.1.0; terminal/PDF/video would likewise be custom or third-party. GPUI's retained entities make fine-grained updates natural, but the pre-1.0 API churn is the main cost.

**Terminal, diff, video, and PDF are the same build-vs-buy gaps in every framework**; none has all four first-class. Budget for them explicitly when estimating the GUI crate.

## Open questions

- **Binary size and RSS targets:** no primary benchmarks were found. Harutal should set explicit budgets (e.g., binary size, idle RSS, streaming frame time) and measure egui-wgpu vs egui-glow and GPUI before locking the choice.
- **Linux accessibility:** egui's FAQ documents AccessKit native support for Windows and macOS; confirm AT-SPI behavior on the target Linux desktops, or plan for the experimental in-app screen reader.
- **Video:** none of the frameworks has first-class video. If Harutal needs video playback, evaluate `egui-video`/`egui-sharkplayer` or `EmbeddedView` with a native player, and check codec/FFmpeg licensing and dependency weight.
- **egui 0.x churn tolerance:** estimate the recurring upgrade cost across 0.38 → 0.39+; pin versions and upgrade deliberately.
- **Slint license compatibility with MITNC-1.0:** legal question; do not adopt Slint without an answer.
- **GPUI fallback trigger:** define the concrete condition (e.g., transcript frame time, editor requirements, visual polish) that would trigger a move from egui to GPUI, and keep the view-model boundary ready for it.
