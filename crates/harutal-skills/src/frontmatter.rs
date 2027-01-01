//! Strict pure-Rust parser for Agent Skills `SKILL.md` YAML frontmatter.

use std::collections::{BTreeMap, BTreeSet};

use harutal_core::skills::{SkillDescription, SkillLintFinding, SkillLintSeverity, SkillName};

use crate::error::SkillError;

/// Validated frontmatter fields of one `SKILL.md` document.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SkillFrontmatter {
    /// Validated skill name.
    pub name: SkillName,
    /// Validated skill description.
    pub description: SkillDescription,
    /// Optional license identifier.
    pub license: Option<String>,
    /// Optional compatibility note.
    pub compatibility: Option<String>,
    /// Arbitrary string metadata entries.
    pub metadata: BTreeMap<String, String>,
    /// Informational allowed-tools declaration.
    pub allowed_tools: Option<String>,
    /// Whether model invocation is disabled.
    pub disable_model_invocation: bool,
    /// Whether user `/skill-name` invocation is enabled.
    pub user_invocable: bool,
}

/// Parsed `SKILL.md` document with body and non-fatal warnings.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedSkill {
    /// Validated frontmatter.
    pub frontmatter: SkillFrontmatter,
    /// Markdown body after the closing frontmatter delimiter.
    pub body: String,
    /// Non-fatal lint warnings discovered while parsing.
    pub warnings: Vec<SkillLintFinding>,
}

/// Parses and validates a `SKILL.md` document.
///
/// # Errors
///
/// Returns [`SkillError::InvalidFrontmatter`] when the document lacks delimiters, contains
/// malformed or duplicate YAML, unsupported nesting, invalid required fields, or a name that
/// does not match `expected_dir_name`.
pub fn parse_skill_md(
    content: &str,
    expected_dir_name: Option<&str>,
) -> Result<ParsedSkill, SkillError> {
    if content.contains('\0') {
        return Err(invalid("frontmatter must not contain NUL bytes"));
    }
    let (yaml_lines, body) = split_frontmatter(content)?;
    let mut parsed_fields = Fields::default();
    let mut warnings = Vec::new();
    let mut seen = BTreeSet::new();
    let mut index = 0usize;
    while index < yaml_lines.len() {
        let line = &yaml_lines[index];
        if line.trim().is_empty() || line.trim_start().starts_with('#') {
            index += 1;
            continue;
        }
        let indent = count_indent(line)?;
        if indent > 0 {
            return Err(malformed("unexpected indentation at top level"));
        }
        let (key, value_raw) = split_key_value(line)?;
        if !seen.insert(key.clone()) {
            return Err(malformed(&format!("duplicate frontmatter key `{key}`")));
        }
        let known = KNOWN_FIELDS.contains(&key.as_str());
        if !known {
            if let Some(expected) = closest_known_field(&key) {
                warnings.push(SkillLintFinding {
                    code: "frontmatter_field_typo".to_owned(),
                    severity: SkillLintSeverity::Warning,
                    message: format!(
                        "unknown frontmatter field `{key}` looks like a typo of `{expected}`"
                    ),
                    path: Some("SKILL.md".to_owned()),
                });
            } else {
                warnings.push(SkillLintFinding {
                    code: "unknown_frontmatter_field".to_owned(),
                    severity: SkillLintSeverity::Warning,
                    message: format!("unknown frontmatter field `{key}`"),
                    path: Some("SKILL.md".to_owned()),
                });
            }
            index += 1;
            while index < yaml_lines.len() {
                let next = &yaml_lines[index];
                if next.trim().is_empty() {
                    index += 1;
                    continue;
                }
                let next_indent = count_indent(next)?;
                if next_indent == 0 {
                    break;
                }
                index += 1;
            }
            continue;
        }
        if matches!(
            key.as_str(),
            "name" | "description" | "license" | "compatibility"
        ) && has_unquoted_colon(&value_raw)
        {
            warnings.push(SkillLintFinding {
                code: "frontmatter_unquoted_colon".to_owned(),
                severity: SkillLintSeverity::Warning,
                message: format!(
                    "unquoted frontmatter value for `{key}` contains `: `, which standard YAML parsers reject or misparse"
                ),
                path: Some("SKILL.md".to_owned()),
            });
        }
        match key.as_str() {
            "name" => {
                parsed_fields.name = Some(parse_scalar_field(&value_raw, &yaml_lines, &mut index)?);
            }
            "description" => {
                parsed_fields.description =
                    Some(parse_scalar_field(&value_raw, &yaml_lines, &mut index)?);
            }
            "license" => {
                parsed_fields.license =
                    Some(parse_scalar_field(&value_raw, &yaml_lines, &mut index)?);
            }
            "compatibility" => {
                parsed_fields.compatibility =
                    Some(parse_scalar_field(&value_raw, &yaml_lines, &mut index)?);
            }
            "disable-model-invocation" => {
                parsed_fields.disable_model_invocation = Some(parse_bool(&value_raw)?);
                index += 1;
            }
            "user-invocable" => {
                parsed_fields.user_invocable = Some(parse_bool(&value_raw)?);
                index += 1;
            }
            "metadata" => {
                let trimmed = value_raw.trim();
                if !trimmed.is_empty() && !trimmed.starts_with('#') {
                    return Err(malformed("metadata must be a nested string mapping"));
                }
                index += 1;
                let mut entries = BTreeMap::new();
                let mut base_indent: Option<usize> = None;
                while index < yaml_lines.len() {
                    let next = &yaml_lines[index];
                    if next.trim().is_empty() || next.trim_start().starts_with('#') {
                        index += 1;
                        continue;
                    }
                    let next_indent = count_indent(next)?;
                    if next_indent == 0 {
                        break;
                    }
                    let base = if let Some(base) = base_indent {
                        base
                    } else {
                        base_indent = Some(next_indent);
                        next_indent
                    };
                    if next_indent != base {
                        return Err(malformed("unsupported metadata nesting"));
                    }
                    let trimmed_line = &next[next_indent..];
                    if trimmed_line == "-" || trimmed_line.starts_with("- ") {
                        return Err(malformed("metadata must be a string mapping"));
                    }
                    let (meta_key, meta_value) = split_key_value(trimmed_line)?;
                    let meta_trimmed = meta_value.trim();
                    if meta_trimmed.is_empty() || meta_trimmed.starts_with('#') {
                        return Err(malformed("metadata values must be scalar strings"));
                    }
                    let value = parse_scalar(meta_trimmed)?;
                    if entries.insert(meta_key.clone(), value).is_some() {
                        return Err(malformed(&format!("duplicate metadata key `{meta_key}`")));
                    }
                    index += 1;
                }
                parsed_fields.metadata = entries;
            }
            "allowed-tools" => {
                let trimmed = value_raw.trim();
                if trimmed.is_empty() || trimmed.starts_with('#') {
                    index += 1;
                    let mut items = Vec::new();
                    let mut base_indent: Option<usize> = None;
                    while index < yaml_lines.len() {
                        let next = &yaml_lines[index];
                        if next.trim().is_empty() || next.trim_start().starts_with('#') {
                            index += 1;
                            continue;
                        }
                        let next_indent = count_indent(next)?;
                        if next_indent == 0 {
                            break;
                        }
                        let base = if let Some(base) = base_indent {
                            base
                        } else {
                            base_indent = Some(next_indent);
                            next_indent
                        };
                        if next_indent != base {
                            return Err(malformed("unsupported allowed-tools nesting"));
                        }
                        let trimmed_line = &next[next_indent..];
                        let Some(item) = trimmed_line.strip_prefix('-') else {
                            return Err(malformed("allowed-tools entries must start with `-`"));
                        };
                        let item = item.trim();
                        if item.is_empty() {
                            return Err(malformed("allowed-tools list item is empty"));
                        }
                        items.push(parse_scalar(item)?);
                        index += 1;
                    }
                    if items.is_empty() {
                        return Err(malformed("allowed-tools list has no entries"));
                    }
                    parsed_fields.allowed_tools = Some(items.join(" "));
                } else if trimmed.starts_with('[') {
                    let close = trimmed
                        .rfind(']')
                        .ok_or_else(|| malformed("unterminated allowed-tools list"))?;
                    let trailing = trimmed[close + 1..].trim();
                    if !trailing.is_empty() && !trailing.starts_with('#') {
                        return Err(malformed(
                            "unexpected trailing content after allowed-tools list",
                        ));
                    }
                    let inner = &trimmed[1..close];
                    let mut items = Vec::new();
                    for part in split_inline_list(inner)? {
                        let part = part.trim();
                        if part.is_empty() {
                            continue;
                        }
                        items.push(parse_scalar(part)?);
                    }
                    if !items.is_empty() {
                        parsed_fields.allowed_tools = Some(items.join(" "));
                    }
                    index += 1;
                } else {
                    parsed_fields.allowed_tools = Some(parse_scalar(trimmed)?);
                    index += 1;
                }
            }
            _ => {
                return Err(malformed("unhandled frontmatter field"));
            }
        }
    }

    let name_text = parsed_fields
        .name
        .ok_or_else(|| invalid("missing required `name` field"))?;
    let description_text = parsed_fields
        .description
        .ok_or_else(|| invalid("missing required `description` field"))?;
    let name = SkillName::try_new(name_text.clone())
        .map_err(|error| invalid(&format!("invalid skill name `{name_text}`: {error}")))?;
    let description = SkillDescription::try_new(description_text)
        .map_err(|error| invalid(&format!("invalid skill description: {error}")))?;
    if let Some(expected) = expected_dir_name
        && name.as_ref() != expected
    {
        return Err(invalid(&format!(
            "frontmatter name `{name}` must match directory name `{expected}`"
        )));
    }
    Ok(ParsedSkill {
        frontmatter: SkillFrontmatter {
            name,
            description,
            license: parsed_fields.license,
            compatibility: parsed_fields.compatibility,
            metadata: parsed_fields.metadata,
            allowed_tools: parsed_fields.allowed_tools,
            disable_model_invocation: parsed_fields.disable_model_invocation.unwrap_or(false),
            user_invocable: parsed_fields.user_invocable.unwrap_or(true),
        },
        body: body.to_owned(),
        warnings,
    })
}

#[derive(Default)]
struct Fields {
    name: Option<String>,
    description: Option<String>,
    license: Option<String>,
    compatibility: Option<String>,
    metadata: BTreeMap<String, String>,
    allowed_tools: Option<String>,
    disable_model_invocation: Option<bool>,
    user_invocable: Option<bool>,
}

fn split_frontmatter(content: &str) -> Result<(Vec<String>, &str), SkillError> {
    let mut iter = content.split_inclusive('\n');
    let Some(first) = iter.next() else {
        return Err(invalid("missing YAML frontmatter opening delimiter"));
    };
    let first_trimmed = first.trim_end_matches('\n').trim_end_matches('\r');
    if first_trimmed != "---" || !first.ends_with('\n') {
        return Err(invalid(
            "SKILL.md must start with a `---` frontmatter delimiter line",
        ));
    }
    let mut lines = Vec::new();
    let mut consumed = first.len();
    let mut found = false;
    let mut body_start = content.len();
    for line in iter {
        let trimmed = line.trim_end_matches('\n').trim_end_matches('\r');
        if trimmed == "---" {
            found = true;
            body_start = consumed + line.len();
            break;
        }
        lines.push(trimmed.to_owned());
        consumed += line.len();
    }
    if !found {
        return Err(invalid("missing closing `---` frontmatter delimiter"));
    }
    Ok((lines, &content[body_start..]))
}

const KNOWN_FIELDS: &[&str] = &[
    "name",
    "description",
    "license",
    "compatibility",
    "metadata",
    "allowed-tools",
    "disable-model-invocation",
    "user-invocable",
];

/// Returns a known frontmatter field one edit away from `key`, when unambiguous.
fn closest_known_field(key: &str) -> Option<&'static str> {
    if key.len() < 4 {
        return None;
    }
    KNOWN_FIELDS
        .iter()
        .copied()
        .find(|known| is_one_edit_away(key, known))
}

fn is_one_edit_away(left: &str, right: &str) -> bool {
    let left: Vec<char> = left.chars().collect();
    let right: Vec<char> = right.chars().collect();
    if left.len().abs_diff(right.len()) > 1 {
        return false;
    }
    if left.len() == right.len() {
        let diffs: Vec<usize> = left
            .iter()
            .zip(right.iter())
            .enumerate()
            .filter_map(|(index, (a, b))| (a != b).then_some(index))
            .collect();
        if diffs.len() == 1 {
            return true;
        }
        return diffs.len() == 2
            && diffs[1] == diffs[0] + 1
            && left[diffs[0]] == right[diffs[1]]
            && left[diffs[1]] == right[diffs[0]];
    }
    let (shorter, longer) = if left.len() < right.len() {
        (&left, &right)
    } else {
        (&right, &left)
    };
    let mut i = 0;
    let mut j = 0;
    let mut skipped = false;
    while i < shorter.len() && j < longer.len() {
        if shorter[i] == longer[j] {
            i += 1;
            j += 1;
        } else if skipped {
            return false;
        } else {
            skipped = true;
            j += 1;
        }
    }
    true
}

fn has_unquoted_colon(raw: &str) -> bool {
    let trimmed = raw.trim();
    let Some(first) = trimmed.chars().next() else {
        return false;
    };
    if matches!(first, '"' | '\'' | '|' | '>') {
        return false;
    }
    let without_comment = trimmed.split(" #").next().unwrap_or(trimmed).trim_end();
    without_comment.contains(": ") || without_comment.ends_with(':')
}

fn count_indent(line: &str) -> Result<usize, SkillError> {
    let mut count = 0usize;
    for ch in line.chars() {
        match ch {
            ' ' => count += 1,
            '\t' => return Err(malformed("tabs are not allowed for indentation")),
            _ => break,
        }
    }
    Ok(count)
}

fn split_key_value(line: &str) -> Result<(String, String), SkillError> {
    let Some(colon) = line.find(':') else {
        return Err(malformed("expected `key: value` mapping entry"));
    };
    let key = line[..colon].trim();
    if key.is_empty() {
        return Err(malformed("mapping key must not be empty"));
    }
    if !key
        .chars()
        .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '_' | '-' | '.'))
    {
        return Err(malformed(&format!("invalid mapping key `{key}`")));
    }
    Ok((key.to_owned(), line[colon + 1..].to_owned()))
}

fn parse_bool(raw: &str) -> Result<bool, SkillError> {
    let trimmed = raw.trim();
    let token = trimmed
        .split(|ch: char| ch.is_whitespace() || ch == '#')
        .next()
        .unwrap_or("");
    match token {
        "true" => Ok(true),
        "false" => Ok(false),
        other => Err(malformed(&format!(
            "expected unquoted boolean `true` or `false`, found `{other}`"
        ))),
    }
}

fn parse_scalar_field(
    raw: &str,
    yaml_lines: &[String],
    index: &mut usize,
) -> Result<String, SkillError> {
    let trimmed = raw.trim();
    let (style, chomp_strip) = match trimmed.chars().next() {
        Some('|') => ('|', trimmed.contains('-')),
        Some('>') => ('>', trimmed.contains('-')),
        _ => {
            *index += 1;
            return parse_scalar(trimmed);
        }
    };
    let trailing = trimmed[1..].trim_start_matches(['-', '+']).trim();
    if !trailing.is_empty() && !trailing.starts_with('#') {
        return Err(malformed("unexpected trailing content after block scalar"));
    }
    *index += 1;
    let mut collected: Vec<String> = Vec::new();
    let mut base_indent: Option<usize> = None;
    while *index < yaml_lines.len() {
        let line = &yaml_lines[*index];
        if line.trim().is_empty() {
            collected.push(String::new());
            *index += 1;
            continue;
        }
        let indent = count_indent(line)?;
        if indent == 0 {
            break;
        }
        let base = *base_indent.get_or_insert(indent);
        if indent < base {
            return Err(malformed("inconsistent block scalar indentation"));
        }
        collected.push(line[base..].to_owned());
        *index += 1;
    }
    while collected.last().is_some_and(|line| line.is_empty()) {
        collected.pop();
    }
    let mut output = if style == '|' {
        collected.join("\n")
    } else {
        let mut folded = String::new();
        for (i, line) in collected.iter().enumerate() {
            if i > 0 {
                if line.is_empty() || collected[i - 1].is_empty() {
                    folded.push('\n');
                } else {
                    folded.push(' ');
                }
            }
            folded.push_str(line);
        }
        folded
    };
    if !chomp_strip {
        output.push('\n');
    }
    Ok(output)
}

fn parse_scalar(raw: &str) -> Result<String, SkillError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(malformed("missing scalar value"));
    }
    if trimmed.starts_with('"') {
        return parse_double_quoted(trimmed);
    }
    if trimmed.starts_with('\'') {
        return parse_single_quoted(trimmed);
    }
    if trimmed.chars().next().is_some_and(|ch| {
        matches!(
            ch,
            '[' | '{' | '|' | '>' | '&' | '*' | '!' | '%' | '@' | '`'
        )
    }) {
        return Err(malformed("unsupported YAML construct in scalar value"));
    }
    let mut end = trimmed.len();
    let mut previous_whitespace = false;
    for (index, ch) in trimmed.char_indices() {
        if ch == '#' && (index == 0 || previous_whitespace) {
            end = index;
            break;
        }
        previous_whitespace = ch.is_whitespace();
    }
    let value = trimmed[..end].trim();
    if value.is_empty() {
        return Err(malformed("missing scalar value"));
    }
    if value.contains('\n') || value.contains('\r') {
        return Err(malformed("scalar value must be a single line"));
    }
    Ok(value.to_owned())
}

fn parse_double_quoted(raw: &str) -> Result<String, SkillError> {
    let mut output = String::new();
    let mut index = 1usize;
    loop {
        let Some(ch) = raw[index..].chars().next() else {
            return Err(malformed("unterminated double-quoted scalar"));
        };
        match ch {
            '"' => {
                let rest = raw[index + 1..].trim();
                if !rest.is_empty() && !rest.starts_with('#') {
                    return Err(malformed("unexpected trailing content after quoted scalar"));
                }
                return Ok(output);
            }
            '\\' => {
                index += 1;
                let Some(escape) = raw[index..].chars().next() else {
                    return Err(malformed("unterminated escape sequence"));
                };
                index += escape.len_utf8();
                match escape {
                    'n' => output.push('\n'),
                    'r' => output.push('\r'),
                    't' => output.push('\t'),
                    '"' => output.push('"'),
                    '\\' => output.push('\\'),
                    '/' => output.push('/'),
                    'b' => output.push('\u{0008}'),
                    'f' => output.push('\u{000C}'),
                    'u' => {
                        let code = decode_unicode_escape(raw, index)?;
                        index += 4;
                        if (0xD800..=0xDBFF).contains(&code) {
                            if raw[index..].starts_with("\\u") {
                                let low = decode_unicode_escape(raw, index + 2)?;
                                if !(0xDC00..=0xDFFF).contains(&low) {
                                    return Err(malformed("invalid low surrogate escape"));
                                }
                                index += 6;
                                let combined = 0x10000 + ((code - 0xD800) << 10) + (low - 0xDC00);
                                let decoded = char::from_u32(combined)
                                    .ok_or_else(|| malformed("invalid unicode code point"))?;
                                output.push(decoded);
                            } else {
                                return Err(malformed("unpaired high surrogate escape"));
                            }
                        } else if (0xDC00..=0xDFFF).contains(&code) {
                            return Err(malformed("unpaired low surrogate escape"));
                        } else {
                            let decoded = char::from_u32(code)
                                .ok_or_else(|| malformed("invalid unicode code point"))?;
                            output.push(decoded);
                        }
                    }
                    _ => return Err(malformed("unsupported escape sequence in scalar")),
                }
            }
            '\n' | '\r' => return Err(malformed("multi-line quoted scalars are not supported")),
            _ => {
                output.push(ch);
                index += ch.len_utf8();
            }
        }
    }
}

fn decode_unicode_escape(raw: &str, start: usize) -> Result<u32, SkillError> {
    let rest = raw
        .get(start..)
        .ok_or_else(|| malformed("truncated unicode escape"))?;
    let mut digits = String::with_capacity(4);
    for ch in rest.chars().take(4) {
        if !ch.is_ascii_hexdigit() {
            return Err(malformed("invalid unicode escape"));
        }
        digits.push(ch);
    }
    if digits.len() != 4 {
        return Err(malformed("truncated unicode escape"));
    }
    u32::from_str_radix(&digits, 16).map_err(|_parse| malformed("invalid unicode escape"))
}

fn parse_single_quoted(raw: &str) -> Result<String, SkillError> {
    let mut output = String::new();
    let mut index = 1usize;
    loop {
        let Some(ch) = raw[index..].chars().next() else {
            return Err(malformed("unterminated single-quoted scalar"));
        };
        match ch {
            '\'' => {
                if raw[index + 1..].starts_with('\'') {
                    output.push('\'');
                    index += 2;
                    continue;
                }
                let rest = raw[index + 1..].trim();
                if !rest.is_empty() && !rest.starts_with('#') {
                    return Err(malformed("unexpected trailing content after quoted scalar"));
                }
                return Ok(output);
            }
            '\n' | '\r' => return Err(malformed("multi-line quoted scalars are not supported")),
            _ => {
                output.push(ch);
                index += ch.len_utf8();
            }
        }
    }
}

fn split_inline_list(inner: &str) -> Result<Vec<String>, SkillError> {
    let mut parts = Vec::new();
    let mut current = String::new();
    let mut quote: Option<char> = None;
    let mut escaped = false;
    for ch in inner.chars() {
        if let Some(active) = quote {
            current.push(ch);
            if escaped {
                escaped = false;
            } else if ch == '\\' && active == '"' {
                escaped = true;
            } else if ch == active {
                quote = None;
            }
            continue;
        }
        match ch {
            '"' | '\'' => {
                quote = Some(ch);
                current.push(ch);
            }
            ',' => {
                parts.push(std::mem::take(&mut current));
            }
            _ => current.push(ch),
        }
    }
    if quote.is_some() {
        return Err(malformed("unterminated quote in inline list"));
    }
    parts.push(current);
    Ok(parts)
}

fn malformed(message: &str) -> SkillError {
    invalid(message)
}

fn invalid(message: &str) -> SkillError {
    SkillError::InvalidFrontmatter {
        reason: message.to_owned(),
    }
}
