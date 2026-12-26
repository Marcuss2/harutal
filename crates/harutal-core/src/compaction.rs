//! Exact context budgets, thresholds, compaction units, and statistics.
//!
//! All budget arithmetic uses exact `u64` values derived from exact provider-reported
//! token usage and exact Unicode character counts. There is no approximate token estimator.

use std::collections::BTreeMap;
use std::num::NonZeroU64;

use nutype::nutype;
use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::error::CoreError;
use crate::ids::{BlockId, BlockRange, Seq, ToolName, TurnId};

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

/// Computes `ceil(value * ratio)` exactly for a ratio in `(0, 1)`.
fn mul_ratio_ceil(value: u64, ratio: Ratio) -> u64 {
    if value == 0 {
        return 0;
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
    let (significand, denominator_exponent) = ratio_parts(ratio);
    if denominator_exponent >= 128 {
        return 0;
    }
    let numerator = u128::from(value) * u128::from(significand);
    let denominator = 1u128 << denominator_exponent;
    u64::try_from(numerator / denominator).unwrap_or(u64::MAX)
}

/// Validated compaction ratios. The four escalation ratios are strictly ascending.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct CompactionThresholds {
    /// Soft reminder ratio of the effective input budget `E` (default 0.40).
    pub reminder: Ratio,
    /// Hard-push reminder ratio of `E` (default 0.50).
    pub hard_push: Ratio,
    /// Enforcement ratio of `E` (default 0.60).
    pub enforce: Ratio,
    /// Complete-compaction ratio of `E` (default 0.80).
    pub complete: Ratio,
    /// Retained-tail ratio of current projected characters (default 0.20).
    pub retain: Ratio,
}

impl CompactionThresholds {
    /// Creates thresholds, enforcing `0 < reminder < hard_push < enforce < complete < 1`.
    ///
    /// `retain` is validated independently by `Ratio` to lie in `(0, 1)`.
    ///
    /// # Errors
    ///
    /// Returns `CoreError::InvalidCompactionThresholds` when the escalation ratios are not
    /// strictly ascending.
    pub fn new(
        reminder: Ratio,
        hard_push: Ratio,
        enforce: Ratio,
        complete: Ratio,
        retain: Ratio,
    ) -> Result<Self, CoreError> {
        if reminder.get() < hard_push.get()
            && hard_push.get() < enforce.get()
            && enforce.get() < complete.get()
        {
            Ok(Self {
                reminder,
                hard_push,
                enforce,
                complete,
                retain,
            })
        } else {
            Err(CoreError::InvalidCompactionThresholds {
                reason: "compaction ratios must satisfy 0 < reminder < hard_push < enforce < complete < 1"
                    .to_owned(),
            })
        }
    }

    /// Computes exact integer tier thresholds for an effective input budget `e`.
    #[must_use]
    pub fn tier_thresholds(&self, e: u64) -> TierThresholds {
        TierThresholds {
            reminder: mul_ratio_ceil(e, self.reminder),
            hard_push: mul_ratio_ceil(e, self.hard_push),
            enforce: mul_ratio_ceil(e, self.enforce),
            complete: mul_ratio_ceil(e, self.complete),
        }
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
            reminder: Ratio::try_new(0.40).expect("0.40 is a valid ratio"),
            hard_push: Ratio::try_new(0.50).expect("0.50 is a valid ratio"),
            enforce: Ratio::try_new(0.60).expect("0.60 is a valid ratio"),
            complete: Ratio::try_new(0.80).expect("0.80 is a valid ratio"),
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

    /// Selects the highest escalation tier reached by exact provider-reported input tokens.
    ///
    /// Returns `None` when no provider usage is available or the tokens are below the soft
    /// reminder threshold.
    #[must_use]
    pub fn tier_for(&self, last_input_tokens: Option<u64>, e: u64) -> Option<CompactionTier> {
        let tokens = last_input_tokens?;
        let thresholds = self.thresholds.tier_thresholds(e);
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
    /// Model context window `W`.
    pub context_window: NonZeroU64,
    /// Requested output reserve `O`.
    pub output_limit_tokens: NonZeroU64,
    /// Effective input budget `E = max(0, W - O - B)`.
    pub effective_input_tokens: u64,
    /// Soft reminder ratio.
    pub reminder_ratio: Ratio,
    /// Hard-push ratio.
    pub hard_push_ratio: Ratio,
    /// Enforcement ratio.
    pub enforce_ratio: Ratio,
    /// Complete-compaction ratio.
    pub complete_ratio: Ratio,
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
        let e = policy.effective_input_budget(nonzero(1_000_000), nonzero(128_000));
        assert_eq!(e, 869_952);

        let thresholds = policy.thresholds.tier_thresholds(e);
        assert_eq!(thresholds.reminder, 347_981);
        assert_eq!(thresholds.hard_push, 434_976);
        assert_eq!(thresholds.enforce, 521_972);
        assert_eq!(thresholds.complete, 695_962);
        assert_eq!(thresholds.reminder, (0.40 * 869_952f64).ceil() as u64);
        assert_eq!(thresholds.hard_push, (0.50 * 869_952f64).ceil() as u64);
        assert_eq!(thresholds.enforce, (0.60 * 869_952f64).ceil() as u64);
        assert_eq!(thresholds.complete, (0.80 * 869_952f64).ceil() as u64);
    }

    #[test]
    fn tier_boundaries_use_exact_provider_tokens() {
        let policy = CompactionPolicy::default();
        let e = 869_952;
        assert_eq!(policy.tier_for(None, e), None);
        assert_eq!(policy.tier_for(Some(347_980), e), None);
        assert_eq!(
            policy.tier_for(Some(347_981), e),
            Some(CompactionTier::Soft)
        );
        assert_eq!(
            policy.tier_for(Some(434_975), e),
            Some(CompactionTier::Soft)
        );
        assert_eq!(
            policy.tier_for(Some(434_976), e),
            Some(CompactionTier::Hard)
        );
        assert_eq!(
            policy.tier_for(Some(521_971), e),
            Some(CompactionTier::Hard)
        );
        assert_eq!(
            policy.tier_for(Some(521_972), e),
            Some(CompactionTier::Enforced)
        );
        assert_eq!(
            policy.tier_for(Some(695_961), e),
            Some(CompactionTier::Enforced)
        );
        assert_eq!(
            policy.tier_for(Some(695_962), e),
            Some(CompactionTier::Complete)
        );
        assert_eq!(
            policy.tier_for(Some(u64::MAX), e),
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

        let thresholds = policy.thresholds.tier_thresholds(e);
        assert_eq!(thresholds.reminder, 37_581);
        assert_eq!(thresholds.hard_push, 46_976);
        assert_eq!(thresholds.enforce, 56_372);
        assert_eq!(thresholds.complete, 75_162);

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
        assert_eq!(policy.tier_for(Some(1), 0), Some(CompactionTier::Complete));
        assert_eq!(policy.tier_for(None, 0), None);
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
        let stats = ContextStats {
            last_input_tokens: Some(412_800),
            last_cached_input_tokens: Some(400_000),
            protected_user_seq: Some(Seq(5)),
            context_window: w,
            output_limit_tokens: o,
            effective_input_tokens: policy.effective_input_budget(w, o),
            reminder_ratio: policy.thresholds.reminder,
            hard_push_ratio: policy.thresholds.hard_push,
            enforce_ratio: policy.thresholds.enforce,
            complete_ratio: policy.thresholds.complete,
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
            protected_user_seq: None,
            context_window: nonzero(1_000_000),
            output_limit_tokens: nonzero(128_000),
            effective_input_tokens: 869_952,
            reminder_ratio: policy.thresholds.reminder,
            hard_push_ratio: policy.thresholds.hard_push,
            enforce_ratio: policy.thresholds.enforce,
            complete_ratio: policy.thresholds.complete,
            images: ImageAggregate::default(),
            compactable: CompactableAggregate::default(),
            summaries: SummaryAggregate::default(),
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
