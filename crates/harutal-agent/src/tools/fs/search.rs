//! `fs.glob` and `fs.grep` implementations.

use std::collections::{BTreeSet, VecDeque};

use super::*;

pub(super) fn compile_glob(pattern: &str) -> Result<GlobMatcher, ToolError> {
    GlobBuilder::new(pattern)
        .literal_separator(true)
        .build()
        .map(|glob| glob.compile_matcher())
        .map_err(|error| ToolError::Validation {
            message: format!("invalid glob pattern `{pattern}`: {error}"),
        })
}

pub(super) fn build_walker(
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

pub(super) fn fs_glob(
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

pub(super) struct GrepGlobFilter {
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

pub(super) enum GrepFileOutcome {
    Skip,
    Matches {
        matches: Vec<FsGrepMatch>,
        extra_match: bool,
    },
}

pub(super) struct GrepLineScanner<'a> {
    regex: &'a Regex,
    display: &'a str,
    capacity: usize,
    before_context: u64,
    after_context: u64,
    before_ring: VecDeque<String>,
    pending_after: Vec<(usize, u64)>,
    pub(super) staged: Vec<FsGrepMatch>,
    pub(super) extra_match: bool,
    line_no: u64,
    line_active: bool,
    pending_cr: bool,
    line_buffer: Vec<u8>,
    oversized_line: Option<u64>,
}

impl<'a> GrepLineScanner<'a> {
    pub(super) fn new(
        regex: &'a Regex,
        display: &'a str,
        capacity: usize,
        before_context: u64,
        after_context: u64,
    ) -> Self {
        Self {
            regex,
            display,
            capacity,
            before_context,
            after_context,
            before_ring: VecDeque::new(),
            pending_after: Vec::new(),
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

    pub(super) fn feed_text(&mut self, text: &str) {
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

    pub(super) fn finish(&mut self) {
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
        let is_match = self.regex.is_match(line);
        let needs_after = self.after_context > 0 && !self.pending_after.is_empty();
        if !is_match && self.before_context == 0 && !needs_after {
            self.line_active = false;
            self.line_buffer.clear();
            return;
        }
        let capped = capped_match_text(line);
        if needs_after {
            let mut still_pending = Vec::with_capacity(self.pending_after.len());
            for (staged_idx, remaining) in self.pending_after.drain(..) {
                if let Some(after) = self.staged[staged_idx].after.as_mut() {
                    after.push(capped.clone());
                }
                if remaining > 1 {
                    still_pending.push((staged_idx, remaining - 1));
                }
            }
            self.pending_after = still_pending;
        }
        if is_match {
            if self.staged.len() < self.capacity {
                let before = if self.before_context > 0 {
                    Some(self.before_ring.iter().cloned().collect())
                } else {
                    None
                };
                let after = if self.after_context > 0 {
                    Some(Vec::with_capacity(as_usize(self.after_context)))
                } else {
                    None
                };
                self.staged.push(FsGrepMatch {
                    path: self.display.to_owned(),
                    line: self.line_no,
                    text: capped.clone(),
                    before,
                    after,
                });
                if self.after_context > 0 {
                    self.pending_after
                        .push((self.staged.len() - 1, self.after_context));
                }
            } else {
                self.extra_match = true;
            }
        }
        if self.before_context > 0 {
            self.before_ring.push_back(capped);
            if self.before_ring.len() > as_usize(self.before_context) {
                self.before_ring.pop_front();
            }
        }
        self.line_active = false;
        self.line_buffer.clear();
    }
}

pub(super) fn capped_match_text(line: &str) -> String {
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

pub(super) fn grep_file(
    file: &mut fs::File,
    regex: &Regex,
    display: &str,
    capacity: usize,
    before_context: u64,
    after_context: u64,
    cancel: &CancelToken,
) -> Result<GrepFileOutcome, ToolError> {
    #[cfg(test)]
    let scan_hook = super::test_hooks::enter(display);
    let mut scanner = GrepLineScanner::new(regex, display, capacity, before_context, after_context);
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
        #[cfg(test)]
        scan_hook.after_chunk();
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

fn collect_walk_files(
    policy: &PolicyEngine,
    root: &Path,
    base: &Path,
    restrict_to_base: bool,
    include_ignored: bool,
    glob_filter: Option<&GrepGlobFilter>,
    cancel: &CancelToken,
) -> Result<Vec<PathBuf>, ToolError> {
    let walker = build_walker(policy, root, base, restrict_to_base, include_ignored);
    let mut files: Vec<PathBuf> = Vec::new();
    for entry in walker {
        check_cancel(cancel)?;
        let Ok(entry) = entry else {
            continue;
        };
        let path = entry.path();
        let Some(file_type) = entry.file_type() else {
            continue;
        };
        if !file_type.is_file() {
            continue;
        }
        if let Some(filter) = glob_filter
            && !filter.matches(policy, path)
        {
            continue;
        }
        if path_display(policy, path).is_none() {
            continue;
        }
        files.push(path.to_path_buf());
    }
    Ok(files)
}

pub(super) fn fs_grep(
    policy: &PolicyEngine,
    args: &FsGrepArgs,
    cancel: &CancelToken,
) -> Result<FsGrepOutput, ToolError> {
    check_cancel(cancel)?;
    validate_grep_args(args)?;
    let regex = Regex::new(&args.pattern).map_err(|error| ToolError::Validation {
        message: format!("invalid regular expression: {error}"),
    })?;
    let requested_limit = args.limit.unwrap_or(FS_GREP_DEFAULT_LIMIT);
    let limit = requested_limit.min(FS_GREP_MAX_MATCHES);
    let before_context = args.before_context.unwrap_or(0);
    let after_context = args.after_context.unwrap_or(0);
    let glob_filter = match args.glob.as_deref() {
        Some(pattern) => Some(GrepGlobFilter::compile(pattern)?),
        None => None,
    };
    let include_ignored = args.include_ignored.unwrap_or(false);
    let grep_tool = tool_name("fs.grep");
    let (candidates, inside, base) = if let Some(paths) = &args.paths {
        let root = policy.workspace_root().to_path_buf();
        let mut requested: std::collections::BTreeMap<PathBuf, bool> =
            std::collections::BTreeMap::new();
        for raw in paths {
            let canonical = policy.resolve_confined_path(&grep_tool, raw)?;
            let metadata = fs::metadata(&canonical)
                .map_err(|error| io_error(&canonical, "cannot stat", &error))?;
            if !metadata.is_file() && !metadata.is_dir() {
                return Err(ToolError::Io {
                    message: format!(
                        "cannot grep {}: not a regular file or directory",
                        canonical.display()
                    ),
                });
            }
            if policy.is_protected_path(&canonical) {
                return Err(ToolError::PermissionDenied {
                    tool: grep_tool.clone(),
                    reason: CREDENTIALS_DENIED_REASON.to_owned(),
                });
            }
            requested
                .entry(canonical)
                .or_insert_with(|| metadata.is_dir());
        }
        let dir_roots: Vec<PathBuf> = requested
            .iter()
            .filter_map(|(path, is_dir)| is_dir.then_some(path.clone()))
            .collect();
        let mut canonical_set = BTreeSet::new();
        for (canonical, _) in requested {
            let covered_by_ancestor = dir_roots
                .iter()
                .any(|dir| *dir != canonical && canonical.starts_with(dir));
            if covered_by_ancestor {
                continue;
            }
            let walked = collect_walk_files(
                policy,
                &root,
                &canonical,
                true,
                include_ignored,
                glob_filter.as_ref(),
                cancel,
            )?;
            for path in walked {
                let Ok(canonical_path) = fs::canonicalize(&path) else {
                    continue;
                };
                if !canonical_path.starts_with(&root) || policy.is_protected_path(&canonical_path) {
                    continue;
                }
                canonical_set.insert(canonical_path);
            }
        }
        (canonical_set.into_iter().collect(), true, root)
    } else {
        let raw = args.path.as_deref().unwrap_or(".");
        let resolved = resolve_path(policy, raw)?;
        ensure_readable_target(policy, grep_tool, &resolved)?;
        let base = resolved.canonical().to_path_buf();
        let metadata =
            fs::metadata(&base).map_err(|error| io_error(&base, "cannot stat", &error))?;
        if !metadata.is_file() && !metadata.is_dir() {
            return Err(ToolError::Io {
                message: format!(
                    "cannot grep {}: not a regular file or directory",
                    base.display()
                ),
            });
        }
        let inside = base.starts_with(policy.workspace_root());
        let root = if inside {
            policy.workspace_root().to_path_buf()
        } else {
            base.clone()
        };
        let mut candidates = collect_walk_files(
            policy,
            &root,
            &base,
            inside,
            include_ignored,
            glob_filter.as_ref(),
            cancel,
        )?;
        candidates.sort();
        (candidates, inside, base)
    };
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
        match grep_file(
            &mut file,
            &regex,
            &display,
            remaining,
            before_context,
            after_context,
            cancel,
        )? {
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
