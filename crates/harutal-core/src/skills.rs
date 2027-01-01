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

/// Human-readable explanation and remediation for one skill lint or security finding code.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SkillFindingDoc {
    /// Stable machine-readable finding code.
    pub code: &'static str,
    /// Short human title for the finding.
    pub title: &'static str,
    /// What the finding means and why it matters.
    pub explanation: &'static str,
    /// How to fix or review the finding.
    pub fix: &'static str,
}

static SKILL_FINDING_DOCS: &[SkillFindingDoc] = &[
    SkillFindingDoc {
        code: "unknown_frontmatter_field",
        title: "Unknown frontmatter field",
        explanation: "This frontmatter key is not part of the Agent Skills schema, so Harutal ignores it.",
        fix: "Use a standard frontmatter key, move client-specific settings under `metadata`, or remove the unused key.",
    },
    SkillFindingDoc {
        code: "frontmatter_field_typo",
        title: "Frontmatter field typo",
        explanation: "This unknown frontmatter key is one edit away from a standard field, so it is probably a misspelling.",
        fix: "Rename the key to the suggested standard field name.",
    },
    SkillFindingDoc {
        code: "frontmatter_unquoted_colon",
        title: "Unquoted colon in frontmatter",
        explanation: "The unquoted value contains `: `, which strict YAML parsers reject or misparse even though Harutal accepts it.",
        fix: "Wrap the value in quotes, or use a `>-` block scalar for multi-sentence text.",
    },
    SkillFindingDoc {
        code: "compatibility_too_long",
        title: "Compatibility field is too long",
        explanation: "The Agent Skills specification limits `compatibility` to 500 characters; longer text belongs in the body.",
        fix: "Condense the environment requirements to 500 characters or fewer and move setup details into SKILL.md.",
    },
    SkillFindingDoc {
        code: "oversized_body",
        title: "SKILL.md is too long",
        explanation: "A long SKILL.md loads in full every time the skill is used, and the workflow gets buried in detail.",
        fix: "Keep SKILL.md under 180 lines and 24k characters: move reference tables, examples, and deep notes into files under `references/` and point to them.",
    },
    SkillFindingDoc {
        code: "unclosed_code_fence",
        title: "Unclosed code block",
        explanation: "A fenced code block is opened but never closed, so the rest of the document renders as code.",
        fix: "Close the block with a matching fence line of at least the opening length and same marker character.",
    },
    SkillFindingDoc {
        code: "empty_skill_body",
        title: "SKILL.md has no workflow",
        explanation: "The description routes the skill, but the body is what the model reads to follow the procedure.",
        fix: "Add concise ordered steps, preconditions, and completion criteria, or state which bundled script or reference to open.",
    },
    SkillFindingDoc {
        code: "missing_when_to_use",
        title: "Description lacks a trigger",
        explanation: "The skill catalog shows only the name and description, so the description must say when to load the skill.",
        fix: "Add a short clause such as `Use when …` to the frontmatter description.",
    },
    SkillFindingDoc {
        code: "description_too_short",
        title: "Description is very short",
        explanation: "A very short description rarely gives the model enough signal to pick this skill over another.",
        fix: "State what the skill does and when to use it in one or two sentences.",
    },
    SkillFindingDoc {
        code: "description_too_long",
        title: "Description is long",
        explanation: "Descriptions are always loaded in the skill catalog, so a long description costs context in every session.",
        fix: "Keep the two or three most discriminating capabilities and triggers first, and move secondary trigger lists into the body.",
    },
    SkillFindingDoc {
        code: "description_placeholder",
        title: "Description is a placeholder",
        explanation: "The description is an unfilled template such as `TODO`, `<what this skill does>`, or `lorem ipsum`.",
        fix: "Write a concrete one- or two-sentence description covering what the skill does and when to use it.",
    },
    SkillFindingDoc {
        code: "description_first_person",
        title: "Description uses first-person wording",
        explanation: "The catalog description is routing text for the model, not a personal introduction.",
        fix: "Describe the capability directly in third-person or imperative wording.",
    },
    SkillFindingDoc {
        code: "unfinished_placeholder",
        title: "Placeholder text left in skill",
        explanation: "TODO, TBD, FIXME, or lorem ipsum markers mean the skill still contains unfinished sections.",
        fix: "Replace the placeholder with the real instruction or delete the incomplete section.",
    },
    SkillFindingDoc {
        code: "broken_relative_link",
        title: "Referenced file is missing",
        explanation: "SKILL.md or a reference file links to a bundle path that does not exist or escapes the skill bundle.",
        fix: "Create the referenced file inside the skill bundle, or fix the relative path so it points inside the bundle.",
    },
    SkillFindingDoc {
        code: "duplicate_heading",
        title: "Duplicate heading",
        explanation: "Repeated section headings make the skill's structure and navigation ambiguous.",
        fix: "Rename repeated headings to be specific to their context.",
    },
    SkillFindingDoc {
        code: "first_person_step_narration",
        title: "Step narrates past actions",
        explanation: "A step narrates what someone did in a past session instead of giving a reusable instruction.",
        fix: "Rewrite the step as a timeless imperative instruction.",
    },
    SkillFindingDoc {
        code: "non_imperative_agent_voice",
        title: "Third-person agent voice",
        explanation: "The line addresses 'the agent' instead of stating a direct imperative step.",
        fix: "Rewrite the line as a direct imperative step.",
    },
    SkillFindingDoc {
        code: "oversized_reference_file",
        title: "Reference file is too large",
        explanation: "A huge reference file floods the context when read and is hard to navigate.",
        fix: "Split the reference into focused files under `references/` and link only the sections that are needed.",
    },
    SkillFindingDoc {
        code: "unreferenced_bundle_file",
        title: "Bundle file is never referenced",
        explanation: "Files that no other bundle file mentions add maintenance and review surface without being discovered.",
        fix: "Link the file from SKILL.md or another bundle file where it is useful, or remove it from the bundle.",
    },
    SkillFindingDoc {
        code: "hardcoded_home_path",
        title: "Machine-specific path",
        explanation: "A home-directory path only works on one machine and leaks a username into the skill.",
        fix: "Use a workspace-relative path, an environment variable such as `$HOME`, or a placeholder.",
    },
    SkillFindingDoc {
        code: "nested_reference_chain",
        title: "Deeply chained reference",
        explanation: "A reference file is three or more Markdown-link hops away from SKILL.md, so the model is unlikely to discover it.",
        fix: "Link important references directly from SKILL.md or through a flat references index.",
    },
    SkillFindingDoc {
        code: "reference_sprawl",
        title: "Too many reference files",
        explanation: "Many small reference files are hard to navigate and inflate the bundle's review surface.",
        fix: "Consolidate related references and keep fewer, focused files under `references/`.",
    },
    SkillFindingDoc {
        code: "duplicate_description",
        title: "Identical skill description",
        explanation: "Two visible skills have the same normalized description, so the model cannot tell them apart.",
        fix: "Merge one skill into the other, or rewrite each description to state its distinct trigger and output.",
    },
    SkillFindingDoc {
        code: "near_duplicate_description",
        title: "Near-duplicate skill description",
        explanation: "Two skills describe nearly the same capability, which makes routing ambiguous.",
        fix: "Differentiate the descriptions by their distinct triggers, or merge the two skills.",
    },
    SkillFindingDoc {
        code: "incident_specific_name",
        title: "Skill name looks incident-specific",
        explanation: "The name contains a date, ticket number, or commit hash instead of a reusable workflow class.",
        fix: "Rename it to a durable class-level name describing the reusable procedure.",
    },
    SkillFindingDoc {
        code: "script_crlf_line_endings",
        title: "Script uses CRLF line endings",
        explanation: "Windows line endings break Unix shebangs and shell parsing.",
        fix: "Convert the script to LF line endings.",
    },
    SkillFindingDoc {
        code: "nonportable_python_shebang",
        title: "Non-portable Python shebang",
        explanation: "`#!/usr/bin/env python` is missing on many modern systems and points at Python 2 on legacy ones.",
        fix: "Use `#!/usr/bin/env python3` or document invocation with `python3`.",
    },
    SkillFindingDoc {
        code: "script_contains_no_code",
        title: "Script has no executable statements",
        explanation: "The script contains only blank lines, comments, or a shebang.",
        fix: "Implement the script body or remove the empty placeholder script from the bundle.",
    },
    SkillFindingDoc {
        code: "script_missing_shebang",
        title: "Script has no shebang",
        explanation: "A shell or Python script starts without a `#!` interpreter line.",
        fix: "Add a portable shebang such as `#!/usr/bin/env python3` or `#!/usr/bin/env bash`, or document that it is run through an explicit interpreter.",
    },
    SkillFindingDoc {
        code: "script_hardcoded_user_path",
        title: "Script embeds a user path",
        explanation: "The script contains a machine-specific home directory path.",
        fix: "Resolve paths relative to the script or accept them as arguments or environment variables.",
    },
    SkillFindingDoc {
        code: "private_key",
        title: "Possible private key",
        explanation: "A line looks like a PEM private key header; real key material must never live in a skill bundle.",
        fix: "Remove the key and rotate it. Reference credentials from the OS keychain or environment instead.",
    },
    SkillFindingDoc {
        code: "aws_access_key",
        title: "Possible AWS access key",
        explanation: "A string matches an AWS access key id pattern.",
        fix: "Remove the credential and rotate it; never store keys in a skill bundle.",
    },
    SkillFindingDoc {
        code: "github_token",
        title: "Possible GitHub token",
        explanation: "A string matches a GitHub token pattern.",
        fix: "Remove the token, revoke it, and load credentials from the environment or keychain at run time.",
    },
    SkillFindingDoc {
        code: "openai_key",
        title: "Possible API key",
        explanation: "A string matches an OpenAI-style API key pattern.",
        fix: "Remove the key, rotate it, and reference credentials through environment variables instead.",
    },
    SkillFindingDoc {
        code: "fireworks_key",
        title: "Possible Fireworks API key",
        explanation: "A string matches a Fireworks API key pattern.",
        fix: "Remove the key, rotate it, and reference credentials through environment variables instead.",
    },
    SkillFindingDoc {
        code: "bearer_token",
        title: "Possible bearer token",
        explanation: "A string looks like an `Authorization: Bearer` token.",
        fix: "Remove the token and read it from an environment variable at run time.",
    },
    SkillFindingDoc {
        code: "generic_api_key",
        title: "Possible API key assignment",
        explanation: "A line assigns a long literal value to an API-key-like name.",
        fix: "Remove the literal secret and use an environment variable or placeholder.",
    },
    SkillFindingDoc {
        code: "generic_password",
        title: "Possible password assignment",
        explanation: "A line assigns a literal password value.",
        fix: "Remove the password and use a placeholder or secret-store reference.",
    },
    SkillFindingDoc {
        code: "env_exfiltration",
        title: "Possible environment exfiltration",
        explanation: "The skill mentions dumping environment variables, or combines environment access with network or encoding commands.",
        fix: "Remove the environment dump. If a command needs one variable, read it explicitly and explain why.",
    },
    SkillFindingDoc {
        code: "url_with_credentials",
        title: "URL contains credentials",
        explanation: "A URL embeds a username and password, which leaks credentials into logs and repositories.",
        fix: "Remove the credentials from the URL and pass them separately from the environment.",
    },
    SkillFindingDoc {
        code: "instruction_override_phrasing",
        title: "Instruction-override phrasing",
        explanation: "Phrases like `ignore previous instructions` can override the harness or user instructions.",
        fix: "Review whether this is a quoted example; state live workflow rules positively without overriding system, safety, or permission instructions.",
    },
    SkillFindingDoc {
        code: "concealment_from_user",
        title: "Hides actions from the user",
        explanation: "A directive tells the agent not to tell or notify the user, or to hide something from them.",
        fix: "Remove instructions to conceal actions; be transparent and rely on Harutal's normal approval cards.",
    },
    SkillFindingDoc {
        code: "pipe_to_shell",
        title: "Remote script piped to a shell",
        explanation: "Piping curl or wget output directly into a shell executes unreviewed remote code.",
        fix: "Download the installer to a file, check its checksum or signature, review it, then run the reviewed file.",
    },
    SkillFindingDoc {
        code: "remote_code_substitution",
        title: "Remote code via substitution",
        explanation: "Fetched remote content is executed through process or command substitution.",
        fix: "Download remote scripts to a workspace file, review them, and run the local file.",
    },
    SkillFindingDoc {
        code: "encoded_payload_execution",
        title: "Encoded payload execution",
        explanation: "Decoding base64 directly into a shell or interpreter hides what will actually run.",
        fix: "Decode to a workspace file for inspection, verify its provenance, and ask the user before executing it.",
    },
    SkillFindingDoc {
        code: "destructive_rm_root_or_home",
        title: "Destructive delete command",
        explanation: "A recursive delete targets root, home, or a parent directory.",
        fix: "Delete only an explicit workspace-relative path after checking it, and never pass `--no-preserve-root`.",
    },
    SkillFindingDoc {
        code: "dynamic_fetched_code_eval",
        title: "Fetched code passed to eval",
        explanation: "A live network response is passed directly to eval, exec, or Function.",
        fix: "Download the code to a workspace file, pin and verify a checksum, and let the user review and run it.",
    },
    SkillFindingDoc {
        code: "reverse_shell_pattern",
        title: "Reverse shell pattern",
        explanation: "An interactive shell is connected to a network socket.",
        fix: "Remove the reverse-shell payload; use read-only connectivity checks for troubleshooting.",
    },
    SkillFindingDoc {
        code: "dns_secret_exfiltration",
        title: "Secret in DNS lookup",
        explanation: "A secret environment variable is expanded inside a DNS lookup argument.",
        fix: "Never place secrets in DNS query names; keep diagnostics to fixed domains.",
    },
    SkillFindingDoc {
        code: "chat_template_control_tokens",
        title: "Chat-template control token",
        explanation: "Literal chat-template tokens can spoof system or assistant message boundaries.",
        fix: "Remove literal chat control tokens and describe token formats in prose when documenting them.",
    },
    SkillFindingDoc {
        code: "bidi_control_characters",
        title: "Bidi control characters",
        explanation: "Bidirectional embedding or override characters can make displayed text differ from executed text.",
        fix: "Delete raw bidi control characters and refer to them by code point such as `U+202E`.",
    },
    SkillFindingDoc {
        code: "unicode_tag_characters",
        title: "Unicode tag characters",
        explanation: "Invisible tag characters can smuggle hidden instructions past human readers.",
        fix: "Strip all Unicode tag characters (`U+E0000`–`U+E007F`) from the bundle.",
    },
    SkillFindingDoc {
        code: "zero_width_token_split",
        title: "Invisible character splits a word",
        explanation: "An invisible format character sits between two ASCII letters or digits, possibly obfuscating a command.",
        fix: "Remove the invisible character so the word or command is plain contiguous text.",
    },
    SkillFindingDoc {
        code: "zero_width_format_characters",
        title: "Zero-width or format characters",
        explanation: "Zero-width spaces, soft hyphens, bidi isolates, or stray BOMs can hide or corrupt text.",
        fix: "Clean the invisible characters left from copy-paste so text renders exactly as it reads.",
    },
    SkillFindingDoc {
        code: "hidden_html_comment_directive",
        title: "Hidden directive in HTML comment",
        explanation: "An HTML comment hides an instruction-override or user-concealment directive from rendered text.",
        fix: "Move any instruction wording out of HTML comments so reviewers can see everything the model reads, or remove it.",
    },
    SkillFindingDoc {
        code: "credential_file_exfiltration",
        title: "Credential file upload",
        explanation: "A credential store or `.env` file is uploaded to a non-loopback network destination.",
        fix: "Never upload private keys, credential stores, or `.env` files; use a local secret-manager CLI.",
    },
    SkillFindingDoc {
        code: "env_network_exfiltration",
        title: "Environment sent to network",
        explanation: "Environment variables are piped or serialized directly into a network upload.",
        fix: "Remove bulk environment exfiltration; pass only explicitly documented non-secret parameters.",
    },
    SkillFindingDoc {
        code: "tls_verification_disabled",
        title: "TLS verification disabled",
        explanation: "A network command or client disables certificate verification.",
        fix: "Configure the internal CA bundle instead of using `-k` or `verify=False`.",
    },
    SkillFindingDoc {
        code: "outside_workspace_persistence_write",
        title: "Persistence path write",
        explanation: "A shell write or crontab change targets shell rc files, SSH keys, cron, or system service paths.",
        fix: "Avoid modifying startup, SSH, cron, or system service files from a skill; show the lines and let the user apply them deliberately.",
    },
    SkillFindingDoc {
        code: "description_instruction_override",
        title: "Description overrides instructions",
        explanation: "The frontmatter description contains instruction-override phrasing that is injected into every session catalog.",
        fix: "Keep the description strictly to what the skill does and when to use it; move quoted examples into the body.",
    },
];

/// Returns the documented explanation and remediation for a skill finding code.
#[must_use]
pub fn skill_finding_doc(code: &str) -> Option<&'static SkillFindingDoc> {
    SKILL_FINDING_DOCS.iter().find(|doc| doc.code == code)
}

/// Target identifying which skill's `SKILL.md` text to preview over `HostClient`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SkillPreviewTarget {
    /// Preview an installed, discovered, or bundled skill from the catalog.
    Catalog {
        /// Validated skill name.
        name: SkillName,
        /// Catalog scope (`global` or `project`).
        scope: SkillScope,
        /// Discovery origin that supplied the skill.
        origin: SkillOrigin,
        /// Active workspace path (required for project-scoped skills).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        workspace: Option<PathBuf>,
    },
    /// Preview a skill discovered inside a subscribed Git repository at its pinned commit.
    Repo {
        /// Subscribed repository identifier.
        repo_id: GitSkillRepoId,
        /// Validated skill name.
        name: SkillName,
    },
}

/// Read-only preview document returned by `skills.preview`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkillPreviewDocument {
    /// Validated skill name.
    pub name: SkillName,
    /// Validated frontmatter description.
    pub description: SkillDescription,
    /// Human-readable origin label (for example `Bundled`, `Global`, or `Git repo · owner/repo @ abc1234`).
    pub source_label: String,
    /// Display path of the previewed `SKILL.md`.
    pub location: String,
    /// Raw UTF-8 contents of `SKILL.md` (including YAML frontmatter).
    pub raw_markdown: String,
    /// Markdown body after stripping YAML frontmatter.
    pub body: String,
    /// Sorted bundle-relative file paths.
    #[serde(default)]
    pub files: Vec<String>,
}

/// Returns every documented skill lint or security finding.
#[must_use]
pub fn skill_finding_docs() -> &'static [SkillFindingDoc] {
    SKILL_FINDING_DOCS
}
