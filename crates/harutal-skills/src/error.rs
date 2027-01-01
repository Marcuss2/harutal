//! Typed errors for the skills engine.

use std::path::PathBuf;

use harutal_config::ConfigError;
use harutal_core::skills::SkillScanFinding;
use thiserror::Error;

/// Typed errors returned by skills parsing, discovery, storage, and registry operations.
#[derive(Debug, Error)]
pub enum SkillError {
    /// A filesystem operation failed.
    #[error("I/O error at {path}: {source}", path = .path.display())]
    Io {
        /// Path involved in the failing operation.
        path: PathBuf,
        /// Underlying I/O error.
        #[source]
        source: std::io::Error,
    },
    /// A persisted record or document could not be parsed.
    #[error("failed to parse {path}: {message}", path = .path.display())]
    Parse {
        /// Path of the malformed file.
        path: PathBuf,
        /// Human-readable parse failure.
        message: String,
    },
    /// `SKILL.md` frontmatter is missing or invalid.
    #[error("invalid skill frontmatter: {reason}")]
    InvalidFrontmatter {
        /// Why the frontmatter was rejected.
        reason: String,
    },
    /// A skill bundle failed structural or content validation.
    #[error("invalid skill bundle: {reason}")]
    InvalidBundle {
        /// Why the bundle was rejected.
        reason: String,
    },
    /// A symbolic link was encountered where a regular file or directory is required.
    #[error("symbolic links are not allowed: {path}", path = .path.display())]
    SymlinkRejected {
        /// Path of the rejected symbolic link.
        path: PathBuf,
    },
    /// A path escaped its expected root or used a non-normal component.
    #[error("path escapes the skill bundle: {path}", path = .path.display())]
    PathEscape {
        /// Offending path.
        path: PathBuf,
    },
    /// A file or bundle exceeded its byte limit.
    #[error("size limit of {limit} bytes exceeded at {path} (actual {actual} bytes)", path = .path.display())]
    SizeLimit {
        /// Path whose size exceeded the limit.
        path: PathBuf,
        /// Maximum allowed bytes.
        limit: u64,
        /// Observed size in bytes.
        actual: u64,
    },
    /// The secret/content scanner found blocking issues.
    #[error(
        "secret/content scan blocked promotion: {}",
        format_scan_findings(.findings)
    )]
    SecretScanBlocked {
        /// Blocking findings that prevented promotion.
        findings: Vec<SkillScanFinding>,
    },
    /// No skill with the requested name is visible.
    #[error("skill not found: {name}")]
    NotFound {
        /// Requested skill name.
        name: String,
    },
    /// The skill exists but is disabled.
    #[error("skill is disabled: {name}")]
    Disabled {
        /// Disabled skill name.
        name: String,
    },
    /// The skill's frontmatter sets `disable-model-invocation: true`.
    #[error("skill `{name}` sets disable-model-invocation: true")]
    ModelInvocationDisabled {
        /// Skill name.
        name: String,
    },
    /// A project-scoped operation requires a trusted workspace.
    #[error("workspace is not trusted: {}", .workspace.display())]
    TrustRequired {
        /// Workspace that must be trusted.
        workspace: PathBuf,
    },
    /// The skill store is read-only to Harutal.
    #[error("skill store is read-only: {}", .path.display())]
    ReadOnly {
        /// Read-only path.
        path: PathBuf,
    },
    /// The skill is locked/pinned and cannot be modified or moved.
    #[error("skill is locked: {name}")]
    Locked {
        /// Locked skill name.
        name: String,
    },
    /// A configuration operation failed.
    #[error("configuration error: {0}")]
    Config(#[from] ConfigError),
    /// A Git command failed.
    #[error("git error: {message}")]
    Git {
        /// Sanitized Git failure message.
        message: String,
    },
    /// A Git command exceeded its timeout.
    #[error("git operation timed out: {operation}")]
    GitTimeout {
        /// Timed-out operation name.
        operation: String,
    },
    /// A repository URL was rejected.
    #[error("invalid repository URL: {reason}")]
    InvalidRepoUrl {
        /// Why the URL was rejected.
        reason: String,
    },
    /// No subscribed repository has the requested id.
    #[error("repository not found: {id}")]
    RepoNotFound {
        /// Requested repository identifier.
        id: String,
    },
    /// The skill was not found inside the pinned repository checkout.
    #[error("skill `{name}` not found in repository")]
    SkillNotFoundInRepo {
        /// Requested skill name.
        name: String,
    },
    /// No Trash entry has the requested id.
    #[error("trash entry not found: {id}")]
    TrashNotFound {
        /// Requested Trash identifier.
        id: String,
    },
    /// No pending suggestion has the requested id.
    #[error("pending suggestion not found: {id}")]
    SuggestionNotFound {
        /// Requested suggestion identifier.
        id: String,
    },
    /// A caller supplied an invalid argument.
    #[error("invalid input: {reason}")]
    InvalidInput {
        /// Why the input was rejected.
        reason: String,
    },
    /// An audit ledger operation failed.
    #[error("ledger error: {message}")]
    Ledger {
        /// Sanitized ledger failure message.
        message: String,
    },
    /// JSON serialization or deserialization failed.
    #[error("serialization error: {message}")]
    Serde {
        /// Serialization failure message.
        message: String,
    },
}

impl SkillError {
    /// Returns whether this error means a requested record was not found.
    #[must_use]
    pub fn is_not_found(&self) -> bool {
        matches!(
            self,
            Self::NotFound { .. }
                | Self::RepoNotFound { .. }
                | Self::SkillNotFoundInRepo { .. }
                | Self::TrashNotFound { .. }
                | Self::SuggestionNotFound { .. }
        )
    }

    /// Returns a sanitized human-readable message for display.
    #[must_use]
    pub fn message(&self) -> String {
        self.to_string()
    }
}

fn format_scan_findings(findings: &[SkillScanFinding]) -> String {
    let listed: Vec<String> = findings
        .iter()
        .map(|finding| match &finding.path {
            Some(path) => format!("{} at {path}", finding.code),
            None => finding.code.clone(),
        })
        .collect();
    let label = if findings.len() == 1 {
        "1 blocking security issue".to_owned()
    } else {
        format!("{} blocking security issues", findings.len())
    };
    format!("{label}: {}", listed.join(", "))
}
