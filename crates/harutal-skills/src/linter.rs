//! Advisory linter for skill documents and descriptions (never blocks promotion).

use std::collections::BTreeSet;

use harutal_core::skills::{
    SkillDescription, SkillLintFinding, SkillLintSeverity, SkillName, SkillScope,
};

use crate::bundle::ValidatedBundle;
use crate::frontmatter::ParsedSkill;

/// Maximum recommended `SKILL.md` body lines.
pub const MAX_BODY_LINES: usize = 180;
/// Maximum recommended reference files under `references/`.
pub const MAX_REFERENCE_FILES: usize = 60;
/// Jaccard threshold for near-duplicate descriptions.
pub const NEAR_DUPLICATE_THRESHOLD: f64 = 0.85;

/// Runs advisory lints for one parsed skill and its validated bundle.
#[must_use]
pub fn lint_skill(parsed: &ParsedSkill, bundle: &ValidatedBundle) -> Vec<SkillLintFinding> {
    let mut findings = parsed.warnings.clone();
    let line_count = parsed.body.lines().count();
    if line_count > MAX_BODY_LINES {
        findings.push(SkillLintFinding {
            code: "oversized_body".to_owned(),
            severity: SkillLintSeverity::Warning,
            message: format!(
                "SKILL.md is {line_count} lines long — keeping it under {MAX_BODY_LINES} lines works best."
            ),
            path: Some("SKILL.md".to_owned()),
        });
    }
    let description = parsed.frontmatter.description.to_string();
    let combined = format!("{description}\n{}", parsed.body).to_lowercase();
    let has_cue = ["when to use", "use when", "when asked"]
        .iter()
        .any(|cue| combined.contains(cue));
    if !has_cue {
        findings.push(SkillLintFinding {
            code: "missing_when_to_use".to_owned(),
            severity: SkillLintSeverity::Info,
            message: "Add a short note explaining when Harutal should use this skill.".to_owned(),
            path: Some("SKILL.md".to_owned()),
        });
    }
    let reference_count = bundle
        .files
        .iter()
        .filter(|file| file.relative_path.starts_with("references/"))
        .count();
    if reference_count > MAX_REFERENCE_FILES {
        findings.push(SkillLintFinding {
            code: "reference_sprawl".to_owned(),
            severity: SkillLintSeverity::Warning,
            message: format!(
                "This skill includes {reference_count} reference files (keeping it under {MAX_REFERENCE_FILES} is recommended)."
            ),
            path: Some("references".to_owned()),
        });
    }
    findings
}

/// Finds near-duplicate descriptions across loaded skills.
#[must_use]
pub fn lint_duplicate_descriptions(
    skills: &[(SkillName, SkillScope, SkillDescription)],
) -> Vec<SkillLintFinding> {
    let mut findings = Vec::new();
    for (left_index, left) in skills.iter().enumerate() {
        for right in skills.iter().skip(left_index + 1) {
            if descriptions_are_similar(left.2.as_ref(), right.2.as_ref()) {
                findings.push(SkillLintFinding {
                    code: "near_duplicate_description".to_owned(),
                    severity: SkillLintSeverity::Warning,
                    message: format!(
                        "Skills `{}` ({}) and `{}` ({}) have very similar descriptions, which may make it harder to pick the right one.",
                        left.0, left.1, right.0, right.1
                    ),
                    path: None,
                });
            }
        }
    }
    findings
}

fn descriptions_are_similar(left: &str, right: &str) -> bool {
    let left_normalized = normalize_text(left);
    let right_normalized = normalize_text(right);
    if left_normalized == right_normalized {
        return true;
    }
    let left_tokens = token_set(left);
    let right_tokens = token_set(right);
    let union_count = left_tokens.union(&right_tokens).count();
    if union_count == 0 {
        return true;
    }
    let intersection_count = left_tokens.intersection(&right_tokens).count();
    let similarity = intersection_count as f64 / union_count as f64;
    similarity >= NEAR_DUPLICATE_THRESHOLD
}

fn normalize_text(text: &str) -> String {
    text.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}

fn token_set(text: &str) -> BTreeSet<String> {
    text.to_lowercase()
        .split(|ch: char| !ch.is_alphanumeric())
        .filter(|token| !token.is_empty())
        .map(str::to_owned)
        .collect()
}
