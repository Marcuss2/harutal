//! Paradox-style nested lockable tooltips for progressive disclosure (`UI-05`).
//!
//! Follows the blueprint rules in `docs/design/ui-blueprint/README.md`:
//! - Layer 1 always displays live exact session numbers/state first; concepts live on Layer 2.
//! - Clean at rest: resting main chrome has zero permanent dotted underlines; recursive child
//!   links inside opened tooltip layers show dotted accent underlines.
//! - Strictly cycle-free stack capped at depth 3.
//! - True Paradox-game interaction:
//!   - Dwell (`450 ms`) or middle-click locks a layer so the pointer can enter it and recursively
//!     explore child links — with no `×` close button and zero layout shift.
//!   - A recursive geometric **safe hover triangle** protects diagonal pointer movement from any
//!     trigger/child link into its child card at every depth (`0 -> 1 -> 2`), while suppressing
//!     accidental sibling-link switches along the transit corridor.
//!   - Leaving deeper layers prunes children back to the hovered ancestor; leaving the entire
//!     chain closes all layers automatically after a brief grace period (`Esc` pops immediately).
//! - Tooltip widths expand cleanly up to `TOOLTIP_MAX_WIDTH` to fit headers without truncation.

use std::path::Path;
use std::time::{Duration, Instant};

use egui::epaint::CornerRadius;
use egui::{
    Area, Color32, Context, Id, Margin, Order, Pos2, Rect, Response, RichText, Sense, Stroke, Ui,
};
use egui_phosphor::regular as icon;
use harutal_core::compaction::{CacheUsage, CompactionPolicy};
use harutal_core::ids::BlockRange;
use harutal_core::skills::skill_finding_doc;

use crate::context_meter::{
    FullCompactionState, cache_hit_percent_text, cache_usage_text, format_count,
};
use crate::inspector::{ContextBarData, paint_context_bar};
use crate::os_theme::{CORNER_RADIUS_PX, HarutalTheme};
use crate::settings::SettingsTab;

/// Initial hover open delay for Layer 0 triggers (`ui-tokens.toml`).
const OPEN_DELAY_LAYER0: Duration = Duration::from_millis(250);
/// Hover open delay for child triggers inside an opened tooltip layer.
const OPEN_DELAY_CHILD: Duration = Duration::from_millis(180);
/// Dwell duration required to lock an opened tooltip layer so it becomes enterable.
const LOCK_DWELL: Duration = Duration::from_millis(450);
/// Maximum time the pointer may remain inside a safe hover triangle without entering the target.
const CORRIDOR_MAX_DWELL: Duration = Duration::from_millis(420);
/// Brief grace before pruning child layers `> d` when hovering back into ancestor layer `d`.
const PRUNE_CHILD_GRACE: Duration = Duration::from_millis(160);
/// Brief grace before auto-dismissing the tooltip chain once the pointer leaves all layers.
const DISMISS_GRACE: Duration = Duration::from_millis(140);
/// Maximum nesting depth of the Paradox tooltip stack (`ui-tokens.toml`).
pub const MAX_TOOLTIP_DEPTH: usize = 3;
/// Minimum tooltip card width in logical pixels (`ui-tokens.toml`).
const TOOLTIP_MIN_WIDTH: f32 = 328.0;
/// Maximum tooltip card width so headers and key-value rows never truncate awkwardly.
const TOOLTIP_MAX_WIDTH: f32 = 420.0;

/// User preference for how Paradox tooltips lock so they can be entered.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TooltipLockMode {
    /// Hover dwell (`450 ms`) fills the top accent bar and locks; middle-click locks immediately.
    #[default]
    DwellAndMiddleClick,
    /// Never auto-locks on timer; middle-click or right-click locks explicitly.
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
    /// Context usage readout in the composer footer and the top-bar Context Tape.
    ContextMeter,
    /// Effective input budget formula `E = W - O - B`.
    EffectiveBudget,
    /// Provider-reported prompt prefix cache hit rate.
    CacheHit,
    /// `SelfCompact` 4-tier thresholds.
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
    /// Context Tape legend: built-in harness prompt segment.
    TapeHarness,
    /// Context Tape legend: user-configured system prompt segment.
    TapeSystem,
    /// Context Tape legend: live compaction summary segments.
    TapeSummary,
    /// Context Tape legend: blocks already served from the provider prompt cache.
    TapeCached,
    /// Context Tape legend: newest uncached block segments.
    TapeRecent,
    /// Timeline user-message card whose original wording was replaced by a compaction summary.
    SourceSummarized(Option<BlockRange>),
    /// Timeline user-message card stored only in an older sealed log segment.
    SourceArchived,
    /// Skill lint or security finding card: static doc code plus severity tone.
    SkillFinding(&'static str, SkillFindingTone),
    /// Summary card for the Skills page issue-count pill.
    SkillIssuesSummary,
    /// Progressive-disclosure concept card linked from skill finding cards.
    SkillProgressiveDisclosure,
}

/// Severity tone of a skill finding tooltip.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SkillFindingTone {
    /// Informational lint finding.
    Info,
    /// Warning-level lint finding.
    Advisory,
    /// Non-blocking security finding.
    Security,
    /// Blocking security finding.
    Blocked,
}

impl SkillFindingTone {
    /// Returns the short label shown in the card header.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Info => "Note",
            Self::Advisory => "Advisory",
            Self::Security => "Security",
            Self::Blocked => "Blocked",
        }
    }
}

/// Action emitted when the user clicks a button or deep-link inside a tooltip.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TooltipAction {
    /// Open Settings directly on the target tab.
    OpenSettings(SettingsTab),
    /// Start host complete compaction (`manual_complete`) from the Context card.
    RequestFullCompaction,
    /// Stop the in-progress compaction from the Context card.
    StopCompaction,
}

/// Live session and configuration values rendered on Layer 1 tooltips.
#[derive(Debug, Clone)]
pub struct TooltipData<'a> {
    /// Exact provider-reported input tokens, if available.
    pub last_input_tokens: Option<u64>,
    /// Exact provider-reported cached input tokens, if available.
    pub last_cached_input_tokens: Option<u64>,
    /// Token-weighted prompt-cache usage over every recorded `usage` event.
    pub session_cache: CacheUsage,
    /// Token-weighted prompt-cache usage since the latest committed compaction.
    pub since_compaction_cache: CacheUsage,
    /// Effective live input budget `E = max(0, W - O - B)`.
    pub effective_input_tokens: u64,
    /// Total model native context window `W`.
    pub context_window: u64,
    /// Effective output reserve `O`.
    pub output_limit_tokens: u64,
    /// Validated compaction policy.
    pub policy: CompactionPolicy,
    /// Whether the session is idle, so host full compaction can start now.
    pub idle: bool,
    /// Progress or last typed outcome of a host full compaction request.
    pub full_compaction: FullCompactionState,
    /// Active summary count.
    pub summaries_count: u32,
    /// Active summary character count.
    pub summaries_chars: u64,
    /// Active provider identifier.
    pub provider: Option<&'a str>,
    /// Active model identifier (wire id).
    pub model: Option<&'a str>,
    /// Effective local display name for the active model (alias or wire-id tail).
    pub model_display: Option<String>,
    /// Active reasoning effort level.
    pub reasoning: Option<&'a str>,
    /// Whether Responses API stateful/autodetect mode is configured.
    pub stateful_responses: bool,
    /// Configured Responses state mode (`autodetect`, `stateless`, or `stateful`).
    pub response_state_mode: &'a str,
    /// Cached `autodetect` resolution (`stateless` or `stateful`), when known.
    pub detected_response_state: Option<&'a str>,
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

/// Preferred placement of a tooltip card relative to its anchor.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TipPlacement {
    /// Below the anchor when it fits, otherwise above (the default for readouts).
    #[default]
    Below,
    /// Beside the anchor — to the right when it fits, otherwise to the left — so the card never
    /// covers the anchor row or the menu the user is picking from.
    Beside,
}

#[derive(Debug, Clone)]
struct TipLayer {
    key: TipId,
    anchor: Rect,
    opened_at: Instant,
    locked: bool,
    last_rect: Rect,
    placement: TipPlacement,
    /// Last pointer coordinate observed on `anchor` for computing the safe hover triangle.
    corridor_origin: Option<Pos2>,
    /// Moment the pointer entered the hover-triangle transit corridor without entering `last_rect`.
    corridor_entered_at: Option<Instant>,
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
    dismiss_at: Option<Instant>,
    prune_to: Option<(usize, Instant)>,
    triggered_this_frame: bool,
    /// Tracks whether a pointer has been observed since the current stack opened so headless
    /// snapshot tests without pointer events keep opened layers visible until dismissed.
    pointer_seen_since_open: bool,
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

    /// Returns whether layer `index` is currently locked (enterable).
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
        self.prune_to = None;
        let popped = self.stack.pop().is_some();
        if self.stack.is_empty() {
            self.dismiss_at = None;
            self.pointer_seen_since_open = false;
        }
        popped
    }

    /// Closes every open tooltip layer.
    pub fn close_all(&mut self) {
        self.pending = None;
        self.dismiss_at = None;
        self.prune_to = None;
        self.pointer_seen_since_open = false;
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
        self.handle_trigger_at_depth(response, key, 0, TipPlacement::Below);
    }

    /// Wires a main-chrome widget response as a Layer-0 trigger whose card opens beside the
    /// anchor (right when it fits, otherwise left) so it never covers a menu row being picked.
    pub fn register_trigger_beside(&mut self, response: &Response, key: TipId) {
        self.handle_trigger_at_depth(response, key, 0, TipPlacement::Beside);
    }

    /// Opens and immediately locks `key` at `depth` (enforcing cycle freedom and `MAX_TOOLTIP_DEPTH`).
    pub fn open_locked(&mut self, key: TipId, anchor: Rect, depth: usize) {
        self.triggered_this_frame = true;
        self.open_at(key, anchor, depth, true, Instant::now(), None);
    }

    fn handle_trigger_at_depth(
        &mut self,
        response: &Response,
        key: TipId,
        depth: usize,
        placement: TipPlacement,
    ) {
        let now = Instant::now();
        let hover_pos = response.hover_pos();
        if response.middle_clicked()
            || (self.mode == TooltipLockMode::ManualOnly && response.secondary_clicked())
        {
            self.triggered_this_frame = true;
            self.open_at_placed(key, response.rect, depth, true, now, hover_pos, placement);
            return;
        }
        if !response.hovered() {
            return;
        }
        self.triggered_this_frame = true;
        self.dismiss_at = None;
        if let Some(existing) = self.stack.get_mut(depth)
            && existing.key == key
        {
            existing.anchor = response.rect;
            if let Some(p) = hover_pos {
                existing.corridor_origin = Some(p);
                existing.corridor_entered_at = None;
            }
            return;
        }
        // While traversing a locked Layer 0's hover triangle toward its card, do not let a
        // neighboring root trigger steal focus.
        if depth == 0
            && let Some(root) = self.stack.first()
            && root.locked
            && let (Some(p), Some(origin)) = (hover_pos, root.corridor_origin)
            && root.last_rect.is_positive()
            && hover_triangle_for_rect(origin, root.last_rect)
                .is_some_and(|tri| point_in_triangle(p, tri))
        {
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
                    self.open_at_placed(
                        key,
                        response.rect,
                        depth,
                        false,
                        now,
                        hover_pos,
                        placement,
                    );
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

    fn open_at(
        &mut self,
        key: TipId,
        anchor: Rect,
        depth: usize,
        force_lock: bool,
        now: Instant,
        origin: Option<Pos2>,
    ) {
        self.open_at_placed(
            key,
            anchor,
            depth,
            force_lock,
            now,
            origin,
            TipPlacement::Below,
        );
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "Layer opening needs anchor geometry, depth, lock state, clock, pointer origin, and placement."
    )]
    fn open_at_placed(
        &mut self,
        key: TipId,
        anchor: Rect,
        depth: usize,
        force_lock: bool,
        now: Instant,
        origin: Option<Pos2>,
        placement: TipPlacement,
    ) {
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
        self.dismiss_at = None;
        self.prune_to = None;
        if let Some(existing) = self.stack.get_mut(depth)
            && existing.key == key
        {
            existing.anchor = anchor;
            existing.placement = placement;
            if let Some(p) = origin {
                existing.corridor_origin = Some(p);
                existing.corridor_entered_at = None;
            }
            if force_lock {
                existing.locked = true;
            }
            return;
        }
        if depth == 0 && self.stack.is_empty() {
            self.pointer_seen_since_open = origin.is_some();
        }
        self.stack.truncate(depth);
        self.stack.push(TipLayer {
            key,
            anchor,
            opened_at: now,
            locked: force_lock,
            last_rect: Rect::NOTHING,
            placement,
            corridor_origin: origin.or_else(|| Some(anchor.center())),
            corridor_entered_at: None,
        });
    }

    /// Renders all open tooltip layers, updates dwell timers and safe hover triangles, and
    /// returns any deep-link action clicked by the user.
    pub fn show(
        &mut self,
        ctx: &Context,
        theme: &HarutalTheme,
        data: &TooltipData<'_>,
    ) -> Option<TooltipAction> {
        self.show_at(ctx, theme, data, Instant::now())
    }

    fn show_at(
        &mut self,
        ctx: &Context,
        theme: &HarutalTheme,
        data: &TooltipData<'_>,
        now: Instant,
    ) -> Option<TooltipAction> {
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

        let pointer_pos = ctx.input(|input| input.pointer.hover_pos());
        if pointer_pos.is_some() {
            self.pointer_seen_since_open = true;
        }
        let primary_clicked = ctx.input(|input| input.pointer.primary_clicked());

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
        let mut child_hover: Option<(TipId, Rect, usize, bool)> = None;

        let count = self.stack.len();
        for depth in 0..count {
            let layer = self.stack[depth].clone();
            let parent_rect = depth
                .checked_sub(1)
                .and_then(|parent| self.stack.get(parent))
                .map(|parent| parent.last_rect)
                .filter(|rect| rect.width() > 40.0 && rect.height() > 40.0);
            let content = build_tip_content(layer.key, data, theme);
            let max_allowed_w = (screen.width() - 24.0).max(220.0);
            let tip_w = compute_tip_width(ctx, theme, &content, max_allowed_w);
            let measured = if layer.last_rect.is_positive() {
                layer.last_rect.size()
            } else {
                egui::vec2(tip_w, 220.0)
            };
            let pos = compute_layer_pos(
                layer.anchor,
                parent_rect,
                depth,
                screen,
                measured,
                layer.placement,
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

                        if let Some(hero) = &content.context_hero {
                            render_context_hero_header(ui, tip_w, hero, data, theme);
                        } else {
                            render_standard_header(ui, tip_w, &content, theme);
                        }
                        paint_hairline(ui, theme.hairline);

                        // Body: live key-value rows + recursive child links + note + deep-links.
                        egui::Frame::new()
                            .inner_margin(Margin::symmetric(12, 8))
                            .show(ui, |ui| {
                                ui.set_min_width(tip_w - 24.0);
                                ui.set_max_width(tip_w - 24.0);
                                ui.spacing_mut().item_spacing.y = 5.0;
                                for row in &content.rows {
                                    if row.divider_before {
                                        ui.add_space(1.0);
                                        paint_hairline(ui, theme.hairline);
                                        ui.add_space(1.0);
                                    }
                                    ui.horizontal(|ui| {
                                        ui.spacing_mut().item_spacing.x = 6.0;
                                        if let Some(swatch) = row.swatch {
                                            paint_swatch(ui, swatch);
                                        }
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

                                if content.settings_jump.is_some() || content.compaction.is_some() {
                                    ui.add_space(4.0);
                                    let mut render_actions = |ui: &mut Ui| {
                                        ui.spacing_mut().item_spacing.x = 6.0;
                                        if let Some((tab, label)) = &content.settings_jump
                                            && ui
                                                .add(
                                                    theme
                                                        .secondary_button(label)
                                                        .with_trailing_icon(icon::ARROW_UP_RIGHT)
                                                        .with_accessible_label(label.as_str()),
                                                )
                                                .clicked()
                                        {
                                            action = Some(TooltipAction::OpenSettings(*tab));
                                        }
                                        if let Some(compaction) = content.compaction
                                            && let Some(compaction_action) =
                                                compaction_control(ui, theme, compaction)
                                        {
                                            action = Some(compaction_action);
                                        }
                                    };
                                    if content.settings_jump.is_some()
                                        && content.compaction.is_some()
                                    {
                                        ui.horizontal(|ui| render_actions(ui));
                                    } else {
                                        ui.horizontal_wrapped(|ui| render_actions(ui));
                                    }
                                }
                            });
                    });
                });

            let rect = area_response.response.rect;
            let prev_rect = self.stack[depth].last_rect;
            self.stack[depth].last_rect = rect;
            if prev_rect == Rect::NOTHING
                && ((rect.width() - tip_w).abs() > 1.0 || (rect.height() - 220.0).abs() > 1.0)
            {
                // First pass measured the real tooltip height; discard so bottom-anchored tooltips
                // appear immediately at their final position without a 1-frame vertical jump.
                ctx.request_discard("paradox tooltip initial placement");
            }
        }

        if let Some(act) = action {
            self.close_all();
            return Some(act);
        }

        // Check if the pointer is actively moving through an existing child's safe hover triangle;
        // while doing so, do not let a sibling link in the parent card hijack the open child.
        if let Some((key, rect, depth, lock)) = child_hover {
            let shielded_by_corridor = !lock
                && pointer_pos.is_some_and(|p| {
                    self.stack.get(depth).is_some_and(|existing| {
                        existing.key != key
                            && existing.locked
                            && existing.last_rect.is_positive()
                            && existing.corridor_origin.is_some_and(|origin| {
                                hover_triangle_for_rect(origin, existing.last_rect)
                                    .is_some_and(|tri| point_in_triangle(p, tri))
                            })
                    })
                });
            if !shielded_by_corridor {
                if lock {
                    self.open_at(key, rect, depth, true, now, pointer_pos);
                } else if let Some(existing) = self.stack.get_mut(depth)
                    && existing.key == key
                {
                    existing.anchor = rect;
                    if let Some(p) = pointer_pos {
                        existing.corridor_origin = Some(p);
                        existing.corridor_entered_at = None;
                    }
                } else {
                    match &self.pending {
                        Some(pending) if pending.key == key && pending.depth == depth => {
                            if now.saturating_duration_since(pending.started_at) >= OPEN_DELAY_CHILD
                            {
                                self.open_at(key, rect, depth, false, now, pointer_pos);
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
        }

        // Compute deepest active layer across cards, active anchors, and recursive hover triangles.
        let mut deepest_active: Option<usize> = None;
        if let Some(p) = pointer_pos {
            for (d, layer) in self.stack.iter_mut().enumerate() {
                let on_anchor = layer.anchor.expand(3.0).contains(p);
                let inside_card = layer.locked
                    && layer.last_rect.is_positive()
                    && layer.last_rect.expand(4.0).contains(p);
                if on_anchor {
                    layer.corridor_origin = Some(p);
                    layer.corridor_entered_at = None;
                    deepest_active = Some(d);
                } else if inside_card {
                    layer.corridor_origin = None;
                    layer.corridor_entered_at = None;
                    deepest_active = Some(d);
                } else if layer.locked
                    && layer.last_rect.is_positive()
                    && let Some(origin) = layer.corridor_origin
                {
                    if hover_triangle_for_rect(origin, layer.last_rect)
                        .is_some_and(|tri| point_in_triangle(p, tri))
                    {
                        let entered = *layer.corridor_entered_at.get_or_insert(now);
                        let elapsed = now.saturating_duration_since(entered);
                        if elapsed <= CORRIDOR_MAX_DWELL {
                            deepest_active = Some(d);
                            ctx.request_repaint_after(
                                CORRIDOR_MAX_DWELL
                                    .saturating_sub(elapsed)
                                    .min(Duration::from_millis(50)),
                            );
                        } else {
                            layer.corridor_origin = None;
                            layer.corridor_entered_at = None;
                        }
                    } else {
                        layer.corridor_origin = None;
                        layer.corridor_entered_at = None;
                    }
                }
            }
            if deepest_active.is_none() && self.triggered_this_frame {
                deepest_active = Some(0);
            }
        } else if !self.pointer_seen_since_open {
            // Headless tests / programmatic opens without pointer movement stay open until
            // explicitly dismissed or a pointer arrives.
            return None;
        }

        // Clicking outside the tooltip stack closes all layers immediately.
        if primary_clicked && deepest_active.is_none() {
            self.close_all();
            return None;
        }

        if let Some(active_depth) = deepest_active {
            self.dismiss_at = None;
            let desired_len = active_depth + 1;
            if desired_len < self.stack.len() {
                // Pointer returned to an ancestor layer outside deeper child anchors/triangles:
                // prune deeper children after a brief grace period.
                match self.prune_to {
                    Some((target_len, deadline)) if target_len == desired_len => {
                        if now >= deadline {
                            self.stack.truncate(desired_len);
                            self.prune_to = None;
                        } else {
                            ctx.request_repaint_after(deadline.saturating_duration_since(now));
                        }
                    }
                    _ => {
                        self.prune_to = Some((desired_len, now + PRUNE_CHILD_GRACE));
                        ctx.request_repaint_after(PRUNE_CHILD_GRACE);
                    }
                }
            } else {
                self.prune_to = None;
            }
        } else {
            self.prune_to = None;
            match self.dismiss_at {
                None => {
                    self.dismiss_at = Some(now + DISMISS_GRACE);
                    ctx.request_repaint_after(DISMISS_GRACE);
                }
                Some(deadline) if now >= deadline => {
                    self.close_all();
                }
                Some(deadline) => {
                    ctx.request_repaint_after(deadline.saturating_duration_since(now));
                }
            }
        }

        None
    }
}

/// Computes the exact silhouette hover triangle from `origin` to `target` (expanded by 6 px for
/// forgiving cursor entry) across all 8 surrounding octants. Returns `None` if `origin` is already
/// inside the expanded target.
fn hover_triangle_for_rect(origin: Pos2, target: Rect) -> Option<[Pos2; 3]> {
    let t = target.expand(6.0);
    if t.contains(origin) {
        return None;
    }
    let tl = t.left_top();
    let tr = t.right_top();
    let br = t.right_bottom();
    let bl = t.left_bottom();

    let (c1, c2) = if origin.y < t.top() {
        if origin.x < t.left() {
            (bl, tr)
        } else if origin.x > t.right() {
            (tl, br)
        } else {
            (tl, tr)
        }
    } else if origin.y > t.bottom() {
        if origin.x < t.left() {
            (tl, br)
        } else if origin.x > t.right() {
            (tr, bl)
        } else {
            (bl, br)
        }
    } else if origin.x < t.left() {
        (tl, bl)
    } else {
        (tr, br)
    };
    Some([origin, c1, c2])
}

/// Returns `true` when `p` lies inside (or on the boundary of) triangle `[a, b, c]`.
fn point_in_triangle(p: Pos2, [a, b, c]: [Pos2; 3]) -> bool {
    let cross = |u: Pos2, v: Pos2, w: Pos2| (v.x - u.x) * (w.y - u.y) - (v.y - u.y) * (w.x - u.x);
    let d1 = cross(a, b, p);
    let d2 = cross(b, c, p);
    let d3 = cross(c, a, p);
    let has_neg = d1 < -1e-3 || d2 < -1e-3 || d3 < -1e-3;
    let has_pos = d1 > 1e-3 || d2 > 1e-3 || d3 > 1e-3;
    !(has_neg && has_pos)
}

#[derive(Clone, Copy)]
enum RowSwatch {
    Filled(Color32),
    Outline(Color32),
}

struct ContextHeroHeader {
    percent: String,
    subtitle: String,
    fraction: String,
}

struct TipRow {
    label: String,
    value: String,
    child_tip: Option<TipId>,
    swatch: Option<RowSwatch>,
    divider_before: bool,
}

/// Host full-compaction control offered by a Paradox card.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TipCompaction {
    /// Start host complete compaction (only while the session is idle).
    Run {
        /// Whether the session is idle and can compact now.
        enabled: bool,
    },
    /// Stop the running compaction.
    Stop,
}

/// Renders the host full-compaction control, drawing it once and returning only on click.
fn compaction_control(
    ui: &mut Ui,
    theme: &HarutalTheme,
    compaction: TipCompaction,
) -> Option<TooltipAction> {
    match compaction {
        TipCompaction::Run { enabled } => ui
            .add_enabled(enabled, theme.secondary_button("Run full compaction"))
            .clicked()
            .then_some(TooltipAction::RequestFullCompaction),
        TipCompaction::Stop => ui
            .add(theme.danger_button("Stop compaction"))
            .clicked()
            .then_some(TooltipAction::StopCompaction),
    }
}

struct TipContent {
    title: String,
    value: Option<String>,
    context_hero: Option<ContextHeroHeader>,
    rows: Vec<TipRow>,
    note: String,
    settings_jump: Option<(SettingsTab, String)>,
    compaction: Option<TipCompaction>,
}

fn compute_tip_width(
    ctx: &Context,
    theme: &HarutalTheme,
    content: &TipContent,
    max_allowed_w: f32,
) -> f32 {
    let mut needed = TOOLTIP_MIN_WIDTH;
    ctx.fonts_mut(|fonts| {
        let title_font = egui::FontId::proportional(theme.body_px());
        let meta_mono = egui::FontId::monospace(theme.meta_px());
        let meta_ui = egui::FontId::proportional(theme.meta_px());

        if let Some(hero) = &content.context_hero {
            let pct_w = fonts
                .layout_no_wrap(
                    hero.percent.clone(),
                    egui::FontId::monospace(theme.body_px() + 2.0),
                    theme.tip_fg,
                )
                .size()
                .x;
            let sub_w = fonts
                .layout_no_wrap(hero.subtitle.clone(), meta_ui.clone(), theme.fg_muted)
                .size()
                .x;
            let frac_w = fonts
                .layout_no_wrap(hero.fraction.clone(), meta_mono.clone(), theme.fg_sec)
                .size()
                .x;
            needed = needed.max(pct_w + sub_w + frac_w + 48.0);
        } else {
            let title_w = fonts
                .layout_no_wrap(content.title.clone(), title_font, theme.tip_fg)
                .size()
                .x;
            let val_w = content
                .value
                .as_deref()
                .filter(|val| val.chars().count() <= 20)
                .map_or(0.0, |val| {
                    fonts
                        .layout_no_wrap(val.to_owned(), meta_mono.clone(), theme.fg_muted)
                        .size()
                        .x
                        + 16.0
                });
            // Reserve 28 px horizontal padding + 10 px strong-font safety margin.
            needed = needed.max(title_w + val_w + 38.0);
        }

        for row in &content.rows {
            let lbl_w = fonts
                .layout_no_wrap(row.label.clone(), meta_ui.clone(), theme.fg_muted)
                .size()
                .x;
            let val_w = fonts
                .layout_no_wrap(row.value.clone(), meta_mono.clone(), theme.tip_fg)
                .size()
                .x;
            let swatch_w = if row.swatch.is_some() { 16.0 } else { 0.0 };
            let link_pad = if row.child_tip.is_some() { 8.0 } else { 0.0 };
            needed = needed.max(swatch_w + lbl_w + val_w + link_pad + 44.0);
        }

        // Reserve enough width to keep the dual Context card actions (`Compaction settings` +
        // `Run full compaction`) on one horizontal row instead of stacking narrow buttons.
        let action_font = egui::FontId::proportional(theme.body_px());
        let mut actions_w = 0.0_f32;
        let mut action_count = 0_usize;
        if let Some((_, label)) = &content.settings_jump {
            let text_w = fonts
                .layout_no_wrap(label.clone(), action_font.clone(), theme.fg)
                .size()
                .x;
            actions_w += text_w + 16.0 + 14.0;
            action_count += 1;
        }
        if let Some(compaction) = content.compaction {
            let label = match compaction {
                TipCompaction::Run { .. } => "Run full compaction",
                TipCompaction::Stop => "Stop compaction",
            };
            let text_w = fonts
                .layout_no_wrap(label.to_owned(), action_font, theme.fg)
                .size()
                .x;
            actions_w += text_w + 16.0;
            action_count += 1;
        }
        if action_count > 0 {
            let gap = if action_count > 1 { 6.0 } else { 0.0 };
            needed = needed.max(actions_w + gap + 24.0);
        }
    });
    needed.min(TOOLTIP_MAX_WIDTH).min(max_allowed_w)
}

fn render_standard_header(ui: &mut Ui, tip_w: f32, content: &TipContent, theme: &HarutalTheme) {
    let inline_value = content
        .value
        .as_deref()
        .filter(|val| val.chars().count() <= 20);
    let subtitle_value = content
        .value
        .as_deref()
        .filter(|val| val.chars().count() > 20);
    egui::Frame::new()
        .inner_margin(Margin::symmetric(12, 8))
        .show(ui, |ui| {
            let inner_w = tip_w - 24.0;
            ui.set_min_width(inner_w);
            ui.set_max_width(inner_w);
            egui::Sides::new().shrink_left().show(
                ui,
                |ui| {
                    ui.add(
                        egui::Label::new(
                            RichText::new(&content.title).strong().color(theme.tip_fg),
                        )
                        .truncate(),
                    );
                },
                |ui| {
                    if let Some(val) = inline_value {
                        ui.label(RichText::new(val).monospace().small().color(theme.fg_muted));
                    }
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
}

fn render_context_hero_header(
    ui: &mut Ui,
    tip_w: f32,
    hero: &ContextHeroHeader,
    data: &TooltipData<'_>,
    theme: &HarutalTheme,
) {
    egui::Frame::new()
        .inner_margin(Margin::symmetric(12, 9))
        .show(ui, |ui| {
            let inner_w = tip_w - 24.0;
            ui.set_min_width(inner_w);
            ui.set_max_width(inner_w);
            ui.spacing_mut().item_spacing.y = 7.0;
            egui::Sides::new().shrink_left().show(
                ui,
                |ui| {
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 5.0;
                        ui.label(
                            RichText::new(&hero.percent)
                                .monospace()
                                .strong()
                                .size(theme.body_px() + 2.0)
                                .color(theme.tip_fg),
                        );
                        ui.label(RichText::new(&hero.subtitle).small().color(theme.fg_muted));
                    });
                },
                |ui| {
                    ui.label(
                        RichText::new(&hero.fraction)
                            .monospace()
                            .small()
                            .color(theme.fg_sec),
                    );
                },
            );
            paint_context_bar(
                ui,
                inner_w,
                6.0,
                ContextBarData {
                    context_window: data.context_window,
                    effective_input_tokens: data.effective_input_tokens,
                    last_input_tokens: data.last_input_tokens,
                    last_cached_input_tokens: data.last_cached_input_tokens,
                },
                &data.policy,
                theme,
            );
        });
}

fn paint_swatch(ui: &mut Ui, swatch: RowSwatch) {
    let (rect, _) = ui.allocate_exact_size(egui::vec2(8.0, 8.0), Sense::hover());
    match swatch {
        RowSwatch::Filled(color) => {
            ui.painter().rect_filled(rect, 2.0, color);
        }
        RowSwatch::Outline(color) => {
            ui.painter()
                .rect_stroke(rect, 2.0, Stroke::new(1.0, color), egui::StrokeKind::Inside);
        }
    }
}

fn plain_row(
    label: impl Into<String>,
    value: impl Into<String>,
    child_tip: Option<TipId>,
) -> TipRow {
    TipRow {
        label: label.into(),
        value: value.into(),
        child_tip,
        swatch: None,
        divider_before: false,
    }
}

fn build_tip_content(key: TipId, data: &TooltipData<'_>, theme: &HarutalTheme) -> TipContent {
    let t = data.policy.thresholds;
    let w = data.context_window.max(1);
    let e = data.effective_input_tokens;
    let resolved = t.tier_thresholds(w, e);
    match key {
        TipId::ContextMeter => {
            let (pct, subtitle) = match data.last_input_tokens {
                Some(tokens) => (
                    format!("{:.1}%", tokens as f64 / w as f64 * 100.0),
                    "of context".to_owned(),
                ),
                None => ("—".to_owned(), "unmeasured".to_owned()),
            };
            let fraction = format!(
                "{} / {}",
                data.last_input_tokens
                    .map_or_else(|| "—".to_owned(), format_count),
                format_count(w),
            );
            let cached_str = match (data.last_input_tokens, data.last_cached_input_tokens) {
                (Some(inp), Some(cached)) if inp > 0 => format!(
                    "{} ({:.1}%)",
                    format_count(cached),
                    cached as f64 / inp as f64 * 100.0
                ),
                (_, Some(cached)) => format_count(cached),
                _ => "—".to_owned(),
            };
            let uncached_str = match (data.last_input_tokens, data.last_cached_input_tokens) {
                (Some(inp), Some(cached)) if inp > 0 => {
                    let uncached = inp.saturating_sub(cached);
                    format!(
                        "{} ({:.1}%)",
                        format_count(uncached),
                        uncached as f64 / inp as f64 * 100.0
                    )
                }
                (Some(inp), None) => format_count(inp),
                _ => "—".to_owned(),
            };
            let live_avail = match data.last_input_tokens {
                Some(inp) => format!(
                    "{} / {}",
                    format_count(e.saturating_sub(inp)),
                    format_count(e)
                ),
                None => format_count(e),
            };
            let reserve = w.saturating_sub(e);
            let uncached_color = match data.last_input_tokens {
                Some(tokens) if tokens >= resolved.complete => theme.danger,
                Some(tokens) if tokens >= resolved.hard_push => theme.warn,
                _ => theme.accent,
            };
            let reserve_swatch =
                Color32::from_rgba_unmultiplied(theme.fg.r(), theme.fg.g(), theme.fg.b(), 110);
            TipContent {
                title: "Context usage".to_owned(),
                value: Some(pct.clone()),
                context_hero: Some(ContextHeroHeader {
                    percent: pct,
                    subtitle,
                    fraction,
                }),
                rows: vec![
                    TipRow {
                        label: "Cached prefix".to_owned(),
                        value: cached_str,
                        child_tip: Some(TipId::CacheHit),
                        swatch: Some(RowSwatch::Filled(theme.pos)),
                        divider_before: false,
                    },
                    TipRow {
                        label: "Uncached input".to_owned(),
                        value: uncached_str,
                        child_tip: None,
                        swatch: Some(RowSwatch::Filled(uncached_color)),
                        divider_before: false,
                    },
                    TipRow {
                        label: "Live context available".to_owned(),
                        value: live_avail,
                        child_tip: Some(TipId::EffectiveBudget),
                        swatch: Some(RowSwatch::Outline(theme.fg_muted)),
                        divider_before: false,
                    },
                    TipRow {
                        label: "Output + margin reserve".to_owned(),
                        value: format_count(reserve),
                        child_tip: Some(TipId::EffectiveBudget),
                        swatch: Some(RowSwatch::Filled(reserve_swatch)),
                        divider_before: false,
                    },
                    TipRow {
                        label: "Thresholds".to_owned(),
                        value: format!(
                            "{} / {} / {} / {}",
                            t.reminder.short_label(),
                            t.hard_push.short_label(),
                            t.enforce.short_label(),
                            t.complete.short_label(),
                        ),
                        child_tip: Some(TipId::CompactionTiers),
                        swatch: None,
                        divider_before: true,
                    },
                    plain_row(
                        "Summaries",
                        format!(
                            "{} ({} chars)",
                            data.summaries_count,
                            format_count(data.summaries_chars)
                        ),
                        None,
                    ),
                    TipRow {
                        label: "Instructions".to_owned(),
                        value: if data.agents_md_files.is_empty() {
                            "none loaded".to_owned()
                        } else {
                            format!("{} chars", format_count(data.agents_md_chars as u64))
                        },
                        child_tip: Some(TipId::AgentsMd),
                        swatch: None,
                        divider_before: false,
                    },
                ],
                note: {
                    let base = "Exact provider usage only.";
                    match &data.full_compaction {
                        FullCompactionState::Finished(outcome) => {
                            format!("{base} {}", outcome.message())
                        }
                        FullCompactionState::InProgress => {
                            format!("{base} Full compaction is running.")
                        }
                        FullCompactionState::Idle => base.to_owned(),
                    }
                },
                settings_jump: Some((SettingsTab::Compaction, "Compaction settings".to_owned())),
                compaction: Some(match &data.full_compaction {
                    FullCompactionState::InProgress => TipCompaction::Stop,
                    FullCompactionState::Idle | FullCompactionState::Finished(_) => {
                        TipCompaction::Run {
                            enabled: data.idle,
                        }
                    }
                }),
            }
        }
        TipId::EffectiveBudget => TipContent {
            title: "Live input budget".to_owned(),
            value: Some("E = W − O − B".to_owned()),
            context_hero: None,
            rows: vec![
                plain_row("Context window (W)", format_count(data.context_window), None),
                plain_row(
                    "Output reserve (O)",
                    format_count(data.output_limit_tokens),
                    None,
                ),
                plain_row(
                    "Safety margin (B)",
                    format_count(data.policy.safety_margin_tokens),
                    None,
                ),
                plain_row(
                    "Live input budget (E)",
                    format_count(data.effective_input_tokens),
                    None,
                ),
            ],
            note: if e == 0 {
                "No effective input budget: output reserve plus safety margin fills W. Lower agent.output_limit_tokens or raise the model context_window / max_output_tokens in Settings before sending."
                    .to_owned()
            } else {
                "Context usage and % thresholds count toward W (1,000,000 baseline); resolved thresholds cap at E."
                    .to_owned()
            },
            settings_jump: Some((SettingsTab::Compaction, "Edit limits".to_owned())),
            compaction: None,
        },
        TipId::CacheHit => {
            let session_pct = cache_hit_percent_text(&data.session_cache);
            let since_pct = cache_hit_percent_text(&data.since_compaction_cache);
            let uncached = match (data.last_input_tokens, data.last_cached_input_tokens) {
                (Some(inp), Some(cached)) => format_count(inp.saturating_sub(cached)),
                _ => "—".to_owned(),
            };
            TipContent {
                title: "Prompt prefix cache".to_owned(),
                value: session_pct.clone(),
                context_hero: None,
                rows: vec![
                    plain_row(
                        "Session cumulative",
                        cache_usage_text(&data.session_cache),
                        None,
                    ),
                    plain_row(
                        "Since compaction",
                        if since_pct.is_some() {
                            cache_usage_text(&data.since_compaction_cache)
                        } else {
                            "—".to_owned()
                        },
                        None,
                    ),
                    plain_row(
                        "Latest request",
                        match (data.last_input_tokens, data.last_cached_input_tokens) {
                            (Some(inp), Some(cached)) if inp > 0 => {
                                let latest = CacheUsage {
                                    input_tokens: inp,
                                    cached_input_tokens: cached.min(inp),
                                    requests: 1,
                                };
                                cache_usage_text(&latest)
                            }
                            _ => "—".to_owned(),
                        },
                        None,
                    ),
                    plain_row("Uncached tail", uncached, None),
                    plain_row("Cache reset", "On compaction", Some(TipId::CompactionTiers)),
                ],
                note: "Rates are token-weighted sums over provider-reported usage; requests without cache telemetry are excluded. A committed compaction resets the since-compaction rate."
                    .to_owned(),
                settings_jump: Some((
                    SettingsTab::Providers,
                    "Provider settings".to_owned(),
                )),
                compaction: None,
            }
        }
        TipId::CompactionTiers => TipContent {
            title: "SelfCompact thresholds".to_owned(),
            value: Some("4 tiers".to_owned()),
            context_hero: None,
            rows: vec![
                plain_row(
                    format!("Soft ({}) — Reminder", t.reminder.short_label()),
                    format_count(resolved.reminder),
                    None,
                ),
                plain_row(
                    format!("Hard ({}) — Stronger push", t.hard_push.short_label()),
                    format_count(resolved.hard_push),
                    None,
                ),
                plain_row(
                    format!("Enforce ({}) — Audit + follow-up", t.enforce.short_label()),
                    format_count(resolved.enforce),
                    None,
                ),
                plain_row(
                    format!("Complete ({}) — Host fallback", t.complete.short_label()),
                    format_count(resolved.complete),
                    None,
                ),
            ],
            note: {
                let capped = t.capped_tiers(w, e);
                if capped.is_empty() {
                    "Accepts % of native context W or exact token counts. Resolved triggers cap at live budget E."
                        .to_owned()
                } else if capped.len() == 4 {
                    format!(
                        "All four tiers collapsed to live budget E = {}. Raise the context window or lower the output reserve in Settings.",
                        format_count(e)
                    )
                } else {
                    format!(
                        "{} tier(s) collapsed to live budget E = {}. Raise the context window or lower the output reserve in Settings.",
                        capped.len(),
                        format_count(e)
                    )
                }
            },
            settings_jump: Some((SettingsTab::Compaction, "Adjust thresholds".to_owned())),
            compaction: None,
        },
        TipId::ResponseState => {
            let display = data
                .model_display
                .clone()
                .or_else(|| data.model.map(str::to_owned));
            let mut rows = vec![
                plain_row("Reasoning", data.reasoning.unwrap_or("default"), None),
                plain_row(
                    "Responses state",
                    match data.response_state_mode {
                        "stateful" => "stateful",
                        "autodetect" => match data.detected_response_state {
                            Some("stateful") => "stateful (validated)",
                            Some("stateless") => "stateless (autodetected)",
                            _ => "autodetect (starts stateful; probes before the first request)",
                        },
                        _ => "stateless",
                    },
                    None,
                ),
            ];
            if let (Some(shown), Some(model)) = (display.as_deref(), data.model)
                && shown != model
            {
                rows.push(plain_row("Wire model id", model, None));
            }
            TipContent {
                title: data.provider.unwrap_or("Provider").to_owned(),
                value: display,
                context_hero: None,
                rows,
                note: "Configure endpoint, wire protocol, and response state in Provider settings."
                    .to_owned(),
                settings_jump: Some((
                    SettingsTab::Providers,
                    "Provider settings".to_owned(),
                )),
                compaction: None,
            }
        }
        TipId::AgentsMd => {
            let files = if data.agents_md_files.is_empty() {
                "none".to_owned()
            } else {
                data.agents_md_files.join(", ")
            };
            TipContent {
                title: "Workspace instructions".to_owned(),
                value: Some(format!("{} chars", format_count(data.agents_md_chars as u64))),
                context_hero: None,
                rows: vec![
                    plain_row("Files", files, None),
                    plain_row("Refresh rule", "On head absorption", Some(TipId::HeadAbsorption)),
                ],
                note: "Pinned after the system prompt and re-checked automatically if block 0 is compacted."
                    .to_owned(),
                settings_jump: Some((SettingsTab::Agent, "Agent settings".to_owned())),
                compaction: None,
            }
        }
        TipId::HeadAbsorption => TipContent {
            title: "Head absorption".to_owned(),
            value: Some("block 0".to_owned()),
            context_hero: None,
            rows: vec![
                plain_row(
                    "Protected",
                    "System & active turn",
                    Some(TipId::ProtectedBoundary),
                ),
                plain_row("Originals", "Preserved in log", None),
            ],
            note: "Originals remain intact in events.jsonl and readable through context.recall."
                .to_owned(),
            settings_jump: None,
            compaction: None,
        },
        TipId::ProtectedBoundary => TipContent {
            title: "Protected boundary".to_owned(),
            value: Some("Active turn".to_owned()),
            context_hero: None,
            rows: vec![
                plain_row("Rule", "Cannot cross active user msg", None),
                plain_row("On rejection", "0 events written", None),
            ],
            note: "Rejections name the exact split so earlier and later spans can compact separately."
                .to_owned(),
            settings_jump: None,
            compaction: None,
        },
        TipId::ExactGrant => TipContent {
            title: "Session approval scope".to_owned(),
            value: Some("Exact match".to_owned()),
            context_hero: None,
            rows: vec![
                plain_row("Matches", "Tool + exact args + cwd", None),
                plain_row("Cleared on", "Mode change or exit", None),
            ],
            note: "Never grants prefixes or wildcards, and never overrides hard policy denials."
                .to_owned(),
            settings_jump: Some((
                SettingsTab::Permissions,
                "Permission settings".to_owned(),
            )),
            compaction: None,
        },
        TipId::DangerMode => TipContent {
            title: "danger-full-access".to_owned(),
            value: None,
            context_hero: None,
            rows: vec![
                plain_row("Shell commands", "No approval", None),
                plain_row("Outside workspace", "Allowed", None),
                plain_row(".git writes", "Still denied", None),
            ],
            note: "Every tool call runs without an approval prompt. Use only in isolated workspaces."
                .to_owned(),
            settings_jump: None,
            compaction: None,
        },
        TipId::Workspace => TipContent {
            title: "Workspace".to_owned(),
            value: Some(format!("{} sessions", data.session_count)),
            context_hero: None,
            rows: vec![plain_row(
                "Path",
                data.workspace_path
                    .map_or_else(|| "none".to_owned(), |p| p.display().to_string()),
                None,
            )],
            note: "Click to open another project directory through the system folder picker."
                .to_owned(),
            settings_jump: Some((SettingsTab::DataAbout, "Storage & data".to_owned())),
            compaction: None,
        },
        TipId::ImageAttach => TipContent {
            title: "Attach images".to_owned(),
            value: Some("PNG, JPEG, WebP".to_owned()),
            context_hero: None,
            rows: vec![
                plain_row(
                    "Per image",
                    crate::composer::format_byte_size(data.max_image_bytes),
                    None,
                ),
                plain_row(
                    "Per message",
                    format!(
                        "{} max ({})",
                        data.max_images_per_message,
                        crate::composer::format_byte_size(data.max_message_image_bytes)
                    ),
                    None,
                ),
            ],
            note: "Images are validated when attached; oversized or unsupported files are rejected before sending."
                .to_owned(),
            settings_jump: Some((SettingsTab::Limits, "Media limits".to_owned())),
            compaction: None,
        },
        TipId::TapeHarness => TipContent {
            title: "Harness prompt".to_owned(),
            value: Some("before block 0".to_owned()),
            context_hero: None,
            rows: vec![
                plain_row("Contents", "Harness instructions + Python SDK", None),
                plain_row("Origin", "harutal-agent", None),
                plain_row("Read verbatim", "Click the Harness legend", None),
            ],
            note: "Generated in the first system message of every request and never compacted away."
                .to_owned(),
            settings_jump: None,
            compaction: None,
        },
        TipId::TapeSystem => TipContent {
            title: "System prompt".to_owned(),
            value: Some("agent.system_prompt".to_owned()),
            context_hero: None,
            rows: vec![
                plain_row("Contents", "Your own instructions", None),
                plain_row("Placement", "After the workspace instructions", None),
                plain_row("Read verbatim", "Click the System legend", None),
            ],
            note: "Optional prompt stored in config; empty until you write one in Agent settings."
                .to_owned(),
            settings_jump: Some((SettingsTab::Agent, "Agent settings".to_owned())),
            compaction: None,
        },
        TipId::TapeSummary => TipContent {
            title: "Compaction summary".to_owned(),
            value: Some(format!("{} live", data.summaries_count)),
            context_hero: None,
            rows: vec![
                plain_row("Replaces", "Compacted blocks", None),
                plain_row("Stays in prompt", format!("{} chars", format_count(data.summaries_chars)), None),
                plain_row("Jump", "Click a hatched segment", None),
            ],
            note: "Summaries are new log events that shadow the blocks they replaced; originals stay readable through context.recall."
                .to_owned(),
            settings_jump: Some((SettingsTab::Compaction, "Compaction settings".to_owned())),
            compaction: None,
        },
        TipId::TapeCached => TipContent {
            title: "Cached prefix".to_owned(),
            value: Some(
                cache_hit_percent_text(&data.session_cache).unwrap_or_else(|| "—".to_owned()),
            ),
            context_hero: None,
            rows: vec![
                plain_row("Blocks", "Already in the provider cache", None),
                plain_row(
                    "Session cache",
                    cache_hit_percent_text(&data.session_cache).unwrap_or_else(|| "—".to_owned()),
                    Some(TipId::CacheHit),
                ),
                plain_row("Jump", "Click a segment", None),
            ],
            note: "Cached blocks are re-read cheaply; a compaction or model switch resets the cached prefix."
                .to_owned(),
            settings_jump: Some((SettingsTab::Providers, "Provider settings".to_owned())),
            compaction: None,
        },
        TipId::TapeRecent => TipContent {
            title: "Uncached tail".to_owned(),
            value: Some("newest blocks".to_owned()),
            context_hero: None,
            rows: vec![
                plain_row("Blocks", "Newest completed blocks", None),
                plain_row("Cost", "Re-read uncached every request", None),
                plain_row("Jump", "Click a segment", None),
            ],
            note: "The newest blocks are not cached yet; they become part of the cached prefix on the next request."
                .to_owned(),
            settings_jump: None,
            compaction: None,
        },
        TipId::SourceSummarized(block_range) => {
            let range_text = block_range.map_or_else(
                || "range unknown".to_owned(),
                |range| {
                    format!(
                        "summary block {}–{}",
                        range.from.as_u64(),
                        range.to.as_u64()
                    )
                },
            );
            let range_clause = block_range.map_or_else(
                || "the compacted blocks".to_owned(),
                |range| {
                    format!(
                        "summary block {}–{}",
                        range.from.as_u64(),
                        range.to.as_u64()
                    )
                },
            );
            TipContent {
                title: "Summarized user source".to_owned(),
                value: Some(range_text.clone()),
                context_hero: None,
                rows: vec![
                    plain_row("State", "summarized", None),
                    plain_row("Summary range", range_text, None),
                    plain_row("Model sees", "summary only", None),
                ],
                note: format!(
                    "Compaction replaced this message with a summary of {range_clause}, so the model no longer sees the exact original wording. Click to inspect the verbatim redacted text or Stage reattach."
                ),
                settings_jump: None,
                compaction: None,
            }
        }
        TipId::SourceArchived => TipContent {
            title: "Archived user source".to_owned(),
            value: Some("sealed history".to_owned()),
            context_hero: None,
            rows: vec![
                plain_row("State", "archived", None),
                plain_row("Location", "older sealed log segment", None),
                plain_row("Active checkpoint", "not included", None),
            ],
            note: "This message moved into an older sealed log segment outside the active checkpoint. Click to read the verbatim redacted text from sealed history or Stage reattach."
                .to_owned(),
            settings_jump: None,
            compaction: None,
        },
        TipId::SkillFinding(code, tone) => {
            let doc = skill_finding_doc(code);
            let title = doc.map_or("Skill issue", |doc| doc.title);
            let explanation = doc.map_or(
                "This skill has an advisory finding that needs review.",
                |doc| doc.explanation,
            );
            let fix = doc.map_or(
                "Open the skill bundle and fix the finding, or remove the skill if it is no longer needed.",
                |doc| doc.fix,
            );
            TipContent {
                title: title.to_owned(),
                value: Some(tone.label().to_owned()),
                context_hero: None,
                rows: vec![
                    plain_row("Check", code.to_owned(), None),
                    plain_row(
                        "Concept",
                        "Progressive disclosure",
                        Some(TipId::SkillProgressiveDisclosure),
                    ),
                ],
                note: format!("{explanation} Fix: {fix}"),
                settings_jump: None,
                compaction: None,
            }
        }
        TipId::SkillIssuesSummary => TipContent {
            title: "Skill issues".to_owned(),
            value: Some("Review".to_owned()),
            context_hero: None,
            rows: vec![
                plain_row("Advisory", "Lint suggestions", None),
                plain_row("Security", "Scan findings", None),
                plain_row("Where", "Skills page only", None),
            ],
            note: "Skill issues stay on the Skills page instead of the Warnings drawer. Expand the card and hover an issue to see what it means and how to fix it."
                .to_owned(),
            settings_jump: None,
            compaction: None,
        },
        TipId::SkillProgressiveDisclosure => TipContent {
            title: "Progressive disclosure".to_owned(),
            value: Some("3 tiers".to_owned()),
            context_hero: None,
            rows: vec![
                plain_row("Catalog", "name + description", None),
                plain_row("Body", "SKILL.md on use", None),
                plain_row("Depth", "references/, scripts/, assets/", None),
            ],
            note: "Keep the routing signal in the description, the workflow in SKILL.md, and long detail in linked reference files that load only when needed."
                .to_owned(),
            settings_jump: None,
            compaction: None,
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

fn paint_hairline(ui: &mut Ui, color: Color32) {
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
    placement: TipPlacement,
) -> Pos2 {
    let w = if measured.x > 40.0 {
        measured.x
    } else {
        TOOLTIP_MIN_WIDTH
    };
    let h = if measured.y > 40.0 { measured.y } else { 220.0 };
    if depth == 0 && placement == TipPlacement::Beside {
        // Open beside the anchor (right when it fits, otherwise left) so the card never covers
        // the anchor row or the open menu the user is picking from.
        let right = anchor.right() + 8.0;
        let left = if right + w <= screen.right() - 12.0 {
            right
        } else {
            let left_candidate = anchor.left() - w - 8.0;
            if left_candidate >= screen.left() + 12.0 {
                left_candidate
            } else {
                (screen.right() - w - 12.0).max(screen.left() + 12.0)
            }
        };
        let top = (anchor.center().y - h * 0.5).clamp(
            screen.top() + 8.0,
            (screen.bottom() - h - 12.0).max(screen.top() + 8.0),
        );
        return Pos2::new(left, top);
    }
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

    fn sample_data<'a>(policy: CompactionPolicy) -> TooltipData<'a> {
        TooltipData {
            last_input_tokens: Some(276_592),
            last_cached_input_tokens: Some(276_044),
            session_cache: CacheUsage {
                input_tokens: 1_500_000,
                cached_input_tokens: 1_400_000,
                requests: 4,
            },
            since_compaction_cache: CacheUsage {
                input_tokens: 276_592,
                cached_input_tokens: 276_044,
                requests: 1,
            },
            effective_input_tokens: 869_952,
            context_window: 1_000_000,
            output_limit_tokens: 128_000,
            policy,
            idle: true,
            full_compaction: FullCompactionState::Idle,
            summaries_count: 2,
            summaries_chars: 23_095,
            provider: Some("mock"),
            model: Some("mock-model"),
            model_display: Some("mock-model".to_owned()),
            reasoning: Some("default"),
            stateful_responses: true,
            response_state_mode: "stateful",
            detected_response_state: Some("stateful"),
            agents_md_files: Vec::new(),
            agents_md_chars: 0,
            workspace_path: None,
            session_count: 1,
            max_image_bytes: 10 * 1024 * 1024,
            max_images_per_message: 10,
            max_message_image_bytes: 32 * 1024 * 1024,
        }
    }

    #[test]
    fn response_state_card_reports_autodetect_before_send_and_cached_fallback_after() {
        let theme = HarutalTheme::breeze_dark();
        let mut data = sample_data(CompactionPolicy::default());
        data.response_state_mode = "autodetect";
        data.detected_response_state = None;
        let before = build_tip_content(TipId::ResponseState, &data, &theme);
        let row = before
            .rows
            .iter()
            .find(|row| row.label == "Responses state")
            .expect("Responses state row");
        assert!(
            row.value.contains("autodetect")
                && row.value.contains("probes before the first request"),
            "before the first send the card names autodetect and its probe: {}",
            row.value
        );
        data.detected_response_state = Some("stateless");
        let after = build_tip_content(TipId::ResponseState, &data, &theme);
        let row = after
            .rows
            .iter()
            .find(|row| row.label == "Responses state")
            .expect("Responses state row");
        assert_eq!(row.value, "stateless (autodetected)");
        data.detected_response_state = Some("stateful");
        let validated = build_tip_content(TipId::ResponseState, &data, &theme);
        let row = validated
            .rows
            .iter()
            .find(|row| row.label == "Responses state")
            .expect("Responses state row");
        assert_eq!(row.value, "stateful (validated)");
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
    fn beside_placement_opens_right_or_left_without_covering_the_anchor_row() {
        let screen = Rect::from_min_size(Pos2::ZERO, egui::vec2(1000.0, 700.0));
        let measured = egui::vec2(360.0, 200.0);
        let mid = Rect::from_min_size(Pos2::new(120.0, 300.0), egui::vec2(180.0, 22.0));
        let right = compute_layer_pos(mid, None, 0, screen, measured, TipPlacement::Beside);
        assert!(
            right.x >= mid.right(),
            "card opens to the right when it fits: {right:?}"
        );
        let edge = Rect::from_min_size(Pos2::new(800.0, 300.0), egui::vec2(180.0, 22.0));
        let left = compute_layer_pos(edge, None, 0, screen, measured, TipPlacement::Beside);
        assert!(
            left.x + measured.x <= edge.left(),
            "card flips to the left near the right edge: {left:?}"
        );
    }

    #[test]
    fn hover_triangle_protects_diagonal_movement_in_all_directions() {
        // Card above trigger (like Composer context meter).
        let card_above = Rect::from_min_max(Pos2::new(200.0, 300.0), Pos2::new(540.0, 520.0));
        let origin_below = Pos2::new(260.0, 560.0);
        let tri = hover_triangle_for_rect(origin_below, card_above).expect("triangle below card");
        assert!(point_in_triangle(Pos2::new(340.0, 535.0), tri));
        assert!(!point_in_triangle(Pos2::new(120.0, 540.0), tri));

        // Child card to the right of parent link (nested layer 0 -> layer 1).
        let child_right = Rect::from_min_max(Pos2::new(550.0, 320.0), Pos2::new(880.0, 540.0));
        let link_origin = Pos2::new(480.0, 410.0);
        let tri_r = hover_triangle_for_rect(link_origin, child_right).expect("triangle left");
        assert!(point_in_triangle(Pos2::new(520.0, 390.0), tri_r));
        assert!(point_in_triangle(Pos2::new(530.0, 460.0), tri_r));
        assert!(!point_in_triangle(Pos2::new(440.0, 410.0), tri_r));

        // Child card to the left of parent link (near right screen edge).
        let child_left = Rect::from_min_max(Pos2::new(100.0, 320.0), Pos2::new(430.0, 540.0));
        let right_origin = Pos2::new(500.0, 410.0);
        let tri_l = hover_triangle_for_rect(right_origin, child_left).expect("triangle right");
        assert!(point_in_triangle(Pos2::new(460.0, 430.0), tri_l));
        assert!(!point_in_triangle(Pos2::new(540.0, 410.0), tri_l));
    }

    #[test]
    fn locking_tooltip_has_no_close_button_and_zero_layout_shift() {
        use egui_kittest::Harness;
        use egui_kittest::kittest::Queryable as _;

        let theme = HarutalTheme::breeze_dark();
        let policy = CompactionPolicy::default();
        let bottom_anchor = Rect::from_min_size(Pos2::new(420.0, 660.0), egui::vec2(120.0, 24.0));
        let mut tip_state = ParadoxTooltipState {
            mode: TooltipLockMode::ManualOnly,
            ..Default::default()
        };
        tip_state.open_at(
            TipId::ContextMeter,
            bottom_anchor,
            0,
            false,
            Instant::now(),
            None,
        );

        let mut harness = Harness::builder()
            .with_size(egui::vec2(960.0, 720.0))
            .with_context_setup(|ctx| {
                let theme = HarutalTheme::breeze_dark();
                crate::os_theme::install_fonts_for_theme(ctx, &theme);
                theme.apply_to_ctx(ctx);
            })
            .build_ui(move |ui| {
                let data = sample_data(policy);
                let _ = tip_state.show(ui.ctx(), &theme, &data);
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
        let unlocked_pct = harness.get_by_label("27.7%").rect();
        let unlocked_frac = harness.get_by_label("276,592 / 1,000,000").rect();
        let unlocked_row = harness.get_by_label("Cached prefix").rect();

        harness.ctx.data_mut(|d| {
            d.insert_temp(egui::Id::unique("test_force_lock"), true);
        });
        harness.step();
        harness.step();

        let locked_pct = harness.get_by_label("27.7%").rect();
        let locked_frac = harness.get_by_label("276,592 / 1,000,000").rect();
        let locked_row = harness.get_by_label("Cached prefix").rect();
        assert!(
            harness.query_by_label("×").is_none(),
            "Paradox tooltips must not render an × close button"
        );
        assert!(
            (unlocked_pct.min - locked_pct.min).length() < 0.01,
            "headline pct shifted on lock: unlocked={unlocked_pct:?}, locked={locked_pct:?}"
        );
        assert!(
            (unlocked_frac.min - locked_frac.min).length() < 0.01,
            "fraction shifted on lock: unlocked={unlocked_frac:?}, locked={locked_frac:?}"
        );
        assert!(
            (unlocked_row.min - locked_row.min).length() < 0.01,
            "body row shifted on lock: unlocked={unlocked_row:?}, locked={locked_row:?}"
        );
    }

    #[test]
    fn paradox_chain_stays_open_in_hover_triangle_prunes_on_ancestor_and_dismisses_on_leave() {
        use egui_kittest::Harness;

        let theme = HarutalTheme::breeze_dark();
        let policy = CompactionPolicy::default();
        let root_anchor = Rect::from_min_size(Pos2::new(60.0, 660.0), egui::vec2(100.0, 24.0));
        let now = Instant::now();
        let clock = std::sync::Arc::new(std::sync::Mutex::new(now));
        let clock_ui = std::sync::Arc::clone(&clock);
        let tip_state = std::sync::Arc::new(std::sync::Mutex::new(ParadoxTooltipState::default()));
        {
            let mut st = tip_state.lock().unwrap();
            st.open_at(
                TipId::ContextMeter,
                root_anchor,
                0,
                true,
                now,
                Some(root_anchor.center()),
            );
            st.open_at(
                TipId::CacheHit,
                Rect::from_min_size(Pos2::new(260.0, 500.0), egui::vec2(110.0, 18.0)),
                1,
                true,
                now,
                Some(Pos2::new(310.0, 509.0)),
            );
        }
        let state_ui = std::sync::Arc::clone(&tip_state);

        let mut harness = Harness::builder()
            .with_size(egui::vec2(1280.0, 720.0))
            .with_context_setup(|ctx| {
                let theme = HarutalTheme::breeze_dark();
                crate::os_theme::install_fonts_for_theme(ctx, &theme);
                theme.apply_to_ctx(ctx);
            })
            .build_ui(move |ui| {
                let data = sample_data(policy);
                let current_now = *clock_ui.lock().unwrap();
                let _ = state_ui
                    .lock()
                    .unwrap()
                    .show_at(ui.ctx(), &theme, &data, current_now);
            });

        // Settle layout to obtain real rendered rects for layer 0 and layer 1.
        harness.step();
        harness.step();
        let rect0 = tip_state
            .lock()
            .unwrap()
            .layer_rect(0)
            .expect("layer 0 rect");
        let rect1 = tip_state
            .lock()
            .unwrap()
            .layer_rect(1)
            .expect("layer 1 rect");

        // Move pointer into the hover-triangle corridor between layer 0 link and layer 1 card.
        let corridor_pt = Pos2::new(
            f32::midpoint(310.0, rect1.left()),
            f32::midpoint(509.0, rect1.center().y),
        );
        harness
            .input_mut()
            .events
            .push(egui::Event::PointerMoved(corridor_pt));
        harness.step();
        assert_eq!(
            tip_state.lock().unwrap().depth(),
            2,
            "hover triangle must keep layer 1 open while moving diagonally toward it"
        );

        // Move pointer back into layer 0 (outside layer 1's anchor & triangle) -> prunes layer 1.
        let inside_l0_top_left = Pos2::new(rect0.left() + 14.0, rect0.top() + 16.0);
        harness
            .input_mut()
            .events
            .push(egui::Event::PointerMoved(inside_l0_top_left));
        harness.step();
        *clock.lock().unwrap() += PRUNE_CHILD_GRACE + Duration::from_millis(20);
        harness.step();
        assert_eq!(
            tip_state.lock().unwrap().depth(),
            1,
            "returning to layer 0 outside layer 1 corridor must prune layer 1 while keeping layer 0"
        );

        // Move pointer completely outside all tooltips -> auto-dismisses the whole chain.
        harness
            .input_mut()
            .events
            .push(egui::Event::PointerMoved(Pos2::new(1200.0, 20.0)));
        harness.step();
        *clock.lock().unwrap() += DISMISS_GRACE + Duration::from_millis(20);
        harness.step();
        assert_eq!(
            tip_state.lock().unwrap().depth(),
            0,
            "leaving the entire tooltip chain must auto-dismiss without an × button"
        );
    }

    #[test]
    fn tooltip_headers_never_truncate_builtin_titles() {
        use egui_kittest::Harness;

        let theme = HarutalTheme::breeze_dark();
        let policy = CompactionPolicy::default();
        let mut harness = Harness::builder()
            .with_size(egui::vec2(1280.0, 720.0))
            .with_context_setup(|ctx| {
                let theme = HarutalTheme::breeze_dark();
                crate::os_theme::install_fonts_for_theme(ctx, &theme);
                theme.apply_to_ctx(ctx);
            })
            .build_ui(move |ui| {
                let data = sample_data(policy);
                for key in [
                    TipId::ContextMeter,
                    TipId::CacheHit,
                    TipId::CompactionTiers,
                    TipId::AgentsMd,
                    TipId::TapeHarness,
                    TipId::TapeSystem,
                    TipId::TapeSummary,
                    TipId::TapeCached,
                    TipId::TapeRecent,
                ] {
                    let content = build_tip_content(key, &data, &theme);
                    let tip_w = compute_tip_width(ui.ctx(), &theme, &content, 1200.0);
                    let title_w = ui.ctx().fonts_mut(|f| {
                        f.layout_no_wrap(
                            content.title.clone(),
                            egui::FontId::proportional(theme.body_px()),
                            theme.tip_fg,
                        )
                        .size()
                        .x
                    });
                    let val_w = content.value.as_deref().map_or(0.0, |v| {
                        ui.ctx().fonts_mut(|f| {
                            f.layout_no_wrap(
                                v.to_owned(),
                                egui::FontId::monospace(theme.meta_px()),
                                theme.fg_muted,
                            )
                            .size()
                            .x
                        })
                    });
                    assert!(
                        tip_w >= title_w + val_w + 32.0,
                        "tooltip {key:?} width {tip_w} too narrow for header '{}' ({title_w}) + '{:?}' ({val_w})",
                        content.title,
                        content.value
                    );
                }
            });
        harness.step();
    }

    #[test]
    fn context_tape_legend_cards_explain_each_segment() {
        let theme = HarutalTheme::breeze_dark();
        let data = sample_data(CompactionPolicy::default());
        for (key, title) in [
            (TipId::TapeHarness, "Harness prompt"),
            (TipId::AgentsMd, "Workspace instructions"),
            (TipId::TapeSystem, "System prompt"),
            (TipId::TapeSummary, "Compaction summary"),
            (TipId::TapeCached, "Cached prefix"),
            (TipId::TapeRecent, "Uncached tail"),
        ] {
            let content = build_tip_content(key, &data, &theme);
            assert_eq!(content.title, title, "legend card title for {key:?}");
            assert!(
                !content.note.is_empty(),
                "legend card {key:?} must explain the segment in one sentence"
            );
            assert!(
                content
                    .rows
                    .iter()
                    .any(|row| !row.label.is_empty() && !row.value.is_empty()),
                "legend card {key:?} must carry at least one live/meaning row"
            );
        }
        // The `Cached` legend links straight into the cache detail layer.
        let cached = build_tip_content(TipId::TapeCached, &data, &theme);
        assert!(
            cached
                .rows
                .iter()
                .any(|row| row.child_tip == Some(TipId::CacheHit)),
            "the Cached legend must disclose the cache detail layer progressively"
        );
        // Live numbers stay on Layer 1.
        let summary = build_tip_content(TipId::TapeSummary, &data, &theme);
        assert_eq!(summary.value.as_deref(), Some("2 live"));
    }

    #[test]
    fn context_card_offers_host_full_compaction_with_its_outcome() {
        let theme = HarutalTheme::breeze_dark();
        let policy = CompactionPolicy::default();

        let idle = build_tip_content(TipId::ContextMeter, &sample_data(policy), &theme);
        assert_eq!(idle.compaction, Some(TipCompaction::Run { enabled: true }));

        let mut busy = sample_data(policy);
        busy.idle = false;
        let busy_card = build_tip_content(TipId::ContextMeter, &busy, &theme);
        assert_eq!(
            busy_card.compaction,
            Some(TipCompaction::Run { enabled: false }),
            "full compaction is only offered while the session is idle"
        );

        let mut running = sample_data(policy);
        running.full_compaction = FullCompactionState::InProgress;
        let running_card = build_tip_content(TipId::ContextMeter, &running, &theme);
        assert_eq!(running_card.compaction, Some(TipCompaction::Stop));
        assert!(running_card.note.contains("Full compaction is running."));

        let mut failed = sample_data(policy);
        failed.full_compaction =
            FullCompactionState::Finished(crate::context_meter::FullCompactionOutcome::Error {
                message: "provider failed".to_owned(),
            });
        let failed_card = build_tip_content(TipId::ContextMeter, &failed, &theme);
        assert_eq!(
            failed_card.compaction,
            Some(TipCompaction::Run { enabled: true })
        );
        assert!(
            failed_card
                .note
                .contains("Full compaction failed: provider failed"),
            "the card reports the typed outcome: {}",
            failed_card.note
        );
    }

    #[test]
    fn cache_hit_tooltip_reports_session_and_since_compaction_rates() {
        let theme = HarutalTheme::breeze_dark();
        let data = sample_data(CompactionPolicy::default());
        let content = build_tip_content(TipId::CacheHit, &data, &theme);
        assert_eq!(content.value.as_deref(), Some("93.3%"));
        let rows = content
            .rows
            .iter()
            .map(|row| (row.label.as_str(), row.value.as_str()))
            .collect::<Vec<_>>();
        assert!(rows.contains(&(
            "Session cumulative",
            "1,400,000 / 1,500,000 tokens (93.3%; 4 req)"
        )));
        assert!(rows.contains(&(
            "Since compaction",
            "276,044 / 276,592 tokens (99.8%; 1 req)"
        )));
        assert!(
            rows.iter()
                .any(|(label, value)| *label == "Latest request" && !value.contains("100%"))
        );
    }

    #[test]
    fn compaction_controls_render_once_and_emit_actions_only_on_click() {
        use egui_kittest::Harness;
        use egui_kittest::kittest::Queryable as _;

        let theme = HarutalTheme::breeze_dark();
        let policy = CompactionPolicy::default();
        let now = Instant::now();
        let scenario =
            std::sync::Arc::new(std::sync::Mutex::new((true, FullCompactionState::Idle)));
        let scenario_ui = std::sync::Arc::clone(&scenario);
        let tip_state = std::sync::Arc::new(std::sync::Mutex::new(ParadoxTooltipState::default()));
        let tip_state_ui = std::sync::Arc::clone(&tip_state);
        let last_action = std::sync::Arc::new(std::sync::Mutex::new(None));
        let last_action_ui = std::sync::Arc::clone(&last_action);

        let mut harness = Harness::builder()
            .with_size(egui::vec2(1280.0, 720.0))
            .with_context_setup(|ctx| {
                let theme = HarutalTheme::breeze_dark();
                crate::os_theme::install_fonts_for_theme(ctx, &theme);
                theme.apply_to_ctx(ctx);
            })
            .build_ui(move |ui| {
                let (idle, full_compaction) = {
                    let scenario = scenario_ui.lock().unwrap();
                    (scenario.0, scenario.1.clone())
                };
                let mut data = sample_data(policy);
                data.idle = idle;
                data.full_compaction = full_compaction;
                let action = tip_state_ui
                    .lock()
                    .unwrap()
                    .show_at(ui.ctx(), &theme, &data, now);
                *last_action_ui.lock().unwrap() = action;
            });

        let open = |tip: TipId| {
            let mut state = tip_state.lock().unwrap();
            state.close_all();
            state.open_at(tip, anchor(), 0, true, now, None);
        };

        // In-progress compaction shows Stop exactly once per frame and no Run control.
        scenario.lock().unwrap().1 = FullCompactionState::InProgress;
        open(TipId::ContextMeter);
        harness.step();
        harness.step();
        harness.step();
        assert_eq!(harness.query_all_by_label("Stop compaction").count(), 1);
        assert!(harness.query_by_label("Run full compaction").is_none());
        assert_eq!(
            *last_action.lock().unwrap(),
            None,
            "not clicking Stop emits no action"
        );

        harness.get_by_label("Stop compaction").click();
        harness.step();
        assert_eq!(
            *last_action.lock().unwrap(),
            Some(TooltipAction::StopCompaction)
        );

        // An idle session offers Run and emits the request action only on click.
        {
            let mut scenario = scenario.lock().unwrap();
            scenario.0 = true;
            scenario.1 = FullCompactionState::Idle;
        }
        open(TipId::ContextMeter);
        harness.step();
        harness.step();
        assert_eq!(harness.query_all_by_label("Run full compaction").count(), 1);
        assert!(harness.query_by_label("Stop compaction").is_none());
        assert_eq!(*last_action.lock().unwrap(), None);

        harness.get_by_label("Run full compaction").click();
        harness.step();
        assert_eq!(
            *last_action.lock().unwrap(),
            Some(TooltipAction::RequestFullCompaction)
        );

        // A busy session renders a disabled Run control that cannot emit an action.
        {
            let mut scenario = scenario.lock().unwrap();
            scenario.0 = false;
            scenario.1 = FullCompactionState::Idle;
        }
        open(TipId::ContextMeter);
        harness.step();
        harness.step();
        assert_eq!(harness.query_all_by_label("Run full compaction").count(), 1);
        assert!(harness.query_by_label("Stop compaction").is_none());
        assert_eq!(*last_action.lock().unwrap(), None);

        harness.get_by_label("Run full compaction").click();
        harness.step();
        assert_eq!(*last_action.lock().unwrap(), None);

        // A card without a compaction control renders neither button and emits no action.
        scenario.lock().unwrap().0 = true;
        open(TipId::EffectiveBudget);
        harness.step();
        harness.step();
        assert!(harness.query_by_label("Run full compaction").is_none());
        assert!(harness.query_by_label("Stop compaction").is_none());
        assert_eq!(*last_action.lock().unwrap(), None);
    }

    #[test]
    fn skill_finding_cards_explain_what_and_how_to_fix() {
        let theme = HarutalTheme::breeze_dark();
        let data = sample_data(CompactionPolicy::default());
        let card = build_tip_content(
            TipId::SkillFinding("oversized_body", SkillFindingTone::Advisory),
            &data,
            &theme,
        );
        assert_eq!(card.title, "SKILL.md is too long");
        assert_eq!(card.value.as_deref(), Some("Advisory"));
        assert!(card.note.contains("Fix:"), "card note: {}", card.note);
        assert!(card.note.contains("references/"));
        assert!(
            card.rows
                .iter()
                .any(|row| row.child_tip == Some(TipId::SkillProgressiveDisclosure)),
            "finding cards link to the progressive-disclosure concept card"
        );
        let child = build_tip_content(TipId::SkillProgressiveDisclosure, &data, &theme);
        assert!(child.title.contains("Progressive disclosure"));
        assert!(child.note.contains("reference files"));
        let summary = build_tip_content(TipId::SkillIssuesSummary, &data, &theme);
        assert_eq!(summary.title, "Skill issues");
        assert!(summary.note.contains("Skills page"));
        let unknown = build_tip_content(
            TipId::SkillFinding("unknown", SkillFindingTone::Info),
            &data,
            &theme,
        );
        assert_eq!(unknown.title, "Skill issue");
    }
}
