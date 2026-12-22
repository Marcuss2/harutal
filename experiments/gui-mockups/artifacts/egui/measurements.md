# egui/eframe mockup - measurements

Release-build measurements for egui-mockup (egui/eframe 0.38.1, wgpu 30.0.2), rendering common/scene.json, theme dsh, 1600x1000 logical pixels. Generated 2026-12-22T17:00:10.411662+00:00.

Machine-readable summary: [measurements.json](measurements.json). Raw per-run data: [measurements/memory-raw.json](measurements/memory-raw.json), [bench/](bench/), [logs/](logs/).

## Build / binary facts

| item | value |
|---|---|
| build command | cargo build --release (opt-level=3, lto=thin, codegen-units=1, strip=symbols, panic=abort) |
| binary | egui/target/release/egui-mockup, 22997512 bytes (21.93 MiB) |
| binary sha256 | b7ded70ea5f10b03ad81d6d815df15a8b11e22be635de980a10d4923f53c33a9 |
| rustc / cargo | rustc 1.100.1 (20ddd0171 2026-11-25) / cargo 1.100.1 (3acc79c0c 2026-11-05) |
| OS / kernel | "Arch Linux" / 7.3.6-arch1-1 |
| CPU | AMD Ryzen 9 9950X3D 16-Core Processor |
| GPU | 03:00.0 VGA compatible controller [0300]: Advanced Micro Devices, Inc. [AMD/ATI] Navi 48 [Radeon RX 9070/9070 XT/9070 GRE] [1002:7550] (rev c0) |
| session | Hyprland 0.57.2 built from branch v0.57.2 at commit 11cbc6c577b84ffb1edf4df3fc5b6128c3ae6947 clean (VERSION: bump to 0.57.2).; WAYLAND_DISPLAY=wayland-1, DISPLAY=:1 |
| monitor / scale | DP-1 3840 x 2160 @ 1.5 (3840x2160 @ 1.5 = 2560x1440 logical) |
| renderer | egui 0.38.1 / egui-wgpu 0.38.1 / wgpu 30.0.2 (Vulkan+GL), egui_wgpu::Renderer dithering=true |
| Vulkan adapter | AMD Radeon RX 9070 XT (RADV GFX1201) (DiscreteGpu, backend Vulkan, driver radv) |

Key crate versions: eframe/egui/egui_extras/egui-wgpu/egui_kittest 0.38.1, egui_commonmark 0.27.0, egui-phosphor 0.15.0, wgpu 30.0.2, image 0.25.10, serde 1.0.230, serde_json 1.0.157, pollster 0.4.0, env_logger 0.11.13, log 0.4.35. All MIT OR Apache-2.0 (pollster: Apache-2.0/MIT).

## Screenshots

| file | size | theme | method |
|---|---|---|---|
| [dsh-dark.png](dsh-dark.png) | 1600x1000 | dsh | egui_kittest offscreen wgpu, 1600x1000 Rgba8Unorm, PNG readback |
| [wagecage-dark.png](wagecage-dark.png) | 1600x1000 | wagecage-dark | egui_kittest offscreen wgpu, 1600x1000 Rgba8Unorm, PNG readback |
| [wagecage-light.png](wagecage-light.png) | 1600x1000 | wagecage-light | egui_kittest offscreen wgpu, 1600x1000 Rgba8Unorm, PNG readback |

All three were inspected visually (including crops) and validate at exactly 1600x1000. The offscreen pipeline is deterministic and does not involve the compositor. The native window at 1600x1000 renders the same layout (see resize captures).

## Memory (native windowed app, idle)

Protocol: python3 scripts/measure_memory.py --runs 3 --settle 2.5 launches the release binary with --theme dsh, waits for the window to map (hyprctl) and 2.5 s to settle, then reads /proc/<pid>/status (VmRSS, VmHWM, VmSize) and /proc/<pid>/smaps_rollup (Pss, Rss, Pss_Anon, Pss_File). Medians over 3 launches. The switched group is the same process after --switch-after 2.0 --switch-to wagecage-dark, sampled ~1.3 s after the in-process switch.

GPU/driver memory is excluded (VRAM, GEM, Vulkan device allocations, wgpu staging). VmRSS includes shared file-backed pages; PSS is the proportional estimate.

| state | VmRSS (kB) | PSS (kB) | VmHWM (kB) | anon RSS (kB) | file RSS (kB) |
|---|---|---|---|---|---|
| idle dsh (median of 3) | 90,484 | 51,509 | 92,440 | 21,824 | 68,644 |
| after in-process switch dsh -> wagecage-dark (median of 3) | 90,216 | 51,363 | 92,068 | 21,872 | 68,420 |

Per-run values:

| state | run | VmRSS kB | PSS kB | VmHWM kB | window visible after (s) |
|---|---|---|---|---|---|
| idle dsh | 1 | 90,484 | 51,509 | 92,440 | 0.047 |
| idle dsh | 2 | 90,564 | 51,593 | 92,596 | 0.048 |
| idle dsh | 3 | 90,240 | 51,316 | 91,672 | 0.048 |
| switched to wagecage-dark | 1 | 90,188 | 51,363 | 91,384 | 2.0 (switch time) |
| switched to wagecage-dark | 2 | 90,388 | 51,479 | 92,068 | 2.0 (switch time) |
| switched to wagecage-dark | 3 | 90,216 | 51,291 | 92,124 | 2.0 (switch time) |

Reading: idle VmRSS 90,484 kB (88.4 MiB) and PSS 51,509 kB; after the in-process theme switch VmRSS 90,216 kB and PSS 51,363 kB. Difference is within run-to-run noise: no meaningful memory growth from switching themes.

Startup proxy: the window was listed by Hyprland after a median 0.048 s from spawn. This includes process exec + eframe/wgpu init + surface map and is not an in-app first-frame timestamp.

## Render speed - offscreen (raw throughput)

Command (per run): ./target/release/egui-mockup --bench --theme dsh --warmup 30 --frames 240 --out ../artifacts/egui/bench/bench-dsh-hardware-runN.json

- Mode: offscreen wgpu render into a 1600x1000 texture; no swapchain, no present, no vsync, no readback.
- Frame definition: Instant::now() around: egui Context::run_ui (full scene UI, layout, tessellation) + texture delta upload + update_buffers + render pass on GPU + queue.submit + device.poll(Wait) for GPU completion.
- Continuous redraw: Full 1600x1000 scene (sidebar, top bar, tab strip, virtualized transcript, composer, inspector) re-laid-out and repainted every frame with animated status dots, so no frame can be skipped. Font atlas is uploaded on the first warm-up frame only..
- Includes vsync: false; includes present: false; includes readback: false; waits for GPU each frame: true.
- Canvas: 1600x1000 Rgba8Unorm texture, ppp 1.0; warmup 30 + measured 240 frames.

| run | mean ms | p50 ms | p95 ms | p99 ms | min ms | max ms | stdev ms | implied fps (mean) | UI+tessellate mean ms | render+wait mean ms |
|---|---|---|---|---|---|---|---|---|---|---|
| 1 | 0.2789 | 0.2665 | 0.3217 | 0.4270 | 0.2610 | 0.4995 | 0.0314 | 3584.9 | 0.1342 | 0.1448 |
| 2 | 0.2736 | 0.2685 | 0.2964 | 0.3024 | 0.2608 | 0.3069 | 0.0106 | 3654.8 | 0.1312 | 0.1424 |
| 3 | 0.2724 | 0.2672 | 0.2931 | 0.2978 | 0.2625 | 0.3143 | 0.0102 | 3671.0 | 0.1304 | 0.1420 |
| median of 3 | 0.2736 | 0.2672 | 0.2964 | 0.3024 | 0.2610 | 0.3143 | 0.0106 | 3654.8 | 0.1312 | 0.1424 |

The --bench-backend software request (see [bench/bench-dsh-software-requested-run1.json](bench/bench-dsh-software-requested-run1.json)) reported mean 0.2737 ms / p95 0.2929 ms, but actually ran on the same AMD Radeon RX 9070 XT (RADV GFX1201) adapter: this machine has no CPU Vulkan device, so wgpu fell back to the hardware adapter. It is an independent hardware repeat, not a software-rendering measurement.

## Render speed - on-screen (native eframe window, vsync-paced)

Command (per run): ./target/release/egui-mockup --theme dsh --onscreen-bench 240 --out ../artifacts/egui/bench/onscreen-dsh-runN.json (warmup 30 frames, then 240 frame-to-frame intervals in the eframe update loop; full scene repainted each frame).

- Mode: on-screen eframe/eframe-wgpu window (1600x1000 logical @ Wayland scale 1.5, compositor frame callbacks); intervals measured between consecutive App::ui calls with continuous repaint.
- Vsync note: Hyprland Wayland frame callbacks throttle repaints to the compositor refresh; this is a paced FPS sample, not raw renderer throughput.
- Includes vsync: true.

| run | mean ms | p50 ms | p95 ms | p99 ms | min ms | max ms | implied fps (mean) |
|---|---|---|---|---|---|---|---|
| 1 | 8.3335 | 8.3323 | 8.4383 | 8.6638 | 7.9916 | 8.7676 | 120.00 |
| 2 | 8.3342 | 8.3340 | 8.5020 | 8.5994 | 7.9837 | 8.7017 | 119.99 |
| 3 | 8.3336 | 8.3286 | 8.4885 | 8.6150 | 7.9705 | 8.6883 | 120.00 |
| median of 3 | 8.3336 | 8.3323 | 8.4885 | 8.6150 | 7.9837 | 8.7017 | 120.00 |

The native window presents through the Hyprland compositor at 120 Hz, so intervals sit at the 8.33 ms vsync cadence (~120 fps). This confirms the app keeps up with a 120 Hz display for the full scene, but it does not measure raw render cost; use the offscreen numbers for that. Earlier on-screen runs taken while the machine was busy showed one noisy run (mean 10.66 ms, p95 16.76 ms); the three runs above were quiet and stable.

## Native window resize verification

Bug report: the native window did not scale on resize (min inner size was pinned to 1600x1000 and the scene was drawn into a fixed 1600x1000 rect). Fixed; see the crate README for implementation details. Verification method: launched the release binary at the given --theme, made the window floating and resized it to exact logical sizes with Hyprland 0.57.2 Lua dispatchers (hl.dsp.window.float, hl.dsp.window.resize {x,y}, hl.dsp.window.move), then captured the app area with grim -g "100,100 WxH" at 1.5 scale and inspected each capture visually.

| logical window | sidebar / inspector / center | reading column | capture (physical 1.5x) | theme |
|---|---|---|---|---|
| 900x600 | 170 / 260 / 470 | 438 | [native-900x600-dsh.png](resize/native-900x600-dsh.png) (1350x900) | dsh |
| 1100x700 | 198 / 297 / 605 | 573 | [native-1100x700-dsh.png](resize/native-1100x700-dsh.png) (1650x1050) | dsh |
| 1100x700 | 198 / 297 / 605 | 573 | [native-1100x700-wagecage-dark.png](resize/native-1100x700-wagecage-dark.png) (1650x1050) | wagecage-dark |
| 1100x700 | 198 / 297 / 605 | 573 | [native-1100x700-wagecage-light.png](resize/native-1100x700-wagecage-light.png) (1650x1050) | wagecage-light |
| 1600x1000 | 255 / 390 / 955 | 760 | [native-1600x1000-dsh.png](resize/native-1600x1000-dsh.png) (2400x1500) | dsh |
| 2000x1250 | 255 / 390 / 1355 | 760 | [native-2000x1250-dsh.png](resize/native-2000x1250-dsh.png) (3000x1875) | dsh |

What was checked visually:

- 1100x700 dsh: sidebar 198 + inspector 297 + center 605; topbar keeps title + Productivity Mode + Advisor + theme toggle (drops workspace crumb and Subagents); composer keeps speed + model but drops meter; all four inspector tabs + plus fit in compact tier; meta row shows Team task board + 9 subagents without overlap; main card description wraps 3 lines with divider/footer fitting; table and markdown reflow at 573 px.
- 1100x700 wagecage-dark / wagecage-light: same responsive behaviour with WAGECAGE chrome; all four tabs (TASKS, SELFCOMPACT, RESEARCH MEMORY, CONTEXT SETTINGS) + plus fit; hard borders and shadows intact.
- 2000x1250 dsh: rails clamp at 255/390, center grows to 1355 with the 760 px reading column centered; all topbar items including crumb and Subagents 0/9 visible; full inspector; all composer controls visible; no stretching artefacts.
- 900x600 dsh (near the 720x480 minimum): inspector title ellipsizes, meta detail dropped, composer drops model (keeps meter + speed + send), sidebar workspaces list scrolls in a short viewport; no overlapping regions observed.
- 1600x1000 dsh native capture matches the offscreen screenshot layout; offscreen screenshots/benchmarks still render exactly 1600x1000 via explicit kittest screen rect / wgpu texture.

Offscreen screenshots and benchmarks remain exactly 1600x1000: they render through explicit 1600x1000 kittest/wgpu targets, not through the native window size.

## Caveats / honesty

- Offscreen render benchmark excludes present, vsync and readback; it measures full-scene egui layout + tessellation + texture delta upload + render pass + submit + device.poll(Wait) into a 1600x1000 Rgba8Unorm texture. Raw throughput figure; not comparable to the on-screen vsync-paced interval.
- On-screen benchmark measures frame-to-frame presentation intervals of the native eframe window on Hyprland at 120 Hz, capped near 8.33 ms / 120 fps by vsync; it does not isolate render cost.
- No software Vulkan adapter (lavapipe/llvmpipe) is available; --bench-backend software fell back to the AMD RADV hardware adapter and is reported as a hardware repeat, not software rendering.
- Memory excludes GPU/driver memory (VRAM, GEM, Vulkan allocations, wgpu staging buffers). VmRSS includes shared file-backed pages (fonts, libs, binary); PSS is the proportional estimate. Idle numbers are the native window after 2.5 s settle; switch numbers are same-process after switching to wagecage-dark.
- window_visible_after_s (~0.048 s median) is time from spawn until Hyprland lists the window; a startup proxy, not a first-paint timestamp. No separate in-app cold-start metric was implemented.
- egui_commonmark renders strong only as a brighter color (egui has no synthetic bold); headings and table inline bold are custom-painted with real bold font faces. The GFM table is custom-painted because egui_commonmark 0.27 table overflowed horizontally at 1600 px.
- Native resize verification used Hyprland Lua dispatchers because Hyprland 0.57.2 no longer accepts classic hyprctl dispatch resizewindowpixel. At 1.5 scale raw captures are 1.5x logical pixels.
- RADV prints a non-conformant-Vulkan warning on stderr for every run; it is the only Vulkan driver on this machine.
- cargo clippy --release --all-targets reports 18 style warnings (13 identical if blocks, 3 too_many_arguments, 2 minor); rustc release build has zero warnings.

