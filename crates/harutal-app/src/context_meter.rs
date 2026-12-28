//! Exact context usage numbers shared by the Context Tape and the Paradox Context card.
//!
//! The model reads the single projection's exact provider-reported `last_input_tokens` and the
//! exact effective input budget `E` from [`ContextStats`]; it never invents a token estimate.
//! Thresholds come from the core-owned [`CompactionPolicy`]. The rendered surface is the Paradox
//! Context card (`paradox_tooltip.rs`); there is no separate meter or popover.

use harutal_agent::protocol::AgentError;
use harutal_core::compaction::{CacheUsage, CompactionPolicy, ContextStats};
use harutal_core::error::{CompactionError, ToolError};
use harutal_core::events::CompactionStatus;

/// Em-dash placeholder shown when exact provider usage is unavailable.
pub const UNMEASURED: &str = "—";

/// Exact live context numbers for the active session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContextMeterModel {
    /// Exact context statistics from the single projection.
    pub stats: ContextStats,
    /// Validated compaction policy used for recomputed thresholds.
    pub policy: CompactionPolicy,
    /// Whether the session is idle (enables Full compaction).
    pub idle: bool,
    /// Progress or last typed outcome of a Full compaction request.
    pub full_compaction: FullCompactionState,
}

impl ContextMeterModel {
    /// Builds the model from exact stats, policy, idle flag, and compaction state.
    #[must_use]
    pub fn new(
        stats: ContextStats,
        policy: CompactionPolicy,
        idle: bool,
        full_compaction: FullCompactionState,
    ) -> Self {
        Self {
            stats,
            policy,
            idle,
            full_compaction,
        }
    }
}

/// Progress or last typed outcome of a Full compaction request.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum FullCompactionState {
    /// No request is running and no outcome is being shown.
    #[default]
    Idle,
    /// Host complete compaction is in progress; the Context card shows progress and Stop.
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

#[cfg(test)]
mod tests {
    use std::num::NonZeroU64;

    use harutal_core::compaction::{CompactableAggregate, ImageAggregate, SummaryAggregate};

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
    }
}
