//! Harutal GUI framework mockup built with GPUI 0.3 + gpui-component 1.1.
//!
//! Modes:
//!   gpui-mockup [--theme dsh|wagecage-dark|wagecage-light]   native window
//!   gpui-mockup --screenshot <png> [--theme ...]             deterministic offscreen render
//!   gpui-mockup --bench [--bench-out <json>]                 offscreen render benchmark
//!   gpui-mockup --bench-window                               on-screen (vsync) benchmark

mod fonts;
mod scene;
mod theme;
mod ui;

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use gpui::prelude::*;
use gpui::*;
use gpui_component::Root;

use scene::Scene;
use theme::{Palette, ThemeKind};
use ui::{MockupApp, stats_json};

#[derive(Clone, Copy, PartialEq)]
enum Mode {
    Window,
    WindowBench,
    Screenshot,
    Bench,
}

struct Cli {
    theme: ThemeKind,
    mode: Mode,
    screenshot_path: String,
    bench_out: Option<String>,
    warmup: usize,
    frames: usize,
    auto_theme_cycle_ms: Option<u64>,
}

fn print_help() {
    println!(
        "gpui-mockup — Harutal GUI mockup (GPUI 0.3 + gpui-component 1.1)\n\n\
USAGE:\n \
  gpui-mockup [--theme dsh|wagecage-dark|wagecage-light]\n      Open the native 1600x1000 window. Press T or click the top-bar theme\n      control to cycle themes.\n  gpui-mockup --screenshot <path> [--theme ...]\n      Render one frame offscreen (HeadlessAppContext + WgpuHeadlessRenderer)\n      at 1600x1000 and write a PNG.\n  gpui-mockup --bench [--bench-out <path>] [--warmup 30] [--frames 240]\n      Offscreen full-scene redraw benchmark; prints JSON to stdout.\n  gpui-mockup --bench-window [--bench-out <path>] [--warmup 30] [--frames 240]\n      On-screen benchmark driven by request_animation_frame (includes vsync).\n  gpui-mockup --theme dsh --auto-theme-cycle-ms 3000\n      Native window that switches to WAGECAGE Dark after 3 s (used for the\n      idle-memory before/after-theme-switch protocol).\n\nOPTIONS:\n  --theme <key>              dsh (default), wagecage-dark, wagecage-light\n  --bench-out <path>         Also write the benchmark JSON to this file\n  --warmup <n>               Warm-up frames (default 30)\n  --frames <n>               Measured frames (default 240)\n  --bench-frames <n>         Alias for --frames\n"
    );
}

fn parse_cli() -> Cli {
    let mut cli = Cli {
        theme: ThemeKind::Dsh,
        mode: Mode::Window,
        screenshot_path: String::new(),
        bench_out: None,
        warmup: 30,
        frames: 240,
        auto_theme_cycle_ms: None,
    };
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--theme" => {
                let value = args.next().unwrap_or_default();
                cli.theme = ThemeKind::from_arg(&value).unwrap_or_else(|| {
                    eprintln!("unknown theme `{value}` (expected dsh | wagecage-dark | wagecage-light)");
                    std::process::exit(2);
                });
            }
            "--screenshot" => {
                cli.mode = Mode::Screenshot;
                cli.screenshot_path = args.next().unwrap_or_else(|| {
                    eprintln!("--screenshot requires an output path");
                    std::process::exit(2);
                });
            }
            "--bench" => cli.mode = Mode::Bench,
            "--bench-window" => cli.mode = Mode::WindowBench,
            "--bench-out" => cli.bench_out = args.next(),
            "--warmup" => {
                cli.warmup = args.next().and_then(|v| v.parse().ok()).unwrap_or(30);
            }
            "--frames" | "--bench-frames" => {
                cli.frames = args.next().and_then(|v| v.parse().ok()).unwrap_or(240);
            }
            "--auto-theme-cycle-ms" => {
                cli.auto_theme_cycle_ms = args.next().and_then(|v| v.parse().ok());
            }
            "--help" | "-h" => {
                print_help();
                std::process::exit(0);
            }
            other if other.starts_with("--theme=") => {
                let value = &other["--theme=".len()..];
                cli.theme = ThemeKind::from_arg(value).unwrap_or_else(|| {
                    eprintln!("unknown theme `{value}`");
                    std::process::exit(2);
                });
            }
            other => {
                eprintln!("unknown argument `{other}` (try --help)");
                std::process::exit(2);
            }
        }
    }
    cli
}

fn init_headless(theme: ThemeKind) -> (HeadlessAppContext, Scene) {
    let platform = gpui_platform::current_platform(true);
    let text_system = platform.text_system();
    let mut cx = HeadlessAppContext::with_platform(
        text_system,
        Arc::new(gpui_kit_assets::AllAssets),
        || gpui_platform::current_headless_renderer(),
    );
    let scene = Scene::load();
    let scene_for_init = scene.clone();
    cx.update(move |app| {
        fonts::load(app);
        gpui_component::init(app);
        let palette = Palette::from_scene(&scene_for_init, theme);
        palette.apply(app);
    });
    (cx, scene)
}

/// Open a 1600x1000 offscreen window on the headless context and force a
/// scale factor of 1.0 so the rendered image is exactly 1600x1000 physical
/// pixels (the headless platform otherwise reports a 2.0 scale).
fn open_headless_window(
    cx: &mut HeadlessAppContext,
    scene: &Scene,
    theme: ThemeKind,
    window_bench: Option<(usize, usize)>,
) -> anyhow::Result<(AnyWindowHandle, Entity<MockupApp>)> {
    let slot: Rc<RefCell<Option<Entity<MockupApp>>>> = Rc::new(RefCell::new(None));
    let slot_for_build = slot.clone();
    let scene_for_window = scene.clone();
    let root = cx.open_window(size(px(1600.0), px(1000.0)), move |window, cx| {
        let view = cx.new(|cx| {
            MockupApp::new(window, cx, scene_for_window, theme, window_bench)
        });
        *slot_for_build.borrow_mut() = Some(view.clone());
        cx.new(|cx| Root::new(view, window, cx))
    })?;
    let any: AnyWindowHandle = root.into();
    cx.simulate_window_scale_factor_change(any, 1.0);
    let view = slot
        .borrow_mut()
        .take()
        .expect("build closure created the view");
    Ok((any, view))
}

fn draw_frame(cx: &mut HeadlessAppContext, window: AnyWindowHandle) -> anyhow::Result<()> {
    cx.update_window(window, |_, window, cx| {
        window.refresh();
        let _ = window.draw(cx).clear(cx);
    })?;
    Ok(())
}

fn run_screenshot(cli: &Cli) -> anyhow::Result<()> {
    let (mut cx, scene) = init_headless(cli.theme);
    let (window, _view) = open_headless_window(&mut cx, &scene, cli.theme, None)?;
    cx.run_until_parked();
    draw_frame(&mut cx, window)?;
    let image = cx.capture_screenshot(window)?;
    anyhow::ensure!(
        image.width() == 1600 && image.height() == 1000,
        "unexpected capture size {}x{}",
        image.width(),
        image.height()
    );
    image
        .save(&cli.screenshot_path)
        .map_err(|error| anyhow::anyhow!("failed to save {}: {error}", cli.screenshot_path))?;
    eprintln!(
        "wrote {} ({}x{}) theme={}",
        cli.screenshot_path,
        image.width(),
        image.height(),
        cli.theme.key()
    );
    Ok(())
}

fn run_bench_offscreen(cli: &Cli) -> anyhow::Result<()> {
    let (mut cx, scene) = init_headless(cli.theme);
    let (window, view) = open_headless_window(&mut cx, &scene, cli.theme, None)?;
    // The benchmark animates a live indicator so every frame paints a
    // different image; the screenshot mode leaves it off for a static frame.
    cx.update(|app| view.update(app, |view, cx| view.enable_live(cx)));
    cx.run_until_parked();

    // Warm-up: full redraw of a scene that changes every frame.
    for _ in 0..cli.warmup {
        cx.update(|app| view.update(app, |view, cx| view.advance_frame(cx)));
        draw_frame(&mut cx, window)?;
    }

    use std::collections::HashSet;
    use std::hash::{Hash, Hasher};
    let mut submit_ms = Vec::with_capacity(cli.frames);
    let mut gpu_readback_ms = Vec::with_capacity(cli.frames);
    let mut total_ms = Vec::with_capacity(cli.frames);
    let mut frame_hashes: HashSet<u64> = HashSet::new();
    let mut last_hash: Option<u64> = None;
    let mut visually_changed_frames = 0usize;
    for _ in 0..cli.frames {
        cx.update(|app| view.update(app, |view, cx| view.advance_frame(cx)));
        let started = Instant::now();
        draw_frame(&mut cx, window)?;
        let submit = started.elapsed().as_secs_f64() * 1000.0;
        let started_gpu = Instant::now();
        let image = cx.capture_screenshot(window)?;
        let readback = started_gpu.elapsed().as_secs_f64() * 1000.0;
        // Hash the read-back frame (after timing) so the report proves the
        // scene really changed between frames and nothing reused a stale frame.
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        image.as_raw().hash(&mut hasher);
        let frame_hash = hasher.finish();
        if last_hash != Some(frame_hash) {
            visually_changed_frames += 1;
        }
        last_hash = Some(frame_hash);
        frame_hashes.insert(frame_hash);
        submit_ms.push(submit);
        gpu_readback_ms.push(readback);
        total_ms.push(submit + readback);
    }

    let report = serde_json::json!({
        "mode": "offscreen",
        "framework": "gpui 0.3.0 + gpui-component 1.1.0 + gpui_platform 0.3.0 (gpui_renderer_wgpu)",
        "renderer": "GPUI HeadlessAppContext + gpui_platform::current_headless_renderer (WgpuHeadlessRenderer, wgpu/Vulkan), no window",
        "theme": cli.theme.key(),
        "window": { "width": 1600, "height": 1000, "scale_factor": 1.0 },
        "warmup_frames": cli.warmup,
        "measured_frames": cli.frames,
        "unique_readback_frame_hashes": frame_hashes.len(),
        "visually_changed_frames": visually_changed_frames,
        "vsync_included": false,
        "present_included": false,
        "method": "Each frame: increment an animated indicator on the view, window.refresh() + window.draw() (layout, paint, encode, submit), then window.render_to_image() to wait for the GPU and read back the 1600x1000 target. submit_ms covers the draw call only; gpu_readback_ms covers GPU completion + texture readback; total_ms is their sum. No vsync, no presentation, headless wgpu target.",
        "submit_stats": stats_json(&submit_ms),
        "gpu_readback_stats": stats_json(&gpu_readback_ms),
        "total_stats": stats_json(&total_ms),
        "submit_ms": submit_ms,
        "gpu_readback_ms": gpu_readback_ms,
        "total_ms": total_ms,
    });
    let text = serde_json::to_string_pretty(&report)?;
    println!("{text}");
    if let Some(path) = &cli.bench_out {
        std::fs::write(path, &text)?;
        eprintln!("wrote benchmark JSON to {path}");
    }
    Ok(())
}

fn run_window(cli: &Cli) {
    let scene = Scene::load();
    let theme = cli.theme;
    let auto_theme_cycle_ms = cli.auto_theme_cycle_ms;
    let window_bench = (cli.mode == Mode::WindowBench).then_some((cli.warmup, cli.frames));
    if let Some(path) = &cli.bench_out {
        // Read by MockupApp's on-screen benchmark when it prints its report.
        unsafe { std::env::set_var("GPUI_BENCH_OUT", path) };
    }
    let app = gpui_platform::application().with_assets(gpui_kit_assets::AllAssets);
    app.run(move |cx| {
        fonts::load(cx);
        gpui_component::init(cx);
        let palette = Palette::from_scene(&scene, theme);
        palette.apply(cx);

        let options = WindowOptions {
            titlebar: Some(TitlebarOptions {
                title: Some("Harutal — GPUI mockup".into()),
                ..Default::default()
            }),
            app_id: Some("harutal-gpui-mockup".into()),
            window_bounds: Some(WindowBounds::Windowed(Bounds::new(
                point(px(0.0), px(0.0)),
                size(px(1600.0), px(1000.0)),
            ))),
            window_min_size: Some(size(px(1100.0), px(700.0))),
            ..Default::default()
        };
        let opened = cx.open_window(options, move |window, cx| {
            let view = cx.new(|cx| {
                let mut app = MockupApp::new(window, cx, scene, theme, window_bench);
                if let Some(ms) = auto_theme_cycle_ms {
                    app.schedule_auto_cycle(Duration::from_millis(ms), cx);
                }
                app
            });
            cx.new(|cx| Root::new(view, window, cx))
        });
        // Keep the window-opening task alive; it resolves once the window is
        // created and the app continues running its event loop.
        opened.detach();
    });
}

fn main() {
    let cli = parse_cli();
    let result = match cli.mode {
        Mode::Screenshot => run_screenshot(&cli),
        Mode::Bench => run_bench_offscreen(&cli),
        Mode::Window | Mode::WindowBench => {
            run_window(&cli);
            Ok(())
        }
    };
    if let Err(error) = result {
        eprintln!("error: {error:#}");
        std::process::exit(1);
    }
}
