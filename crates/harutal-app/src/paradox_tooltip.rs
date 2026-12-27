//! Paradox-style nested lockable tooltips for progressive disclosure (`UI-05`).
//!
//! Follows the blueprint rules in `docs/design/ui-blueprint/README.md`:
//! - Layer 1 always displays live exact session numbers/state first; concepts live on Layer 2.
//! - Clean at rest: resting main chrome has zero permanent dotted underlines; recursive child
//!   links inside opened tooltip layers show dotted accent underlines.
//! - Strictly cycle-free stack capped at depth 3.
//! - Supports configurable lock mode (`450 ms dwell + middle-click` default, or `manual only`).
//! - Locked tooltips include direct deep-link buttons to Settings tabs or Inspector tabs.

use std::path::Path;
use std::time::{Duration, Instant};

use egui::epaint::CornerRadius;
use egui::{Area, Context, Id, Margin, Order, Pos2, Rect, Response, RichText, Sense, Stroke, Ui};
use egui_phosphor::regular as icon;
use harutal_core::compaction::CompactionPolicy;

use crate::context_meter::format_count;
use crate::os_theme::{CORNER_RADIUS_PX, HarutalTheme};
use crate::settings::SettingsTab;

/// Initial hover open delay for Layer 0 triggers (`ui-tokens.toml`).
const OPEN_DELAY_LAYER0: Duration = Duration::from_millis(250);
/// Hover open delay for child triggers inside an opened tooltip layer.
const OPEN_DELAY_CHILD: Duration = Duration::from_millis(180);
/// Dwell duration required to auto-lock an opened tooltip layer (`ui-tokens.toml`).
const LOCK_DWELL: Duration = Duration::from_millis(450);
/// Grace corridor before pruning unlocked layers when moving pointer between trigger and layer.
const POINTER_GRACE: Duration = Duration::from_millis(200);
/// Maximum nesting depth of the Paradox tooltip stack (`ui-tokens.toml`).
pub const MAX_TOOLTIP_DEPTH: usize = 3;
/// Maximum tooltip card width in logical pixels (`ui-tokens.toml`).
const TOOLTIP_WIDTH: f32 = 328.0;

/// User preference for how Paradox tooltips lock open.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TooltipLockMode {
    /// Hover dwell (`450 ms`) fills the top accent bar and locks; middle-click locks immediately.
    #[default]
    DwellAndMiddleClick,
    /// Never auto-locks on timer; click or middle-click locks explicitly.
    ManualOnly,
}

impl TooltipLockMode {
    /// Returns the short UI label for this lock mode.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::DwellAndMiddleClick => "450 ms dwell or middle-click",
            Self::ManualOnly => "Manual lock only",
        }
    }

    /// Toggles between dwell+middle-click and manual-only locking.
    #[must_use]
    pub const fn toggled(self) -> Self {
        match self {
            Self::DwellAndMiddleClick => Self::ManualOnly,
            Self::ManualOnly => Self::DwellAndMiddleClick,
        }
    }
}

/// Acyclic glossary and live-telemetry tooltip targets.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TipId {
    /// Context usage meter in the composer footer.
    ContextMeter,
    /// Effective input budget formula `E = W - O - M`.
    EffectiveBudget,
    /// Provider-reported prompt prefix cache hit rate.
    CacheHit,
    /// `SelfCompact` 4-tier threshold ratios.
    CompactionTiers,
    /// Active provider, model, protocol, and Responses state.
    ResponseState,
    /// Loaded workspace `AGENTS.md` instructions.
    AgentsMd,
    /// Head absorption (`block 0`) compaction rule.
    HeadAbsorption,
    /// Active turn `PROTECTED_BOUNDARY` guard.
    ProtectedBoundary,
    /// Exact-call-only scope of `Allow for session`.
    ExactGrant,
    /// `danger-full-access` warning explanation.
    DangerMode,
    /// Active workspace directory metadata.
    Workspace,
    /// Image attachment limits and privacy scope.
    ImageAttach,
}

/// Navigation action emitted when the user clicks a deep-link inside a locked tooltip.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TooltipAction {
    /// Open Settings directly on the target tab.
    OpenSettings(SettingsTab),
    /// Open the right Inspector drawer on the Context tab.
    OpenInspectorContext,
}

/// Live session and configuration values rendered on Layer 1 tooltips.
#[derive(Debug, Clone)]
pub struct TooltipData<'a> {
    /// Exact provider-reported input tokens, if available.
    pub last_input_tokens: Option<u64>,
    /// Exact provider-reported cached input tokens, if available.
    pub last_cached_input_tokens: Option<u64>,
    /// Effective input budget `E`.
    pub effective_input_tokens: u64,
    /// Effective context window `W`.
    pub context_window: u64,
    /// Effective output reserve `O`.
    pub output_limit_tokens: u64,
    /// Validated compaction policy.
    pub policy: CompactionPolicy,
    /// Active summary count.
    pub summaries_count: u32,
    /// Active summary character count.
    pub summaries_chars: u64,
    /// Active provider identifier.
    pub provider: Option<&'a str>,
    /// Active model identifier.
    pub model: Option<&'a str>,
    /// Active reasoning effort level.
    pub reasoning: Option<&'a str>,
    /// Whether Responses API stateful/autodetect mode is configured.
    pub stateful_responses: bool,
    /// Loaded `AGENTS.md` filenames.
    pub agents_md_files: Vec<String>,
    /// Total character length of loaded workspace instructions.
    pub agents_md_chars: usize,
    /// Open workspace path.
    pub workspace_path: Option<&'a Path>,
    /// Number of sessions in the open workspace.
    pub session_count: usize,
    /// Maximum bytes per attached image.
    pub max_image_bytes: u64,
    /// Maximum images per message.
    pub max_images_per_message: u32,
    /// Maximum combined image bytes per message.
    pub max_message_image_bytes: u64,
}

#[derive(Debug, Clone)]
struct TipLayer {
    key: TipId,
    anchor: Rect,
    opened_at: Instant,
    locked: bool,
    last_rect: Rect,
}

#[derive(Debug, Clone)]
struct PendingTip {
    key: TipId,
    depth: usize,
    started_at: Instant,
}

/// Stateful controller for the Paradox nested tooltip stack.
#[derive(Debug, Default)]
pub struct ParadoxTooltipState {
    /// Configured lock mode (dwell + middle-click vs manual-only).
    pub mode: TooltipLockMode,
    stack: Vec<TipLayer>,
    pending: Option<PendingTip>,
    grace_until: Option<Instant>,
    triggered_this_frame: bool,
}

impl ParadoxTooltipState {
    /// Returns the number of currently open tooltip layers (`0..=MAX_TOOLTIP_DEPTH`).
    #[must_use]
    pub fn depth(&self) -> usize {
        self.stack.len()
    }

    /// Returns whether any tooltip layer is currently open.
    #[must_use]
    pub fn is_open(&self) -> bool {
        !self.stack.is_empty()
    }

    /// Returns whether layer `index` is currently locked.
    #[must_use]
    pub fn is_locked(&self, index: usize) -> bool {
        self.stack.get(index).is_some_and(|layer| layer.locked)
    }

    /// Returns the last rendered screen rectangle for layer `index`, if open.
    #[must_use]
    pub fn layer_rect(&self, index: usize) -> Option<Rect> {
        self.stack
            .get(index)
            .map(|layer| layer.last_rect)
            .filter(|rect| rect.is_positive())
    }

    /// Pops the topmost tooltip layer; returns `true` if one was closed.
    pub fn pop_layer(&mut self) -> bool {
        self.pending = None;
        self.stack.pop().is_some()
    }

    /// Closes every open tooltip layer.
    pub fn close_all(&mut self) {
        self.pending = None;
        self.grace_until = None;
        self.stack.clear();
    }

    /// Must be called once at the start of each frame before widgets register triggers.
    pub fn begin_frame(&mut self) {
        self.triggered_this_frame = false;
    }

    /// Wires a main-chrome widget response as a Layer-0 Paradox tooltip trigger.
    ///
    /// Main chrome stays visually clean at rest; hovering opens Layer 0 after `250 ms`, and
    /// middle-clicking locks it immediately.
    pub fn register_trigger(&mut self, response: &Response, key: TipId) {
        self.handle_trigger_at_depth(response, key, 0);
    }

    /// Opens and immediately locks `key` at `depth` (enforcing cycle freedom and `MAX_TOOLTIP_DEPTH`).
    pub fn open_locked(&mut self, key: TipId, anchor: Rect, depth: usize) {
        self.triggered_this_frame = true;
        self.open_at(key, anchor, depth, true, Instant::now());
    }

    fn handle_trigger_at_depth(&mut self, response: &Response, key: TipId, depth: usize) {
        let now = Instant::now();
        if response.middle_clicked()
            || (self.mode == TooltipLockMode::ManualOnly && response.secondary_clicked())
        {
            self.triggered_this_frame = true;
            self.open_at(key, response.rect, depth, true, now);
            return;
        }
        if !response.hovered() {
            return;
        }
        self.triggered_this_frame = true;
        self.grace_until = None;
        // Never overwrite a locked Layer 0 by accidentally sweeping across another root trigger.
        if depth == 0 && self.stack.first().is_some_and(|layer| layer.locked) {
            return;
        }
        if self.stack.get(depth).is_some_and(|layer| layer.key == key) {
            return;
        }
        let delay = if depth == 0 {
            OPEN_DELAY_LAYER0
        } else {
            OPEN_DELAY_CHILD
        };
        match &self.pending {
            Some(pending) if pending.key == key && pending.depth == depth => {
                if now.saturating_duration_since(pending.started_at) >= delay {
                    self.open_at(key, response.rect, depth, false, now);
                }
            }
            _ => {
                self.pending = Some(PendingTip {
                    key,
                    depth,
                    started_at: now,
                });
            }
        }
    }

    fn open_at(&mut self, key: TipId, anchor: Rect, depth: usize, force_lock: bool, now: Instant) {
        if depth >= MAX_TOOLTIP_DEPTH {
            return;
        }
        // Strictly acyclic: never open a key already active in an ancestor layer.
        if self
            .stack
            .iter()
            .take(depth)
            .any(|ancestor| ancestor.key == key)
        {
            return;
        }
        self.pending = None;
        if let Some(existing) = self.stack.get_mut(depth)
            && existing.key == key
        {
            if force_lock {
                existing.locked = true;
            }
            return;
        }
        self.stack.truncate(depth);
        self.stack.push(TipLayer {
            key,
            anchor,
            opened_at: now,
            locked: force_lock,
            last_rect: Rect::NOTHING,
        });
    }

    /// Renders all open tooltip layers, updates dwell timers, and returns any deep-link action.
    pub fn show(
        &mut self,
        ctx: &Context,
        theme: &HarutalTheme,
        data: &TooltipData<'_>,
    ) -> Option<TooltipAction> {
        let now = Instant::now();
        if let Some(pending) = &self.pending {
            let delay = if pending.depth == 0 {
                OPEN_DELAY_LAYER0
            } else {
                OPEN_DELAY_CHILD
            };
            if let Some(remaining) =
                delay.checked_sub(now.saturating_duration_since(pending.started_at))
            {
                ctx.request_repaint_after(remaining.min(Duration::from_millis(50)));
            }
        }

        if self.stack.is_empty() {
            return None;
        }

        // Advance dwell timers for unlocked layers when dwell locking is enabled.
        if self.mode == TooltipLockMode::DwellAndMiddleClick {
            let mut animating = false;
            for layer in &mut self.stack {
                if !layer.locked {
                    let elapsed = now.saturating_duration_since(layer.opened_at);
                    if elapsed >= LOCK_DWELL {
                        layer.locked = true;
                    } else {
                        animating = true;
                    }
                }
            }
            if animating {
                ctx.request_repaint_after(Duration::from_millis(16));
            }
        }

        let screen = ctx.content_rect();
        let mut action: Option<TooltipAction> = None;
        let mut close_from: Option<usize> = None;
        let mut child_hover: Option<(TipId, Rect, usize, bool)> = None;
        let mut pointer_inside_any = self.triggered_this_frame;
        let pointer_pos = ctx.input(|input| input.pointer.hover_pos());
        let primary_clicked = ctx.input(|input| input.pointer.primary_clicked());

        let count = self.stack.len();
        for depth in 0..count {
            let layer = self.stack[depth].clone();
            let parent_rect = depth
                .checked_sub(1)
                .and_then(|parent| self.stack.get(parent))
                .map(|parent| parent.last_rect)
                .filter(|rect| rect.width() > 40.0 && rect.height() > 40.0);
            let content = build_tip_content(layer.key, data);
            let pos = compute_layer_pos(
                layer.anchor,
                parent_rect,
                depth,
                screen,
                layer.last_rect.size(),
            );
            let dwell_fraction = if layer.locked {
                1.0
            } else if self.mode == TooltipLockMode::DwellAndMiddleClick {
                (now.saturating_duration_since(layer.opened_at).as_secs_f32()
                    / LOCK_DWELL.as_secs_f32())
                .clamp(0.0, 1.0)
            } else {
                0.0
            };
            let border_color = if layer.locked {
                theme.accent
            } else {
                theme.border_strong
            };

            let tip_w = TOOLTIP_WIDTH.min((screen.width() - 24.0).max(220.0));
            let area_response = Area::new(Id::unique(("harutal_paradox_tip", depth as u64)))
                .order(Order::Tooltip)
                .fixed_pos(pos)
                .default_width(tip_w)
                .interactable(true)
                .show(ctx, |ui| {
                    let frame = egui::Frame::new()
                        .fill(theme.tip_bg)
                        .stroke(Stroke::new(1.0, border_color))
                        .corner_radius(CornerRadius::same(CORNER_RADIUS_PX))
                        .inner_margin(Margin::ZERO);
                    frame.show(ui, |ui| {
                        ui.set_min_width(tip_w);
                        ui.set_max_width(tip_w);
                        // Top 2 px dwell progress bar (strictly bounded to `tip_w`).
                        let (bar_rect, _) =
                            ui.allocate_exact_size(egui::vec2(tip_w, 2.0), Sense::hover());
                        if dwell_fraction > 0.0 {
                            let filled = Rect::from_min_size(
                                bar_rect.min,
                                egui::vec2(bar_rect.width() * dwell_fraction, bar_rect.height()),
                            );
                            ui.painter().rect_filled(filled, 0.0, theme.accent);
                        }

                        // Header: title left, compact readout + fixed close-button slot right so
                        // locking never shifts the readout, title, or vertical card height.
                        let inline_value = content
                            .value
                            .as_deref()
                            .filter(|val| val.chars().count() <= 18);
                        let subtitle_value = content
                            .value
                            .as_deref()
                            .filter(|val| val.chars().count() > 18);
                        egui::Frame::new()
                            .inner_margin(Margin::symmetric(11, 7))
                            .show(ui, |ui| {
                                ui.set_min_width(tip_w - 22.0);
                                ui.set_max_width(tip_w - 22.0);
                                ui.allocate_ui_with_layout(
                                    egui::vec2(tip_w - 22.0, 24.0),
                                    egui::Layout::left_to_right(egui::Align::Center),
                                    |ui| {
                                        ui.spacing_mut().item_spacing.x = 6.0;
                                        ui.spacing_mut().button_padding = egui::vec2(3.0, 1.0);
                                        ui.spacing_mut().interact_size.y = 22.0;
                                        let right_reserve =
                                            30.0 + if inline_value.is_some() { 108.0 } else { 0.0 };
                                        let title_w =
                                            (ui.available_width() - right_reserve).max(96.0);
                                        ui.allocate_ui_with_layout(
                                            egui::vec2(title_w, 24.0),
                                            egui::Layout::left_to_right(egui::Align::Center),
                                            |ui| {
                                                ui.add(
                                                    egui::Label::new(
                                                        RichText::new(&content.title)
                                                            .strong()
                                                            .color(theme.tip_fg),
                                                    )
                                                    .truncate(),
                                                );
                                            },
                                        );
                                        ui.with_layout(
                                            egui::Layout::right_to_left(egui::Align::Center),
                                            |ui| {
                                                // Always reserve the exact 24×24 close slot in the
                                                // parent layout and paint the button inside a child
                                                // UI so locking transitions with 0.00 px layout shift.
                                                let (close_rect, _) = ui.allocate_exact_size(
                                                    egui::vec2(24.0, 24.0),
                                                    Sense::hover(),
                                                );
                                                if layer.locked {
                                                    let mut close_ui = ui.new_child(
                                                        egui::UiBuilder::new().max_rect(close_rect),
                                                    );
                                                    close_ui.centered_and_justified(|ui| {
                                                        if ui
                                                            .add(
                                                                theme
                                                                    .quiet_button("×", false)
                                                                    .icon_only(icon::X)
                                                                    .min_size(egui::vec2(
                                                                        22.0, 22.0,
                                                                    )),
                                                            )
                                                            .on_hover_text("Close")
                                                            .clicked()
                                                        {
                                                            close_from = Some(depth);
                                                        }
                                                    });
                                                }
                                                if let Some(val) = inline_value {
                                                    ui.add(
                                                        egui::Label::new(
                                                            RichText::new(val)
                                                                .monospace()
                                                                .small()
                                                                .color(theme.fg_muted),
                                                        )
                                                        .truncate(),
                                                    );
                                                }
                                            },
                                        );
                                    },
                                );
                                if let Some(subtitle) = subtitle_value {
                                    ui.add_space(2.0);
                                    ui.add(
                                        egui::Label::new(
                                            RichText::new(subtitle)
                                                .monospace()
                                                .small()
                                                .color(theme.fg_muted),
                                        )
                                        .wrap(),
                                    );
                                }
                            });
                        paint_hairline(ui, theme.hairline);

                        // Body: live key-value rows + recursive child links + note + deep-links.
                        egui::Frame::new()
                            .inner_margin(Margin::symmetric(11, 8))
                            .show(ui, |ui| {
                                ui.set_min_width(tip_w - 22.0);
                                ui.set_max_width(tip_w - 22.0);
                                ui.spacing_mut().item_spacing.y = 5.0;
                                for row in &content.rows {
                                    ui.horizontal(|ui| {
                                        ui.label(
                                            RichText::new(&row.label).small().color(theme.fg_muted),
                                        );
                                        ui.with_layout(
                                            egui::Layout::right_to_left(egui::Align::Center),
                                            |ui| match row.child_tip {
                                                Some(child_key) => {
                                                    let resp =
                                                        render_child_link(ui, &row.value, theme);
                                                    if resp.middle_clicked()
                                                        || (self.mode
                                                            == TooltipLockMode::ManualOnly
                                                            && resp.clicked())
                                                    {
                                                        child_hover = Some((
                                                            child_key,
                                                            resp.rect,
                                                            depth + 1,
                                                            true,
                                                        ));
                                                    } else if resp.hovered() {
                                                        child_hover = Some((
                                                            child_key,
                                                            resp.rect,
                                                            depth + 1,
                                                            false,
                                                        ));
                                                    }
                                                }
                                                None => {
                                                    ui.add(
                                                        egui::Label::new(
                                                            RichText::new(&row.value)
                                                                .monospace()
                                                                .small()
                                                                .color(theme.tip_fg),
                                                        )
                                                        .truncate(),
                                                    );
                                                }
                                            },
                                        );
                                    });
                                }

                                ui.add_space(2.0);
                                paint_hairline(ui, theme.hairline);
                                ui.add_space(2.0);
                                ui.add(
                                    egui::Label::new(
                                        RichText::new(&content.note).small().color(theme.fg_sec),
                                    )
                                    .wrap(),
                                );

                                if content.settings_jump.is_some() || content.open_context_tab {
                                    ui.add_space(4.0);
                                    ui.horizontal_wrapped(|ui| {
                                        ui.spacing_mut().item_spacing.x = 6.0;
                                        if let Some((tab, label)) = &content.settings_jump {
                                            let clean = label.trim_end_matches(" ↗");
                                            if ui
                                                .add(
                                                    theme
                                                        .secondary_button(clean)
                                                        .with_trailing_icon(icon::ARROW_UP_RIGHT)
                                                        .with_accessible_label(label.as_str()),
                                                )
                                                .clicked()
                                            {
                                                action = Some(TooltipAction::OpenSettings(*tab));
                                            }
                                        }
                                        if content.open_context_tab
                                            && ui
                                                .add(theme.quiet_button("Open Context tab", false))
                                                .clicked()
                                        {
                                            action = Some(TooltipAction::OpenInspectorContext);
                                        }
                                    });
                                }
                            });
                    });
                });

            let rect = area_response.response.rect;
            let prev_rect = self.stack[depth].last_rect;
            self.stack[depth].last_rect = rect;
            if prev_rect == Rect::NOTHING
                && ((rect.width() - TOOLTIP_WIDTH).abs() > 1.0
                    || (rect.height() - 220.0).abs() > 1.0)
            {
                // First pass measured the real tooltip height; discard so bottom-anchored tooltips
                // appear immediately at their final position without a 1-frame vertical jump.
                ctx.request_discard("paradox tooltip initial placement");
            }
            if pointer_pos.is_some_and(|p| rect.expand(4.0).contains(p)) {
                pointer_inside_any = true;
            }
        }

        if let Some(act) = action {
            self.close_all();
            return Some(act);
        }
        if let Some(idx) = close_from {
            self.stack.truncate(idx);
            return None;
        }
        if let Some((key, rect, depth, lock)) = child_hover {
            pointer_inside_any = true;
            if lock {
                self.open_at(key, rect, depth, true, now);
            } else if !self.stack.get(depth).is_some_and(|l| l.key == key) {
                match &self.pending {
                    Some(pending) if pending.key == key && pending.depth == depth => {
                        if now.saturating_duration_since(pending.started_at) >= OPEN_DELAY_CHILD {
                            self.open_at(key, rect, depth, false, now);
                        }
                    }
                    _ => {
                        self.pending = Some(PendingTip {
                            key,
                            depth,
                            started_at: now,
                        });
                    }
                }
            }
        }

        // Clicking outside the tooltip stack closes all layers.
        if primary_clicked && !pointer_inside_any {
            self.close_all();
            return None;
        }

        // Prune unlocked trailing layers after the 200 ms pointer grace corridor.
        if pointer_inside_any {
            self.grace_until = None;
        } else {
            let has_unlocked = self.stack.iter().any(|layer| !layer.locked);
            if has_unlocked {
                match self.grace_until {
                    None => {
                        self.grace_until = Some(now + POINTER_GRACE);
                        ctx.request_repaint_after(POINTER_GRACE);
                    }
                    Some(deadline) if now >= deadline => {
                        while self.stack.last().is_some_and(|layer| !layer.locked) {
                            self.stack.pop();
                        }
                        self.grace_until = None;
                    }
                    Some(deadline) => {
                        ctx.request_repaint_after(deadline.saturating_duration_since(now));
                    }
                }
            }
        }

        None
    }
}

struct TipRow {
    label: String,
    value: String,
    child_tip: Option<TipId>,
}

struct TipContent {
    title: String,
    value: Option<String>,
    rows: Vec<TipRow>,
    note: String,
    settings_jump: Option<(SettingsTab, String)>,
    open_context_tab: bool,
}

fn build_tip_content(key: TipId, data: &TooltipData<'_>) -> TipContent {
    let t = data.policy.thresholds;
    match key {
        TipId::ContextMeter => {
            let pct = match data.last_input_tokens {
                Some(tokens) if data.effective_input_tokens > 0 => {
                    format!(
                        "{:.1}%",
                        tokens as f64 / data.effective_input_tokens as f64 * 100.0
                    )
                }
                _ => "—".to_owned(),
            };
            let input_str = data
                .last_input_tokens
                .map_or_else(|| "—".to_owned(), |v| format!("{} (exact)", format_count(v)));
            let cached_str = match (data.last_input_tokens, data.last_cached_input_tokens) {
                (Some(inp), Some(cached)) if inp > 0 => format!(
                    "{} ({:.1}%)",
                    format_count(cached),
                    cached as f64 / inp as f64 * 100.0
                ),
                (_, Some(cached)) => format_count(cached),
                _ => "—".to_owned(),
            };
            TipContent {
                title: "Context usage".to_owned(),
                value: Some(pct),
                rows: vec![
                    TipRow {
                        label: "Input tokens".to_owned(),
                        value: input_str,
                        child_tip: None,
                    },
                    TipRow {
                        label: "Effective budget".to_owned(),
                        value: format!("{} tokens", format_count(data.effective_input_tokens)),
                        child_tip: Some(TipId::EffectiveBudget),
                    },
                    TipRow {
                        label: "Cached prefix".to_owned(),
                        value: cached_str,
                        child_tip: Some(TipId::CacheHit),
                    },
                    TipRow {
                        label: "Summaries".to_owned(),
                        value: format!(
                            "{} ({} chars)",
                            data.summaries_count,
                            format_count(data.summaries_chars)
                        ),
                        child_tip: None,
                    },
                    TipRow {
                        label: "Thresholds".to_owned(),
                        value: format!(
                            "{:.0}% / {:.0}% / {:.0}% / {:.0}%",
                            t.reminder.get() * 100.0,
                            t.hard_push.get() * 100.0,
                            t.enforce.get() * 100.0,
                            t.complete.get() * 100.0,
                        ),
                        child_tip: Some(TipId::CompactionTiers),
                    },
                ],
                note: "Exact provider usage only. Clears until the next response after compaction."
                    .to_owned(),
                settings_jump: Some((SettingsTab::Compaction, "Compaction settings ↗".to_owned())),
                open_context_tab: true,
            }
        }
        TipId::EffectiveBudget => TipContent {
            title: "Effective budget".to_owned(),
            value: Some("E = W − O − M".to_owned()),
            rows: vec![
                TipRow {
                    label: "Context window (W)".to_owned(),
                    value: format_count(data.context_window),
                    child_tip: None,
                },
                TipRow {
                    label: "Output reserve (O)".to_owned(),
                    value: format_count(data.output_limit_tokens),
                    child_tip: None,
                },
                TipRow {
                    label: "Safety margin (M)".to_owned(),
                    value: format_count(data.policy.safety_margin_tokens),
                    child_tip: None,
                },
            ],
            note: "Compaction thresholds are measured against E. Windows below 1,000,000 show a warning."
                .to_owned(),
            settings_jump: Some((SettingsTab::Compaction, "Edit limits ↗".to_owned())),
            open_context_tab: false,
        },
        TipId::CacheHit => {
            let pct = match (data.last_input_tokens, data.last_cached_input_tokens) {
                (Some(inp), Some(cached)) if inp > 0 => {
                    Some(format!("{:.1}%", cached as f64 / inp as f64 * 100.0))
                }
                _ => None,
            };
            let uncached = match (data.last_input_tokens, data.last_cached_input_tokens) {
                (Some(inp), Some(cached)) => format_count(inp.saturating_sub(cached)),
                _ => "—".to_owned(),
            };
            TipContent {
                title: "Prompt prefix cache".to_owned(),
                value: pct,
                rows: vec![
                    TipRow {
                        label: "Cached".to_owned(),
                        value: data
                            .last_cached_input_tokens
                            .map_or_else(|| "—".to_owned(), format_count),
                        child_tip: None,
                    },
                    TipRow {
                        label: "Uncached tail".to_owned(),
                        value: uncached,
                        child_tip: None,
                    },
                    TipRow {
                        label: "Cache reset".to_owned(),
                        value: "On compaction".to_owned(),
                        child_tip: Some(TipId::CompactionTiers),
                    },
                ],
                note: "Compacting rewrites earlier history and invalidates the cached prefix until the next turn."
                    .to_owned(),
                settings_jump: Some((
                    SettingsTab::ProviderModel,
                    "Provider settings ↗".to_owned(),
                )),
                open_context_tab: false,
            }
        }
        TipId::CompactionTiers => TipContent {
            title: "SelfCompact thresholds".to_owned(),
            value: Some("4 tiers".to_owned()),
            rows: vec![
                TipRow {
                    label: format!("{:.0}% Soft", t.reminder.get() * 100.0),
                    value: "Reminder in tail".to_owned(),
                    child_tip: None,
                },
                TipRow {
                    label: format!("{:.0}% Hard", t.hard_push.get() * 100.0),
                    value: "Stronger push".to_owned(),
                    child_tip: None,
                },
                TipRow {
                    label: format!("{:.0}% Enforce", t.enforce.get() * 100.0),
                    value: "Audit + follow-up".to_owned(),
                    child_tip: None,
                },
                TipRow {
                    label: format!("{:.0}% Complete", t.complete.get() * 100.0),
                    value: "Host fallback".to_owned(),
                    child_tip: None,
                },
            ],
            note: "Values must increase strictly: 0 < soft < hard < enforce < complete < 1."
                .to_owned(),
            settings_jump: Some((SettingsTab::Compaction, "Adjust thresholds ↗".to_owned())),
            open_context_tab: false,
        },
        TipId::ResponseState => TipContent {
            title: data.provider.unwrap_or("Provider").to_owned(),
            value: data.model.map(str::to_owned),
            rows: vec![
                TipRow {
                    label: "Reasoning".to_owned(),
                    value: data.reasoning.unwrap_or("default").to_owned(),
                    child_tip: None,
                },
                TipRow {
                    label: "Responses state".to_owned(),
                    value: if data.stateful_responses {
                        "stateful / autodetect".to_owned()
                    } else {
                        "stateless".to_owned()
                    },
                    child_tip: None,
                },
            ],
            note: "Configure endpoint, wire protocol, and response state in Provider settings."
                .to_owned(),
            settings_jump: Some((
                SettingsTab::ProviderModel,
                "Provider settings ↗".to_owned(),
            )),
            open_context_tab: false,
        },
        TipId::AgentsMd => {
            let files = if data.agents_md_files.is_empty() {
                "none".to_owned()
            } else {
                data.agents_md_files.join(", ")
            };
            TipContent {
                title: "Workspace instructions".to_owned(),
                value: Some(format!("{} chars", format_count(data.agents_md_chars as u64))),
                rows: vec![
                    TipRow {
                        label: "Files".to_owned(),
                        value: files,
                        child_tip: None,
                    },
                    TipRow {
                        label: "Refresh rule".to_owned(),
                        value: "On head absorption".to_owned(),
                        child_tip: Some(TipId::HeadAbsorption),
                    },
                ],
                note: "Pinned after the system prompt and re-checked automatically if block 0 is compacted."
                    .to_owned(),
                settings_jump: Some((SettingsTab::Agent, "Agent settings ↗".to_owned())),
                open_context_tab: false,
            }
        }
        TipId::HeadAbsorption => TipContent {
            title: "Head absorption".to_owned(),
            value: Some("block 0".to_owned()),
            rows: vec![
                TipRow {
                    label: "Protected".to_owned(),
                    value: "System & active turn".to_owned(),
                    child_tip: Some(TipId::ProtectedBoundary),
                },
                TipRow {
                    label: "Originals".to_owned(),
                    value: "Preserved in log".to_owned(),
                    child_tip: None,
                },
            ],
            note: "Originals remain intact in events.jsonl and readable through context.recall."
                .to_owned(),
            settings_jump: None,
            open_context_tab: true,
        },
        TipId::ProtectedBoundary => TipContent {
            title: "Protected boundary".to_owned(),
            value: Some("Active turn".to_owned()),
            rows: vec![
                TipRow {
                    label: "Rule".to_owned(),
                    value: "Cannot cross active user msg".to_owned(),
                    child_tip: None,
                },
                TipRow {
                    label: "On rejection".to_owned(),
                    value: "0 events written".to_owned(),
                    child_tip: None,
                },
            ],
            note: "Rejections name the exact split so earlier and later spans can compact separately."
                .to_owned(),
            settings_jump: None,
            open_context_tab: false,
        },
        TipId::ExactGrant => TipContent {
            title: "Session approval scope".to_owned(),
            value: Some("Exact match".to_owned()),
            rows: vec![
                TipRow {
                    label: "Matches".to_owned(),
                    value: "Tool + exact args + cwd".to_owned(),
                    child_tip: None,
                },
                TipRow {
                    label: "Cleared on".to_owned(),
                    value: "Mode change or exit".to_owned(),
                    child_tip: None,
                },
            ],
            note: "Never grants prefixes or wildcards, and never overrides hard policy denials."
                .to_owned(),
            settings_jump: Some((
                SettingsTab::Permissions,
                "Permission settings ↗".to_owned(),
            )),
            open_context_tab: false,
        },
        TipId::DangerMode => TipContent {
            title: "Danger: Full Access".to_owned(),
            value: Some("Approvals off".to_owned()),
            rows: vec![
                TipRow {
                    label: "Approvals".to_owned(),
                    value: "Disabled".to_owned(),
                    child_tip: None,
                },
                TipRow {
                    label: "Stop breaker".to_owned(),
                    value: "Always active (Esc)".to_owned(),
                    child_tip: None,
                },
            ],
            note: "Shell commands and writes run without prompts. Use only in isolated dev workspaces."
                .to_owned(),
            settings_jump: Some((
                SettingsTab::Permissions,
                "Permission settings ↗".to_owned(),
            )),
            open_context_tab: false,
        },
        TipId::Workspace => TipContent {
            title: "Workspace".to_owned(),
            value: Some(format!("{} sessions", data.session_count)),
            rows: vec![TipRow {
                label: "Path".to_owned(),
                value: data
                    .workspace_path
                    .map_or_else(|| "none".to_owned(), |p| p.display().to_string()),
                child_tip: None,
            }],
            note: "Click to open another project directory through the system folder picker."
                .to_owned(),
            settings_jump: Some((SettingsTab::DataAbout, "Storage & data ↗".to_owned())),
            open_context_tab: false,
        },
        TipId::ImageAttach => TipContent {
            title: "Attach images".to_owned(),
            value: Some("PNG, JPEG, WebP".to_owned()),
            rows: vec![
                TipRow {
                    label: "Per image".to_owned(),
                    value: crate::composer::format_byte_size(data.max_image_bytes),
                    child_tip: None,
                },
                TipRow {
                    label: "Per message".to_owned(),
                    value: format!(
                        "{} max ({})",
                        data.max_images_per_message,
                        crate::composer::format_byte_size(data.max_message_image_bytes)
                    ),
                    child_tip: None,
                },
            ],
            note: "Attached images leave this device when sent. Avoid secrets in screenshots."
                .to_owned(),
            settings_jump: Some((SettingsTab::Limits, "Media limits ↗".to_owned())),
            open_context_tab: false,
        },
    }
}

fn render_child_link(ui: &mut Ui, text: &str, theme: &HarutalTheme) -> Response {
    let font = egui::FontId::monospace(theme.meta_px());
    let galley = ui
        .painter()
        .layout_no_wrap(text.to_owned(), font, theme.link);
    let pad = egui::vec2(3.0, 1.0);
    let size = galley.size() + pad * 2.0;
    let (rect, response) = ui.allocate_exact_size(size, Sense::click());
    response.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Link, true, text));
    let response = response.on_hover_cursor(egui::CursorIcon::PointingHand);
    let hovered = response.hovered();
    let painter = ui.painter();
    if hovered {
        painter.rect_filled(
            rect,
            CornerRadius::same(CORNER_RADIUS_PX),
            theme.accent_soft,
        );
    }
    painter.galley(rect.min + pad, galley, theme.link);
    let y = rect.bottom() - 0.5;
    if hovered {
        painter.line_segment(
            [
                Pos2::new(rect.left() + pad.x, y),
                Pos2::new(rect.right() - pad.x, y),
            ],
            Stroke::new(1.2, theme.accent),
        );
    } else {
        // Dotted underline at rest strictly inside opened tooltip layers.
        let mut x = rect.left() + pad.x;
        let right = rect.right() - pad.x;
        while x < right {
            let seg_end = (x + 2.0).min(right);
            painter.line_segment(
                [Pos2::new(x, y), Pos2::new(seg_end, y)],
                Stroke::new(1.2, theme.accent),
            );
            x += 4.5;
        }
    }
    response
}

fn paint_hairline(ui: &mut Ui, color: egui::Color32) {
    let (rect, _) = ui.allocate_exact_size(egui::vec2(ui.available_width(), 1.0), Sense::hover());
    ui.painter().line_segment(
        [
            Pos2::new(rect.left(), rect.center().y),
            Pos2::new(rect.right(), rect.center().y),
        ],
        Stroke::new(1.0, color),
    );
}

fn compute_layer_pos(
    anchor: Rect,
    parent_rect: Option<Rect>,
    depth: usize,
    screen: Rect,
    measured: egui::Vec2,
) -> Pos2 {
    let w = if measured.x > 40.0 {
        measured.x
    } else {
        TOOLTIP_WIDTH
    };
    let h = if measured.y > 40.0 { measured.y } else { 220.0 };
    if depth > 0
        && let Some(parent) = parent_rect
    {
        // Dock child layers cleanly beside their parent layer with an 8 px gutter (zero overlap).
        let right_candidate = parent.right() + 8.0;
        let left_candidate = parent.left() - w - 8.0;
        let left = if right_candidate + w <= screen.right() - 12.0 {
            right_candidate
        } else if left_candidate >= screen.left() + 12.0 {
            left_candidate
        } else {
            (screen.right() - w - 12.0).max(screen.left() + 12.0)
        };
        let top = anchor
            .top()
            .max(parent.top())
            .min((screen.bottom() - h - 12.0).max(screen.top() + 8.0));
        return Pos2::new(left, top);
    }
    let mut left = if depth == 0 {
        anchor.left()
    } else {
        anchor.right() + 8.0
    };
    let mut top = if depth == 0 {
        anchor.bottom() + 6.0
    } else {
        anchor.top()
    };
    if left + w > screen.right() - 12.0 {
        left = if depth == 0 {
            (screen.right() - w - 12.0).max(12.0)
        } else {
            (anchor.left() - w - 8.0).max(12.0)
        };
    }
    if top + h > screen.bottom() - 12.0 {
        top = (anchor.top() - h - 6.0).max(screen.top() + 8.0);
    }
    Pos2::new(left, top)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn anchor() -> Rect {
        Rect::from_min_size(Pos2::new(100.0, 100.0), egui::vec2(80.0, 24.0))
    }

    #[test]
    fn stack_locks_prevents_cycles_caps_depth_and_pops_one_layer_on_esc() {
        let mut state = ParadoxTooltipState::default();
        assert_eq!(state.depth(), 0);

        state.open_locked(TipId::ContextMeter, anchor(), 0);
        assert_eq!(state.depth(), 1);
        assert!(state.is_locked(0));

        // Opening an ancestor key as a child is ignored (acyclic invariant).
        state.open_locked(TipId::ContextMeter, anchor(), 1);
        assert_eq!(state.depth(), 1);

        // Depth 1 and Depth 2 open cleanly.
        state.open_locked(TipId::CacheHit, anchor(), 1);
        state.open_locked(TipId::CompactionTiers, anchor(), 2);
        assert_eq!(state.depth(), MAX_TOOLTIP_DEPTH);

        // Depth >= MAX_TOOLTIP_DEPTH is rejected.
        state.open_locked(TipId::EffectiveBudget, anchor(), 3);
        assert_eq!(state.depth(), MAX_TOOLTIP_DEPTH);

        // Esc pops one layer at a time.
        assert!(state.pop_layer());
        assert_eq!(state.depth(), 2);
        assert!(state.pop_layer());
        assert_eq!(state.depth(), 1);
        state.close_all();
        assert!(!state.is_open());
    }

    #[test]
    fn locking_tooltip_causes_zero_horizontal_or_vertical_layout_shift() {
        use egui_kittest::Harness;
        use egui_kittest::kittest::Queryable as _;
        use harutal_core::compaction::CompactionPolicy;

        let theme = HarutalTheme::breeze_dark();
        let policy = CompactionPolicy::default();
        let bottom_anchor = Rect::from_min_size(Pos2::new(420.0, 660.0), egui::vec2(120.0, 24.0));
        let mut tip_state = ParadoxTooltipState {
            mode: TooltipLockMode::ManualOnly,
            ..Default::default()
        };
        tip_state.open_at(TipId::ContextMeter, bottom_anchor, 0, false, Instant::now());

        let mut harness = Harness::builder()
            .with_size(egui::vec2(960.0, 720.0))
            .with_context_setup(|ctx| {
                let theme = HarutalTheme::breeze_dark();
                crate::os_theme::install_fonts_for_theme(ctx, &theme);
                theme.apply_to_ctx(ctx);
            })
            .build_ui(move |ui| {
                let data = TooltipData {
                    last_input_tokens: Some(276_592),
                    last_cached_input_tokens: Some(276_044),
                    effective_input_tokens: 918_528,
                    context_window: 1_000_000,
                    output_limit_tokens: 79_424,
                    policy,
                    summaries_count: 2,
                    summaries_chars: 23_095,
                    provider: Some("mock"),
                    model: Some("mock-model"),
                    reasoning: Some("default"),
                    stateful_responses: true,
                    agents_md_files: Vec::new(),
                    agents_md_chars: 0,
                    workspace_path: None,
                    session_count: 1,
                    max_image_bytes: 10 * 1024 * 1024,
                    max_images_per_message: 10,
                    max_message_image_bytes: 32 * 1024 * 1024,
                };
                let _ = tip_state.show(ui.ctx(), &theme, &data);
                // After two settled unlocked frames, lock the layer (simulating dwell lock).
                if ui.ctx().data(|d| {
                    d.get_temp::<bool>(egui::Id::unique("test_force_lock"))
                        .unwrap_or(false)
                }) && let Some(layer) = tip_state.stack.first_mut()
                {
                    layer.locked = true;
                }
            });

        harness.step();
        harness.step();
        let unlocked_title = harness.get_by_label("Context usage").rect();
        let unlocked_pct = harness.get_by_label("30.1%").rect();
        let unlocked_row = harness.get_by_label("Input tokens").rect();

        harness.ctx.data_mut(|d| {
            d.insert_temp(egui::Id::unique("test_force_lock"), true);
        });
        harness.step();
        harness.step();

        let locked_title = harness.get_by_label("Context usage").rect();
        let locked_pct = harness.get_by_label("30.1%").rect();
        let locked_row = harness.get_by_label("Input tokens").rect();
        assert!(
            harness.query_by_label("×").is_some(),
            "locked tooltip should expose close button"
        );
        assert!(
            (unlocked_title.min - locked_title.min).length() < 0.01,
            "title shifted on lock: unlocked={unlocked_title:?}, locked={locked_title:?}"
        );
        assert!(
            (unlocked_pct.min - locked_pct.min).length() < 0.01,
            "readout shifted on lock: unlocked={unlocked_pct:?}, locked={locked_pct:?}"
        );
        assert!(
            (unlocked_row.min - locked_row.min).length() < 0.01,
            "body row shifted on lock: unlocked={unlocked_row:?}, locked={locked_row:?}"
        );
    }
}
