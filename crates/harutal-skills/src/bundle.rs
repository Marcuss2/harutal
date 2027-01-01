//! Safe validation of Agent Skills directory bundles.

use std::fs::{self, File};
use std::io::Read as _;
use std::path::{Component, Path};

use harutal_core::ids::Sha256Digest;
use rustix::fs::{FileType, Mode, OFlags, fstat, open};
use rustix::io::Errno;
use sha2::{Digest as _, Sha256};

use crate::error::SkillError;
use crate::frontmatter::{ParsedSkill, parse_skill_md};
use crate::scanner;

/// Required bundle entry file name.
pub const SKILL_FILE_NAME: &str = "SKILL.md";
/// Maximum size of `SKILL.md` in bytes (256 KiB).
pub const MAX_SKILL_FILE_BYTES: u64 = 256 * 1024;
/// Maximum total bundle size in bytes (8 MiB).
pub const MAX_TOTAL_BUNDLE_BYTES: u64 = 8 * 1024 * 1024;
/// Maximum number of files in one bundle.
pub const MAX_BUNDLE_FILES: usize = 512;
/// Maximum relative path depth in one bundle.
pub const MAX_BUNDLE_DEPTH: usize = 8;

/// One validated file inside a skill bundle.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BundleFile {
    /// Forward-slash relative path inside the bundle.
    pub relative_path: String,
    /// File size in bytes.
    pub bytes: u64,
    /// SHA-256 digest of the file bytes.
    pub sha256: Sha256Digest,
}

/// A fully validated skill bundle on disk.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ValidatedBundle {
    /// Bundle root directory.
    pub root: PathBuf,
    /// Sorted files with digests.
    pub files: Vec<BundleFile>,
    /// Parsed `SKILL.md`.
    pub parsed: ParsedSkill,
    /// Deterministic digest over sorted paths and contents.
    pub bundle_sha256: Sha256Digest,
}

use std::path::PathBuf;

struct RawFile {
    relative_path: String,
    bytes: Vec<u8>,
}

/// Validates a bundle without enforcing a directory-name match.
///
/// # Errors
///
/// Returns a typed [`SkillError`] for missing files, symlinks, path escapes, unsupported files,
/// size or count limits, invalid UTF-8/binary content, or invalid frontmatter.
pub fn validate_bundle(root: &Path) -> Result<ValidatedBundle, SkillError> {
    validate_bundle_with_name(root, None)
}

/// Validates a bundle with an optional expected frontmatter name.
///
/// # Errors
///
/// Returns a typed [`SkillError`] for structural, content, size, or frontmatter failures.
pub fn validate_bundle_with_name(
    root: &Path,
    expected_name: Option<&str>,
) -> Result<ValidatedBundle, SkillError> {
    for component in root.components() {
        if matches!(component, Component::ParentDir) {
            return Err(SkillError::PathEscape {
                path: root.to_path_buf(),
            });
        }
    }
    let metadata = fs::symlink_metadata(root).map_err(|source| SkillError::Io {
        path: root.to_path_buf(),
        source,
    })?;
    if metadata.file_type().is_symlink() {
        return Err(SkillError::SymlinkRejected {
            path: root.to_path_buf(),
        });
    }
    if !metadata.is_dir() {
        return Err(SkillError::InvalidBundle {
            reason: format!("bundle root is not a directory: {}", root.display()),
        });
    }
    let mut collected = Vec::new();
    let mut total_bytes = 0u64;
    walk_bundle(root, "", 1, &mut collected, &mut total_bytes)?;
    if collected.len() > MAX_BUNDLE_FILES {
        return Err(SkillError::InvalidBundle {
            reason: format!("bundle exceeds {MAX_BUNDLE_FILES} files"),
        });
    }
    collected.sort_by(|left, right| left.relative_path.cmp(&right.relative_path));
    let Some(skill_file) = collected
        .iter()
        .find(|file| file.relative_path == SKILL_FILE_NAME)
    else {
        return Err(SkillError::InvalidBundle {
            reason: format!("bundle is missing {SKILL_FILE_NAME}"),
        });
    };
    let skill_text =
        std::str::from_utf8(&skill_file.bytes).map_err(|_utf8| SkillError::InvalidBundle {
            reason: format!("{SKILL_FILE_NAME} is not valid UTF-8"),
        })?;
    let parsed = parse_skill_md(skill_text, expected_name)?;
    let mut hasher = Sha256::new();
    let mut files = Vec::with_capacity(collected.len());
    for file in &collected {
        hasher.update(file.relative_path.as_bytes());
        hasher.update([0u8]);
        hasher.update((file.bytes.len() as u64).to_le_bytes());
        hasher.update([0u8]);
        hasher.update(&file.bytes);
        files.push(BundleFile {
            relative_path: file.relative_path.clone(),
            bytes: file.bytes.len() as u64,
            sha256: Sha256Digest::from_bytes(&file.bytes),
        });
    }
    let digest = hasher.finalize();
    let mut output = [0u8; 32];
    output.copy_from_slice(&digest);
    Ok(ValidatedBundle {
        root: root.to_path_buf(),
        files,
        parsed,
        bundle_sha256: Sha256Digest::from_array(output),
    })
}

/// Validates a bundle and runs the blocking secret/content scan.
///
/// # Errors
///
/// Returns [`SkillError::SecretScanBlocked`] when blocking findings exist, or another
/// [`SkillError`] from bundle validation.
pub fn validate_bundle_and_scan(
    root: &Path,
    expected_name: Option<&str>,
) -> Result<ValidatedBundle, SkillError> {
    let bundle = validate_bundle_with_name(root, expected_name)?;
    let findings = scanner::scan_validated_bundle(&bundle)?;
    scanner::ensure_scan_passes(&findings)?;
    Ok(bundle)
}

/// Reads a file without following symbolic links and enforces a byte limit.
///
/// # Errors
///
/// Returns [`SkillError::SymlinkRejected`] for symlinks, [`SkillError::SizeLimit`] when the file
/// exceeds `max_bytes`, [`SkillError::InvalidBundle`] for non-regular files, or
/// [`SkillError::Io`] for other I/O failures.
pub fn read_file_no_follow(path: &Path, max_bytes: u64) -> Result<Vec<u8>, SkillError> {
    let flags = OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NONBLOCK;
    let fd = match open(path, flags, Mode::empty()) {
        Ok(fd) => fd,
        Err(error) if error == Errno::LOOP => {
            return Err(SkillError::SymlinkRejected {
                path: path.to_path_buf(),
            });
        }
        Err(error) => {
            return Err(SkillError::Io {
                path: path.to_path_buf(),
                source: error.into(),
            });
        }
    };
    let stat = fstat(&fd).map_err(|error| SkillError::Io {
        path: path.to_path_buf(),
        source: error.into(),
    })?;
    if !FileType::from_raw_mode(stat.st_mode).is_file() {
        return Err(SkillError::InvalidBundle {
            reason: format!("not a regular file: {}", path.display()),
        });
    }
    let declared = u64::try_from(stat.st_size).unwrap_or(0);
    if declared > max_bytes {
        return Err(SkillError::SizeLimit {
            path: path.to_path_buf(),
            limit: max_bytes,
            actual: declared,
        });
    }
    let mut file = File::from(fd);
    let mut bytes = Vec::new();
    let limit = max_bytes.saturating_add(1);
    file.by_ref()
        .take(limit)
        .read_to_end(&mut bytes)
        .map_err(|source| SkillError::Io {
            path: path.to_path_buf(),
            source,
        })?;
    if bytes.len() as u64 > max_bytes {
        return Err(SkillError::SizeLimit {
            path: path.to_path_buf(),
            limit: max_bytes,
            actual: bytes.len() as u64,
        });
    }
    Ok(bytes)
}

fn walk_bundle(
    directory: &Path,
    relative_prefix: &str,
    depth: usize,
    collected: &mut Vec<RawFile>,
    total_bytes: &mut u64,
) -> Result<(), SkillError> {
    let read_dir = fs::read_dir(directory).map_err(|source| SkillError::Io {
        path: directory.to_path_buf(),
        source,
    })?;
    let mut entries = Vec::new();
    for entry in read_dir {
        let entry = entry.map_err(|source| SkillError::Io {
            path: directory.to_path_buf(),
            source,
        })?;
        entries.push(entry);
    }
    entries.sort_by_key(|entry| entry.file_name());
    for entry in entries {
        let name = entry.file_name();
        let name = name.to_str().ok_or_else(|| SkillError::InvalidBundle {
            reason: "bundle contains a non-UTF-8 path".to_owned(),
        })?;
        if name == "." || name == ".." {
            return Err(SkillError::PathEscape { path: entry.path() });
        }
        let relative = if relative_prefix.is_empty() {
            name.to_owned()
        } else {
            format!("{relative_prefix}/{name}")
        };
        validate_relative_components(&relative, &entry.path())?;
        if depth > MAX_BUNDLE_DEPTH {
            return Err(SkillError::InvalidBundle {
                reason: format!("bundle path depth exceeds {MAX_BUNDLE_DEPTH}: {relative}"),
            });
        }
        let path = entry.path();
        let metadata = fs::symlink_metadata(&path).map_err(|source| SkillError::Io {
            path: path.clone(),
            source,
        })?;
        if metadata.file_type().is_symlink() {
            return Err(SkillError::SymlinkRejected { path });
        }
        if metadata.is_dir() {
            walk_bundle(&path, &relative, depth + 1, collected, total_bytes)?;
            continue;
        }
        if !metadata.is_file() {
            return Err(SkillError::InvalidBundle {
                reason: format!("unsupported non-regular file: {relative}"),
            });
        }
        if collected.len() >= MAX_BUNDLE_FILES {
            return Err(SkillError::InvalidBundle {
                reason: format!("bundle exceeds {MAX_BUNDLE_FILES} files"),
            });
        }
        if relative == SKILL_FILE_NAME {
            let bytes = read_file_no_follow(&path, MAX_SKILL_FILE_BYTES)?;
            let size = bytes.len() as u64;
            *total_bytes = total_bytes.saturating_add(size);
            if *total_bytes > MAX_TOTAL_BUNDLE_BYTES {
                return Err(SkillError::SizeLimit {
                    path,
                    limit: MAX_TOTAL_BUNDLE_BYTES,
                    actual: *total_bytes,
                });
            }
            collected.push(RawFile {
                relative_path: relative,
                bytes,
            });
            continue;
        }
        let top = relative.split('/').next().unwrap_or_default();
        if !matches!(top, "references" | "scripts" | "assets") {
            return Err(SkillError::InvalidBundle {
                reason: format!(
                    "unsupported file outside references/, scripts/, or assets/: {relative}"
                ),
            });
        }
        if !has_supported_extension(&relative) {
            return Err(SkillError::InvalidBundle {
                reason: format!("unsupported binary file type: {relative}"),
            });
        }
        let bytes = read_file_no_follow(&path, MAX_TOTAL_BUNDLE_BYTES)?;
        let size = bytes.len() as u64;
        *total_bytes = total_bytes.saturating_add(size);
        if *total_bytes > MAX_TOTAL_BUNDLE_BYTES {
            return Err(SkillError::SizeLimit {
                path,
                limit: MAX_TOTAL_BUNDLE_BYTES,
                actual: *total_bytes,
            });
        }
        if bytes.contains(&0) || std::str::from_utf8(&bytes).is_err() {
            return Err(SkillError::InvalidBundle {
                reason: format!("unsupported binary blob: {relative}"),
            });
        }
        collected.push(RawFile {
            relative_path: relative,
            bytes,
        });
    }
    Ok(())
}

fn validate_relative_components(relative: &str, path: &Path) -> Result<(), SkillError> {
    for component in Path::new(relative).components() {
        if !matches!(component, Component::Normal(_)) {
            return Err(SkillError::PathEscape {
                path: path.to_path_buf(),
            });
        }
    }
    Ok(())
}

fn has_supported_extension(relative: &str) -> bool {
    let file_name = relative.rsplit('/').next().unwrap_or(relative);
    let Some((_, extension)) = file_name.rsplit_once('.') else {
        return false;
    };
    matches!(
        extension.to_ascii_lowercase().as_str(),
        "md" | "markdown"
            | "txt"
            | "json"
            | "yaml"
            | "yml"
            | "toml"
            | "py"
            | "sh"
            | "bash"
            | "zsh"
            | "js"
            | "mjs"
            | "cjs"
            | "jsx"
            | "ts"
            | "tsx"
            | "css"
            | "html"
            | "htm"
            | "xml"
            | "csv"
            | "tsv"
            | "rs"
            | "go"
            | "java"
            | "c"
            | "h"
            | "cc"
            | "cpp"
            | "hpp"
            | "rb"
            | "php"
            | "sql"
            | "ini"
            | "cfg"
            | "conf"
            | "diff"
            | "patch"
            | "tex"
            | "bib"
            | "svg"
            | "rst"
            | "adoc"
            | "mdx"
            | "jsonc"
            | "json5"
            | "lua"
            | "pl"
            | "pm"
            | "swift"
            | "kt"
            | "kts"
            | "scala"
            | "dart"
            | "vue"
            | "svelte"
            | "graphql"
            | "gql"
            | "proto"
            | "nix"
            | "vim"
            | "bat"
            | "ps1"
            | "fish"
            | "awk"
            | "sed"
            | "mk"
            | "cmake"
            | "gradle"
            | "properties"
            | "lock"
            | "log"
            | "env"
            | "gitignore"
            | "editorconfig"
    )
}
