//! Deterministic text read/write/edit/list/glob/grep tools.

use std::ffi::OsStr;
use std::fs::{self, Permissions};
use std::io::{Read as _, Write as _};
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};

use globset::{GlobBuilder, GlobMatcher};
use harutal_core::error::{NotTextReason, ToolError};
use harutal_core::ids::{Sha256Digest, ToolName};
use harutal_core::policy::ToolContext;
use harutal_core::tools::{
    FieldSpec, FsEditArgs, FsEditOutput, FsEntryKind, FsGlobArgs, FsGlobOutput, FsGrepArgs,
    FsGrepMatch, FsGrepOutput, FsListArgs, FsListEntry, FsListOutput, FsReadArgs, FsReadOutput,
    FsWriteArgs, FsWriteOutput, HostToolCall, HostToolOutput, ParamSpec, ToolAnnotations,
    ToolDescriptor, ValueType,
};
use harutal_core::traits::CancelToken;
use ignore::{Walk, WalkBuilder};
use regex::Regex;
use sha2::{Digest as _, Sha256};
use similar::{DiffOp, TextDiff};

use crate::policy::{PolicyEngine, ResolvedPath};

/// Default number of lines returned by `fs.read`.
pub const FS_READ_DEFAULT_LIMIT: u64 = 2_000;
/// Maximum number of bytes returned by `fs.read` (1 MiB).
pub const FS_READ_MAX_BYTES: u64 = 1_048_576;
/// Maximum size of an existing file loaded by `fs.write` or `fs.edit` (16 MiB).
pub const FS_EXISTING_MAX_BYTES: u64 = 16 * 1024 * 1024;
/// Maximum size of a unified diff returned by `fs.write` or `fs.edit` (1 MiB).
pub const FS_DIFF_MAX_BYTES: usize = 1_048_576;
/// Maximum number of bytes of a matching line returned in `fs.grep` `text`.
pub const FS_GREP_MATCH_TEXT_MAX_BYTES: usize = 4_096;
/// Maximum line length `fs.grep` can search (1 MiB); longer lines return a validation error.
pub const FS_GREP_MAX_LINE_BYTES: usize = 1_048_576;
/// Maximum number of paths returned by `fs.glob`.
pub const FS_GLOB_MAX_PATHS: usize = 1_000;
/// Default and maximum number of matches returned by `fs.grep`.
pub const FS_GREP_DEFAULT_LIMIT: u64 = 200;
/// Maximum number of matches returned by `fs.grep`.
pub const FS_GREP_MAX_MATCHES: u64 = 200;

const CREDENTIALS_DENIED_REASON: &str =
    "the Harutal credentials file is protected from file tools in all modes";
const GIT_WRITE_DENIED_REASON: &str = "writes to .git internals are denied in all modes";
const MAX_MULTI_MATCH_LINES: usize = 20;
const MAX_CONTEXT_LINES: u64 = 5;
const MAX_CONTEXT_LINE_CHARS: usize = 200;
const STREAM_CHUNK_BYTES: usize = 64 * 1024;

/// Returns the six `fs.*` tool descriptors in canonical order.
#[must_use]
pub fn descriptors() -> Vec<ToolDescriptor> {
    build_descriptors()
}

/// Policy-backed executor for the six `fs.*` host tools.
///
/// The caller's pipeline evaluates permission mode, approvals, and session grants before calling
/// [`FsExecutor::execute`]. The executor still resolves every path through the supplied
/// [`PolicyEngine`] so protected credentials paths, `.git` write protection, and symlink escapes
/// cannot be bypassed.
#[derive(Debug, Clone)]
pub struct FsExecutor {
    policy: PolicyEngine,
    descriptors: Vec<ToolDescriptor>,
}

impl FsExecutor {
    /// Creates an executor that resolves paths through `policy`.
    #[must_use]
    pub fn new(policy: PolicyEngine) -> Self {
        Self {
            policy,
            descriptors: build_descriptors(),
        }
    }

    /// Returns the policy engine used for canonical path resolution.
    #[must_use]
    pub fn policy(&self) -> &PolicyEngine {
        &self.policy
    }

    /// Returns the six `fs.*` descriptors in canonical order.
    #[must_use]
    pub fn descriptors(&self) -> &[ToolDescriptor] {
        &self.descriptors
    }

    /// Executes one filesystem tool call.
    ///
    /// Permission mode and approvals are the caller's responsibility; this method performs
    /// defense-in-depth canonical path resolution and hard-denial checks for the credentials file
    /// and `.git` internals.
    ///
    /// # Errors
    ///
    /// Returns a typed [`ToolError`] for validation failures, hard-denial violations, non-text
    /// files, cancellation, and filesystem I/O failures.
    pub fn execute(
        &self,
        _ctx: &ToolContext,
        call: HostToolCall,
        cancel: &CancelToken,
    ) -> Result<HostToolOutput, ToolError> {
        check_cancel(cancel)?;
        validate_fs_tool_args(&call)?;
        match call {
            HostToolCall::FsRead(args) => {
                fs_read(&self.policy, &args, cancel).map(HostToolOutput::FsRead)
            }
            HostToolCall::FsList(args) => {
                fs_list(&self.policy, &args, cancel).map(HostToolOutput::FsList)
            }
            HostToolCall::FsGlob(args) => {
                fs_glob(&self.policy, &args, cancel).map(HostToolOutput::FsGlob)
            }
            HostToolCall::FsGrep(args) => {
                fs_grep(&self.policy, &args, cancel).map(HostToolOutput::FsGrep)
            }
            HostToolCall::FsWrite(args) => {
                fs_write(&self.policy, &args, cancel).map(HostToolOutput::FsWrite)
            }
            HostToolCall::FsEdit(args) => {
                fs_edit(&self.policy, &args, cancel).map(HostToolOutput::FsEdit)
            }
            other => Err(ToolError::Validation {
                message: format!("{} is not a filesystem tool", other.tool_name()),
            }),
        }
    }
}

/// Validates `fs.read` and `fs.grep` semantic bounds and conflicts (ADR 0054).
///
/// Called both pre-policy by `ToolPipeline::validate_typed_call` and by `FsExecutor::execute`;
/// `fs_read` and `fs_grep` also call `validate_read_args`/`validate_grep_args` directly.
pub(crate) fn validate_fs_tool_args(call: &HostToolCall) -> Result<(), ToolError> {
    match call {
        HostToolCall::FsRead(args) => validate_read_args(args),
        HostToolCall::FsGrep(args) => validate_grep_args(args),
        _ => Ok(()),
    }
}

/// Validates `fs.read` `offset`/`limit`/`end_line` bounds and conflicts.
pub(crate) fn validate_read_args(args: &FsReadArgs) -> Result<(), ToolError> {
    let offset = args.offset.unwrap_or(1);
    if offset == 0 {
        return Err(ToolError::Validation {
            message: "offset must be at least 1 (1-based line number)".to_owned(),
        });
    }
    if args.limit.is_some() && args.end_line.is_some() {
        return Err(ToolError::Validation {
            message: "limit and end_line are mutually exclusive".to_owned(),
        });
    }
    if let Some(limit) = args.limit
        && limit == 0
    {
        return Err(ToolError::Validation {
            message: "limit must be at least 1".to_owned(),
        });
    }
    if let Some(end_line) = args.end_line
        && (end_line == 0 || end_line < offset)
    {
        return Err(ToolError::Validation {
            message: format!(
                "end_line must be at least 1 and >= offset ({offset}); got {end_line}"
            ),
        });
    }
    Ok(())
}

/// Validates `fs.grep` `path`/`paths`, context bounds, and `limit`.
pub(crate) fn validate_grep_args(args: &FsGrepArgs) -> Result<(), ToolError> {
    if args.path.is_some() && args.paths.is_some() {
        return Err(ToolError::Validation {
            message: "path and paths are mutually exclusive".to_owned(),
        });
    }
    if let Some(paths) = &args.paths {
        if paths.is_empty() {
            return Err(ToolError::Validation {
                message: "paths must contain at least 1 entry".to_owned(),
            });
        }
        if paths.len() > harutal_core::tools::FS_GREP_MAX_PATHS {
            return Err(ToolError::Validation {
                message: format!(
                    "paths must contain at most {} entries; got {}",
                    harutal_core::tools::FS_GREP_MAX_PATHS,
                    paths.len()
                ),
            });
        }
        if paths.iter().any(|path| path.is_empty()) {
            return Err(ToolError::Validation {
                message: "paths entries must not be empty strings".to_owned(),
            });
        }
    }
    for (name, value) in [
        ("before_context", args.before_context),
        ("after_context", args.after_context),
    ] {
        if let Some(value) = value
            && value > harutal_core::tools::FS_GREP_MAX_CONTEXT_LINES
        {
            return Err(ToolError::Validation {
                message: format!(
                    "{name} must be between 0 and {}; got {value}",
                    harutal_core::tools::FS_GREP_MAX_CONTEXT_LINES
                ),
            });
        }
    }
    if let Some(limit) = args.limit
        && limit == 0
    {
        return Err(ToolError::Validation {
            message: "limit must be at least 1".to_owned(),
        });
    }
    Ok(())
}

#[expect(
    clippy::unwrap_used,
    reason = "canonical fs tool names are non-empty literals"
)]
fn tool_name(name: &str) -> ToolName {
    ToolName::try_new(name.to_owned()).unwrap()
}

fn check_cancel(cancel: &CancelToken) -> Result<(), ToolError> {
    if cancel.is_cancelled() {
        Err(ToolError::Cancelled)
    } else {
        Ok(())
    }
}

fn as_u64(value: usize) -> u64 {
    u64::try_from(value).unwrap_or(u64::MAX)
}

fn as_usize(value: u64) -> usize {
    usize::try_from(value).unwrap_or(usize::MAX)
}

fn io_error(path: &Path, action: &str, error: &std::io::Error) -> ToolError {
    ToolError::Io {
        message: format!("{action} {}: {error}", path.display()),
    }
}

fn resolve_path(policy: &PolicyEngine, raw: &str) -> Result<ResolvedPath, ToolError> {
    policy.resolve_path(raw)
}

fn ensure_readable_target(
    policy: &PolicyEngine,
    tool: ToolName,
    resolved: &ResolvedPath,
) -> Result<(), ToolError> {
    if policy.is_protected_path(resolved.canonical())
        || policy.is_protected_path(resolved.lexical())
    {
        return Err(ToolError::PermissionDenied {
            tool,
            reason: CREDENTIALS_DENIED_REASON.to_owned(),
        });
    }
    Ok(())
}

fn ensure_writable_target(
    policy: &PolicyEngine,
    tool: ToolName,
    resolved: &ResolvedPath,
) -> Result<(), ToolError> {
    ensure_readable_target(policy, tool.clone(), resolved)?;
    if policy.is_git_internal_path(resolved.canonical())
        || policy.is_git_internal_path(resolved.lexical())
    {
        return Err(ToolError::PermissionDenied {
            tool,
            reason: GIT_WRITE_DENIED_REASON.to_owned(),
        });
    }
    Ok(())
}

fn path_display(policy: &PolicyEngine, path: &Path) -> Option<String> {
    match path.strip_prefix(policy.workspace_root()) {
        Ok(relative) => relative.to_str().map(str::to_owned),
        Err(_) => path.to_str().map(str::to_owned),
    }
}

fn display_path(policy: &PolicyEngine, path: &Path) -> String {
    path_display(policy, path).unwrap_or_else(|| path.to_string_lossy().into_owned())
}

fn count_lines(text: &str) -> u64 {
    if text.is_empty() {
        return 0;
    }
    let newlines = as_u64(text.bytes().filter(|byte| *byte == b'\n').count());
    if text.ends_with('\n') {
        newlines
    } else {
        newlines.saturating_add(1)
    }
}

fn validate_text<'a>(bytes: &'a [u8], path: &Path) -> Result<&'a str, ToolError> {
    if bytes.contains(&0) {
        return Err(ToolError::NotText {
            path: path.to_path_buf(),
            reason: NotTextReason::Binary,
        });
    }
    std::str::from_utf8(bytes).map_err(|_error| ToolError::NotText {
        path: path.to_path_buf(),
        reason: NotTextReason::InvalidUtf8,
    })
}

fn text_content(bytes: &[u8]) -> Option<&str> {
    if bytes.contains(&0) {
        None
    } else {
        std::str::from_utf8(bytes).ok()
    }
}

mod edit;
mod read;
mod schema;
mod search;
#[cfg(test)]
pub(crate) mod test_hooks;
mod write;

use edit::*;
use read::*;
use schema::*;
use search::*;
use write::*;

#[cfg(test)]
mod tests;
