//! Exact context budgets, thresholds, compaction units, and statistics.
//!
//! All budget arithmetic uses exact `u64` values derived from exact provider-reported
//! token usage and exact Unicode character counts. There is no approximate token estimator.

use std::collections::BTreeMap;
use std::fmt;
use std::num::NonZeroU64;

use nutype::nutype;
use serde::de::{self, Visitor};
use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::error::CoreError;
use crate::ids::{BlockId, BlockRange, Seq, ToolName, TurnId};
use crate::memory::MemoryManifest;
use crate::source::SourceState;

/// Baseline context window for unknown models: 1,000,000 tokens (ADR 0024).
pub const CONTEXT_WINDOW_BASELINE: u64 = 1_000_000;

/// Fallback output token limit for unknown models: 128,000 tokens.
pub const DEFAULT_OUTPUT_LIMIT_TOKENS: u64 = 128_000;

/// Default safety margin `B` subtracted from the effective input budget.
pub const DEFAULT_SAFETY_MARGIN_TOKENS: u64 = 2_048;

/// Default cap on a summary's exact Unicode character count.
pub const DEFAULT_MAX_SUMMARY_CHARS: u64 = 128_000;

/// Default minimum provider-reported input-token growth between repeated reminders (ADR 0034).
pub const DEFAULT_REMINDER_INTERVAL_TOKENS: u64 = 50_000;

/// Maximum number of shadowed user-message source seqs listed per summary row (ADR 0046).
pub const MAX_SUMMARY_USER_SOURCES: u32 = 64;

/// A finite ratio strictly between 0 and 1, used for compaction thresholds.
#[nutype(
    validate(finite, greater = 0.0, less = 1.0),
    derive(Debug, Clone, Copy, PartialEq, PartialOrd, Serialize, Deserialize)
)]
pub struct Ratio(f64);

impl Eq for Ratio {}

impl Ratio {
    /// Returns the inner ratio value.
    #[must_use]
    pub fn get(self) -> f64 {
        self.into_inner()
    }
}

/// Splits a ratio in `(0, 1)` into an exact integer significand and a power-of-two denominator.
///
/// The ratio is interpreted as `significand / 2^denominator_exponent` using the exact IEEE 754
/// binary representation, so threshold arithmetic never accumulates floating-point error.
fn ratio_parts(ratio: Ratio) -> (u64, u32) {
    let bits = ratio.get().to_bits();
    let exponent = ((bits >> 52) & 0x7ff) as i32;
    let mantissa = bits & ((1u64 << 52) - 1);
    if exponent == 0 {
        (mantissa, 1074)
    } else {
        ((1u64 << 52) | mantissa, (1075 - exponent) as u32)
    }
}

/// If `ratio` matches a decimal rational `k / 1_000_000` within IEEE-754 rounding tolerance,
/// returns `Some((k, 1_000_000))` so `0.40 * 1_000_000` evaluates to exact `400_000` rather than
/// `400_001` from binary64's `0.4000000000000000222...` representation.
fn exact_decimal_parts(ratio: Ratio) -> Option<(u64, u64)> {
    const SCALE: u64 = 1_000_000;
    let raw = ratio.get();
    let scaled = (raw * SCALE as f64).round();
    if scaled >= 1.0 && scaled < SCALE as f64 {
        let num = scaled as u64;
        if (raw - (num as f64 / SCALE as f64)).abs() <= 1e-15 {
            return Some((num, SCALE));
        }
    }
    None
}

/// Computes `ceil(value * ratio)` exactly for a ratio in `(0, 1)`.
fn mul_ratio_ceil(value: u64, ratio: Ratio) -> u64 {
    if value == 0 {
        return 0;
    }
    if let Some((num, den)) = exact_decimal_parts(ratio) {
        let quotient = (u128::from(value) * u128::from(num)).div_ceil(u128::from(den));
        return u64::try_from(quotient).unwrap_or(u64::MAX);
    }
    let (significand, denominator_exponent) = ratio_parts(ratio);
    if denominator_exponent >= 128 {
        // value * ratio is strictly between 0 and 1.
        return 1;
    }
    let numerator = u128::from(value) * u128::from(significand);
    let denominator = 1u128 << denominator_exponent;
    let quotient = numerator.div_ceil(denominator);
    u64::try_from(quotient).unwrap_or(u64::MAX)
}

/// Computes `floor(value * ratio)` exactly for a ratio in `(0, 1)`.
fn mul_ratio_floor(value: u64, ratio: Ratio) -> u64 {
    if value == 0 {
        return 0;
    }
    if let Some((num, den)) = exact_decimal_parts(ratio) {
        let quotient = (u128::from(value) * u128::from(num)) / u128::from(den);
        return u64::try_from(quotient).unwrap_or(u64::MAX);
    }
    let (significand, denominator_exponent) = ratio_parts(ratio);
    if denominator_exponent >= 128 {
        return 0;
    }
    let numerator = u128::from(value) * u128::from(significand);
    let denominator = 1u128 << denominator_exponent;
    u64::try_from(numerator / denominator).unwrap_or(u64::MAX)
}

/// One compaction escalation threshold, configured either as a fraction of the model's total
/// native context window `W` (e.g. `0.40` / `40%`) or as an exact provider-reported input token
/// count (e.g. `400_000`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CompactionThreshold {
    /// Open-interval fraction `(0, 1)` of the total model native context window `W`.
    Ratio(Ratio),
    /// Exact provider-reported input token count (`>= 1`).
    Tokens(NonZeroU64),
}

impl CompactionThreshold {
    /// Constructs a ratio threshold strictly inside `(0, 1)`.
    ///
    /// # Errors
    ///
    /// Returns [`RatioError`] when `value` is non-finite or outside `(0, 1)`.
    pub fn ratio(value: f64) -> Result<Self, RatioError> {
        Ratio::try_new(value).map(Self::Ratio)
    }

    /// Constructs an exact positive token threshold.
    #[must_use]
    pub const fn tokens(value: NonZeroU64) -> Self {
        Self::Tokens(value)
    }

    /// Parses a user-entered threshold:
    /// - `"40%"` or `"42.5%"` -> percentage of native context window `W` (`0 < p < 100`)
    /// - `"0.40"` -> decimal ratio of native context window `W` (`0 < r < 1`)
    /// - `"400000"`, `"400,000"`, `"400_000"` -> exact provider-reported input token count (`>= 1`)
    ///
    /// # Errors
    ///
    /// Returns a human-readable validation message when the input cannot be parsed or is out of
    /// bounds.
    pub fn parse(raw: &str) -> Result<Self, String> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Err(
                "enter a percentage like 40% (or 0.40), or an exact token count like 400000"
                    .to_owned(),
            );
        }
        if let Some(pct_raw) = trimmed.strip_suffix('%') {
            let cleaned: String = pct_raw
                .trim()
                .chars()
                .filter(|ch| *ch != ',' && *ch != '_')
                .collect();
            let pct = cleaned
                .parse::<f64>()
                .map_err(|_error| "percentage must be a number between 0% and 100%".to_owned())?;
            if !pct.is_finite() || pct <= 0.0 || pct >= 100.0 {
                return Err("percentage must be strictly between 0% and 100%".to_owned());
            }
            let ratio = Ratio::try_new(pct / 100.0)
                .map_err(|_error| "percentage must be strictly between 0% and 100%".to_owned())?;
            return Ok(Self::Ratio(ratio));
        }
        if trimmed.contains('.')
            || trimmed.contains('e')
            || trimmed.contains('E')
            || trimmed.starts_with('-')
        {
            let value = trimmed.parse::<f64>().map_err(|_error| {
                "must be a decimal in (0, 1), a %, or a positive token count".to_owned()
            })?;
            let ratio = Ratio::try_new(value)
                .map_err(|_error| "ratio must be finite and strictly between 0 and 1".to_owned())?;
            return Ok(Self::Ratio(ratio));
        }
        let cleaned: String = trimmed
            .chars()
            .filter(|ch| *ch != ',' && *ch != '_')
            .collect();
        let value = cleaned.parse::<u64>().map_err(|_error| {
            "enter a percentage like 40% (or 0.40), or an exact token count like 400000".to_owned()
        })?;
        let nonzero = NonZeroU64::new(value)
            .ok_or_else(|| "token threshold must be greater than 0".to_owned())?;
        Ok(Self::Tokens(nonzero))
    }

    /// Resolves this threshold to an uncapped token count against total native context window `w`.
    #[must_use]
    pub fn resolve_raw(self, context_window: u64) -> u64 {
        match self {
            Self::Ratio(ratio) => mul_ratio_ceil(context_window, ratio),
            Self::Tokens(tokens) => tokens.get(),
        }
    }

    /// Returns this threshold as a `Ratio` of `context_window` (exact for `Ratio`, clamped to
    /// `(0, 1)` for `Tokens`) for wire compatibility with `ContextStats` ratio fields.
    #[must_use]
    #[expect(
        clippy::expect_used,
        clippy::missing_panics_doc,
        reason = "clamped fraction is guaranteed finite and strictly inside (0, 1)"
    )]
    pub fn as_ratio_of(self, context_window: u64) -> Ratio {
        match self {
            Self::Ratio(ratio) => ratio,
            Self::Tokens(tokens) => {
                let denom = context_window.max(1) as f64;
                let clamped = (tokens.get() as f64 / denom).clamp(1e-9, 1.0 - 1e-9);
                Ratio::try_new(clamped).expect("clamped ratio lies in (0, 1)")
            }
        }
    }

    /// Formats a concise human-facing label (`40%` for ratios, `400,000` for exact tokens).
    #[must_use]
    pub fn display_label(self) -> String {
        match self {
            Self::Ratio(ratio) => format_ratio_percent(ratio),
            Self::Tokens(tokens) => format_grouped_u64(tokens.get()),
        }
    }

    /// Formats a compact label (`40%` for ratios, `400k` or `350,500` for exact tokens).
    #[must_use]
    pub fn short_label(self) -> String {
        match self {
            Self::Ratio(ratio) => format_ratio_percent(ratio),
            Self::Tokens(tokens) => {
                let n = tokens.get();
                if n >= 1_000_000 && n.is_multiple_of(1_000_000) {
                    format!("{}M", n / 1_000_000)
                } else if n >= 1_000 && n.is_multiple_of(1_000) {
                    format!("{}k", n / 1_000)
                } else {
                    format_grouped_u64(n)
                }
            }
        }
    }
}

fn format_ratio_percent(ratio: Ratio) -> String {
    let pct = ratio.get() * 100.0;
    let rounded = pct.round();
    if (pct - rounded).abs() < 1e-6 {
        format!("{}%", rounded as u64)
    } else {
        let formatted = format!("{pct:.2}");
        let trimmed = formatted.trim_end_matches('0').trim_end_matches('.');
        format!("{trimmed}%")
    }
}

fn format_grouped_u64(value: u64) -> String {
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

impl From<Ratio> for CompactionThreshold {
    fn from(ratio: Ratio) -> Self {
        Self::Ratio(ratio)
    }
}

impl fmt::Display for CompactionThreshold {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Ratio(ratio) => formatter.write_str(&format_ratio_percent(*ratio)),
            Self::Tokens(tokens) => write!(formatter, "{}", tokens.get()),
        }
    }
}

impl Serialize for CompactionThreshold {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::Ratio(ratio) => serializer.serialize_f64(ratio.get()),
            Self::Tokens(tokens) => serializer.serialize_u64(tokens.get()),
        }
    }
}

impl<'de> Deserialize<'de> for CompactionThreshold {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct ThresholdVisitor;

        impl Visitor<'_> for ThresholdVisitor {
            type Value = CompactionThreshold;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str(
                    "a ratio strictly between 0 and 1, a positive integer token count, or a threshold string like \"40%\" or \"400000\"",
                )
            }

            fn visit_f64<E: de::Error>(self, value: f64) -> Result<Self::Value, E> {
                Ratio::try_new(value)
                    .map(CompactionThreshold::Ratio)
                    .map_err(E::custom)
            }

            fn visit_u64<E: de::Error>(self, value: u64) -> Result<Self::Value, E> {
                NonZeroU64::new(value)
                    .map(CompactionThreshold::Tokens)
                    .ok_or_else(|| E::custom("token threshold must be greater than 0"))
            }

            fn visit_i64<E: de::Error>(self, value: i64) -> Result<Self::Value, E> {
                if value <= 0 {
                    return Err(E::custom("token threshold must be greater than 0"));
                }
                NonZeroU64::new(value as u64)
                    .map(CompactionThreshold::Tokens)
                    .ok_or_else(|| E::custom("token threshold must be greater than 0"))
            }

            fn visit_str<E: de::Error>(self, value: &str) -> Result<Self::Value, E> {
                CompactionThreshold::parse(value).map_err(E::custom)
            }
        }

        deserializer.deserialize_any(ThresholdVisitor)
    }
}

/// Validated compaction thresholds. The four escalation thresholds are strictly ascending.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct CompactionThresholds {
    /// Soft reminder threshold (default 40% of native context window `W`, or exact tokens).
    pub reminder: CompactionThreshold,
    /// Hard-push reminder threshold (default 50% of `W`, or exact tokens).
    pub hard_push: CompactionThreshold,
    /// Enforcement threshold (default 60% of `W`, or exact tokens).
    pub enforce: CompactionThreshold,
    /// Complete-compaction threshold (default 80% of `W`, or exact tokens).
    pub complete: CompactionThreshold,
    /// Retained-tail ratio of current projected characters (default 0.20).
    pub retain: Ratio,
}

impl CompactionThresholds {
    /// Creates thresholds, enforcing strict ascending order across all same-unit escalation
    /// thresholds (ratios strictly in `0 < r1 < r2 < 1`, exact token counts strictly ascending).
    ///
    /// When mixing ratios and exact tokens, call [`Self::validate_for_window`] against the active
    /// model's native context window `W` to verify the resolved ordering as well.
    ///
    /// `retain` is validated independently by `Ratio` to lie in `(0, 1)`.
    ///
    /// # Errors
    ///
    /// Returns `CoreError::InvalidCompactionThresholds` when the escalation thresholds are not
    /// strictly ascending.
    pub fn new(
        reminder: impl Into<CompactionThreshold>,
        hard_push: impl Into<CompactionThreshold>,
        enforce: impl Into<CompactionThreshold>,
        complete: impl Into<CompactionThreshold>,
        retain: Ratio,
    ) -> Result<Self, CoreError> {
        let reminder = reminder.into();
        let hard_push = hard_push.into();
        let enforce = enforce.into();
        let complete = complete.into();
        let ordered = [reminder, hard_push, enforce, complete];
        for i in 0..ordered.len() {
            for j in (i + 1)..ordered.len() {
                match (ordered[i], ordered[j]) {
                    (CompactionThreshold::Ratio(a), CompactionThreshold::Ratio(b))
                        if a.get() >= b.get() =>
                    {
                        return Err(CoreError::InvalidCompactionThresholds {
                            reason: "compaction thresholds must satisfy reminder < hard_push < enforce < complete"
                                .to_owned(),
                        });
                    }
                    (CompactionThreshold::Tokens(a), CompactionThreshold::Tokens(b))
                        if a.get() >= b.get() =>
                    {
                        return Err(CoreError::InvalidCompactionThresholds {
                            reason: "compaction thresholds must satisfy reminder < hard_push < enforce < complete"
                                .to_owned(),
                        });
                    }
                    _ => {}
                }
            }
        }
        Ok(Self {
            reminder,
            hard_push,
            enforce,
            complete,
            retain,
        })
    }

    /// Validates that the resolved token thresholds against `context_window` (`W`) are strictly
    /// ascending (`reminder < hard_push < enforce < complete`).
    ///
    /// # Errors
    ///
    /// Returns `CoreError::InvalidCompactionThresholds` when any earlier tier resolves to at least
    /// a later tier for `context_window`.
    pub fn validate_for_window(
        &self,
        context_window: NonZeroU64,
    ) -> Result<TierThresholds, CoreError> {
        let w = context_window.get();
        let reminder = self.reminder.resolve_raw(w);
        let hard_push = self.hard_push.resolve_raw(w);
        let enforce = self.enforce.resolve_raw(w);
        let complete = self.complete.resolve_raw(w);
        if reminder < hard_push && hard_push < enforce && enforce < complete {
            Ok(TierThresholds {
                reminder,
                hard_push,
                enforce,
                complete,
            })
        } else {
            Err(CoreError::InvalidCompactionThresholds {
                reason: format!(
                    "resolved thresholds for context window {} must satisfy reminder ({reminder}) < hard_push ({hard_push}) < enforce ({enforce}) < complete ({complete})",
                    format_grouped_u64(w)
                ),
            })
        }
    }

    /// Returns the uncapped configured thresholds resolved against total native context window
    /// `context_window` (`W`), before capping to the live input budget.
    #[must_use]
    pub fn raw_tier_thresholds(&self, context_window: u64) -> TierThresholds {
        TierThresholds {
            reminder: self.reminder.resolve_raw(context_window),
            hard_push: self.hard_push.resolve_raw(context_window),
            enforce: self.enforce.resolve_raw(context_window),
            complete: self.complete.resolve_raw(context_window),
        }
    }

    /// Computes exact integer tier thresholds against total model native context `context_window`
    /// (`W`), capped monotonically against live available input budget `effective_input_budget`
    /// (`E = max(0, W - O - B)`) so compaction always triggers before exhausting `E`.
    #[must_use]
    pub fn tier_thresholds(
        &self,
        context_window: u64,
        effective_input_budget: u64,
    ) -> TierThresholds {
        let raw = self.raw_tier_thresholds(context_window);

        let complete = raw.complete.min(effective_input_budget);
        let enforce = raw.enforce.min(complete);
        let hard_push = raw.hard_push.min(enforce);
        let reminder = raw.reminder.min(hard_push);

        TierThresholds {
            reminder,
            hard_push,
            enforce,
            complete,
        }
    }

    /// Returns the escalation tiers whose configured threshold exceeds live input budget `E` and
    /// is therefore capped to `E` (in ascending tier order). When `E == 0`, every tier is capped
    /// and all four thresholds collapse to zero.
    #[must_use]
    pub fn capped_tiers(
        &self,
        context_window: u64,
        effective_input_budget: u64,
    ) -> Vec<CompactionTier> {
        let raw = self.raw_tier_thresholds(context_window);
        let mut capped = Vec::new();
        if raw.reminder > effective_input_budget {
            capped.push(CompactionTier::Soft);
        }
        if raw.hard_push > effective_input_budget {
            capped.push(CompactionTier::Hard);
        }
        if raw.enforce > effective_input_budget {
            capped.push(CompactionTier::Enforced);
        }
        if raw.complete > effective_input_budget {
            capped.push(CompactionTier::Complete);
        }
        capped
    }

    /// Returns the highest raw configured threshold that exceeds live input budget `E`, if any
    /// (excluding the `E == 0` case already covered by `OutputLimitExceedsInputBudget`).
    #[must_use]
    pub fn max_threshold_exceeding_live_budget(
        &self,
        context_window: u64,
        effective_input_budget: u64,
    ) -> Option<u64> {
        if effective_input_budget == 0 {
            return None;
        }
        [self.reminder, self.hard_push, self.enforce, self.complete]
            .into_iter()
            .map(|t| t.resolve_raw(context_window))
            .filter(|&raw| raw > effective_input_budget)
            .max()
    }

    /// Computes the retained-character budget `floor(current_chars * retain)`.
    #[must_use]
    pub fn retain_budget(&self, current_chars: u64) -> u64 {
        mul_ratio_floor(current_chars, self.retain)
    }
}

impl Default for CompactionThresholds {
    #[expect(clippy::expect_used, reason = "the default ratio constants are valid")]
    fn default() -> Self {
        Self {
            reminder: CompactionThreshold::Ratio(
                Ratio::try_new(0.40).expect("0.40 is a valid ratio"),
            ),
            hard_push: CompactionThreshold::Ratio(
                Ratio::try_new(0.50).expect("0.50 is a valid ratio"),
            ),
            enforce: CompactionThreshold::Ratio(
                Ratio::try_new(0.60).expect("0.60 is a valid ratio"),
            ),
            complete: CompactionThreshold::Ratio(
                Ratio::try_new(0.80).expect("0.80 is a valid ratio"),
            ),
            retain: Ratio::try_new(0.20).expect("0.20 is a valid ratio"),
        }
    }
}

/// Exact `u64` token thresholds for each compaction escalation tier.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct TierThresholds {
    /// Token threshold for the soft reminder tier.
    pub reminder: u64,
    /// Token threshold for the hard-push tier.
    pub hard_push: u64,
    /// Token threshold for the enforcement tier.
    pub enforce: u64,
    /// Token threshold for complete compaction.
    pub complete: u64,
}

/// Compaction escalation tier selected from exact provider-reported input tokens.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CompactionTier {
    /// Soft advisory reminder.
    Soft,
    /// Hard-push reminder.
    Hard,
    /// Enforcement tier: a valid committed `context.compact` is required in the step.
    Enforced,
    /// Complete-compaction tier.
    Complete,
}

/// A non-fatal warning about the effective context budget.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum CompactionWarning {
    /// The configured or discovered context window is below the 1,000,000-token baseline.
    ContextWindowBelowBaseline {
        /// The effective context window `W`.
        context_window: NonZeroU64,
        /// The 1,000,000-token baseline.
        baseline: NonZeroU64,
    },
    /// The output reserve is at least `W - B`, leaving no effective input budget.
    OutputLimitExceedsInputBudget {
        /// The effective context window `W`.
        context_window: NonZeroU64,
        /// The requested output reserve `O`.
        output_limit: NonZeroU64,
        /// The safety margin `B`.
        safety_margin_tokens: u64,
    },
}

/// Validated compaction policy configuration.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct CompactionPolicy {
    /// Whether automatic reminders and complete compaction are enabled.
    pub auto: bool,
    /// Validated escalation and retention ratios.
    pub thresholds: CompactionThresholds,
    /// Safety margin `B` subtracted from `W - O` (default 2,048 tokens).
    pub safety_margin_tokens: u64,
    /// Maximum exact Unicode character count for a summary (default 128,000).
    pub max_summary_chars: NonZeroU64,
    /// Minimum additional provider-reported input tokens before the same reminder tier is
    /// delivered again (default 50,000; `0` re-delivers on every due request).
    pub reminder_interval_tokens: u64,
}

impl Default for CompactionPolicy {
    fn default() -> Self {
        Self {
            auto: true,
            thresholds: CompactionThresholds::default(),
            safety_margin_tokens: DEFAULT_SAFETY_MARGIN_TOKENS,
            max_summary_chars: match NonZeroU64::new(DEFAULT_MAX_SUMMARY_CHARS) {
                Some(value) => value,
                None => NonZeroU64::MIN,
            },
            reminder_interval_tokens: DEFAULT_REMINDER_INTERVAL_TOKENS,
        }
    }
}

impl CompactionPolicy {
    /// Computes `E = max(0, W - O - B)` with saturating `u64` arithmetic.
    #[must_use]
    pub fn effective_input_budget(
        &self,
        context_window: NonZeroU64,
        output_limit: NonZeroU64,
    ) -> u64 {
        context_window
            .get()
            .saturating_sub(output_limit.get())
            .saturating_sub(self.safety_margin_tokens)
    }

    /// Selects the highest escalation tier reached by exact provider-reported input tokens
    /// against total native context window `context_window` (`W`) and live available input budget
    /// `effective_input_budget` (`E = max(0, W - O - B)`).
    ///
    /// Returns `None` when no provider usage is available or the tokens are below the soft
    /// reminder threshold.
    #[must_use]
    pub fn tier_for(
        &self,
        last_input_tokens: Option<u64>,
        context_window: u64,
        effective_input_budget: u64,
    ) -> Option<CompactionTier> {
        let tokens = last_input_tokens?;
        let thresholds = self
            .thresholds
            .tier_thresholds(context_window, effective_input_budget);
        if tokens >= thresholds.complete {
            Some(CompactionTier::Complete)
        } else if tokens >= thresholds.enforce {
            Some(CompactionTier::Enforced)
        } else if tokens >= thresholds.hard_push {
            Some(CompactionTier::Hard)
        } else if tokens >= thresholds.reminder {
            Some(CompactionTier::Soft)
        } else {
            None
        }
    }

    /// Reports visible warnings for the given effective context window and output reserve.
    #[must_use]
    pub fn warnings(
        &self,
        context_window: NonZeroU64,
        output_limit: NonZeroU64,
    ) -> Vec<CompactionWarning> {
        let mut warnings = Vec::new();
        let baseline = match NonZeroU64::new(CONTEXT_WINDOW_BASELINE) {
            Some(value) => value,
            None => NonZeroU64::MIN,
        };
        if context_window.get() < CONTEXT_WINDOW_BASELINE {
            warnings.push(CompactionWarning::ContextWindowBelowBaseline {
                context_window,
                baseline,
            });
        }
        if output_limit.get()
            >= context_window
                .get()
                .saturating_sub(self.safety_margin_tokens)
        {
            warnings.push(CompactionWarning::OutputLimitExceedsInputBudget {
                context_window,
                output_limit,
                safety_margin_tokens: self.safety_margin_tokens,
            });
        }
        warnings
    }
}

/// Cutoff for `drop_images_before`: either a completed block id or the active user message.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImageDropCutoff {
    /// Drop images in user messages strictly before this completed block's first sequence.
    BeforeBlock(BlockId),
    /// Drop images in user messages strictly before the active user message.
    BeforeActive,
}

impl Serialize for ImageDropCutoff {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::BeforeBlock(block_id) => serializer.serialize_str(&block_id.to_string()),
            Self::BeforeActive => serializer.serialize_str("active"),
        }
    }
}

impl<'de> Deserialize<'de> for ImageDropCutoff {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = String::deserialize(deserializer)?;
        if raw == "active" {
            return Ok(Self::BeforeActive);
        }
        BlockId::parse(&raw)
            .map(Self::BeforeBlock)
            .map_err(serde::de::Error::custom)
    }
}

/// Aggregate of currently live compactable blocks.
///
/// Invariant: `span` is `None` if and only if `count == 0`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct CompactableAggregate {
    /// Inclusive block-id span of the live blocks, or `None` when `count == 0`.
    pub span: Option<BlockRange>,
    /// Number of live compactable blocks.
    pub count: u32,
    /// Exact current projected character count of the live blocks.
    pub chars: u64,
    /// Number of currently un-dropped outer model-visible tool results in the live blocks.
    pub tool_results: u32,
}

impl CompactableAggregate {
    /// Returns whether no live compactable blocks exist.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.count == 0
    }

    /// Returns the first live block id, if any.
    #[must_use]
    pub fn from(&self) -> Option<BlockId> {
        self.span.map(|range| range.from)
    }

    /// Returns the last live block id, if any.
    #[must_use]
    pub fn to(&self) -> Option<BlockId> {
        self.span.map(|range| range.to)
    }
}

/// Aggregate of currently live summaries.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct SummaryAggregate {
    /// Number of live summaries.
    pub count: u32,
    /// Exact current projected character count of live summaries.
    pub chars: u64,
}

/// Aggregate of projected user-message images.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct ImageAggregate {
    /// Number of projected images.
    pub count: u32,
    /// Total byte size of projected images.
    pub bytes: u64,
}

/// One live block's statistics row inside a requested range.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BlockStatsRow {
    /// Stable 0-based block id.
    pub id: BlockId,
    /// The turn the block was produced in, when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn_id: Option<TurnId>,
    /// Exact current projected character count.
    pub chars: u64,
    /// Lazy exact measured tokens from consecutive uncompacted provider usage deltas.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub measured_tokens: Option<u64>,
    /// Number of currently un-dropped outer tool results in the block.
    pub tool_results: u32,
    /// Nested host tool call counts by canonical tool name.
    pub tools: BTreeMap<ToolName, u32>,
    /// Bounded one-line preview recorded at block completion.
    pub preview: String,
}

/// One live summary's row inside a requested range.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SummaryStatsRow {
    /// Original block range folded into the summary.
    pub block_range: BlockRange,
    /// Exact current projected character count of the summary.
    pub chars: u64,
    /// Ascending seqs of shadowed `user/message` events in this summary's closure, capped at
    /// [`MAX_SUMMARY_USER_SOURCES`].
    #[serde(default)]
    pub user_sources: Vec<Seq>,
    /// Exact number of shadowed `user/message` events in this summary's closure.
    #[serde(default)]
    pub user_source_count: u32,
    /// Whether `user_sources` omitted entries beyond [`MAX_SUMMARY_USER_SOURCES`].
    #[serde(default)]
    pub user_sources_truncated: bool,
}

/// Per-block and per-summary detail for a requested `context.stats` range.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RangeStats {
    /// Inclusive start block id of the requested range.
    pub from: BlockId,
    /// Inclusive end block id of the requested range.
    pub to: BlockId,
    /// Exact current projected character total of live blocks in the range.
    pub chars: u64,
    /// Number of currently un-dropped outer tool results in the range.
    pub tool_results: u32,
    /// Number of live blocks inside the range, before paging.
    pub blocks_total: u32,
    /// Number of live block rows skipped before `blocks`.
    pub blocks_offset: u32,
    /// Whether more live block rows remain after `blocks`.
    pub truncated: bool,
    /// Live block rows inside the range, in block-id order, paged by `offset`/`limit`.
    pub blocks: Vec<BlockStatsRow>,
    /// Live summary rows intersecting the range, in projected order.
    pub summaries: Vec<SummaryStatsRow>,
}

/// Wire shape that accepts pre-paging format-1 `RangeStats` records.
///
/// Older logs omitted `blocks_total`, `blocks_offset`, and `truncated`; those records
/// returned every live block row in the range, so the missing fields mean "all rows,
/// no offset, not truncated".
#[derive(Deserialize)]
struct RangeStatsWire {
    from: BlockId,
    to: BlockId,
    chars: u64,
    tool_results: u32,
    #[serde(default)]
    blocks_total: Option<u32>,
    #[serde(default)]
    blocks_offset: Option<u32>,
    #[serde(default)]
    truncated: Option<bool>,
    blocks: Vec<BlockStatsRow>,
    summaries: Vec<SummaryStatsRow>,
}

impl<'de> Deserialize<'de> for RangeStats {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let wire = RangeStatsWire::deserialize(deserializer)?;
        let blocks_total = wire
            .blocks_total
            .unwrap_or_else(|| u32::try_from(wire.blocks.len()).unwrap_or(u32::MAX));
        Ok(Self {
            from: wire.from,
            to: wire.to,
            chars: wire.chars,
            tool_results: wire.tool_results,
            blocks_total,
            blocks_offset: wire.blocks_offset.unwrap_or(0),
            truncated: wire.truncated.unwrap_or(false),
            blocks: wire.blocks,
            summaries: wire.summaries,
        })
    }
}

/// Serialization helper for the model-visible `compactable` shape with `from` and `to`.
#[derive(Serialize, Deserialize)]
struct CompactableWire {
    #[serde(default)]
    from: Option<BlockId>,
    #[serde(default)]
    to: Option<BlockId>,
    count: u32,
    chars: u64,
    tool_results: u32,
}

/// Serializes a `CompactableAggregate` as `{from, to, count, chars, tool_results}`.
fn serialize_compactable<S: Serializer>(
    aggregate: &CompactableAggregate,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    CompactableWire {
        from: aggregate.from(),
        to: aggregate.to(),
        count: aggregate.count,
        chars: aggregate.chars,
        tool_results: aggregate.tool_results,
    }
    .serialize(serializer)
}

/// Deserializes a `CompactableAggregate` from `{from, to, count, chars, tool_results}`.
fn deserialize_compactable<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<CompactableAggregate, D::Error> {
    let wire = CompactableWire::deserialize(deserializer)?;
    let span = match (wire.from, wire.to) {
        (Some(from), Some(to)) => {
            Some(BlockRange::new(from, to).map_err(serde::de::Error::custom)?)
        }
        (None, None) => None,
        _ => {
            return Err(serde::de::Error::custom(
                "compactable from and to must both be set or both be null",
            ));
        }
    };
    Ok(CompactableAggregate {
        span,
        count: wire.count,
        chars: wire.chars,
        tool_results: wire.tool_results,
    })
}

/// Token-weighted provider prompt-cache usage accumulated over recorded `usage` events.
///
/// Only requests whose provider reported `cached_input_tokens` contribute to both the numerator
/// and the denominator; requests without cache telemetry are excluded rather than counted as
/// misses. `cached_input_tokens` is clamped to `input_tokens` per request because
/// OpenAI-compatible providers report prompt tokens as a total that includes cached tokens.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct CacheUsage {
    /// Sum of provider-reported input (prompt) tokens over measured requests.
    pub input_tokens: u64,
    /// Sum of provider-reported cached input tokens over measured requests.
    pub cached_input_tokens: u64,
    /// Number of measured `usage` records included.
    pub requests: u64,
}

impl CacheUsage {
    /// Adds one provider usage record when cache telemetry was reported.
    ///
    /// Records without `cached_input_tokens` are ignored so a provider that never reports cache
    /// hits cannot drag the rate down as a miss.
    pub fn record(&mut self, input_tokens: u64, cached_input_tokens: Option<u64>) {
        let Some(cached) = cached_input_tokens else {
            return;
        };
        self.requests = self.requests.saturating_add(1);
        self.input_tokens = self.input_tokens.saturating_add(input_tokens);
        self.cached_input_tokens = self
            .cached_input_tokens
            .saturating_add(cached.min(input_tokens));
    }

    /// Returns whether at least one measured request contributed prompt tokens.
    #[must_use]
    pub const fn has_rate(&self) -> bool {
        self.requests > 0 && self.input_tokens > 0
    }
}

/// One original `user/message` entry surfaced by `context.stats` for `context.source` discovery.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UserSourceRow {
    /// 0-based event sequence number of the `user/message`.
    pub seq: Seq,
    /// Visibility/storage state (`live`, `summarized`, or `archived`).
    pub state: SourceState,
    /// Exact Unicode character count of the rendered redacted message when in active history.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub chars: Option<u64>,
}

/// Bounded manifest of original `user/message` sources returned on `context.stats`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UserSourcesManifest {
    /// Ascending user-message source rows, capped at [`MAX_SUMMARY_USER_SOURCES`].
    pub sources: Vec<UserSourceRow>,
    /// Exact total number of known user-message sources before capping.
    pub count: u32,
    /// Whether `sources` omitted entries beyond [`MAX_SUMMARY_USER_SOURCES`].
    pub truncated: bool,
}

/// Exact context statistics returned by `context.stats` and `context.compact`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContextStats {
    /// Exact provider-reported input tokens, or `None` after compaction until fresh usage.
    pub last_input_tokens: Option<u64>,
    /// The protected current user message sequence number, when one is protected.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub protected_user_seq: Option<Seq>,
    /// Exact provider-reported cached input tokens of that same usage, cleared the same way.
    pub last_cached_input_tokens: Option<u64>,
    /// Token-weighted prompt-cache usage over the whole session (never reset).
    #[serde(default)]
    pub session_cache: CacheUsage,
    /// Token-weighted prompt-cache usage since the latest committed compaction.
    #[serde(default)]
    pub since_compaction_cache: CacheUsage,
    /// Model context window `W`.
    pub context_window: NonZeroU64,
    /// Requested output reserve `O`.
    pub output_limit_tokens: NonZeroU64,
    /// Effective input budget `E = max(0, W - O - B)`.
    pub effective_input_tokens: u64,
    /// Soft reminder ratio (exact when configured as a ratio; effective fraction of `W` when
    /// configured as an exact token count).
    pub reminder_ratio: Ratio,
    /// Hard-push ratio (exact when configured as a ratio; effective fraction of `W` otherwise).
    pub hard_push_ratio: Ratio,
    /// Enforcement ratio (exact when configured as a ratio; effective fraction of `W` otherwise).
    pub enforce_ratio: Ratio,
    /// Complete-compaction ratio (exact when configured as a ratio; effective fraction of `W`
    /// otherwise).
    pub complete_ratio: Ratio,
    /// Exact resolved token thresholds for the active model context window `W` and live budget `E`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tier_thresholds: Option<TierThresholds>,
    /// Projected image aggregate.
    pub images: ImageAggregate,
    /// Live compactable block aggregate.
    #[serde(
        serialize_with = "serialize_compactable",
        deserialize_with = "deserialize_compactable"
    )]
    pub compactable: CompactableAggregate,
    /// Live summary aggregate.
    pub summaries: SummaryAggregate,
    /// Capped, value-free `memory.session` key manifest; `None` when the dict is empty.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory: Option<MemoryManifest>,
    /// Bounded manifest of original `user/message` sources for `context.source(seq=...)`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user_sources: Option<UserSourcesManifest>,
    /// Optional per-block and per-summary detail for a requested range.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub range: Option<RangeStats>,
    /// Exact characters freed by the committed compaction (`context.compact` only).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub chars_freed: Option<u64>,
}

/// Recorded information about one live block, as derived by projection.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LiveBlockInfo {
    /// Stable 0-based block id.
    pub block_id: BlockId,
    /// First event sequence belonging to the block.
    pub first_seq: Seq,
    /// Last event sequence belonging to the block.
    pub last_seq: Seq,
    /// The turn the block was produced in, when a `turn/start` precedes it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn_id: Option<TurnId>,
    /// Exact current projected character count.
    pub chars: u64,
    /// Number of currently un-dropped outer tool results in the block.
    pub tool_results: u32,
    /// Nested host tool call counts by canonical tool name.
    pub tools: BTreeMap<ToolName, u32>,
    /// Bounded one-line preview recorded at block completion.
    pub preview: String,
    /// Lazy exact measured tokens from consecutive uncompacted provider usage deltas.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub measured_tokens: Option<u64>,
}

/// Recorded information about one live summary, as derived by projection.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LiveSummaryInfo {
    /// Event sequence of the `compaction/summary` event itself.
    pub event_seq: Seq,
    /// Event sequence at which the summary is projected.
    pub anchor_seq: Seq,
    /// Original block range folded into the summary.
    pub block_range: BlockRange,
    /// Exact current projected character count of the summary.
    pub chars: u64,
}

/// One ordered compactable unit: either a live block or a live summary.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CompactableUnit {
    /// A live block.
    LiveBlock(LiveBlockInfo),
    /// A live summary.
    LiveSummary(LiveSummaryInfo),
}

impl CompactableUnit {
    /// Returns the inclusive block range covered by this unit.
    #[must_use]
    pub fn block_range(&self) -> BlockRange {
        match self {
            Self::LiveBlock(block) => BlockRange {
                from: block.block_id,
                to: block.block_id,
            },
            Self::LiveSummary(summary) => summary.block_range,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ratio(value: f64) -> Ratio {
        Ratio::try_new(value).unwrap()
    }

    fn nonzero(value: u64) -> NonZeroU64 {
        NonZeroU64::new(value).unwrap()
    }

    #[test]
    fn one_million_budget_and_tier_thresholds_are_exact() {
        let policy = CompactionPolicy::default();
        let w = 1_000_000;
        let e = policy.effective_input_budget(nonzero(w), nonzero(128_000));
        assert_eq!(e, 869_952);

        let thresholds = policy.thresholds.tier_thresholds(w, e);
        assert_eq!(thresholds.reminder, 400_000);
        assert_eq!(thresholds.hard_push, 500_000);
        assert_eq!(thresholds.enforce, 600_000);
        assert_eq!(thresholds.complete, 800_000);
    }

    #[test]
    fn tier_boundaries_use_exact_provider_tokens() {
        let policy = CompactionPolicy::default();
        let w = 1_000_000;
        let e = 869_952;
        assert_eq!(policy.tier_for(None, w, e), None);
        assert_eq!(policy.tier_for(Some(399_999), w, e), None);
        assert_eq!(
            policy.tier_for(Some(400_000), w, e),
            Some(CompactionTier::Soft)
        );
        assert_eq!(
            policy.tier_for(Some(499_999), w, e),
            Some(CompactionTier::Soft)
        );
        assert_eq!(
            policy.tier_for(Some(500_000), w, e),
            Some(CompactionTier::Hard)
        );
        assert_eq!(
            policy.tier_for(Some(599_999), w, e),
            Some(CompactionTier::Hard)
        );
        assert_eq!(
            policy.tier_for(Some(600_000), w, e),
            Some(CompactionTier::Enforced)
        );
        assert_eq!(
            policy.tier_for(Some(799_999), w, e),
            Some(CompactionTier::Enforced)
        );
        assert_eq!(
            policy.tier_for(Some(800_000), w, e),
            Some(CompactionTier::Complete)
        );
        assert_eq!(
            policy.tier_for(Some(u64::MAX), w, e),
            Some(CompactionTier::Complete)
        );
    }

    #[test]
    fn sub_baseline_windows_recompute_thresholds_and_warn() {
        let policy = CompactionPolicy::default();
        let w = nonzero(128_000);
        let o = nonzero(32_000);
        let e = policy.effective_input_budget(w, o);
        assert_eq!(e, 93_952);

        // 40/50/60% of 128,000 fit below E=93,952; 80% (102,400) caps cleanly to E=93,952.
        let thresholds = policy.thresholds.tier_thresholds(w.get(), e);
        assert_eq!(thresholds.reminder, 51_200);
        assert_eq!(thresholds.hard_push, 64_000);
        assert_eq!(thresholds.enforce, 76_800);
        assert_eq!(thresholds.complete, 93_952);
        assert_eq!(
            policy
                .thresholds
                .max_threshold_exceeding_live_budget(w.get(), e),
            Some(102_400)
        );

        let warnings = policy.warnings(w, o);
        assert_eq!(
            warnings,
            vec![CompactionWarning::ContextWindowBelowBaseline {
                context_window: w,
                baseline: nonzero(1_000_000),
            }]
        );
    }

    #[test]
    fn exact_token_and_mixed_thresholds_parse_serialize_and_trigger() {
        assert_eq!(
            CompactionThreshold::parse("40%").unwrap(),
            CompactionThreshold::Ratio(ratio(0.40))
        );
        assert_eq!(
            CompactionThreshold::parse("0.40").unwrap(),
            CompactionThreshold::Ratio(ratio(0.40))
        );
        assert_eq!(
            CompactionThreshold::parse("350000").unwrap(),
            CompactionThreshold::Tokens(nonzero(350_000))
        );
        assert_eq!(
            CompactionThreshold::parse("350,000").unwrap(),
            CompactionThreshold::Tokens(nonzero(350_000))
        );
        assert_eq!(
            CompactionThreshold::parse("350_000").unwrap(),
            CompactionThreshold::Tokens(nonzero(350_000))
        );
        assert!(CompactionThreshold::parse("0").is_err());
        assert!(CompactionThreshold::parse("0%").is_err());
        assert!(CompactionThreshold::parse("100%").is_err());
        assert!(CompactionThreshold::parse("1.5").is_err());

        let mixed = CompactionThresholds::new(
            CompactionThreshold::Tokens(nonzero(350_000)),
            ratio(0.50),
            CompactionThreshold::Tokens(nonzero(650_000)),
            ratio(0.80),
            ratio(0.20),
        )
        .unwrap();
        assert!(mixed.validate_for_window(nonzero(1_000_000)).is_ok());
        // On a 500k window, 350,000 >= 50% (250,000) must fail validation.
        assert!(mixed.validate_for_window(nonzero(500_000)).is_err());

        let resolved = mixed.tier_thresholds(1_000_000, 869_952);
        assert_eq!(resolved.reminder, 350_000);
        assert_eq!(resolved.hard_push, 500_000);
        assert_eq!(resolved.enforce, 650_000);
        assert_eq!(resolved.complete, 800_000);

        let json = serde_json::to_string(&mixed).unwrap();
        let decoded: CompactionThresholds = serde_json::from_str(&json).unwrap();
        assert_eq!(decoded, mixed);
    }

    #[test]
    fn capped_tiers_report_collapsed_thresholds_against_live_budget() {
        let policy = CompactionPolicy::default();

        // W=131,072, O=8,192, B=2,048 -> E=120,832; 40/50/60/80% of W all fit.
        let healthy_w = 131_072;
        let healthy_e = policy.effective_input_budget(nonzero(healthy_w), nonzero(8_192));
        assert_eq!(healthy_e, 120_832);
        assert!(
            policy
                .thresholds
                .capped_tiers(healthy_w, healthy_e)
                .is_empty()
        );

        // W=131,072, O=128,000, B=2,048 -> E=1,024; every tier collapses to E.
        let tight_e = policy.effective_input_budget(nonzero(healthy_w), nonzero(128_000));
        assert_eq!(tight_e, 1_024);
        assert_eq!(
            policy.thresholds.capped_tiers(healthy_w, tight_e),
            vec![
                CompactionTier::Soft,
                CompactionTier::Hard,
                CompactionTier::Enforced,
                CompactionTier::Complete,
            ]
        );
        let resolved = policy.thresholds.tier_thresholds(healthy_w, tight_e);
        assert_eq!(
            resolved,
            TierThresholds {
                reminder: 1_024,
                hard_push: 1_024,
                enforce: 1_024,
                complete: 1_024,
            }
        );

        // W=32,768, O=128,000, B=2,048 -> E=0; all four tiers collapse to zero.
        let zero_w = 32_768;
        let zero_e = policy.effective_input_budget(nonzero(zero_w), nonzero(128_000));
        assert_eq!(zero_e, 0);
        assert_eq!(policy.thresholds.capped_tiers(zero_w, zero_e).len(), 4);
        let resolved = policy.thresholds.tier_thresholds(zero_w, zero_e);
        assert_eq!(resolved.reminder, 0);
        assert_eq!(resolved.complete, 0);

        // W=32,768, O=8,192, B=2,048 -> E=22,528; only the 80% complete tier caps.
        let partial_e = policy.effective_input_budget(nonzero(zero_w), nonzero(8_192));
        assert_eq!(partial_e, 22_528);
        assert_eq!(
            policy.thresholds.capped_tiers(zero_w, partial_e),
            vec![CompactionTier::Complete]
        );
        let raw = policy.thresholds.raw_tier_thresholds(zero_w);
        assert_eq!(raw.complete, 26_215);
        assert_eq!(
            policy
                .thresholds
                .tier_thresholds(zero_w, partial_e)
                .complete,
            partial_e
        );
    }

    #[test]
    fn output_limit_at_or_above_window_minus_margin_warns_and_clamps_budget_to_zero() {
        let policy = CompactionPolicy::default();
        let w = nonzero(1_000_000);
        assert_eq!(policy.effective_input_budget(w, nonzero(997_951)), 1);
        assert!(policy.warnings(w, nonzero(997_951)).is_empty());

        let at_limit = policy.warnings(w, nonzero(997_952));
        assert_eq!(
            at_limit,
            vec![CompactionWarning::OutputLimitExceedsInputBudget {
                context_window: w,
                output_limit: nonzero(997_952),
                safety_margin_tokens: 2_048,
            }]
        );
        assert_eq!(policy.effective_input_budget(w, nonzero(997_952)), 0);

        let normal = policy.warnings(w, nonzero(128_000));
        assert!(normal.is_empty());

        // Small windows clamp E at zero and can report both warnings.
        let small = nonzero(1_000);
        let output = nonzero(1);
        assert_eq!(policy.effective_input_budget(small, output), 0);
        let both = policy.warnings(small, output);
        assert_eq!(both.len(), 2);
        assert!(matches!(
            both[0],
            CompactionWarning::ContextWindowBelowBaseline { .. }
        ));
        assert!(matches!(
            both[1],
            CompactionWarning::OutputLimitExceedsInputBudget { .. }
        ));
    }

    #[test]
    fn zero_effective_budget_selects_complete_for_any_reported_usage() {
        let policy = CompactionPolicy::default();
        assert_eq!(
            policy.tier_for(Some(1), 1_000_000, 0),
            Some(CompactionTier::Complete)
        );
        assert_eq!(policy.tier_for(None, 1_000_000, 0), None);
    }

    #[test]
    fn ratio_validation_and_strict_ordering() {
        assert!(Ratio::try_new(0.0).is_err());
        assert!(Ratio::try_new(1.0).is_err());
        assert!(Ratio::try_new(-0.1).is_err());
        assert!(Ratio::try_new(f64::NAN).is_err());
        assert!(Ratio::try_new(f64::INFINITY).is_err());
        assert!(Ratio::try_new(0.5).is_ok());

        let valid = CompactionThresholds::new(
            ratio(0.40),
            ratio(0.50),
            ratio(0.60),
            ratio(0.80),
            ratio(0.20),
        );
        assert!(valid.is_ok());

        let equal = CompactionThresholds::new(
            ratio(0.40),
            ratio(0.40),
            ratio(0.60),
            ratio(0.80),
            ratio(0.20),
        );
        assert!(equal.is_err());

        let swapped = CompactionThresholds::new(
            ratio(0.50),
            ratio(0.40),
            ratio(0.60),
            ratio(0.80),
            ratio(0.20),
        );
        assert!(swapped.is_err());

        let descending = CompactionThresholds::new(
            ratio(0.40),
            ratio(0.50),
            ratio(0.80),
            ratio(0.60),
            ratio(0.20),
        );
        assert!(descending.is_err());
    }

    #[test]
    fn ratio_arithmetic_is_exact_for_tiny_and_large_ratios() {
        let tiny = ratio(1e-9);
        assert_eq!(mul_ratio_ceil(1_000_000, tiny), 1);
        assert_eq!(mul_ratio_floor(1_000_000, tiny), 0);
        assert_eq!(mul_ratio_ceil(0, tiny), 0);

        let nearly_one = ratio(0.999_999_9);
        assert_eq!(mul_ratio_ceil(1_000_000, nearly_one), 1_000_000);
        assert_eq!(mul_ratio_floor(1_000_000, nearly_one), 999_999);

        let fifth = ratio(0.20);
        assert_eq!(mul_ratio_floor(1_000, fifth), 200);
        assert_eq!(mul_ratio_floor(999, fifth), 199);
        assert_eq!(mul_ratio_floor(0, fifth), 0);
    }

    #[test]
    fn retain_budget_uses_current_chars() {
        let thresholds = CompactionThresholds::default();
        assert_eq!(thresholds.retain_budget(1_000), 200);
        assert_eq!(thresholds.retain_budget(999), 199);
        assert_eq!(thresholds.retain_budget(0), 0);
    }

    #[test]
    fn image_drop_cutoff_serializes_as_block_or_active() {
        let block = ImageDropCutoff::BeforeBlock(BlockId(14));
        let json = serde_json::to_string(&block).unwrap();
        assert_eq!(json, "\"block 14\"");
        assert_eq!(
            serde_json::from_str::<ImageDropCutoff>(&json).unwrap(),
            block
        );

        let active = ImageDropCutoff::BeforeActive;
        let json = serde_json::to_string(&active).unwrap();
        assert_eq!(json, "\"active\"");
        assert_eq!(
            serde_json::from_str::<ImageDropCutoff>(&json).unwrap(),
            active
        );

        assert!(serde_json::from_str::<ImageDropCutoff>("\"b01\"").is_err());
        assert!(serde_json::from_str::<ImageDropCutoff>("\"nope\"").is_err());
    }

    #[test]
    fn context_stats_serializes_compactable_with_from_and_to() {
        let policy = CompactionPolicy::default();
        let w = nonzero(1_000_000);
        let o = nonzero(128_000);
        let e = policy.effective_input_budget(w, o);
        let stats = ContextStats {
            last_input_tokens: Some(412_800),
            last_cached_input_tokens: Some(400_000),
            session_cache: CacheUsage {
                input_tokens: 1_200_000,
                cached_input_tokens: 1_100_000,
                requests: 3,
            },
            since_compaction_cache: CacheUsage {
                input_tokens: 412_800,
                cached_input_tokens: 400_000,
                requests: 1,
            },
            protected_user_seq: Some(Seq(5)),
            context_window: w,
            output_limit_tokens: o,
            effective_input_tokens: e,
            reminder_ratio: policy.thresholds.reminder.as_ratio_of(w.get()),
            hard_push_ratio: policy.thresholds.hard_push.as_ratio_of(w.get()),
            enforce_ratio: policy.thresholds.enforce.as_ratio_of(w.get()),
            complete_ratio: policy.thresholds.complete.as_ratio_of(w.get()),
            tier_thresholds: Some(policy.thresholds.tier_thresholds(w.get(), e)),
            images: ImageAggregate {
                count: 3,
                bytes: 1_830_412,
            },
            compactable: CompactableAggregate {
                span: Some(BlockRange::new(BlockId(3), BlockId(87)).unwrap()),
                count: 85,
                chars: 240_000,
                tool_results: 140,
            },
            summaries: SummaryAggregate {
                count: 1,
                chars: 7_200,
            },
            memory: None,
            user_sources: None,
            range: None,
            chars_freed: None,
        };
        let value = serde_json::to_value(&stats).unwrap();
        assert_eq!(value["compactable"]["from"], "block 3");
        assert_eq!(value["compactable"]["to"], "block 87");
        assert_eq!(value["compactable"]["count"], 85);
        assert_eq!(value["compactable"]["chars"], 240_000);
        assert_eq!(value["compactable"]["tool_results"], 140);
        assert_eq!(value["effective_input_tokens"], 869_952);
        assert_eq!(value["last_input_tokens"], 412_800);
        assert_eq!(value["session_cache"]["input_tokens"], 1_200_000);
        assert_eq!(value["session_cache"]["cached_input_tokens"], 1_100_000);
        assert_eq!(value["session_cache"]["requests"], 3);
        assert_eq!(value["since_compaction_cache"]["input_tokens"], 412_800);
        assert_eq!(value["since_compaction_cache"]["requests"], 1);
        assert_eq!(value["images"]["count"], 3);
        assert_eq!(value["images"]["bytes"], 1_830_412);
        assert!(value.get("range").is_none());

        let round_trip: ContextStats = serde_json::from_value(value).unwrap();
        assert_eq!(round_trip, stats);
    }

    #[test]
    fn range_stats_accepts_pre_paging_format_one_records() {
        let legacy = serde_json::json!({
            "from": "block 0",
            "to": "block 1",
            "chars": 123,
            "tool_results": 2,
            "blocks": [
                {
                    "id": "block 0",
                    "chars": 100,
                    "tool_results": 1,
                    "tools": { "fs.read": 1 },
                    "preview": "fs.read"
                },
                {
                    "id": "block 1",
                    "chars": 23,
                    "tool_results": 1,
                    "tools": {},
                    "preview": "text"
                }
            ],
            "summaries": []
        });
        let parsed: RangeStats = serde_json::from_value(legacy).unwrap();
        assert_eq!(parsed.blocks_total, 2);
        assert_eq!(parsed.blocks_offset, 0);
        assert!(!parsed.truncated);
        assert_eq!(parsed.blocks.len(), 2);
        assert_eq!(parsed.blocks[0].id, BlockId(0));
        assert_eq!(parsed.blocks[0].turn_id, None);

        let paged = RangeStats {
            blocks_total: 2,
            blocks_offset: 1,
            truncated: false,
            ..parsed
        };
        let value = serde_json::to_value(&paged).unwrap();
        assert_eq!(value["blocks_total"], 2);
        assert_eq!(value["blocks_offset"], 1);
        assert_eq!(value["truncated"], false);
        let round_trip: RangeStats = serde_json::from_value(value).unwrap();
        assert_eq!(round_trip, paged);
    }

    #[test]
    fn empty_compactable_serializes_null_from_and_to() {
        let empty = CompactableAggregate::default();
        assert!(empty.is_empty());
        assert_eq!(empty.from(), None);
        assert_eq!(empty.to(), None);
        let value = serde_json::to_value(empty).unwrap();
        assert_eq!(value["span"], serde_json::Value::Null);
        assert_eq!(value["count"], 0);

        // In context stats the model-visible shape exposes null from/to.
        let policy = CompactionPolicy::default();
        let stats = ContextStats {
            last_input_tokens: None,
            last_cached_input_tokens: None,
            session_cache: CacheUsage::default(),
            since_compaction_cache: CacheUsage::default(),
            protected_user_seq: None,
            context_window: nonzero(1_000_000),
            output_limit_tokens: nonzero(128_000),
            effective_input_tokens: 869_952,
            reminder_ratio: policy.thresholds.reminder.as_ratio_of(1_000_000),
            hard_push_ratio: policy.thresholds.hard_push.as_ratio_of(1_000_000),
            enforce_ratio: policy.thresholds.enforce.as_ratio_of(1_000_000),
            complete_ratio: policy.thresholds.complete.as_ratio_of(1_000_000),
            tier_thresholds: Some(policy.thresholds.tier_thresholds(1_000_000, 869_952)),
            images: ImageAggregate::default(),
            compactable: CompactableAggregate::default(),
            summaries: SummaryAggregate::default(),
            memory: None,
            user_sources: None,
            range: None,
            chars_freed: None,
        };
        let value = serde_json::to_value(&stats).unwrap();
        assert_eq!(value["compactable"]["from"], serde_json::Value::Null);
        assert_eq!(value["compactable"]["to"], serde_json::Value::Null);
        let round_trip: ContextStats = serde_json::from_value(value).unwrap();
        assert_eq!(round_trip, stats);
    }

    #[test]
    fn compaction_policy_serde_round_trip() {
        let policy = CompactionPolicy::default();
        assert!(policy.auto);
        assert_eq!(policy.safety_margin_tokens, 2_048);
        assert_eq!(policy.max_summary_chars.get(), 128_000);
        let json = serde_json::to_string(&policy).unwrap();
        let parsed: CompactionPolicy = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed, policy);
    }

    #[test]
    fn compactable_unit_reports_its_block_range() {
        let block = CompactableUnit::LiveBlock(LiveBlockInfo {
            turn_id: None,
            block_id: BlockId(4),
            first_seq: Seq(10),
            last_seq: Seq(12),
            chars: 500,
            tool_results: 1,
            tools: BTreeMap::new(),
            preview: "preview".to_owned(),
            measured_tokens: None,
        });
        assert_eq!(
            block.block_range(),
            BlockRange::new(BlockId(4), BlockId(4)).unwrap()
        );

        let summary = CompactableUnit::LiveSummary(LiveSummaryInfo {
            event_seq: Seq(30),
            anchor_seq: Seq(2),
            block_range: BlockRange::new(BlockId(0), BlockId(3)).unwrap(),
            chars: 400,
        });
        assert_eq!(
            summary.block_range(),
            BlockRange::new(BlockId(0), BlockId(3)).unwrap()
        );
    }
}
