//! `fs.edit` implementation and hunk validation helpers.

use super::write::*;
use super::*;

pub(super) struct EditHunkSpec {
    old_string: String,
    new_string: String,
    replace_all: bool,
}

pub(super) fn validate_hunk(
    old_string: &str,
    new_string: &str,
    replace_all: bool,
    index: Option<usize>,
) -> Result<EditHunkSpec, ToolError> {
    let prefix = match index {
        Some(index) => format!("edits[{index}]: "),
        None => String::new(),
    };
    if old_string.is_empty() {
        return Err(ToolError::Validation {
            message: format!("{prefix}`old_string` must not be empty"),
        });
    }
    if old_string == new_string {
        return Err(ToolError::Validation {
            message: format!(
                "{prefix}`old_string` and `new_string` are identical; edit is a no-op"
            ),
        });
    }
    Ok(EditHunkSpec {
        old_string: old_string.to_owned(),
        new_string: new_string.to_owned(),
        replace_all,
    })
}

pub(super) fn normalize_edit_hunks(args: &FsEditArgs) -> Result<Vec<EditHunkSpec>, ToolError> {
    let has_single_old = args.old_string.is_some();
    let has_single_new = args.new_string.is_some();
    if let Some(edits) = &args.edits {
        if has_single_old || has_single_new || args.replace_all.is_some() {
            return Err(ToolError::Validation {
                message: "provide either `old_string`/`new_string` or `edits`, not both".to_owned(),
            });
        }
        if edits.is_empty() {
            return Err(ToolError::Validation {
                message: "`edits` must contain at least one hunk".to_owned(),
            });
        }
        let mut specs = Vec::with_capacity(edits.len());
        for (index, hunk) in edits.iter().enumerate() {
            specs.push(validate_hunk(
                &hunk.old_string,
                &hunk.new_string,
                hunk.replace_all.unwrap_or(false),
                Some(index),
            )?);
        }
        return Ok(specs);
    }
    let (Some(old_string), Some(new_string)) =
        (args.old_string.as_deref(), args.new_string.as_deref())
    else {
        return Err(ToolError::Validation {
            message: "`old_string` and `new_string` are required when `edits` is not provided"
                .to_owned(),
        });
    };
    Ok(vec![validate_hunk(
        old_string,
        new_string,
        args.replace_all.unwrap_or(false),
        None,
    )?])
}

pub(super) fn line_of_offset(content: &str, offset: usize) -> u64 {
    let prefix = content.get(..offset).unwrap_or(content);
    as_u64(prefix.bytes().filter(|byte| *byte == b'\n').count()).saturating_add(1)
}

pub(super) fn format_line_list(lines: &[u64]) -> String {
    let mut parts: Vec<String> = lines
        .iter()
        .take(MAX_MULTI_MATCH_LINES)
        .map(u64::to_string)
        .collect();
    if lines.len() > MAX_MULTI_MATCH_LINES {
        parts.push(format!("... ({} matches total)", lines.len()));
    }
    parts.join(", ")
}

pub(super) fn normalize_whitespace(line: &str) -> String {
    line.split_whitespace().collect::<Vec<_>>().join(" ")
}

pub(super) fn whitespace_near_match(content: &str, old: &str) -> Option<(u64, u64)> {
    let old_lines: Vec<&str> = old.lines().collect();
    if old_lines.is_empty() {
        return None;
    }
    let normalized_old: Vec<String> = old_lines
        .iter()
        .map(|line| normalize_whitespace(line))
        .collect();
    let content_lines: Vec<&str> = content.lines().collect();
    if content_lines.len() < old_lines.len() {
        return None;
    }
    let last_start = content_lines.len().saturating_sub(old_lines.len());
    for start in 0..=last_start {
        let window = content_lines.get(start..start + old_lines.len())?;
        let matches = window
            .iter()
            .zip(&normalized_old)
            .all(|(line, expected)| normalize_whitespace(line) == *expected);
        if matches {
            return Some((as_u64(start.saturating_add(1)), as_u64(old_lines.len())));
        }
    }
    None
}

pub(super) fn actual_lines(content: &str, start_line: u64, span: u64) -> String {
    let lines: Vec<&str> = content.lines().collect();
    let start = as_usize(start_line.saturating_sub(1));
    let take = as_usize(span.min(MAX_CONTEXT_LINES));
    let mut output = Vec::new();
    for offset in 0..take {
        let Some(line) = lines.get(start.saturating_add(offset)) else {
            break;
        };
        let visible = line.trim_end_matches('\r');
        let mut chars = visible.chars();
        let truncated: String = chars.by_ref().take(MAX_CONTEXT_LINE_CHARS).collect();
        let suffix = if chars.next().is_some() { "…" } else { "" };
        output.push(format!(
            "{}: {truncated}{suffix}",
            start_line.saturating_add(as_u64(offset))
        ));
    }
    if span > MAX_CONTEXT_LINES {
        output.push(format!("... ({} more lines)", span - MAX_CONTEXT_LINES));
    }
    output.join("\n")
}

pub(super) fn zero_match_error(
    display: &str,
    content: &str,
    old: &str,
    hunk_index: Option<usize>,
) -> ToolError {
    let prefix = match hunk_index {
        Some(index) => format!("edits[{index}]: "),
        None => String::new(),
    };
    let mut message = format!("{prefix}`old_string` not found in {display}");
    let mut variants: Vec<(&str, String)> = Vec::new();
    if old.contains('\n') && !old.contains("\r\n") {
        variants.push(("CRLF line endings", old.replace('\n', "\r\n")));
    }
    if old.contains("\r\n") {
        variants.push(("LF line endings", old.replace("\r\n", "\n")));
    }
    for (label, variant) in variants {
        if let Some(position) = content.find(&variant) {
            let line = line_of_offset(content, position);
            let span = count_lines(&variant);
            message.push_str(&format!(
                "; near-match with {label} at line {line} (no fuzzy edit applied). Actual lines:\n{}",
                actual_lines(content, line, span)
            ));
            return ToolError::Validation { message };
        }
    }
    if let Some((line, span)) = whitespace_near_match(content, old) {
        message.push_str(&format!(
            "; near-match differing only in whitespace at line {line} (no fuzzy edit applied). Actual lines:\n{}",
            actual_lines(content, line, span)
        ));
        return ToolError::Validation { message };
    }
    ToolError::Validation { message }
}

pub(super) fn apply_hunk(
    content: &mut String,
    hunk: &EditHunkSpec,
    display: &str,
    index: usize,
    multi: bool,
) -> Result<u64, ToolError> {
    let prefix = if multi {
        format!("edits[{index}]: ")
    } else {
        String::new()
    };
    let positions: Vec<usize> = content
        .match_indices(&hunk.old_string)
        .map(|(position, _)| position)
        .collect();
    if positions.is_empty() {
        return Err(zero_match_error(
            display,
            content,
            &hunk.old_string,
            if multi { Some(index) } else { None },
        ));
    }
    if !hunk.replace_all && positions.len() > 1 {
        let lines: Vec<u64> = positions
            .iter()
            .map(|position| line_of_offset(content, *position))
            .collect();
        return Err(ToolError::Validation {
            message: format!(
                "{prefix}`old_string` matches {} times at lines {}; provide more context or set `replace_all=true`",
                positions.len(),
                format_line_list(&lines)
            ),
        });
    }
    if hunk.replace_all {
        let count = as_u64(positions.len());
        *content = content.replace(&hunk.old_string, &hunk.new_string);
        Ok(count)
    } else {
        let position = positions.first().copied().unwrap_or(0);
        let end = position.saturating_add(hunk.old_string.len());
        content.replace_range(position..end, &hunk.new_string);
        Ok(1)
    }
}

pub(super) fn fs_edit(
    policy: &PolicyEngine,
    args: &FsEditArgs,
    cancel: &CancelToken,
) -> Result<FsEditOutput, ToolError> {
    check_cancel(cancel)?;
    let resolved = resolve_path(policy, &args.path)?;
    ensure_writable_target(policy, tool_name("fs.edit"), &resolved)?;
    let canonical = resolved.canonical().to_path_buf();
    let display = display_path(policy, &canonical);
    let hunks = normalize_edit_hunks(args)?;
    let existing = read_existing(&canonical)?;
    let ExistingFile::File { bytes, mode } = existing else {
        return Err(ToolError::Io {
            message: format!("cannot edit {}: file does not exist", canonical.display()),
        });
    };
    if let Some(expected) = args.expected_sha256 {
        let actual = Sha256Digest::from_bytes(&bytes);
        if actual != expected {
            return Err(ToolError::Validation {
                message: format!(
                    "expected_sha256 mismatch for {display}: expected {expected}, actual {actual}"
                ),
            });
        }
    }
    let old_text = validate_text(&bytes, &canonical)?.to_owned();
    let mut current = old_text.clone();
    let multi = hunks.len() > 1;
    let mut replacements = 0u64;
    for (index, hunk) in hunks.iter().enumerate() {
        check_cancel(cancel)?;
        let count = apply_hunk(&mut current, hunk, &display, index, multi)?;
        replacements = replacements.saturating_add(count);
    }
    let diff = if current == old_text {
        String::new()
    } else {
        unified_diff(&display, &old_text, &current)
    };
    let first_changed_line = compute_first_changed_line(&old_text, &current);
    atomic_write(&canonical, current.as_bytes(), Some(mode))?;
    let sha256 = Sha256Digest::from_bytes(current.as_bytes());
    Ok(FsEditOutput {
        replacements,
        diff,
        first_changed_line,
        sha256,
    })
}
