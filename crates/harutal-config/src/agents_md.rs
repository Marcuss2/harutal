//! Deterministic bounded loading of global, project, and local `AGENTS.md` instructions.
//!
//! The chain is `$XDG_CONFIG_HOME/harutal/AGENTS.md` (if present), then `AGENTS.md` and an
//! optional sibling `AGENTS.local.md` in every directory from the workspace root down to the
//! working directory (in v1 the working directory is the workspace root). `CLAUDE.md`,
//! `.cursorrules`, and `.agents/` are never read.
//!
//! Loading is hardened for untrusted workspaces: final path components are opened with
//! `O_NOFOLLOW`, non-regular files are rejected, project directories are contained in the
//! canonicalized workspace root, explicitly protected paths (such as the credentials fallback
//! file) are denied, and file reads are bounded before UTF-8 validation and line-boundary
//! truncation.

use std::fs;
use std::io::Read as _;
use std::os::unix::fs::MetadataExt as _;
use std::path::{Component, Path, PathBuf};

use harutal_core::{error::DiagnosticWarning, events::SessionEvent, ids::Sha256Digest};
use rustix::fs::{FileType, Mode, OFlags, fstat, open};
use rustix::io::Errno;

use crate::xdg::XdgRoots;

/// File name of a project or user-global instruction file.
pub const AGENTS_MD_FILE_NAME: &str = "AGENTS.md";

/// File name of the optional local overlay beside a project `AGENTS.md`.
pub const AGENTS_LOCAL_FILE_NAME: &str = "AGENTS.local.md";

/// Default total read budget for the whole instruction chain (64 KiB).
pub const DEFAULT_MAX_TOTAL_BYTES: usize = 64 * 1024;

/// Default per-file minimum budget (4,096 bytes).
pub const DEFAULT_MIN_PER_FILE_BYTES: usize = 4096;

/// Byte budgets applied while loading the instruction chain.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AgentsMdLimits {
    /// Maximum number of file bytes read across the whole chain; also bounds the bytes read from
    /// any single file.
    pub max_total_bytes: usize,
    /// Minimum number of bytes reserved for every included file before any file may use extra
    /// budget. A file shorter than this floor uses its own length.
    pub min_per_file_bytes: usize,
}

impl AgentsMdLimits {
    /// Creates explicit loader limits.
    #[must_use]
    pub const fn new(max_total_bytes: usize, min_per_file_bytes: usize) -> Self {
        Self {
            max_total_bytes,
            min_per_file_bytes,
        }
    }
}

impl Default for AgentsMdLimits {
    fn default() -> Self {
        Self {
            max_total_bytes: DEFAULT_MAX_TOTAL_BYTES,
            min_per_file_bytes: DEFAULT_MIN_PER_FILE_BYTES,
        }
    }
}

/// The exact payload of an `instructions/snapshot` session event.
///
/// `sha256` is always the digest of the exact rendered `text`, and `files` lists the contributing
/// files in load order. An empty `text` means no project instructions were loaded and the snapshot
/// should be omitted from the model context.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstructionsSnapshotData {
    /// SHA-256 digest of `text`.
    pub sha256: Sha256Digest,
    /// Contributing files in load order.
    pub files: Vec<PathBuf>,
    /// Deterministically rendered instruction text.
    pub text: String,
}

impl InstructionsSnapshotData {
    /// Builds snapshot data from ordered files and rendered text, computing the digest.
    #[must_use]
    pub fn from_parts(files: Vec<PathBuf>, text: String) -> Self {
        let sha256 = Sha256Digest::from_bytes(text.as_bytes());
        Self {
            sha256,
            files,
            text,
        }
    }

    /// Returns whether no instruction text was loaded.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.text.is_empty()
    }

    /// Converts the snapshot into an `instructions/snapshot` session event.
    #[must_use]
    pub fn to_snapshot_event(&self) -> SessionEvent {
        SessionEvent::InstructionsSnapshot {
            sha256: self.sha256,
            files: self.files.clone(),
            text: self.text.clone(),
        }
    }

    /// Consumes the snapshot into an `instructions/snapshot` session event.
    #[must_use]
    pub fn into_snapshot_event(self) -> SessionEvent {
        SessionEvent::InstructionsSnapshot {
            sha256: self.sha256,
            files: self.files,
            text: self.text,
        }
    }
}

/// Result of loading the instruction chain.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentsMdLoadResult {
    /// Digest, contributing files, and rendered text ready for `instructions/snapshot`.
    pub snapshot: InstructionsSnapshotData,
    /// Typed warnings for invalid UTF-8, truncation, rejected paths, and unreadable files.
    pub warnings: Vec<DiagnosticWarning>,
}

impl AgentsMdLoadResult {
    /// Returns the rendered instruction text.
    #[must_use]
    pub fn text(&self) -> &str {
        &self.snapshot.text
    }

    /// Returns the contributing files in load order.
    #[must_use]
    pub fn files(&self) -> &[PathBuf] {
        &self.snapshot.files
    }

    /// Returns the digest of the rendered instruction text.
    #[must_use]
    pub fn sha256(&self) -> Sha256Digest {
        self.snapshot.sha256
    }

    /// Returns whether no instruction text was loaded.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.snapshot.is_empty()
    }

    /// Returns the typed warnings produced while loading.
    #[must_use]
    pub fn warnings(&self) -> &[DiagnosticWarning] {
        &self.warnings
    }

    /// Converts the loaded snapshot into an `instructions/snapshot` session event.
    #[must_use]
    pub fn to_snapshot_event(&self) -> SessionEvent {
        self.snapshot.to_snapshot_event()
    }

    /// Consumes the result into an `instructions/snapshot` session event.
    #[must_use]
    pub fn into_snapshot_event(self) -> SessionEvent {
        self.snapshot.into_snapshot_event()
    }
}

/// Loader for the global, project, and local `AGENTS.md` chain.
///
/// Paths are supplied explicitly so the core loader never depends on ambient environment state;
/// callers resolve XDG roots once and pass the resulting directories. Callers that have an
/// [`XdgRoots`] should use [`AgentsMdLoader::from_xdg`], which automatically protects the
/// credentials fallback file; callers using the path-only constructors must add protected paths
/// with [`AgentsMdLoader::with_protected_path`] or [`AgentsMdLoader::with_protected_paths`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentsMdLoader {
    global_agents_path: PathBuf,
    workspace_root: PathBuf,
    working_dir: PathBuf,
    limits: AgentsMdLimits,
    protected_paths: Vec<PathBuf>,
}

impl AgentsMdLoader {
    /// Creates a loader from the Harutal config directory (`$XDG_CONFIG_HOME/harutal`).
    ///
    /// The user-global instruction file is `<harutal_config_dir>/AGENTS.md`. Project files are
    /// read from the workspace root down to `working_dir` (in v1 both are the workspace root).
    /// This path-only constructor does not implicitly protect any file; add the credentials
    /// fallback file with [`Self::with_protected_path`] or use [`Self::from_xdg`].
    #[must_use]
    pub fn new(
        harutal_config_dir: impl Into<PathBuf>,
        workspace_root: impl Into<PathBuf>,
        working_dir: impl Into<PathBuf>,
    ) -> Self {
        let config_dir = harutal_config_dir.into();
        Self::from_paths(
            config_dir.join(AGENTS_MD_FILE_NAME),
            workspace_root,
            working_dir,
        )
    }

    /// Creates a loader with an explicit user-global instruction file path.
    ///
    /// This path-only constructor does not implicitly protect any file; add protected paths with
    /// [`Self::with_protected_path`] or [`Self::with_protected_paths`].
    #[must_use]
    pub fn from_paths(
        global_agents_path: impl Into<PathBuf>,
        workspace_root: impl Into<PathBuf>,
        working_dir: impl Into<PathBuf>,
    ) -> Self {
        Self {
            global_agents_path: global_agents_path.into(),
            workspace_root: workspace_root.into(),
            working_dir: working_dir.into(),
            limits: AgentsMdLimits::default(),
            protected_paths: Vec::new(),
        }
    }

    /// Creates a loader from resolved XDG roots, automatically protecting the credentials file.
    ///
    /// The user-global instruction file is `roots.config_dir()/AGENTS.md`, and
    /// `roots.credentials_file()` is added to the protected-path set so an `AGENTS.md` path can
    /// never disclose fallback credentials.
    #[must_use]
    pub fn from_xdg(
        roots: &XdgRoots,
        workspace_root: impl Into<PathBuf>,
        working_dir: impl Into<PathBuf>,
    ) -> Self {
        Self::new(roots.config_dir(), workspace_root, working_dir)
            .with_protected_path(roots.credentials_file())
    }

    /// Replaces the byte budgets used for this load.
    #[must_use]
    pub fn with_limits(mut self, limits: AgentsMdLimits) -> Self {
        self.limits = limits;
        self
    }

    /// Adds one path that must never be read as an instruction file.
    #[must_use]
    pub fn with_protected_path(mut self, path: impl Into<PathBuf>) -> Self {
        let path = path.into();
        if !self.protected_paths.contains(&path) {
            self.protected_paths.push(path);
        }
        self
    }

    /// Adds several paths that must never be read as instruction files.
    #[must_use]
    pub fn with_protected_paths<I, P>(mut self, paths: I) -> Self
    where
        I: IntoIterator<Item = P>,
        P: Into<PathBuf>,
    {
        for path in paths {
            self = self.with_protected_path(path);
        }
        self
    }

    /// Returns the user-global instruction file path.
    #[must_use]
    pub fn global_agents_path(&self) -> &Path {
        &self.global_agents_path
    }

    /// Returns the workspace root directory.
    #[must_use]
    pub fn workspace_root(&self) -> &Path {
        &self.workspace_root
    }

    /// Returns the working directory.
    #[must_use]
    pub fn working_dir(&self) -> &Path {
        &self.working_dir
    }

    /// Returns the byte budgets used for this load.
    #[must_use]
    pub fn limits(&self) -> AgentsMdLimits {
        self.limits
    }

    /// Returns the protected paths that must never be read as instruction files.
    #[must_use]
    pub fn protected_paths(&self) -> &[PathBuf] {
        &self.protected_paths
    }

    /// Returns the candidate files in exact load order, deduplicated.
    ///
    /// Project candidates come from directories contained in the canonicalized workspace root; a
    /// working directory outside that root falls back to the root directory alone. Missing files
    /// inside existing directories are still listed here and skipped silently by [`Self::load`];
    /// missing directories are omitted.
    #[must_use]
    pub fn chain_paths(&self) -> Vec<PathBuf> {
        let mut paths = Vec::new();
        if !self.global_agents_path.as_os_str().is_empty() {
            paths.push(self.global_agents_path.clone());
        }
        for directory in self.project_directories() {
            for name in [AGENTS_MD_FILE_NAME, AGENTS_LOCAL_FILE_NAME] {
                let path = directory.join(name);
                if !paths.contains(&path) {
                    paths.push(path);
                }
            }
        }
        paths
    }

    /// Loads the instruction chain, enforcing the byte cap at UTF-8 line boundaries.
    ///
    /// Final path components are opened with `O_NOFOLLOW`; symlinks, non-regular files, and
    /// protected paths are skipped with a warning naming the path. Each file is read at most
    /// `max_total_bytes` bytes (bounded before allocation), then UTF-8 validated and truncated
    /// only at a `\n` boundary. Each contributing file is guaranteed up to `min_per_file_bytes`
    /// (or its own length) before earlier files may consume the remaining budget. A file whose
    /// first line does not fit contributes nothing. Truncated files produce
    /// [`DiagnosticWarning::AgentsMdTruncated`], invalid UTF-8 produces
    /// [`DiagnosticWarning::AgentsMdInvalidUtf8`] and skips the file, and rejected or unreadable
    /// paths produce [`DiagnosticWarning::RuntimeNotice`] and skip the file. Missing files are
    /// normal. Warnings name paths only and never include file contents.
    #[must_use]
    pub fn load(&self) -> AgentsMdLoadResult {
        let protected = ProtectedPaths::new(&self.protected_paths);
        let candidates: Vec<Candidate> = self
            .chain_paths()
            .into_iter()
            .map(|path| read_candidate(&path, &protected, self.limits))
            .collect();
        let lengths: Vec<usize> = candidates
            .iter()
            .filter_map(|candidate| match candidate {
                Candidate::Loaded { original_bytes, .. } => {
                    Some(usize::try_from(*original_bytes).unwrap_or(usize::MAX))
                }
                Candidate::Skipped(_) => None,
            })
            .collect();
        let budgets = allocate_budgets(&lengths, self.limits);
        let mut warnings = Vec::new();
        let mut files = Vec::new();
        let mut chunks: Vec<&str> = Vec::new();
        let mut loaded_index = 0usize;
        for candidate in &candidates {
            match candidate {
                Candidate::Skipped(candidate_warnings) => {
                    warnings.extend(candidate_warnings.iter().cloned());
                }
                Candidate::Loaded {
                    path,
                    text,
                    original_bytes,
                    read_complete,
                } => {
                    let budget = budgets[loaded_index];
                    loaded_index += 1;
                    let kept_len = line_bounded_prefix_len(text, budget, *read_complete);
                    if (kept_len as u64) < *original_bytes {
                        warnings.push(DiagnosticWarning::AgentsMdTruncated {
                            file: path.clone(),
                            kept_bytes: kept_len as u64,
                            original_bytes: *original_bytes,
                        });
                    }
                    if kept_len > 0 {
                        files.push(path.clone());
                        chunks.push(&text[..kept_len]);
                    }
                }
            }
        }
        let text = render_chunks(&chunks);
        AgentsMdLoadResult {
            snapshot: InstructionsSnapshotData::from_parts(files, text),
            warnings,
        }
    }

    fn project_directories(&self) -> Vec<PathBuf> {
        let Ok(canonical_root) = fs::canonicalize(&self.workspace_root) else {
            return Vec::new();
        };
        if !fs::metadata(&canonical_root).is_ok_and(|metadata| metadata.is_dir()) {
            return Vec::new();
        }
        let mut directories = vec![canonical_root.clone()];
        if let Ok(canonical_working) = fs::canonicalize(&self.working_dir)
            && fs::metadata(&canonical_working).is_ok_and(|metadata| metadata.is_dir())
            && let Ok(relative) = canonical_working.strip_prefix(&canonical_root)
            && relative
                .components()
                .all(|component| matches!(component, Component::Normal(_)))
        {
            let mut current = canonical_root;
            for component in relative.components() {
                current.push(component.as_os_str());
                directories.push(current.clone());
            }
        }
        directories
    }
}

/// Loads the instruction chain for a workspace using default limits.
///
/// `harutal_config_dir` is the `$XDG_CONFIG_HOME/harutal` directory; the user-global file is
/// `<harutal_config_dir>/AGENTS.md`. This path-only function does not implicitly protect the
/// credentials file; use [`load_agents_md_from_xdg`] or add protected paths on
/// [`AgentsMdLoader`].
#[must_use]
pub fn load_agents_md(
    harutal_config_dir: &Path,
    workspace_root: &Path,
    working_dir: &Path,
) -> AgentsMdLoadResult {
    AgentsMdLoader::new(harutal_config_dir, workspace_root, working_dir).load()
}

/// Loads the instruction chain from resolved XDG roots, protecting the credentials file.
///
/// This is the preferred high-level composition: the user-global file is
/// `roots.config_dir()/AGENTS.md` and `roots.credentials_file()` can never be read as
/// instructions.
#[must_use]
pub fn load_agents_md_from_xdg(
    roots: &XdgRoots,
    workspace_root: &Path,
    working_dir: &Path,
) -> AgentsMdLoadResult {
    AgentsMdLoader::from_xdg(roots, workspace_root, working_dir).load()
}

enum Candidate {
    Skipped(Vec<DiagnosticWarning>),
    Loaded {
        path: PathBuf,
        text: String,
        original_bytes: u64,
        read_complete: bool,
    },
}

struct ProtectedPaths {
    raw: Vec<PathBuf>,
    canonical: Vec<PathBuf>,
    identities: Vec<(u64, u64)>,
}

impl ProtectedPaths {
    fn new(paths: &[PathBuf]) -> Self {
        let mut raw = Vec::new();
        let mut canonical = Vec::new();
        let mut identities = Vec::new();
        for path in paths {
            if raw.contains(path) {
                continue;
            }
            raw.push(path.clone());
            if let Ok(resolved) = fs::canonicalize(path)
                && !canonical.contains(&resolved)
            {
                canonical.push(resolved);
            }
            if let Ok(metadata) = fs::metadata(path) {
                let identity = (metadata.dev(), metadata.ino());
                if !identities.contains(&identity) {
                    identities.push(identity);
                }
            }
        }
        Self {
            raw,
            canonical,
            identities,
        }
    }

    fn matches_path(&self, path: &Path) -> bool {
        if self.raw.iter().any(|protected| protected == path) {
            return true;
        }
        let candidate = canonical_candidate_path(path);
        self.canonical
            .iter()
            .any(|protected| protected == &candidate)
            || self.raw.iter().any(|protected| protected == &candidate)
    }

    fn matches_identity(&self, device: u64, inode: u64) -> bool {
        self.identities
            .iter()
            .any(|&(protected_device, protected_inode)| {
                protected_device == device && protected_inode == inode
            })
    }
}

fn canonical_candidate_path(path: &Path) -> PathBuf {
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    match fs::canonicalize(parent) {
        Ok(canonical_parent) => match path.file_name() {
            Some(name) => canonical_parent.join(name),
            None => path.to_path_buf(),
        },
        Err(_) => path.to_path_buf(),
    }
}

fn runtime_warning(path: &Path, reason: &str) -> DiagnosticWarning {
    DiagnosticWarning::RuntimeNotice {
        message: format!("skipped instructions file {}: {reason}", path.display()),
    }
}

fn read_candidate(path: &Path, protected: &ProtectedPaths, limits: AgentsMdLimits) -> Candidate {
    if protected.matches_path(path) {
        return Candidate::Skipped(vec![runtime_warning(path, "path is protected")]);
    }
    let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK;
    let fd = match open(path, flags, Mode::empty()) {
        Ok(fd) => fd,
        Err(error) if error == Errno::NOENT => return Candidate::Skipped(Vec::new()),
        Err(error) if error == Errno::LOOP => {
            return Candidate::Skipped(vec![runtime_warning(
                path,
                "symbolic links are not allowed",
            )]);
        }
        Err(error) => {
            return Candidate::Skipped(vec![DiagnosticWarning::RuntimeNotice {
                message: format!(
                    "failed to read instructions file {}: {error}",
                    path.display()
                ),
            }]);
        }
    };
    let stat = match fstat(&fd) {
        Ok(stat) => stat,
        Err(error) => {
            return Candidate::Skipped(vec![DiagnosticWarning::RuntimeNotice {
                message: format!(
                    "failed to inspect instructions file {}: {error}",
                    path.display()
                ),
            }]);
        }
    };
    if !FileType::from_raw_mode(stat.st_mode).is_file() {
        return Candidate::Skipped(vec![runtime_warning(path, "not a regular file")]);
    }
    if protected.matches_identity(stat.st_dev, stat.st_ino) {
        return Candidate::Skipped(vec![runtime_warning(path, "path is protected")]);
    }
    let original_bytes = u64::try_from(stat.st_size).unwrap_or(0);
    let max_bytes = u64::try_from(limits.max_total_bytes).unwrap_or(u64::MAX);
    let read_limit = original_bytes.min(max_bytes);
    let read_complete = original_bytes <= max_bytes;
    let mut bytes = Vec::new();
    let mut limited = fs::File::from(fd).take(read_limit);
    if let Err(error) = limited.read_to_end(&mut bytes) {
        return Candidate::Skipped(vec![DiagnosticWarning::RuntimeNotice {
            message: format!(
                "failed to read instructions file {}: {error}",
                path.display()
            ),
        }]);
    }
    let text = match String::from_utf8(bytes) {
        Ok(text) => text,
        Err(error) if !read_complete && error.utf8_error().error_len().is_none() => {
            let valid_up_to = error.utf8_error().valid_up_to();
            let mut bytes = error.into_bytes();
            bytes.truncate(valid_up_to);
            match String::from_utf8(bytes) {
                Ok(text) => text,
                Err(_) => {
                    return Candidate::Skipped(vec![DiagnosticWarning::AgentsMdInvalidUtf8 {
                        file: path.to_path_buf(),
                    }]);
                }
            }
        }
        Err(_) => {
            return Candidate::Skipped(vec![DiagnosticWarning::AgentsMdInvalidUtf8 {
                file: path.to_path_buf(),
            }]);
        }
    };
    Candidate::Loaded {
        path: path.to_path_buf(),
        text,
        original_bytes,
        read_complete,
    }
}

fn allocate_budgets(lengths: &[usize], limits: AgentsMdLimits) -> Vec<usize> {
    let floors: Vec<usize> = lengths
        .iter()
        .map(|&length| length.min(limits.min_per_file_bytes))
        .collect();
    let total_floor = floors
        .iter()
        .fold(0usize, |total, &floor| total.saturating_add(floor));
    let mut budgets = vec![0usize; lengths.len()];
    if total_floor <= limits.max_total_bytes {
        let mut extra = limits.max_total_bytes - total_floor;
        for (budget, (&floor, &length)) in budgets.iter_mut().zip(floors.iter().zip(lengths.iter()))
        {
            let headroom = length - floor;
            let give = headroom.min(extra);
            *budget = floor + give;
            extra -= give;
        }
    } else {
        let mut remaining = limits.max_total_bytes;
        for (budget, &floor) in budgets.iter_mut().zip(&floors) {
            let give = floor.min(remaining);
            *budget = give;
            remaining -= give;
        }
    }
    budgets
}

fn line_bounded_prefix_len(text: &str, budget: usize, read_complete: bool) -> usize {
    if read_complete && budget >= text.len() {
        return text.len();
    }
    let limit = budget.min(text.len());
    if limit == 0 {
        return 0;
    }
    match text.as_bytes()[..limit]
        .iter()
        .rposition(|&byte| byte == b'\n')
    {
        Some(position) => position + 1,
        None => 0,
    }
}

fn render_chunks(chunks: &[&str]) -> String {
    let mut rendered = String::new();
    for chunk in chunks {
        if !rendered.is_empty() {
            rendered.push('\n');
        }
        rendered.push_str(chunk);
        if !chunk.ends_with('\n') {
            rendered.push('\n');
        }
    }
    rendered
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::symlink;

    use super::*;

    struct Fixture {
        _temp: tempfile::TempDir,
        root: PathBuf,
        config_dir: PathBuf,
        workspace: PathBuf,
    }

    impl Fixture {
        fn new() -> Self {
            let temp = tempfile::tempdir().unwrap();
            let root = temp.path().canonicalize().unwrap();
            let config_dir = root.join("config").join("harutal");
            let workspace = root.join("workspace");
            fs::create_dir_all(&config_dir).unwrap();
            fs::create_dir_all(&workspace).unwrap();
            Self {
                _temp: temp,
                root,
                config_dir,
                workspace,
            }
        }

        fn write_global(&self, content: &str) {
            Self::write(&self.config_dir.join(AGENTS_MD_FILE_NAME), content);
        }

        fn write_project(&self, content: &str) {
            Self::write(&self.workspace.join(AGENTS_MD_FILE_NAME), content);
        }

        fn write_local(&self, content: &str) {
            Self::write(&self.workspace.join(AGENTS_LOCAL_FILE_NAME), content);
        }

        fn write(path: &Path, content: &str) {
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, content).unwrap();
        }

        fn loader(&self) -> AgentsMdLoader {
            AgentsMdLoader::new(&self.config_dir, &self.workspace, &self.workspace)
        }

        fn load(&self) -> AgentsMdLoadResult {
            self.loader().load()
        }
    }

    fn numbered_lines(prefix: &str, line_count: usize) -> String {
        let mut text = String::new();
        for index in 0..line_count {
            text.push_str(prefix);
            text.push_str(&format!("{index:06}\n"));
        }
        text
    }

    fn runtime_message(warning: &DiagnosticWarning) -> &str {
        match warning {
            DiagnosticWarning::RuntimeNotice { message } => message,
            other => panic!("expected runtime notice, got {other:?}"),
        }
    }

    #[test]
    fn chain_order_is_global_then_project_then_local() {
        let fixture = Fixture::new();
        fixture.write_global("global instructions\n");
        fixture.write_project("project instructions\n");
        fixture.write_local("local overlay\n");
        let result = fixture.load();
        assert_eq!(
            result.files(),
            &[
                fixture.config_dir.join(AGENTS_MD_FILE_NAME),
                fixture.workspace.join(AGENTS_MD_FILE_NAME),
                fixture.workspace.join(AGENTS_LOCAL_FILE_NAME),
            ]
        );
        assert_eq!(
            result.text(),
            "global instructions\n\nproject instructions\n\nlocal overlay\n"
        );
        assert!(result.warnings().is_empty());
        assert_eq!(
            result.sha256(),
            Sha256Digest::from_bytes(result.text().as_bytes())
        );
    }

    #[test]
    fn missing_files_produce_empty_snapshot_without_warnings() {
        let fixture = Fixture::new();
        let result = fixture.load();
        assert!(result.is_empty());
        assert!(result.files().is_empty());
        assert_eq!(result.text(), "");
        assert_eq!(result.sha256(), Sha256Digest::from_bytes(b""));
        assert!(result.warnings().is_empty());
        assert_eq!(
            result.to_snapshot_event(),
            SessionEvent::InstructionsSnapshot {
                sha256: Sha256Digest::from_bytes(b""),
                files: Vec::new(),
                text: String::new(),
            }
        );
    }

    #[test]
    fn working_dir_chain_orders_parent_directories_before_child() {
        let fixture = Fixture::new();
        let child = fixture.workspace.join("crates").join("app");
        fs::create_dir_all(&child).unwrap();
        fixture.write_project("root\n");
        fixture.write_local("root local\n");
        Fixture::write(
            &fixture.workspace.join("crates").join(AGENTS_MD_FILE_NAME),
            "crates\n",
        );
        Fixture::write(&child.join(AGENTS_MD_FILE_NAME), "app\n");
        Fixture::write(&child.join(AGENTS_LOCAL_FILE_NAME), "app local\n");
        let result = AgentsMdLoader::new(&fixture.config_dir, &fixture.workspace, &child).load();
        assert_eq!(
            result.files(),
            &[
                fixture.workspace.join(AGENTS_MD_FILE_NAME),
                fixture.workspace.join(AGENTS_LOCAL_FILE_NAME),
                fixture.workspace.join("crates").join(AGENTS_MD_FILE_NAME),
                child.join(AGENTS_MD_FILE_NAME),
                child.join(AGENTS_LOCAL_FILE_NAME),
            ]
        );
        assert_eq!(
            result.text(),
            "root\n\nroot local\n\ncrates\n\napp\n\napp local\n"
        );
    }

    #[test]
    fn default_cap_truncates_both_files_at_line_boundaries_with_warnings() {
        let fixture = Fixture::new();
        let global = numbered_lines("a", 12_500);
        let project = numbered_lines("b", 12_500);
        assert_eq!(global.len(), 100_000);
        assert_eq!(project.len(), 100_000);
        fixture.write_global(&global);
        fixture.write_project(&project);
        let result = fixture.load();
        let global_path = fixture.config_dir.join(AGENTS_MD_FILE_NAME);
        let project_path = fixture.workspace.join(AGENTS_MD_FILE_NAME);
        assert_eq!(result.files(), &[global_path.clone(), project_path.clone()]);
        assert_eq!(
            result.warnings(),
            &[
                DiagnosticWarning::AgentsMdTruncated {
                    file: global_path,
                    kept_bytes: 61_440,
                    original_bytes: 100_000,
                },
                DiagnosticWarning::AgentsMdTruncated {
                    file: project_path,
                    kept_bytes: 4_096,
                    original_bytes: 100_000,
                },
            ]
        );
        assert_eq!(result.text().len(), 61_440 + 1 + 4_096);
        assert!(result.text().starts_with(&global[..61_440]));
        assert!(result.text().ends_with(&project[..4_096]));
        assert!(result.text().ends_with('\n'));
        assert_eq!(
            result.sha256(),
            Sha256Digest::from_bytes(result.text().as_bytes())
        );
    }

    #[test]
    fn small_project_file_is_kept_after_huge_global_file() {
        let fixture = Fixture::new();
        let global = numbered_lines("a", 12_500);
        fixture.write_global(&global);
        fixture.write_project("project instructions\n");
        let result = fixture.load();
        assert_eq!(result.files().len(), 2);
        assert!(result.text().ends_with("project instructions\n"));
        assert_eq!(
            result.warnings(),
            &[DiagnosticWarning::AgentsMdTruncated {
                file: fixture.config_dir.join(AGENTS_MD_FILE_NAME),
                kept_bytes: 65_512,
                original_bytes: 100_000,
            }]
        );
    }

    #[test]
    fn truncation_respects_utf8_line_boundaries() {
        let fixture = Fixture::new();
        let content = "ééé\nééé\n";
        assert_eq!(content.len(), 14);
        fixture.write_project(content);
        let result =
            AgentsMdLoader::new(&fixture.config_dir, &fixture.workspace, &fixture.workspace)
                .with_limits(AgentsMdLimits::new(8, 8))
                .load();
        assert_eq!(result.text(), "ééé\n");
        assert_eq!(
            result.warnings(),
            &[DiagnosticWarning::AgentsMdTruncated {
                file: fixture.workspace.join(AGENTS_MD_FILE_NAME),
                kept_bytes: 7,
                original_bytes: 14,
            }]
        );
    }

    #[test]
    fn truncation_without_a_line_boundary_contributes_nothing() {
        let fixture = Fixture::new();
        fixture.write_project(&"x".repeat(100));
        let result =
            AgentsMdLoader::new(&fixture.config_dir, &fixture.workspace, &fixture.workspace)
                .with_limits(AgentsMdLimits::new(10, 10))
                .load();
        assert!(result.is_empty());
        assert!(result.files().is_empty());
        assert_eq!(
            result.warnings(),
            &[DiagnosticWarning::AgentsMdTruncated {
                file: fixture.workspace.join(AGENTS_MD_FILE_NAME),
                kept_bytes: 0,
                original_bytes: 100,
            }]
        );
    }

    #[test]
    fn huge_file_reads_are_bounded() {
        use std::io::Write as _;

        let fixture = Fixture::new();
        let project_path = fixture.workspace.join(AGENTS_MD_FILE_NAME);
        let prefix = numbered_lines("a", 100);
        assert_eq!(prefix.len(), 800);
        {
            let mut file = fs::File::create(&project_path).unwrap();
            file.write_all(prefix.as_bytes()).unwrap();
            file.set_len(1 << 40).unwrap();
        }
        let result = fixture.load();
        assert_eq!(result.files(), std::slice::from_ref(&project_path));
        assert_eq!(result.text(), prefix);
        assert_eq!(
            result.warnings(),
            &[DiagnosticWarning::AgentsMdTruncated {
                file: project_path,
                kept_bytes: 800,
                original_bytes: 1 << 40,
            }]
        );
        assert_eq!(result.sha256(), Sha256Digest::from_bytes(prefix.as_bytes()));
    }

    #[test]
    fn invalid_utf8_file_is_skipped_with_warning() {
        let fixture = Fixture::new();
        fixture.write_global("global\n");
        let project_path = fixture.workspace.join(AGENTS_MD_FILE_NAME);
        fs::write(&project_path, [0xff, 0xfe, b'\n']).unwrap();
        let result = fixture.load();
        assert_eq!(
            result.files(),
            &[fixture.config_dir.join(AGENTS_MD_FILE_NAME)]
        );
        assert_eq!(result.text(), "global\n");
        assert_eq!(
            result.warnings(),
            &[DiagnosticWarning::AgentsMdInvalidUtf8 { file: project_path }]
        );
    }

    #[test]
    fn non_regular_agents_path_is_rejected() {
        let fixture = Fixture::new();
        let directory_path = fixture.workspace.join(AGENTS_MD_FILE_NAME);
        fs::create_dir_all(&directory_path).unwrap();
        fixture.write_local("local\n");
        let result = fixture.load();
        assert_eq!(
            result.files(),
            &[fixture.workspace.join(AGENTS_LOCAL_FILE_NAME)]
        );
        assert_eq!(result.text(), "local\n");
        assert_eq!(result.warnings().len(), 1);
        let message = runtime_message(&result.warnings()[0]);
        assert!(message.contains(&directory_path.display().to_string()));
        assert!(message.contains("not a regular file"));
    }

    #[test]
    fn final_component_symlink_is_rejected() {
        let fixture = Fixture::new();
        let target = fixture.root.join("target.md");
        Fixture::write(&target, "target content canary\n");
        let link_path = fixture.workspace.join(AGENTS_MD_FILE_NAME);
        symlink(&target, &link_path).unwrap();
        let result = fixture.load();
        assert!(result.is_empty());
        assert!(result.files().is_empty());
        assert!(!result.text().contains("canary"));
        assert_eq!(result.warnings().len(), 1);
        let message = runtime_message(&result.warnings()[0]);
        assert!(message.contains(&link_path.display().to_string()));
        assert!(message.contains("symbolic link"));
        assert!(!message.contains("canary"));
    }

    #[test]
    fn symlink_agents_to_credentials_is_rejected_without_canary() {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path().canonicalize().unwrap();
        let roots = XdgRoots::for_home(&home).unwrap();
        let workspace = home.join("workspace");
        fs::create_dir_all(&workspace).unwrap();
        fs::create_dir_all(roots.config_dir()).unwrap();
        fs::create_dir_all(roots.data_dir()).unwrap();
        let credentials = roots.credentials_file();
        let canary = "canary-credential-secret";
        fs::write(
            &credentials,
            format!("version = 1\n[credentials]\nopenai = \"{canary}\"\n"),
        )
        .unwrap();
        let global_link = roots.config_dir().join(AGENTS_MD_FILE_NAME);
        let project_link = workspace.join(AGENTS_MD_FILE_NAME);
        symlink(&credentials, &global_link).unwrap();
        symlink(&credentials, &project_link).unwrap();

        let result = load_agents_md_from_xdg(&roots, &workspace, &workspace);
        assert!(result.is_empty());
        assert!(result.files().is_empty());
        assert!(!result.text().contains(canary));
        assert!(!format!("{result:?}").contains(canary));
        assert_eq!(result.warnings().len(), 2);
        for (warning, link) in result.warnings().iter().zip([&global_link, &project_link]) {
            let message = runtime_message(warning);
            let link_text = link.display().to_string();
            assert!(message.contains(&link_text));
            assert!(message.contains("symbolic link"));
            assert!(!message.contains(canary));
        }
    }

    #[test]
    fn protected_regular_file_is_rejected() {
        let fixture = Fixture::new();
        let project_path = fixture.workspace.join(AGENTS_MD_FILE_NAME);
        let canary = "canary-protected-secret";
        Fixture::write(&project_path, &format!("{canary}\n"));
        let result = fixture.loader().with_protected_path(&project_path).load();
        assert!(result.is_empty());
        assert!(result.files().is_empty());
        assert!(!result.text().contains(canary));
        assert!(!format!("{result:?}").contains(canary));
        assert_eq!(result.warnings().len(), 1);
        let message = runtime_message(&result.warnings()[0]);
        assert!(message.contains(&project_path.display().to_string()));
        assert!(message.contains("protected"));
        assert!(!message.contains(canary));
    }

    #[test]
    fn hardlinked_agents_to_credentials_is_rejected() {
        let fixture = Fixture::new();
        let credentials = fixture.root.join("credentials.toml");
        let canary = "canary-hardlink-secret";
        Fixture::write(
            &credentials,
            &format!("version = 1\n[credentials]\nopenai = \"{canary}\"\n"),
        );
        let project_path = fixture.workspace.join(AGENTS_MD_FILE_NAME);
        fs::hard_link(&credentials, &project_path).unwrap();
        let result = fixture.loader().with_protected_path(&credentials).load();
        assert!(result.is_empty());
        assert!(result.files().is_empty());
        assert!(!result.text().contains(canary));
        assert!(!format!("{result:?}").contains(canary));
        assert_eq!(result.warnings().len(), 1);
        let message = runtime_message(&result.warnings()[0]);
        assert!(message.contains(&project_path.display().to_string()));
        assert!(message.contains("protected"));
        assert!(!message.contains(canary));
    }

    #[test]
    fn from_xdg_protects_credentials_file() {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path().canonicalize().unwrap();
        let roots = XdgRoots::for_home(&home).unwrap();
        let workspace = roots.data_dir();
        fs::create_dir_all(&workspace).unwrap();
        let credentials = roots.credentials_file();
        let canary = "canary-xdg-secret";
        Fixture::write(
            &credentials,
            &format!("version = 1\n[credentials]\nopenai = \"{canary}\"\n"),
        );
        let project_path = workspace.join(AGENTS_MD_FILE_NAME);
        fs::hard_link(&credentials, &project_path).unwrap();
        let result = load_agents_md_from_xdg(&roots, &workspace, &workspace);
        assert!(result.is_empty());
        assert!(result.files().is_empty());
        assert!(!result.text().contains(canary));
        assert!(!format!("{result:?}").contains(canary));
        assert_eq!(result.warnings().len(), 1);
        let message = runtime_message(&result.warnings()[0]);
        assert!(message.contains(&project_path.display().to_string()));
        assert!(message.contains("protected"));
        assert!(!message.contains(canary));
    }

    #[test]
    fn workspace_traversal_via_symlinked_directory_is_rejected() {
        let fixture = Fixture::new();
        fixture.write_project("root\n");
        let outside = fixture.root.join("outside");
        fs::create_dir_all(&outside).unwrap();
        Fixture::write(&outside.join(AGENTS_MD_FILE_NAME), "outside canary\n");
        let linked = fixture.workspace.join("crates");
        symlink(&outside, &linked).unwrap();
        let result = AgentsMdLoader::new(&fixture.config_dir, &fixture.workspace, &linked).load();
        assert_eq!(
            result.files(),
            &[fixture.workspace.join(AGENTS_MD_FILE_NAME)]
        );
        assert_eq!(result.text(), "root\n");
        assert!(!result.text().contains("canary"));
        assert!(result.warnings().is_empty());
    }

    #[test]
    fn digest_tracks_edit_add_and_delete_deterministically() {
        let fixture = Fixture::new();
        fixture.write_project("v1\n");
        let first = fixture.load();
        let first_sha = first.sha256();
        assert_eq!(first.text(), "v1\n");

        fixture.write_project("v2\n");
        let edited = fixture.load();
        assert_ne!(edited.sha256(), first_sha);
        assert_eq!(edited.sha256(), Sha256Digest::from_bytes(b"v2\n"));

        fixture.write_local("local\n");
        let added = fixture.load();
        assert_ne!(added.sha256(), edited.sha256());
        assert_eq!(added.files().len(), 2);

        fs::remove_file(fixture.workspace.join(AGENTS_LOCAL_FILE_NAME)).unwrap();
        let deleted = fixture.load();
        assert_eq!(deleted.sha256(), edited.sha256());
        assert_eq!(
            deleted.files(),
            &[fixture.workspace.join(AGENTS_MD_FILE_NAME)]
        );

        fixture.write_global("global\n");
        let global_added = fixture.load();
        assert_ne!(global_added.sha256(), deleted.sha256());
        assert_eq!(
            global_added.files()[0],
            fixture.config_dir.join(AGENTS_MD_FILE_NAME)
        );

        fs::remove_file(fixture.workspace.join(AGENTS_MD_FILE_NAME)).unwrap();
        let only_global = fixture.load();
        assert_eq!(only_global.text(), "global\n");
        assert_eq!(only_global.sha256(), Sha256Digest::from_bytes(b"global\n"));
        assert_eq!(fixture.load(), only_global);
    }

    #[test]
    fn claude_cursorrules_and_agents_directory_are_ignored() {
        let fixture = Fixture::new();
        fixture.write_project("project\n");
        Fixture::write(&fixture.workspace.join("CLAUDE.md"), "claude marker\n");
        Fixture::write(&fixture.workspace.join(".cursorrules"), "cursor marker\n");
        Fixture::write(
            &fixture.workspace.join(".agents").join(AGENTS_MD_FILE_NAME),
            "agents dir marker\n",
        );
        Fixture::write(
            &fixture
                .workspace
                .join(".agents")
                .join("skills")
                .join(AGENTS_MD_FILE_NAME),
            "skills marker\n",
        );
        let result = fixture.load();
        assert_eq!(
            result.files(),
            &[fixture.workspace.join(AGENTS_MD_FILE_NAME)]
        );
        assert_eq!(result.text(), "project\n");
        assert!(!result.text().contains("marker"));
        let chain = fixture.loader().chain_paths();
        assert!(
            chain
                .iter()
                .all(|path| !path.ends_with("CLAUDE.md") && !path.ends_with(".cursorrules"))
        );
        assert!(
            chain
                .iter()
                .all(|path| !path.starts_with(fixture.workspace.join(".agents")))
        );
    }

    #[test]
    fn snapshot_event_carries_exact_digest_and_text() {
        let fixture = Fixture::new();
        fixture.write_project("project\n");
        let result = fixture.load();
        let snapshot = result.snapshot.clone();
        assert_eq!(
            snapshot.sha256,
            Sha256Digest::from_bytes(snapshot.text.as_bytes())
        );
        let event = result.to_snapshot_event();
        assert_eq!(
            event,
            SessionEvent::InstructionsSnapshot {
                sha256: snapshot.sha256,
                files: snapshot.files.clone(),
                text: snapshot.text.clone(),
            }
        );
        assert_eq!(result.clone().into_snapshot_event(), event);
    }
}
