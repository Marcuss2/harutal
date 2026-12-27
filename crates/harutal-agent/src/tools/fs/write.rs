//! `fs.write` implementation and atomic file write helpers.

use super::*;

pub(super) enum ExistingFile {
    Missing,
    File { bytes: Vec<u8>, mode: u32 },
}

pub(super) fn read_existing(path: &Path) -> Result<ExistingFile, ToolError> {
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

pub(super) fn prepare_parent(policy: &PolicyEngine, target: &Path) -> Result<(), ToolError> {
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

pub(super) fn atomic_write(
    target: &Path,
    content: &[u8],
    existing_mode: Option<u32>,
) -> Result<(), ToolError> {
    let Some(parent) = target.parent() else {
        return Err(ToolError::Io {
            message: format!("path {} has no parent directory", target.display()),
        });
    };
    let mut temp = tempfile::Builder::new()
        .prefix(".harutal-tmp-")
        .permissions(Permissions::from_mode(existing_mode.unwrap_or(0o666)))
        .tempfile_in(parent)
        .map_err(|error| io_error(parent, "cannot create temporary file in", &error))?;
    let write_result = (|| -> std::io::Result<()> {
        let file = temp.as_file_mut();
        file.write_all(content)?;
        if let Some(mode) = existing_mode {
            file.set_permissions(Permissions::from_mode(mode))?;
        }
        file.sync_all()?;
        Ok(())
    })();
    if let Err(error) = write_result {
        let temp_path = temp.path().to_path_buf();
        drop(temp);
        return Err(io_error(&temp_path, "cannot write temporary file", &error));
    }
    temp.persist(target)
        .map_err(|error| io_error(target, "cannot rename temporary file onto", &error.error))?;
    Ok(())
}

pub(super) struct BoundedDiffWriter {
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

pub(super) fn utf8_prefix(bytes: Vec<u8>) -> String {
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

pub(super) fn truncate_to_char_boundary(text: &mut String, max_bytes: usize) {
    if text.len() <= max_bytes {
        return;
    }
    let mut end = max_bytes;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    text.truncate(end);
}

pub(super) fn unified_diff(display: &str, old: &str, new: &str) -> String {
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

pub(super) fn compute_first_changed_line(old: &str, new: &str) -> Option<u64> {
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

pub(super) fn fs_write(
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
