//! Domain-specific error enums and their wire records.
//!
//! Errors are split by domain so callers cannot confuse image, provider, compaction, and tool
//! failures. Only [`ToolError`] crosses the Python/JSONL boundary, where it serializes as a
//! [`ToolErrorRecord`] with a typed code and typed details.

use std::num::NonZeroU64;
use std::path::PathBuf;

use serde::{Deserialize, Deserializer, Serialize, Serializer};
use thiserror::Error;

use crate::ids::{BlockId, BlockRange, Seq, Sha256Digest, ToolName};
use crate::llm::ProviderError;

/// A parse or validation failure for core identifiers and values.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum CoreError {
    /// A SHA-256 digest was not 64 lowercase hex characters.
    #[error("invalid SHA-256 digest: {reason}")]
    InvalidDigest {
        /// Why the digest was rejected.
        reason: String,
    },
    /// A block identifier was not canonical `bN`.
    #[error("invalid block id: {reason}")]
    InvalidBlockId {
        /// Why the block id was rejected.
        reason: String,
    },
    /// A block range was reversed or otherwise invalid.
    #[error("invalid block range: {reason}")]
    InvalidBlockRange {
        /// Why the range was rejected.
        reason: String,
    },
    /// A base URL was not a valid HTTP(S) URL.
    #[error("invalid base URL: {reason}")]
    InvalidBaseUrl {
        /// Why the URL was rejected.
        reason: String,
    },
    /// Compaction threshold ratios were not strictly ascending in `(0, 1)`.
    #[error("invalid compaction thresholds: {reason}")]
    InvalidCompactionThresholds {
        /// Why the thresholds were rejected.
        reason: String,
    },
    /// A model reasoning capability record was malformed.
    #[error("invalid reasoning capability: {reason}")]
    InvalidReasoningCapability {
        /// Why the capability was rejected.
        reason: String,
    },
    /// A serialized [`ToolErrorRecord`] could not be converted back to a [`ToolError`].
    #[error("invalid tool error record: {reason}")]
    InvalidToolErrorRecord {
        /// Why the record was rejected.
        reason: String,
    },
}

/// Why `fs.read` rejected a file as non-text.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NotTextReason {
    /// The file contains NUL or other binary bytes.
    Binary,
    /// The file is not valid UTF-8.
    InvalidUtf8,
}

impl NotTextReason {
    /// Returns the canonical lowercase wire value.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Binary => "binary",
            Self::InvalidUtf8 => "invalid_utf8",
        }
    }
}

impl std::fmt::Display for NotTextReason {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// A rejected or ineffective compaction request.
#[derive(Debug, Clone, PartialEq, Eq, Error, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum CompactionError {
    /// The compaction request would not change history.
    #[error("compaction has no effect: {reason}")]
    Noop {
        /// Why the request was a no-op.
        reason: String,
    },
    /// The requested block id is unknown or was never completed.
    #[error("unknown block `{block_id}`")]
    UnknownBlock {
        /// The rejected block id text.
        block_id: String,
    },
    /// The requested range is malformed, reversed, or selects nothing valid.
    #[error("invalid compaction range: {reason}")]
    InvalidRange {
        /// Why the range was rejected.
        reason: String,
    },
    /// The range partially overlaps a live summary instead of selecting it whole.
    #[error(
        "compaction range partially overlaps a live summary at {conflict:?}; start at the summary's start or after its end"
    )]
    PartialSummaryOverlap {
        /// The conflicting live summary span.
        conflict: BlockRange,
    },
    /// The range crosses protected content such as the current user message or system prompt.
    #[error(
        "compaction range crosses protected content at seq {protected_seq} (the current user message); compact the blocks before it and after it as separate ranges"
    )]
    ProtectedBoundary {
        /// The sequence of the protected content that would be crossed.
        protected_seq: Seq,
    },
    /// A replacement summary is not strictly smaller than the content it removes.
    #[error(
        "summary ({summary_chars} chars) is not smaller than the removed span ({span_chars} chars)"
    )]
    SummaryNotSmaller {
        /// Exact character count of the proposed summary.
        summary_chars: u64,
        /// Exact character count of the content that would be removed.
        span_chars: u64,
    },
    /// A replacement summary exceeds the configured maximum character count.
    #[error("summary ({summary_chars} chars) exceeds the limit of {limit} chars")]
    SummaryTooLarge {
        /// Exact character count of the proposed summary.
        summary_chars: u64,
        /// The configured maximum summary character count.
        limit: NonZeroU64,
    },
}

/// A rejected image attachment or missing/corrupt image blob.
#[derive(Debug, Clone, PartialEq, Eq, Error, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ImageError {
    /// The image is not PNG, JPEG, or WebP.
    #[error("unsupported image format")]
    UnsupportedFormat,
    /// A single image exceeds the configured byte limit.
    #[error("image is too large: {bytes} bytes exceeds the {max_bytes} byte limit")]
    TooLarge {
        /// The image byte length.
        bytes: u64,
        /// The configured per-image byte limit.
        max_bytes: u64,
    },
    /// A message carries more images than allowed.
    #[error("too many images: {count} exceeds the {max_count} image limit")]
    TooMany {
        /// The number of images in the message.
        count: usize,
        /// The configured per-message image count limit.
        max_count: usize,
    },
    /// The combined image bytes in a message exceed the configured limit.
    #[error("message images are too large: {bytes} bytes exceeds the {max_bytes} byte limit")]
    MessageTooLarge {
        /// The combined image byte length.
        bytes: u64,
        /// The configured per-message image byte limit.
        max_bytes: u64,
    },
    /// The image header, dimensions, or bytes are malformed.
    #[error("invalid image: {reason}")]
    Invalid {
        /// Why the image was rejected.
        reason: String,
    },
    /// The referenced image blob is missing from the session blob store.
    #[error("image blob {digest} is missing")]
    MissingBlob {
        /// The missing blob digest.
        digest: Sha256Digest,
    },
}

impl ImageError {
    /// Returns the stable uppercase error code used in user-facing diagnostics.
    #[must_use]
    pub const fn code(&self) -> &'static str {
        match self {
            Self::UnsupportedFormat => "IMAGE_UNSUPPORTED_FORMAT",
            Self::TooLarge { .. } => "IMAGE_TOO_LARGE",
            Self::TooMany { .. } => "IMAGE_TOO_MANY",
            Self::MessageTooLarge { .. } => "IMAGE_MESSAGE_TOO_LARGE",
            Self::Invalid { .. } => "IMAGE_INVALID",
            Self::MissingBlob { .. } => "IMAGE_MISSING",
        }
    }
}

/// Stable wire code for a [`ToolErrorRecord`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum ToolErrorCode {
    /// `fs.read` rejected a binary or non-UTF-8 file.
    NotText,
    /// Policy denied the tool call.
    PermissionDenied,
    /// The user denied an approval prompt.
    ApprovalDenied,
    /// A path escaped the workspace boundary.
    PathEscape,
    /// The program exceeded its tool-call budget.
    ToolCallLimit,
    /// The operation was cancelled by Stop.
    Cancelled,
    /// The operation was interrupted by crash recovery.
    Interrupted,
    /// Tool arguments failed schema validation.
    Validation,
    /// A host filesystem or process I/O failure occurred.
    Io,
    /// A compaction request had no effect.
    NoopCompaction,
    /// A compaction request named an unknown block.
    UnknownBlock,
    /// A compaction request named an invalid range.
    InvalidRange,
    /// A compaction range partially overlapped a live summary.
    PartialSummaryOverlap,
    /// A compaction range crossed protected content.
    ProtectedBoundary,
    /// A compaction summary was not smaller than the removed span.
    SummaryNotSmaller,
    /// A compaction summary exceeded the maximum character count.
    SummaryTooLarge,
}

impl std::fmt::Display for ToolErrorCode {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(match self {
            Self::NotText => "NOT_TEXT",
            Self::PermissionDenied => "PERMISSION_DENIED",
            Self::ApprovalDenied => "APPROVAL_DENIED",
            Self::PathEscape => "PATH_ESCAPE",
            Self::ToolCallLimit => "TOOL_CALL_LIMIT",
            Self::Cancelled => "CANCELLED",
            Self::Interrupted => "INTERRUPTED",
            Self::Validation => "VALIDATION",
            Self::Io => "IO",
            Self::NoopCompaction => "NOOP_COMPACTION",
            Self::UnknownBlock => "UNKNOWN_BLOCK",
            Self::InvalidRange => "INVALID_RANGE",
            Self::PartialSummaryOverlap => "PARTIAL_SUMMARY_OVERLAP",
            Self::ProtectedBoundary => "PROTECTED_BOUNDARY",
            Self::SummaryNotSmaller => "SUMMARY_NOT_SMALLER",
            Self::SummaryTooLarge => "SUMMARY_TOO_LARGE",
        })
    }
}

/// Typed details attached to a [`ToolErrorRecord`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ToolErrorDetails {
    /// Details for a non-text file rejection.
    NotText {
        /// The rejected file path.
        path: PathBuf,
        /// Why the file is not text.
        reason: NotTextReason,
    },
    /// Details for a policy denial.
    PermissionDenied {
        /// The denied tool name.
        tool: ToolName,
        /// The policy reason.
        reason: String,
    },
    /// Details for an approval denial.
    ApprovalDenied {
        /// The denied tool name.
        tool: ToolName,
    },
    /// Details for a path escape.
    PathEscape {
        /// The escaping path.
        path: PathBuf,
    },
    /// Details for a tool-call budget overrun.
    ToolCallLimit {
        /// The configured tool-call limit.
        limit: u32,
    },
    /// Details for a no-op compaction.
    CompactionNoop {
        /// Why the compaction was a no-op.
        reason: String,
    },
    /// Details for an unknown block in a compaction.
    CompactionUnknownBlock {
        /// The rejected block id text.
        block_id: String,
    },
    /// Details for an invalid compaction range.
    CompactionInvalidRange {
        /// Why the range was rejected.
        reason: String,
    },
    /// Details for a partial summary overlap.
    CompactionPartialSummaryOverlap {
        /// The conflicting live summary span.
        conflict: BlockRange,
    },
    /// Details for a protected-boundary violation.
    CompactionProtectedBoundary {
        /// The protected content sequence.
        protected_seq: Seq,
    },
    /// Details for a non-shrinking summary.
    CompactionSummaryNotSmaller {
        /// Exact character count of the proposed summary.
        summary_chars: u64,
        /// Exact character count of the removed span.
        span_chars: u64,
    },
    /// Details for an oversized summary.
    CompactionSummaryTooLarge {
        /// Exact character count of the proposed summary.
        summary_chars: u64,
        /// The configured maximum summary character count.
        limit: NonZeroU64,
    },
}

/// The JSONL/Python wire representation of a [`ToolError`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolErrorRecord {
    /// The stable uppercase error code.
    pub code: ToolErrorCode,
    /// A human-readable sanitized message.
    pub message: String,
    /// Optional typed details.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub details: Option<ToolErrorDetails>,
}

/// A failure raised by a host tool or the compaction context tool.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum ToolError {
    /// A file is binary or not valid UTF-8.
    #[error("path {path:?} is not text ({reason})")]
    NotText {
        /// The rejected file path.
        path: PathBuf,
        /// Why the file is not text.
        reason: NotTextReason,
    },
    /// Policy denied the tool call before execution.
    #[error("permission denied for {tool}: {reason}")]
    PermissionDenied {
        /// The denied tool name.
        tool: ToolName,
        /// The policy reason.
        reason: String,
    },
    /// The user denied the approval prompt.
    #[error("approval denied for {tool}")]
    ApprovalDenied {
        /// The denied tool name.
        tool: ToolName,
    },
    /// A path argument escaped the workspace boundary.
    #[error("path escapes the workspace: {path:?}")]
    PathEscape {
        /// The escaping path.
        path: PathBuf,
    },
    /// The program exceeded its tool-call budget.
    #[error("tool call limit of {limit} exceeded")]
    ToolCallLimit {
        /// The configured tool-call limit.
        limit: u32,
    },
    /// The operation was cancelled by Stop.
    #[error("cancelled")]
    Cancelled,
    /// The operation was interrupted by crash recovery.
    #[error("interrupted")]
    Interrupted,
    /// Tool arguments failed validation.
    #[error("{message}")]
    Validation {
        /// The validation failure message.
        message: String,
    },
    /// A host filesystem or process I/O failure occurred.
    #[error("{message}")]
    Io {
        /// The I/O failure message.
        message: String,
    },
    /// A compaction request was rejected.
    #[error(transparent)]
    Compaction(#[from] CompactionError),
}

impl ToolError {
    /// Returns whether a Python program may catch this error.
    ///
    /// Only [`ToolError::ToolCallLimit`] is uncatchable; every other tool error can be caught by
    /// the program so it can self-correct.
    #[must_use]
    pub fn is_catchable(&self) -> bool {
        !matches!(self, Self::ToolCallLimit { .. })
    }

    /// Converts the error into its JSONL/Python wire record.
    #[must_use]
    pub fn to_wire_record(&self) -> ToolErrorRecord {
        let (code, details) = match self {
            Self::NotText { path, reason } => (
                ToolErrorCode::NotText,
                Some(ToolErrorDetails::NotText {
                    path: path.clone(),
                    reason: *reason,
                }),
            ),
            Self::PermissionDenied { tool, reason } => (
                ToolErrorCode::PermissionDenied,
                Some(ToolErrorDetails::PermissionDenied {
                    tool: tool.clone(),
                    reason: reason.clone(),
                }),
            ),
            Self::ApprovalDenied { tool } => (
                ToolErrorCode::ApprovalDenied,
                Some(ToolErrorDetails::ApprovalDenied { tool: tool.clone() }),
            ),
            Self::PathEscape { path } => (
                ToolErrorCode::PathEscape,
                Some(ToolErrorDetails::PathEscape { path: path.clone() }),
            ),
            Self::ToolCallLimit { limit } => (
                ToolErrorCode::ToolCallLimit,
                Some(ToolErrorDetails::ToolCallLimit { limit: *limit }),
            ),
            Self::Cancelled => (ToolErrorCode::Cancelled, None),
            Self::Interrupted => (ToolErrorCode::Interrupted, None),
            Self::Validation { .. } => (ToolErrorCode::Validation, None),
            Self::Io { .. } => (ToolErrorCode::Io, None),
            Self::Compaction(error) => match error {
                CompactionError::Noop { reason } => (
                    ToolErrorCode::NoopCompaction,
                    Some(ToolErrorDetails::CompactionNoop {
                        reason: reason.clone(),
                    }),
                ),
                CompactionError::UnknownBlock { block_id } => (
                    ToolErrorCode::UnknownBlock,
                    Some(ToolErrorDetails::CompactionUnknownBlock {
                        block_id: block_id.clone(),
                    }),
                ),
                CompactionError::InvalidRange { reason } => (
                    ToolErrorCode::InvalidRange,
                    Some(ToolErrorDetails::CompactionInvalidRange {
                        reason: reason.clone(),
                    }),
                ),
                CompactionError::PartialSummaryOverlap { conflict } => (
                    ToolErrorCode::PartialSummaryOverlap,
                    Some(ToolErrorDetails::CompactionPartialSummaryOverlap {
                        conflict: *conflict,
                    }),
                ),
                CompactionError::ProtectedBoundary { protected_seq } => (
                    ToolErrorCode::ProtectedBoundary,
                    Some(ToolErrorDetails::CompactionProtectedBoundary {
                        protected_seq: *protected_seq,
                    }),
                ),
                CompactionError::SummaryNotSmaller {
                    summary_chars,
                    span_chars,
                } => (
                    ToolErrorCode::SummaryNotSmaller,
                    Some(ToolErrorDetails::CompactionSummaryNotSmaller {
                        summary_chars: *summary_chars,
                        span_chars: *span_chars,
                    }),
                ),
                CompactionError::SummaryTooLarge {
                    summary_chars,
                    limit,
                } => (
                    ToolErrorCode::SummaryTooLarge,
                    Some(ToolErrorDetails::CompactionSummaryTooLarge {
                        summary_chars: *summary_chars,
                        limit: *limit,
                    }),
                ),
            },
        };
        ToolErrorRecord {
            code,
            message: self.to_string(),
            details,
        }
    }

    /// Reconstructs a typed tool error from its wire record.
    ///
    /// # Errors
    ///
    /// Returns [`CoreError::InvalidToolErrorRecord`] when the code and details do not match a
    /// known typed error shape.
    pub fn from_wire_record(record: ToolErrorRecord) -> Result<Self, CoreError> {
        let ToolErrorRecord {
            code,
            message,
            details,
        } = record;
        let error = match (code, details) {
            (ToolErrorCode::NotText, Some(ToolErrorDetails::NotText { path, reason })) => {
                Self::NotText { path, reason }
            }
            (
                ToolErrorCode::PermissionDenied,
                Some(ToolErrorDetails::PermissionDenied { tool, reason }),
            ) => Self::PermissionDenied { tool, reason },
            (ToolErrorCode::ApprovalDenied, Some(ToolErrorDetails::ApprovalDenied { tool })) => {
                Self::ApprovalDenied { tool }
            }
            (ToolErrorCode::PathEscape, Some(ToolErrorDetails::PathEscape { path })) => {
                Self::PathEscape { path }
            }
            (ToolErrorCode::ToolCallLimit, Some(ToolErrorDetails::ToolCallLimit { limit })) => {
                Self::ToolCallLimit { limit }
            }
            (ToolErrorCode::Cancelled, None) => Self::Cancelled,
            (ToolErrorCode::Interrupted, None) => Self::Interrupted,
            (ToolErrorCode::Validation, None) => Self::Validation { message },
            (ToolErrorCode::Io, None) => Self::Io { message },
            (ToolErrorCode::NoopCompaction, Some(ToolErrorDetails::CompactionNoop { reason })) => {
                Self::Compaction(CompactionError::Noop { reason })
            }
            (
                ToolErrorCode::UnknownBlock,
                Some(ToolErrorDetails::CompactionUnknownBlock { block_id }),
            ) => Self::Compaction(CompactionError::UnknownBlock { block_id }),
            (
                ToolErrorCode::InvalidRange,
                Some(ToolErrorDetails::CompactionInvalidRange { reason }),
            ) => Self::Compaction(CompactionError::InvalidRange { reason }),
            (
                ToolErrorCode::PartialSummaryOverlap,
                Some(ToolErrorDetails::CompactionPartialSummaryOverlap { conflict }),
            ) => Self::Compaction(CompactionError::PartialSummaryOverlap { conflict }),
            (
                ToolErrorCode::ProtectedBoundary,
                Some(ToolErrorDetails::CompactionProtectedBoundary { protected_seq }),
            ) => Self::Compaction(CompactionError::ProtectedBoundary { protected_seq }),
            (
                ToolErrorCode::SummaryNotSmaller,
                Some(ToolErrorDetails::CompactionSummaryNotSmaller {
                    summary_chars,
                    span_chars,
                }),
            ) => Self::Compaction(CompactionError::SummaryNotSmaller {
                summary_chars,
                span_chars,
            }),
            (
                ToolErrorCode::SummaryTooLarge,
                Some(ToolErrorDetails::CompactionSummaryTooLarge {
                    summary_chars,
                    limit,
                }),
            ) => Self::Compaction(CompactionError::SummaryTooLarge {
                summary_chars,
                limit,
            }),
            (code, details) => {
                return Err(CoreError::InvalidToolErrorRecord {
                    reason: format!("code {code} does not match details {details:?}"),
                });
            }
        };
        Ok(error)
    }
}

impl Serialize for ToolError {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        self.to_wire_record().serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for ToolError {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let record = ToolErrorRecord::deserialize(deserializer)?;
        Self::from_wire_record(record).map_err(serde::de::Error::custom)
    }
}

/// A typed domain error record stored in a session diagnostic event.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum DiagnosticError {
    /// An image validation or blob error.
    Image {
        /// The image error.
        error: ImageError,
    },
    /// A provider request error.
    Provider {
        /// The provider error.
        error: ProviderError,
    },
    /// A session store error.
    Store {
        /// The sanitized error message.
        message: String,
    },
    /// A configuration error.
    Config {
        /// The sanitized error message.
        message: String,
    },
    /// A runtime error.
    Runtime {
        /// The sanitized error message.
        message: String,
    },
}

impl From<ImageError> for DiagnosticError {
    fn from(error: ImageError) -> Self {
        Self::Image { error }
    }
}

impl From<ProviderError> for DiagnosticError {
    fn from(error: ProviderError) -> Self {
        Self::Provider { error }
    }
}

/// A typed warning record stored in a session diagnostic event.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum DiagnosticWarning {
    /// A configured or discovered context window is below the 1,000,000-token baseline.
    ContextWindowBelowBaseline {
        /// The effective context window.
        context_window: u64,
        /// The baseline context window.
        baseline: u64,
    },
    /// The output limit is at least the effective input budget.
    OutputLimitExceedsBudget {
        /// The configured output token limit.
        output_limit_tokens: u64,
        /// The effective context window.
        context_window: u64,
        /// The safety margin subtracted from the window.
        safety_margin_tokens: u64,
    },
    /// An `AGENTS.md` file was truncated at a UTF-8 line boundary.
    AgentsMdTruncated {
        /// The truncated file path.
        file: PathBuf,
        /// The number of bytes kept from the file.
        kept_bytes: u64,
        /// The original file byte length.
        original_bytes: u64,
    },
    /// An `AGENTS.md` file was skipped because it was not valid UTF-8.
    AgentsMdInvalidUtf8 {
        /// The skipped file path.
        file: PathBuf,
    },
    /// Opaque provider items were dropped from projection.
    ProviderItemsDropped {
        /// The number of dropped provider items.
        count: usize,
        /// Why the items were dropped.
        reason: String,
    },
    /// A missing block was synthesized by append-only crash recovery.
    CrashRecoveredBlock {
        /// The block whose missing completion record was synthesized by recovery.
        block_id: BlockId,
    },
    /// A credential resolved from the 0600 fallback file instead of the keychain.
    CredentialFallback {
        /// The credential name.
        name: String,
        /// The sanitized warning message.
        message: String,
    },
    /// Removing a stale fallback credential entry failed after a keychain save.
    CredentialCleanupFailed {
        /// The credential name.
        name: String,
        /// The sanitized warning message.
        message: String,
    },
    /// A generic runtime warning.
    RuntimeNotice {
        /// The sanitized warning message.
        message: String,
    },
}

/// A session diagnostic record: either a typed error or a typed warning.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum SessionDiagnostic {
    /// A typed error diagnostic.
    Error(DiagnosticError),
    /// A typed warning diagnostic.
    Warning(DiagnosticWarning),
}

impl SessionDiagnostic {
    /// Returns the event type name for this diagnostic.
    #[must_use]
    pub const fn event_type(&self) -> &'static str {
        match self {
            Self::Error(_) => "diagnostic/error",
            Self::Warning(_) => "diagnostic/warning",
        }
    }

    /// Returns `error` or `warning`.
    #[must_use]
    pub const fn kind(&self) -> &'static str {
        match self {
            Self::Error(_) => "error",
            Self::Warning(_) => "warning",
        }
    }
}

impl From<DiagnosticError> for SessionDiagnostic {
    fn from(error: DiagnosticError) -> Self {
        Self::Error(error)
    }
}

impl From<DiagnosticWarning> for SessionDiagnostic {
    fn from(warning: DiagnosticWarning) -> Self {
        Self::Warning(warning)
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use serde_json::json;

    use super::*;
    use crate::ids::{BlockId, ModelId, ProviderId};
    use crate::llm::ProviderErrorKind;

    fn tool_name() -> ToolName {
        ToolName::try_new("fs.read".to_owned()).unwrap()
    }

    fn sample_compaction_errors() -> Vec<CompactionError> {
        vec![
            CompactionError::Noop {
                reason: "nothing to drop".to_owned(),
            },
            CompactionError::UnknownBlock {
                block_id: "block 99".to_owned(),
            },
            CompactionError::InvalidRange {
                reason: "reversed range".to_owned(),
            },
            CompactionError::PartialSummaryOverlap {
                conflict: BlockRange::new(BlockId::new(2), BlockId::new(4)).unwrap(),
            },
            CompactionError::ProtectedBoundary {
                protected_seq: Seq(17),
            },
            CompactionError::SummaryNotSmaller {
                summary_chars: 200,
                span_chars: 100,
            },
            CompactionError::SummaryTooLarge {
                summary_chars: 130_000,
                limit: NonZeroU64::new(128_000).unwrap(),
            },
        ]
    }

    fn sample_image_errors() -> Vec<ImageError> {
        vec![
            ImageError::UnsupportedFormat,
            ImageError::TooLarge {
                bytes: 20_000_000,
                max_bytes: 10_485_760,
            },
            ImageError::TooMany {
                count: 9,
                max_count: 8,
            },
            ImageError::MessageTooLarge {
                bytes: 30_000_000,
                max_bytes: 20_971_520,
            },
            ImageError::Invalid {
                reason: "malformed PNG header".to_owned(),
            },
            ImageError::MissingBlob {
                digest: Sha256Digest::from_bytes(b"missing"),
            },
        ]
    }

    fn sample_tool_errors() -> Vec<ToolError> {
        vec![
            ToolError::NotText {
                path: PathBuf::from("/workspace/blob.bin"),
                reason: NotTextReason::Binary,
            },
            ToolError::NotText {
                path: PathBuf::from("/workspace/latin1.txt"),
                reason: NotTextReason::InvalidUtf8,
            },
            ToolError::PermissionDenied {
                tool: tool_name(),
                reason: "read-only mode".to_owned(),
            },
            ToolError::ApprovalDenied { tool: tool_name() },
            ToolError::PathEscape {
                path: PathBuf::from("../outside"),
            },
            ToolError::ToolCallLimit { limit: 64 },
            ToolError::Cancelled,
            ToolError::Interrupted,
            ToolError::Validation {
                message: "missing required argument: path".to_owned(),
            },
            ToolError::Io {
                message: "disk full".to_owned(),
            },
            ToolError::Compaction(CompactionError::Noop {
                reason: "nothing to drop".to_owned(),
            }),
            ToolError::Compaction(CompactionError::UnknownBlock {
                block_id: "block 99".to_owned(),
            }),
            ToolError::Compaction(CompactionError::InvalidRange {
                reason: "reversed range".to_owned(),
            }),
            ToolError::Compaction(CompactionError::PartialSummaryOverlap {
                conflict: BlockRange::new(BlockId::new(2), BlockId::new(4)).unwrap(),
            }),
            ToolError::Compaction(CompactionError::ProtectedBoundary {
                protected_seq: Seq(17),
            }),
            ToolError::Compaction(CompactionError::SummaryNotSmaller {
                summary_chars: 200,
                span_chars: 100,
            }),
            ToolError::Compaction(CompactionError::SummaryTooLarge {
                summary_chars: 130_000,
                limit: NonZeroU64::new(128_000).unwrap(),
            }),
        ]
    }

    #[test]
    fn core_error_displays_reasons() {
        let error = CoreError::InvalidBlockRange {
            reason: "reversed".to_owned(),
        };
        assert_eq!(error.to_string(), "invalid block range: reversed");
        assert_eq!(
            CoreError::InvalidDigest {
                reason: "too short".to_owned()
            }
            .to_string(),
            "invalid SHA-256 digest: too short"
        );
        assert_eq!(
            CoreError::InvalidCompactionThresholds {
                reason: "not ascending".to_owned()
            }
            .to_string(),
            "invalid compaction thresholds: not ascending"
        );
        assert_eq!(
            CoreError::InvalidReasoningCapability {
                reason: "default missing".to_owned()
            }
            .to_string(),
            "invalid reasoning capability: default missing"
        );
    }

    #[test]
    fn compaction_error_serde_round_trips_every_variant() {
        for error in sample_compaction_errors() {
            let encoded = serde_json::to_string(&error).unwrap();
            let decoded: CompactionError = serde_json::from_str(&encoded).unwrap();
            assert_eq!(decoded, error);
            assert!(!error.to_string().is_empty());
            let value: serde_json::Value = serde_json::from_str(&encoded).unwrap();
            assert!(value.get("kind").is_some());
        }
        assert_eq!(
            serde_json::to_value(CompactionError::Noop {
                reason: "nothing".to_owned()
            })
            .unwrap(),
            json!({ "kind": "noop", "reason": "nothing" })
        );
    }

    #[test]
    fn image_error_serde_round_trips_every_variant_and_codes_match_adr() {
        let expected_codes = [
            "IMAGE_UNSUPPORTED_FORMAT",
            "IMAGE_TOO_LARGE",
            "IMAGE_TOO_MANY",
            "IMAGE_MESSAGE_TOO_LARGE",
            "IMAGE_INVALID",
            "IMAGE_MISSING",
        ];
        for (error, expected_code) in sample_image_errors().into_iter().zip(expected_codes) {
            let encoded = serde_json::to_string(&error).unwrap();
            let decoded: ImageError = serde_json::from_str(&encoded).unwrap();
            assert_eq!(decoded, error);
            assert_eq!(error.code(), expected_code);
            assert!(!error.to_string().is_empty());
        }
        assert_eq!(
            serde_json::to_value(ImageError::MissingBlob {
                digest: Sha256Digest::from_bytes(b"missing")
            })
            .unwrap()["kind"],
            json!("missing_blob")
        );
    }

    #[test]
    fn tool_error_serde_round_trips_every_variant() {
        for error in sample_tool_errors() {
            let encoded = serde_json::to_string(&error).unwrap();
            let decoded: ToolError = serde_json::from_str(&encoded).unwrap();
            assert_eq!(decoded, error);
            let record = error.to_wire_record();
            assert_eq!(ToolError::from_wire_record(record.clone()).unwrap(), error);
            let record_json = serde_json::to_string(&record).unwrap();
            let decoded_record: ToolErrorRecord = serde_json::from_str(&record_json).unwrap();
            assert_eq!(decoded_record, record);
        }
    }

    #[test]
    fn tool_error_cancelled_and_validation_wire_records_match_contract() {
        assert_eq!(
            serde_json::to_value(ToolError::Cancelled).unwrap(),
            json!({ "code": "CANCELLED", "message": "cancelled" })
        );
        assert_eq!(
            serde_json::to_value(ToolError::Validation {
                message: "bad input".to_owned()
            })
            .unwrap(),
            json!({ "code": "VALIDATION", "message": "bad input" })
        );
        assert_eq!(
            serde_json::to_value(ToolError::Interrupted).unwrap(),
            json!({ "code": "INTERRUPTED", "message": "interrupted" })
        );
        assert_eq!(
            serde_json::from_value::<ToolError>(json!({
                "code": "CANCELLED",
                "message": "cancelled"
            }))
            .unwrap(),
            ToolError::Cancelled
        );
    }

    #[test]
    fn tool_error_not_text_details_carry_reason_and_path() {
        let error = ToolError::NotText {
            path: PathBuf::from("/workspace/blob.bin"),
            reason: NotTextReason::Binary,
        };
        let value = serde_json::to_value(&error).unwrap();
        assert_eq!(value["code"], json!("NOT_TEXT"));
        assert_eq!(value["details"]["kind"], json!("not_text"));
        assert_eq!(value["details"]["reason"], json!("binary"));
        assert_eq!(value["details"]["path"], json!("/workspace/blob.bin"));
        assert_eq!(NotTextReason::InvalidUtf8.as_str(), "invalid_utf8");
        assert_eq!(
            serde_json::to_string(&NotTextReason::InvalidUtf8).unwrap(),
            "\"invalid_utf8\""
        );
    }

    #[test]
    fn tool_error_compaction_maps_to_specific_codes_and_details() {
        let cases = [
            (
                CompactionError::Noop {
                    reason: "nothing to drop".to_owned(),
                },
                "NOOP_COMPACTION",
                "compaction_noop",
            ),
            (
                CompactionError::UnknownBlock {
                    block_id: "block 99".to_owned(),
                },
                "UNKNOWN_BLOCK",
                "compaction_unknown_block",
            ),
            (
                CompactionError::InvalidRange {
                    reason: "reversed".to_owned(),
                },
                "INVALID_RANGE",
                "compaction_invalid_range",
            ),
            (
                CompactionError::PartialSummaryOverlap {
                    conflict: BlockRange::new(BlockId::new(2), BlockId::new(4)).unwrap(),
                },
                "PARTIAL_SUMMARY_OVERLAP",
                "compaction_partial_summary_overlap",
            ),
            (
                CompactionError::ProtectedBoundary {
                    protected_seq: Seq(17),
                },
                "PROTECTED_BOUNDARY",
                "compaction_protected_boundary",
            ),
            (
                CompactionError::SummaryNotSmaller {
                    summary_chars: 200,
                    span_chars: 100,
                },
                "SUMMARY_NOT_SMALLER",
                "compaction_summary_not_smaller",
            ),
            (
                CompactionError::SummaryTooLarge {
                    summary_chars: 130_000,
                    limit: NonZeroU64::new(128_000).unwrap(),
                },
                "SUMMARY_TOO_LARGE",
                "compaction_summary_too_large",
            ),
        ];
        for (compaction, expected_code, expected_details_kind) in cases {
            let error = ToolError::Compaction(compaction);
            let value = serde_json::to_value(&error).unwrap();
            assert_eq!(value["code"], json!(expected_code));
            assert_eq!(value["details"]["kind"], json!(expected_details_kind));
            let decoded: ToolError = serde_json::from_value(value).unwrap();
            assert_eq!(decoded, error);
        }
    }

    #[test]
    fn tool_error_catchability_is_false_only_for_tool_call_limit() {
        for error in sample_tool_errors() {
            let expected = !matches!(error, ToolError::ToolCallLimit { .. });
            assert_eq!(
                error.is_catchable(),
                expected,
                "unexpected catchability for {error:?}"
            );
        }
        assert!(!ToolError::ToolCallLimit { limit: 1 }.is_catchable());
        assert!(ToolError::Cancelled.is_catchable());
        assert!(ToolError::Interrupted.is_catchable());
        assert!(
            ToolError::Compaction(CompactionError::Noop {
                reason: "noop".to_owned()
            })
            .is_catchable()
        );
    }

    #[test]
    fn tool_error_record_rejects_mismatched_or_missing_details() {
        let bad_code = ToolErrorRecord {
            code: ToolErrorCode::Cancelled,
            message: "cancelled".to_owned(),
            details: Some(ToolErrorDetails::PathEscape {
                path: PathBuf::from("/tmp/x"),
            }),
        };
        assert!(matches!(
            ToolError::from_wire_record(bad_code),
            Err(CoreError::InvalidToolErrorRecord { .. })
        ));
        let missing_details = ToolErrorRecord {
            code: ToolErrorCode::NotText,
            message: "not text".to_owned(),
            details: None,
        };
        assert!(ToolError::from_wire_record(missing_details).is_err());
        let wrong_details = ToolErrorRecord {
            code: ToolErrorCode::NoopCompaction,
            message: "noop".to_owned(),
            details: Some(ToolErrorDetails::CompactionInvalidRange {
                reason: "wrong".to_owned(),
            }),
        };
        assert!(ToolError::from_wire_record(wrong_details).is_err());
        assert!(
            serde_json::from_value::<ToolError>(json!({
                "code": "NOT_TEXT",
                "message": "not text"
            }))
            .is_err()
        );
        assert!(
            serde_json::from_value::<ToolError>(json!({
                "code": "NOT_A_REAL_CODE",
                "message": "x"
            }))
            .is_err()
        );
    }

    #[test]
    fn tool_error_code_display_and_serde_agree() {
        let codes = [
            (ToolErrorCode::NotText, "NOT_TEXT"),
            (ToolErrorCode::PermissionDenied, "PERMISSION_DENIED"),
            (ToolErrorCode::ApprovalDenied, "APPROVAL_DENIED"),
            (ToolErrorCode::PathEscape, "PATH_ESCAPE"),
            (ToolErrorCode::ToolCallLimit, "TOOL_CALL_LIMIT"),
            (ToolErrorCode::Cancelled, "CANCELLED"),
            (ToolErrorCode::Interrupted, "INTERRUPTED"),
            (ToolErrorCode::Validation, "VALIDATION"),
            (ToolErrorCode::Io, "IO"),
            (ToolErrorCode::NoopCompaction, "NOOP_COMPACTION"),
            (ToolErrorCode::UnknownBlock, "UNKNOWN_BLOCK"),
            (ToolErrorCode::InvalidRange, "INVALID_RANGE"),
            (
                ToolErrorCode::PartialSummaryOverlap,
                "PARTIAL_SUMMARY_OVERLAP",
            ),
            (ToolErrorCode::ProtectedBoundary, "PROTECTED_BOUNDARY"),
            (ToolErrorCode::SummaryNotSmaller, "SUMMARY_NOT_SMALLER"),
            (ToolErrorCode::SummaryTooLarge, "SUMMARY_TOO_LARGE"),
        ];
        for (code, expected) in codes {
            assert_eq!(code.to_string(), expected);
            assert_eq!(
                serde_json::to_string(&code).unwrap(),
                format!("\"{expected}\"")
            );
        }
    }

    fn sample_provider_error() -> ProviderError {
        ProviderError {
            kind: ProviderErrorKind::RateLimit {
                retry_after: Some(Duration::from_millis(1500)),
            },
            message: "rate limited".to_owned(),
            status_code: Some(429),
            provider_request_id: Some("req_123".to_owned()),
        }
    }

    #[test]
    fn diagnostic_error_serde_round_trips_every_variant() {
        let errors = vec![
            DiagnosticError::Image {
                error: ImageError::UnsupportedFormat,
            },
            DiagnosticError::Provider {
                error: sample_provider_error(),
            },
            DiagnosticError::Store {
                message: "disk full".to_owned(),
            },
            DiagnosticError::Config {
                message: "bad version".to_owned(),
            },
            DiagnosticError::Runtime {
                message: "worker exited".to_owned(),
            },
        ];
        for error in errors {
            let encoded = serde_json::to_string(&error).unwrap();
            let decoded: DiagnosticError = serde_json::from_str(&encoded).unwrap();
            assert_eq!(decoded, error);
        }
        assert_eq!(
            serde_json::to_value(DiagnosticError::Store {
                message: "disk full".to_owned()
            })
            .unwrap(),
            json!({ "kind": "store", "message": "disk full" })
        );
        assert_eq!(
            serde_json::to_value(DiagnosticError::Image {
                error: ImageError::UnsupportedFormat
            })
            .unwrap(),
            json!({ "kind": "image", "error": { "kind": "unsupported_format" } })
        );
        let provider = serde_json::to_value(DiagnosticError::Provider {
            error: sample_provider_error(),
        })
        .unwrap();
        assert_eq!(provider["kind"], json!("provider"));
        assert_eq!(provider["error"]["kind"]["kind"], json!("rate_limit"));
        assert_eq!(provider["error"]["kind"]["retry_after_ms"], json!(1500));
        assert_eq!(provider["error"]["status_code"], json!(429));
    }

    #[test]
    fn diagnostic_warning_serde_round_trips_every_variant() {
        let warnings = vec![
            DiagnosticWarning::ContextWindowBelowBaseline {
                context_window: 500_000,
                baseline: 1_000_000,
            },
            DiagnosticWarning::OutputLimitExceedsBudget {
                output_limit_tokens: 128_000,
                context_window: 100_000,
                safety_margin_tokens: 2_048,
            },
            DiagnosticWarning::AgentsMdTruncated {
                file: PathBuf::from("/workspace/AGENTS.md"),
                kept_bytes: 65_536,
                original_bytes: 80_000,
            },
            DiagnosticWarning::AgentsMdInvalidUtf8 {
                file: PathBuf::from("/workspace/AGENTS.local.md"),
            },
            DiagnosticWarning::ProviderItemsDropped {
                count: 3,
                reason: "origin changed".to_owned(),
            },
            DiagnosticWarning::CrashRecoveredBlock {
                block_id: BlockId(4),
            },
            DiagnosticWarning::CredentialFallback {
                name: "deepseek".to_owned(),
                message: "using fallback file".to_owned(),
            },
            DiagnosticWarning::CredentialCleanupFailed {
                name: "deepseek".to_owned(),
                message: "could not remove fallback entry".to_owned(),
            },
            DiagnosticWarning::RuntimeNotice {
                message: "runtime reset".to_owned(),
            },
        ];
        for warning in warnings {
            let encoded = serde_json::to_string(&warning).unwrap();
            let decoded: DiagnosticWarning = serde_json::from_str(&encoded).unwrap();
            assert_eq!(decoded, warning);
        }
        assert_eq!(
            serde_json::to_value(DiagnosticWarning::ContextWindowBelowBaseline {
                context_window: 500_000,
                baseline: 1_000_000,
            })
            .unwrap(),
            json!({
                "kind": "context_window_below_baseline",
                "context_window": 500_000,
                "baseline": 1_000_000
            })
        );
    }

    #[test]
    fn session_diagnostic_is_untagged_and_reports_event_type() {
        let error = SessionDiagnostic::from(DiagnosticError::Store {
            message: "disk full".to_owned(),
        });
        assert_eq!(error.event_type(), "diagnostic/error");
        assert_eq!(error.kind(), "error");
        assert_eq!(
            serde_json::to_value(&error).unwrap(),
            json!({ "kind": "store", "message": "disk full" })
        );
        let decoded: SessionDiagnostic =
            serde_json::from_value(json!({ "kind": "store", "message": "disk full" })).unwrap();
        assert_eq!(decoded, error);

        let warning = SessionDiagnostic::from(DiagnosticWarning::RuntimeNotice {
            message: "reset".to_owned(),
        });
        assert_eq!(warning.event_type(), "diagnostic/warning");
        assert_eq!(warning.kind(), "warning");
        let decoded_warning: SessionDiagnostic =
            serde_json::from_value(serde_json::to_value(&warning).unwrap()).unwrap();
        assert_eq!(decoded_warning, warning);
    }

    #[test]
    fn diagnostic_error_from_conversions() {
        let from_image = DiagnosticError::from(ImageError::Invalid {
            reason: "bad".to_owned(),
        });
        assert!(matches!(
            from_image,
            DiagnosticError::Image {
                error: ImageError::Invalid { .. }
            }
        ));
        let from_provider = DiagnosticError::from(sample_provider_error());
        assert!(matches!(from_provider, DiagnosticError::Provider { .. }));
    }

    #[test]
    fn unused_imports_are_exercised() {
        let _provider = ProviderId::try_new("p".to_owned()).unwrap();
        let _model = ModelId::try_new("m".to_owned()).unwrap();
    }
}
