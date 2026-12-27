//! Exact context usage indicator, details popover, and Full compaction action.
//!
//! The meter reads the single projection's exact provider-reported `last_input_tokens` and the
//! exact effective input budget `E` from [`ContextStats`]; it never invents a token estimate.
//! Warnings and thresholds come from the core-owned [`CompactionPolicy`].

use egui::{CornerRadius, RichText, Sense, Ui};
use harutal_agent::protocol::AgentError;
use harutal_core::compaction::{CompactionPolicy, CompactionWarning, ContextStats};
use harutal_core::error::{CompactionError, ToolError};
use harutal_core::events::{CompactionStatus, ReminderTier};

use crate::inspector::paint_threshold_bar;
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

/// Returns the exact last input token count, or [`UNMEASURED`] when unavailable.
#[must_use]
pub fn last_input_tokens_text(stats: &ContextStats) -> String {
    stats
        .last_input_tokens
        .map_or_else(|| UNMEASURED.to_owned(), format_count)
}

/// Returns the exact `last_input_tokens / E` ratio text, using [`UNMEASURED`] for the numerator.
#[must_use]
pub fn ratio_text(stats: &ContextStats) -> String {
    format!(
        "{} / {}",
        last_input_tokens_text(stats),
        format_count(stats.effective_input_tokens)
    )
}

/// Returns the exact usage percentage with one decimal place, or [`UNMEASURED`].
#[must_use]
pub fn percent_text(stats: &ContextStats) -> String {
    let Some(tokens) = stats.last_input_tokens else {
        return UNMEASURED.to_owned();
    };
    let effective = stats.effective_input_tokens;
    if effective == 0 {
        return UNMEASURED.to_owned();
    }
    let effective = u128::from(effective);
    let tenths = (u128::from(tokens) * 1_000 + effective / 2) / effective;
    let whole = tenths / 10;
    let fraction = tenths % 10;
    format!("{whole}.{fraction}%")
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
    text
}

/// Returns the configured compaction ratios.
#[must_use]
pub fn ratios_summary(policy: &CompactionPolicy) -> String {
    let thresholds = policy.thresholds;
    let reminder = thresholds.reminder.get();
    let hard_push = thresholds.hard_push.get();
    let enforce = thresholds.enforce.get();
    let complete = thresholds.complete.get();
    let retain = thresholds.retain.get();
    format!(
        "Ratios: reminder {reminder:.2} | hard push {hard_push:.2} | enforce {enforce:.2} | complete {complete:.2} | retain {retain:.2}"
    )
}

/// Returns the exact recomputed tier thresholds for the effective input budget.
#[must_use]
pub fn thresholds_summary(policy: &CompactionPolicy, effective_input_tokens: u64) -> String {
    let thresholds = policy.thresholds.tier_thresholds(effective_input_tokens);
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
    let meter_response = ui.button(RichText::new(bar_text));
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
/// Displays the `68×5 px` threshold bar (`40/50/60/80%` ticks), exact percentage button
/// (clickable to open the `Context details` popover and `Full compaction` control), and an
/// optional green cache-hit readout when cached input tokens are present.
pub fn show_compact_context_meter(
    ui: &mut Ui,
    state: &mut ContextMeterState,
    model: &ContextMeterModel,
    mut tooltips: Option<&mut ParadoxTooltipState>,
) -> Option<ContextMeterAction> {
    let theme = HarutalTheme::from_ctx(ui.ctx());
    let fill_fraction = match model.stats.last_input_tokens {
        Some(tokens) if model.stats.effective_input_tokens > 0 => {
            (tokens as f64 / model.stats.effective_input_tokens as f64).clamp(0.0, 1.0) as f32
        }
        _ => 0.0,
    };

    let bar_resp = paint_threshold_bar(ui, 68.0, 5.0, fill_fraction, &model.policy, &theme);
    if let Some(tips) = tooltips.as_deref_mut() {
        tips.register_trigger(&bar_resp, TipId::ContextMeter);
    }

    let mut label = format!("Context {}", percent_text(&model.stats));
    if let Some(tier) = model.active_tier {
        label.push_str(" · ");
        label.push_str(tier_text(tier));
    }
    let meter_response = ui.add(theme.quiet_button(label, state.popover_open));
    if let Some(tips) = tooltips.as_deref_mut() {
        tips.register_trigger(&meter_response, TipId::ContextMeter);
    }
    if meter_response.clicked() {
        state.popover_open = !state.popover_open;
    }

    if let (Some(inp), Some(cached)) = (
        model.stats.last_input_tokens,
        model.stats.last_cached_input_tokens,
    ) && inp > 0
        && cached > 0
    {
        let cache_pct = (cached as f64 / inp as f64 * 100.0).clamp(0.0, 100.0);
        let cache_resp = ui.add(
            egui::Label::new(
                RichText::new(format!("{cache_pct:.0}% cached"))
                    .monospace()
                    .small()
                    .color(theme.pos),
            )
            .sense(Sense::hover()),
        );
        if let Some(tips) = tooltips {
            tips.register_trigger(&cache_resp, TipId::CacheHit);
        }
    }

    let warnings = model.warning_texts();
    show_context_popover(&meter_response, state, model, &warnings, &theme)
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
            let fill_fraction = match model.stats.last_input_tokens {
                Some(tokens) if model.stats.effective_input_tokens > 0 => {
                    (tokens as f64 / model.stats.effective_input_tokens as f64).clamp(0.0, 1.0)
                        as f32
                }
                _ => 0.0,
            };
            paint_threshold_bar(ui, 320.0, 6.0, fill_fraction, &model.policy, theme);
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
            if let Some(tier) = model.active_tier {
                ui.label(format!("Active tier: {}", tier_text(tier)));
            } else {
                ui.label("Active tier: none");
            }
            ui.label(ratios_summary(&model.policy));
            ui.label(thresholds_summary(
                &model.policy,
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
                        .add_enabled(
                            enabled,
                            egui::Button::new("Full compaction")
                                .corner_radius(CornerRadius::same(CORNER_RADIUS_PX)),
                        )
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

    fn stats(last: Option<u64>, window: u64, output: u64) -> ContextStats {
        let policy = CompactionPolicy::default();
        let window = NonZeroU64::new(window).unwrap();
        let output = NonZeroU64::new(output).unwrap();
        ContextStats {
            last_input_tokens: last,
            last_cached_input_tokens: None,
            protected_user_seq: None,
            context_window: window,
            output_limit_tokens: output,
            effective_input_tokens: policy.effective_input_budget(window, output),
            reminder_ratio: policy.thresholds.reminder,
            hard_push_ratio: policy.thresholds.hard_push,
            enforce_ratio: policy.thresholds.enforce,
            complete_ratio: policy.thresholds.complete,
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
        assert_eq!(ratio_text(&measured), "412,800 / 869,952");
        assert_eq!(percent_text(&measured), "47.5%");

        let full = stats(Some(869_952), 1_000_000, 128_000);
        assert_eq!(percent_text(&full), "100.0%");
        let zero = stats(Some(0), 1_000_000, 128_000);
        assert_eq!(percent_text(&zero), "0.0%");

        let unmeasured = stats(None, 1_000_000, 128_000);
        assert_eq!(last_input_tokens_text(&unmeasured), UNMEASURED);
        assert_eq!(ratio_text(&unmeasured), "— / 869,952");
        assert_eq!(percent_text(&unmeasured), UNMEASURED);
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
        assert!(text.contains("412,800 / 869,952"));
        assert!(text.contains("47.5%"));
        assert!(text.contains("tier: hard"));

        assert_eq!(tier_text(ReminderTier::Soft), "soft");
        assert_eq!(tier_text(ReminderTier::Hard), "hard");
        assert_eq!(tier_text(ReminderTier::Enforced), "enforced");

        let unmeasured = stats(None, 1_000_000, 128_000);
        let model = model_with(unmeasured, None, true, FullCompactionState::Idle);
        let text = meter_bar_text(&model);
        assert!(text.contains("— / 869,952"));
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
        assert!(bar.contains("— / 93,952"));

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
                    "reminder 37,581 | hard push 46,976 | enforce 56,372 | complete 75,162"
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
        assert!(bar.contains("— / 0"));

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
                    "reminder 347,981 | hard push 434,976 | enforce 521,972 | complete 695,962"
                )
                .is_some()
        );
        assert!(
            harness
                .query_by_label_contains("Ratios: reminder 0.40 | hard push 0.50 | enforce 0.60 | complete 0.80 | retain 0.20")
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
}
