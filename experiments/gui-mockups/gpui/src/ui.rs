//! The mockup scene. Layout, theme-aware drawing and the interactive controls.
//!
//! Reusable widgets come from `gpui-component` (Button, Input, Tag, TabBar/Tab,
//! TextView markdown, Icon); the surrounding chrome is composed from GPUI
//! primitives so the DSH and WAGECAGE.WTF design languages can both be
//! expressed from the same scene data.

use std::time::Instant;

use gpui::prelude::FluentBuilder as _;
use gpui::prelude::*;
use gpui::*;
use gpui_component::{
    Icon, Sizable as _,
    button::{Button, ButtonRounded, ButtonVariants as _},
    h_flex,
    input::{Input, InputState},
    tab::{Tab, TabBar},
    tag::Tag,
    text::{TextView, TextViewStyle},
    v_flex,
};
use gpui_kit_assets::IconName;

use crate::scene::{NavItem, Scene, Session, Workspace};
use crate::theme::{Palette, ThemeKind, alpha};

/// On-screen benchmark state. Frames are driven by the platform's animation
/// callbacks, so the measured interval includes vsync/compositor pacing.
struct WindowBench {
    warmup: usize,
    frames: usize,
    timestamps: Vec<Instant>,
    viewport: Option<(f32, f32, f32)>,
    /// Animation frames before this instant are not counted, giving an
    /// external harness time to float/resize the window and let it settle.
    settle_until: Instant,
    settle_ms: u64,
    /// Give up waiting for a 1600x1000 viewport after this instant and measure
    /// whatever the compositor provides (recorded in the report).
    give_up_at: Instant,
}

pub struct MockupApp {
    pub scene: Scene,
    pub palette: Palette,
    pub composer: Entity<InputState>,
    focus_handle: FocusHandle,
    inspector_tab: usize,
    /// Monotonic frame counter used by bench mode so every frame paints a
    /// slightly different scene (an animated streaming indicator).
    frame: u64,
    live: bool,
    bench: Option<WindowBench>,
}

impl MockupApp {
    pub fn new(
        window: &mut Window,
        cx: &mut Context<Self>,
        scene: Scene,
        kind: ThemeKind,
        window_bench: Option<(usize, usize)>,
    ) -> Self {
        let palette = Palette::from_scene(&scene, kind);
        let composer = cx.new(|cx| {
            InputState::new(window, cx).placeholder(scene.composer.placeholder.clone())
        });
        let focus_handle = cx.focus_handle();
        window.focus(&focus_handle, cx);
        if std::env::var_os("GPUI_FOCUS_COMPOSER").is_some() {
            // Verification hook: start with the composer focused so typing can
            // be exercised from an external Wayland input tool.
            let handle = composer.read(cx).focus_handle(cx);
            window.focus(&handle, cx);
        }
        let settle_ms = std::env::var("GPUI_BENCH_SETTLE_MS")
            .ok()
            .and_then(|value| value.parse().ok())
            .unwrap_or(1500);
        let active_tab = scene
            .inspector
            .tabs
            .iter()
            .position(|tab| tab.active)
            .unwrap_or(0);
        Self {
            scene,
            palette,
            composer,
            focus_handle,
            inspector_tab: active_tab,
            frame: 0,
            live: window_bench.is_some(),
            bench: window_bench.map(|(warmup, frames)| WindowBench {
                warmup,
                frames,
                timestamps: Vec::with_capacity(warmup + frames + 1),
                viewport: None,
                settle_until: Instant::now() + std::time::Duration::from_millis(settle_ms),
                settle_ms,
                give_up_at: Instant::now()
                    + std::time::Duration::from_millis(settle_ms + 8000),
            }),
        }
    }

    pub fn set_theme(&mut self, kind: ThemeKind, cx: &mut Context<Self>) {
        let palette = Palette::from_scene(&self.scene, kind);
        palette.apply(cx);
        self.palette = palette;
        eprintln!("[gpui-mockup] theme -> {}", kind.key());
        cx.notify();
        cx.refresh_windows();
    }

    fn cycle_theme(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        let next = self.palette.kind.next();
        self.set_theme(next, cx);
    }

    fn on_key_down(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let key = event.keystroke.key.to_ascii_lowercase();
        if key == "t" && !event.keystroke.modifiers.control && !event.keystroke.modifiers.alt {
            // While the composer is focused `t` must type, not switch themes.
            let typing = self
                .composer
                .read(cx)
                .focus_handle(cx)
                .is_focused(window);
            if !typing {
                self.cycle_theme(window, cx);
                cx.stop_propagation();
            }
        }
    }

    /// Called at the top of every render. It records frame timestamps for the
    /// on-screen benchmark and schedules the next frame. After the final
    /// measured frame it prints the JSON report and exits the process.
    fn window_bench_tick(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(bench) = self.bench.as_mut() else {
            return;
        };
        let now = Instant::now();
        if now < bench.settle_until {
            // Keep the event loop animating while the harness positions and
            // resizes the window; do not record anything yet.
            window.request_animation_frame();
            cx.notify();
            return;
        }
        // Only start once the compositor has given us the requested 1600x1000
        // logical viewport (or the give-up deadline passes; the report records
        // the actual viewport either way).
        let size = window.viewport_size();
        let at_target = (size.width.as_f32() - 1600.0).abs() < 1.0
            && (size.height.as_f32() - 1000.0).abs() < 1.0;
        if !at_target && now < bench.give_up_at {
            window.request_animation_frame();
            cx.notify();
            return;
        }
        bench.timestamps.push(now);
        if bench.viewport.is_none() {
            let size = window.viewport_size();
            bench.viewport = Some((size.width.as_f32(), size.height.as_f32(), window.scale_factor()));
        }
        let total = 1 + bench.warmup + bench.frames;
        if bench.timestamps.len() < total {
            window.request_animation_frame();
            cx.notify();
            return;
        }

        let timestamps = std::mem::take(&mut bench.timestamps);
        let (viewport_w, viewport_h, scale) = bench.viewport.unwrap_or((0.0, 0.0, 1.0));
        let warmup = bench.warmup;
        let frames = bench.frames;
        let settle_ms = bench.settle_ms;
        // Skip the first `warmup` intervals; keep `frames` intervals after them.
        let mut intervals_ms = Vec::with_capacity(frames);
        for pair in timestamps.windows(2).skip(warmup).take(frames) {
            intervals_ms.push(pair[1].duration_since(pair[0]).as_secs_f64() * 1000.0);
        }
        let report = serde_json::json!({
            "mode": "onscreen",
            "framework": "gpui 0.3.0 + gpui-component 1.1.0",
            "renderer": "GPUI native Wayland window (wgpu/Vulkan), presented frames",
            "theme": "dsh",
            "window": {
                "requested": [1600, 1000],
                "viewport_logical": [viewport_w, viewport_h],
                "scale_factor": scale,
                "viewport_physical": [viewport_w * scale, viewport_h * scale],
            },
            "warmup_frames": warmup,
            "measured_frames": frames,
            "pre_roll_ms": settle_ms,
            "vsync_included": true,
            "method": "inter-render intervals of full-scene redraws driven by request_animation_frame (includes platform frame pacing/vsync and compositor presentation wait); ~1.5 s pre-roll lets the harness float/resize the window to 1600x1000 before warm-up starts",
            "frame_intervals_ms": intervals_ms,
            "stats": stats_json(&intervals_ms),
        });
        let text = serde_json::to_string_pretty(&report).unwrap_or_default();
        println!("{text}");
        use std::io::Write as _;
        let _ = std::io::stdout().flush();
        let out = std::env::var("GPUI_BENCH_OUT").ok();
        if let Some(path) = out {
            let _ = std::fs::write(path, &text);
        }
        std::process::exit(0);
    }
}

impl Render for MockupApp {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.window_bench_tick(window, cx);
        let p = self.palette.clone();
        let sidebar = self.sidebar(cx);
        let topbar = self.topbar(cx);
        let transcript = self.transcript(cx);
        let inspector = self.inspector(cx);
        div()
            .id("harutal-root")
            .track_focus(&self.focus_handle)
            .on_key_down(cx.listener(Self::on_key_down))
            .size_full()
            .bg(p.bg)
            .text_color(p.text)
            .font_family(p.sans.clone())
            .text_size(px(13.0))
            .overflow_hidden()
            .child(
                h_flex()
                    .size_full()
                    .items_start()
                    .child(sidebar)
                    .child(
                        v_flex()
                            .flex_1()
                            .h_full()
                            .min_w_0()
                            .items_start()
                            .bg(p.bg)
                            .child(topbar)
                            .child(transcript),
                    )
                    .child(inspector),
            )
    }
}

// ---------------------------------------------------------------------------
// Shared drawing helpers
// ---------------------------------------------------------------------------

/// Nearest-rank percentile over an ascending slice.
fn percentile(sorted: &[f64], pct: f64) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    let rank = ((pct / 100.0) * sorted.len() as f64).ceil() as usize;
    sorted[rank.clamp(1, sorted.len()) - 1]
}

pub fn stats_json(values: &[f64]) -> serde_json::Value {
    if values.is_empty() {
        return serde_json::json!({"count": 0});
    }
    let mut sorted = values.to_vec();
    sorted.sort_by(|a, b| a.partial_cmp(b).unwrap());
    let sum: f64 = sorted.iter().sum();
    let mean = sum / sorted.len() as f64;
    serde_json::json!({
        "count": sorted.len(),
        "mean_ms": mean,
        "p50_ms": percentile(&sorted, 50.0),
        "p95_ms": percentile(&sorted, 95.0),
        "p99_ms": percentile(&sorted, 99.0),
        "min_ms": sorted.first().copied().unwrap_or(0.0),
        "max_ms": sorted.last().copied().unwrap_or(0.0),
        "implied_fps": if mean > 0.0 { 1000.0 / mean } else { 0.0 },
        "percentile_method": "nearest-rank",
    })
}

fn ic(name: IconName, size: f32, color: Hsla) -> Icon {
    Icon::new(name).text_color(color).size(px(size))
}

fn dot(color: Hsla, size: f32, radius: Pixels) -> Div {
    div().size(px(size)).bg(color).rounded(radius)
}

/// Uppercase chrome label: sans in DSH, Roboto Condensed Bold uppercase in WAGECAGE.WTF.
fn text_caps(
    p: &Palette,
    text: &str,
    size_dsh: f32,
    size_wc: f32,
    color: Hsla,
    weight: FontWeight,
) -> Div {
    let (family, weight, size, content) = if p.wagecage {
        (p.label_font.clone(), FontWeight::BOLD, size_wc, text.to_uppercase())
    } else {
        (p.sans.clone(), weight, size_dsh, text.to_string())
    };
    div()
        .font_family(family)
        .font_weight(weight)
        .text_size(px(size))
        .text_color(color)
        .line_height(relative(1.3))
        .child(content)
}

/// A label that keeps its original casing; uses the condensed label face for WAGECAGE.WTF.
fn text_label(
    p: &Palette,
    text: &str,
    size_dsh: f32,
    size_wc: f32,
    color: Hsla,
    weight: FontWeight,
) -> Div {
    let (family, weight, size) = if p.wagecage {
        (p.label_font.clone(), FontWeight::BOLD, size_wc)
    } else {
        (p.sans.clone(), weight, size_dsh)
    };
    div()
        .font_family(family)
        .font_weight(weight)
        .text_size(px(size))
        .text_color(color)
        .line_height(relative(1.3))
        .child(text.to_string())
}

/// Body text: the theme's sans face, original casing.
fn text_sans(p: &Palette, text: &str, size: f32, color: Hsla, weight: FontWeight) -> Div {
    div()
        .font_family(p.sans.clone())
        .font_weight(weight)
        .text_size(px(size))
        .text_color(color)
        .line_height(relative(1.35))
        .child(text.to_string())
}

/// Monospace metadata (timestamps, model ids, subtitles).
fn text_mono(p: &Palette, text: &str, size: f32, color: Hsla, weight: FontWeight) -> Div {
    div()
        .font_family(p.mono.clone())
        .font_weight(weight)
        .text_size(px(size))
        .text_color(color)
        .line_height(relative(1.35))
        .child(text.to_string())
}

/// An icon-only button built from a primitive so hover states are theme aware.
fn icon_button(
    id: impl Into<ElementId>,
    name: IconName,
    color: Hsla,
    hover_bg: Hsla,
    size: f32,
    radius: Pixels,
) -> Stateful<Div> {
    div()
        .id(id)
        .size(px(size))
        .flex()
        .items_center()
        .justify_center()
        .rounded(radius)
        .text_color(color)
        .hover(move |style| style.bg(hover_bg))
        .child(ic(name, size * 0.58, color))
}

fn nav_icon(key: &str) -> IconName {
    match key {
        "insights" => IconName::ChartLine,
        "code" => IconName::Code,
        "tasks" => IconName::ListTodo,
        "workboard" => IconName::Columns3,
        "search" => IconName::Search,
        "mcp" => IconName::Plug,
        "more" => IconName::Grid2x2,
        _ => IconName::Circle,
    }
}

/// Flatten the opening lines of the assistant markdown into a plain-text card preview.
fn plain_preview(markdown: &str, limit: usize) -> String {
    let first_paragraph = markdown
        .split("\n\n")
        .next()
        .unwrap_or_default()
        .replace('\n', " ");
    let mut cleaned = String::new();
    let mut prev_space = false;
    for ch in first_paragraph.chars() {
        if ch == '*' || ch == '`' || ch == '#' {
            continue;
        }
        if ch.is_whitespace() {
            if !prev_space {
                cleaned.push(' ');
            }
            prev_space = true;
        } else {
            cleaned.push(ch);
            prev_space = false;
        }
    }
    let cleaned = cleaned.trim().to_string();
    if cleaned.chars().count() > limit {
        let mut out: String = cleaned.chars().take(limit).collect();
        out.push('…');
        out
    } else {
        format!("{cleaned} …")
    }
}

// ---------------------------------------------------------------------------
// Sidebar
// ---------------------------------------------------------------------------

impl MockupApp {
    fn sidebar(&self, _cx: &mut Context<Self>) -> impl IntoElement + 'static {
        let p = &self.palette;
        let s = &self.scene;
        v_flex()
            .w(px(255.0))
            .h_full()
            .flex_shrink_0()
            .bg(p.bg_sidebar)
            .when(p.wagecage, |el| el.border_r_2().border_color(p.border))
            .when(!p.wagecage, |el| el.border_r_1().border_color(p.border_subtle))
            .child(self.sidebar_header(p, s))
            .child(self.new_session_button(p, s))
            .child(
                div()
                    .id("sidebar-scroll")
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .overflow_y_scroll()
                    .child(self.nav_rows(p, s))
                    .child(self.workspaces(p, s)),
            )
            .child(self.sidebar_footer(p, s))
    }

    fn sidebar_header(&self, p: &Palette, s: &Scene) -> impl IntoElement + 'static {
        h_flex()
            .h(px(48.0))
            .w_full()
            .flex_shrink_0()
            .px(px(12.0))
            .gap(px(8.0))
            .items_center()
            .when(p.wagecage, |el| {
                el.child(div().size(px(12.0)).bg(p.accent))
                    .child(
                        text_label(p, &s.brand.to_uppercase(), 19.0, 19.0, p.text, FontWeight::BOLD),
                    )
            })
            .when(!p.wagecage, |el| {
                el.child(
                    div()
                        .size(px(22.0))
                        .rounded(px(6.0))
                        .bg(p.accent)
                        .flex()
                        .items_center()
                        .justify_center()
                        .child(
                            div()
                                .font_family(p.brand_font.clone())
                                .font_weight(FontWeight::BOLD)
                                .text_size(px(14.0))
                                .text_color(p.on_accent)
                                .child("h"),
                        ),
                )
                .child(
                    div()
                        .font_family(p.brand_font.clone())
                        .font_weight(FontWeight::BOLD)
                        .text_size(px(19.0))
                        .text_color(p.text)
                        .child(s.brand.clone()),
                )
                .child(
                    div()
                        .px(px(4.0))
                        .py(px(1.0))
                        .rounded(px(3.0))
                        .border_1()
                        .border_color(p.border_subtle)
                        .font_family(p.mono.clone())
                        .text_size(px(8.0))
                        .text_color(p.text_faint)
                        .child("HARNESS"),
                )
            })
            .child(div().flex_1())
            .child(icon_button(
                "sidebar-toggle",
                IconName::PanelLeft,
                p.text_muted,
                p.bg_hover,
                26.0,
                p.r(6.0),
            ))
    }

    fn new_session_button(&self, p: &Palette, s: &Scene) -> impl IntoElement + 'static {
        let hover_bg = if p.wagecage { p.accent_hover } else { p.bg_surface3 };
        h_flex()
            .id("new-session")
            .mx(px(10.0))
            .mb(px(8.0))
            .h(px(34.0))
            .px(px(10.0))
            .gap(px(7.0))
            .items_center()
            .justify_center()
            .when(p.wagecage, |el| {
                el.bg(p.accent)
                    .text_color(p.on_accent)
                    .border_2()
                    .border_color(p.border)
            })
            .when(!p.wagecage, |el| {
                el.bg(p.bg_surface2)
                    .border_1()
                    .border_color(p.border_subtle)
                    .rounded(px(8.0))
            })
            .hover(move |style| style.bg(hover_bg))
            .child(ic(
                IconName::Plus,
                14.0,
                if p.wagecage { p.on_accent } else { p.text_muted },
            ))
            .child(text_caps(
                p,
                &s.sidebar.new_session,
                12.5,
                11.0,
                if p.wagecage { p.on_accent } else { p.text_secondary },
                FontWeight::MEDIUM,
            ))
    }

    fn nav_rows(&self, p: &Palette, s: &Scene) -> impl IntoElement + 'static {
        v_flex()
            .w_full()
            .pt(px(2.0))
            .pb(px(4.0))
            .children(
                s.sidebar
                    .primary_nav
                    .iter()
                    .enumerate()
                    .map(|(i, item)| self.nav_row(p, item, i)),
            )
            .child(div().h(px(6.0)))
            .children(
                s.sidebar
                    .secondary_nav
                    .iter()
                    .enumerate()
                    .map(|(i, item)| self.nav_row(p, item, i + 100)),
            )
    }

    fn nav_row(&self, p: &Palette, item: &NavItem, idx: usize) -> Stateful<Div> {
        let hover_bg = p.bg_hover;
        h_flex()
            .id(format!("nav-{idx}"))
            .h(px(28.0))
            .mx(px(6.0))
            .px(px(8.0))
            .gap(px(9.0))
            .items_center()
            .rounded(p.r(6.0))
            .hover(move |style| style.bg(hover_bg))
            .child(ic(nav_icon(&item.icon), 14.0, p.text_muted))
            .child(
                text_caps(p, &item.label, 12.5, 11.0, p.text_secondary, FontWeight::MEDIUM)
                    .flex_1()
                    .min_w_0()
                    .truncate(),
            )
    }

    fn workspaces(&self, p: &Palette, s: &Scene) -> impl IntoElement + 'static {
        v_flex()
            .w_full()
            .child(
                h_flex()
                    .h(px(24.0))
                    .px(px(12.0))
                    .gap(px(9.0))
                    .items_center()
                    .child(text_caps(
                        p,
                        &s.sidebar.workspaces_heading,
                        11.0,
                        10.0,
                        p.text_muted,
                        FontWeight::MEDIUM,
                    ))
                    .child(div().flex_1())
                    .child(ic(IconName::Search, 12.0, p.text_faint))
                    .child(ic(IconName::SlidersHorizontal, 12.0, p.text_faint))
                    .child(ic(IconName::FolderPlus, 12.0, p.text_faint)),
            )
            .children(
                s.sidebar
                    .workspaces
                    .iter()
                    .enumerate()
                    .map(|(wi, ws)| self.workspace_block(p, ws, wi)),
            )
            .child(
                h_flex().h(px(24.0)).px(px(32.0)).items_center().child(text_caps(
                    p,
                    &s.sidebar.more_sessions,
                    11.0,
                    9.5,
                    p.text_faint,
                    FontWeight::NORMAL,
                )),
            )
            .children(
                s.sidebar
                    .bottom_workspaces
                    .iter()
                    .enumerate()
                    .map(|(wi, ws)| self.workspace_block(p, ws, wi + 100)),
            )
    }

    fn workspace_block(&self, p: &Palette, ws: &Workspace, wi: usize) -> impl IntoElement + 'static {
        let hover_bg = p.bg_hover;
        v_flex()
            .w_full()
            .flex_shrink_0()
            .child(
                h_flex()
                    .id(format!("workspace-{wi}"))
                    .h(px(26.0))
                    .mx(px(6.0))
                    .px(px(4.0))
                    .gap(px(6.0))
                    .items_center()
                    .rounded(p.r(5.0))
                    .hover(move |style| style.bg(hover_bg))
                    .child(ic(
                        if ws.open {
                            IconName::FolderOpen
                        } else {
                            IconName::Folder
                        },
                        13.0,
                        p.text_faint,
                    ))
                    .child(
                        text_label(p, &ws.name, 12.0, 11.0, p.text_secondary, FontWeight::MEDIUM)
                            .flex_1()
                            .min_w_0()
                            .truncate(),
                    ),
            )
            .children(
                ws.sessions
                    .iter()
                    .enumerate()
                    .map(|(si, session)| self.session_row(p, session, wi, si)),
            )
    }

    fn session_row(
        &self,
        p: &Palette,
        session: &Session,
        wi: usize,
        si: usize,
    ) -> Stateful<Div> {
        let active = session.active;
        let hover_bg = p.bg_hover;
        h_flex()
            .id(format!("session-{wi}-{si}"))
            .h(px(24.0))
            .mx(px(6.0))
            .pr(px(8.0))
            .gap(px(6.0))
            .items_center()
            .rounded(p.r(6.0))
            .when(active, |el| el.bg(p.bg_active))
            .when(active && p.wagecage, |el| el.border_2().border_color(p.border))
            .when(active, |el| el.pl(px(8.0)))
            .when(!active, |el| el.pl(px(26.0)))
            .when(active, |el| {
                el.child(
                    div()
                        .w(px(if p.wagecage { 3.0 } else { 2.0 }))
                        .h(px(if p.wagecage { 14.0 } else { 11.0 }))
                        .bg(p.accent)
                        .when(!p.wagecage, |el| el.rounded(px(1.0))),
                )
            })
            .child(
                text_sans(
                    p,
                    &session.title,
                    12.0,
                    if active { p.text } else { p.text_muted },
                    if active {
                        FontWeight::MEDIUM
                    } else {
                        FontWeight::NORMAL
                    },
                )
                .flex_1()
                .min_w_0()
                .truncate(),
            )
            .when(!session.age.is_empty(), |el| {
                el.child(
                    text_mono(p, &session.age, 9.5, p.text_faint, FontWeight::NORMAL)
                        .flex_shrink_0(),
                )
            })
            .hover(move |style| style.bg(hover_bg))
    }

    fn sidebar_footer(&self, p: &Palette, s: &Scene) -> impl IntoElement + 'static {
        h_flex()
            .h(px(36.0))
            .w_full()
            .flex_shrink_0()
            .px(px(12.0))
            .gap(px(8.0))
            .items_center()
            .when(p.wagecage, |el| el.border_t_2().border_color(p.border))
            .when(!p.wagecage, |el| el.border_t_1().border_color(p.border_subtle))
            .child(ic(IconName::Ellipsis, 14.0, p.text_muted))
            .child(text_caps(
                p,
                &s.sidebar.bottom_nav,
                12.0,
                10.0,
                p.text_secondary,
                FontWeight::MEDIUM,
            ))
    }
}

// ---------------------------------------------------------------------------
// Top bar
// ---------------------------------------------------------------------------

impl MockupApp {
    fn pill(&self, p: &Palette, icon_name: IconName, label: &str, active: bool) -> Tag {
        let bg = p.bg_surface2;
        let fg = if active { p.text } else { p.text_secondary };
        let border = if p.wagecage { p.border_subtle } else { p.border_subtle };
        let tag = Tag::custom(bg, fg, border);
        let tag = if p.wagecage {
            tag.border_2().border_color(p.border).rounded(px(0.0))
        } else {
            tag.rounded(px(999.0))
        };
        tag.px(px(8.0))
            .py(px(3.0))
            .child(
                h_flex()
                    .gap(px(5.0))
                    .items_center()
                    .child(ic(icon_name, 11.0, p.text_muted))
                    .child(text_caps(p, label, 10.5, 9.5, fg, FontWeight::MEDIUM)),
            )
    }

    fn topbar(&self, cx: &mut Context<Self>) -> impl IntoElement + 'static {
        let p = &self.palette;
        let s = &self.scene;
        let theme_label = if p.wagecage {
            p.kind.short_label().to_uppercase()
        } else {
            p.kind.short_label().to_string()
        };
        let pill_bg = p.bg_surface2;
        h_flex()
            .h(px(44.0))
            .w_full()
            .flex_shrink_0()
            .px(px(14.0))
            .gap(px(8.0))
            .items_center()
            .bg(p.bg)
            .when(p.wagecage, |el| el.border_b_2().border_color(p.border))
            .when(!p.wagecage, |el| el.border_b_1().border_color(p.border_subtle))
            .child(ic(IconName::FolderOpen, 13.0, p.text_faint))
            .child(text_caps(
                p,
                &s.topbar.workspace,
                12.0,
                10.0,
                p.text_muted,
                FontWeight::MEDIUM,
            ))
            .child(
                div()
                    .text_size(px(11.0))
                    .text_color(p.text_faint)
                    .child("/"),
            )
            .child(text_label(
                p,
                &s.session_title,
                12.5,
                11.5,
                p.text,
                FontWeight::SEMIBOLD,
            ))
            .child(div().flex_1())
            .child(self.pill(p, IconName::Zap, &s.topbar.mode, false))
            .children(
                s.topbar
                    .badges
                    .iter()
                    .map(|badge| self.pill(p, IconName::Sparkles, badge, false)),
            )
            .child(
                h_flex()
                    .gap(px(5.0))
                    .items_center()
                    .ml(px(2.0))
                    .child(dot(p.success, 6.0, px(999.0)))
                    .child(text_caps(
                        p,
                        &s.topbar.subagents,
                        11.0,
                        9.5,
                        p.text_muted,
                        FontWeight::MEDIUM,
                    )),
            )
            .child(div().w(px(4.0)))
            .child(
                Button::new("theme-toggle")
                    .secondary()
                    .small()
                    .icon(IconName::Palette)
                    .label(theme_label)
                    .tooltip("Cycle theme (T)")
                    .rounded(if p.wagecage {
                        ButtonRounded::None
                    } else {
                        ButtonRounded::Size(px(999.0))
                    })
                    .font_family(if p.wagecage {
                        p.label_font.clone()
                    } else {
                        p.sans.clone()
                    })
                    .font_weight(if p.wagecage {
                        FontWeight::BOLD
                    } else {
                        FontWeight::MEDIUM
                    })
                    .when(p.wagecage, |button| {
                        button
                            .text_size(px(9.5))
                            .border_2()
                            .border_color(p.border)
                    })
                    .when(!p.wagecage, |button| button.text_size(px(11.0)))
                    .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                        this.cycle_theme(window, cx)
                    })),
            )
            .when(!p.wagecage, |el| {
                el.child(
                    icon_button(
                        "topbar-more",
                        IconName::Ellipsis,
                        p.text_muted,
                        pill_bg,
                        26.0,
                        px(6.0),
                    ),
                )
            })
    }
}

// ---------------------------------------------------------------------------
// Transcript
// ---------------------------------------------------------------------------

impl MockupApp {
    fn transcript(&self, cx: &mut Context<Self>) -> impl IntoElement + 'static {
        let p = &self.palette;
        let s = &self.scene;
        v_flex()
            .flex_1()
            .min_h_0()
            .w_full()
            .items_center()
            .bg(p.bg)
            .child(
                div()
                    .id("transcript-scroll")
                    .w_full()
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .child(h_flex().w_full().justify_center().child(
                        v_flex()
                            .w(px(740.0))
                            .pt(px(14.0))
                            .pb(px(28.0))
                            .child(self.user_message(p, s))
                            .child(self.completion_line(p, s))
                            .child(self.assistant_markdown(p, s)),
                    )),
            )
            .child(self.composer_box(p, s, cx))
    }

    fn user_message(&self, p: &Palette, s: &Scene) -> impl IntoElement + 'static {
        v_flex()
            .w_full()
            .items_end()
            .child(
                div()
                    .max_w(px(540.0))
                    .bg(p.bg_user_bubble)
                    .text_color(p.text)
                    .px(px(14.0))
                    .py(px(9.0))
                    .rounded(p.r(p.radii.lg))
                    .when(p.wagecage, |el| {
                        el.border_2()
                            .border_color(p.border)
                            .shadow(p.hard_shadow())
                    })
                    .child(
                        text_sans(p, &s.user.text, 13.0, p.text, FontWeight::NORMAL)
                            .line_height(relative(1.5)),
                    ),
            )
            .child(
                h_flex()
                    .mt(px(5.0))
                    .gap(px(10.0))
                    .items_center()
                    .pr(px(2.0))
                    .child(text_mono(p, &s.user.time, 10.0, p.text_faint, FontWeight::NORMAL))
                    .child(ic(IconName::Copy, 11.0, p.text_faint))
                    .child(ic(IconName::Bookmark, 11.0, p.text_faint)),
            )
    }

    fn completion_line(&self, p: &Palette, s: &Scene) -> impl IntoElement + 'static {
        let glow = 0.25 + 0.75 * ((self.frame % 48) as f32 / 47.0);
        h_flex()
            .mt(px(14.0))
            .gap(px(6.0))
            .items_center()
            .child(ic(IconName::CircleCheck, 13.0, p.success))
            .child(text_caps(
                p,
                &s.assistant.elapsed,
                11.5,
                9.5,
                p.text_muted,
                FontWeight::MEDIUM,
            ))
            .child(ic(IconName::ChevronDown, 11.0, p.text_faint))
            .when(self.live, |el| {
                el.child(dot(alpha(p.accent, glow), 5.0, px(999.0)))
            })
    }

    fn assistant_markdown(&self, p: &Palette, s: &Scene) -> impl IntoElement + 'static {
        let mut style = TextViewStyle::default();
        style.paragraph_gap = rems(0.6);
        style.heading_base_font_size = px(19.0);
        style.heading_font_size = Some(std::sync::Arc::new(|level: u8, _base: Pixels| match level {
            1 => px(23.0),
            2 => px(19.0),
            3 => px(16.0),
            4 => px(14.5),
            _ => px(13.5),
        }));
        let body = TextView::markdown("assistant-markdown", s.assistant.markdown.clone())
            .style(style)
            .selectable(false)
            .scrollable(false);
        // DSH floats the Markdown on the page; WAGECAGE.WTF puts the whole
        // assistant answer in a square, hard-bordered, offset-shadowed panel.
        v_flex()
            .w_full()
            .mt(px(12.0))
            .when(p.wagecage, |el| {
                el.bg(p.bg_surface)
                    .border_2()
                    .border_color(p.border)
                    .shadow(p.hard_shadow())
                    .px(px(16.0))
                    .py(px(14.0))
                    .mb(px(6.0))
            })
            .when(!p.wagecage, |el| el.mt(px(-2.0)))
            .child(body)
    }

    fn composer_box(&self, p: &Palette, s: &Scene, _cx: &mut Context<Self>) -> impl IntoElement + 'static {
        h_flex()
            .w_full()
            .flex_shrink_0()
            .justify_center()
            .px(px(16.0))
            .pt(px(8.0))
            .pb(px(14.0))
            .child(
                v_flex()
                    .w(px(740.0))
                    .bg(p.bg_composer)
                    .text_color(p.text)
                    .when(p.wagecage, |el| {
                        el.border_2()
                            .border_color(p.border)
                            .shadow(p.hard_shadow())
                    })
                    .when(!p.wagecage, |el| {
                        el.rounded(px(16.0)).border_1().border_color(p.border_subtle)
                    })
                    .child(
                        div()
                            .px(px(14.0))
                            .pt(px(12.0))
                            .pb(px(2.0))
                            .child(
                                Input::new(&self.composer)
                                    .appearance(false)
                                    .bordered(false)
                                    .focus_bordered(false)
                                    .w_full(),
                            ),
                    )
                    .child(self.composer_controls(p, s)),
            )
    }

    fn composer_controls(&self, p: &Palette, s: &Scene) -> impl IntoElement + 'static {
        let plus_hover = p.bg_hover;
        let send_hover = p.accent_hover;
        let meter_border = if p.wagecage {
            p.border
        } else {
            alpha(p.warning, 0.55)
        };
        h_flex()
            .px(px(12.0))
            .pb(px(10.0))
            .pt(px(2.0))
            .gap(px(8.0))
            .items_center()
            .child(
                div()
                    .id("composer-plus")
                    .size(px(26.0))
                    .flex()
                    .items_center()
                    .justify_center()
                    .bg(p.bg_surface2)
                    .rounded(p.r(13.0))
                    .when(p.wagecage, |el| el.border_1().border_color(p.border_subtle))
                    .hover(move |style| style.bg(plus_hover))
                    .child(ic(IconName::Plus, 14.0, p.text_muted)),
            )
            .child(
                h_flex()
                    .gap(px(5.0))
                    .items_center()
                    .child(ic(IconName::Shield, 13.0, p.text_muted))
                    .child(text_caps(
                        p,
                        &s.composer.permission,
                        11.5,
                        9.5,
                        p.text_muted,
                        FontWeight::MEDIUM,
                    ))
                    .child(ic(IconName::ChevronDown, 10.0, p.text_faint)),
            )
            .child(div().flex_1())
            .child(
                h_flex()
                    .h(px(22.0))
                    .px(px(8.0))
                    .gap(px(5.0))
                    .items_center()
                    .when(p.wagecage, |el| {
                        el.bg(p.bg_surface3)
                            .border_2()
                            .border_color(meter_border)
                    })
                    .when(!p.wagecage, |el| {
                        el.rounded(px(7.0)).border_1().border_color(meter_border)
                    })
                    .child(ic(
                        IconName::CircleGauge,
                        11.0,
                        if p.wagecage { p.accent } else { p.warning },
                    ))
                    .child(text_mono(
                        p,
                        &s.composer.meter,
                        9.5,
                        p.text_secondary,
                        FontWeight::NORMAL,
                    )),
            )
            .child(
                h_flex()
                    .h(px(22.0))
                    .px(px(8.0))
                    .items_center()
                    .when(p.wagecage, |el| {
                        el.bg(p.bg_surface3)
                            .border_1()
                            .border_color(p.border_subtle)
                    })
                    .when(!p.wagecage, |el| {
                        el.rounded(px(6.0)).bg(p.bg_surface2)
                    })
                    .child(text_mono(
                        p,
                        &s.composer.speed,
                        9.5,
                        p.text_muted,
                        FontWeight::NORMAL,
                    )),
            )
            .child(
                h_flex()
                    .gap(px(4.0))
                    .items_center()
                    .child(text_label(
                        p,
                        &s.composer.model,
                        11.5,
                        10.0,
                        p.text_secondary,
                        FontWeight::MEDIUM,
                    ))
                    .child(ic(IconName::ChevronDown, 10.0, p.text_faint)),
            )
            .child(
                div()
                    .id("composer-send")
                    .size(px(28.0))
                    .flex()
                    .items_center()
                    .justify_center()
                    .bg(p.accent)
                    .when(p.wagecage, |el| {
                        el.rounded(px(0.0))
                            .border_2()
                            .border_color(p.border)
                            .shadow(p.small_shadow())
                    })
                    .when(!p.wagecage, |el| el.rounded(px(999.0)))
                    .hover(move |style| style.bg(send_hover))
                    .child(ic(IconName::ArrowUp, 15.0, p.on_accent)),
            )
    }
}

// ---------------------------------------------------------------------------
// Inspector
// ---------------------------------------------------------------------------

impl MockupApp {
    fn inspector(&self, cx: &mut Context<Self>) -> impl IntoElement + 'static {
        let p = &self.palette;
        v_flex()
            .w(px(390.0))
            .h_full()
            .flex_shrink_0()
            .items_start()
            .bg(p.bg_sidebar)
            .when(p.wagecage, |el| el.border_l_2().border_color(p.border))
            .when(!p.wagecage, |el| el.border_l_1().border_color(p.border_subtle))
            .child(self.inspector_tabs(p, cx))
            .child(self.inspector_body(p))
    }

    fn inspector_tabs(&self, p: &Palette, cx: &mut Context<Self>) -> impl IntoElement + 'static {
        let tabs: Vec<Tab> = self
            .scene
            .inspector
            .tabs
            .iter()
            .enumerate()
            .map(|(index, tab)| {
                let icon = match index {
                    0 => Some(IconName::ListTodo),
                    1 => Some(IconName::FileText),
                    2 => Some(IconName::Brain),
                    3 => Some(IconName::Database),
                    _ => None,
                };
                let mut element = Tab::new().label(tab.label.clone());
                // `Tab::icon` switches the component to icon-only mode, so a
                // labelled tab takes its leading icon through `prefix`.
                if let Some(icon) = icon {
                    element = element.prefix(ic(icon, 13.0, p.text_muted));
                }
                element
            })
            .collect();
        let bar = TabBar::new("inspector-tabs")
            .max_width(px(84.0))
            .selected_index(self.inspector_tab)
            .children(tabs)
            .when(p.wagecage, |bar| bar.outline())
            .when(!p.wagecage, |bar| bar.underline())
            .on_click(cx.listener(|this, index: &usize, _window, cx| {
                this.inspector_tab = *index;
                cx.notify();
            }));
        h_flex()
            .h(px(42.0))
            .w_full()
            .flex_shrink_0()
            .px(px(8.0))
            .gap(px(2.0))
            .items_center()
            .when(p.wagecage, |el| el.border_b_2().border_color(p.border))
            .when(!p.wagecage, |el| el.border_b_1().border_color(p.border_subtle))
            .child(div().flex_1().min_w_0().overflow_hidden().child(bar))
            .child(icon_button(
                "tab-add",
                IconName::Plus,
                p.text_muted,
                p.bg_hover,
                24.0,
                p.r(5.0),
            ))
            .child(icon_button(
                "panel-right",
                IconName::PanelRight,
                p.text_muted,
                p.bg_hover,
                24.0,
                p.r(5.0),
            ))
    }

    fn inspector_body(&self, p: &Palette) -> impl IntoElement + 'static {
        let s = &self.scene;
        v_flex()
            .w_full()
            .flex_1()
            .min_h_0()
            .items_start()
            .child(
                h_flex()
                    .w_full()
                    .px(px(14.0))
                    .pt(px(10.0))
                    .items_center()
                    .child(
                        text_label(
                            p,
                            &s.inspector.title,
                            12.5,
                            11.5,
                            p.text_secondary,
                            FontWeight::MEDIUM,
                        )
                        .flex_1()
                        .min_w_0()
                        .truncate(),
                    ),
            )
            .child(
                h_flex()
                    .w_full()
                    .px(px(14.0))
                    .pt(px(8.0))
                    .gap(px(6.0))
                    .items_center()
                    .child(ic(IconName::ListTree, 12.0, p.text_faint))
                    .child(
                        text_caps(
                            p,
                            &s.inspector.meta,
                            10.5,
                            9.0,
                            p.text_muted,
                            FontWeight::NORMAL,
                        )
                        .flex_1()
                        .min_w_0()
                        .truncate(),
                    )
                    .child(text_caps(
                        p,
                        &s.inspector.subagents,
                        10.5,
                        9.0,
                        p.text_muted,
                        FontWeight::NORMAL,
                    )),
            )
            .child(self.filter_chips(p))
            .child(div().px(px(14.0)).pt(px(9.0)).child(text_caps(
                p,
                &s.inspector.empty,
                11.5,
                9.5,
                p.text_muted,
                FontWeight::NORMAL,
            )))
            .child(self.new_task_button(p))
            .child(
                div()
                    .w_full()
                    .mt(px(10.0))
                    .when(p.wagecage, |el| el.border_t_2().border_color(p.border))
                    .when(!p.wagecage, |el| {
                        el.border_t_1().border_color(p.border_subtle)
                    }),
            )
            .child(self.agent_tree(p))
    }

    fn filter_chips(&self, p: &Palette) -> impl IntoElement + 'static {
        let s = &self.scene;
        h_flex()
            .w_full()
            .px(px(14.0))
            .pt(px(10.0))
            .flex_wrap()
            .gap(px(5.0))
            .children(
                std::iter::once("All".to_string())
                    .chain(s.inspector.filters.iter().cloned())
                    .enumerate()
                    .map(|(index, label)| self.chip(p, &label, index == 0)),
            )
    }

    fn chip(&self, p: &Palette, label: &str, active: bool) -> Tag {
        let bg = if active {
            p.chip_active_bg()
        } else if p.wagecage {
            p.bg_surface3
        } else {
            p.bg_surface2
        };
        let fg = if active {
            p.chip_active_fg()
        } else {
            p.text_muted
        };
        let border = if active {
            p.chip_active_border()
        } else {
            p.border_subtle
        };
        let mut tag = Tag::custom(bg, fg, border)
            .px(px(if p.wagecage { 6.0 } else { 8.0 }))
            .py(px(2.5))
            .text_size(px(if p.wagecage { 9.0 } else { 10.0 }))
            .font_family(if p.wagecage {
                p.mono.clone()
            } else {
                p.sans.clone()
            })
            .font_weight(FontWeight::MEDIUM)
            .child(label.to_string());
        if p.wagecage {
            tag = tag.border_2().border_color(border).rounded(px(0.0));
        } else {
            tag = tag.rounded(px(999.0));
        }
        if active {
            tag = tag.border_color(p.chip_active_border());
        }
        tag
    }

    fn new_task_button(&self, p: &Palette) -> impl IntoElement + 'static {
        let hover_bg = if p.wagecage {
            p.bg_active
        } else {
            p.bg_hover
        };
        let s = &self.scene;
        h_flex()
            .id("new-task")
            .self_start()
            .mx(px(14.0))
            .mt(px(9.0))
            .h(px(26.0))
            .px(px(9.0))
            .items_center()
            .rounded(p.r(6.0))
            .when(p.wagecage, |el| {
                el.bg(p.bg_surface2)
                    .border_2()
                    .border_color(p.border)
                    .shadow(p.small_shadow())
            })
            .when(!p.wagecage, |el| {
                el.border_1().border_color(p.border_subtle)
            })
            .hover(move |style| style.bg(hover_bg))
            .child(text_caps(
                p,
                &s.inspector.new_task,
                11.5,
                9.5,
                p.text_secondary,
                FontWeight::MEDIUM,
            ))
    }

    fn agent_tree(&self, p: &Palette) -> impl IntoElement + 'static {
        let preview = plain_preview(&self.scene.assistant.markdown, 112);
        v_flex()
            .flex_1()
            .w_full()
            .min_h_0()
            .items_center()
            .justify_center()
            .pb(px(30.0))
            .child(self.main_card(p, &preview))
            .child(
                v_flex()
                    .items_center()
                    .py(px(1.0))
                    .children((0..5).map(|_| {
                        div()
                            .w(px(if p.wagecage { 2.0 } else { 1.5 }))
                            .h(px(2.5))
                            .bg(p.border_strong)
                    })),
            )
            .child(self.waiting_block(p))
    }

    fn main_card(&self, p: &Palette, preview: &str) -> impl IntoElement + 'static {
        let a = &self.scene.inspector.main_agent;
        let glow = if p.wagecage {
            p.hard_shadow()
        } else {
            vec![BoxShadow {
                color: alpha(p.accent, 0.34),
                offset: point(px(0.0), px(0.0)),
                blur_radius: px(16.0),
                spread_radius: px(0.0),
                inset: false,
            }]
        };
        v_flex()
            .w(px(238.0))
            .bg(p.bg_surface2)
            .rounded(p.r(p.radii.md))
            .when(p.wagecage, |el| {
                el.rounded(px(0.0))
                    .border_2()
                    .border_color(p.border)
            })
            .when(!p.wagecage, |el| {
                el.border_1().border_color(alpha(p.accent, 0.8))
            })
            .shadow(glow)
            .child(
                v_flex()
                    .px(px(11.0))
                    .pt(px(9.0))
                    .pb(px(8.0))
                    .gap(px(2.0))
                    .child(text_caps(
                        p,
                        &a.role,
                        10.5,
                        9.0,
                        p.text_muted,
                        FontWeight::MEDIUM,
                    ))
                    .child(
                        text_label(p, &a.title, 12.5, 11.5, p.text, FontWeight::SEMIBOLD)
                            .w_full()
                            .min_w_0()
                            .truncate(),
                    )
                    .child(
                        text_mono(p, &a.subtitle, 10.0, p.text_muted, FontWeight::NORMAL)
                            .w_full()
                            .min_w_0()
                            .truncate(),
                    )
                    .child(
                        div().pt(px(5.0)).child(
                            text_sans(p, preview, 10.5, p.text_muted, FontWeight::NORMAL)
                                .line_height(relative(1.45))
                                .w_full(),
                        ),
                    ),
            )
            .child(
                h_flex()
                    .w_full()
                    .px(px(11.0))
                    .py(px(6.0))
                    .gap(px(5.0))
                    .items_center()
                    .when(p.wagecage, |el| el.border_t_2().border_color(p.border))
                    .when(!p.wagecage, |el| {
                        el.border_t_1().border_color(p.border_subtle)
                    })
                    .child(dot(p.success, 6.0, px(999.0)))
                    .child(
                        text_caps(
                            p,
                            &a.state,
                            11.0,
                            9.5,
                            p.text_secondary,
                            FontWeight::MEDIUM,
                        )
                        .flex_1(),
                    )
                    .child(ic(IconName::CirclePlay, 12.0, p.text_faint)),
            )
    }

    fn waiting_block(&self, p: &Palette) -> impl IntoElement + 'static {
        let w = &self.scene.inspector.waiting;
        let expand = &self.scene.inspector.expand;
        let hover_bg = p.bg_hover;
        v_flex()
            .w(px(238.0))
            .bg(if p.wagecage {
                p.bg_surface2
            } else {
                p.bg_surface
            })
            .rounded(p.r(p.radii.md))
            .when(p.wagecage, |el| {
                el.rounded(px(0.0))
                    .border_2()
                    .border_color(p.border)
                    .shadow(p.hard_shadow())
            })
            .when(!p.wagecage, |el| {
                el.border_1().border_color(p.border_subtle)
            })
            .child(
                h_flex()
                    .w_full()
                    .px(px(11.0))
                    .pt(px(8.0))
                    .pb(px(8.0))
                    .gap(px(6.0))
                    .items_start()
                    .child(div().pt(px(3.0)).child(ic(IconName::CircleDashed, 11.0, p.text_muted)))
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w_0()
                            .child(text_caps(
                                p,
                                &w.count,
                                10.0,
                                9.0,
                                p.text_muted,
                                FontWeight::MEDIUM,
                            ))
                            .child(
                                text_label(
                                    p,
                                    &w.title,
                                    11.5,
                                    10.5,
                                    p.text_secondary,
                                    FontWeight::MEDIUM,
                                )
                                .w_full()
                                .min_w_0()
                                .truncate(),
                            ),
                    ),
            )
            .child(
                h_flex()
                    .id("tree-expand")
                    .w_full()
                    .px(px(11.0))
                    .py(px(6.0))
                    .gap(px(5.0))
                    .items_center()
                    .when(p.wagecage, |el| el.border_t_2().border_color(p.border))
                    .when(!p.wagecage, |el| {
                        el.border_t_1().border_color(p.border_subtle)
                    })
                    .hover(move |style| style.bg(hover_bg))
                    .child(ic(IconName::ListTree, 12.0, p.text_muted))
                    .child(
                        text_caps(
                            p,
                            expand,
                            11.0,
                            9.5,
                            p.text_secondary,
                            FontWeight::MEDIUM,
                        )
                        .flex_1(),
                    )
                    .child(ic(IconName::ChevronDown, 11.0, p.text_faint)),
            )
    }
}

// ---------------------------------------------------------------------------
// Interactive / benchmark helpers
// ---------------------------------------------------------------------------

impl MockupApp {
    /// Advance the animated indicator and schedule a repaint. Used by the
    /// headless benchmark loop so every measured frame changes the scene and
    /// no renderer can reuse a cached frame.
    pub fn advance_frame(&mut self, cx: &mut Context<Self>) {
        self.frame = self.frame.wrapping_add(1);
        cx.notify();
    }

    /// Show the animated live indicator (used by the headless benchmark so
    /// every frame paints a different image).
    pub fn enable_live(&mut self, cx: &mut Context<Self>) {
        self.live = true;
        cx.notify();
    }

    /// After `after`, switch from DSH Dark to WAGECAGE.WTF Dark through the same
    /// `set_theme` path used by the `T` key and the theme button. This exists so
    /// the idle-memory protocol can sample RSS before and after a real runtime
    /// theme switch reproducibly from the command line.
    pub fn schedule_auto_cycle(&mut self, after: std::time::Duration, cx: &mut Context<Self>) {
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(after).await;
            let _ = this.update(cx, |this, cx| {
                this.set_theme(ThemeKind::WagecageDark, cx);
            });
        })
        .detach();
    }
}
