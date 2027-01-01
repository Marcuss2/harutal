//! Agent Skills discovery, validation, security scanning, suggestions, trust, Trash, and Git registries (ADRs 0005, 0013, 0023).
//!
//! This crate owns the post-v1 skills backend engine: strict `SKILL.md` frontmatter parsing,
//! safe bundle validation with symlink and size protections, secret scanning, advisory linting,
//! workspace trust ledgers, pending suggestion storage, recoverable Trash, append-only approval
//! and install ledgers, root discovery with precedence, and pinned Git repository installs.

pub mod bundle;
pub mod bundled;
pub mod discovery;
pub mod error;
pub mod frontmatter;
pub mod ledger;
pub mod linter;
pub mod registry;
pub mod scanner;
pub mod suggestions;
pub mod trash;
pub mod trust;

mod fsutil;

pub use bundled::{BUNDLED_WRITING_FOR_AGENTS_NAME, bundled_skill_dir, bundled_writing_for_agents};
pub use discovery::{LoadedSkill, SkillsEngine, validate_and_scan_bundle};
pub use error::SkillError;
pub use ledger::{SkillApprovalAction, SkillApprovalRecord, SkillInstallRecord, SkillLedger};
pub use registry::{GitRepoSkillProvider, SkillRegistryProvider};
pub use suggestions::PendingSuggestionsStore;
pub use trash::TrashStore;
pub use trust::{WorkspaceTrustLedger, canonical_workspace_path};

#[cfg(test)]
mod tests;
