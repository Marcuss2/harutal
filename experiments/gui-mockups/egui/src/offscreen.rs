//! Offscreen rendering paths:
//!  - deterministic 1600x1000 PNG screenshots via egui_kittest + wgpu (software-friendly)
//!  - release benchmark (30 warm-up + 240 measured frames) rendering the full scene
//!    into an offscreen wgpu texture and waiting for completion each frame.
//!
//! The benchmark intentionally excludes vsync and swapchain present so it measures
//! raw egui + wgpu throughput. It is not an on-screen FPS measurement.

use std::path::Path;
use std::time::Instant;

use egui_kittest::Harness;
use serde::Serialize;

use crate::app::AppState;
use crate::scene::Scene;

const W: u32 = 1600;
const H: u32 = 1000;

// ---------------------------------------------------------------------------
// Screenshots (egui_kittest + wgpu offscreen renderer)
// ---------------------------------------------------------------------------

/// Render the scene for the given theme at exactly 1600x1000 with the egui_kittest
/// offscreen wgpu renderer and save it as a PNG.
pub fn run_screenshot(scene: Scene, theme_id: &str, out: &Path) -> Result<(), String> {
    let theme_id = scene
        .resolve_theme_id(theme_id)
        .ok_or_else(|| format!("unknown theme '{theme_id}'"))?;
    if let Some(parent) = out.parent() {
        std::fs::create_dir_all(parent).map_err(|e| format!("create {}: {e}", parent.display()))?;
    }

    let mut state = AppState::new(scene.clone(), &theme_id, false);
    // The harness runs one pass during build, so install fonts + theme in
    // with_context_setup (before the first pass) and mark the state as ready.
    state.fonts_installed = true;
    state.applied_theme = Some(state.theme_id.clone());
    let setup_scene = scene.clone();
    let setup_theme = theme_id.clone();

    let mut harness = Harness::builder()
        .with_size(egui::vec2(W as f32, H as f32))
        .with_pixels_per_point(1.0)
        .with_render_cursor(false)
        .with_step_dt(1.0 / 60.0)
        .with_context_setup(move |ctx| {
            crate::theme::install_fonts(ctx);
            let th = setup_scene.theme(&setup_theme).clone();
            crate::theme::apply_theme(ctx, &th);
        })
        .wgpu()
        .build_ui_state(
            |ui, state: &mut AppState| {
                state.draw(ui);
            },
            state,
        );

    harness.run();
    let image = harness.render()?;
    if image.width() != W || image.height() != H {
        return Err(format!(
            "rendered image is {}x{}, expected {W}x{H}",
            image.width(),
            image.height()
        ));
    }
    image
        .save(out)
        .map_err(|e| format!("save {}: {e}", out.display()))?;
    Ok(())
}

// ---------------------------------------------------------------------------
// Benchmark
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct BenchConfig {
    pub theme_id: String,
    pub warmup: u32,
    pub frames: u32,
    /// "hardware" (default wgpu adapter choice) or "software" (egui_kittest's CPU preference).
    pub backend: String,
    pub out: Option<std::path::PathBuf>,
}

#[derive(Debug, Clone, Serialize)]
pub struct Summary {
    pub mean_ms: f64,
    pub p50_ms: f64,
    pub p95_ms: f64,
    pub p99_ms: f64,
    pub min_ms: f64,
    pub max_ms: f64,
    pub stdev_ms: f64,
    pub implied_fps_mean: f64,
    pub implied_fps_p50: f64,
    pub implied_fps_p95: f64,
    pub ui_and_tessellate_mean_ms: f64,
    pub render_and_wait_mean_ms: f64,
}

#[derive(Debug, Clone, Serialize)]
pub struct BenchReport {
    pub tool: String,
    pub theme: String,
    pub canvas: [u32; 2],
    pub warmup_frames: u32,
    pub measured_frames: u32,
    pub mode: String,
    pub frame_definition: String,
    pub per_frame_work: String,
    pub includes_vsync: bool,
    pub includes_present: bool,
    pub includes_readback: bool,
    pub waits_for_gpu_each_frame: bool,
    pub renderer: String,
    pub adapter_name: String,
    pub backend: String,
    pub driver: String,
    pub adapter_device_type: String,
    pub target_format: String,
    pub summary: Summary,
    pub frames_ms: Vec<f64>,
}

fn percentile(sorted: &[f64], q: f64) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    let pos = q.clamp(0.0, 1.0) * (sorted.len() - 1) as f64;
    let lo = pos.floor() as usize;
    let hi = pos.ceil() as usize;
    if lo == hi {
        sorted[lo]
    } else {
        sorted[lo] + (sorted[hi] - sorted[lo]) * (pos - lo as f64)
    }
}

pub fn run_bench(scene: Scene, cfg: &BenchConfig) -> Result<BenchReport, String> {
    let theme_id = scene
        .resolve_theme_id(&cfg.theme_id)
        .ok_or_else(|| format!("unknown theme '{}'", cfg.theme_id))?;

    let state = AppState::new(scene.clone(), &theme_id, true);
    let mut state = state;

    let ctx = egui::Context::default();
    // kittest's setup prefers a CPU adapter; the hardware path uses the normal
    // egui_wgpu default (HighPerformance power preference, Vulkan first).
    let setup = if cfg.backend == "software" {
        egui_kittest::wgpu::default_wgpu_setup()
    } else {
        egui_wgpu::WgpuSetup::CreateNew(egui_wgpu::WgpuSetupCreateNew::without_display_handle())
    };
    let instance = pollster::block_on(setup.new_instance());
    let render_options = egui_wgpu::RendererOptions::default();
    let render_state = pollster::block_on(egui_wgpu::RenderState::create(
        &egui_wgpu::WgpuConfiguration {
            wgpu_setup: setup,
            ..Default::default()
        },
        &instance,
        None,
        render_options,
    ))
    .map_err(|e| format!("failed to create headless wgpu render state: {e:?}"))?;

    let info = render_state.adapter.get_info();
    let target_format = render_state.target_format;
    let device = render_state.device.clone();
    let queue = render_state.queue.clone();
    let renderer = render_state.renderer.clone();

    // Apply fonts/style before the first measured frame.
    state.ensure_ready(&ctx);
    // ensure_ready calls context set_fonts; do one extra pass after theme style is applied
    // via a warm-up frame below (egui applies style from the context at pass start).

    let texture = device.create_texture(&wgpu::TextureDescriptor {
        label: Some("egui-mockup bench target"),
        size: wgpu::Extent3d {
            width: W,
            height: H,
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: target_format,
        usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
        view_formats: &[],
    });
    let texture_view = texture.create_view(&wgpu::TextureViewDescriptor::default());
    let screen = egui_wgpu::ScreenDescriptor {
        size_in_pixels: [W, H],
        pixels_per_point: 1.0,
    };

    let mut frame_ms: Vec<f64> = Vec::with_capacity(cfg.frames as usize);
    let mut ui_ms: Vec<f64> = Vec::with_capacity(cfg.frames as usize);
    let mut render_ms: Vec<f64> = Vec::with_capacity(cfg.frames as usize);
    let total_iters = cfg.warmup + cfg.frames;
    let dt = 1.0 / 60.0_f32;

    for frame in 0..total_iters {
        // Fixed 60 Hz simulated clock so animation state advances deterministically.
        let t = frame as f64 * dt as f64;
        let mut raw = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(W as f32, H as f32),
            )),
            time: Some(t),
            predicted_dt: dt,
            focused: true,
            max_texture_side: Some(8192),
            ..Default::default()
        };
        let mut vp = egui::ViewportInfo::default();
        vp.native_pixels_per_point = Some(1.0);
        raw.viewports.insert(egui::ViewportId::ROOT, vp);

        let frame_start = Instant::now();
        let full_output = ctx.run_ui(raw, |ui| {
            state.draw(ui);
        });
        let tessellated = ctx.tessellate(full_output.shapes, 1.0);
        let ui_elapsed = frame_start.elapsed();

        let mut encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor {
            label: Some("egui-mockup bench encoder"),
        });

        // Upload texture deltas (font atlas etc.) exactly like eframe does.
        {
            let mut r = renderer.write();
            for (id, images) in &full_output.textures_delta.set {
                for image in images {
                    r.update_texture(&device, &queue, *id, image);
                }
            }
            for id in &full_output.textures_delta.free {
                r.free_texture(id);
            }
        }

        let user_buffers =
            renderer
                .write()
                .update_buffers(&device, &queue, &mut encoder, &tessellated, &screen);

        {
            let mut pass = encoder
                .begin_render_pass(&wgpu::RenderPassDescriptor {
                    label: Some("egui-mockup bench pass"),
                    color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                        view: &texture_view,
                        resolve_target: None,
                        ops: wgpu::Operations {
                            load: wgpu::LoadOp::Clear(wgpu::Color::BLACK),
                            store: wgpu::StoreOp::Store,
                        },
                        depth_slice: None,
                    })],
                    ..Default::default()
                })
                .forget_lifetime();
            renderer.write().render(&mut pass, &tessellated, &screen);
        }

        queue.submit(std::iter::once(encoder.finish()).chain(user_buffers));
        // Wait for the GPU to finish this frame so the measurement includes GPU render
        // time (and so frames are serialized, as they are on screen).
        device
            .poll(wgpu::PollType::Wait {
                submission_index: None,
                timeout: Some(std::time::Duration::from_secs(10)),
            })
            .map_err(|e| format!("device.poll failed: {e:?}"))?;

        let total_elapsed = frame_start.elapsed();
        let render_elapsed = total_elapsed.saturating_sub(ui_elapsed);

        if frame >= cfg.warmup {
            frame_ms.push(total_elapsed.as_secs_f64() * 1000.0);
            ui_ms.push(ui_elapsed.as_secs_f64() * 1000.0);
            render_ms.push(render_elapsed.as_secs_f64() * 1000.0);
        }
    }

    let n = frame_ms.len();
    let mean = |v: &[f64]| v.iter().sum::<f64>() / v.len().max(1) as f64;
    let mut sorted = frame_ms.clone();
    sorted.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let mean_ms = mean(&frame_ms);
    let stdev = (frame_ms.iter().map(|v| (v - mean_ms).powi(2)).sum::<f64>()
        / frame_ms.len().max(1) as f64)
        .sqrt();
    let p50 = percentile(&sorted, 0.50);
    let p95 = percentile(&sorted, 0.95);
    let summary = Summary {
        mean_ms,
        p50_ms: p50,
        p95_ms: p95,
        p99_ms: percentile(&sorted, 0.99),
        min_ms: *sorted.first().unwrap_or(&0.0),
        max_ms: *sorted.last().unwrap_or(&0.0),
        stdev_ms: stdev,
        implied_fps_mean: 1000.0 / mean_ms,
        implied_fps_p50: 1000.0 / p50,
        implied_fps_p95: 1000.0 / p95,
        ui_and_tessellate_mean_ms: mean(&ui_ms),
        render_and_wait_mean_ms: mean(&render_ms),
    };

    let report = BenchReport {
        tool: format!("egui-mockup {} (egui {})", env!("CARGO_PKG_VERSION"), "0.38.1"),
        theme: theme_id,
        canvas: [W, H],
        warmup_frames: cfg.warmup,
        measured_frames: n as u32,
        mode: "offscreen wgpu render into a 1600x1000 texture; no swapchain, no present, no vsync, no readback".to_owned(),
        frame_definition: "Instant::now() around: egui Context::run_ui (full scene UI, layout, tessellation) + texture delta upload + update_buffers + render pass on GPU + queue.submit + device.poll(Wait) for GPU completion".to_owned(),
        per_frame_work: "Full 1600x1000 scene (sidebar, top bar, tab strip, virtualized transcript, composer, inspector) re-laid-out and repainted every frame with animated status dots, so no frame can be skipped. Font atlas is uploaded on the first warm-up frame only.".to_owned(),
        includes_vsync: false,
        includes_present: false,
        includes_readback: false,
        waits_for_gpu_each_frame: true,
        renderer: format!("egui 0.38.1 / egui-wgpu 0.38.1 / wgpu 30.0.2 (Vulkan+GL), egui_wgpu::Renderer dithering={}", true),
        adapter_name: info.name.clone(),
        backend: format!("{:?}", info.backend),
        driver: info.driver.clone(),
        adapter_device_type: format!("{:?}", info.device_type),
        target_format: format!("{target_format:?}"),
        summary,
        frames_ms: frame_ms,
    };

    if let Some(out) = &cfg.out {
        if let Some(parent) = out.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|e| format!("create {}: {e}", parent.display()))?;
        }
        let json = serde_json::to_string_pretty(&report).map_err(|e| e.to_string())?;
        std::fs::write(out, json).map_err(|e| format!("write {}: {e}", out.display()))?;
    }

    Ok(report)
}
