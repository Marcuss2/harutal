//! Exact context usage indicator, details popover, and Full compaction action.
//!
//! The meter reads the single projection's exact provider-reported `last_input_tokens` and the
//! exact effective input budget `E` from [`ContextStats`]; it never invents a token estimate.
//! Warnings and thresholds come from the core-owned [`CompactionPolicy`].

use egui::{CornerRadius, Pos2, Rect, RichText, Sense, Ui};
use harutal_agent::protocol::AgentError;
use harutal_core::compaction::{CacheUsage, CompactionPolicy, CompactionWarning, ContextStats};
use harutal_core::error::{CompactionError, ToolError};
use harutal_core::events::{CompactionStatus, ReminderTier};

use crate::inspector::{ContextBarData, paint_context_bar, paint_context_bar_in_rect};
use crate::os_theme::{CORNER_RADIUS_PX, HarutalTheme};
use crate::paradox_tooltip::{ParadoxTooltipState, TipId};

/// Em-dash placeholder shown when exact provider usage is unavailable.
pub const UNMEASURED: &str = "—";

/// Inputs required to render the exact context meter and its details popover.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContextMeterModel {
    /// Exact context statistics from the single projection.
    pub stats: ContextStats,
    /// Validated compaction policy used for warnings and recomputed thresholds.
    pub policy: CompactionPolicy,
    /// Active tail reminder/enforcement tier from the log projection, if any.
    pub active_tier: Option<ReminderTier>,
    /// Whether the session is idle (enables Full compaction).
    pub idle: bool,
    /// Progress or last typed outcome of a Full compaction request.
    pub full_compaction: FullCompactionState,
}

impl ContextMeterModel {
    /// Builds a meter model from exact stats, policy, tier, idle flag, and compaction state.
    #[must_use]
    pub fn new(
        stats: ContextStats,
        policy: CompactionPolicy,
        active_tier: Option<ReminderTier>,
        idle: bool,
        full_compaction: FullCompactionState,
    ) -> Self {
        Self {
            stats,
            policy,
            active_tier,
            idle,
            full_compaction,
        }
    }

    /// Returns the visible warning texts for the current window and output reserve.
    #[must_use]
    pub fn warning_texts(&self) -> Vec<String> {
        self.policy
            .warnings(self.stats.context_window, self.stats.output_limit_tokens)
            .into_iter()
            .map(|warning| match warning {
                CompactionWarning::ContextWindowBelowBaseline {
                    context_window,
                    baseline,
                } => format!(
                    "1M baseline does not apply: context window W = {} is below the {} baseline; thresholds were recomputed from the effective input budget.",
                    format_count(context_window.get()),
                    format_count(baseline.get()),
                ),
                CompactionWarning::OutputLimitExceedsInputBudget {
                    context_window,
                    output_limit,
                    safety_margin_tokens,
                } => {
                    let available = context_window.get().saturating_sub(safety_margin_tokens);
                    format!(
                        "Output limit O = {} >= W - B = {} (context window {} minus safety margin {}); no effective input budget remains.",
                        format_count(output_limit.get()),
                        format_count(available),
                        format_count(context_window.get()),
                        format_count(safety_margin_tokens),
                    )
                }
            })
            .collect()
    }
}

/// Progress or last typed outcome of a Full compaction request.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum FullCompactionState {
    /// No request is running and no outcome is being shown.
    #[default]
    Idle,
    /// Host complete compaction is in progress; the meter shows progress and Stop.
    InProgress,
    /// The last request finished with a typed outcome.
    Finished(FullCompactionOutcome),
}

impl FullCompactionState {
    /// Returns whether compaction is currently in progress.
    #[must_use]
    pub fn is_in_progress(&self) -> bool {
        matches!(self, Self::InProgress)
    }
}

/// Typed outcome surfaced by the context meter after a Full compaction request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FullCompactionOutcome {
    /// Compaction committed.
    Completed,
    /// Nothing was eligible; the transcript is unchanged.
    Noop {
        /// Exact reason reported by the host no-op.
        reason: String,
    },
    /// Compaction failed with a sanitized message.
    Error {
        /// Sanitized host error message.
        message: String,
    },
    /// Stop cancelled compaction before it committed.
    Cancelled,
}

impl FullCompactionOutcome {
    /// Classifies a recorded compaction transaction status.
    #[must_use]
    pub fn from_status(status: &CompactionStatus) -> Self {
        match status {
            CompactionStatus::Ok => Self::Completed,
            CompactionStatus::Failed { error } => Self::Error {
                message: error.clone(),
            },
            CompactionStatus::Cancelled => Self::Cancelled,
        }
    }

    /// Classifies a host command error from a Full compaction request.
    ///
    /// A typed `NOOP_COMPACTION` becomes [`Self::Noop`] instead of a generic error so the meter
    /// can state cleanly that nothing was eligible and the timeline is unchanged.
    #[must_use]
    pub fn from_agent_error(error: &AgentError) -> Self {
        match error {
            AgentError::Tool(ToolError::Compaction(CompactionError::Noop { reason })) => {
                Self::Noop {
                    reason: reason.clone(),
                }
            }
            AgentError::Tool(ToolError::Cancelled) => Self::Cancelled,
            other => Self::Error {
                message: other.to_string(),
            },
        }
    }

    /// Returns the human-readable message shown for this outcome.
    #[must_use]
    pub fn message(&self) -> String {
        match self {
            Self::Completed => "Full compaction completed.".to_owned(),
            Self::Noop { reason } => {
                format!("No eligible content to compact: {reason}. The transcript was not changed.")
            }
            Self::Error { message } => format!("Full compaction failed: {message}"),
            Self::Cancelled => "Full compaction cancelled.".to_owned(),
        }
    }
}

/// Action emitted by the context meter for the app shell to dispatch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ContextMeterAction {
    /// Start host complete compaction (`manual_complete`) now that the session is idle.
    RequestFullCompaction,
    /// Cancel the in-progress compaction with Stop.
    StopCompaction,
    /// Toggle or open the right Inspector drawer on the Context tab.
    ToggleInspectorContext,
}

/// Persistent popover state for the context meter.
#[derive(Debug, Default)]
pub struct ContextMeterState {
    popover_open: bool,
}

impl ContextMeterState {
    /// Returns whether the details popover is currently open.
    #[must_use]
    pub fn is_popover_open(&self) -> bool {
        self.popover_open
    }
}

/// Formats an exact `u64` with thousands separators.
#[must_use]
pub fn format_count(value: u64) -> String {
    let digits = value.to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    for (index, ch) in digits.chars().enumerate() {
        if index > 0 && (digits.len() - index).is_multiple_of(3) {
            out.push(',');
        }
        out.push(ch);
    }
    out
}

/// Characters per token assumed by [`estimated_tokens`].
///
/// Provider-reported `usage` token counts remain the only authority for context budgets,
/// compaction thresholds, and meter readouts. This ratio exists solely for surfaces that hold
/// exact character counts and no token telemetry (the Context Tape hover card), and its result
/// is always labelled as an estimate.
pub const ESTIMATE_CHARS_PER_TOKEN: u64 = 4;

/// Returns an approximate token count for an exact character count.
///
/// Rounds up so any non-empty text shows at least one token. Never use this for compaction
/// thresholds, budget checks, or usage readouts — those use exact provider-reported counts.
#[must_use]
pub fn estimated_tokens(chars: u64) -> u64 {
    chars.div_ceil(ESTIMATE_CHARS_PER_TOKEN)
}

/// Returns the exact last input token count, or [`UNMEASURED`] when unavailable.
#[must_use]
pub fn last_input_tokens_text(stats: &ContextStats) -> String {
    stats
        .last_input_tokens
        .map_or_else(|| UNMEASURED.to_owned(), format_count)
}

/// Returns the exact `last_input_tokens / W` ratio text against total model native context `W`,
/// using [`UNMEASURED`] for the numerator when unavailable.
#[must_use]
pub fn ratio_text(stats: &ContextStats) -> String {
    format!(
        "{} / {}",
        last_input_tokens_text(stats),
        format_count(stats.context_window.get())
    )
}

/// Returns the exact usage percentage of total model native context `W` with one decimal place,
/// or [`UNMEASURED`] when unavailable.
#[must_use]
pub fn percent_text(stats: &ContextStats) -> String {
    let Some(tokens) = stats.last_input_tokens else {
        return UNMEASURED.to_owned();
    };
    let window = stats.context_window.get();
    let window = u128::from(window);
    let tenths = (u128::from(tokens) * 1_000 + window / 2) / window;
    let whole = tenths / 10;
    let fraction = tenths % 10;
    format!("{whole}.{fraction}%")
}

/// Formats a token-weighted cache-hit rate from exact cumulative counters.
///
/// Returns `None` when no measured request contributed prompt tokens. A partial hit is never
/// rounded to `100%`: once one decimal place would show 100, additional decimals are emitted
/// until the displayed value is below 100. A true full hit renders exactly `100%`. Rates come
/// from summed tokens, not an average of per-request percentages.
#[must_use]
pub fn cache_hit_percent_text(usage: &CacheUsage) -> Option<String> {
    if !usage.has_rate() {
        return None;
    }
    let cached = u128::from(usage.cached_input_tokens.min(usage.input_tokens));
    let total = u128::from(usage.input_tokens);
    if cached == total {
        return Some("100%".to_owned());
    }
    let mut places = 1usize;
    loop {
        let scale = 10u128.pow((places + 2) as u32);
        let rounded = (cached * scale + total / 2) / total;
        let full = 10u128.pow(places as u32) * 100;
        if cached > 0 && rounded == 0 {
            if places >= 12 {
                return Some("<0.000000000001%".to_owned());
            }
            places += 1;
            continue;
        }
        if rounded < full {
            let divisor = 10u128.pow(places as u32);
            let whole = rounded / divisor;
            let fraction = rounded % divisor;
            return Some(format!("{whole}.{fraction:0places$}%"));
        }
        places += 1;
        if places > 12 {
            return Some("<100%".to_owned());
        }
    }
}

/// Formats cumulative cache counters as `cached / input tokens (rate; requests)`.
#[must_use]
pub fn cache_usage_text(usage: &CacheUsage) -> String {
    let rate = cache_hit_percent_text(usage).unwrap_or_else(|| UNMEASURED.to_owned());
    format!(
        "{} / {} tokens ({}; {} req)",
        format_count(usage.cached_input_tokens.min(usage.input_tokens)),
        format_count(usage.input_tokens),
        rate,
        usage.requests
    )
}

/// Returns the canonical lowercase tier label.
#[must_use]
pub fn tier_text(tier: ReminderTier) -> &'static str {
    match tier {
        ReminderTier::Soft => "soft",
        ReminderTier::Hard => "hard",
        ReminderTier::Enforced => "enforced",
    }
}

/// Returns the bottom-bar meter text.
#[must_use]
pub fn meter_bar_text(model: &ContextMeterModel) -> String {
    let mut text = format!(
        "Context {} ({})",
        ratio_text(&model.stats),
        percent_text(&model.stats)
    );
    if let Some(tier) = model.active_tier {
        text.push_str(" | tier: ");
        text.push_str(tier_text(tier));
    }
    if let Some(rate) = cache_hit_percent_text(&model.stats.since_compaction_cache) {
        text.push_str(" | cache ");
        text.push_str(&rate);
    }
    text
}

/// Returns the configured compaction thresholds summary.
#[must_use]
pub fn ratios_summary(policy: &CompactionPolicy) -> String {
    let thresholds = policy.thresholds;
    let reminder = thresholds.reminder.display_label();
    let hard_push = thresholds.hard_push.display_label();
    let enforce = thresholds.enforce.display_label();
    let complete = thresholds.complete.display_label();
    let retain = thresholds.retain.get();
    format!(
        "Thresholds: reminder {reminder} | hard push {hard_push} | enforce {enforce} | complete {complete} | retain {retain:.2}"
    )
}

/// Returns the exact resolved tier thresholds (tokens) for native window `W` and live budget `E`.
#[must_use]
pub fn thresholds_summary(
    policy: &CompactionPolicy,
    context_window: u64,
    effective_input_tokens: u64,
) -> String {
    let thresholds = policy
        .thresholds
        .tier_thresholds(context_window, effective_input_tokens);
    let reminder = format_count(thresholds.reminder);
    let hard_push = format_count(thresholds.hard_push);
    let enforce = format_count(thresholds.enforce);
    let complete = format_count(thresholds.complete);
    format!(
        "Thresholds (tokens): reminder {reminder} | hard push {hard_push} | enforce {enforce} | complete {complete}"
    )
}

/// Renders the context meter bar, visible warnings, and details popover.
///
/// The app shell calls this from the bottom bar. Warnings for a sub-1M window or an output
/// reserve at or above `W - B` are always visible next to the meter, not only inside the popover.
pub fn show_context_meter(
    ui: &mut Ui,
    state: &mut ContextMeterState,
    model: &ContextMeterModel,
) -> Option<ContextMeterAction> {
    let theme = HarutalTheme::from_ctx(ui.ctx());
    let bar_text = meter_bar_text(model);
    let meter_response = ui.add(theme.secondary_button(bar_text));
    if meter_response.clicked() {
        state.popover_open = !state.popover_open;
    }

    let warnings = model.warning_texts();
    for warning in &warnings {
        ui.colored_label(theme.warn, warning.as_str());
    }
    if let FullCompactionState::Finished(outcome) = &model.full_compaction {
        let color = match outcome {
            FullCompactionOutcome::Noop { .. } | FullCompactionOutcome::Error { .. } => {
                theme.danger
            }
            FullCompactionOutcome::Completed | FullCompactionOutcome::Cancelled => theme.fg_muted,
        };
        ui.colored_label(color, outcome.message());
    }

    show_context_popover(&meter_response, state, model, &warnings, &theme)
}

/// Renders the compact calibrated context meter inside the unified composer footer.
///
/// Displays ONE borderless interactive `[68×5 segmented bar] 27.7%` readout scaled against the
/// model's total native context window `W` (cached green + uncached accent + right-end reserve
/// band + threshold ticks). Cache rate lives on the top-bar Context Tape readout and its Paradox
/// card, so the footer meter never repeats it. Hover opens the Paradox Context card; left-click
/// directly toggles the `Context` view.
pub fn show_compact_context_meter(
    ui: &mut Ui,
    _state: &mut ContextMeterState,
    model: &ContextMeterModel,
    tooltips: Option<&mut ParadoxTooltipState>,
) -> Option<ContextMeterAction> {
    let theme = HarutalTheme::from_ctx_arc(ui.ctx());
    let pct_str = percent_text(&model.stats);
    let accessible = match model.active_tier {
        Some(tier) => format!("Context {pct_str} {}", tier_text(tier)),
        None => format!("Context {pct_str}"),
    };

    let font = egui::FontId::monospace(theme.meta_px());
    let text_color = match model.active_tier {
        Some(ReminderTier::Enforced) => theme.danger,
        Some(ReminderTier::Hard) => theme.warn,
        _ => theme.fg_sec,
    };
    let pct_galley = ui
        .painter()
        .layout_no_wrap(pct_str, font.clone(), text_color);

    let tier_pill = model.active_tier.map(|tier| {
        let (fg, bg) = match tier {
            ReminderTier::Enforced => (theme.danger, theme.danger_soft),
            ReminderTier::Hard => (theme.warn, theme.warn_soft),
            ReminderTier::Soft => (theme.accent, theme.accent_soft),
        };
        let pill_font = egui::FontId::proportional((theme.meta_px() - 0.5).max(10.0));
        let galley = ui
            .painter()
            .layout_no_wrap(tier_text(tier).to_owned(), pill_font, fg);
        (galley, fg, bg)
    });

    let bar_w = 68.0_f32;
    let bar_h = 5.0_f32;
    let gap = 7.0_f32;
    let pad_x = 5.0_f32;
    let pad_y = 3.0_f32;
    let pill_pad_x = 5.0_f32;
    let pill_pad_y = 1.5_f32;
    let pill_extra_w = tier_pill.as_ref().map_or(0.0, |(galley, _, _)| {
        6.0 + galley.size().x + pill_pad_x * 2.0
    });
    let total_w = pad_x * 2.0 + bar_w + gap + pct_galley.size().x + pill_extra_w;
    let total_h = (pct_galley.size().y + pad_y * 2.0).max(22.0);

    let (rect, response) = ui.allocate_exact_size(egui::vec2(total_w, total_h), Sense::click());
    response.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, true, &accessible));
    let response = response.on_hover_cursor(egui::CursorIcon::PointingHand);

    if ui.is_rect_visible(rect) {
        let painter = ui.painter();
        if response.hovered() || response.has_focus() {
            painter.rect_filled(
                rect,
                CornerRadius::same(CORNER_RADIUS_PX),
                theme.hover_surface,
            );
        }
        let bar_rect = Rect::from_min_size(
            Pos2::new(rect.left() + pad_x, rect.center().y - bar_h * 0.5),
            egui::vec2(bar_w, bar_h),
        );
        paint_context_bar_in_rect(
            painter,
            bar_rect,
            ContextBarData {
                context_window: model.stats.context_window.get(),
                effective_input_tokens: model.stats.effective_input_tokens,
                last_input_tokens: model.stats.last_input_tokens,
                last_cached_input_tokens: model.stats.last_cached_input_tokens,
            },
            &model.policy,
            &theme,
        );
        let pct_w = pct_galley.size().x;
        let text_pos = Pos2::new(
            bar_rect.right() + gap,
            rect.center().y - pct_galley.size().y * 0.5,
        );
        painter.galley(text_pos, pct_galley, text_color);
        if let Some((pill_galley, fg, bg)) = tier_pill {
            let pill_size = egui::vec2(
                pill_galley.size().x + pill_pad_x * 2.0,
                pill_galley.size().y + pill_pad_y * 2.0,
            );
            let pill_rect = Rect::from_min_size(
                Pos2::new(
                    text_pos.x + pct_w + 6.0,
                    rect.center().y - pill_size.y * 0.5,
                ),
                pill_size,
            );
            painter.rect_filled(pill_rect, CornerRadius::same(3), bg);
            painter.galley(
                Pos2::new(pill_rect.left() + pill_pad_x, pill_rect.top() + pill_pad_y),
                pill_galley,
                fg,
            );
        }
    }

    if response.clicked() {
        return Some(ContextMeterAction::ToggleInspectorContext);
    }
    if let Some(tips) = tooltips {
        tips.register_trigger(&response, TipId::ContextMeter);
    }
    None
}

fn show_context_popover(
    anchor: &egui::Response,
    state: &mut ContextMeterState,
    model: &ContextMeterModel,
    warnings: &[String],
    theme: &HarutalTheme,
) -> Option<ContextMeterAction> {
    let mut action = None;
    let mut open = state.popover_open;
    egui::Popup::from_response(anchor)
        .open_bool(&mut open)
        .show(|ui| {
            ui.set_min_width(340.0);
            ui.spacing_mut().item_spacing.y = 5.0;
            ui.label(
                RichText::new("Context details")
                    .strong()
                    .size(14.0)
                    .color(theme.fg),
            );
            paint_context_bar(
                ui,
                320.0,
                6.0,
                ContextBarData {
                    context_window: model.stats.context_window.get(),
                    effective_input_tokens: model.stats.effective_input_tokens,
                    last_input_tokens: model.stats.last_input_tokens,
                    last_cached_input_tokens: model.stats.last_cached_input_tokens,
                },
                &model.policy,
                theme,
            );
            ui.label(format!(
                "Context window W: {} tokens",
                format_count(model.stats.context_window.get())
            ));
            ui.label(format!(
                "Output reserve O: {} tokens",
                format_count(model.stats.output_limit_tokens.get())
            ));
            ui.label(format!(
                "Safety margin B: {} tokens",
                format_count(model.policy.safety_margin_tokens)
            ));
            ui.label(format!(
                "Effective input budget E: {} tokens",
                format_count(model.stats.effective_input_tokens)
            ));
            ui.label(format!(
                "Last input tokens: {}",
                last_input_tokens_text(&model.stats)
            ));
            ui.label(format!(
                "Usage: {} ({})",
                ratio_text(&model.stats),
                percent_text(&model.stats)
            ));
            ui.label(format!(
                "Session cache rate: {}",
                cache_usage_text(&model.stats.session_cache)
            ));
            ui.label(format!(
                "Since compaction cache rate: {}",
                cache_usage_text(&model.stats.since_compaction_cache)
            ));
            if let Some(tier) = model.active_tier {
                ui.label(format!("Active tier: {}", tier_text(tier)));
            } else {
                ui.label("Active tier: none");
            }
            ui.label(ratios_summary(&model.policy));
            ui.label(thresholds_summary(
                &model.policy,
                model.stats.context_window.get(),
                model.stats.effective_input_tokens,
            ));
            ui.label(format!(
                "Live summaries: {} ({} chars)",
                model.stats.summaries.count,
                format_count(model.stats.summaries.chars)
            ));
            let compactable = &model.stats.compactable;
            let span = compactable
                .span
                .map(|range| format!(" (block {}..{})", range.from.as_u64(), range.to.as_u64()))
                .unwrap_or_default();
            ui.label(format!(
                "Compactable blocks: {} ({} chars, {} tool results){}",
                compactable.count,
                format_count(compactable.chars),
                compactable.tool_results,
                span
            ));
            ui.label(format!(
                "Projected images: {} ({} bytes)",
                model.stats.images.count,
                format_count(model.stats.images.bytes)
            ));
            for warning in warnings {
                ui.colored_label(theme.warn, warning.as_str());
            }
            ui.separator();
            match &model.full_compaction {
                FullCompactionState::InProgress => {
                    ui.horizontal(|ui| {
                        ui.spinner();
                        ui.label("Full compaction in progress");
                    });
                    if ui.add(theme.danger_button("Stop")).clicked() {
                        action = Some(ContextMeterAction::StopCompaction);
                    }
                }
                FullCompactionState::Idle | FullCompactionState::Finished(_) => {
                    if let FullCompactionState::Finished(outcome) = &model.full_compaction {
                        ui.label(outcome.message());
                    }
                    let enabled = model.idle;
                    if ui
                        .add_enabled(enabled, theme.secondary_button("Full compaction"))
                        .clicked()
                    {
                        action = Some(ContextMeterAction::RequestFullCompaction);
                    }
                    if !enabled {
                        ui.label("Full compaction is available when the session is idle.");
                    }
                }
            }
        });
    state.popover_open = open;
    action
}

#[cfg(test)]
mod tests {
    use std::num::NonZeroU64;

    use egui_kittest::{Harness, kittest::Queryable as _};
    use harutal_core::compaction::{CompactableAggregate, ImageAggregate, SummaryAggregate};
    use harutal_core::ids::{BlockId, BlockRange};

    use super::*;

    #[test]
    fn estimated_tokens_rounds_up_at_four_characters_per_token() {
        assert_eq!(estimated_tokens(0), 0);
        assert_eq!(estimated_tokens(1), 1);
        assert_eq!(estimated_tokens(4), 1);
        assert_eq!(estimated_tokens(5), 2);
        assert_eq!(estimated_tokens(19_968), 4_992);
    }

    fn stats(last: Option<u64>, window: u64, output: u64) -> ContextStats {
        let policy = CompactionPolicy::default();
        let window = NonZeroU64::new(window).unwrap();
        let output = NonZeroU64::new(output).unwrap();
        let e = policy.effective_input_budget(window, output);
        let w = window.get();
        ContextStats {
            last_input_tokens: last,
            last_cached_input_tokens: None,
            session_cache: CacheUsage::default(),
            since_compaction_cache: CacheUsage::default(),
            protected_user_seq: None,
            context_window: window,
            output_limit_tokens: output,
            effective_input_tokens: e,
            reminder_ratio: policy.thresholds.reminder.as_ratio_of(w),
            hard_push_ratio: policy.thresholds.hard_push.as_ratio_of(w),
            enforce_ratio: policy.thresholds.enforce.as_ratio_of(w),
            complete_ratio: policy.thresholds.complete.as_ratio_of(w),
            tier_thresholds: Some(policy.thresholds.tier_thresholds(w, e)),
            images: ImageAggregate::default(),
            compactable: CompactableAggregate::default(),
            summaries: SummaryAggregate::default(),
            range: None,
            chars_freed: None,
        }
    }

    fn model_with(
        stats: ContextStats,
        active_tier: Option<ReminderTier>,
        idle: bool,
        full_compaction: FullCompactionState,
    ) -> ContextMeterModel {
        ContextMeterModel::new(
            stats,
            CompactionPolicy::default(),
            active_tier,
            idle,
            full_compaction,
        )
    }

    #[derive(Default)]
    struct MeterHarnessState {
        meter_state: ContextMeterState,
        model: Option<ContextMeterModel>,
        action: Option<ContextMeterAction>,
    }

    fn meter_harness(model: ContextMeterModel) -> Harness<'static, MeterHarnessState> {
        Harness::builder()
            .with_size(egui::Vec2::new(900.0, 700.0))
            .with_context_setup(crate::app::install_system_fonts)
            .allow_missing_glyphs()
            .build_ui_state(
                |ui, state| {
                    if let Some(model) = &state.model
                        && let Some(action) = show_context_meter(ui, &mut state.meter_state, model)
                    {
                        state.action = Some(action);
                    }
                },
                MeterHarnessState {
                    model: Some(model),
                    ..MeterHarnessState::default()
                },
            )
    }

    fn open_popover(harness: &mut Harness<'_, MeterHarnessState>, bar_text: &str) {
        harness.get_by_label(bar_text).click();
        harness.run();
    }

    #[test]
    fn exact_values_format_and_dash_when_unmeasured() {
        assert_eq!(format_count(0), "0");
        assert_eq!(format_count(999), "999");
        assert_eq!(format_count(1_000), "1,000");
        assert_eq!(format_count(869_952), "869,952");
        assert_eq!(format_count(1_000_000), "1,000,000");

        let measured = stats(Some(412_800), 1_000_000, 128_000);
        assert_eq!(measured.effective_input_tokens, 869_952);
        assert_eq!(last_input_tokens_text(&measured), "412,800");
        assert_eq!(ratio_text(&measured), "412,800 / 1,000,000");
        assert_eq!(percent_text(&measured), "41.3%");

        let full = stats(Some(1_000_000), 1_000_000, 128_000);
        assert_eq!(percent_text(&full), "100.0%");
        let zero = stats(Some(0), 1_000_000, 128_000);
        assert_eq!(percent_text(&zero), "0.0%");

        let unmeasured = stats(None, 1_000_000, 128_000);
        assert_eq!(last_input_tokens_text(&unmeasured), UNMEASURED);
        assert_eq!(ratio_text(&unmeasured), "— / 1,000,000");
        assert_eq!(percent_text(&unmeasured), UNMEASURED);
    }

    #[test]
    fn cache_hit_rate_is_token_weighted_and_never_rounds_a_partial_hit_to_100() {
        assert_eq!(cache_hit_percent_text(&CacheUsage::default()), None);
        assert_eq!(
            cache_hit_percent_text(&CacheUsage {
                input_tokens: 0,
                cached_input_tokens: 0,
                requests: 1,
            }),
            None
        );
        let full = CacheUsage {
            input_tokens: 400,
            cached_input_tokens: 400,
            requests: 2,
        };
        assert_eq!(cache_hit_percent_text(&full).as_deref(), Some("100%"));
        let weighted = CacheUsage {
            input_tokens: 400,
            cached_input_tokens: 380,
            requests: 2,
        };
        assert_eq!(cache_hit_percent_text(&weighted).as_deref(), Some("95.0%"));
        assert_eq!(
            cache_usage_text(&weighted),
            "380 / 400 tokens (95.0%; 2 req)"
        );
        let nearly_full = CacheUsage {
            input_tokens: 100_000,
            cached_input_tokens: 99_999,
            requests: 1,
        };
        assert_eq!(
            cache_hit_percent_text(&nearly_full).as_deref(),
            Some("99.999%")
        );
        let missing = CacheUsage {
            input_tokens: 100_000,
            cached_input_tokens: 99_950,
            requests: 1,
        };
        assert_eq!(cache_hit_percent_text(&missing).as_deref(), Some("99.95%"));
        let tiny = CacheUsage {
            input_tokens: 1_000_000,
            cached_input_tokens: 1,
            requests: 1,
        };
        assert_eq!(cache_hit_percent_text(&tiny).as_deref(), Some("0.0001%"));
        let mut model = model_with(
            stats(None, 1_000_000, 128_000),
            None,
            true,
            FullCompactionState::Idle,
        );
        model.stats.since_compaction_cache = weighted;
        assert!(meter_bar_text(&model).contains("cache 95.0%"));
    }

    #[test]
    fn meter_bar_text_includes_exact_ratio_percentage_and_tier() {
        let measured = stats(Some(412_800), 1_000_000, 128_000);
        let model = model_with(
            measured,
            Some(ReminderTier::Hard),
            true,
            FullCompactionState::Idle,
        );
        let text = meter_bar_text(&model);
        assert!(text.contains("412,800 / 1,000,000"));
        assert!(text.contains("41.3%"));
        assert!(text.contains("tier: hard"));

        assert_eq!(tier_text(ReminderTier::Soft), "soft");
        assert_eq!(tier_text(ReminderTier::Hard), "hard");
        assert_eq!(tier_text(ReminderTier::Enforced), "enforced");

        let unmeasured = stats(None, 1_000_000, 128_000);
        let model = model_with(unmeasured, None, true, FullCompactionState::Idle);
        let text = meter_bar_text(&model);
        assert!(text.contains("— / 1,000,000"));
        assert!(!text.contains("tier:"));
    }

    #[test]
    fn sub_baseline_window_warning_and_recomputed_thresholds_are_visible() {
        let model = model_with(
            stats(None, 128_000, 32_000),
            None,
            true,
            FullCompactionState::Idle,
        );
        let warnings = model.warning_texts();
        assert_eq!(warnings.len(), 1);
        assert!(warnings[0].contains("below the 1,000,000 baseline"));
        assert!(warnings[0].contains("thresholds were recomputed"));
        let bar = meter_bar_text(&model);
        assert!(bar.contains("— / 128,000"));

        let mut harness = meter_harness(model);
        harness.run();
        assert!(
            harness
                .query_by_label_contains("1M baseline does not apply")
                .is_some()
        );
        assert!(
            harness
                .query_by_label_contains("thresholds were recomputed")
                .is_some()
        );

        open_popover(&mut harness, &bar);
        assert!(
            harness
                .query_by_label_contains(
                    "reminder 51,200 | hard push 64,000 | enforce 76,800 | complete 93,952"
                )
                .is_some()
        );
    }

    #[test]
    fn output_limit_warning_is_visible() {
        let model = model_with(
            stats(None, 1_000_000, 997_952),
            None,
            true,
            FullCompactionState::Idle,
        );
        let warnings = model.warning_texts();
        assert_eq!(warnings.len(), 1);
        assert!(warnings[0].contains("Output limit O = 997,952 >= W - B = 997,952"));
        assert!(warnings[0].contains("no effective input budget remains"));
        let bar = meter_bar_text(&model);
        assert!(bar.contains("— / 1,000,000"));

        let mut harness = meter_harness(model);
        harness.run();
        assert!(
            harness
                .query_by_label_contains("Output limit O = 997,952 >= W - B = 997,952")
                .is_some()
        );
    }

    #[test]
    fn popover_shows_summary_image_and_compactable_values() {
        let mut stats = stats(Some(412_800), 1_000_000, 128_000);
        stats.summaries = SummaryAggregate {
            count: 2,
            chars: 7_200,
        };
        stats.images = ImageAggregate {
            count: 3,
            bytes: 1_830_412,
        };
        stats.compactable = CompactableAggregate {
            span: Some(BlockRange::new(BlockId(3), BlockId(87)).unwrap()),
            count: 85,
            chars: 240_000,
            tool_results: 140,
        };
        let model = model_with(
            stats,
            Some(ReminderTier::Soft),
            true,
            FullCompactionState::Idle,
        );
        let bar = meter_bar_text(&model);
        let mut harness = meter_harness(model);
        harness.run();
        assert!(harness.query_by_label("Context details").is_none());

        open_popover(&mut harness, &bar);
        assert!(harness.query_by_label("Context details").is_some());
        assert!(
            harness
                .query_by_label("Context window W: 1,000,000 tokens")
                .is_some()
        );
        assert!(
            harness
                .query_by_label("Output reserve O: 128,000 tokens")
                .is_some()
        );
        assert!(
            harness
                .query_by_label("Safety margin B: 2,048 tokens")
                .is_some()
        );
        assert!(
            harness
                .query_by_label("Effective input budget E: 869,952 tokens")
                .is_some()
        );
        assert!(
            harness
                .query_by_label("Last input tokens: 412,800")
                .is_some()
        );
        assert!(harness.query_by_label("Active tier: soft").is_some());
        assert!(
            harness
                .query_by_label("Live summaries: 2 (7,200 chars)")
                .is_some()
        );
        assert!(
            harness
                .query_by_label("Projected images: 3 (1,830,412 bytes)")
                .is_some()
        );
        assert!(
            harness
                .query_by_label(
                    "Compactable blocks: 85 (240,000 chars, 140 tool results) (block 3..87)"
                )
                .is_some()
        );
        assert!(
            harness
                .query_by_label_contains(
                    "reminder 400,000 | hard push 500,000 | enforce 600,000 | complete 800,000"
                )
                .is_some()
        );
        assert!(
            harness
                .query_by_label_contains("Thresholds: reminder 40% | hard push 50% | enforce 60% | complete 80% | retain 0.20")
                .is_some()
        );

        harness.get_by_label(&bar).click();
        harness.run();
        assert!(harness.query_by_label("Context details").is_none());
        assert!(!harness.state().meter_state.is_popover_open());
    }

    #[test]
    fn idle_full_compaction_triggers_request_even_with_empty_compactable() {
        let model = model_with(
            stats(None, 1_000_000, 128_000),
            None,
            true,
            FullCompactionState::Idle,
        );
        let bar = meter_bar_text(&model);
        let mut harness = meter_harness(model);
        harness.run();
        open_popover(&mut harness, &bar);
        harness.get_by_label("Full compaction").click();
        harness.run();
        assert_eq!(
            harness.state().action,
            Some(ContextMeterAction::RequestFullCompaction)
        );
    }

    #[test]
    fn full_compaction_disabled_when_not_idle() {
        let model = model_with(
            stats(None, 1_000_000, 128_000),
            None,
            false,
            FullCompactionState::Idle,
        );
        let bar = meter_bar_text(&model);
        let mut harness = meter_harness(model);
        harness.run();
        open_popover(&mut harness, &bar);
        assert!(
            harness
                .query_by_label("Full compaction is available when the session is idle.")
                .is_some()
        );
        harness.get_by_label("Full compaction").click();
        harness.run();
        assert_eq!(harness.state().action, None);
    }

    #[test]
    fn full_compaction_in_progress_shows_progress_and_stop() {
        let model = model_with(
            stats(None, 1_000_000, 128_000),
            None,
            false,
            FullCompactionState::InProgress,
        );
        let bar = meter_bar_text(&model);
        let mut harness = meter_harness(model);
        harness.run_steps(2);
        harness.get_by_label(&bar).click();
        harness.run_steps(4);
        assert!(
            harness
                .query_by_label("Full compaction in progress")
                .is_some()
        );
        harness.get_by_label("Stop").click();
        harness.run_steps(4);
        assert_eq!(
            harness.state().action,
            Some(ContextMeterAction::StopCompaction)
        );
    }

    #[test]
    fn full_compaction_noop_and_error_outcomes_are_typed_and_visible() {
        let noop = AgentError::Tool(ToolError::Compaction(CompactionError::Noop {
            reason: "no eligible prefix".to_owned(),
        }));
        assert_eq!(
            FullCompactionOutcome::from_agent_error(&noop),
            FullCompactionOutcome::Noop {
                reason: "no eligible prefix".to_owned(),
            }
        );
        assert_eq!(
            FullCompactionOutcome::from_agent_error(&AgentError::Tool(ToolError::Cancelled)),
            FullCompactionOutcome::Cancelled
        );
        assert_eq!(
            FullCompactionOutcome::from_agent_error(&AgentError::InvalidState(
                "full compaction is unavailable while a turn is active".to_owned()
            )),
            FullCompactionOutcome::Error {
                message:
                    "invalid session state: full compaction is unavailable while a turn is active"
                        .to_owned(),
            }
        );
        assert_eq!(
            FullCompactionOutcome::from_status(&CompactionStatus::Ok),
            FullCompactionOutcome::Completed
        );
        assert_eq!(
            FullCompactionOutcome::from_status(&CompactionStatus::Failed {
                error: "provider failed".to_owned(),
            }),
            FullCompactionOutcome::Error {
                message: "provider failed".to_owned(),
            }
        );
        assert_eq!(
            FullCompactionOutcome::from_status(&CompactionStatus::Cancelled),
            FullCompactionOutcome::Cancelled
        );

        let noop_model = model_with(
            stats(None, 1_000_000, 128_000),
            None,
            true,
            FullCompactionState::Finished(FullCompactionOutcome::Noop {
                reason: "no eligible prefix".to_owned(),
            }),
        );
        let bar = meter_bar_text(&noop_model);
        let mut harness = meter_harness(noop_model);
        harness.run();
        assert!(
            harness
                .query_all_by_label_contains("No eligible content to compact: no eligible prefix")
                .next()
                .is_some()
        );
        assert!(
            harness
                .query_all_by_label_contains("The transcript was not changed.")
                .next()
                .is_some()
        );
        open_popover(&mut harness, &bar);
        assert!(
            harness
                .query_all_by_label_contains("No eligible content to compact: no eligible prefix")
                .count()
                >= 2,
            "outcome is shown in both the bar and the open popover"
        );

        let error_model = model_with(
            stats(None, 1_000_000, 128_000),
            None,
            true,
            FullCompactionState::Finished(FullCompactionOutcome::Error {
                message: "provider failed".to_owned(),
            }),
        );
        let mut harness = meter_harness(error_model);
        harness.run();
        assert!(
            harness
                .query_by_label_contains("Full compaction failed: provider failed")
                .is_some()
        );

        assert_eq!(
            FullCompactionOutcome::Completed.message(),
            "Full compaction completed."
        );
        assert_eq!(
            FullCompactionOutcome::Cancelled.message(),
            "Full compaction cancelled."
        );
    }

    #[test]
    fn compact_footer_meter_omits_the_cache_rate() {
        use egui_kittest::kittest::Queryable as _;

        let mut model = model_with(
            stats(Some(412_800), 1_000_000, 128_000),
            None,
            true,
            FullCompactionState::Idle,
        );
        model.stats.since_compaction_cache = CacheUsage {
            input_tokens: 400,
            cached_input_tokens: 380,
            requests: 2,
        };
        let mut harness = egui_kittest::Harness::builder()
            .with_context_setup(crate::app::install_system_fonts)
            .allow_missing_glyphs()
            .build_ui_state(
                |ui, state: &mut (ContextMeterState, Option<ContextMeterModel>)| {
                    if let Some(model) = state.1.as_ref() {
                        let _ = show_compact_context_meter(ui, &mut state.0, model, None);
                    }
                },
                (ContextMeterState::default(), Some(model)),
            );
        harness.run();
        assert!(
            harness.query_by_label_contains("Context 41.3%").is_some(),
            "the footer meter still reads the exact context percentage"
        );
        assert!(
            harness.query_by_label_contains("cache").is_none(),
            "cache rate lives on the top-bar Context Tape readout, not the footer meter"
        );
    }
}
