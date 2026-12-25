//! Deterministic text read/write/edit/list/glob/grep tools.

use std::ffi::OsStr;
use std::fs::{self, OpenOptions, Permissions};
use std::io::{Read as _, Write as _};
use std::os::unix::fs::{OpenOptionsExt as _, PermissionsExt as _};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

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
const TEMP_FILE_ATTEMPTS: u32 = 128;
const STREAM_CHUNK_BYTES: usize = 64 * 1024;
static TEMP_FILE_COUNTER: AtomicU64 = AtomicU64::new(0);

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

struct Utf8Chunk {
    valid_len: usize,
    invalid: bool,
}

fn validate_utf8_chunk(carry: &mut Vec<u8>, chunk: &[u8], combined: &mut Vec<u8>) -> Utf8Chunk {
    combined.clear();
    combined.extend_from_slice(carry);
    combined.extend_from_slice(chunk);
    carry.clear();
    match std::str::from_utf8(combined) {
        Ok(_) => Utf8Chunk {
            valid_len: combined.len(),
            invalid: false,
        },
        Err(error) => {
            let valid_len = error.valid_up_to();
            if error.error_len().is_some() {
                Utf8Chunk {
                    valid_len,
                    invalid: true,
                }
            } else {
                carry.extend_from_slice(&combined[valid_len..]);
                Utf8Chunk {
                    valid_len,
                    invalid: false,
                }
            }
        }
    }
}

fn valid_utf8_prefix_len(bytes: &[u8]) -> usize {
    match std::str::from_utf8(bytes) {
        Ok(_) => bytes.len(),
        Err(error) => error.valid_up_to(),
    }
}

struct ReadStreamState {
    offset: u64,
    end_exclusive: u64,
    max_bytes: usize,
    line_no: u64,
    line_active: bool,
    selection_done: bool,
    truncated: bool,
    last_line: u64,
    selected: Vec<u8>,
    selected_line_count: u64,
    line_selected: bool,
    line_first_selected: bool,
    line_start_selected: usize,
    line_giant: bool,
    line_rolled_back: bool,
}

impl ReadStreamState {
    fn new(offset: u64, limit: u64) -> Self {
        Self {
            offset,
            end_exclusive: offset.saturating_add(limit),
            max_bytes: as_usize(FS_READ_MAX_BYTES),
            line_no: 0,
            line_active: false,
            selection_done: false,
            truncated: false,
            last_line: offset.saturating_sub(1),
            selected: Vec::new(),
            selected_line_count: 0,
            line_selected: false,
            line_first_selected: false,
            line_start_selected: 0,
            line_giant: false,
            line_rolled_back: false,
        }
    }

    fn feed(&mut self, bytes: &[u8]) {
        for &byte in bytes {
            if !self.line_active {
                self.start_line();
            }
            self.push_byte(byte);
            if byte == b'\n' {
                self.finish_line();
            }
        }
    }

    fn finish(&mut self) {
        if self.line_active {
            self.finish_line();
        }
    }

    fn start_line(&mut self) {
        self.line_active = true;
        self.line_no = self.line_no.saturating_add(1);
        self.line_selected = !self.selection_done
            && self.line_no >= self.offset
            && self.line_no < self.end_exclusive;
        self.line_first_selected = self.line_selected && self.selected_line_count == 0;
        self.line_start_selected = self.selected.len();
        self.line_giant = false;
        self.line_rolled_back = false;
        if !self.line_selected && self.line_no >= self.end_exclusive {
            self.selection_done = true;
        }
    }

    fn push_byte(&mut self, byte: u8) {
        if !self.line_selected || self.line_giant || self.line_rolled_back {
            return;
        }
        if self.selected.len() < self.max_bytes {
            self.selected.push(byte);
            return;
        }
        if self.line_first_selected {
            let cut = valid_utf8_prefix_len(&self.selected);
            self.selected.truncate(cut);
            self.line_giant = true;
        } else {
            self.selected.truncate(self.line_start_selected);
            self.line_rolled_back = true;
        }
        self.selection_done = true;
        self.truncated = true;
    }

    fn finish_line(&mut self) {
        if self.line_selected && !self.line_rolled_back {
            self.last_line = self.line_no;
            self.selected_line_count = self.selected_line_count.saturating_add(1);
        }
        self.line_active = false;
        self.line_selected = false;
        self.line_giant = false;
        self.line_rolled_back = false;
    }
}

fn fs_read(
    policy: &PolicyEngine,
    args: &FsReadArgs,
    cancel: &CancelToken,
) -> Result<FsReadOutput, ToolError> {
    check_cancel(cancel)?;
    let offset = args.offset.unwrap_or(1);
    if offset == 0 {
        return Err(ToolError::Validation {
            message: "offset must be at least 1 (1-based line number)".to_owned(),
        });
    }
    let limit = args.limit.unwrap_or(FS_READ_DEFAULT_LIMIT);
    if limit == 0 {
        return Err(ToolError::Validation {
            message: "limit must be at least 1".to_owned(),
        });
    }
    let resolved = resolve_path(policy, &args.path)?;
    ensure_readable_target(policy, tool_name("fs.read"), &resolved)?;
    let canonical = resolved.canonical();
    let metadata =
        fs::metadata(canonical).map_err(|error| io_error(canonical, "cannot stat", &error))?;
    if metadata.is_dir() {
        return Err(ToolError::Io {
            message: format!("cannot read {}: is a directory", canonical.display()),
        });
    }
    if !metadata.is_file() {
        return Err(ToolError::Io {
            message: format!("cannot read {}: not a regular file", canonical.display()),
        });
    }
    let mut file =
        fs::File::open(canonical).map_err(|error| io_error(canonical, "cannot open", &error))?;
    let mut hasher = Sha256::new();
    let mut state = ReadStreamState::new(offset, limit);
    let mut chunk = vec![0u8; STREAM_CHUNK_BYTES];
    let mut combined = Vec::with_capacity(STREAM_CHUNK_BYTES + 4);
    let mut carry = Vec::new();
    let mut invalid_utf8 = false;
    loop {
        check_cancel(cancel)?;
        let read = file
            .read(&mut chunk)
            .map_err(|error| io_error(canonical, "cannot read", &error))?;
        if read == 0 {
            break;
        }
        let bytes = &chunk[..read];
        if bytes.contains(&0) {
            return Err(ToolError::NotText {
                path: canonical.to_path_buf(),
                reason: NotTextReason::Binary,
            });
        }
        if invalid_utf8 {
            continue;
        }
        hasher.update(bytes);
        let validated = validate_utf8_chunk(&mut carry, bytes, &mut combined);
        if validated.invalid {
            invalid_utf8 = true;
            carry.clear();
            continue;
        }
        if validated.valid_len > 0 {
            let Ok(text) = std::str::from_utf8(&combined[..validated.valid_len]) else {
                invalid_utf8 = true;
                carry.clear();
                continue;
            };
            state.feed(text.as_bytes());
        }
    }
    check_cancel(cancel)?;
    if !carry.is_empty() {
        invalid_utf8 = true;
    }
    if invalid_utf8 {
        return Err(ToolError::NotText {
            path: canonical.to_path_buf(),
            reason: NotTextReason::InvalidUtf8,
        });
    }
    state.finish();
    let total_lines = state.line_no;
    let end_line = state.last_line;
    let truncated = state.truncated;
    let digest = hasher.finalize();
    let mut digest_bytes = [0u8; 32];
    digest_bytes.copy_from_slice(&digest);
    let sha256 = Sha256Digest::from_array(digest_bytes);
    let Ok(content) = String::from_utf8(state.selected) else {
        return Err(ToolError::NotText {
            path: canonical.to_path_buf(),
            reason: NotTextReason::InvalidUtf8,
        });
    };
    Ok(FsReadOutput {
        content,
        start_line: offset,
        end_line,
        total_lines,
        truncated,
        sha256,
    })
}

fn fs_list(
    policy: &PolicyEngine,
    args: &FsListArgs,
    cancel: &CancelToken,
) -> Result<FsListOutput, ToolError> {
    check_cancel(cancel)?;
    let raw = args.path.as_deref().unwrap_or(".");
    let resolved = resolve_path(policy, raw)?;
    ensure_readable_target(policy, tool_name("fs.list"), &resolved)?;
    let canonical = resolved.canonical();
    let metadata =
        fs::metadata(canonical).map_err(|error| io_error(canonical, "cannot stat", &error))?;
    if !metadata.is_dir() {
        return Err(ToolError::Io {
            message: format!("cannot list {}: not a directory", canonical.display()),
        });
    }
    let read_dir = fs::read_dir(canonical)
        .map_err(|error| io_error(canonical, "cannot read directory", &error))?;
    let mut entries = Vec::new();
    for entry in read_dir {
        check_cancel(cancel)?;
        let entry =
            entry.map_err(|error| io_error(canonical, "cannot read directory entry in", &error))?;
        let path = entry.path();
        if policy.is_protected_path(&path) {
            continue;
        }
        let file_type = entry
            .file_type()
            .map_err(|error| io_error(&path, "cannot stat", &error))?;
        let kind = if file_type.is_symlink() {
            FsEntryKind::Symlink
        } else if file_type.is_dir() {
            FsEntryKind::Dir
        } else {
            FsEntryKind::File
        };
        let size = if kind == FsEntryKind::File {
            entry.metadata().ok().map(|metadata| metadata.len())
        } else {
            None
        };
        entries.push(FsListEntry {
            name: entry.file_name().to_string_lossy().into_owned(),
            kind,
            size,
        });
    }
    entries.sort_by(|left, right| left.name.cmp(&right.name));
    Ok(FsListOutput { entries })
}

fn compile_glob(pattern: &str) -> Result<GlobMatcher, ToolError> {
    GlobBuilder::new(pattern)
        .literal_separator(true)
        .build()
        .map(|glob| glob.compile_matcher())
        .map_err(|error| ToolError::Validation {
            message: format!("invalid glob pattern `{pattern}`: {error}"),
        })
}

fn build_walker(
    policy: &PolicyEngine,
    root: &Path,
    base: &Path,
    restrict_to_base: bool,
    include_ignored: bool,
) -> Walk {
    let mut builder = WalkBuilder::new(root);
    builder
        .hidden(false)
        .parents(false)
        .ignore(false)
        .git_global(false)
        .git_ignore(!include_ignored)
        .git_exclude(false)
        .require_git(false)
        .follow_links(false);
    let filter_policy = policy.clone();
    let base = base.to_path_buf();
    let root = root.to_path_buf();
    builder.filter_entry(move |entry| {
        let path = entry.path();
        if entry.file_name() == OsStr::new(".git") {
            return false;
        }
        if filter_policy.is_protected_path(path) {
            return false;
        }
        if restrict_to_base {
            return path == root || path.starts_with(&base) || base.starts_with(path);
        }
        true
    });
    builder.build()
}

fn fs_glob(
    policy: &PolicyEngine,
    args: &FsGlobArgs,
    cancel: &CancelToken,
) -> Result<FsGlobOutput, ToolError> {
    check_cancel(cancel)?;
    if args.pattern.is_empty() {
        return Err(ToolError::Validation {
            message: "pattern must not be empty".to_owned(),
        });
    }
    let matcher = compile_glob(&args.pattern)?;
    let raw = args.path.as_deref().unwrap_or(".");
    let resolved = resolve_path(policy, raw)?;
    ensure_readable_target(policy, tool_name("fs.glob"), &resolved)?;
    let base = resolved.canonical().to_path_buf();
    let metadata = fs::metadata(&base).map_err(|error| io_error(&base, "cannot stat", &error))?;
    if !metadata.is_dir() {
        return Err(ToolError::Io {
            message: format!("cannot glob {}: not a directory", base.display()),
        });
    }
    let include_ignored = args.include_ignored.unwrap_or(false);
    let inside = base.starts_with(policy.workspace_root());
    let root = if inside {
        policy.workspace_root().to_path_buf()
    } else {
        base.clone()
    };
    let walker = build_walker(policy, &root, &base, inside, include_ignored);
    let mut matched: Vec<PathBuf> = Vec::new();
    for entry in walker {
        check_cancel(cancel)?;
        let Ok(entry) = entry else {
            continue;
        };
        let path = entry.path();
        if path == base.as_path() {
            continue;
        }
        let Some(file_type) = entry.file_type() else {
            continue;
        };
        if file_type.is_dir() {
            continue;
        }
        let Ok(relative) = path.strip_prefix(&base) else {
            continue;
        };
        let Some(relative) = relative.to_str() else {
            continue;
        };
        if !matcher.is_match(relative) {
            continue;
        }
        if path_display(policy, path).is_none() {
            continue;
        }
        matched.push(path.to_path_buf());
    }
    matched.sort();
    let truncated = matched.len() > FS_GLOB_MAX_PATHS;
    matched.truncate(FS_GLOB_MAX_PATHS);
    let paths = matched
        .iter()
        .filter_map(|path| path_display(policy, path))
        .collect();
    Ok(FsGlobOutput { paths, truncated })
}

struct GrepGlobFilter {
    matcher: GlobMatcher,
    basename_only: bool,
}

impl GrepGlobFilter {
    fn compile(pattern: &str) -> Result<Self, ToolError> {
        if pattern.is_empty() {
            return Err(ToolError::Validation {
                message: "glob must not be empty".to_owned(),
            });
        }
        Ok(Self {
            matcher: compile_glob(pattern)?,
            basename_only: !pattern.contains('/'),
        })
    }

    fn matches(&self, policy: &PolicyEngine, path: &Path) -> bool {
        if self.basename_only {
            return path
                .file_name()
                .and_then(OsStr::to_str)
                .is_some_and(|name| self.matcher.is_match(name));
        }
        let candidate = match path.strip_prefix(policy.workspace_root()) {
            Ok(relative) => relative,
            Err(_) => path,
        };
        candidate
            .to_str()
            .is_some_and(|text| self.matcher.is_match(text))
    }
}

enum GrepFileOutcome {
    Skip,
    Matches {
        matches: Vec<FsGrepMatch>,
        extra_match: bool,
    },
}

struct GrepLineScanner<'a> {
    regex: &'a Regex,
    display: &'a str,
    capacity: usize,
    staged: Vec<FsGrepMatch>,
    extra_match: bool,
    line_no: u64,
    line_active: bool,
    pending_cr: bool,
    line_buffer: Vec<u8>,
    oversized_line: Option<u64>,
}

impl<'a> GrepLineScanner<'a> {
    fn new(regex: &'a Regex, display: &'a str, capacity: usize) -> Self {
        Self {
            regex,
            display,
            capacity,
            staged: Vec::new(),
            extra_match: false,
            line_no: 0,
            line_active: false,
            pending_cr: false,
            line_buffer: Vec::new(),
            oversized_line: None,
        }
    }

    fn is_stopped(&self) -> bool {
        self.oversized_line.is_some()
    }

    fn feed_text(&mut self, text: &str) {
        if self.is_stopped() {
            return;
        }
        let bytes = text.as_bytes();
        let mut segment_start = 0;
        for (index, &byte) in bytes.iter().enumerate() {
            if byte != b'\n' && byte != b'\r' {
                continue;
            }
            if index > segment_start {
                self.push_content(&text[segment_start..index]);
                if self.is_stopped() {
                    return;
                }
            }
            if byte == b'\n' {
                self.feed_newline();
            } else {
                self.feed_cr();
            }
            if self.is_stopped() {
                return;
            }
            segment_start = index + 1;
        }
        if segment_start < text.len() {
            self.push_content(&text[segment_start..]);
        }
    }

    fn finish(&mut self) {
        if self.is_stopped() {
            return;
        }
        if self.pending_cr {
            self.pending_cr = false;
            self.start_line_if_needed();
            self.append_content("\r");
            if self.is_stopped() {
                return;
            }
        }
        if self.line_active {
            self.finish_line();
        }
    }

    fn start_line_if_needed(&mut self) {
        if !self.line_active {
            self.line_active = true;
            self.line_no = self.line_no.saturating_add(1);
            self.line_buffer.clear();
        }
    }

    fn push_content(&mut self, segment: &str) {
        if self.is_stopped() || segment.is_empty() {
            return;
        }
        if self.pending_cr {
            self.pending_cr = false;
            self.start_line_if_needed();
            self.append_content("\r");
            if self.is_stopped() {
                return;
            }
        }
        self.start_line_if_needed();
        self.append_content(segment);
    }

    fn feed_cr(&mut self) {
        if self.pending_cr {
            self.pending_cr = false;
            self.start_line_if_needed();
            self.append_content("\r");
            if self.is_stopped() {
                return;
            }
        }
        self.start_line_if_needed();
        self.pending_cr = true;
    }

    fn feed_newline(&mut self) {
        if self.pending_cr {
            self.pending_cr = false;
        }
        self.start_line_if_needed();
        self.finish_line();
    }

    fn append_content(&mut self, segment: &str) {
        if self.is_stopped() || segment.is_empty() {
            return;
        }
        if self.line_buffer.len().saturating_add(segment.len()) > FS_GREP_MAX_LINE_BYTES {
            self.oversized_line = Some(self.line_no);
            self.line_buffer.clear();
            return;
        }
        self.line_buffer.extend_from_slice(segment.as_bytes());
    }

    fn finish_line(&mut self) {
        if self.is_stopped() {
            self.line_active = false;
            self.line_buffer.clear();
            return;
        }
        let Ok(line) = std::str::from_utf8(&self.line_buffer) else {
            self.line_active = false;
            self.line_buffer.clear();
            return;
        };
        if self.regex.is_match(line) {
            let entry = FsGrepMatch {
                path: self.display.to_owned(),
                line: self.line_no,
                text: capped_match_text(line),
            };
            if self.staged.len() < self.capacity {
                self.staged.push(entry);
            } else {
                self.extra_match = true;
            }
        }
        self.line_active = false;
        self.line_buffer.clear();
    }
}

fn capped_match_text(line: &str) -> String {
    if line.len() <= FS_GREP_MATCH_TEXT_MAX_BYTES {
        return line.to_owned();
    }
    let mut end = FS_GREP_MATCH_TEXT_MAX_BYTES;
    while end > 0 && !line.is_char_boundary(end) {
        end -= 1;
    }
    let mut text = String::with_capacity(end.saturating_add('…'.len_utf8()));
    text.push_str(&line[..end]);
    text.push('…');
    text
}

fn grep_file(
    file: &mut fs::File,
    regex: &Regex,
    display: &str,
    capacity: usize,
    cancel: &CancelToken,
) -> Result<GrepFileOutcome, ToolError> {
    let mut scanner = GrepLineScanner::new(regex, display, capacity);
    let mut chunk = vec![0u8; STREAM_CHUNK_BYTES];
    let mut combined = Vec::with_capacity(STREAM_CHUNK_BYTES + 4);
    let mut carry = Vec::new();
    loop {
        check_cancel(cancel)?;
        let read = match file.read(&mut chunk) {
            Ok(0) => break,
            Ok(read) => read,
            Err(_) => return Ok(GrepFileOutcome::Skip),
        };
        let bytes = &chunk[..read];
        if bytes.contains(&0) {
            return Ok(GrepFileOutcome::Skip);
        }
        let validated = validate_utf8_chunk(&mut carry, bytes, &mut combined);
        if validated.invalid {
            return Ok(GrepFileOutcome::Skip);
        }
        if validated.valid_len > 0 && !scanner.is_stopped() {
            let Ok(text) = std::str::from_utf8(&combined[..validated.valid_len]) else {
                return Ok(GrepFileOutcome::Skip);
            };
            scanner.feed_text(text);
        }
    }
    if !carry.is_empty() {
        return Ok(GrepFileOutcome::Skip);
    }
    scanner.finish();
    if let Some(line) = scanner.oversized_line {
        return Err(ToolError::Validation {
            message: format!(
                "cannot grep {display}: line {line} exceeds the {FS_GREP_MAX_LINE_BYTES}-byte line limit"
            ),
        });
    }
    Ok(GrepFileOutcome::Matches {
        matches: scanner.staged,
        extra_match: scanner.extra_match,
    })
}

fn fs_grep(
    policy: &PolicyEngine,
    args: &FsGrepArgs,
    cancel: &CancelToken,
) -> Result<FsGrepOutput, ToolError> {
    check_cancel(cancel)?;
    let regex = Regex::new(&args.pattern).map_err(|error| ToolError::Validation {
        message: format!("invalid regular expression: {error}"),
    })?;
    let requested_limit = args.limit.unwrap_or(FS_GREP_DEFAULT_LIMIT);
    if requested_limit == 0 {
        return Err(ToolError::Validation {
            message: "limit must be at least 1".to_owned(),
        });
    }
    let limit = requested_limit.min(FS_GREP_MAX_MATCHES);
    let glob_filter = match args.glob.as_deref() {
        Some(pattern) => Some(GrepGlobFilter::compile(pattern)?),
        None => None,
    };
    let raw = args.path.as_deref().unwrap_or(".");
    let resolved = resolve_path(policy, raw)?;
    ensure_readable_target(policy, tool_name("fs.grep"), &resolved)?;
    let base = resolved.canonical().to_path_buf();
    let metadata = fs::metadata(&base).map_err(|error| io_error(&base, "cannot stat", &error))?;
    if !metadata.is_file() && !metadata.is_dir() {
        return Err(ToolError::Io {
            message: format!(
                "cannot grep {}: not a regular file or directory",
                base.display()
            ),
        });
    }
    let include_ignored = args.include_ignored.unwrap_or(false);
    let inside = base.starts_with(policy.workspace_root());
    let root = if inside {
        policy.workspace_root().to_path_buf()
    } else {
        base.clone()
    };
    let walker = build_walker(policy, &root, &base, inside, include_ignored);
    let mut candidates: Vec<PathBuf> = Vec::new();
    for entry in walker {
        check_cancel(cancel)?;
        let Ok(entry) = entry else {
            continue;
        };
        let path = entry.path();
        if path == base.as_path() && metadata.is_dir() {
            continue;
        }
        let Some(file_type) = entry.file_type() else {
            continue;
        };
        if !file_type.is_file() {
            continue;
        }
        if let Some(filter) = &glob_filter
            && !filter.matches(policy, path)
        {
            continue;
        }
        candidates.push(path.to_path_buf());
    }
    candidates.sort();
    let mut matches: Vec<FsGrepMatch> = Vec::new();
    let mut truncated = false;
    'files: for path in &candidates {
        check_cancel(cancel)?;
        let Ok(canonical) = fs::canonicalize(path) else {
            continue;
        };
        if policy.is_protected_path(&canonical) {
            continue;
        }
        if inside {
            if !canonical.starts_with(policy.workspace_root()) {
                continue;
            }
        } else if !canonical.starts_with(&base) {
            continue;
        }
        let Some(display) = path_display(policy, path) else {
            continue;
        };
        let Ok(mut file) = fs::File::open(&canonical) else {
            continue;
        };
        let remaining = as_usize(limit.saturating_sub(as_u64(matches.len())));
        match grep_file(&mut file, &regex, &display, remaining, cancel)? {
            GrepFileOutcome::Skip => {}
            GrepFileOutcome::Matches {
                matches: staged,
                extra_match,
            } => {
                matches.extend(staged);
                if extra_match {
                    truncated = true;
                    break 'files;
                }
            }
        }
    }
    Ok(FsGrepOutput { matches, truncated })
}

enum ExistingFile {
    Missing,
    File { bytes: Vec<u8>, mode: u32 },
}

fn read_existing(path: &Path) -> Result<ExistingFile, ToolError> {
    match fs::metadata(path) {
        Ok(metadata) => {
            if metadata.is_dir() {
                return Err(ToolError::Io {
                    message: format!("{} is a directory", path.display()),
                });
            }
            if !metadata.is_file() {
                return Err(ToolError::Io {
                    message: format!("{} is not a regular file", path.display()),
                });
            }
            if metadata.len() > FS_EXISTING_MAX_BYTES {
                return Err(ToolError::Validation {
                    message: format!(
                        "existing file {} is too large for write/edit ({} bytes; limit {} bytes)",
                        path.display(),
                        metadata.len(),
                        FS_EXISTING_MAX_BYTES
                    ),
                });
            }
            let bytes = fs::read(path).map_err(|error| io_error(path, "cannot read", &error))?;
            let mode = metadata.permissions().mode() & 0o7777;
            Ok(ExistingFile::File { bytes, mode })
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(ExistingFile::Missing),
        Err(error) => Err(io_error(path, "cannot stat", &error)),
    }
}

fn prepare_parent(policy: &PolicyEngine, target: &Path) -> Result<(), ToolError> {
    let Some(parent) = target.parent() else {
        return Err(ToolError::Io {
            message: format!("path {} has no parent directory", target.display()),
        });
    };
    match fs::metadata(parent) {
        Ok(metadata) if metadata.is_dir() => return Ok(()),
        Ok(_) => {
            return Err(ToolError::Io {
                message: format!("parent {} is not a directory", parent.display()),
            });
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(io_error(parent, "cannot stat parent", &error)),
    }
    if !target.starts_with(policy.workspace_root()) {
        return Err(ToolError::Io {
            message: format!("parent directory {} does not exist", parent.display()),
        });
    }
    fs::create_dir_all(parent)
        .map_err(|error| io_error(parent, "cannot create parent directory", &error))?;
    let canonical_parent = fs::canonicalize(parent)
        .map_err(|error| io_error(parent, "cannot canonicalize parent directory", &error))?;
    if !canonical_parent.starts_with(policy.workspace_root()) {
        return Err(ToolError::PathEscape {
            path: canonical_parent,
        });
    }
    Ok(())
}

fn atomic_write(
    target: &Path,
    content: &[u8],
    existing_mode: Option<u32>,
) -> Result<(), ToolError> {
    let Some(parent) = target.parent() else {
        return Err(ToolError::Io {
            message: format!("path {} has no parent directory", target.display()),
        });
    };
    let mut temp_path = PathBuf::new();
    let mut opened = None;
    for _ in 0..TEMP_FILE_ATTEMPTS {
        let counter = TEMP_FILE_COUNTER.fetch_add(1, Ordering::Relaxed);
        let candidate = parent.join(format!(".harutal-tmp-{}-{counter}", std::process::id()));
        let mut options = OpenOptions::new();
        options
            .write(true)
            .create_new(true)
            .mode(existing_mode.unwrap_or(0o666));
        match options.open(&candidate) {
            Ok(file) => {
                temp_path = candidate;
                opened = Some(file);
                break;
            }
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(error) => {
                return Err(io_error(parent, "cannot create temporary file in", &error));
            }
        }
    }
    let Some(mut file) = opened else {
        return Err(ToolError::Io {
            message: format!(
                "cannot create a unique temporary file in {}",
                parent.display()
            ),
        });
    };
    let write_result = (|| -> std::io::Result<()> {
        file.write_all(content)?;
        if let Some(mode) = existing_mode {
            file.set_permissions(Permissions::from_mode(mode))?;
        }
        file.sync_all()?;
        Ok(())
    })();
    if let Err(error) = write_result {
        drop(file);
        drop(fs::remove_file(&temp_path));
        return Err(io_error(&temp_path, "cannot write temporary file", &error));
    }
    drop(file);
    if let Err(error) = fs::rename(&temp_path, target) {
        drop(fs::remove_file(&temp_path));
        return Err(io_error(
            target,
            "cannot rename temporary file onto",
            &error,
        ));
    }
    Ok(())
}

struct BoundedDiffWriter {
    buffer: Vec<u8>,
    total: usize,
    limit: usize,
}

impl BoundedDiffWriter {
    fn new(limit: usize) -> Self {
        Self {
            buffer: Vec::new(),
            total: 0,
            limit,
        }
    }

    fn finish(self) -> String {
        let mut kept = utf8_prefix(self.buffer);
        if self.total <= self.limit {
            return kept;
        }
        loop {
            let marker = format!(
                "\n[diff truncated: {} bytes omitted]\n",
                self.total.saturating_sub(kept.len())
            );
            if kept.len().saturating_add(marker.len()) <= self.limit {
                kept.push_str(&marker);
                return kept;
            }
            let max_content = self.limit.saturating_sub(marker.len());
            if max_content >= kept.len() {
                return kept;
            }
            truncate_to_char_boundary(&mut kept, max_content);
        }
    }
}

impl std::io::Write for BoundedDiffWriter {
    fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
        let remaining = self.limit.saturating_sub(self.buffer.len());
        let take = remaining.min(data.len());
        self.buffer.extend_from_slice(&data[..take]);
        self.total = self.total.saturating_add(data.len());
        Ok(data.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn utf8_prefix(bytes: Vec<u8>) -> String {
    match String::from_utf8(bytes) {
        Ok(text) => text,
        Err(error) => {
            let valid = error.utf8_error().valid_up_to();
            let mut bytes = error.into_bytes();
            bytes.truncate(valid);
            String::from_utf8(bytes).unwrap_or_default()
        }
    }
}

fn truncate_to_char_boundary(text: &mut String, max_bytes: usize) {
    if text.len() <= max_bytes {
        return;
    }
    let mut end = max_bytes;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    text.truncate(end);
}

fn unified_diff(display: &str, old: &str, new: &str) -> String {
    let diff = TextDiff::from_lines(old, new);
    let mut unified = diff.unified_diff();
    let display = display.trim_start_matches('/');
    unified.context_radius(3);
    unified.header(&format!("a/{display}"), &format!("b/{display}"));
    let mut writer = BoundedDiffWriter::new(FS_DIFF_MAX_BYTES);
    if unified.to_writer(&mut writer).is_err() {
        return String::new();
    }
    writer.finish()
}

fn compute_first_changed_line(old: &str, new: &str) -> Option<u64> {
    if old == new {
        return None;
    }
    let diff = TextDiff::from_lines(old, new);
    for op in diff.ops() {
        match *op {
            DiffOp::Equal { .. } => {}
            DiffOp::Insert { old_index, .. }
            | DiffOp::Delete { old_index, .. }
            | DiffOp::Replace { old_index, .. } => {
                return Some(as_u64(old_index.saturating_add(1)));
            }
        }
    }
    None
}

fn fs_write(
    policy: &PolicyEngine,
    args: &FsWriteArgs,
    cancel: &CancelToken,
) -> Result<FsWriteOutput, ToolError> {
    check_cancel(cancel)?;
    let resolved = resolve_path(policy, &args.path)?;
    ensure_writable_target(policy, tool_name("fs.write"), &resolved)?;
    let canonical = resolved.canonical().to_path_buf();
    let display = display_path(policy, &canonical);
    let existing = read_existing(&canonical)?;
    if let Some(expected) = args.expected_sha256 {
        match &existing {
            ExistingFile::Missing => {
                return Err(ToolError::Validation {
                    message: format!(
                        "expected_sha256 mismatch for {display}: file does not exist (expected {expected})"
                    ),
                });
            }
            ExistingFile::File { bytes, .. } => {
                let actual = Sha256Digest::from_bytes(bytes);
                if actual != expected {
                    return Err(ToolError::Validation {
                        message: format!(
                            "expected_sha256 mismatch for {display}: expected {expected}, actual {actual}"
                        ),
                    });
                }
            }
        }
    }
    let created = matches!(existing, ExistingFile::Missing);
    let existing_mode = match &existing {
        ExistingFile::File { mode, .. } => Some(*mode),
        ExistingFile::Missing => None,
    };
    let diff = match &existing {
        ExistingFile::Missing => {
            if args.content.is_empty() {
                None
            } else {
                Some(unified_diff(&display, "", &args.content))
            }
        }
        ExistingFile::File { bytes, .. } => match text_content(bytes) {
            Some(old) if old != args.content => Some(unified_diff(&display, old, &args.content)),
            _ => None,
        },
    };
    prepare_parent(policy, &canonical)?;
    atomic_write(&canonical, args.content.as_bytes(), existing_mode)?;
    let sha256 = Sha256Digest::from_bytes(args.content.as_bytes());
    Ok(FsWriteOutput {
        bytes: as_u64(args.content.len()),
        lines: count_lines(&args.content),
        created,
        diff,
        sha256,
    })
}

struct EditHunkSpec {
    old_string: String,
    new_string: String,
    replace_all: bool,
}

fn validate_hunk(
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

fn normalize_edit_hunks(args: &FsEditArgs) -> Result<Vec<EditHunkSpec>, ToolError> {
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

fn line_of_offset(content: &str, offset: usize) -> u64 {
    let prefix = content.get(..offset).unwrap_or(content);
    as_u64(prefix.bytes().filter(|byte| *byte == b'\n').count()).saturating_add(1)
}

fn format_line_list(lines: &[u64]) -> String {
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

fn normalize_whitespace(line: &str) -> String {
    line.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn whitespace_near_match(content: &str, old: &str) -> Option<(u64, u64)> {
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

fn actual_lines(content: &str, start_line: u64, span: u64) -> String {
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

fn zero_match_error(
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

fn apply_hunk(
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

fn fs_edit(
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

fn param(name: &str, ty: ValueType, required: bool, description: &str) -> ParamSpec {
    ParamSpec {
        name: name.to_owned(),
        ty,
        required,
        description: description.to_owned(),
    }
}

fn field(name: &str, ty: ValueType, required: bool, description: &str) -> FieldSpec {
    FieldSpec {
        name: name.to_owned(),
        ty,
        required,
        description: description.to_owned(),
    }
}

fn object(name: &str, fields: Vec<FieldSpec>) -> ValueType {
    ValueType::Object {
        name: name.to_owned(),
        fields,
    }
}

fn list(inner: ValueType) -> ValueType {
    ValueType::List(Box::new(inner))
}

fn literal(values: &[&str]) -> ValueType {
    ValueType::Literal(values.iter().map(|value| (*value).to_owned()).collect())
}

const fn read_only_annotations() -> ToolAnnotations {
    ToolAnnotations {
        read_only: true,
        destructive: false,
        idempotent: true,
        open_world: false,
    }
}

const fn write_annotations() -> ToolAnnotations {
    ToolAnnotations {
        read_only: false,
        destructive: true,
        idempotent: false,
        open_world: false,
    }
}

fn descriptor(
    name: &str,
    description: &str,
    params: Vec<ParamSpec>,
    returns: ValueType,
    annotations: ToolAnnotations,
) -> ToolDescriptor {
    ToolDescriptor {
        name: tool_name(name),
        display_name: name.to_owned(),
        description: description.to_owned(),
        params,
        returns,
        annotations,
        version: "1".to_owned(),
    }
}

fn build_descriptors() -> Vec<ToolDescriptor> {
    vec![
        descriptor(
            "fs.read",
            "Read a UTF-8 text file.",
            vec![
                param(
                    "path",
                    ValueType::Str,
                    true,
                    "Workspace-relative or absolute path to read.",
                ),
                param(
                    "offset",
                    ValueType::Int,
                    false,
                    "Optional 1-based starting line.",
                ),
                param(
                    "limit",
                    ValueType::Int,
                    false,
                    "Optional maximum number of lines (default 2000).",
                ),
            ],
            object(
                "FsReadResult",
                vec![
                    field(
                        "content",
                        ValueType::Str,
                        true,
                        "Raw clean UTF-8 text without injected line prefixes.",
                    ),
                    field(
                        "start_line",
                        ValueType::Int,
                        true,
                        "1-based line number of the first returned line.",
                    ),
                    field(
                        "end_line",
                        ValueType::Int,
                        true,
                        "1-based line number of the last returned line.",
                    ),
                    field(
                        "total_lines",
                        ValueType::Int,
                        true,
                        "Total line count of the file.",
                    ),
                    field(
                        "truncated",
                        ValueType::Bool,
                        true,
                        "Whether the read was truncated by the 1 MiB cap.",
                    ),
                    field(
                        "sha256",
                        ValueType::Str,
                        true,
                        "SHA-256 digest of the full file.",
                    ),
                ],
            ),
            read_only_annotations(),
        ),
        descriptor(
            "fs.list",
            "List directory entries sorted by name.",
            vec![param(
                "path",
                ValueType::Str,
                false,
                "Optional directory path (default `.`).",
            )],
            object(
                "FsListResult",
                vec![field(
                    "entries",
                    list(object(
                        "FsListEntry",
                        vec![
                            field(
                                "name",
                                ValueType::Str,
                                true,
                                "Entry name relative to the listed directory.",
                            ),
                            field(
                                "kind",
                                literal(&["file", "dir", "symlink"]),
                                true,
                                "Entry kind.",
                            ),
                            field(
                                "size",
                                ValueType::Int,
                                false,
                                "File size in bytes, when available.",
                            ),
                        ],
                    )),
                    true,
                    "Entries sorted by name.",
                )],
            ),
            read_only_annotations(),
        ),
        descriptor(
            "fs.glob",
            "Find workspace files by glob pattern.",
            vec![
                param("pattern", ValueType::Str, true, "Glob pattern to match."),
                param(
                    "path",
                    ValueType::Str,
                    false,
                    "Optional base directory path.",
                ),
                param(
                    "include_ignored",
                    ValueType::Bool,
                    false,
                    "Whether to include `.gitignore`d paths (still pruning `.git/`).",
                ),
            ],
            object(
                "FsGlobResult",
                vec![
                    field(
                        "paths",
                        list(ValueType::Str),
                        true,
                        "Workspace-relative paths in deterministic order.",
                    ),
                    field(
                        "truncated",
                        ValueType::Bool,
                        true,
                        "Whether the path cap truncated the result.",
                    ),
                ],
            ),
            read_only_annotations(),
        ),
        descriptor(
            "fs.grep",
            "Search workspace files with a Rust regular expression.",
            vec![
                param(
                    "pattern",
                    ValueType::Str,
                    true,
                    "Rust regular expression to search for.",
                ),
                param(
                    "path",
                    ValueType::Str,
                    false,
                    "Optional file or directory path.",
                ),
                param("glob", ValueType::Str, false, "Optional glob filter."),
                param(
                    "limit",
                    ValueType::Int,
                    false,
                    "Optional match cap (default 200).",
                ),
                param(
                    "include_ignored",
                    ValueType::Bool,
                    false,
                    "Whether to include `.gitignore`d paths (still pruning `.git/`).",
                ),
            ],
            object(
                "FsGrepResult",
                vec![
                    field(
                        "matches",
                        list(object(
                            "FsGrepMatch",
                            vec![
                                field(
                                    "path",
                                    ValueType::Str,
                                    true,
                                    "Workspace-relative file path.",
                                ),
                                field("line", ValueType::Int, true, "1-based line number."),
                                field("text", ValueType::Str, true, "Matching line text."),
                            ],
                        )),
                        true,
                        "Matches in deterministic order.",
                    ),
                    field(
                        "truncated",
                        ValueType::Bool,
                        true,
                        "Whether the match cap truncated the result.",
                    ),
                ],
            ),
            read_only_annotations(),
        ),
        descriptor(
            "fs.write",
            "Write a UTF-8 file atomically.",
            vec![
                param(
                    "path",
                    ValueType::Str,
                    true,
                    "Workspace-relative or absolute path to write.",
                ),
                param("content", ValueType::Str, true, "Full file content."),
                param(
                    "expected_sha256",
                    ValueType::Str,
                    false,
                    "Optional optimistic-lock digest of the expected current file.",
                ),
            ],
            object(
                "FsWriteResult",
                vec![
                    field("bytes", ValueType::Int, true, "Number of bytes written."),
                    field("lines", ValueType::Int, true, "Number of lines written."),
                    field(
                        "created",
                        ValueType::Bool,
                        true,
                        "Whether the file was newly created.",
                    ),
                    field(
                        "diff",
                        ValueType::Str,
                        false,
                        "Optional unified diff against the previous content.",
                    ),
                    field(
                        "sha256",
                        ValueType::Str,
                        true,
                        "SHA-256 digest of the written content.",
                    ),
                ],
            ),
            write_annotations(),
        ),
        descriptor(
            "fs.edit",
            "Edit a UTF-8 file with exact text replacements.",
            vec![
                param(
                    "path",
                    ValueType::Str,
                    true,
                    "Workspace-relative or absolute path to edit.",
                ),
                param(
                    "old_string",
                    ValueType::Str,
                    false,
                    "Single-edit exact text to replace.",
                ),
                param(
                    "new_string",
                    ValueType::Str,
                    false,
                    "Single-edit replacement text.",
                ),
                param(
                    "replace_all",
                    ValueType::Bool,
                    false,
                    "Whether the single edit replaces every occurrence.",
                ),
                param(
                    "edits",
                    list(object(
                        "FsEditHunk",
                        vec![
                            field("old_string", ValueType::Str, true, "Exact text to replace."),
                            field("new_string", ValueType::Str, true, "Replacement text."),
                            field(
                                "replace_all",
                                ValueType::Bool,
                                false,
                                "Whether to replace every occurrence of `old_string`.",
                            ),
                        ],
                    )),
                    false,
                    "Optional atomic multi-hunk edit batch.",
                ),
                param(
                    "expected_sha256",
                    ValueType::Str,
                    false,
                    "Optional optimistic-lock digest of the expected current file.",
                ),
            ],
            object(
                "FsEditResult",
                vec![
                    field(
                        "replacements",
                        ValueType::Int,
                        true,
                        "Number of replacements applied.",
                    ),
                    field(
                        "diff",
                        ValueType::Str,
                        true,
                        "Unified diff of the applied edits.",
                    ),
                    field(
                        "first_changed_line",
                        ValueType::Int,
                        false,
                        "1-based line number of the first changed line.",
                    ),
                    field(
                        "sha256",
                        ValueType::Str,
                        true,
                        "SHA-256 digest of the edited content.",
                    ),
                ],
            ),
            write_annotations(),
        ),
    ]
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::symlink;

    use harutal_core::ids::SessionId;
    use harutal_core::policy::PermissionMode;
    use harutal_core::tools::{ContextStatsArgs, FsEditHunk};
    use tempfile::TempDir;

    use super::*;

    fn workspace() -> (TempDir, FsExecutor) {
        workspace_with_protected(&[])
    }

    fn workspace_with_protected(protected: &[&str]) -> (TempDir, FsExecutor) {
        let dir = tempfile::tempdir().unwrap();
        let protected_paths: Vec<PathBuf> =
            protected.iter().map(|name| dir.path().join(name)).collect();
        let policy = PolicyEngine::with_protected_paths(dir.path(), protected_paths).unwrap();
        let executor = FsExecutor::new(policy);
        (dir, executor)
    }

    fn context(executor: &FsExecutor) -> ToolContext {
        ToolContext {
            session_id: SessionId::default(),
            workspace_root: executor.policy().workspace_root().to_path_buf(),
            permission_mode: PermissionMode::WorkspaceWrite,
        }
    }

    fn run(executor: &FsExecutor, call: HostToolCall) -> Result<HostToolOutput, ToolError> {
        executor.execute(&context(executor), call, &CancelToken::new())
    }

    fn write_bytes(dir: &Path, relative: &str, bytes: &[u8]) {
        let path = dir.join(relative);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(path, bytes).unwrap();
    }

    fn write_text(dir: &Path, relative: &str, content: &str) {
        write_bytes(dir, relative, content.as_bytes());
    }

    fn read_text(dir: &Path, relative: &str) -> String {
        fs::read_to_string(dir.join(relative)).unwrap()
    }

    fn read_call(path: &str, offset: Option<u64>, limit: Option<u64>) -> HostToolCall {
        HostToolCall::FsRead(FsReadArgs {
            path: path.to_owned(),
            offset,
            limit,
        })
    }

    fn list_call(path: Option<&str>) -> HostToolCall {
        HostToolCall::FsList(FsListArgs {
            path: path.map(str::to_owned),
        })
    }

    fn glob_call(pattern: &str, path: Option<&str>, include_ignored: Option<bool>) -> HostToolCall {
        HostToolCall::FsGlob(FsGlobArgs {
            pattern: pattern.to_owned(),
            path: path.map(str::to_owned),
            include_ignored,
        })
    }

    fn grep_call(
        pattern: &str,
        path: Option<&str>,
        glob: Option<&str>,
        limit: Option<u64>,
        include_ignored: Option<bool>,
    ) -> HostToolCall {
        HostToolCall::FsGrep(FsGrepArgs {
            pattern: pattern.to_owned(),
            path: path.map(str::to_owned),
            glob: glob.map(str::to_owned),
            limit,
            include_ignored,
        })
    }

    fn write_call(
        path: &str,
        content: &str,
        expected_sha256: Option<Sha256Digest>,
    ) -> HostToolCall {
        HostToolCall::FsWrite(FsWriteArgs {
            path: path.to_owned(),
            content: content.to_owned(),
            expected_sha256,
        })
    }

    fn edit_call_single(
        path: &str,
        old_string: &str,
        new_string: &str,
        replace_all: Option<bool>,
        expected_sha256: Option<Sha256Digest>,
    ) -> HostToolCall {
        HostToolCall::FsEdit(FsEditArgs {
            path: path.to_owned(),
            old_string: Some(old_string.to_owned()),
            new_string: Some(new_string.to_owned()),
            replace_all,
            edits: None,
            expected_sha256,
        })
    }

    fn edit_call_batch(
        path: &str,
        edits: Vec<FsEditHunk>,
        expected_sha256: Option<Sha256Digest>,
    ) -> HostToolCall {
        HostToolCall::FsEdit(FsEditArgs {
            path: path.to_owned(),
            old_string: None,
            new_string: None,
            replace_all: None,
            edits: Some(edits),
            expected_sha256,
        })
    }

    fn hunk(old_string: &str, new_string: &str, replace_all: Option<bool>) -> FsEditHunk {
        FsEditHunk {
            old_string: old_string.to_owned(),
            new_string: new_string.to_owned(),
            replace_all,
        }
    }

    fn read_ok(result: Result<HostToolOutput, ToolError>) -> FsReadOutput {
        match result {
            Ok(HostToolOutput::FsRead(output)) => output,
            other => panic!("expected fs.read output, got {other:?}"),
        }
    }

    fn list_ok(result: Result<HostToolOutput, ToolError>) -> FsListOutput {
        match result {
            Ok(HostToolOutput::FsList(output)) => output,
            other => panic!("expected fs.list output, got {other:?}"),
        }
    }

    fn glob_ok(result: Result<HostToolOutput, ToolError>) -> FsGlobOutput {
        match result {
            Ok(HostToolOutput::FsGlob(output)) => output,
            other => panic!("expected fs.glob output, got {other:?}"),
        }
    }

    fn grep_ok(result: Result<HostToolOutput, ToolError>) -> FsGrepOutput {
        match result {
            Ok(HostToolOutput::FsGrep(output)) => output,
            other => panic!("expected fs.grep output, got {other:?}"),
        }
    }

    fn write_ok(result: Result<HostToolOutput, ToolError>) -> FsWriteOutput {
        match result {
            Ok(HostToolOutput::FsWrite(output)) => output,
            other => panic!("expected fs.write output, got {other:?}"),
        }
    }

    fn edit_ok(result: Result<HostToolOutput, ToolError>) -> FsEditOutput {
        match result {
            Ok(HostToolOutput::FsEdit(output)) => output,
            other => panic!("expected fs.edit output, got {other:?}"),
        }
    }

    fn validation_message(result: Result<HostToolOutput, ToolError>) -> String {
        match result {
            Err(ToolError::Validation { message }) => message,
            other => panic!("expected validation error, got {other:?}"),
        }
    }

    fn not_text_reason(result: Result<HostToolOutput, ToolError>) -> NotTextReason {
        match result {
            Err(ToolError::NotText { reason, .. }) => reason,
            other => panic!("expected NOT_TEXT error, got {other:?}"),
        }
    }

    fn no_temp_files_in(dir: &Path) {
        for entry in fs::read_dir(dir).unwrap() {
            let name = entry.unwrap().file_name().to_string_lossy().into_owned();
            assert!(
                !name.starts_with(".harutal-tmp-"),
                "unexpected temporary file {name}"
            );
        }
    }

    fn setup_ignore_fixture(dir: &Path) {
        write_text(dir, ".git/config", "git config\n");
        write_text(dir, ".git/ignored-in-git.txt", "needle in git\n");
        write_text(dir, ".github/workflows/ci.yml", "name: ci\nneedle\n");
        write_text(dir, ".gitignore", "target/\n*.log\n!important.log\n");
        write_text(dir, "target/debug/app.txt", "needle in target\n");
        write_text(dir, "nested/.gitignore", "generated/\n");
        write_text(dir, "nested/generated/x.rs", "needle generated\n");
        write_text(dir, "nested/keep.rs", "needle nested\n");
        write_text(dir, "src/main.rs", "fn main() {\n    // needle\n}\n");
        write_text(dir, "root.rs", "needle root\n");
        write_text(dir, "logs/app.log", "needle log\n");
        write_text(dir, "logs/important.log", "needle important\n");
        write_text(dir, ".hidden", "needle hidden\n");
        write_bytes(dir, "binary.bin", b"needle\0binary");
        write_bytes(dir, "invalid-utf8.txt", b"needle \xff\xfe");
    }

    #[test]
    fn descriptors_cover_all_six_fs_tools_in_canonical_order() {
        let list = descriptors();
        let names: Vec<&str> = list.iter().map(|d| d.name.as_ref()).collect();
        assert_eq!(
            names,
            [
                "fs.read", "fs.list", "fs.glob", "fs.grep", "fs.write", "fs.edit"
            ]
        );
        for descriptor in &list[..4] {
            assert!(
                descriptor.annotations.read_only,
                "{} must be read-only",
                descriptor.name
            );
            assert!(!descriptor.annotations.destructive);
            assert!(descriptor.annotations.idempotent);
            assert!(!descriptor.annotations.open_world);
        }
        for descriptor in &list[4..] {
            assert!(!descriptor.annotations.read_only);
            assert!(descriptor.annotations.destructive);
            assert!(!descriptor.annotations.idempotent);
            assert!(!descriptor.annotations.open_world);
        }
        for descriptor in &list {
            assert_eq!(descriptor.version, "1");
            assert_eq!(descriptor.display_name, descriptor.name.as_ref());
        }
        let ValueType::Object { name, fields } = &list[0].returns else {
            panic!("fs.read must return an object");
        };
        assert_eq!(name, "FsReadResult");
        let field_names: Vec<&str> = fields.iter().map(|field| field.name.as_str()).collect();
        assert_eq!(
            field_names,
            [
                "content",
                "start_line",
                "end_line",
                "total_lines",
                "truncated",
                "sha256"
            ]
        );
        let read_params: Vec<&str> = list[0]
            .params
            .iter()
            .map(|param| param.name.as_str())
            .collect();
        assert_eq!(read_params, ["path", "offset", "limit"]);
        let ValueType::Object { name, fields } = &list[5].returns else {
            panic!("fs.edit must return an object");
        };
        assert_eq!(name, "FsEditResult");
        let field_names: Vec<&str> = fields.iter().map(|field| field.name.as_str()).collect();
        assert_eq!(
            field_names,
            ["replacements", "diff", "first_changed_line", "sha256"]
        );
        let (_dir, executor) = workspace();
        assert_eq!(executor.descriptors().len(), 6);
    }

    #[test]
    fn read_returns_raw_text_with_line_metadata() {
        let (dir, executor) = workspace();
        let bytes = b"alpha\nbeta\ngamma\n";
        write_bytes(dir.path(), "sample.txt", bytes);
        let expected_hash = Sha256Digest::from_bytes(bytes);
        let output = read_ok(run(&executor, read_call("sample.txt", None, None)));
        assert_eq!(output.content, "alpha\nbeta\ngamma\n");
        assert_eq!(output.start_line, 1);
        assert_eq!(output.end_line, 3);
        assert_eq!(output.total_lines, 3);
        assert!(!output.truncated);
        assert_eq!(output.sha256, expected_hash);
        assert!(!output.content.contains("1: "));

        let output = read_ok(run(&executor, read_call("sample.txt", Some(2), Some(1))));
        assert_eq!(output.content, "beta\n");
        assert_eq!(output.start_line, 2);
        assert_eq!(output.end_line, 2);
        assert_eq!(output.total_lines, 3);
        assert!(!output.truncated);

        let output = read_ok(run(&executor, read_call("sample.txt", Some(2), Some(5))));
        assert_eq!(output.content, "beta\ngamma\n");
        assert_eq!(output.start_line, 2);
        assert_eq!(output.end_line, 3);

        let output = read_ok(run(&executor, read_call("sample.txt", Some(4), None)));
        assert_eq!(output.content, "");
        assert_eq!(output.start_line, 4);
        assert_eq!(output.end_line, 3);
        assert_eq!(output.total_lines, 3);
        assert!(!output.truncated);

        write_text(dir.path(), "no-newline.txt", "one\ntwo");
        let output = read_ok(run(&executor, read_call("no-newline.txt", None, None)));
        assert_eq!(output.content, "one\ntwo");
        assert_eq!(output.start_line, 1);
        assert_eq!(output.end_line, 2);
        assert_eq!(output.total_lines, 2);

        write_text(dir.path(), "empty.txt", "");
        let output = read_ok(run(&executor, read_call("empty.txt", None, None)));
        assert_eq!(output.content, "");
        assert_eq!(output.start_line, 1);
        assert_eq!(output.end_line, 0);
        assert_eq!(output.total_lines, 0);
        assert!(!output.truncated);

        write_text(dir.path(), "crlf.txt", "a\r\nb\r\n");
        let output = read_ok(run(&executor, read_call("crlf.txt", None, None)));
        assert_eq!(output.content, "a\r\nb\r\n");
        assert_eq!(output.total_lines, 2);
        assert_eq!(output.end_line, 2);

        write_text(dir.path(), "unicode.txt", "héllo 🌍\n");
        let output = read_ok(run(&executor, read_call("unicode.txt", None, None)));
        assert_eq!(output.content, "héllo 🌍\n");
        assert_eq!(output.total_lines, 1);

        let absolute = dir.path().join("sample.txt").to_string_lossy().into_owned();
        let output = read_ok(run(&executor, read_call(&absolute, None, None)));
        assert_eq!(output.content, "alpha\nbeta\ngamma\n");
    }

    #[test]
    fn read_default_limit_is_two_thousand_lines() {
        let (dir, executor) = workspace();
        let content: String = (0..2005).map(|index| format!("line{index}\n")).collect();
        write_text(dir.path(), "many.txt", &content);
        let output = read_ok(run(&executor, read_call("many.txt", None, None)));
        assert_eq!(output.start_line, 1);
        assert_eq!(output.end_line, 2000);
        assert_eq!(output.total_lines, 2005);
        assert!(!output.truncated);
        assert_eq!(output.content.lines().count(), 2000);
        assert!(output.content.starts_with("line0\n"));
        assert!(output.content.ends_with("line1999\n"));
    }

    #[test]
    fn read_validates_offset_and_limit() {
        let (dir, executor) = workspace();
        write_text(dir.path(), "sample.txt", "a\n");
        let message = validation_message(run(&executor, read_call("sample.txt", Some(0), None)));
        assert!(message.contains("offset"), "message: {message}");
        let message = validation_message(run(&executor, read_call("sample.txt", None, Some(0))));
        assert!(message.contains("limit"), "message: {message}");
    }

    #[test]
    fn read_rejects_binary_and_invalid_utf8_without_lossy_decoding() {
        let (dir, executor) = workspace();
        let canonical = dir.path().canonicalize().unwrap();

        write_bytes(dir.path(), "blob.bin", b"abc\0def");
        let error = run(&executor, read_call("blob.bin", None, None)).unwrap_err();
        assert_eq!(not_text_reason(Err(error.clone())), NotTextReason::Binary);
        let value = serde_json::to_value(&error).unwrap();
        assert_eq!(value["code"], serde_json::json!("NOT_TEXT"));
        assert_eq!(value["details"]["kind"], serde_json::json!("not_text"));
        assert_eq!(value["details"]["reason"], serde_json::json!("binary"));
        assert_eq!(
            value["details"]["path"],
            serde_json::json!(canonical.join("blob.bin"))
        );

        write_bytes(dir.path(), "latin1.txt", b"ok\xff\xfe");
        let error = run(&executor, read_call("latin1.txt", None, None)).unwrap_err();
        assert_eq!(
            not_text_reason(Err(error.clone())),
            NotTextReason::InvalidUtf8
        );
        let value = serde_json::to_value(&error).unwrap();
        assert_eq!(
            value["details"]["reason"],
            serde_json::json!("invalid_utf8")
        );

        write_bytes(dir.path(), "both.bin", b"\0\xff");
        assert_eq!(
            not_text_reason(run(&executor, read_call("both.bin", None, None))),
            NotTextReason::Binary
        );

        write_bytes(dir.path(), "late-nul.txt", b"first\nsecond\0\n");
        assert_eq!(
            not_text_reason(run(&executor, read_call("late-nul.txt", Some(1), Some(1)))),
            NotTextReason::Binary
        );
    }

    #[test]
    fn read_truncates_at_one_mib_line_and_char_boundaries() {
        let (dir, executor) = workspace();
        let line1 = format!("{}\n", "a".repeat(600_000));
        let line2 = format!("{}\n", "b".repeat(600_000));
        write_text(dir.path(), "big-lines.txt", &format!("{line1}{line2}"));
        let output = read_ok(run(&executor, read_call("big-lines.txt", None, None)));
        assert!(output.truncated);
        assert_eq!(output.content, line1);
        assert_eq!(output.start_line, 1);
        assert_eq!(output.end_line, 1);
        assert_eq!(output.total_lines, 2);

        let giant = "é".repeat(700_000);
        write_text(dir.path(), "giant.txt", &giant);
        let output = read_ok(run(&executor, read_call("giant.txt", Some(1), Some(10))));
        assert!(output.truncated);
        assert_eq!(output.content.len(), 1_048_576);
        assert!(output.content.chars().all(|ch| ch == 'é'));
        assert_eq!(output.start_line, 1);
        assert_eq!(output.end_line, 1);
        assert_eq!(output.total_lines, 1);
        assert_eq!(output.sha256, Sha256Digest::from_bytes(giant.as_bytes()));

        let three_byte = format!("{}\nsecond\n", "€".repeat(400_000));
        write_text(dir.path(), "giant-three.txt", &three_byte);
        let output = read_ok(run(&executor, read_call("giant-three.txt", None, None)));
        assert!(output.truncated);
        assert_eq!(output.content.len(), 1_048_575);
        assert!(output.content.chars().all(|ch| ch == '€'));
        assert_eq!(output.end_line, 1);
        assert_eq!(output.total_lines, 2);
    }

    #[test]
    fn read_reports_missing_and_directory_paths() {
        let (dir, executor) = workspace();
        let error = run(&executor, read_call("missing.txt", None, None)).unwrap_err();
        assert!(matches!(error, ToolError::Io { .. }));
        fs::create_dir_all(dir.path().join("subdir")).unwrap();
        let error = run(&executor, read_call("subdir", None, None)).unwrap_err();
        assert!(matches!(error, ToolError::Io { .. }));
    }

    #[test]
    fn list_sorts_includes_hidden_and_reports_kinds_and_sizes() {
        let (dir, executor) = workspace();
        write_text(dir.path(), "b.txt", "hello");
        write_text(dir.path(), ".hidden", "hi");
        write_text(dir.path(), "adir/inner.txt", "x");
        symlink("b.txt", dir.path().join("link")).unwrap();
        let output = list_ok(run(&executor, list_call(None)));
        let names: Vec<&str> = output
            .entries
            .iter()
            .map(|entry| entry.name.as_str())
            .collect();
        assert_eq!(names, [".hidden", "adir", "b.txt", "link"]);
        assert_eq!(output.entries[0].kind, FsEntryKind::File);
        assert_eq!(output.entries[0].size, Some(2));
        assert_eq!(output.entries[1].kind, FsEntryKind::Dir);
        assert_eq!(output.entries[1].size, None);
        assert_eq!(output.entries[2].kind, FsEntryKind::File);
        assert_eq!(output.entries[2].size, Some(5));
        assert_eq!(output.entries[3].kind, FsEntryKind::Symlink);
        assert_eq!(output.entries[3].size, None);

        let sub = list_ok(run(&executor, list_call(Some("adir"))));
        assert_eq!(sub.entries.len(), 1);
        assert_eq!(sub.entries[0].name, "inner.txt");

        let error = run(&executor, list_call(Some("b.txt"))).unwrap_err();
        assert!(matches!(error, ToolError::Io { .. }));
    }

    #[test]
    fn glob_default_honors_gitignore_negation_dotfiles_and_prunes_git() {
        let (dir, executor) = workspace();
        setup_ignore_fixture(dir.path());
        let output = glob_ok(run(&executor, glob_call("**/*", None, None)));
        assert!(!output.truncated);
        assert_eq!(
            output.paths,
            [
                ".github/workflows/ci.yml",
                ".gitignore",
                ".hidden",
                "binary.bin",
                "invalid-utf8.txt",
                "logs/important.log",
                "nested/.gitignore",
                "nested/keep.rs",
                "root.rs",
                "src/main.rs"
            ]
        );

        let output = glob_ok(run(&executor, glob_call("**/*", None, Some(true))));
        assert!(!output.truncated);
        assert_eq!(
            output.paths,
            [
                ".github/workflows/ci.yml",
                ".gitignore",
                ".hidden",
                "binary.bin",
                "invalid-utf8.txt",
                "logs/app.log",
                "logs/important.log",
                "nested/.gitignore",
                "nested/generated/x.rs",
                "nested/keep.rs",
                "root.rs",
                "src/main.rs",
                "target/debug/app.txt"
            ]
        );

        let output = glob_ok(run(&executor, glob_call("**/*.rs", Some("nested"), None)));
        assert_eq!(output.paths, ["nested/keep.rs"]);

        let output = glob_ok(run(&executor, glob_call("*.rs", None, None)));
        assert_eq!(output.paths, ["root.rs"]);

        let output = glob_ok(run(&executor, glob_call("**/*", Some(".git"), None)));
        assert!(output.paths.is_empty());
        assert!(!output.truncated);

        let output = glob_ok(run(&executor, glob_call("**/*", Some(".git"), Some(true))));
        assert!(output.paths.is_empty());

        let message = validation_message(run(&executor, glob_call("[", None, None)));
        assert!(message.contains("invalid glob"), "message: {message}");
        let error = run(&executor, glob_call("**/*", Some("root.rs"), None)).unwrap_err();
        assert!(matches!(error, ToolError::Io { .. }));
    }

    #[test]
    fn glob_honors_gitignore_without_a_git_directory() {
        let (dir, executor) = workspace();
        write_text(dir.path(), ".gitignore", "ignored.txt\n");
        write_text(dir.path(), "ignored.txt", "ignored\n");
        write_text(dir.path(), "kept.txt", "kept\n");
        let output = glob_ok(run(&executor, glob_call("**/*", None, None)));
        assert_eq!(output.paths, [".gitignore", "kept.txt"]);
    }

    #[test]
    fn glob_and_grep_only_honor_gitignore_files() {
        let (dir, executor) = workspace();
        write_text(dir.path(), ".ignore", "ignored-by-dotignore.txt\n");
        write_text(dir.path(), ".git/info/exclude", "excluded-by-info.txt\n");
        write_text(dir.path(), "ignored-by-dotignore.txt", "needle dotignore\n");
        write_text(dir.path(), "excluded-by-info.txt", "needle info\n");
        let output = glob_ok(run(&executor, glob_call("**/*", None, None)));
        assert_eq!(
            output.paths,
            [
                ".ignore",
                "excluded-by-info.txt",
                "ignored-by-dotignore.txt"
            ]
        );
        let output = grep_ok(run(&executor, grep_call("needle", None, None, None, None)));
        let paths: Vec<&str> = output
            .matches
            .iter()
            .map(|entry| entry.path.as_str())
            .collect();
        assert_eq!(paths, ["excluded-by-info.txt", "ignored-by-dotignore.txt"]);
    }

    #[test]
    fn glob_cap_counts_only_non_ignored_results() {
        let (dir, executor) = workspace();
        write_text(dir.path(), ".gitignore", "aaa_ignored/\n");
        let ignored = dir.path().join("aaa_ignored");
        fs::create_dir_all(&ignored).unwrap();
        for index in 0..1200 {
            fs::write(ignored.join(format!("ignored-{index:04}.txt")), "x").unwrap();
        }
        let kept = dir.path().join("zzz");
        fs::create_dir_all(&kept).unwrap();
        for index in 0..1000 {
            fs::write(kept.join(format!("file-{index:04}.txt")), "x").unwrap();
        }
        let output = glob_ok(run(&executor, glob_call("**/*.txt", None, None)));
        assert_eq!(output.paths.len(), 1000);
        assert!(!output.truncated);
        assert!(output.paths.iter().all(|path| path.starts_with("zzz/")));
        assert_eq!(
            output.paths.first().map(String::as_str),
            Some("zzz/file-0000.txt")
        );
        assert_eq!(
            output.paths.last().map(String::as_str),
            Some("zzz/file-0999.txt")
        );

        fs::write(kept.join("file-1000.txt"), "x").unwrap();
        let output = glob_ok(run(&executor, glob_call("**/*.txt", None, None)));
        assert_eq!(output.paths.len(), 1000);
        assert!(output.truncated);
        assert!(output.paths.iter().all(|path| path.starts_with("zzz/")));
    }

    #[test]
    fn grep_default_honors_gitignore_dotfiles_and_skips_binary() {
        let (dir, executor) = workspace();
        setup_ignore_fixture(dir.path());
        let output = grep_ok(run(&executor, grep_call("needle", None, None, None, None)));
        assert!(!output.truncated);
        let matches: Vec<(&str, u64, &str)> = output
            .matches
            .iter()
            .map(|entry| (entry.path.as_str(), entry.line, entry.text.as_str()))
            .collect();
        assert_eq!(
            matches,
            [
                (".github/workflows/ci.yml", 2, "needle"),
                (".hidden", 1, "needle hidden"),
                ("logs/important.log", 1, "needle important"),
                ("nested/keep.rs", 1, "needle nested"),
                ("root.rs", 1, "needle root"),
                ("src/main.rs", 2, "    // needle")
            ]
        );

        let output = grep_ok(run(
            &executor,
            grep_call("needle", None, None, None, Some(true)),
        ));
        let paths: Vec<&str> = output
            .matches
            .iter()
            .map(|entry| entry.path.as_str())
            .collect();
        assert!(paths.contains(&"logs/app.log"));
        assert!(paths.contains(&"nested/generated/x.rs"));
        assert!(paths.contains(&"target/debug/app.txt"));
        assert!(paths.iter().all(|path| !path.starts_with(".git/")));
        assert!(
            paths
                .iter()
                .all(|path| *path != "binary.bin" && *path != "invalid-utf8.txt")
        );

        let output = grep_ok(run(
            &executor,
            grep_call("needle", None, Some("*.rs"), None, None),
        ));
        let paths: Vec<&str> = output
            .matches
            .iter()
            .map(|entry| entry.path.as_str())
            .collect();
        assert_eq!(paths, ["nested/keep.rs", "root.rs", "src/main.rs"]);

        let output = grep_ok(run(
            &executor,
            grep_call("needle", None, Some("src/*.rs"), None, None),
        ));
        let paths: Vec<&str> = output
            .matches
            .iter()
            .map(|entry| entry.path.as_str())
            .collect();
        assert_eq!(paths, ["src/main.rs"]);

        let output = grep_ok(run(
            &executor,
            grep_call("needle", Some("nested"), None, None, None),
        ));
        let paths: Vec<&str> = output
            .matches
            .iter()
            .map(|entry| entry.path.as_str())
            .collect();
        assert_eq!(paths, ["nested/keep.rs"]);

        let output = grep_ok(run(
            &executor,
            grep_call("needle", Some("src/main.rs"), None, None, None),
        ));
        assert_eq!(output.matches.len(), 1);
        assert_eq!(output.matches[0].line, 2);

        let absolute = dir.path().join("root.rs").to_string_lossy().into_owned();
        let output = grep_ok(run(
            &executor,
            grep_call("needle", Some(&absolute), None, None, None),
        ));
        assert_eq!(output.matches.len(), 1);
        assert_eq!(output.matches[0].path, "root.rs");

        let output = grep_ok(run(
            &executor,
            grep_call("needle", Some(".git"), None, None, None),
        ));
        assert!(output.matches.is_empty());

        let output = grep_ok(run(
            &executor,
            grep_call("needle", Some("target/debug/app.txt"), None, None, None),
        ));
        assert!(output.matches.is_empty());
        let output = grep_ok(run(
            &executor,
            grep_call(
                "needle",
                Some("target/debug/app.txt"),
                None,
                None,
                Some(true),
            ),
        ));
        assert_eq!(output.matches.len(), 1);

        let message = validation_message(run(&executor, grep_call("(", None, None, None, None)));
        assert!(message.contains("regular expression"), "message: {message}");
        let message = validation_message(run(
            &executor,
            grep_call("needle", None, None, Some(0), None),
        ));
        assert!(message.contains("limit"), "message: {message}");
    }

    #[test]
    fn grep_caps_matches_and_reports_truncation() {
        let (dir, executor) = workspace();
        let content: String = (0..205).map(|index| format!("hit {index}\n")).collect();
        write_text(dir.path(), "many.txt", &content);
        let output = grep_ok(run(
            &executor,
            grep_call("^hit ", Some("many.txt"), None, None, None),
        ));
        assert_eq!(output.matches.len(), 200);
        assert!(output.truncated);
        assert_eq!(output.matches[0].line, 1);
        assert_eq!(output.matches[199].line, 200);

        let output = grep_ok(run(
            &executor,
            grep_call("^hit ", Some("many.txt"), None, Some(2), None),
        ));
        assert_eq!(output.matches.len(), 2);
        assert!(output.truncated);

        let output = grep_ok(run(
            &executor,
            grep_call("^hit ", Some("many.txt"), None, Some(1000), None),
        ));
        assert_eq!(output.matches.len(), 200);
        assert!(output.truncated);

        let output = grep_ok(run(
            &executor,
            grep_call("^hit 20[0-4]$", Some("many.txt"), None, Some(5), None),
        ));
        assert_eq!(output.matches.len(), 5);
        assert!(!output.truncated);
    }

    #[test]
    fn grep_cap_counts_only_non_ignored_results() {
        let (dir, executor) = workspace();
        write_text(dir.path(), ".gitignore", "aaa_ignored/\n");
        write_text(dir.path(), "aaa_ignored/many.txt", &"hit\n".repeat(250));
        write_text(dir.path(), "zzz/one.txt", "hit\nhit\nhit\n");
        let output = grep_ok(run(&executor, grep_call("^hit$", None, None, None, None)));
        assert_eq!(output.matches.len(), 3);
        assert!(!output.truncated);
        assert!(
            output
                .matches
                .iter()
                .all(|entry| entry.path == "zzz/one.txt"),
            "matches: {:?}",
            output.matches
        );

        let output = grep_ok(run(
            &executor,
            grep_call("^hit$", None, None, None, Some(true)),
        ));
        assert_eq!(output.matches.len(), 200);
        assert!(output.truncated);
        assert!(
            output
                .matches
                .iter()
                .all(|entry| entry.path == "aaa_ignored/many.txt")
        );
    }

    #[test]
    fn grep_strips_cr_and_skips_binary_and_invalid_utf8() {
        let (dir, executor) = workspace();
        write_text(dir.path(), "crlf.txt", "first\r\nneedle here\r\n");
        write_bytes(dir.path(), "binary.bin", b"needle\0");
        write_bytes(dir.path(), "bad-utf8.txt", b"needle \xff");
        let output = grep_ok(run(&executor, grep_call("needle", None, None, None, None)));
        assert_eq!(output.matches.len(), 1);
        assert_eq!(output.matches[0].path, "crlf.txt");
        assert_eq!(output.matches[0].line, 2);
        assert_eq!(output.matches[0].text, "needle here");
    }

    #[test]
    fn write_creates_parents_atomically_and_returns_diff_and_digest() {
        let (dir, executor) = workspace();
        let output = write_ok(run(
            &executor,
            write_call("nested/deep/new.txt", "hello\nworld\n", None),
        ));
        assert!(output.created);
        assert_eq!(output.bytes, 12);
        assert_eq!(output.lines, 2);
        assert_eq!(output.sha256, Sha256Digest::from_bytes(b"hello\nworld\n"));
        let diff = output.diff.as_ref().unwrap();
        assert!(diff.contains("--- a/nested/deep/new.txt"), "diff: {diff}");
        assert!(diff.contains("+++ b/nested/deep/new.txt"), "diff: {diff}");
        assert!(diff.contains("+hello"), "diff: {diff}");
        assert!(diff.contains("+world"), "diff: {diff}");
        assert_eq!(
            read_text(dir.path(), "nested/deep/new.txt"),
            "hello\nworld\n"
        );
        no_temp_files_in(&dir.path().join("nested/deep"));

        let output = write_ok(run(
            &executor,
            write_call("nested/deep/new.txt", "bye\n", None),
        ));
        assert!(!output.created);
        assert_eq!(output.bytes, 4);
        assert_eq!(output.lines, 1);
        let diff = output.diff.as_ref().unwrap();
        assert!(diff.contains("-hello"), "diff: {diff}");
        assert!(diff.contains("+bye"), "diff: {diff}");
        assert_eq!(read_text(dir.path(), "nested/deep/new.txt"), "bye\n");

        let output = write_ok(run(
            &executor,
            write_call("nested/deep/new.txt", "bye\n", None),
        ));
        assert!(!output.created);
        assert!(output.diff.is_none());

        let output = write_ok(run(&executor, write_call("empty.txt", "", None)));
        assert!(output.created);
        assert_eq!(output.bytes, 0);
        assert_eq!(output.lines, 0);
        assert!(output.diff.is_none());
        assert_eq!(read_text(dir.path(), "empty.txt"), "");
    }

    #[test]
    fn write_preserves_existing_mode_bits() {
        let (dir, executor) = workspace();
        let script = dir.path().join("run.sh");
        write_text(dir.path(), "run.sh", "#!/bin/sh\necho old\n");
        fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
        write_ok(run(
            &executor,
            write_call("run.sh", "#!/bin/sh\necho new\n", None),
        ));
        assert_eq!(
            fs::metadata(&script).unwrap().permissions().mode() & 0o777,
            0o755
        );
        assert_eq!(read_text(dir.path(), "run.sh"), "#!/bin/sh\necho new\n");

        let private = dir.path().join("private.txt");
        write_text(dir.path(), "private.txt", "old");
        fs::set_permissions(&private, fs::Permissions::from_mode(0o640)).unwrap();
        write_ok(run(&executor, write_call("private.txt", "new", None)));
        assert_eq!(
            fs::metadata(&private).unwrap().permissions().mode() & 0o777,
            0o640
        );

        write_ok(run(&executor, write_call("fresh.txt", "new", None)));
        let mode = fs::metadata(dir.path().join("fresh.txt"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode & 0o111, 0, "new files must not be executable");
        assert_eq!(mode & 0o600, 0o600, "new files must be owner read/write");
    }

    #[test]
    fn write_and_edit_enforce_expected_sha256() {
        let (dir, executor) = workspace();
        write_text(dir.path(), "locked.txt", "v1\n");
        let good = Sha256Digest::from_bytes(b"v1\n");
        let output = write_ok(run(&executor, write_call("locked.txt", "v2\n", Some(good))));
        assert_eq!(output.sha256, Sha256Digest::from_bytes(b"v2\n"));
        assert_eq!(read_text(dir.path(), "locked.txt"), "v2\n");

        let message =
            validation_message(run(&executor, write_call("locked.txt", "v3\n", Some(good))));
        assert!(
            message.contains("expected_sha256 mismatch"),
            "message: {message}"
        );
        assert!(message.contains(&good.to_hex()), "message: {message}");
        assert_eq!(read_text(dir.path(), "locked.txt"), "v2\n");

        let message = validation_message(run(
            &executor,
            write_call("missing.txt", "x", Some(Sha256Digest::from_bytes(b"x"))),
        ));
        assert!(message.contains("does not exist"), "message: {message}");
        assert!(!dir.path().join("missing.txt").exists());

        let current = Sha256Digest::from_bytes(b"v2\n");
        let output = edit_ok(run(
            &executor,
            edit_call_single("locked.txt", "v2", "v3", None, Some(current)),
        ));
        assert_eq!(output.replacements, 1);
        assert_eq!(read_text(dir.path(), "locked.txt"), "v3\n");

        let message = validation_message(run(
            &executor,
            edit_call_single("locked.txt", "v3", "v4", None, Some(current)),
        ));
        assert!(
            message.contains("expected_sha256 mismatch"),
            "message: {message}"
        );
        assert_eq!(read_text(dir.path(), "locked.txt"), "v3\n");
    }

    #[test]
    fn writes_and_edits_deny_git_internals_credentials_and_symlink_escapes() {
        let (dir, executor) = workspace_with_protected(&["credentials.toml"]);
        write_text(dir.path(), "credentials.toml", "secret-token\n");
        write_text(dir.path(), ".git/config", "[core]\n");
        write_text(dir.path(), "ok.txt", "ok\n");
        fs::hard_link(
            dir.path().join("credentials.toml"),
            dir.path().join("hardlink.txt"),
        )
        .unwrap();

        for call in [
            read_call("credentials.toml", None, None),
            write_call("credentials.toml", "x", None),
            edit_call_single("credentials.toml", "secret", "x", None, None),
            read_call("hardlink.txt", None, None),
            write_call("hardlink.txt", "x", None),
            edit_call_single("hardlink.txt", "secret", "x", None, None),
        ] {
            let error = run(&executor, call).unwrap_err();
            match error {
                ToolError::PermissionDenied { reason, .. } => {
                    assert!(reason.contains("credentials"), "reason: {reason}");
                }
                other => panic!("expected credentials denial, got {other:?}"),
            }
        }
        assert_eq!(read_text(dir.path(), "credentials.toml"), "secret-token\n");

        let listing = list_ok(run(&executor, list_call(None)));
        let names: Vec<&str> = listing
            .entries
            .iter()
            .map(|entry| entry.name.as_str())
            .collect();
        assert!(!names.contains(&"credentials.toml"));
        assert!(!names.contains(&"hardlink.txt"));
        let glob = glob_ok(run(&executor, glob_call("**/*", None, None)));
        assert!(glob.paths.iter().all(|path| !path.contains("credentials")));
        assert!(glob.paths.iter().all(|path| !path.contains("hardlink")));
        let grep = grep_ok(run(
            &executor,
            grep_call("secret-token", None, None, None, None),
        ));
        assert!(grep.matches.is_empty());

        for call in [
            write_call(".git/config", "x", None),
            edit_call_single(".git/config", "[core]", "x", None, None),
            write_call(".git/new-dir/file.txt", "x", None),
        ] {
            let error = run(&executor, call).unwrap_err();
            match error {
                ToolError::PermissionDenied { reason, .. } => {
                    assert!(reason.contains(".git"), "reason: {reason}");
                }
                other => panic!("expected .git denial, got {other:?}"),
            }
        }
        let output = read_ok(run(&executor, read_call(".git/config", None, None)));
        assert_eq!(output.content, "[core]\n");
        let git_listing = list_ok(run(&executor, list_call(Some(".git"))));
        assert_eq!(git_listing.entries.len(), 1);
        assert_eq!(git_listing.entries[0].name, "config");
        symlink(".git/config", dir.path().join("gitlink.txt")).unwrap();
        let error = run(&executor, write_call("gitlink.txt", "x", None)).unwrap_err();
        assert!(matches!(error, ToolError::PermissionDenied { .. }));
        assert_eq!(read_text(dir.path(), ".git/config"), "[core]\n");

        let outside = tempfile::tempdir().unwrap();
        write_text(outside.path(), "outside.txt", "outside secret\n");
        write_text(outside.path(), "outdir/inside.txt", "outside dir\n");
        symlink(
            outside.path().join("outside.txt"),
            dir.path().join("escape.txt"),
        )
        .unwrap();
        symlink(outside.path().join("outdir"), dir.path().join("linkdir")).unwrap();
        for call in [
            read_call("escape.txt", None, None),
            write_call("escape.txt", "x", None),
            edit_call_single("escape.txt", "outside", "x", None, None),
            write_call("linkdir/new.txt", "x", None),
        ] {
            let error = run(&executor, call).unwrap_err();
            assert!(
                matches!(error, ToolError::PathEscape { .. }),
                "got {error:?}"
            );
        }
        let grep = grep_ok(run(&executor, grep_call("outside", None, None, None, None)));
        assert!(grep.matches.is_empty());
        let glob = glob_ok(run(&executor, glob_call("**/*", None, None)));
        assert!(glob.paths.iter().all(|path| !path.starts_with("linkdir/")));
        assert!(!outside.path().join("outdir/new.txt").exists());

        let output = read_ok(run(&executor, read_call("src/../ok.txt", None, None)));
        assert_eq!(output.content, "ok\n");
    }

    #[test]
    fn edit_single_replacement_reports_diff_and_first_changed_line() {
        let (dir, executor) = workspace();
        write_text(dir.path(), "lines.txt", "line1\nline2\nline3\n");
        let output = edit_ok(run(
            &executor,
            edit_call_single("lines.txt", "line2", "LINE2", None, None),
        ));
        assert_eq!(output.replacements, 1);
        assert_eq!(output.first_changed_line, Some(2));
        assert_eq!(
            output.sha256,
            Sha256Digest::from_bytes(b"line1\nLINE2\nline3\n")
        );
        assert!(
            output.diff.contains("--- a/lines.txt"),
            "diff: {}",
            output.diff
        );
        assert!(
            output.diff.contains("+++ b/lines.txt"),
            "diff: {}",
            output.diff
        );
        assert!(output.diff.contains("-line2"), "diff: {}", output.diff);
        assert!(output.diff.contains("+LINE2"), "diff: {}", output.diff);
        assert_eq!(read_text(dir.path(), "lines.txt"), "line1\nLINE2\nline3\n");
        no_temp_files_in(dir.path());

        write_text(dir.path(), "repeat.txt", "a\na\na\n");
        let output = edit_ok(run(
            &executor,
            edit_call_single("repeat.txt", "a", "b", Some(true), None),
        ));
        assert_eq!(output.replacements, 3);
        assert_eq!(output.first_changed_line, Some(1));
        assert_eq!(read_text(dir.path(), "repeat.txt"), "b\nb\nb\n");

        write_text(dir.path(), "append.txt", "line1\nline2\nline3\n");
        let output = edit_ok(run(
            &executor,
            edit_call_single("append.txt", "line3\n", "line3\nline4\n", None, None),
        ));
        assert_eq!(output.replacements, 1);
        assert_eq!(output.first_changed_line, Some(4));
        assert_eq!(
            read_text(dir.path(), "append.txt"),
            "line1\nline2\nline3\nline4\n"
        );
    }

    #[test]
    fn edit_rejects_empty_noop_and_invalid_argument_shapes() {
        let (dir, executor) = workspace();
        write_text(dir.path(), "file.txt", "one\ntwo\n");
        let before = read_text(dir.path(), "file.txt");

        let message = validation_message(run(
            &executor,
            edit_call_single("file.txt", "", "x", None, None),
        ));
        assert!(message.contains("must not be empty"), "message: {message}");

        let message = validation_message(run(
            &executor,
            edit_call_single("file.txt", "one", "one", None, None),
        ));
        assert!(message.contains("no-op"), "message: {message}");

        let message = validation_message(run(
            &executor,
            edit_call_batch("file.txt", Vec::new(), None),
        ));
        assert!(message.contains("at least one hunk"), "message: {message}");

        let mixed = HostToolCall::FsEdit(FsEditArgs {
            path: "file.txt".to_owned(),
            old_string: Some("one".to_owned()),
            new_string: Some("ONE".to_owned()),
            replace_all: None,
            edits: Some(vec![hunk("two", "TWO", None)]),
            expected_sha256: None,
        });
        let message = validation_message(run(&executor, mixed));
        assert!(message.contains("not both"), "message: {message}");

        let missing_new = HostToolCall::FsEdit(FsEditArgs {
            path: "file.txt".to_owned(),
            old_string: Some("one".to_owned()),
            new_string: None,
            replace_all: None,
            edits: None,
            expected_sha256: None,
        });
        let message = validation_message(run(&executor, missing_new));
        assert!(message.contains("required"), "message: {message}");

        let message = validation_message(run(
            &executor,
            edit_call_batch(
                "file.txt",
                vec![hunk("one", "ONE", None), hunk("two", "two", None)],
                None,
            ),
        ));
        assert!(message.contains("edits[1]"), "message: {message}");
        assert!(message.contains("no-op"), "message: {message}");

        let message = validation_message(run(
            &executor,
            edit_call_batch(
                "file.txt",
                vec![hunk("one", "ONE", None), hunk("", "X", None)],
                None,
            ),
        ));
        assert!(message.contains("edits[1]"), "message: {message}");
        assert!(message.contains("must not be empty"), "message: {message}");

        assert_eq!(read_text(dir.path(), "file.txt"), before);
    }

    #[test]
    fn edit_multi_match_reports_exact_line_numbers() {
        let (dir, executor) = workspace();
        write_text(dir.path(), "dups.txt", "a\nx\nb\nx\nc\nx\n");
        let before = read_text(dir.path(), "dups.txt");
        let message = validation_message(run(
            &executor,
            edit_call_single("dups.txt", "x", "y", None, None),
        ));
        assert!(
            message.contains("3 times at lines 2, 4, 6"),
            "message: {message}"
        );
        assert_eq!(read_text(dir.path(), "dups.txt"), before);

        let output = edit_ok(run(
            &executor,
            edit_call_single("dups.txt", "x", "y", Some(true), None),
        ));
        assert_eq!(output.replacements, 3);
        assert_eq!(read_text(dir.path(), "dups.txt"), "a\ny\nb\ny\nc\ny\n");

        let before = read_text(dir.path(), "dups.txt");
        let message = validation_message(run(
            &executor,
            edit_call_batch(
                "dups.txt",
                vec![hunk("a", "A", None), hunk("y", "z", None)],
                None,
            ),
        ));
        assert!(message.contains("edits[1]"), "message: {message}");
        assert!(message.contains("lines 2, 4, 6"), "message: {message}");
        assert_eq!(read_text(dir.path(), "dups.txt"), before);
    }

    #[test]
    fn edit_zero_match_reports_crlf_and_whitespace_near_misses() {
        let (dir, executor) = workspace();
        write_text(dir.path(), "crlf.txt", "alpha\r\nbeta\r\ngamma\r\n");
        let before = read_text(dir.path(), "crlf.txt");
        let message = validation_message(run(
            &executor,
            edit_call_single("crlf.txt", "beta\ngamma", "X", None, None),
        ));
        assert!(message.contains("CRLF line endings"), "message: {message}");
        assert!(message.contains("line 2"), "message: {message}");
        assert!(message.contains("2: beta"), "message: {message}");
        assert!(message.contains("3: gamma"), "message: {message}");
        assert_eq!(read_text(dir.path(), "crlf.txt"), before);

        write_text(dir.path(), "lf.txt", "alpha\nbeta\ngamma\n");
        let message = validation_message(run(
            &executor,
            edit_call_single("lf.txt", "beta\r\ngamma", "X", None, None),
        ));
        assert!(message.contains("LF line endings"), "message: {message}");
        assert!(message.contains("line 2"), "message: {message}");

        write_text(dir.path(), "ws.txt", "fn main() {\n    let x = 1;\n}\n");
        let before = read_text(dir.path(), "ws.txt");
        let message = validation_message(run(
            &executor,
            edit_call_single("ws.txt", "fn main() {\n  let x = 1;\n}", "X", None, None),
        ));
        assert!(message.contains("whitespace"), "message: {message}");
        assert!(message.contains("line 1"), "message: {message}");
        assert!(message.contains("2:     let x = 1;"), "message: {message}");
        assert_eq!(read_text(dir.path(), "ws.txt"), before);

        let message = validation_message(run(
            &executor,
            edit_call_single("ws.txt", "nowhere", "X", None, None),
        ));
        assert!(
            message.contains("not found in ws.txt"),
            "message: {message}"
        );
        assert!(!message.contains("near-match"), "message: {message}");
        assert_eq!(read_text(dir.path(), "ws.txt"), before);
    }

    #[test]
    fn edit_applies_atomic_multi_hunk_batch_and_rolls_back_failures() {
        let (dir, executor) = workspace();
        write_text(dir.path(), "multi.txt", "one\ntwo\nthree\nfour\n");
        let output = edit_ok(run(
            &executor,
            edit_call_batch(
                "multi.txt",
                vec![
                    hunk("one", "ONE", None),
                    hunk("three", "THREE", None),
                    hunk("two", "TWO", None),
                ],
                None,
            ),
        ));
        assert_eq!(output.replacements, 3);
        assert_eq!(output.first_changed_line, Some(1));
        assert!(output.diff.contains("-one"), "diff: {}", output.diff);
        assert!(output.diff.contains("+ONE"), "diff: {}", output.diff);
        assert!(output.diff.contains("-three"), "diff: {}", output.diff);
        assert!(output.diff.contains("+THREE"), "diff: {}", output.diff);
        assert_eq!(
            read_text(dir.path(), "multi.txt"),
            "ONE\nTWO\nTHREE\nfour\n"
        );
        no_temp_files_in(dir.path());

        write_text(dir.path(), "seq.txt", "a\n");
        let output = edit_ok(run(
            &executor,
            edit_call_batch(
                "seq.txt",
                vec![hunk("a", "b", None), hunk("b", "c", None)],
                None,
            ),
        ));
        assert_eq!(output.replacements, 2);
        assert_eq!(read_text(dir.path(), "seq.txt"), "c\n");

        write_text(dir.path(), "rep.txt", "x x x\ny\n");
        let output = edit_ok(run(
            &executor,
            edit_call_batch(
                "rep.txt",
                vec![hunk("x", "X", Some(true)), hunk("y", "Y", None)],
                None,
            ),
        ));
        assert_eq!(output.replacements, 4);
        assert_eq!(read_text(dir.path(), "rep.txt"), "X X X\nY\n");

        write_text(dir.path(), "rollback.txt", "one\ntwo\n");
        let before = read_text(dir.path(), "rollback.txt");
        let message = validation_message(run(
            &executor,
            edit_call_batch(
                "rollback.txt",
                vec![hunk("one", "ONE", None), hunk("absent", "X", None)],
                None,
            ),
        ));
        assert!(message.contains("edits[1]"), "message: {message}");
        assert!(message.contains("not found"), "message: {message}");
        assert_eq!(read_text(dir.path(), "rollback.txt"), before);
        no_temp_files_in(dir.path());
    }

    #[test]
    fn edit_rejects_binary_invalid_utf8_missing_and_preserves_mode() {
        let (dir, executor) = workspace();
        write_bytes(dir.path(), "binary.bin", b"bin\0ary");
        let error = run(
            &executor,
            edit_call_single("binary.bin", "bin", "BIN", None, None),
        )
        .unwrap_err();
        assert_eq!(not_text_reason(Err(error)), NotTextReason::Binary);

        write_bytes(dir.path(), "bad-utf8.txt", b"\xffneedle");
        let error = run(
            &executor,
            edit_call_single("bad-utf8.txt", "needle", "x", None, None),
        )
        .unwrap_err();
        assert_eq!(not_text_reason(Err(error)), NotTextReason::InvalidUtf8);

        let error = run(
            &executor,
            edit_call_single("missing.txt", "a", "b", None, None),
        )
        .unwrap_err();
        assert!(matches!(error, ToolError::Io { .. }));
        fs::create_dir_all(dir.path().join("adir")).unwrap();
        let error = run(&executor, edit_call_single("adir", "a", "b", None, None)).unwrap_err();
        assert!(matches!(error, ToolError::Io { .. }));

        let script = dir.path().join("run.sh");
        write_text(dir.path(), "run.sh", "#!/bin/sh\necho old\n");
        fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
        edit_ok(run(
            &executor,
            edit_call_single("run.sh", "old", "new", None, None),
        ));
        assert_eq!(
            fs::metadata(&script).unwrap().permissions().mode() & 0o777,
            0o755
        );
        assert_eq!(read_text(dir.path(), "run.sh"), "#!/bin/sh\necho new\n");
    }

    #[test]
    fn cancelled_token_returns_cancelled_without_side_effects() {
        let (dir, executor) = workspace();
        write_text(dir.path(), "a.txt", "hello\n");
        let cancel = CancelToken::new();
        cancel.cancel();
        let ctx = context(&executor);
        for call in [
            read_call("a.txt", None, None),
            list_call(None),
            glob_call("**/*", None, None),
            grep_call("hello", None, None, None, None),
            write_call("a.txt", "changed", None),
            edit_call_single("a.txt", "hello", "bye", None, None),
        ] {
            let error = executor.execute(&ctx, call, &cancel).unwrap_err();
            assert!(matches!(error, ToolError::Cancelled), "got {error:?}");
        }
        assert_eq!(read_text(dir.path(), "a.txt"), "hello\n");
    }

    #[test]
    fn execute_rejects_non_filesystem_tool_calls() {
        let (dir, executor) = workspace();
        let error = run(
            &executor,
            HostToolCall::ContextStats(ContextStatsArgs { range: None }),
        )
        .unwrap_err();
        assert!(matches!(error, ToolError::Validation { .. }));
        let error = run(
            &executor,
            HostToolCall::ShellExec(harutal_core::tools::ShellExecArgs {
                command: "true".to_owned(),
                cwd: None,
                timeout_ms: None,
            }),
        )
        .unwrap_err();
        assert!(matches!(error, ToolError::Validation { .. }));
        assert!(dir.path().exists());
    }

    #[test]
    fn outside_workspace_paths_are_handled_after_policy_gate() {
        let (_dir, executor) = workspace();
        let outside = tempfile::tempdir().unwrap();
        write_text(outside.path(), "existing.txt", "old\n");
        let target = outside.path().join("existing.txt");
        let target_text = target.to_string_lossy().into_owned();
        let output = read_ok(run(&executor, read_call(&target_text, None, None)));
        assert_eq!(output.content, "old\n");
        let output = write_ok(run(&executor, write_call(&target_text, "new\n", None)));
        assert!(!output.created);
        assert_eq!(read_text(outside.path(), "existing.txt"), "new\n");

        let missing = outside.path().join("missing-dir").join("file.txt");
        let missing_text = missing.to_string_lossy().into_owned();
        let error = run(&executor, write_call(&missing_text, "x", None)).unwrap_err();
        assert!(matches!(error, ToolError::Io { .. }));
        assert!(!outside.path().join("missing-dir").exists());
    }

    #[test]
    fn descriptors_generate_deterministic_sdk_source() {
        let list = descriptors();
        let sdk = harutal_runtime::sdk::generate_sdk(&list);
        for expected in [
            "# tools.fs.read\n",
            "async def read(*, path: str, offset: int | None = None, limit: int | None = None) -> FsReadResult: ...",
            "# tools.fs.list\n",
            "async def list(*, path: str | None = None) -> FsListResult: ...",
            "# tools.fs.glob\n",
            "async def glob(*, pattern: str, path: str | None = None, include_ignored: bool | None = None) -> FsGlobResult: ...",
            "# tools.fs.grep\n",
            "async def grep(*, pattern: str, path: str | None = None, glob: str | None = None, limit: int | None = None, include_ignored: bool | None = None) -> FsGrepResult: ...",
            "# tools.fs.write\n",
            "async def write(*, path: str, content: str, expected_sha256: str | None = None) -> FsWriteResult: ...",
            "# tools.fs.edit\n",
            "async def edit(*, path: str, old_string: str | None = None, new_string: str | None = None, replace_all: bool | None = None, edits: list[FsEditHunk] | None = None, expected_sha256: str | None = None) -> FsEditResult: ...",
            "class FsReadResult(TypedDict):",
            "class FsListResult(TypedDict):",
            "class FsListEntry(TypedDict):",
            "class FsGlobResult(TypedDict):",
            "class FsGrepResult(TypedDict):",
            "class FsGrepMatch(TypedDict):",
            "class FsWriteResult(TypedDict):",
            "class FsEditResult(TypedDict):",
            "class FsEditHunk(TypedDict):",
        ] {
            assert!(
                sdk.source.contains(expected),
                "SDK missing `{expected}`:\n{}",
                sdk.source
            );
        }
        let again = harutal_runtime::sdk::generate_sdk(&list);
        assert_eq!(sdk.source, again.source);
        assert_eq!(sdk.sha256, again.sha256);
        let mut reversed = list;
        reversed.reverse();
        let reversed_sdk = harutal_runtime::sdk::generate_sdk(&reversed);
        assert_eq!(sdk.sha256, reversed_sdk.sha256);
    }

    #[test]
    fn read_streams_large_files_with_exact_metadata_and_digest() {
        let (dir, executor) = workspace();
        let content: String = (0..50_000)
            .map(|index| format!("line {index:05} {}\n", "x".repeat(80)))
            .collect();
        write_text(dir.path(), "large.txt", &content);
        let expected_sha = Sha256Digest::from_bytes(content.as_bytes());
        let output = read_ok(run(
            &executor,
            read_call("large.txt", Some(40_000), Some(5)),
        ));
        let expected_content: String = content
            .lines()
            .skip(39_999)
            .take(5)
            .map(|line| format!("{line}\n"))
            .collect();
        assert_eq!(output.content, expected_content);
        assert_eq!(output.start_line, 40_000);
        assert_eq!(output.end_line, 40_004);
        assert_eq!(output.total_lines, 50_000);
        assert!(!output.truncated);
        assert_eq!(output.sha256, expected_sha);

        let straddle = format!("{}é\n", "a".repeat(STREAM_CHUNK_BYTES - 1));
        write_text(dir.path(), "straddle.txt", &straddle);
        let output = read_ok(run(&executor, read_call("straddle.txt", None, None)));
        assert_eq!(output.content, straddle);
        assert_eq!(output.total_lines, 1);
        assert_eq!(output.sha256, Sha256Digest::from_bytes(straddle.as_bytes()));

        let mut late_invalid = "a\n".repeat(600_000).into_bytes();
        late_invalid.push(0xff);
        write_bytes(dir.path(), "late-invalid.txt", &late_invalid);
        let error = run(&executor, read_call("late-invalid.txt", None, None)).unwrap_err();
        assert_eq!(not_text_reason(Err(error)), NotTextReason::InvalidUtf8);

        let mut late_nul = "a\n".repeat(600_000).into_bytes();
        late_nul.push(0);
        write_bytes(dir.path(), "late-nul.txt", &late_nul);
        let error = run(&executor, read_call("late-nul.txt", None, None)).unwrap_err();
        assert_eq!(not_text_reason(Err(error)), NotTextReason::Binary);
    }

    #[test]
    fn grep_caps_giant_lines_and_rejects_lines_over_one_mib() {
        let (dir, executor) = workspace();
        let mut capped = String::from("needle ");
        capped.push_str(&"a".repeat(FS_GREP_MAX_LINE_BYTES - "needle ".len()));
        capped.push('\n');
        write_text(dir.path(), "capped.txt", &capped);
        let output = grep_ok(run(
            &executor,
            grep_call("needle", Some("capped.txt"), None, None, None),
        ));
        assert_eq!(output.matches.len(), 1);
        assert_eq!(output.matches[0].line, 1);
        assert!(output.matches[0].text.starts_with("needle "));
        assert!(output.matches[0].text.ends_with('…'));
        assert!(output.matches[0].text.len() <= FS_GREP_MATCH_TEXT_MAX_BYTES + '…'.len_utf8());
        assert!(!output.truncated);

        let mut end_match = "a".repeat(FS_GREP_MAX_LINE_BYTES - "needle".len());
        end_match.push_str("needle\n");
        write_text(dir.path(), "end-match.txt", &end_match);
        let output = grep_ok(run(
            &executor,
            grep_call("needle", Some("end-match.txt"), None, None, None),
        ));
        assert_eq!(output.matches.len(), 1);
        assert_eq!(output.matches[0].line, 1);
        assert!(output.matches[0].text.ends_with('…'));

        let mut unicode_line = String::from("needle ");
        unicode_line.push_str(&"é".repeat(3_000));
        unicode_line.push('\n');
        write_text(dir.path(), "unicode.txt", &unicode_line);
        let output = grep_ok(run(
            &executor,
            grep_call("needle", Some("unicode.txt"), None, None, None),
        ));
        assert_eq!(output.matches.len(), 1);
        assert!(output.matches[0].text.ends_with('…'));
        assert!(output.matches[0].text.len() <= FS_GREP_MATCH_TEXT_MAX_BYTES + '…'.len_utf8());

        let mut too_long = String::from("needle ");
        too_long.push_str(&"a".repeat(FS_GREP_MAX_LINE_BYTES));
        too_long.push('\n');
        write_text(dir.path(), "too-long.txt", &too_long);
        let error = run(
            &executor,
            grep_call("needle", Some("too-long.txt"), None, None, None),
        )
        .unwrap_err();
        match error {
            ToolError::Validation { message } => {
                assert!(message.contains("line 1"), "message: {message}");
                assert!(message.contains("exceeds"), "message: {message}");
                assert!(
                    message.contains(&FS_GREP_MAX_LINE_BYTES.to_string()),
                    "message: {message}"
                );
            }
            other => panic!("expected validation error, got {other:?}"),
        }

        let mut binary_long = vec![b'a'; FS_GREP_MAX_LINE_BYTES + STREAM_CHUNK_BYTES + 16];
        binary_long.push(0);
        write_bytes(dir.path(), "binary-long.txt", &binary_long);
        let output = grep_ok(run(
            &executor,
            grep_call("a", Some("binary-long.txt"), None, None, None),
        ));
        assert!(output.matches.is_empty());
        assert!(!output.truncated);
    }

    #[test]
    fn grep_skips_binary_and_invalid_utf8_files_without_partial_matches() {
        let (dir, executor) = workspace();
        let mut binary = "hit\n".repeat(30_000).into_bytes();
        binary.push(0);
        write_bytes(dir.path(), "a-binary.txt", &binary);
        let mut invalid = "hit\n".repeat(30_000).into_bytes();
        invalid.push(0xff);
        write_bytes(dir.path(), "b-invalid.txt", &invalid);
        write_text(dir.path(), "c-valid.txt", "hit\n");
        let output = grep_ok(run(
            &executor,
            grep_call("^hit$", None, None, Some(200), None),
        ));
        assert_eq!(output.matches.len(), 1);
        assert_eq!(output.matches[0].path, "c-valid.txt");
        assert!(!output.truncated);
    }

    #[test]
    fn write_and_edit_reject_oversized_existing_files_before_reading() {
        let (dir, executor) = workspace();
        let huge = dir.path().join("huge.txt");
        let file = fs::File::create(&huge).unwrap();
        file.set_len(FS_EXISTING_MAX_BYTES + 1).unwrap();
        for call in [
            write_call("huge.txt", "small\n", None),
            edit_call_single("huge.txt", "x", "y", None, None),
        ] {
            match run(&executor, call).unwrap_err() {
                ToolError::Validation { message } => {
                    assert!(message.contains("too large"), "message: {message}");
                    assert!(
                        message.contains(&FS_EXISTING_MAX_BYTES.to_string()),
                        "message: {message}"
                    );
                }
                other => panic!("expected validation error, got {other:?}"),
            }
        }
        assert_eq!(
            fs::metadata(&huge).unwrap().len(),
            FS_EXISTING_MAX_BYTES + 1
        );
        no_temp_files_in(dir.path());
    }

    #[test]
    fn unified_diff_is_bounded_for_write_and_edit() {
        let (dir, executor) = workspace();
        let old_lines: Vec<String> = (0..300)
            .map(|index| format!("old {index:04} {}\n", "a".repeat(4_090)))
            .collect();
        let new_lines: Vec<String> = (0..300)
            .map(|index| format!("new {index:04} {}\n", "b".repeat(4_090)))
            .collect();
        let old = old_lines.concat();
        let new = new_lines.concat();
        write_text(dir.path(), "big.txt", &old);
        let output = write_ok(run(&executor, write_call("big.txt", &new, None)));
        let diff = output.diff.as_ref().unwrap();
        assert!(diff.len() <= FS_DIFF_MAX_BYTES, "diff len {}", diff.len());
        assert!(diff.contains("[diff truncated:"), "diff must be truncated");
        assert!(
            diff.ends_with("bytes omitted]\n"),
            "diff must end with the truncation marker"
        );
        assert_eq!(read_text(dir.path(), "big.txt"), new);

        write_text(dir.path(), "edit-big.txt", &old);
        let old_block = old_lines[..200].concat();
        let new_block = new_lines[..200].concat();
        let output = edit_ok(run(
            &executor,
            edit_call_single("edit-big.txt", &old_block, &new_block, None, None),
        ));
        assert_eq!(output.replacements, 1);
        assert!(
            output.diff.len() <= FS_DIFF_MAX_BYTES,
            "diff len {}",
            output.diff.len()
        );
        assert!(output.diff.contains("[diff truncated:"));
        assert!(output.diff.ends_with("bytes omitted]\n"));
        let expected = format!("{}{}", new_lines[..200].concat(), old_lines[200..].concat());
        assert_eq!(read_text(dir.path(), "edit-big.txt"), expected);
        no_temp_files_in(dir.path());
    }
}
