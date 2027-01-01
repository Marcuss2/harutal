//! Append-only JSONL audit ledgers for skill approvals and Git installs.

use std::fs::OpenOptions;
use std::io::ErrorKind;
use std::io::Write as _;
use std::os::unix::fs::{OpenOptionsExt as _, PermissionsExt as _};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use harutal_core::ids::{BlockRange, MillisTimestamp, SessionId, Sha256Digest, SkillSuggestionId};
use harutal_core::skills::{GitSkillRepoId, GitSkillRepoUrl, SkillName, SkillScope};
use harutal_core::subagent::GitCommitOid;
use serde::{Deserialize, Serialize};

use crate::bundle::read_file_no_follow;
use crate::error::SkillError;
use crate::fsutil;

/// Serializes in-process ledger appends so concurrent writes never interleave.
static LEDGER_APPEND_LOCK: Mutex<()> = Mutex::new(());

/// Maximum ledger file size read into memory (16 MiB).
const MAX_LEDGER_BYTES: u64 = 16 * 1024 * 1024;

/// Action recorded in the approval ledger.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SkillApprovalAction {
    /// A handoff session was launched for a suggestion.
    HandoffLaunched,
    /// A skill promotion or change was approved.
    Approved,
    /// A pending suggestion was rejected.
    Rejected,
}

/// One approval, rejection, or handoff record.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkillApprovalRecord {
    /// Pending suggestion identifier, when applicable.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub suggestion_id: Option<SkillSuggestionId>,
    /// Source session identifier, when applicable.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_session_id: Option<SessionId>,
    /// Cited block ranges from the source session.
    pub blocks: Vec<BlockRange>,
    /// Target bundle directory, when applicable.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_path: Option<PathBuf>,
    /// Target scope, when applicable.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope: Option<SkillScope>,
    /// Digest of the promoted bundle.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bundle_sha256: Option<Sha256Digest>,
    /// Digest of the replaced bundle, when applicable.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub previous_sha256: Option<Sha256Digest>,
    /// User or host approver label.
    pub approver: String,
    /// Recorded action.
    pub action: SkillApprovalAction,
    /// Record timestamp.
    pub timestamp: MillisTimestamp,
    /// Whether a name-collision warning was shown before approval.
    pub collision_warning_shown: bool,
    /// Optional note.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

/// One pinned Git repository skill install record.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkillInstallRecord {
    /// Subscribed repository identifier.
    pub repo_id: GitSkillRepoId,
    /// Subscribed repository URL.
    pub repo_url: GitSkillRepoUrl,
    /// Installed skill name.
    pub skill_name: SkillName,
    /// Pinned commit SHA installed from.
    pub commit_sha: GitCommitOid,
    /// Target scope.
    pub scope: SkillScope,
    /// Target bundle directory.
    pub target_path: PathBuf,
    /// Digest of the installed bundle.
    pub bundle_sha256: Sha256Digest,
    /// Digest of the replaced bundle, when applicable.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub previous_sha256: Option<Sha256Digest>,
    /// Install timestamp.
    pub installed_at: MillisTimestamp,
}

/// Append-only JSONL ledger pair for approvals and installs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SkillLedger {
    approvals_path: PathBuf,
    installs_path: PathBuf,
}

impl SkillLedger {
    /// Creates a ledger pair backed by explicit paths.
    #[must_use]
    pub fn new(approvals_path: PathBuf, installs_path: PathBuf) -> Self {
        Self {
            approvals_path,
            installs_path,
        }
    }

    /// Returns the approval ledger path.
    #[must_use]
    pub fn approvals_path(&self) -> &Path {
        &self.approvals_path
    }

    /// Returns the install ledger path.
    #[must_use]
    pub fn installs_path(&self) -> &Path {
        &self.installs_path
    }

    /// Appends one approval record as a JSON line and fsyncs.
    ///
    /// # Errors
    ///
    /// Returns [`SkillError::Serde`] or [`SkillError::Io`] when serialization or writing fails.
    pub fn append_approval(&self, record: &SkillApprovalRecord) -> Result<(), SkillError> {
        append_json_line(&self.approvals_path, record)
    }

    /// Appends one install record as a JSON line and fsyncs.
    ///
    /// # Errors
    ///
    /// Returns [`SkillError::Serde`] or [`SkillError::Io`] when serialization or writing fails.
    pub fn append_install(&self, record: &SkillInstallRecord) -> Result<(), SkillError> {
        append_json_line(&self.installs_path, record)
    }

    /// Reads all approval records in append order.
    ///
    /// # Errors
    ///
    /// Returns [`SkillError::Io`] or [`SkillError::Parse`] when reading or decoding fails.
    pub fn read_approvals(&self) -> Result<Vec<SkillApprovalRecord>, SkillError> {
        read_json_lines(&self.approvals_path)
    }

    /// Reads all install records in append order.
    ///
    /// # Errors
    ///
    /// Returns [`SkillError::Io`] or [`SkillError::Parse`] when reading or decoding fails.
    pub fn read_installs(&self) -> Result<Vec<SkillInstallRecord>, SkillError> {
        read_json_lines(&self.installs_path)
    }
}

fn append_json_line<T: Serialize>(path: &Path, record: &T) -> Result<(), SkillError> {
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fsutil::ensure_dir(parent)?;
    let mut line = serde_json::to_string(record).map_err(|error| SkillError::Serde {
        message: error.to_string(),
    })?;
    line.push('\n');
    let _guard = LEDGER_APPEND_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let mut file = OpenOptions::new()
        .append(true)
        .create(true)
        .mode(0o600)
        .custom_flags(i32::try_from(rustix::fs::OFlags::NOFOLLOW.bits()).unwrap_or(0o400000))
        .open(path)
        .map_err(|source| SkillError::Io {
            path: path.to_path_buf(),
            source,
        })?;
    let metadata = file.metadata().map_err(|source| SkillError::Io {
        path: path.to_path_buf(),
        source,
    })?;
    if !metadata.is_file() {
        return Err(SkillError::InvalidInput {
            reason: format!("ledger is not a regular file: {}", path.display()),
        });
    }
    if metadata.permissions().mode() & 0o077 != 0 {
        file.set_permissions(std::fs::Permissions::from_mode(0o600))
            .map_err(|source| SkillError::Io {
                path: path.to_path_buf(),
                source,
            })?;
    }
    file.write_all(line.as_bytes())
        .and_then(|()| file.sync_all())
        .map_err(|source| SkillError::Io {
            path: path.to_path_buf(),
            source,
        })
}

fn read_json_lines<T: for<'de> Deserialize<'de>>(path: &Path) -> Result<Vec<T>, SkillError> {
    let bytes = match read_file_no_follow(path, MAX_LEDGER_BYTES) {
        Ok(bytes) => bytes,
        Err(SkillError::Io { source, .. }) if source.kind() == ErrorKind::NotFound => {
            return Ok(Vec::new());
        }
        Err(error) => return Err(error),
    };
    let text = String::from_utf8_lossy(&bytes);
    let lines: Vec<&str> = text.lines().collect();
    let last_nonempty = lines.iter().rposition(|line| !line.trim().is_empty());
    let mut records = Vec::new();
    for (index, line) in lines.iter().enumerate() {
        if line.trim().is_empty() {
            continue;
        }
        match serde_json::from_str(line) {
            Ok(record) => records.push(record),
            Err(error) if Some(index) == last_nonempty => {
                tracing::warn!(
                    path = %path.display(),
                    line = index + 1,
                    error = %error,
                    "ignoring torn trailing ledger line"
                );
            }
            Err(error) => {
                return Err(SkillError::Parse {
                    path: path.to_path_buf(),
                    message: format!("line {}: {error}", index + 1),
                });
            }
        }
    }
    Ok(records)
}
