# Milestone 5 — Minimal Desktop GUI (`harutal-app`)

- **Goal:** Usable native Linux `egui`/`eframe` (`0.38.1`) desktop coding harness wired to `harutal-agent`, `harutal-store`, and `harutal-config` with full schema-driven Settings, image attachments, Stop, approvals, and context meter ([roadmap.md](../roadmap.md#L54-L63)). Follow the shared rules and Single Semantic Owner Map in [docs/plans/README.md](README.md).
- **Crates:** `harutal-app`, plus `.github/workflows/ci.yml` (Linux display build deps).
- **Prerequisites:** Milestone 4 merged & green *(a thin read-only shell can optionally begin earlier if desired)*.
- **Owning specs & diagrams:** [gui.md](../design/gui.md), [skills-and-config.md](../design/skills-and-config.md), [security.md](../design/security.md), [ADR 0002](../adr/0002-gui-framework.md), [ADR 0009](../adr/0009-no-headless-mode.md), [ADR 0018](../adr/0018-v1-image-input.md), [ADR 0021](../adr/0021-credential-fallback.md), [ADR 0026](../adr/0026-stateful-responses.md)–[ADR 0028](../adr/0028-compaction-spans-summary-recompaction-and-recovery.md), [v1-workspace-modules.puml](../design/diagrams/v1-workspace-modules.puml).

---

## Wave 0 — `eframe 0.38.1` Setup, CI Deps & App State Scaffold (Serial · 1 Subagent)

- **Tasks:**
  1. Add `eframe = "0.38.1"`, `egui`, `egui_extras` (image loaders if MIT/Apache-2.0), `image` (PNG/JPEG/WebP thumbnail decoding only — disable unused format codecs!), `rfd` (Linux native file/folder picker), `arboard` (or egui clipboard image paste), `tokio` to `crates/harutal-app/Cargo.toml`.
  2. Update [.github/workflows/ci.yml](../../.github/workflows/ci.yml) on `ubuntu-latest` to install required Linux display dev packages (`libxkbcommon-dev`, `libwayland-dev`, `libxcb-render0-dev`, `libxcb-shape0-dev`, `libxcb-xfixes0-dev`, `libgl1-mesa-dev`, `pkg-config`, etc.) so `cargo clippy` and `cargo test` build `harutal-app` cleanly in CI.
  3. Verify `cargo check -p harutal-app` and `cargo deny --all-features check`.
  4. Scaffold `crates/harutal-app/src/{main.rs, app.rs, view_model.rs, sidebar.rs, timeline.rs, composer.rs, approval_card.rs, context_meter.rs, settings.rs}` and the clean async bridge (Tokio runtime channel dispatching `SessionCommand`s and receiving `UiEvent`s + calling `ctx.request_repaint()`).

---

## Wave 1 — Parallel UI Components & View Models (Parallel · 5 Subagents)

### Subagent M5-W1A: App View Model & State-to-View Reducer
- **Write scope:** `crates/harutal-app/src/view_model.rs`
- **Implement:**
  - Pure, testable `AppViewModel` + `SessionViewModel` derived from `harutal-store` UI projection + live `UiEvent`s (zero direct file/policy/credential logic in UI widgets!).
  - Track: open workspace (at most 1 in v1), session list (workspace, updated, last-message preview, running marker), active session status (`idle`, `streaming`, `running`, `awaiting approval`, `compacting`, `retrying`), provisional streaming text & collapsible reasoning, per-session composer drafts (in-memory across session switches), pending approval card, active tail reminder/enforcement tier, context meter stats, loaded `AGENTS.md` file notice, stateful Responses persistent indicator, `danger-full-access` persistent indicator, empty/error states.
- **Unit tests:** Pure state-to-view tests for every state transition (`idle`/`streaming`/`retrying`/`tool`/`approval`/`compacting`/`error`), draft preservation across switches, replay rebuild matching live state.

### Subagent M5-W1B: Sidebar, Top Bar & Virtualized Conversation Timeline
- **Write scope:** `crates/harutal-app/src/{sidebar.rs, timeline.rs}`
- **Implement:**
  - **Sidebar:** Open workspace (folder picker), New session, session list, Settings toggle.
  - **Top bar:** workspace path, active provider/model + reasoning, permission mode (with persistent warning badge in `danger-full-access`), persistent stateful Responses badge when active, context pressure %, session state.
  - **Virtualized timeline:** render visible items only; streaming updates mutate only the active item; support selectable/copyable text:
    - Project instructions non-blocking notice (`AGENTS.md` / `AGENTS.local.md`, updated if refreshed on head compaction).
    - User messages (Markdown + bounded image thumbnails from local `blobs/<sha256>`, untrusted filename/size/dimensions captions, missing/corrupt placeholder).
    - Assistant messages (incremental Markdown, monospaced code blocks, collapsible "Reasoning" section).
    - Program cards (Python source, live/complete stdout/stderr, duration, JSON result/error, block id `bN` + bare `[block bN]` footer shown after truncation).
    - Nested tool cards (arguments pretty JSON, diffs for `fs.write`/`fs.edit`, command/cwd/exit/timeout/output for `shell.exec`).
    - Compaction markers (block ranges, merged summary ranges + bare `[summary bI–bJ]` tag, exact characters freed, toggleable details, read-only raw event view showing shadowed events & failed/unclosed transactions).
    - Inline retry status (`Retrying request (2/3) · 4s`, expandable with copy), final failure entry ("send again", no Resume button), interrupted stream label, sanitized errors/warnings.
- **Tests:** Headless egui `Context::run` smoke tests rendering every timeline card type (user image, streaming reasoning, program/tool diff, compaction marker, retry/error, empty/damaged session).

### Subagent M5-W1C: Composer (Text + Image Attach/Paste/Drop) & Stop Control
- **Write scope:** `crates/harutal-app/src/composer.rs`
- **Implement:**
  - Multi-line Markdown text input: `Enter` sends, `Shift+Enter` inserts newline, IME/CJK compatible; disabled with link to Settings when no provider/model configured.
  - Image attachments via file picker (`rfd`), drag-and-drop (`egui` dropped files), and clipboard paste: PNG/JPEG/WebP validation against `[limits]` before send, thumbnail preview + name/size/dimensions + remove control, image-only messages allowed, inline validation errors (never append rejected message).
  - Capability gating: disable attach controls with reason pointing to Settings when active model's `image_input == false`; validate again on Send; display notice that attached images are sent to the configured provider and warn against secrets in screenshots.
  - **Send ↔ Stop:** switches to **Stop** whenever *any* work is active (streaming, retry wait, program, shell, approval, compaction, discovery); enabled immediately with zero confirmation (`Escape` shortcut while active).
- **Tests:** Composer mapping tests: image-only send, limit/format/`image_input=false` inline errors, Send/Stop state transitions, keyboard Send/Shift+Enter/Stop.

### Subagent M5-W1D: Host-Rendered Approval Card & Context Meter Popover
- **Write scope:** `crates/harutal-app/src/{approval_card.rs, context_meter.rs}`
- **Implement:**
  - **Approval card** (pinned at timeline bottom, strictly host-rendered from structured `ApprovalPrompt`, never model/tool text): displays tool name, **untruncated** full arguments (full shell command + resolved cwd), plain-language reason + no-OS-sandbox caveat, and **Allow once**, **Allow for session** (explicitly explaining exact-call-only scope: identical command + cwd, cleared on mode change/session end, never bypasses hard denials), and **Deny** buttons. Focus trapping + keyboard `Enter` = Allow once, `Escape` = Deny.
  - **Context meter & popover** (bottom bar): exact provider-reported `last_input_tokens / E` (or `—` before first usage / right after compaction until next response), percentage, active reminder/enforcement tier indicator (`soft`/`hard`/`enforced`), live summary count/chars, projected image count/bytes, ratio thresholds, visible warnings when `W < 1,000,000` or `O >= W - B`, and **Full compaction** button (enabled when idle; triggers `manual_complete` with progress + Stop; surfaces typed no-op/error cleanly when nothing is eligible).
- **Tests:** Approval card actions + keyboard shortcuts + exact-call explanation rendering; context meter values, `<1M` warning, `O >= W - B` warning, idle Full compaction no-op error rendering.

### Subagent M5-W1E: Schema-Generated Settings Panel
- **Write scope:** `crates/harutal-app/src/settings.rs`
- **Implement:**
  - Render all 6 v1 sections directly from `harutal-config`'s `SettingSpec` schema ([gui.md](../design/gui.md#L46-L60)): every row shows label, help text, control, effective value, provenance badge (`default` / `discovered` / `user`), reset-to-default (removes user override), inline validation error, atomic `toml_edit` save (applies live to next request; never aborts in-flight request).
  - Sections:
    1. **Provider & model:** CRUD providers, `base_url`, explicit `api` (`responses`/`chat_completions`), explicit `response_state` (`stateless` default / `stateful` opt-in for Responses with media-heavy recommendation + retention/privacy caveat; disabled/stateless for Chat — superseded by ADR 0031: `autodetect` default with preflight probe ADR 0038), write-only `credential` (masked preview, effective source `keychain`/`file`/`env`, fallback warning, stale cleanup status, or `env:VAR`), `timeout_ms`, `max_retries`, **Refresh models** (explicit `GET /models`, cancellable via Stop) + manual model add + capability overrides (`context_window` 1M fallback & sub-1M warning, `max_output_tokens` 128k fallback, `tool_calling`, `image_input`, `reasoning`).
    2. **Agent:** `provider`/`model`, `reasoning`, `system_prompt`, `output_limit_tokens` (128k default), `max_steps_per_turn`.
    3. **Permissions:** mode selector with explicit confirmation dialog & warning for `danger-full-access`.
    4. **Compaction:** `auto`, strict-ordered ratios, `retain_ratio`, `safety_margin_tokens`, `max_summary_chars` (128k default), recomputed threshold preview.
    5. **Limits:** program/shell/image limits (no `image_token_estimate`).
    6. **Data & About:** resolved XDG paths, workspace session count, app version, MITNC-1.1, Open logs button (zero telemetry/update checks).
  - Mid-session confirmation dialog (**Switch anyway / Cancel**) when changing provider, model, protocol, `response_state`, or compaction ratios (explaining cache, `ProviderItem`, and stateful chain invalidation).
- **Tests:** Schema-to-form rendering, provenance badge & reset-to-default removal, inline validation error keeps config intact, `stateful` disabled on Chat, credential write-only mask & fallback warning, mid-session switch warning dialog.

---

## Wave 2 — App Shell Wiring, Headless Smoke Test & Review (Serial · 2 Subagents)

1. **M5-Integrator:** Wire `main.rs` + `app.rs` connecting all panels, keyboard shortcuts (new session, focus composer, Send/Stop, approve/deny, Settings), high-DPI scaling, startup with zero network calls, and a scripted headless egui smoke test driving the full loop against the loopback mock server (open workspace → attach PNG → send → stream → approve shell → edit file → Full compaction → Stop mid-run → reopen after restart).
2. **M5-Reviewer (read-only):** Verify against [gui.md](../design/gui.md) and [ADR 0002/0009/0018/0026/0027/0028](../adr/0017-v1-bootstrap-scope.md): no headless CLI flags added, no secrets in view models, no unapproved post-v1 panels (skills/memory/MCP/plugins/cost/themes), text selection/copy works in timeline.
3. **Exit gate:** `cargo fmt --all --check`, `cargo clippy --workspace --all-targets -- -D warnings`, `cargo test --workspace`, `cargo deny --all-features check` → commit & push.
