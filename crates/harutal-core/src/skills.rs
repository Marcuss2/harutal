//! Strongly typed Skills, suggestion, trust, registry, and app-diagnostic domain types.
//!
//! These types are shared by `harutal-config`, `harutal-skills`, `harutal-agent`,
//! `harutal-host-proto`, and `harutal-host` so invalid skill names, descriptions, repository
//! URLs, and identifiers are rejected at construction (ADRs 0005, 0013, 0023, 0041).

use std::collections::BTreeMap;
use std::fmt;
use std::path::PathBuf;

use nutype::nutype;
use serde::{Deserialize, Serialize};

use crate::ids::{
    BlockId, BlockRange, MillisTimestamp, Seq, SessionId, SkillSuggestionId, SkillTrashId,
};
use crate::subagent::GitCommitOid;

/// Maximum Unicode character length of a validated skill name.
pub const SKILL_NAME_MAX_CHARS: usize = 64;
/// Maximum Unicode character length of a validated skill description.
pub const SKILL_DESCRIPTION_MAX_CHARS: usize = 1024;

/// Validates an Agent Skills name: 1–64 lowercase ASCII letters/digits in hyphen-separated
/// segments (`^[a-z0-9]+(-[a-z0-9]+)*$`).
fn is_valid_skill_name(raw: &str) -> bool {
    if raw.is_empty() || raw.len() > SKILL_NAME_MAX_CHARS {
        return false;
    }
    if raw.starts_with('-') || raw.ends_with('-') || raw.contains("--") {
        return false;
    }
    raw.bytes()
        .all(|byte| matches!(byte, b'a'..=b'z' | b'0'..=b'9' | b'-'))
}

/// A validated Agent Skills name (1–64 chars, lowercase kebab-case).
#[nutype(
    validate(predicate = is_valid_skill_name),
    derive(
        Debug,
        Clone,
        PartialEq,
        Eq,
        PartialOrd,
        Ord,
        Hash,
        Display,
        AsRef,
        Serialize,
        Deserialize
    )
)]
pub struct SkillName(String);

/// Validates a non-empty description of at most [`SKILL_DESCRIPTION_MAX_CHARS`] characters.
fn is_valid_skill_description(raw: &str) -> bool {
    let count = raw.chars().count();
    count >= 1 && count <= SKILL_DESCRIPTION_MAX_CHARS
}

/// A validated Agent Skills description (1–1024 Unicode characters, trimmed).
#[nutype(
    sanitize(trim),
    validate(predicate = is_valid_skill_description),
    derive(
        Debug,
        Clone,
        PartialEq,
        Eq,
        PartialOrd,
        Ord,
        Hash,
        Display,
        AsRef,
        Serialize,
        Deserialize
    )
)]
pub struct SkillDescription(String);

/// Normalizes a skill name for the advisory collision check (ADR 0023): trims surrounding
/// whitespace, lowercases with Unicode-aware case folding, and treats `_` as `-`.
#[must_use]
pub fn normalize_skill_collision_key(input: &str) -> String {
    input.trim().to_lowercase().replace('_', "-")
}

/// Which native store or scope a skill belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SkillScope {
    /// Project-local `.agents/skills` store (trust-gated).
    Project,
    /// Global Harutal-native data-root `skills/` store.
    Global,
}

impl SkillScope {
    /// Returns the canonical `snake_case` wire label.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Project => "project",
            Self::Global => "global",
        }
    }
}

impl fmt::Display for SkillScope {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// Effective status of one discovered skill.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SkillStatus {
    /// Enabled and invocable.
    Enabled,
    /// Disabled via `[skills].disabled`.
    Disabled,
    /// Stale relative to a subscribed registry pin.
    Stale,
    /// Locked/pinned via `[skills].locked` (cannot be trashed or overwritten accidentally).
    Locked,
    /// Archived (retained but not loaded).
    Archived,
}

impl SkillStatus {
    /// Returns the canonical `snake_case` wire label.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Enabled => "enabled",
            Self::Disabled => "disabled",
            Self::Stale => "stale",
            Self::Locked => "locked",
            Self::Archived => "archived",
        }
    }
}

/// Discovery root that supplied a skill, in precedence order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SkillOrigin {
    /// Project `.agents/skills` (rank 100, trust-gated).
    Project,
    /// Configured `[skills].extra_paths` (rank 200, read-only).
    ExtraPath,
    /// Data-root `skills/` (rank 300, native read/write).
    NativeGlobal,
    /// `~/.agents/skills` (rank 400, read-only).
    UserAgents,
    /// `~/.skills` (rank 500, read-only).
    UserSkills,
    /// Embedded bundled skill (rank 600, read-only).
    Bundled,
}

impl SkillOrigin {
    /// Returns the canonical `snake_case` wire label.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Project => "project",
            Self::ExtraPath => "extra_path",
            Self::NativeGlobal => "native_global",
            Self::UserAgents => "user_agents",
            Self::UserSkills => "user_skills",
            Self::Bundled => "bundled",
        }
    }

    /// Returns whether this origin is read-only to Harutal.
    #[must_use]
    pub const fn is_read_only(self) -> bool {
        !matches!(self, Self::NativeGlobal | Self::Project)
    }
}

/// Model authoring behavior configured by `[skills].agent_authoring`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SkillAuthoringMode {
    /// The model may call `tools.skills.suggest` (default).
    #[default]
    Suggest,
    /// Skill suggestions are disabled.
    Off,
}

impl SkillAuthoringMode {
    /// Returns the canonical `snake_case` wire label.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Suggest => "suggest",
            Self::Off => "off",
        }
    }
}

impl fmt::Display for SkillAuthoringMode {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// Severity of an advisory skill lint finding.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SkillLintSeverity {
    /// Informational advisory.
    Info,
    /// Warning-level advisory.
    Warning,
}

/// One advisory lint finding for a discovered skill (never blocks promotion).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkillLintFinding {
    /// Stable machine-readable finding code.
    pub code: String,
    /// Severity of the finding.
    pub severity: SkillLintSeverity,
    /// Human-readable explanation.
    pub message: String,
    /// Optional workspace/skill-relative path the finding refers to.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
}

/// One security-scan finding produced before promotion/install.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkillScanFinding {
    /// Stable machine-readable finding code.
    pub code: String,
    /// `true` when this finding blocks promotion/install.
    pub blocking: bool,
    /// Sanitized explanation that never includes the matched secret value.
    pub message: String,
    /// Optional skill-relative file path.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
}

/// Summary row for one discovered skill.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkillSummary {
    /// Validated skill name.
    pub name: SkillName,
    /// Catalog description.
    pub description: SkillDescription,
    /// Native scope classification (global roots map to `Global`).
    pub scope: SkillScope,
    /// Discovery root that supplied the skill.
    pub origin: SkillOrigin,
    /// Effective status.
    pub status: SkillStatus,
    /// Precedence rank (lower wins).
    pub rank: u32,
    /// Absolute bundle directory path (or virtual path for bundled skills).
    pub path: PathBuf,
    /// Whether the root is read-only to Harutal.
    pub read_only: bool,
    /// Whether the model may load this skill via `tools.skills.load`.
    pub model_invocable: bool,
    /// Whether users may invoke this skill via `/skill-name`.
    pub user_invocable: bool,
    /// Advisory lint findings.
    #[serde(default)]
    pub lint_findings: Vec<SkillLintFinding>,
    /// Security scan findings (discovery-time advisory; blocking before install/promotion).
    #[serde(default)]
    pub scan_findings: Vec<SkillScanFinding>,
}

/// Full loaded skill detail returned by `tools.skills.load`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkillDetail {
    /// Summary metadata for the loaded skill.
    pub summary: SkillSummary,
    /// Markdown body after the YAML frontmatter.
    pub body: String,
    /// Optional license identifier.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub license: Option<String>,
    /// Optional compatibility note.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compatibility: Option<String>,
    /// Arbitrary string metadata entries.
    #[serde(default)]
    pub metadata: BTreeMap<String, String>,
    /// Informational allowed-tools declaration.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub allowed_tools: Option<String>,
    /// Whether model invocation is disabled by frontmatter.
    pub disable_model_invocation: bool,
    /// Whether user `/skill-name` invocation is enabled.
    pub user_invocable: bool,
    /// Relative paths of files inside the bundle (sorted).
    #[serde(default)]
    pub files: Vec<String>,
}

/// One entry in a normalized name-collision group (ADR 0023).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkillCollisionEntry {
    /// Stored skill name.
    pub name: SkillName,
    /// Scope of the colliding skill.
    pub scope: SkillScope,
    /// Discovery origin of the colliding skill.
    pub origin: SkillOrigin,
    /// Precedence rank.
    pub rank: u32,
}

/// A group of loaded skills whose normalized names collide (ADR 0023).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkillCollision {
    /// Normalized collision key.
    pub key: String,
    /// Colliding entries in deterministic order.
    pub entries: Vec<SkillCollisionEntry>,
}

/// Catalog response returned by `skills.list` and `skills.reload`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkillsCatalogView {
    /// Workspace queried, when any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace: Option<PathBuf>,
    /// Whether the queried workspace is trusted (project roots loaded only when trusted).
    pub workspace_trusted: bool,
    /// Discovered skills in precedence order.
    pub skills: Vec<SkillSummary>,
    /// Normalized name-collision groups across visible loaded skills.
    #[serde(default)]
    pub collisions: Vec<SkillCollision>,
}

/// One persisted pending skill suggestion under Data `pending/skills/<id>/suggestion.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingSkillSuggestion {
    /// Host-generated suggestion identifier.
    pub id: SkillSuggestionId,
    /// Session that authored the suggestion.
    pub source_session_id: SessionId,
    /// Last source-session sequence observed when the suggestion was recorded.
    pub snapshot_seq: Seq,
    /// User-editable approved name.
    pub name: SkillName,
    /// User-editable approved description.
    pub description: SkillDescription,
    /// Cited inclusive block ranges in the source session.
    pub blocks: Vec<BlockRange>,
    /// Creation timestamp (UTC millisecond precision).
    pub created_at: MillisTimestamp,
    /// Last edit timestamp (UTC millisecond precision).
    pub updated_at: MillisTimestamp,
    /// Optional advisory collision note recorded for the UI (ADR 0023).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub collision_note: Option<String>,
}

/// One recoverable Trash entry for a replaced or deleted skill.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkillTrashEntry {
    /// Host-generated trash identifier.
    pub id: SkillTrashId,
    /// Skill name at deletion time.
    pub name: SkillName,
    /// Scope of the original store.
    pub scope: SkillScope,
    /// Origin of the deleted skill.
    pub origin: SkillOrigin,
    /// Original absolute bundle path.
    pub original_path: PathBuf,
    /// Workspace the skill belonged to, when project-scoped.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace: Option<PathBuf>,
    /// Deletion timestamp (UTC millisecond precision).
    pub deleted_at: MillisTimestamp,
    /// Optional note (for example `replaced by suggestion`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

/// Workspace trust status returned by `workspace.trust_status` / `workspace.set_trust`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TrustStatus {
    /// Canonical workspace path queried or updated.
    pub workspace: PathBuf,
    /// Whether the workspace is currently trusted.
    pub trusted: bool,
}

/// Validates a subscribed Git repository URL (allows `https://`, `ssh://`, `git@`, `file://`).
///
/// # Errors
///
/// Returns a human-readable reason when the URL is empty, starts with `-`, contains control
/// characters or whitespace, or uses an unsupported scheme.
pub fn validate_git_skill_repo_url(raw: &str) -> Result<(), String> {
    if raw.is_empty() {
        return Err("repository URL must not be empty".to_owned());
    }
    if raw.starts_with('-') {
        return Err("repository URL must not start with `-`".to_owned());
    }
    if raw.chars().any(|ch| ch.is_control() || ch.is_whitespace()) {
        return Err("repository URL must not contain whitespace or control characters".to_owned());
    }
    let allowed =
        raw.starts_with("https://") || raw.starts_with("ssh://") || raw.starts_with("file://");
    let scp_like = raw
        .strip_prefix("git@")
        .is_some_and(|rest| !rest.is_empty() && rest.contains(':') && !rest.starts_with('-'));
    if !allowed && !scp_like {
        return Err("repository URL must use https://, ssh://, git@, or file://".to_owned());
    }
    // Reject credential-bearing userinfo (`https://user:pass@host`) and secret query strings;
    // credentials must come from the user's credential helper/agent, never config or ledgers.
    if let Some((scheme, rest)) = raw.split_once("://") {
        let authority = rest.split('/').next().unwrap_or(rest);
        if (scheme.eq_ignore_ascii_case("https") || scheme.eq_ignore_ascii_case("ssh"))
            && let Some((userinfo, _host)) = authority.rsplit_once('@')
        {
            if userinfo.contains(':') {
                return Err("repository URL must not embed credentials".to_owned());
            }
            if scheme.eq_ignore_ascii_case("https") && !userinfo.is_empty() {
                return Err("repository URL must not embed userinfo credentials".to_owned());
            }
        }
    }
    if let Some((_base, query)) = raw.split_once('?') {
        let lower = query.to_ascii_lowercase();
        for marker in [
            "token=",
            "access_token=",
            "password=",
            "passwd=",
            "secret=",
            "api_key=",
            "apikey=",
            "auth=",
            "key=",
        ] {
            if lower.contains(marker) {
                return Err(
                    "repository URL must not embed credentials in query parameters".to_owned(),
                );
            }
        }
    }
    Ok(())
}

/// A validated Git repository URL accepted for skill registry subscriptions.
#[nutype(
    validate(predicate = is_valid_git_repo_url),
    derive(
        Debug,
        Clone,
        PartialEq,
        Eq,
        PartialOrd,
        Ord,
        Hash,
        Display,
        AsRef,
        Serialize,
        Deserialize
    )
)]
pub struct GitSkillRepoUrl(String);

fn is_valid_git_repo_url(raw: &str) -> bool {
    validate_git_skill_repo_url(raw).is_ok()
}

/// Validates a repository identifier derived from a URL or configured value.
fn is_valid_git_repo_id(raw: &str) -> bool {
    if raw.is_empty()
        || raw.len() > 200
        || raw.starts_with('-')
        || raw.starts_with('/')
        || raw.ends_with('/')
        || raw.contains("//")
    {
        return false;
    }
    raw.split('/').all(|segment| {
        !segment.is_empty()
            && segment != "."
            && segment != ".."
            && segment
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'))
    })
}

/// A validated subscribed repository identifier such as `owner/repo`.
#[nutype(
    validate(predicate = is_valid_git_repo_id),
    derive(
        Debug,
        Clone,
        PartialEq,
        Eq,
        PartialOrd,
        Ord,
        Hash,
        Display,
        AsRef,
        Serialize,
        Deserialize
    )
)]
pub struct GitSkillRepoId(String);

/// One subscribed Git skill repository stored in `config.toml` (`[[skills.repos]]`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GitSkillRepoConfig {
    /// Stable repository identifier.
    pub id: GitSkillRepoId,
    /// Validated clone/fetch URL.
    pub url: GitSkillRepoUrl,
    /// Optional user-facing label.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    /// Pinned upstream commit SHA used by `skills.repo_install`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pinned_sha: Option<GitCommitOid>,
}

/// Availability status of one skill discovered inside a subscribed repository.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DiscoverSkillStatus {
    /// Available to install from the pinned commit.
    Available,
    /// Already installed in the same pinned commit.
    Installed,
    /// A newer upstream commit is available.
    UpdateAvailable,
}

/// One skill discovered in a subscribed Git repository.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiscoverableSkill {
    /// Validated skill name.
    pub name: SkillName,
    /// Catalog description.
    pub description: SkillDescription,
    /// Repository-relative path to the skill bundle directory.
    pub path: String,
    /// Discovery availability status.
    pub status: DiscoverSkillStatus,
    /// Commit SHA the discovery was read from.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub commit_sha: Option<GitCommitOid>,
}

/// Registry view of one subscribed Git repository.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GitSkillRepoView {
    /// Repository identifier.
    pub id: GitSkillRepoId,
    /// Repository URL.
    pub url: GitSkillRepoUrl,
    /// Optional user-facing label.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    /// Pinned commit SHA from config.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pinned_sha: Option<GitCommitOid>,
    /// Latest upstream HEAD SHA observed by a check, when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub upstream_sha: Option<GitCommitOid>,
    /// Whether upstream HEAD differs from the pinned commit.
    pub update_available: bool,
    /// Skills discovered in the cached checkout at the pinned commit.
    #[serde(default)]
    pub skills: Vec<DiscoverableSkill>,
    /// Last explicit update check timestamp.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_checked_at: Option<MillisTimestamp>,
}

/// Redacted recalled excerpt of one cited block.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecalledBlockExcerpt {
    /// Recalled block identifier.
    pub block_id: BlockId,
    /// Redacted raw block text.
    pub text: String,
    /// Total Unicode character count of the full redacted block text.
    pub total_chars: u64,
    /// Whether `text` is a bounded page of the full text.
    pub truncated: bool,
    /// Whether secret redaction changed the rendered text.
    pub redacted: bool,
}

/// Category of an app/workspace diagnostic warning (ADR 0041).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AppWarningKind {
    /// Credential fallback file is active.
    CredentialFallback,
    /// Unknown `config.toml` keys are present.
    UnknownConfigKey,
    /// `CLAUDE.md` was detected while `AGENTS.md` is missing (never read or loaded).
    ClaudeMdDetected,
    /// Advisory skill lint findings exist.
    SkillLint,
    /// Skill security scan findings exist.
    SkillScan,
}

/// Optional click action offered by an app/workspace warning.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AppWarningAction {
    /// Rename `CLAUDE.md` to `AGENTS.md` after explicit user confirmation.
    MoveClaudeMdToAgentsMd,
    /// Open the Skills browser/settings surface.
    OpenSkills,
    /// Open credential settings.
    OpenCredentials,
}

/// One read-only app/workspace diagnostic warning returned by `warnings.app_diagnostics`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AppWarning {
    /// Stable deterministic warning identifier.
    pub id: String,
    /// Warning category.
    pub kind: AppWarningKind,
    /// Short user-facing title.
    pub title: String,
    /// Source label (for example `credentials`, `config.toml`, `workspace`, `skills`).
    pub source: String,
    /// Human-readable explanation.
    pub message: String,
    /// Optional expanded detail.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    /// Optional click action.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub action: Option<AppWarningAction>,
}
