# GUI framework mockup brief

This is the shared, decision-grade comparison between **egui/eframe** and **GPUI + gpui-component** for Harutal's native desktop GUI (ADR 0002). Both mockups must render the same scene and support the same themes at 1600×1000 so that screenshots, memory use, and render speed are comparable.

## Reference material

- `reference/dsh-reference.jpg` — the target Harutal/DSH-style screen (provided by the user).
- `reference/wagecage-dark.png`, `reference/wagecage-light.png` — live screenshots of https://wagecage.wtf/ (owned by the user; copying is allowed).
- `common/scene.json` — single source of truth for scene content, layout labels, and theme tokens. Both apps must render from this data (or a 1:1 port of it).
- `common/fonts/` — OFL/Apache fonts: Roboto, Roboto Condensed, IBM Plex Mono (WAGECAGE.WTF); Noto Sans, Montserrat (DSH); license files included.
- `common/SPEC.md` — this brief.

## What to build

One standalone desktop mockup per framework, at 1600×1000 logical pixels:

- **egui teammate:** `experiments/gui-mockups/egui` — `eframe`/`egui` 0.38.x, using existing ecosystem crates (e.g. `egui_commonmark`, `egui_extras`, `egui_kittest`, an icon crate, editor/diff/tab crates if useful). Research current crates on crates.io/docs.rs before writing.
- **GPUI teammate:** `experiments/gui-mockups/gpui` — `gpui` 0.3.x + `gpui-component` 1.1.x (or the matching compatible versions). Use existing gpui-component widgets, icons, and themes where possible. Research the current crate docs/examples first.

Both must be native (no WebView), build in release on Linux, and run in this session's Hyprland/Wayland environment. Keep each crate isolated as its own Cargo workspace (include an empty `[workspace]` table in its Cargo.toml) so it does not join the root workspace. Do not modify files outside your assigned write scope.

## Scene to render

Use `common/scene.json`. It defines the screen copied from the DSH screenshot:

1. **Left sidebar** (~255 px): brand/wordmark `harutal`, `+ New Session` button, primary nav (Context Insights, Code review, Task Board, Workboard), secondary nav (Free Search, MCP Connector, More), Workspaces heading with action icons, workspace groups with session rows and ages, active workspace/session highlight, `Show 32 more sessions`, bottom workspaces and `More`.
2. **Center column**: top bar with workspace/session breadcrumb `Rust AI harness architecture`, `Productivity Mode` pill, `Advisor` pill, `Subagents 0/9`; virtualized chat content with right-aligned user bubble and timestamp `16:54`; `Completed in 1m 36s`; assistant Markdown with bold, inline code, `##` headings, a 4-column GFM table, bullet list, paragraphs; sticky composer at the bottom with placeholder, plus button, shield + `Full access`, context meter `0% / 0%`, `0.28x` pill, model selector `DeepSeek V4.1 Flash 1214 high`, and circular arrow send button.
3. **Right inspector** (~390 px): tab strip (Tasks active, selfcompact, Research memory, Context settings, +, panel controls), title `Tasks · Rust AI harness architecture`, meta `Team task board 10 members · 0 tasks` and `9 subagents`, wrapping filter chips (All active + member names), `No shared tasks yet`, `+ New task`, agent-tree cards: highlighted Main agent card (`Rust AI harness architecture`, `deepseek-v4_1-flash (high)`, `Run code`), `9 waiting` node, child card `Rust non-web GUI framework check`, and `Expand`.
4. **No terminal panel** (explicitly dropped). Do not add one.

The mockup is a visual prototype: text can be static except for theme switching; the composer may accept typing but does not need to send. Do not implement real LLM/backend logic. Focus effort on fidelity, hierarchy, typography, scrolling/virtualization realism, and interaction polish (hover/selected states, clear theme toggle).

## Themes (must both work in each app)

All colors are in `common/scene.json` under `themes`. Implement themes via shared tokens, not hardcoded colors. Switch at runtime with keyboard `T` (cycle DSH Dark → WAGECAGE Dark → WAGECAGE Light) and CLI `--theme dsh|wagecage-dark|wagecage-light`; a visible small theme control in the top bar is also welcome.

### DeepSeek Harness (`dsh`)
- Dark, quiet, dense desktop UI matching the attached screenshot.
- Tokens: `bg #151517`, sidebar `#1b1b1c`, surfaces `#232324/#2c2c2e/#353638`, composer `#2b2b2d`, hairlines `#ffffff0f/#ffffff1f/#ffffff33`, text `#f9fafb/#cfd3d6/#adb2b8/#81858c`, accent/link `#5686fe/#7aaaff`, success `#22c55e`, warning `#f59e0b`, danger `#f25a5a`, done `#a78bfa`.
- Typography: **Noto Sans** for body, **Montserrat** for brand/wordmark, **IBM Plex Mono** for code. Rounded corners (4/8/12/16/20 radii), 1 px subtle borders, soft flat surfaces, no hard offset shadows. Suggestion-style controls and cards should read like DSH: rounded, low-contrast borders, blue-tinted selected outline.
- Use the provided screenshot as the visual target for spacing/density.

### WAGECAGE.WTF (`wagecage-dark`, `wagecage-light`)
- Not a recolor: copy the site's editorial/brutalist workbench language. Flat, square corners, 2 px solid hard borders, hard offset shadows (4 px 4 px 0 in dark blue `#2d4be4` on dark; 4 px 4 px 0 ink `#272623` on light), table/ledger structure, blue primary buttons `#2d4be4` with light text.
- Typography: **Roboto** for body, **Roboto Condensed** for uppercase labels/buttons/section headers (letter-spaced, bold), **IBM Plex Mono** for metadata, inputs, chips, timestamps, code. Use label/tabular alignment from the live site.
- Dark palette: page `#111015`, surface `#17161d`, alt `#141319`, tag `#201f27`, active `#1f1e28`, ink `#ebe8e9/#ddd9dc/#969396/#929094`, border rule `#3a383e`, hard border `#ebe8e9`, blue `#2d4be4` (hover `#3c5bf0`), success/signal `#54b394`, coral/low `#cf8282`, section number `#9293c2`, shadows `#2d4be4`.
- Light palette: page `#e3e0dc`, surface `#ddd9d4`, alt `#ded9d5`, tag `#dedbd5`, active `#d4cfc8`, ink `#272623/#333333/#5f5b56`, border rule `#afaca7`, hard border `#272623`, blue `#2d4be4` (hover `#2038b0`), success `#228b6a`, low/error `#ae4246`, shadows `#272623`.
- Apply the language across the whole DSH scene: sidebar rows become ledger rows, active session gets blue marker/hard border, user message and assistant answer use square bordered panels, table gets hard grid rules, filter chips become bordered tags, buttons get offset shadow, composer gets hard border + blue offset shadow, tabs become bordered square labels. Keep the 1600×1000 layout and content identical to the DSH render so comparisons are fair.

## Deliverables (per framework)

In your assigned directory:

- Source crate, `Cargo.toml`, `Cargo.lock`, `.gitignore` (ignore `target/`, logs, scratch screenshots). Use release profile; binary name e.g. `egui-mockup` / `gpui-mockup`.
- `README.md`: how to run, theme keys/flags, libraries considered/used (table: need → crate → version → license → notes), what was custom-built and why, known gaps.
- `artifacts/` (or a clearly named folder inside your scope):
  - `dsh-dark.png` — 1600×1000 exact content capture
  - `wagecage-dark.png` — 1600×1000 exact content capture
  - `wagecage-light.png` — if implemented (aim for it)
  - `measurements.json` + `measurements.md` — environment, commands, raw/median numbers, methodology caveats.
- Keep logs raw in a small `bench/` or `logs/` folder if useful; do not commit huge build logs.

Screenshots must be legible and visually validated (inspect them with an image viewer/crop as needed). If you use a native window, capture only the app content (no desktop wallpaper/chrome) and crop/resize only if the app deliberately renders for that output. Preferred: deterministic in-app offscreen render to PNG at 1600×1000. A native window runnable on this machine is still required.

## Measurement protocol

All numbers must be from **release builds** on this same machine, using the same scene at 1600×1000, theme `dsh`.

1. **Memory (native windowed app, idle):** launch the app with `--theme dsh`; wait until the first frame is rendered and memory settles (~2 s); sample your process: `/proc/<pid>/status` (`VmRSS`, `VmHWM`) and `/proc/<pid>/smaps_rollup` (`Pss`, if readable); run 3 launches and report median. Also report RSS after switching to `wagecage-dark` and settling (~1 s). State whether GPU/driver memory is excluded (it usually is). If a window cannot launch in this environment, report headless harness memory clearly labelled as such.
2. **Render speed:** add a documented `--bench` mode that renders the full UI for 240 frames after 30 warm-up frames and prints JSON. Prefer offscreen rendering without vsync to measure raw throughput; also, if feasible, report an on-screen run (FPS/frame intervals; note vsync). Report mean, p50, p95 frame time (ms) and implied FPS; state renderer/backend, whether it includes present/vsync, and per-frame work. Use continuous full-scene redraw (e.g. animated cursor/streaming tail) so no framework can skip painting.
3. **Process/binary facts:** release binary size (`ls -lh` + bytes), build command, rustc version, key crate versions. Optional: cold start to first frame (wall clock, 3 runs).
4. Save raw benchmark JSON/logs alongside the summary.

Be honest about methodology. If a metric cannot be obtained equivalently, say so and give the closest proxy — do not fabricate or compare incomparable numbers silently.

## Time and coordination

- Work in parallel; this is a quick but complete comparison, not a full product. Use existing components first; do not build a whole editor/terminal/plugin system.
- Stay strictly inside your write scope. Do not edit `common/`, the root workspace, the other framework's folder, or `docs/`.
- When done, report: build/run status, artifact paths, key libraries used, screenshots and measurements (compact numbers), blockers/caveats, and what you would need for a production UI in that framework.
