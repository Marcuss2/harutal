//! Advisory linter for skill documents and descriptions (never blocks promotion).

use std::collections::{BTreeMap, BTreeSet};
use std::sync::LazyLock;

use harutal_core::skills::{
    SkillDescription, SkillLintFinding, SkillLintSeverity, SkillName, SkillScope,
};
use regex::Regex;

use crate::bundle::{MAX_TOTAL_BUNDLE_BYTES, ValidatedBundle, read_file_no_follow};
use crate::frontmatter::ParsedSkill;

/// Maximum recommended `SKILL.md` body lines.
pub const MAX_BODY_LINES: usize = 180;
/// Maximum recommended `SKILL.md` body characters.
pub const MAX_BODY_CHARS: usize = 24_000;
/// Maximum recommended reference files under `references/`.
pub const MAX_REFERENCE_FILES: usize = 60;
/// Maximum recommended lines for a single reference file.
pub const MAX_REFERENCE_FILE_LINES: usize = 2_000;
/// Maximum recommended bytes for a single reference file.
pub const MAX_REFERENCE_FILE_BYTES: u64 = 100 * 1024;
/// Minimum recommended characters for a catalog description.
pub const MIN_DESCRIPTION_CHARS: usize = 40;
/// Maximum recommended characters for a catalog description.
pub const MAX_DESCRIPTION_CHARS: usize = 500;
/// Jaccard threshold for near-duplicate descriptions.
pub const NEAR_DUPLICATE_THRESHOLD: f64 = 0.85;
/// Minimum shared-token overlap for near-duplicate descriptions.
pub const NEAR_DUPLICATE_OVERLAP: f64 = 0.90;
/// Minimum content tokens before near-duplicate comparison runs.
pub const MIN_DESCRIPTION_TOKENS: usize = 4;
/// Maximum duplicate headings reported per file.
const MAX_DUPLICATE_HEADINGS: usize = 10;
/// Maximum unreferenced bundle files reported per bundle.
const MAX_UNREFERENCED_FILES: usize = 10;

static PLACEHOLDER_RE: LazyLock<Regex> = LazyLock::new(|| {
    #[expect(clippy::expect_used, reason = "static placeholder regex is valid")]
    Regex::new(r"\b(?:TODO|TBD|FIXME)\b").expect("valid placeholder regex")
});
static PLACEHOLDER_CI_RE: LazyLock<Regex> = LazyLock::new(|| {
    #[expect(clippy::expect_used, reason = "static placeholder regex is valid")]
    Regex::new(r"(?i)\b(?:lorem ipsum|to be determined|placeholder text)\b|\bfill in this (?:section|placeholder)\b")
        .expect("valid placeholder regex")
});
static LINK_INLINE_RE: LazyLock<Regex> = LazyLock::new(|| {
    #[expect(clippy::expect_used, reason = "static link regex is valid")]
    Regex::new(r"\]\(\s*(<[^>\n]*>|[^)\s]+)").expect("valid link regex")
});
static LINK_REF_DEF_RE: LazyLock<Regex> = LazyLock::new(|| {
    #[expect(clippy::expect_used, reason = "static link regex is valid")]
    Regex::new(r"^\s*\[[^\]]+\]:\s*(\S+)").expect("valid link regex")
});
static HTML_LINK_RE: LazyLock<Regex> = LazyLock::new(|| {
    #[expect(clippy::expect_used, reason = "static link regex is valid")]
    Regex::new(r#"(?i)(?:href|src)\s*=\s*["']([^"']+)["']"#).expect("valid link regex")
});
static SCHEME_RE: LazyLock<Regex> = LazyLock::new(|| {
    #[expect(clippy::expect_used, reason = "static scheme regex is valid")]
    Regex::new(r"^[A-Za-z][A-Za-z0-9+.-]*:").expect("valid scheme regex")
});
static HOME_PATH_RE: LazyLock<Regex> = LazyLock::new(|| {
    #[expect(clippy::expect_used, reason = "static home path regex is valid")]
    Regex::new(r"(?:/home/[A-Za-z0-9._-]+|/Users/[A-Za-z0-9._-]+|C:\\Users\\[A-Za-z0-9._-]+)")
        .expect("valid home path regex")
});
static ROOT_PATH_RE: LazyLock<Regex> = LazyLock::new(|| {
    #[expect(clippy::expect_used, reason = "static root path regex is valid")]
    Regex::new(r"(?:\./)?(?:references|scripts|assets)/[^\s`<>()\[\]]+")
        .expect("valid root path regex")
});
static HEADING_RE: LazyLock<Regex> = LazyLock::new(|| {
    #[expect(clippy::expect_used, reason = "static heading regex is valid")]
    Regex::new(r"^ {0,3}(#{1,6})(?:[ \t]+(.*))?$").expect("valid heading regex")
});
static LIST_ITEM_RE: LazyLock<Regex> = LazyLock::new(|| {
    #[expect(clippy::expect_used, reason = "static list regex is valid")]
    Regex::new(r"^\s*(?:[-*+]|\d+[.)])\s+(.*)$").expect("valid list regex")
});
static AGENT_VOICE_RE: LazyLock<Regex> = LazyLock::new(|| {
    #[expect(clippy::expect_used, reason = "static voice regex is valid")]
    Regex::new(r"(?i)^the (?:agent|assistant|model|llm) (?:should|must|can|will)\b")
        .expect("valid voice regex")
});
static FIRST_PERSON_STEP_RE: LazyLock<Regex> = LazyLock::new(|| {
    #[expect(clippy::expect_used, reason = "static voice regex is valid")]
    Regex::new(r"^(?:I|We) (?:ran|checked|tried|tested|created|wrote|fixed|found|decided|asked|used|then)\b")
        .expect("valid voice regex")
});
static DESC_FIRST_PERSON_RE: LazyLock<Regex> = LazyLock::new(|| {
    #[expect(clippy::expect_used, reason = "static voice regex is valid")]
    Regex::new(r"(?i)\b(my|mine|we|our|ours|me)\b").expect("valid voice regex")
});
static DESC_FIRST_PERSON_I_RE: LazyLock<Regex> = LazyLock::new(|| {
    #[expect(clippy::expect_used, reason = "static voice regex is valid")]
    Regex::new(r"\bI\b").expect("valid voice regex")
});
static SHEBANG_ENV_RE: LazyLock<Regex> = LazyLock::new(|| {
    #[expect(clippy::expect_used, reason = "static shebang regex is valid")]
    Regex::new(r"^#!\s*/usr/bin/env\s+(\S+)").expect("valid shebang regex")
});
static SHEBANG_USR_RE: LazyLock<Regex> = LazyLock::new(|| {
    #[expect(clippy::expect_used, reason = "static shebang regex is valid")]
    Regex::new(r"^#!\s*/usr/bin/(python\S*)").expect("valid shebang regex")
});

const DESCRIPTION_PLACEHOLDERS: &[&str] = &[
    "todo",
    "tbd",
    "fixme",
    "description",
    "skill description",
    "my skill",
    "test",
    "test skill",
    "placeholder",
    "untitled",
    "a skill",
    "sample description",
];

const DESCRIPTION_STOPWORDS: &[&str] = &[
    "a", "an", "the", "use", "used", "using", "when", "this", "that", "skill", "to", "for", "and",
    "or", "of", "in", "on", "with", "by", "from", "as", "is", "are", "be", "can", "helps", "help",
    "allow", "allows", "tasks", "task",
];

/// Runs advisory lints for one parsed skill and its validated bundle.
#[must_use]
pub fn lint_skill(parsed: &ParsedSkill, bundle: &ValidatedBundle) -> Vec<SkillLintFinding> {
    let mut findings = parsed.warnings.clone();
    let body = parsed.body.as_str();
    let bundle_texts = load_bundle_texts(bundle);
    let bundle_paths: BTreeSet<&str> = bundle
        .files
        .iter()
        .map(|file| file.relative_path.as_str())
        .collect();
    let description = parsed.frontmatter.description.to_string();

    lint_frontmatter(
        &description,
        parsed.frontmatter.compatibility.as_deref(),
        parsed.frontmatter.disable_model_invocation,
        &mut findings,
    );
    lint_body_shape(body, &mut findings);
    lint_placeholders(parsed, body, &mut findings);
    let links = lint_links(body, bundle, &bundle_paths, &bundle_texts, &mut findings);
    lint_headings(body, &mut findings);
    lint_voice(body, &mut findings);
    lint_bundle_files(bundle, &bundle_texts, &bundle_paths, &links, &mut findings);
    lint_scripts(&bundle_texts, &mut findings);
    lint_incident_specific_name(parsed.frontmatter.name.as_ref(), &mut findings);
    findings
}

fn push_finding(
    findings: &mut Vec<SkillLintFinding>,
    code: &str,
    severity: SkillLintSeverity,
    message: String,
    path: Option<String>,
) {
    findings.push(SkillLintFinding {
        code: code.to_owned(),
        severity,
        message,
        path,
    });
}

fn lint_frontmatter(
    description: &str,
    compatibility: Option<&str>,
    disable_model_invocation: bool,
    findings: &mut Vec<SkillLintFinding>,
) {
    let trimmed = description.trim();
    let lower = trimmed.to_lowercase();
    let description_placeholder = DESCRIPTION_PLACEHOLDERS.contains(&lower.as_str())
        || lower.contains("lorem ipsum")
        || (lower.contains("{{") && lower.contains("description") && lower.contains("}}"))
        || (trimmed.starts_with('<')
            && trimmed.ends_with('>')
            && ["what ", "describe", "description", "your "]
                .iter()
                .any(|prefix| lower.trim_start_matches('<').starts_with(prefix)))
        || lower.starts_with("todo:");
    if description_placeholder {
        push_finding(
            findings,
            "description_placeholder",
            SkillLintSeverity::Warning,
            "Description looks like an unfilled placeholder; state what the skill does and when to use it.".to_owned(),
            Some("SKILL.md".to_owned()),
        );
    }
    let chars = trimmed.chars().count();
    let non_ascii_alpha = trimmed
        .chars()
        .filter(|ch| ch.is_alphabetic() && !ch.is_ascii())
        .count();
    let alpha = trimmed.chars().filter(|ch| ch.is_alphabetic()).count();
    let mostly_non_latin = alpha > 0 && non_ascii_alpha * 2 > alpha;
    if !disable_model_invocation && !mostly_non_latin {
        if chars >= 1 && chars < MIN_DESCRIPTION_CHARS && !description_placeholder {
            push_finding(
                findings,
                "description_too_short",
                SkillLintSeverity::Info,
                format!(
                    "Description is {chars} characters; aim for at least {MIN_DESCRIPTION_CHARS} characters stating what the skill does and when to use it."
                ),
                Some("SKILL.md".to_owned()),
            );
        }
        if chars > MAX_DESCRIPTION_CHARS && chars <= 1024 {
            push_finding(
                findings,
                "description_too_long",
                SkillLintSeverity::Info,
                format!(
                    "Description is {chars} characters; keep it under {MAX_DESCRIPTION_CHARS} characters so routing cues survive catalog budgets."
                ),
                Some("SKILL.md".to_owned()),
            );
        }
    }
    let plain_description = strip_inline_code(trimmed);
    let plain_lower = collapse_whitespace(&plain_description).to_lowercase();
    let has_cue = [
        "use when",
        "use for",
        "used for",
        "use this skill when",
        "when to use",
        "when asked",
        "whenever",
        "invoke when",
        "invoke for",
        "activate when",
        "trigger when",
        "triggers on",
        "apply when",
        "useful for",
        "helps with",
        "help with",
        "helps to",
    ]
    .iter()
    .any(|cue| plain_lower.contains(cue))
        || [
            "the user",
            "a user",
            "you ",
            "working",
            "creating",
            "writing",
            "editing",
            "reviewing",
            "building",
            "debugging",
            "deploying",
            "running",
            "managing",
            "converting",
            "generating",
        ]
        .iter()
        .any(|subject| plain_lower.contains(&format!("when {subject}")));
    if !has_cue && !disable_model_invocation && !mostly_non_latin && !description_placeholder {
        push_finding(
            findings,
            "missing_when_to_use",
            SkillLintSeverity::Info,
            "Add a short note explaining when Harutal should use this skill.".to_owned(),
            Some("SKILL.md".to_owned()),
        );
    }
    if let Some(pronoun) = first_person_pronoun(&plain_description) {
        push_finding(
            findings,
            "description_first_person",
            SkillLintSeverity::Info,
            format!(
                "Description uses first-person wording (`{pronoun}`); describe the capability directly."
            ),
            Some("SKILL.md".to_owned()),
        );
    }
    if let Some(value) = compatibility {
        let count = value.trim().chars().count();
        if count > 500 {
            push_finding(
                findings,
                "compatibility_too_long",
                SkillLintSeverity::Warning,
                format!(
                    "The compatibility field is {count} characters, exceeding the specification's 500-character limit."
                ),
                Some("SKILL.md".to_owned()),
            );
        }
    }
}

fn first_person_pronoun(text: &str) -> Option<String> {
    for found in DESC_FIRST_PERSON_I_RE.find_iter(text) {
        let rest = &text[found.end()..];
        if !rest.starts_with('/') && !rest.starts_with('-') {
            return Some(found.as_str().to_owned());
        }
    }
    DESC_FIRST_PERSON_RE
        .find(text)
        .map(|found| found.as_str().to_owned())
}

fn lint_body_shape(body: &str, findings: &mut Vec<SkillLintFinding>) {
    let line_count = body.lines().count();
    let char_count = body.chars().count();
    if line_count > MAX_BODY_LINES || char_count > MAX_BODY_CHARS {
        push_finding(
            findings,
            "oversized_body",
            SkillLintSeverity::Warning,
            format!(
                "SKILL.md body is {line_count} lines and {char_count} characters — keep it under {MAX_BODY_LINES} lines and {MAX_BODY_CHARS} characters by moving depth into references/."
            ),
            Some("SKILL.md".to_owned()),
        );
    }
    if let Some(opener_line) = unclosed_code_fence(body) {
        push_finding(
            findings,
            "unclosed_code_fence",
            SkillLintSeverity::Warning,
            format!("Fenced code block opened at line {opener_line} in SKILL.md is never closed."),
            Some("SKILL.md".to_owned()),
        );
    }
    let prose = prose_lines(body);
    let mut rest = String::new();
    for (_, line) in &prose {
        let trimmed = line.trim();
        if trimmed.starts_with('#') {
            continue;
        }
        rest.push_str(trimmed);
        rest.push('\n');
    }
    let has_comment = body.contains("<!--") && body.contains("-->");
    let cleaned = if has_comment {
        strip_html_comments(&rest)
    } else {
        rest.clone()
    };
    let remaining = cleaned.trim();
    let remaining_chars = remaining.chars().count();
    let has_alpha = remaining.chars().any(char::is_alphanumeric);
    let has_fence = body.lines().any(|line| {
        let trimmed = line.trim_start();
        trimmed.starts_with("```") || trimmed.starts_with("~~~")
    });
    let has_pointer = remaining.contains("references/")
        || remaining.contains("scripts/")
        || remaining.contains("assets/")
        || remaining.contains("](")
        || remaining.contains('/')
        || remaining.contains("./");
    if (!has_alpha || remaining_chars < 20) && !has_fence && !has_pointer {
        push_finding(
            findings,
            "empty_skill_body",
            SkillLintSeverity::Warning,
            "SKILL.md body is empty or contains only headings, with no instructions or resource pointers."
                .to_owned(),
            Some("SKILL.md".to_owned()),
        );
    }
}

fn lint_placeholders(parsed: &ParsedSkill, body: &str, findings: &mut Vec<SkillLintFinding>) {
    let description = parsed.frontmatter.description.to_string();
    if let Some(found) = find_placeholder(&description) {
        push_finding(
            findings,
            "unfinished_placeholder",
            SkillLintSeverity::Warning,
            format!("Unfinished placeholder marker `{found}` found in description."),
            Some("SKILL.md".to_owned()),
        );
    }
    let mut reported = 0usize;
    for (line_no, line) in prose_lines(body) {
        let without_code = strip_inline_code(&line);
        if without_code.trim_start().starts_with('>') {
            continue;
        }
        if let Some(found) = find_placeholder(&without_code) {
            reported += 1;
            if reported <= 5 {
                push_finding(
                    findings,
                    "unfinished_placeholder",
                    SkillLintSeverity::Warning,
                    format!(
                        "Unfinished placeholder marker `{found}` found at line {line_no} in SKILL.md."
                    ),
                    Some("SKILL.md".to_owned()),
                );
            }
        }
    }
    if reported > 5 {
        push_finding(
            findings,
            "unfinished_placeholder",
            SkillLintSeverity::Warning,
            format!(
                "{} more placeholder markers found in SKILL.md.",
                reported - 5
            ),
            Some("SKILL.md".to_owned()),
        );
    }
}

fn find_placeholder(text: &str) -> Option<String> {
    PLACEHOLDER_RE
        .find(text)
        .or_else(|| PLACEHOLDER_CI_RE.find(text))
        .map(|found| found.as_str().to_owned())
}

/// Returns resolved bundle-relative link targets grouped by source file.
fn lint_links(
    body: &str,
    bundle: &ValidatedBundle,
    bundle_paths: &BTreeSet<&str>,
    bundle_texts: &BTreeMap<String, String>,
    findings: &mut Vec<SkillLintFinding>,
) -> BTreeMap<String, Vec<String>> {
    let mut links: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut markdown_files: Vec<String> = vec!["SKILL.md".to_owned()];
    markdown_files.extend(
        bundle
            .files
            .iter()
            .filter(|file| {
                file.relative_path.starts_with("references/")
                    && (file.relative_path.ends_with(".md")
                        || file.relative_path.ends_with(".markdown"))
            })
            .map(|file| file.relative_path.clone()),
    );
    for source in markdown_files {
        let text = if source == "SKILL.md" {
            body.to_owned()
        } else {
            bundle_texts.get(&source).cloned().unwrap_or_default()
        };
        let base_dir = source.rsplit_once('/').map_or("", |(dir, _)| dir);
        let mut targets = extract_link_targets(&text);
        if source == "SKILL.md" {
            for span in inline_code_spans(body) {
                let trimmed = span.trim();
                if ROOT_PATH_RE.is_match(trimmed) {
                    targets.push(trimmed.to_owned());
                }
            }
        }
        let mut seen = BTreeSet::new();
        for target in targets {
            let Some(cleaned) = normalize_link_target(&target) else {
                continue;
            };
            let candidates = link_resolution_candidates(base_dir, &cleaned);
            let resolved = candidates
                .iter()
                .flatten()
                .find(|candidate| bundle_paths.contains(candidate.as_str()));
            if let Some(path) = resolved {
                links.entry(source.clone()).or_default().push(path.clone());
                continue;
            }
            let escaped = candidates.iter().all(Option::is_none);
            let key = (source.clone(), cleaned.clone());
            if !seen.insert(key) {
                continue;
            }
            if escaped {
                push_finding(
                    findings,
                    "broken_relative_link",
                    SkillLintSeverity::Warning,
                    format!(
                        "{source} links to `{cleaned}`, which points outside the skill bundle."
                    ),
                    Some(source.clone()),
                );
            } else {
                push_finding(
                    findings,
                    "broken_relative_link",
                    SkillLintSeverity::Warning,
                    format!("{source} links to `{cleaned}`, which is not in this skill bundle."),
                    Some(source.clone()),
                );
            }
        }
    }
    links
}

fn link_resolution_candidates(base_dir: &str, target: &str) -> Vec<Option<String>> {
    let mut candidates = Vec::new();
    candidates.push(resolve_path(base_dir, target));
    if target.starts_with("references/")
        || target.starts_with("scripts/")
        || target.starts_with("assets/")
    {
        candidates.push(resolve_path("", target));
    }
    candidates
}

fn resolve_path(base_dir: &str, target: &str) -> Option<String> {
    let mut parts: Vec<&str> = Vec::new();
    if !target.starts_with('/') {
        for part in base_dir.split('/').filter(|part| !part.is_empty()) {
            parts.push(part);
        }
    }
    for part in target.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop()?;
            }
            other => parts.push(other),
        }
    }
    Some(parts.join("/"))
}

fn normalize_link_target(raw: &str) -> Option<String> {
    let mut target = raw.trim();
    if target.starts_with('<') && target.ends_with('>') && target.len() >= 2 {
        target = &target[1..target.len() - 1];
    }
    target = target.trim();
    if target.is_empty()
        || target.starts_with('#')
        || target.starts_with("//")
        || target.ends_with('/')
        || SCHEME_RE.is_match(target)
        || target
            .chars()
            .any(|ch| matches!(ch, '<' | '>' | '{' | '}' | '$' | '*' | '?'))
    {
        return None;
    }
    let cut = target.find(['?', '#']).unwrap_or(target.len());
    let trimmed = target[..cut].trim_end_matches(['.', ',', ';', ':', ')', ']']);
    if trimmed.is_empty() {
        return None;
    }
    Some(trimmed.to_owned())
}

fn extract_link_targets(text: &str) -> Vec<String> {
    let mut targets = Vec::new();
    for (_, line) in prose_lines(text) {
        let without_code = strip_inline_code(&line);
        for capture in LINK_INLINE_RE.captures_iter(&without_code) {
            if let Some(found) = capture.get(1) {
                targets.push(found.as_str().to_owned());
            }
        }
        if let Some(capture) = LINK_REF_DEF_RE.captures(&without_code)
            && let Some(found) = capture.get(1)
        {
            targets.push(found.as_str().to_owned());
        }
        for capture in HTML_LINK_RE.captures_iter(&without_code) {
            if let Some(found) = capture.get(1) {
                targets.push(found.as_str().to_owned());
            }
        }
    }
    targets
}

fn lint_headings(body: &str, findings: &mut Vec<SkillLintFinding>) {
    let mut top_level: BTreeSet<String> = BTreeSet::new();
    let mut full_paths: BTreeSet<Vec<(u8, String)>> = BTreeSet::new();
    let mut stack: Vec<(u8, String)> = Vec::new();
    let mut reported = 0usize;
    for (line_no, line) in prose_lines(body) {
        let Some(capture) = HEADING_RE.captures(&line) else {
            continue;
        };
        let level = capture.get(1).map_or(0, |m| m.as_str().len() as u8);
        let raw = capture.get(2).map_or("", |m| m.as_str()).trim();
        let heading = raw.trim_end_matches('#').trim().to_owned();
        let normalized = collapse_whitespace(&heading).to_lowercase();
        if normalized.is_empty() {
            continue;
        }
        while stack
            .last()
            .is_some_and(|(stack_level, _)| *stack_level >= level)
        {
            stack.pop();
        }
        stack.push((level, normalized.clone()));
        let repeated_top = level <= 2 && !top_level.insert(normalized.clone());
        let repeated_path = !full_paths.insert(stack.clone());
        if (repeated_top || repeated_path) && reported < MAX_DUPLICATE_HEADINGS {
            reported += 1;
            push_finding(
                findings,
                "duplicate_heading",
                SkillLintSeverity::Info,
                format!(
                    "Duplicate heading `{heading}` at line {line_no} in SKILL.md makes sections ambiguous."
                ),
                Some("SKILL.md".to_owned()),
            );
        }
    }
}

fn lint_voice(body: &str, findings: &mut Vec<SkillLintFinding>) {
    let mut first_person = 0usize;
    let mut agent_voice = 0usize;
    for (line_no, line) in prose_lines(body) {
        let trimmed = line.trim();
        if trimmed.starts_with('#') || trimmed.starts_with('>') {
            continue;
        }
        if agent_voice < 5 && AGENT_VOICE_RE.is_match(trimmed) {
            agent_voice += 1;
            push_finding(
                findings,
                "non_imperative_agent_voice",
                SkillLintSeverity::Info,
                format!(
                    "Line {line_no} addresses a third-person agent ('the agent should…') instead of stating a direct imperative step."
                ),
                Some("SKILL.md".to_owned()),
            );
        }
        let Some(item) = LIST_ITEM_RE.captures(&line) else {
            continue;
        };
        let Some(text) = item.get(1).map(|m| m.as_str()) else {
            continue;
        };
        if first_person < 5
            && let Some(found) = FIRST_PERSON_STEP_RE.find(text)
        {
            first_person += 1;
            push_finding(
                findings,
                "first_person_step_narration",
                SkillLintSeverity::Info,
                format!(
                    "Step at line {line_no} narrates past first-person actions (`{}`) instead of a reusable imperative step.",
                    found.as_str()
                ),
                Some("SKILL.md".to_owned()),
            );
        }
    }
}

fn lint_bundle_files(
    bundle: &ValidatedBundle,
    bundle_texts: &BTreeMap<String, String>,
    bundle_paths: &BTreeSet<&str>,
    links: &BTreeMap<String, Vec<String>>,
    findings: &mut Vec<SkillLintFinding>,
) {
    let mut linked: BTreeSet<String> = BTreeSet::new();
    for targets in links.values() {
        linked.extend(targets.iter().cloned());
    }
    let mut unreferenced = Vec::new();
    for file in &bundle.files {
        if file.relative_path == "SKILL.md" {
            continue;
        }
        if file.relative_path.starts_with("references/") {
            let text = bundle_texts
                .get(&file.relative_path)
                .map(String::as_str)
                .unwrap_or("");
            let lines = text.lines().count();
            if file.bytes > MAX_REFERENCE_FILE_BYTES || lines > MAX_REFERENCE_FILE_LINES {
                push_finding(
                    findings,
                    "oversized_reference_file",
                    SkillLintSeverity::Warning,
                    format!(
                        "Reference file {} is {} KiB ({lines} lines); split or index it so sections can be read on demand.",
                        file.relative_path,
                        file.bytes.div_ceil(1024)
                    ),
                    Some(file.relative_path.clone()),
                );
            }
        }
        if is_license_or_dotfile(&file.relative_path) {
            continue;
        }
        if !is_bundle_asset(&file.relative_path) {
            continue;
        }
        if linked.contains(&file.relative_path)
            || mentioned_in_other_files(file, bundle_texts, bundle)
        {
            continue;
        }
        unreferenced.push(file.relative_path.clone());
    }
    let total = unreferenced.len();
    for path in unreferenced.into_iter().take(MAX_UNREFERENCED_FILES) {
        push_finding(
            findings,
            "unreferenced_bundle_file",
            SkillLintSeverity::Info,
            format!(
                "`{path}` is not mentioned by any other bundle file — link to it or remove it so the bundle stays tight."
            ),
            Some(path),
        );
    }
    if total > MAX_UNREFERENCED_FILES {
        push_finding(
            findings,
            "unreferenced_bundle_file",
            SkillLintSeverity::Info,
            format!(
                "{} more bundle files are not referenced by any other file.",
                total - MAX_UNREFERENCED_FILES
            ),
            None,
        );
    }
    // Home-directory paths in SKILL.md and reference files.
    let mut home_paths: Vec<(String, String)> = Vec::new();
    if let Some(text) = bundle_texts.get("SKILL.md")
        && let Some(found) = HOME_PATH_RE.find(text)
    {
        home_paths.push(("SKILL.md".to_owned(), found.as_str().to_owned()));
    }
    for (path, text) in bundle_texts {
        if path == "SKILL.md" || !path.starts_with("references/") {
            continue;
        }
        if let Some(found) = HOME_PATH_RE.find(text) {
            home_paths.push((path.clone(), found.as_str().to_owned()));
        }
    }
    for (path, found) in home_paths {
        push_finding(
            findings,
            "hardcoded_home_path",
            SkillLintSeverity::Warning,
            format!(
                "`{path}` contains the machine-specific home path `{found}` — use a relative path or an environment variable."
            ),
            Some(path),
        );
    }

    lint_nested_reference_chains(links, bundle_paths, findings);

    let reference_count = bundle
        .files
        .iter()
        .filter(|file| file.relative_path.starts_with("references/"))
        .count();
    if reference_count > MAX_REFERENCE_FILES {
        push_finding(
            findings,
            "reference_sprawl",
            SkillLintSeverity::Warning,
            format!(
                "This skill includes {reference_count} reference files (keeping it under {MAX_REFERENCE_FILES} is recommended)."
            ),
            Some("references".to_owned()),
        );
    }
}

fn lint_nested_reference_chains(
    links: &BTreeMap<String, Vec<String>>,
    bundle_paths: &BTreeSet<&str>,
    findings: &mut Vec<SkillLintFinding>,
) {
    let mut distances: BTreeMap<String, usize> = BTreeMap::new();
    distances.insert("SKILL.md".to_owned(), 0);
    let mut frontier = vec!["SKILL.md".to_owned()];
    while !frontier.is_empty() {
        let mut next = Vec::new();
        for source in frontier {
            let Some(depth) = distances.get(&source).copied() else {
                continue;
            };
            for target in links.get(&source).into_iter().flatten() {
                if !is_markdown_path(target) || !bundle_paths.contains(target.as_str()) {
                    continue;
                }
                if !distances.contains_key(target) {
                    distances.insert(target.clone(), depth + 1);
                    next.push(target.clone());
                }
            }
        }
        frontier = next;
    }
    let mut reported = 0usize;
    for (path, depth) in distances {
        if depth >= 3 && path.starts_with("references/") && reported < 10 {
            reported += 1;
            push_finding(
                findings,
                "nested_reference_chain",
                SkillLintSeverity::Info,
                format!(
                    "Reference file {path} is {depth} Markdown-link hops away from SKILL.md; link important references directly from SKILL.md."
                ),
                Some(path),
            );
        }
    }
}

fn lint_scripts(bundle_texts: &BTreeMap<String, String>, findings: &mut Vec<SkillLintFinding>) {
    let script_paths: Vec<&str> = bundle_texts
        .keys()
        .map(String::as_str)
        .filter(|path| path.starts_with("scripts/"))
        .collect();
    for path in &script_paths {
        let path = *path;
        let Some(text) = bundle_texts.get(path) else {
            continue;
        };
        let file_name = path.rsplit('/').next().unwrap_or(path);
        let extension = file_name
            .rsplit_once('.')
            .map(|(_, ext)| ext.to_lowercase())
            .unwrap_or_default();
        let first_line = text.split('\n').next().unwrap_or("");
        if matches!(extension.as_str(), "ps1" | "bat" | "cmd") {
            continue;
        }
        let lines: Vec<&str> = text.split('\n').collect();
        let non_empty = lines.iter().filter(|line| !line.trim().is_empty()).count();
        let crlf = lines.iter().filter(|line| line.ends_with('\r')).count();
        let shell_like = matches!(
            extension.as_str(),
            "sh" | "bash" | "zsh" | "py" | "rb" | "pl"
        ) || first_line.starts_with("#!");
        if (first_line.starts_with("#!") && first_line.ends_with('\r'))
            || (crlf >= 5 && crlf * 2 > non_empty && shell_like)
        {
            push_finding(
                findings,
                "script_crlf_line_endings",
                SkillLintSeverity::Warning,
                format!(
                    "Script {path} uses CRLF line endings that break Unix shebangs or shell parsing; convert to LF."
                ),
                Some(path.to_owned()),
            );
        }
        if extension == "py" || first_line.contains("python") {
            let shebang = first_line.trim_end_matches('\r');
            if let Some(token) = python_shebang_token(shebang)
                && (token == "python" || token == "python2" || token.starts_with("python2."))
            {
                push_finding(
                    findings,
                    "nonportable_python_shebang",
                    SkillLintSeverity::Warning,
                    format!(
                        "Script {path} uses non-portable Python shebang '{shebang}'; use python3 explicitly."
                    ),
                    Some(path.to_owned()),
                );
            }
        }
        if let Some(comment) = script_comment_prefix(&extension) {
            let has_code = lines.iter().enumerate().any(|(index, line)| {
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    return false;
                }
                if index == 0 && trimmed.starts_with("#!") {
                    return false;
                }
                !trimmed.starts_with(comment)
            });
            if !has_code {
                push_finding(
                    findings,
                    "script_contains_no_code",
                    SkillLintSeverity::Warning,
                    format!(
                        "Script {path} contains no executable statements (only blank lines, comments, or a shebang)."
                    ),
                    Some(path.to_owned()),
                );
            }
        }
        if matches!(extension.as_str(), "py" | "sh" | "bash" | "zsh")
            && !first_line.starts_with("#!")
        {
            let imported = extension == "py"
                && script_paths.iter().any(|other| {
                    *other != path
                        && other.ends_with(".py")
                        && bundle_texts.get(*other).is_some_and(|other_text| {
                            let stem = file_name.trim_end_matches(".py");
                            other_text.contains(&format!("import {stem}"))
                                || other_text.contains(&format!("from {stem} import"))
                        })
                });
            if !imported {
                push_finding(
                    findings,
                    "script_missing_shebang",
                    SkillLintSeverity::Info,
                    format!("Script {path} has no '#!' interpreter line on line 1."),
                    Some(path.to_owned()),
                );
            }
        }
        for line in lines {
            let trimmed = line.trim_start();
            if trimmed.starts_with('#') || trimmed.starts_with("//") || trimmed.contains("://") {
                continue;
            }
            if let Some(found) = HOME_PATH_RE.find(line) {
                let candidate = found.as_str();
                if candidate.contains('$') || candidate.contains('{') {
                    continue;
                }
                let username = candidate
                    .trim_start_matches("/home/")
                    .trim_start_matches("/Users/")
                    .split('/')
                    .next()
                    .unwrap_or("");
                if matches!(
                    username.to_lowercase().as_str(),
                    "user"
                        | "username"
                        | "you"
                        | "yourname"
                        | "example"
                        | "sample"
                        | "test"
                        | "alice"
                        | "bob"
                        | "admin"
                        | "root"
                ) {
                    continue;
                }
                push_finding(
                    findings,
                    "script_hardcoded_user_path",
                    SkillLintSeverity::Info,
                    format!(
                        "Script {path} embeds a machine-specific user path '{candidate}'; resolve paths relative to the script or pass them as arguments."
                    ),
                    Some(path.to_owned()),
                );
                break;
            }
        }
    }
}

fn script_comment_prefix(extension: &str) -> Option<&'static str> {
    match extension {
        "py" | "sh" | "bash" | "zsh" | "rb" | "pl" => Some("#"),
        "js" | "mjs" | "cjs" | "ts" | "tsx" | "jsx" => Some("//"),
        _ => None,
    }
}

fn python_shebang_token(shebang: &str) -> Option<String> {
    if let Some(capture) = SHEBANG_ENV_RE.captures(shebang) {
        return capture.get(1).map(|found| found.as_str().to_owned());
    }
    let capture = SHEBANG_USR_RE.captures(shebang)?;
    capture.get(1).map(|found| found.as_str().to_owned())
}

fn lint_incident_specific_name(name: &str, findings: &mut Vec<SkillLintFinding>) {
    let lower = name.to_lowercase();
    let date_like = has_iso_date(&lower);
    let ticket_segment = lower.split('-').any(|segment| {
        (segment.len() >= 6 && segment.chars().all(|ch| ch.is_ascii_digit()))
            || ((segment.starts_with("pr")
                || segment.starts_with("issue")
                || segment.starts_with("bug"))
                && segment.chars().filter(|ch| ch.is_ascii_digit()).count() >= 3)
            || (segment.len() >= 12
                && segment.chars().all(|ch| ch.is_ascii_hexdigit())
                && segment.chars().any(|ch| ch.is_ascii_digit()))
    });
    if date_like || ticket_segment {
        push_finding(
            findings,
            "incident_specific_name",
            SkillLintSeverity::Info,
            format!(
                "Skill name `{name}` looks tied to a specific date, ticket, or commit rather than a reusable workflow class."
            ),
            Some("SKILL.md".to_owned()),
        );
    }
}

fn has_iso_date(name: &str) -> bool {
    let parts: Vec<&str> = name.split('-').collect();
    for window in parts.windows(3) {
        let [year, month, day] = [window[0], window[1], window[2]];
        if year.len() == 4
            && year.chars().all(|ch| ch.is_ascii_digit())
            && (year.starts_with("19") || year.starts_with("20"))
            && month.len() == 2
            && month.chars().all(|ch| ch.is_ascii_digit())
            && day.len() == 2
            && day.chars().all(|ch| ch.is_ascii_digit())
        {
            return true;
        }
    }
    false
}

fn is_markdown_path(path: &str) -> bool {
    path.ends_with(".md") || path.ends_with(".markdown")
}

fn is_license_or_dotfile(path: &str) -> bool {
    if path.split('/').any(|part| part.starts_with('.')) {
        return true;
    }
    let base = path.rsplit('/').next().unwrap_or(path);
    let upper = base.to_uppercase();
    upper.starts_with("LICENSE") || upper.starts_with("LICENCE") || upper.starts_with("COPYING")
}

fn is_bundle_asset(path: &str) -> bool {
    path.starts_with("references/") || path.starts_with("scripts/") || path.starts_with("assets/")
}

fn mentioned_in_other_files(
    file: &crate::bundle::BundleFile,
    bundle_texts: &BTreeMap<String, String>,
    bundle: &ValidatedBundle,
) -> bool {
    let path = file.relative_path.as_str();
    let base = path.rsplit('/').next().unwrap_or(path);
    let unique_basename = bundle
        .files
        .iter()
        .filter(|other| other.relative_path.rsplit('/').next().unwrap_or("") == base)
        .count()
        == 1;
    let parent_dirs: Vec<String> = {
        let mut dirs = Vec::new();
        let mut current = path;
        while let Some((parent, _)) = current.rsplit_once('/') {
            dirs.push(parent.to_owned());
            current = parent;
        }
        dirs
    };
    let stem = path
        .rsplit('/')
        .next()
        .unwrap_or(path)
        .trim_end_matches(".py");
    for (other_path, text) in bundle_texts {
        if other_path == path {
            continue;
        }
        if text.contains(path) || text.contains(&format!("./{path}")) {
            return true;
        }
        if unique_basename && base.len() >= 6 {
            let pattern = format!(
                r"(^|[^A-Za-z0-9_.-]){}([^A-Za-z0-9_.-]|$)",
                regex::escape(base)
            );
            if Regex::new(&pattern).is_ok_and(|regex| regex.is_match(text)) {
                return true;
            }
        }
        if parent_dirs
            .iter()
            .any(|dir| text.contains(&format!("{dir}/*")))
        {
            return true;
        }
        if path.ends_with(".py")
            && other_path.ends_with(".py")
            && (text.contains(&format!("import {stem}"))
                || text.contains(&format!("from {stem} import")))
        {
            return true;
        }
    }
    false
}

fn load_bundle_texts(bundle: &ValidatedBundle) -> BTreeMap<String, String> {
    let mut texts = BTreeMap::new();
    for file in &bundle.files {
        let Ok(bytes) = read_file_no_follow(
            &bundle.root.join(&file.relative_path),
            MAX_TOTAL_BUNDLE_BYTES,
        ) else {
            continue;
        };
        texts.insert(
            file.relative_path.clone(),
            String::from_utf8_lossy(&bytes).into_owned(),
        );
    }
    texts
}

/// Returns `(1-based line number, line)` pairs outside fenced code blocks.
fn prose_lines(body: &str) -> Vec<(usize, String)> {
    let mut lines = Vec::new();
    let mut fence: Option<(char, usize)> = None;
    for (index, line) in body.lines().enumerate() {
        if let Some((fence_char, fence_len)) = fence {
            let trimmed = line.trim_start();
            let run = trimmed.chars().take_while(|ch| *ch == fence_char).count();
            if run >= fence_len && trimmed[run..].trim().is_empty() {
                fence = None;
            }
            continue;
        }
        let trimmed = line.trim_start();
        let opener_char = trimmed.chars().next().filter(|ch| *ch == '`' || *ch == '~');
        if let Some(fence_char) = opener_char {
            let run = trimmed.chars().take_while(|ch| *ch == fence_char).count();
            if run >= 3 {
                fence = Some((fence_char, run));
                continue;
            }
        }
        lines.push((index + 1, line.to_owned()));
    }
    lines
}

fn unclosed_code_fence(body: &str) -> Option<usize> {
    let mut fence: Option<(char, usize, usize)> = None;
    for (index, line) in body.lines().enumerate() {
        let trimmed = line.trim_start();
        if let Some((fence_char, fence_len, _opener)) = fence {
            let run = trimmed.chars().take_while(|ch| *ch == fence_char).count();
            if run >= fence_len && trimmed[run..].trim().is_empty() {
                fence = None;
            }
        } else {
            let Some(fence_char) = trimmed.chars().next().filter(|ch| *ch == '`' || *ch == '~')
            else {
                continue;
            };
            let run = trimmed.chars().take_while(|ch| *ch == fence_char).count();
            if run >= 3 {
                fence = Some((fence_char, run, index + 1));
            }
        }
    }
    fence.map(|(_, _, opener)| opener)
}

fn strip_inline_code(text: &str) -> String {
    let chars: Vec<char> = text.chars().collect();
    let mut output = String::with_capacity(text.len());
    let mut index = 0;
    while index < chars.len() {
        if chars[index] != '`' {
            output.push(chars[index]);
            index += 1;
            continue;
        }
        let run = chars[index..].iter().take_while(|ch| **ch == '`').count();
        let mut cursor = index + run;
        let mut closing = None;
        while cursor < chars.len() {
            if chars[cursor] == '`' {
                let close_run = chars[cursor..].iter().take_while(|ch| **ch == '`').count();
                if close_run == run {
                    closing = Some(cursor);
                    break;
                }
                cursor += close_run;
            } else {
                cursor += 1;
            }
        }
        if let Some(close) = closing {
            output.push(' ');
            index = close + run;
        } else {
            for _ in 0..run {
                output.push('`');
            }
            index += run;
        }
    }
    output
}

fn inline_code_spans(text: &str) -> Vec<String> {
    let chars: Vec<char> = text.chars().collect();
    let mut spans = Vec::new();
    let mut index = 0;
    while index < chars.len() {
        if chars[index] != '`' {
            index += 1;
            continue;
        }
        let run = chars[index..].iter().take_while(|ch| **ch == '`').count();
        let mut cursor = index + run;
        let mut closing = None;
        while cursor < chars.len() {
            if chars[cursor] == '`' {
                let close_run = chars[cursor..].iter().take_while(|ch| **ch == '`').count();
                if close_run == run {
                    closing = Some(cursor);
                    break;
                }
                cursor += close_run;
            } else {
                cursor += 1;
            }
        }
        if let Some(close) = closing {
            spans.push(chars[index + run..close].iter().collect());
            index = close + run;
        } else {
            index += run;
        }
    }
    spans
}

fn strip_html_comments(text: &str) -> String {
    let mut output = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(start) = rest.find("<!--") {
        output.push_str(&rest[..start]);
        let after = &rest[start + 4..];
        if let Some(end) = after.find("-->") {
            rest = &after[end + 3..];
        } else {
            rest = "";
            break;
        }
    }
    output.push_str(rest);
    output
}

fn collapse_whitespace(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Finds near-duplicate descriptions across loaded skills.
#[must_use]
pub fn lint_duplicate_descriptions(
    skills: &[(SkillName, SkillScope, SkillDescription)],
) -> Vec<SkillLintFinding> {
    let mut findings = Vec::new();
    for (left_index, left) in skills.iter().enumerate() {
        for right in skills.iter().skip(left_index + 1) {
            if left.0 == right.0 {
                continue;
            }
            let left_normalized = normalize_text(left.2.as_ref());
            let right_normalized = normalize_text(right.2.as_ref());
            if left_normalized == right_normalized {
                findings.push(SkillLintFinding {
                    code: "duplicate_description".to_owned(),
                    severity: SkillLintSeverity::Warning,
                    message: format!(
                        "Skills `{}` ({}) and `{}` ({}) have identical normalized descriptions, making them indistinguishable in the catalog.",
                        left.0, left.1, right.0, right.1
                    ),
                    path: None,
                });
                continue;
            }
            if descriptions_are_similar(&left_normalized, &right_normalized) {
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
    let left_tokens = token_set(left);
    let right_tokens = token_set(right);
    if left_tokens.len() < MIN_DESCRIPTION_TOKENS || right_tokens.len() < MIN_DESCRIPTION_TOKENS {
        return false;
    }
    let union_count = left_tokens.union(&right_tokens).count();
    if union_count == 0 {
        return false;
    }
    let intersection_count = left_tokens.intersection(&right_tokens).count();
    let jaccard = intersection_count as f64 / union_count as f64;
    let overlap = intersection_count as f64 / left_tokens.len().min(right_tokens.len()) as f64;
    jaccard >= NEAR_DUPLICATE_THRESHOLD && overlap >= NEAR_DUPLICATE_OVERLAP
}

fn normalize_text(text: &str) -> String {
    collapse_whitespace(text).to_lowercase()
}

fn token_set(text: &str) -> BTreeSet<String> {
    text.to_lowercase()
        .split(|ch: char| !ch.is_alphanumeric())
        .filter(|token| !token.is_empty() && !DESCRIPTION_STOPWORDS.contains(token))
        .map(str::to_owned)
        .collect()
}
