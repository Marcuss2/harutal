# GPUI + gpui-component mockup — measurements

Generated 2026-12-22T16:41:58+00:00 from `scripts/measure.py` (release build).

## Environment

- CPU: AMD Ryzen 9 9950X3D 16-Core Processor (32 logical CPUs), RAM: 62.4 GiB
- OS/kernel: Linux-7.3.6-arch1-1-x86_64-with-glibc2.44 / 7.3.6-arch1-1
- Session: Wayland `wayland-1`, X11 `:1`, compositor: Hyprland 0.57.2 built from branch v0.57.2 at commit 11cbc6c577b84ffb1edf4df3fc5b6128c3ae6947 clean (VERSION: bump to 0.57.2).
- Monitor: DP-1 3840x2160 scale 1.5 @ 120.0 Hz (Samsung Electric Company Odyssey G7 H1AK500000)
- Monitor: DP-2 1920x1200 scale 1 @ 59.95 Hz (Lenovo Group Limited T23d-10 V905C7XH)
- Vulkan: apiVersion         = 1.4.363; deviceName         = AMD Radeon RX 9070 XT (RADV GFX1201); driverName         = radv; driverInfo         = Mesa 26.3.2-arch1.2
- rustc: rustc 1.100.1 (20ddd0171 2026-11-25); cargo: cargo 1.100.1 (3acc79c0c 2026-11-05)

## Screenshots (offscreen, WgpuHeadlessRenderer, scale factor forced to 1.0)

| file | theme | dimensions | bytes | sha256 (first 16) |
|---|---|---|---|---|
| `dsh-dark.png` | dsh | 1600x1000 | 439693 | 8a99434f56bc557e |
| `wagecage-dark.png` | wagecage-dark | 1600x1000 | 375217 | 24be33cf5fe83ac8 |
| `wagecage-light.png` | wagecage-light | 1600x1000 | 374417 | aa86f9130963d4fd |

## Render speed — offscreen (no vsync, no present)

`--bench`: 30 warm-up + 240 measured frames. Per frame the view is mutated (animated indicator), then `window.refresh(); window.draw(cx)` and `window.render_to_image()` are timed separately. `submit` = layout/paint/encode/submit of `draw`; `readback` = wait for the GPU and copy the 1600x1000 target back; `total` = their sum. 3 complete runs; medians of each run's statistics are shown.

| metric | mean ms | p50 ms | p95 ms | p99 ms | implied FPS (mean) |
|---|---|---|---|---|---|
| draw submit (CPU) | 0.979 | 0.929 | 1.102 | 1.227 | 1021.3 |
| GPU sync + readback | 1.993 | 1.089 | 4.872 | 5.407 | 501.8 |
| total (submit + readback) | 2.943 | 2.112 | 5.820 | 6.288 | 339.7 |

Per-run total means (ms): 2.253, 2.974, 2.943

Frame-change check (64-bit DefaultHasher over the read-back RGBA image, after timing): run 1: 240/240 frames differed from the previous frame, 48 unique images, run 2: 240/240 frames differed from the previous frame, 48 unique images, run 3: 240/240 frames differed from the previous frame, 48 unique images (the live indicator pulses with a 48-frame period, hence fewer unique images than frames).

## Render speed — on-screen (Wayland, vsync/presentation included)

`--bench-window`: the window is floated and resized to 1600x1000 logical, then 30 warm-up + 240 measured full-scene frames are driven by `request_animation_frame`. Times are inter-render intervals (includes frame pacing/compositor presentation). 3 runs.

| run | viewport (logical) | scale | mean ms | p50 ms | p95 ms | p99 ms | implied FPS | frames >12 ms / max ms |
|---|---|---|---|---|---|---|---|---|
| 1 | 1600x1000 | 1.5 | 11.236 | 8.329 | 8.657 | 41.923 | 89.0 | 8 / 548.3 |
| 2 | 1600x1000 | 1.5 | 8.993 | 8.325 | 8.738 | 41.460 | 111.2 | 6 / 41.8 |
| 3 | 1600x1000 | 1.5 | 8.333 | 8.323 | 8.595 | 8.820 | 120.0 | 0 / 8.8 |

Median of the per-run statistics: mean 8.993 ms, p50 8.325 ms, p95 8.657 ms, p99 41.460 ms (~111.2 FPS). The monitor refresh is 120 Hz, so p50/p95 are vsync-bound (8.33 ms period), not a raw throughput ceiling.

Outlier frames (>12 ms): run 1: 8 (max 548.3 ms); run 2: 6 (max 41.8 ms); run 3: 0 (max 8.8 ms). Sporadic stalls of 25-42 ms (and one 548 ms stall in run 1) occurred in 2 of 3 runs, typical of desktop compositor scheduling and unrelated background load on this shared session; they move the mean and p99 but not p50/p95.

## Memory — native window (idle, release build)

Native window launched with `--theme dsh --auto-theme-cycle-ms 5000`; the harness floats/resizes the Hyprland window to 1600x1000 logical within ~1 s; sample 1 at t=+4.0 s (>= 2 s after first frame/resize) = idle DSH Dark; the app switches to WAGECAGE Dark via the same set_theme path as the T key at ~+5..6 s; sample 2 at t=+8.0 s (>= 1.5 s after the switch). /proc/<pid>/status (VmRSS, VmHWM) and /proc/<pid>/smaps_rollup (Pss, Pss_Anon, Pss_File). 3 launches; medians reported.

| run | window | idle DSH Dark: VmRSS / VmHWM / Pss | after WAGECAGE Dark: VmRSS / VmHWM / Pss | switch logged |
|---|---|---|---|---|
| 1 | [1600, 1000] | 114.0 MiB (116748 kB) / 114.0 MiB (116748 kB) / 69.2 MiB (70832 kB) | 114.9 MiB (117644 kB) / 114.9 MiB (117644 kB) / 70.0 MiB (71728 kB) | True |
| 2 | [1600, 1000] | 114.1 MiB (116820 kB) / 114.1 MiB (116820 kB) / 69.3 MiB (70920 kB) | 114.9 MiB (117648 kB) / 114.9 MiB (117648 kB) / 70.1 MiB (71748 kB) | True |
| 3 | [1600, 1000] | 113.6 MiB (116352 kB) / 113.6 MiB (116352 kB) / 68.8 MiB (70501 kB) | 114.5 MiB (117240 kB) / 114.5 MiB (117240 kB) / 69.7 MiB (71389 kB) | True |

Medians of the three launches:

- Idle DSH Dark: VmRSS 114.0 MiB (116748 kB), VmHWM 114.0 MiB (116748 kB), Pss 69.2 MiB (70832 kB)
- After switching to WAGECAGE Dark: VmRSS 114.9 MiB (117644 kB), VmHWM 114.9 MiB (117644 kB), Pss 70.0 MiB (71728 kB)

GPU/driver memory is excluded (only the process's own mappings are sampled). The window is tiled at launch by Hyprland, then floated and resized by the harness to exactly 1600x1000 logical (2400x1500 physical at scale 1.5). Raw `/proc/<pid>/status` and `smaps_rollup` snapshots are in `bench/memory-N-{before,after}.txt`.

## Binary / build

- Command: `cargo build --release` (Cargo profile `release`, opt-level 3, debug off)
- Binary: 69130520 bytes (65.93 MiB), sha256 `a1c2070db1bee0ae24e8aa99019bff3fc539ef9fc31819111d5a5eec6d2132c6`
- Direct crates: gpui 0.3.0, gpui-component 1.1.0, gpui-kit-assets 1.1.0, gpui_platform 0.3.0, gpui-base 1.1.0, gpui_renderer_wgpu 0.3.0, wgpu 31.0.1, image 0.25.10, serde 1.0.230, serde_json 1.0.157, anyhow 1.0.105, gpui-component-macros 1.1.0, gpui_sum_tree 0.3.0

## Caveats

- GPU/driver memory and the compositor's own memory are not part of the sampled process; only /proc mappings of gpui-mockup are reported.
- On this Hyprland session new windows are tiled and ignore their requested bounds; the harness floats and resizes the window to 1600x1000 logical with `hyprctl dispatch` (Lua dispatcher API of Hyprland 0.57.2) before sampling. Screenshots and the offscreen benchmark do not depend on the compositor.
- The on-screen window renders at scale factor 1.5 (2400x1500 physical pixels) on the 3840x2160 monitor, so its pixel count is 2.25x the offscreen 1600x1000 target. Its number is vsync-bound at ~120 FPS and is not comparable as a raw throughput figure to the offscreen benchmark.
- Offscreen `total` includes a full 1600x1000 GPU readback (render_to_image) every frame to force completion; that readback is part of the measured cost, not the app's present path. `submit` alone understates GPU time; `total` overstates a hypothetical present path. Both are reported.
- The offscreen frame loop calls window.refresh() and mutates the view every frame (animated indicator), so the full scene is re-rendered each frame; GPUI's retained scene recording is intentionally not allowed to reuse the previous frame.
- RADV prints 'radv is not a conformant Vulkan implementation, testing use only' on this system; it is the installed Vulkan driver (Mesa 26.3.2, Radeon RX 9070 XT).
- The memory switch is triggered by a timer through the same `set_theme` path as the keyboard T handler/theme button, not by synthesizing a Wayland key event (the T path was verified separately with wtype).
- Hyprland 0.57 dispatcher commands use its Lua API; the exact commands are in `scripts/measure.py` and the README.
