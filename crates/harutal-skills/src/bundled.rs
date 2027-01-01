//! Embedded bundled skills.

use std::path::PathBuf;

use crate::error::SkillError;
use crate::frontmatter::{ParsedSkill, parse_skill_md};

/// Name of the bundled authoring skill.
pub const BUNDLED_WRITING_FOR_AGENTS_NAME: &str = "writing-for-agents";

/// Returns the embedded `writing-for-agents` `SKILL.md` text.
#[must_use]
pub fn bundled_writing_for_agents() -> &'static str {
    include_str!("../bundled/writing-for-agents/SKILL.md")
}

/// Returns the deterministic virtual directory path for the bundled skill.
#[must_use]
pub fn bundled_skill_dir() -> PathBuf {
    PathBuf::from("<bundled>").join(BUNDLED_WRITING_FOR_AGENTS_NAME)
}

/// Parses the embedded `writing-for-agents` skill.
///
/// # Errors
///
/// Returns [`SkillError::InvalidFrontmatter`] when the embedded skill frontmatter is invalid.
pub fn parse_bundled_skill() -> Result<ParsedSkill, SkillError> {
    parse_skill_md(
        bundled_writing_for_agents(),
        Some(BUNDLED_WRITING_FOR_AGENTS_NAME),
    )
}
