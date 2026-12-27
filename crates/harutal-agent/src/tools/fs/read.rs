//! `fs.read` and `fs.list` implementations.

use super::*;

pub(super) struct Utf8Chunk {
    pub(super) valid_len: usize,
    pub(super) invalid: bool,
}

pub(super) fn validate_utf8_chunk(
    carry: &mut Vec<u8>,
    chunk: &[u8],
    combined: &mut Vec<u8>,
) -> Utf8Chunk {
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

pub(super) fn valid_utf8_prefix_len(bytes: &[u8]) -> usize {
    match std::str::from_utf8(bytes) {
        Ok(_) => bytes.len(),
        Err(error) => error.valid_up_to(),
    }
}

pub(super) struct ReadStreamState {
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

pub(super) fn fs_read(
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

pub(super) fn fs_list(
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
