//! Typed source references and visibility states for original user messages (ADR 0046).

use serde::{Deserialize, Serialize};

use crate::ids::{BlockRange, Seq};

/// Visibility and storage state of one original `user/message` source.
///
/// Wire shape is internally tagged by `kind` (`live`, `summarized`, `archived`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SourceState {
    /// The source is unshadowed in the current model projection.
    Live,
    /// The source is shadowed by the active committed summary at `summary_seq`.
    Summarized {
        /// Event sequence of the active `compaction/summary` event.
        summary_seq: Seq,
        /// Original block range covered by that summary.
        block_range: BlockRange,
    },
    /// The source is not in the active segment's live checkpoint and must be read from sealed
    /// history; lookup fails with `SOURCE_UNAVAILABLE` when sealed history is unavailable.
    Archived,
}

impl SourceState {
    /// Returns the short wire label (`live`, `summarized`, or `archived`).
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Live => "live",
            Self::Summarized { .. } => "summarized",
            Self::Archived => "archived",
        }
    }
}
