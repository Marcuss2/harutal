//! Typed host protocol errors and stable JSON-RPC 2.0 error codes.

use harutal_core::ids::{ApprovalId, Seq, SessionId};
use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::ids::ConfigRevision;

/// One field-level validation failure returned from `config.apply_edit` or request validation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FieldError {
    /// Dotted setting or request field path.
    pub path: String,
    /// Human-readable, secret-redacted explanation.
    pub message: String,
}

/// Typed error returned by every [`crate::HostClient`] operation.
#[derive(Debug, Clone, PartialEq, Eq, Error, Serialize, Deserialize)]
#[serde(tag = "kind", content = "payload", rename_all = "snake_case")]
pub enum HostError {
    /// The request was syntactically or semantically invalid.
    #[error("invalid request: {0}")]
    InvalidRequest(String),
    /// An NDJSON frame exceeded the negotiated byte ceiling.
    #[error("frame exceeds maximum size of {limit_bytes} bytes")]
    FrameTooLarge {
        /// Negotiated byte limit that was exceeded.
        limit_bytes: u64,
    },
    /// Client and daemon speak incompatible protocol versions.
    #[error("protocol version mismatch: client={client}, server={server}")]
    ProtocolMismatch {
        /// Client protocol version.
        client: u32,
        /// Server protocol version.
        server: u32,
    },
    /// Client and daemon were built from different Harutal versions.
    #[error("Harutal version mismatch: client {client} != daemon {server}; restart harutald")]
    VersionMismatch {
        /// Harutal version reported by the client.
        client: String,
        /// Harutal version reported by the daemon/host.
        server: String,
    },
    /// Client and daemon resolved different XDG roots.
    #[error("XDG root mismatch on `{field}`")]
    XdgMismatch {
        /// Name of the mismatched root field (`xdg_data_dir` or `xdg_config_dir`).
        field: String,
    },
    /// No session matches the supplied identifier.
    #[error("session not found: {0}")]
    SessionNotFound(SessionId),
    /// Another process already holds the session writer lock.
    #[error("session `{session_id}` is already owned by another process")]
    SessionOwnedElsewhere {
        /// Locked session identifier.
        session_id: SessionId,
    },
    /// Optimistic CAS failed because the session log advanced past `expected`.
    #[error("session advanced concurrently (expected {expected:?}, actual {actual:?})")]
    StaleSession {
        /// Last sequence expected by the caller.
        expected: Option<Seq>,
        /// Actual latest sequence observed by the host.
        actual: Option<Seq>,
    },
    /// Approval decision raced with another client or the approval is no longer pending.
    #[error("approval `{approval_id}` is already resolved")]
    ApprovalAlreadyResolved {
        /// Approval identifier that was already settled or unknown.
        approval_id: ApprovalId,
    },
    /// Optimistic CAS failed because `config.toml` moved to a newer revision.
    #[error("configuration revision mismatch (expected {expected:?}, actual {actual:?})")]
    ConfigStaleRevision {
        /// Revision expected by the caller.
        expected: ConfigRevision,
        /// Current host revision.
        actual: ConfigRevision,
    },
    /// One or more validation rules rejected the request or edit.
    #[error("validation failed ({} error(s))", .0.len())]
    Validation(Vec<FieldError>),
    /// Blob size, symlink, format, or SHA-256 verification failed.
    #[error("blob integrity error: {0}")]
    BlobIntegrity(String),
    /// The operation was cancelled explicitly via Stop/cancel; never auto-retry.
    #[error("operation cancelled")]
    Cancelled,
    /// Any sanitized internal host failure.
    #[error("internal host error: {0}")]
    Internal(String),
}

impl HostError {
    /// Maps this error to its stable JSON-RPC 2.0 error code (`docs/design/host.md` §3.3).
    #[must_use]
    pub const fn json_rpc_code(&self) -> i32 {
        match self {
            Self::InvalidRequest(_) => -32_600,
            Self::FrameTooLarge { .. } => -32_001,
            Self::ProtocolMismatch { .. } => -32_002,
            Self::XdgMismatch { .. } => -32_003,
            Self::SessionNotFound(_) => -32_004,
            Self::SessionOwnedElsewhere { .. } => -32_005,
            Self::StaleSession { .. } => -32_006,
            Self::ApprovalAlreadyResolved { .. } => -32_007,
            Self::ConfigStaleRevision { .. } => -32_008,
            Self::Validation(_) => -32_009,
            Self::BlobIntegrity(_) => -32_010,
            Self::Cancelled => -32_011,
            Self::VersionMismatch { .. } => -32_012,
            Self::Internal(_) => -32_603,
        }
    }
}
