//! egui/eframe 0.38 mockup of the shared Harutal / DeepSeek Harness (DSH) scene.
//!
//! Modes:
//!   egui-mockup [--theme dsh|wagecage-dark|wagecage-light] [--animate]   native 1600x1000 window (eframe)
//!   egui-mockup --screenshot <theme> --out <png>                         deterministic offscreen 1600x1000 PNG
//!   egui-mockup --screenshot-all <dir>                                   dsh-dark.png + wagecage-dark.png + wagecage-light.png
//!   egui-mockup --bench [--theme dsh] [--warmup 30] [--frames 240]       release render benchmark, prints JSON
//!             [--bench-backend hardware|software] [--out <json>]

#![allow(dead_code)]

mod app;
mod center;
mod inspector;
mod offscreen;
mod scene;
mod sidebar;
mod table;
mod theme;
mod widgets;

use std::path::PathBuf;
use std::time::Instant;

use app::AppState;
use scene::Scene;

const HELP: &str = "\
egui-mockup — native egui/eframe 0.38 mockup of the Harutal/DSH scene (1600x1000)

USAGE:
  egui-mockup [--theme <theme>] [--animate]
      Open the native 1600x1000 eframe window. Press T (or click the theme control in
      the top bar) to cycle DSH Dark -> WAGECAGE Dark -> WAGECAGE Light. Clicking the
      composer focuses the text input; typing works (nothing is sent).

  egui-mockup --screenshot <theme> --out <file.png>
      Deterministic offscreen 1600x1000 render via egui_kittest + wgpu to PNG.

  egui-mockup --screenshot-all <dir>
      Write dsh-dark.png, wagecage-dark.png and wagecage-light.png into <dir>.

  egui-mockup --bench [--theme <theme>] [--warmup 30] [--frames 240]
              [--bench-backend hardware|software] [--out <file.json>]
      Offscreen wgpu benchmark of the full scene (no vsync/present). Prints a JSON
      report (raw per-frame ms + summary) to stdout and, with --out, to a file.

OPTIONS:
  --theme <t>        dsh (default) | wagecage-dark | wagecage-light
  --size <W>x<H>     initial native window size in logical pixels (default 1600x1000;
                     the window is resizable down to 720x480 and lays out responsively)
  --animate          keep animated status dots pulsing in the native window
                     (bench and screenshots control animation themselves)
  --warmup <n>       bench warm-up frames (default 30)
  --frames <n>       bench measured frames (default 240)
  --bench-backend <b> hardware (default wgpu HighPerformance adapter; AMD RADV here)
                     | software (egui_kittest CPU-preferred adapter)
  --out <path>       output file for --screenshot / --bench / --onscreen-bench
  --onscreen-bench <frames>
                     open the native window, repaint continuously and record frame
                     intervals after 30 warm-up frames (vsync-paced). JSON to --out/stdout.
  --switch-after <s> --switch-to <theme>
                     measurement helper: switch theme in-process after <s> seconds
  -h, --help         show this help
  -V, --version      print version
";

struct OnscreenBench {
    warmup: u32,
    frames: u32,
    out: Option<PathBuf>,
}

struct NativeApp {
    state: AppState,
    /// Measurement helper: switch to this theme after `switch_after` seconds in-process.
    switch_to: Option<String>,
    switch_after: f32,
    start: Instant,
    switched: bool,
    /// Optional on-screen frame interval capture.
    onscreen: Option<OnscreenBench>,
    intervals_ms: Vec<f64>,
    last_frame: Option<Instant>,
    frames_seen: u32,
    done: bool,
}

impl NativeApp {
    fn finish_onscreen_bench(&mut self) {
        let Some(b) = &self.onscreen else { return };
        let mut sorted = self.intervals_ms.clone();
        sorted.sort_by(|a, c| a.partial_cmp(c).unwrap_or(std::cmp::Ordering::Equal));
        let n = sorted.len();
        let mean = if n == 0 {
            0.0
        } else {
            sorted.iter().sum::<f64>() / n as f64
        };
        let pct = |q: f64| -> f64 {
            if n == 0 {
                return 0.0;
            }
            let pos = q * (n as f64 - 1.0);
            let lo = pos.floor() as usize;
            let hi = pos.ceil() as usize;
            sorted[lo] + (sorted[hi] - sorted[lo]) * (pos - lo as f64)
        };
        let report = serde_json::json!({
            "mode": "on-screen eframe/eframe-wgpu window (1600x1000 logical @ Wayland scale 1.5, compositor frame callbacks); intervals measured between consecutive App::ui calls with continuous repaint",
            "includes_vsync": true,
            "vsync_note": "Hyprland Wayland frame callbacks throttle repaints to the compositor refresh; this is a paced FPS sample, not raw renderer throughput",
            "warmup_frames": b.warmup,
            "measured_frames": n,
            "mean_ms": mean,
            "p50_ms": pct(0.50),
            "p95_ms": pct(0.95),
            "min_ms": sorted.first().copied().unwrap_or(0.0),
            "max_ms": sorted.last().copied().unwrap_or(0.0),
            "implied_fps_mean": if mean > 0.0 { 1000.0 / mean } else { 0.0 },
            "implied_fps_p50": if pct(0.50) > 0.0 { 1000.0 / pct(0.50) } else { 0.0 },
            "intervals_ms": self.intervals_ms,
        });
        let text = serde_json::to_string_pretty(&report).unwrap_or_default();
        if let Some(out) = &b.out {
            if let Some(parent) = out.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            let _ = std::fs::write(out, &text);
            eprintln!("on-screen bench written to {}", out.display());
        } else {
            println!("{text}");
        }
        eprintln!(
            "on-screen bench: {} intervals, mean {:.3} ms, p50 {:.3} ms, p95 {:.3} ms, implied {:.1} fps (vsync-paced)",
            n, mean, pct(0.50), pct(0.95), if mean > 0.0 { 1000.0 / mean } else { 0.0 }
        );
    }
}

impl eframe::App for NativeApp {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let bench = self.onscreen.is_some();
        if bench {
            let now = Instant::now();
            if let Some(last) = self.last_frame {
                let warmup = self.onscreen.as_ref().map(|b| b.warmup).unwrap_or(30);
                if self.frames_seen > warmup {
                    self.intervals_ms.push((now - last).as_secs_f64() * 1000.0);
                }
            }
            self.last_frame = Some(now);
            self.frames_seen += 1;
        }

        // In-process theme switch used by the memory measurement script.
        if let Some(target) = self.switch_to.clone() {
            if !self.switched && self.start.elapsed().as_secs_f32() >= self.switch_after {
                self.state.set_theme(&target);
                self.switched = true;
                ui.ctx().request_repaint();
            }
        }

        self.state.draw(ui);

        if self.state.animate || bench {
            ui.ctx().request_repaint();
        }

        if let Some(b) = &self.onscreen {
            if self.frames_seen >= b.warmup + b.frames + 1 && !self.done {
                self.done = true;
                self.finish_onscreen_bench();
                ui.ctx().send_viewport_cmd(egui::ViewportCommand::Close);
            }
        }
    }
}

struct NativeLaunch {
    animate: bool,
    switch_to: Option<String>,
    switch_after: f32,
    onscreen: Option<(u32, Option<PathBuf>)>,
    /// Initial inner size in logical pixels (default 1600x1000).
    size: Option<(f32, f32)>,
}

fn run_native(scene: Scene, theme_id: &str, launch: NativeLaunch) -> eframe::Result {
    let animate = launch.animate || launch.onscreen.is_some();
    let state = AppState::new(scene, theme_id, animate);
    let (init_w, init_h) = launch.size.unwrap_or((scene::CANVAS_W, scene::CANVAS_H));
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("harutal — egui/eframe mockup")
            .with_app_id("harutal-egui-mockup")
            .with_inner_size([init_w, init_h])
            // Resizable down to 720x480: the layout flexes (see AppState::draw /
            // layout_regions), so the native window is not locked to 1600x1000.
            .with_min_inner_size([720.0, 480.0])
            .with_resizable(true),
        centered: true,
        ..Default::default()
    };
    eframe::run_native(
        "harutal egui mockup",
        options,
        Box::new(move |cc| {
            // Install fonts + theme before the first pass so the very first frame is right.
            theme::install_fonts(&cc.egui_ctx);
            let th = state.scene.theme(&state.theme_id).clone();
            theme::apply_theme(&cc.egui_ctx, &th);
            let mut state = state;
            state.fonts_installed = true;
            state.applied_theme = Some(state.theme_id.clone());
            let onscreen = launch.onscreen.map(|(frames, out)| OnscreenBench {
                warmup: 30,
                frames,
                out,
            });
            Ok(Box::new(NativeApp {
                state,
                switch_to: launch.switch_to,
                switch_after: launch.switch_after,
                start: Instant::now(),
                switched: false,
                onscreen,
                intervals_ms: Vec::new(),
                last_frame: None,
                frames_seen: 0,
                done: false,
            }))
        }),
    )
}

fn screenshot_file_name(theme_id: &str) -> &'static str {
    match theme_id {
        "wagecage-dark" => "wagecage-dark.png",
        "wagecage-light" => "wagecage-light.png",
        _ => "dsh-dark.png",
    }
}

fn main() {
    // Quiet logging unless RUST_LOG is set (wgpu/eframe can be noisy).
    let _ = env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("warn"))
        .try_init();

    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.iter().any(|a| a == "-h" || a == "--help") {
        print!("{HELP}");
        return;
    }
    if args.iter().any(|a| a == "-V" || a == "--version") {
        println!("egui-mockup {}", env!("CARGO_PKG_VERSION"));
        return;
    }

    let mut theme = "dsh".to_owned();
    let mut animate = false;
    let mut screenshot: Option<String> = None;
    let mut screenshot_all: Option<PathBuf> = None;
    let mut bench = false;
    let mut warmup: u32 = 30;
    let mut frames: u32 = 240;
    let mut backend = "hardware".to_owned();
    let mut out: Option<PathBuf> = None;
    let mut switch_to: Option<String> = None;
    let mut switch_after: f32 = 2.5;
    let mut onscreen_bench: Option<u32> = None;
    let mut size: Option<(f32, f32)> = None;

    let mut i = 0;
    while i < args.len() {
        let a = args[i].as_str();
        let mut next = |name: &str| -> String {
            i += 1;
            if i >= args.len() {
                eprintln!("error: {name} needs a value\n\n{HELP}");
                std::process::exit(2);
            }
            args[i].clone()
        };
        match a {
            "--theme" => theme = next("--theme"),
            "--animate" => animate = true,
            "--screenshot" => screenshot = Some(next("--screenshot")),
            "--screenshot-all" => screenshot_all = Some(PathBuf::from(next("--screenshot-all"))),
            "--bench" => bench = true,
            "--warmup" => {
                warmup = next("--warmup").parse().unwrap_or_else(|_| {
                    eprintln!("error: --warmup must be a positive integer");
                    std::process::exit(2);
                })
            }
            "--frames" => {
                frames = next("--frames").parse().unwrap_or_else(|_| {
                    eprintln!("error: --frames must be a positive integer");
                    std::process::exit(2);
                })
            }
            "--bench-backend" => backend = next("--bench-backend"),
            "--size" => {
                let v = next("--size");
                let parsed = v
                    .split_once('x')
                    .or_else(|| v.split_once('X'))
                    .and_then(|(w, h)| Some((w.parse::<f32>().ok()?, h.parse::<f32>().ok()?)))
                    .filter(|(w, h)| *w >= 400.0 && *h >= 300.0);
                match parsed {
                    Some(dim) => size = Some(dim),
                    None => {
                        eprintln!("error: --size must look like 1100x700 (WxH logical pixels)");
                        std::process::exit(2);
                    }
                }
            }
            "--switch-to" => switch_to = Some(next("--switch-to")),
            "--switch-after" => {
                switch_after = next("--switch-after").parse().unwrap_or_else(|_| {
                    eprintln!("error: --switch-after must be a number of seconds");
                    std::process::exit(2);
                })
            }
            "--onscreen-bench" => {
                onscreen_bench = Some(next("--onscreen-bench").parse().unwrap_or_else(|_| {
                    eprintln!("error: --onscreen-bench must be a frame count");
                    std::process::exit(2);
                }))
            }
            "--out" => out = Some(PathBuf::from(next("--out"))),
            other => {
                eprintln!("error: unknown argument '{other}'\n\n{HELP}");
                std::process::exit(2);
            }
        }
        i += 1;
    }

    let scene = Scene::load();

    if let Some(dir) = screenshot_all {
        for id in Scene::THEME_CYCLE {
            let path = dir.join(screenshot_file_name(id));
            match offscreen::run_screenshot(scene.clone(), id, &path) {
                Ok(()) => println!("wrote {} (1600x1000, theme {id})", path.display()),
                Err(e) => {
                    eprintln!("screenshot failed for {id}: {e}");
                    std::process::exit(1);
                }
            }
        }
        return;
    }

    if let Some(theme_key) = screenshot {
        let Some(resolved) = scene.resolve_theme_id(&theme_key) else {
            eprintln!("error: unknown theme '{theme_key}' (expected dsh, wagecage-dark or wagecage-light)");
            std::process::exit(2);
        };
        let path = out.unwrap_or_else(|| PathBuf::from(format!("{resolved}.png")));
        match offscreen::run_screenshot(scene, &resolved, &path) {
            Ok(()) => println!("wrote {} (1600x1000, theme {resolved})", path.display()),
            Err(e) => {
                eprintln!("screenshot failed: {e}");
                std::process::exit(1);
            }
        }
        return;
    }

    if bench {
        let Some(resolved) = scene.resolve_theme_id(&theme) else {
            eprintln!(
                "error: unknown theme '{theme}' (expected dsh, wagecage-dark or wagecage-light)"
            );
            std::process::exit(2);
        };
        if warmup == 0 || frames == 0 {
            eprintln!("error: --warmup and --frames must be > 0");
            std::process::exit(2);
        }
        let cfg = offscreen::BenchConfig {
            theme_id: resolved,
            warmup,
            frames,
            backend,
            out,
        };
        match offscreen::run_bench(scene, &cfg) {
            Ok(report) => {
                let json = serde_json::to_string_pretty(&report).expect("bench report serializes");
                println!("{json}");
            }
            Err(e) => {
                eprintln!("bench failed: {e}");
                std::process::exit(1);
            }
        }
        return;
    }

    // Native window mode.
    let launch = NativeLaunch {
        animate,
        switch_to,
        switch_after,
        onscreen: onscreen_bench.map(|n| (n, out.clone())),
        size,
    };
    if let Err(e) = run_native(scene, &theme, launch) {
        eprintln!("failed to start native eframe window: {e}");
        std::process::exit(1);
    }
}

#[cfg(test)]
mod tests {
    use crate::app::AppState;
    use crate::scene::Scene;
    use egui_kittest::Harness;

    fn key_t() -> egui::Event {
        egui::Event::Key {
            key: egui::Key::T,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        }
    }

    /// Headless egui_kittest pass (CPU layout only, no GPU needed): the full scene
    /// lays out without panicking for every theme and the T shortcut cycles themes.
    #[test]
    fn kittest_draws_all_themes_and_t_cycles() {
        let scene = Scene::load();
        let state = AppState::new(scene, "dsh", false);
        let mut harness = Harness::builder()
            .with_size(egui::vec2(1600.0, 1000.0))
            .with_pixels_per_point(1.0)
            .build_ui_state(
                |ui, state: &mut AppState| {
                    state.draw(ui);
                },
                state,
            );
        harness.run();
        assert_eq!(harness.state().theme_id, "dsh");

        for expected in ["wagecage-dark", "wagecage-light", "dsh"] {
            harness.input_mut().events.push(key_t());
            harness.step();
            harness.run();
            assert_eq!(
                harness.state().theme_id,
                expected,
                "T must cycle DSH Dark -> WAGE Dark -> WAGE Light"
            );
        }
    }

    /// The composer is a real egui TextEdit: click it, type, and the state receives the text.
    #[test]
    fn kittest_composer_accepts_typing() {
        let scene = Scene::load();
        let state = AppState::new(scene, "dsh", false);
        let mut harness = Harness::builder()
            .with_size(egui::vec2(1600.0, 1000.0))
            .with_pixels_per_point(1.0)
            .build_ui_state(
                |ui, state: &mut AppState| {
                    state.draw(ui);
                },
                state,
            );
        harness.run();

        // Center of the composer text area: column x 255..1210, card 760 wide at y
        // 1000-16-116 = 868, text area starts +18/+13.
        let click_pos = egui::pos2(520.0, 898.0);
        let input = harness.input_mut();
        input.events.push(egui::Event::PointerMoved(click_pos));
        input.events.push(egui::Event::PointerButton {
            pos: click_pos,
            button: egui::PointerButton::Primary,
            pressed: true,
            modifiers: egui::Modifiers::NONE,
        });
        input.events.push(egui::Event::PointerButton {
            pos: click_pos,
            button: egui::PointerButton::Primary,
            pressed: false,
            modifiers: egui::Modifiers::NONE,
        });
        harness.step();
        harness.run();
        harness
            .input_mut()
            .events
            .push(egui::Event::Text("Hello ADR".to_owned()));
        harness.step();
        harness.run();
        assert_eq!(harness.state().composer_text, "Hello ADR");
        // Typing "t" while the composer is focused must insert text, not switch themes.
        harness
            .input_mut()
            .events
            .push(egui::Event::Text("t".to_owned()));
        harness.step();
        harness.run();
        assert_eq!(harness.state().theme_id, "dsh");
        assert_eq!(harness.state().composer_text, "Hello ADRt");
    }
}
