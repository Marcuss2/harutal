//! Secret and content security scanner for skill bundles.

use std::collections::BTreeSet;
use std::sync::LazyLock;

use harutal_core::skills::SkillScanFinding;
use regex::Regex;

use crate::bundle::{
    MAX_TOTAL_BUNDLE_BYTES, ValidatedBundle, read_file_no_follow, validate_bundle_with_name,
};
use crate::error::SkillError;

struct ScanPattern {
    code: &'static str,
    regex: Regex,
    message: &'static str,
    blocking: bool,
}

static PATTERNS: LazyLock<Vec<ScanPattern>> = LazyLock::new(build_patterns);

#[expect(
    clippy::expect_used,
    reason = "static scanner regex patterns are valid"
)]
fn build_patterns() -> Vec<ScanPattern> {
    let raw: [(&'static str, &'static str, &'static str, bool); 14] = [
        (
            "private_key",
            r"-----BEGIN [A-Z0-9 ]*PRIVATE KEY-----",
            "possible private key header",
            true,
        ),
        (
            "aws_access_key",
            r"\bAKIA[0-9A-Z]{16}\b",
            "possible AWS access key id",
            true,
        ),
        (
            "github_token",
            r"\b(?:gh[pousr]_[A-Za-z0-9]{20,}|github_pat_[A-Za-z0-9_]{20,})\b",
            "possible GitHub token",
            true,
        ),
        (
            "openai_key",
            r"\bsk-(?:proj-)?[A-Za-z0-9_-]{20,}\b",
            "possible OpenAI API key",
            true,
        ),
        (
            "fireworks_key",
            r"\bfw_[A-Za-z0-9]{20,}\b",
            "possible Fireworks API key",
            true,
        ),
        (
            "bearer_token",
            r"(?i)\bbearer\s+[A-Za-z0-9._-]{20,}",
            "possible bearer token",
            true,
        ),
        (
            "generic_api_key",
            r#"(?i)api[_-]?key\s*[:=]\s*["']?[A-Za-z0-9._-]{16,}"#,
            "possible generic API key assignment",
            true,
        ),
        (
            "generic_password",
            r#"(?i)password\s*[:=]\s*["']?[A-Za-z0-9._!@#$%^&*+/=-]{8,}"#,
            "possible password assignment",
            true,
        ),
        (
            "env_exfiltration",
            r"(?i)\bprintenv\b",
            "environment dump command mentioned (review for exfiltration context)",
            false,
        ),
        (
            "env_exfiltration",
            r"(?i)\benv\s*\|",
            "environment dump pipeline mentioned (review for exfiltration context)",
            false,
        ),
        (
            "env_exfiltration",
            r"(?is)(?:process\.env|os\.environ).{0,240}(?:curl|wget|https?://|base64)",
            "possible environment exfiltration combined with network or encoding",
            true,
        ),
        (
            "env_exfiltration",
            r"(?i)\b(?:curl|wget)\b[^\n]*\$(?:API_KEY|TOKEN|SECRET|PASSWORD|ACCESS_KEY)",
            "possible secret environment variable sent to a network client",
            true,
        ),
        (
            "env_exfiltration",
            r"(?is)(?:curl|wget).{0,160}(?:process\.env|os\.environ)",
            "possible environment exfiltration through a network client",
            true,
        ),
        (
            "url_with_credentials",
            r"(?i)\b[a-z][a-z0-9+.-]*://[^/\s:@]+:[^/\s@]+@[^\s]+",
            "URL contains embedded credentials",
            true,
        ),
    ];
    raw.iter()
        .map(|(code, pattern, message, blocking)| ScanPattern {
            code,
            regex: Regex::new(pattern).expect("valid scanner regex"),
            message,
            blocking: *blocking,
        })
        .collect()
}

/// Scans one text blob and returns deterministic findings (never including matched secret values).
#[must_use]
pub fn scan_text(path_label: &str, text: &str) -> Vec<SkillScanFinding> {
    let mut findings = Vec::new();
    let mut seen_codes = BTreeSet::new();
    for pattern in PATTERNS.iter() {
        if pattern.regex.is_match(text) && seen_codes.insert(pattern.code) {
            findings.push(SkillScanFinding {
                code: pattern.code.to_owned(),
                blocking: pattern.blocking,
                message: pattern.message.to_owned(),
                path: Some(path_label.to_owned()),
            });
        }
    }
    findings
}

/// Validates and scans a bundle root on disk.
///
/// # Errors
///
/// Returns a [`SkillError`] when bundle validation or file reading fails.
pub fn scan_bundle(root: &std::path::Path) -> Result<Vec<SkillScanFinding>, SkillError> {
    let bundle = validate_bundle_with_name(root, None)?;
    scan_validated_bundle(&bundle)
}

/// Scans every validated bundle file and returns combined findings.
///
/// # Errors
///
/// Returns [`SkillError::Io`] or bundle errors if a file cannot be read safely.
pub fn scan_validated_bundle(
    bundle: &ValidatedBundle,
) -> Result<Vec<SkillScanFinding>, SkillError> {
    let mut findings = Vec::new();
    for file in &bundle.files {
        let path = bundle.root.join(&file.relative_path);
        let bytes = read_file_no_follow(&path, MAX_TOTAL_BUNDLE_BYTES)?;
        let text = String::from_utf8_lossy(&bytes);
        findings.extend(scan_text(&file.relative_path, &text));
    }
    Ok(findings)
}

/// Returns [`SkillError::SecretScanBlocked`] when any finding is blocking.
///
/// # Errors
///
/// Returns [`SkillError::SecretScanBlocked`] with all blocking findings.
pub fn ensure_scan_passes(findings: &[SkillScanFinding]) -> Result<(), SkillError> {
    let blocking: Vec<SkillScanFinding> = findings
        .iter()
        .filter(|finding| finding.blocking)
        .cloned()
        .collect();
    if blocking.is_empty() {
        Ok(())
    } else {
        Err(SkillError::SecretScanBlocked { findings: blocking })
    }
}
