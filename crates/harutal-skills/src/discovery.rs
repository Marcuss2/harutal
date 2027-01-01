//! Skill discovery roots, precedence, catalog views, native stores, and Trash operations.

use std::collections::BTreeMap;
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use harutal_config::{ConfigV1, XdgRoots};
use harutal_core::ids::{Sha256Digest, SkillTrashId};
use harutal_core::skills::{
    SkillCollision, SkillCollisionEntry, SkillDescription, SkillDetail, SkillName, SkillOrigin,
    SkillPreviewDocument, SkillScanFinding, SkillScope, SkillStatus, SkillSummary, SkillTrashEntry,
    SkillsCatalogView, normalize_skill_collision_key,
};
use sha2::{Digest as _, Sha256};

use crate::bundle::{
    BundleFile, MAX_SKILL_FILE_BYTES, SKILL_FILE_NAME, ValidatedBundle, read_file_no_follow,
    validate_bundle,
};
use crate::bundled;
use crate::error::SkillError;
use crate::fsutil;
use crate::linter;
use crate::scanner;
use crate::trash::TrashStore;
use crate::trust::{WorkspaceTrustLedger, canonical_workspace_path};

/// Precedence rank for project `.agents/skills` roots.
pub const PROJECT_RANK: u32 = 100;
/// Precedence rank for configured extra read-only roots.
pub const EXTRA_PATH_RANK: u32 = 200;
/// Precedence rank for the native global data-root store.
pub const NATIVE_GLOBAL_RANK: u32 = 300;
/// Precedence rank for `~/.agents/skills`.
pub const USER_AGENTS_RANK: u32 = 400;
/// Precedence rank for `~/.skills`.
pub const USER_SKILLS_RANK: u32 = 500;
/// Precedence rank for embedded bundled skills.
pub const BUNDLED_RANK: u32 = 600;

/// Maximum number of skills listed in a model prompt catalog.
pub const MAX_CATALOG_PROMPT_ENTRIES: usize = 50;

/// A loaded skill with its validated bundle.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoadedSkill {
    /// Full skill detail and summary metadata.
    pub detail: SkillDetail,
    /// Validated bundle the skill was loaded from.
    pub bundle: ValidatedBundle,
}

/// Skills discovery engine over resolved XDG roots.
#[derive(Debug, Clone)]
pub struct SkillsEngine {
    xdg: XdgRoots,
    trust: WorkspaceTrustLedger,
    trash: TrashStore,
}

impl SkillsEngine {
    /// Creates an engine for `xdg`.
    #[must_use]
    pub fn new(xdg: XdgRoots) -> Self {
        let trust = WorkspaceTrustLedger::new(xdg.trusted_workspaces_path());
        let trash = TrashStore::new(xdg.trash_skills_dir());
        Self { xdg, trust, trash }
    }

    /// Returns the resolved XDG roots used by this engine.
    #[must_use]
    pub fn xdg(&self) -> &XdgRoots {
        &self.xdg
    }

    /// Discovers all visible skills and returns the catalog view.
    ///
    /// # Errors
    ///
    /// Returns [`SkillError`] when the trust ledger cannot be read.
    pub fn catalog(
        &self,
        config: &ConfigV1,
        workspace: Option<&Path>,
    ) -> Result<SkillsCatalogView, SkillError> {
        let workspace_trusted = match workspace {
            Some(path) => self.trust.is_trusted(path)?,
            None => false,
        };
        let loaded = self.discover_loaded(config, workspace)?;
        let skills: Vec<SkillSummary> = loaded
            .iter()
            .map(|skill| skill.detail.summary.clone())
            .collect();
        let collisions = build_collisions(&skills);
        Ok(SkillsCatalogView {
            workspace: workspace.map(Path::to_path_buf),
            workspace_trusted,
            skills,
            collisions,
        })
    }

    /// Loads a read-only preview of a catalog or bundled skill's `SKILL.md` and bundle files.
    ///
    /// Enforces workspace trust for project-scoped skills and reads files without following
    /// symlinks.
    ///
    /// # Errors
    ///
    /// Returns [`SkillError::TrustRequired`] for untrusted or missing project workspaces,
    /// [`SkillError::NotFound`] when absent, or validation/IO errors.
    pub fn preview_catalog_skill(
        &self,
        config: &ConfigV1,
        workspace: Option<&Path>,
        name: &SkillName,
        scope: SkillScope,
        origin: SkillOrigin,
    ) -> Result<SkillPreviewDocument, SkillError> {
        if origin == SkillOrigin::Bundled {
            if name.as_ref() != bundled::BUNDLED_WRITING_FOR_AGENTS_NAME {
                return Err(SkillError::NotFound {
                    name: name.to_string(),
                });
            }
            let parsed = bundled::parse_bundled_skill()?;
            return Ok(SkillPreviewDocument {
                name: parsed.frontmatter.name,
                description: parsed.frontmatter.description,
                source_label: "Bundled".to_owned(),
                location: bundled::bundled_skill_dir()
                    .join(SKILL_FILE_NAME)
                    .display()
                    .to_string(),
                raw_markdown: bundled::bundled_writing_for_agents().to_owned(),
                body: parsed.body,
                files: vec![SKILL_FILE_NAME.to_owned()],
            });
        }

        if scope == SkillScope::Project {
            let Some(workspace_path) = workspace else {
                return Err(SkillError::TrustRequired {
                    workspace: PathBuf::new(),
                });
            };
            let canonical = canonical_workspace_path(workspace_path);
            if !self.trust.is_trusted(&canonical)? {
                return Err(SkillError::TrustRequired {
                    workspace: canonical,
                });
            }
        }

        let loaded = self.discover_loaded(config, workspace)?;
        let Some(skill) = loaded.into_iter().find(|skill| {
            skill.detail.summary.name == *name
                && skill.detail.summary.scope == scope
                && skill.detail.summary.origin == origin
        }) else {
            return Err(SkillError::NotFound {
                name: name.to_string(),
            });
        };

        let skill_md_path = skill.bundle.root.join(SKILL_FILE_NAME);
        let bytes = read_file_no_follow(&skill_md_path, MAX_SKILL_FILE_BYTES)?;
        let raw_markdown = String::from_utf8(bytes).map_err(|_utf8| SkillError::InvalidBundle {
            reason: format!("{SKILL_FILE_NAME} is not valid UTF-8"),
        })?;
        let source_label = match origin {
            SkillOrigin::Project => "Project",
            SkillOrigin::ExtraPath => "Extra path",
            SkillOrigin::NativeGlobal => "Global",
            SkillOrigin::UserAgents => "User (~/.agents)",
            SkillOrigin::UserSkills => "User (~/.skills)",
            SkillOrigin::Bundled => "Bundled",
        };
        let files = skill
            .bundle
            .files
            .into_iter()
            .map(|file| file.relative_path)
            .collect();
        Ok(SkillPreviewDocument {
            name: skill.detail.summary.name,
            description: skill.detail.summary.description,
            source_label: source_label.to_owned(),
            location: skill_md_path.display().to_string(),
            raw_markdown,
            body: skill.bundle.parsed.body,
            files,
        })
    }

    /// Loads the highest-precedence model-invocable skill with `name`.
    ///
    /// # Errors
    ///
    /// Returns [`SkillError::NotFound`] when absent, [`SkillError::Disabled`] when disabled or
    /// when `disable-model-invocation` is set, and trust-ledger errors.
    pub fn load(
        &self,
        config: &ConfigV1,
        workspace: Option<&Path>,
        name: &SkillName,
    ) -> Result<LoadedSkill, SkillError> {
        let loaded = self.discover_loaded(config, workspace)?;
        let matching: Vec<LoadedSkill> = loaded
            .into_iter()
            .filter(|skill| skill.detail.summary.name == *name)
            .collect();
        if matching.is_empty() {
            return Err(SkillError::NotFound {
                name: name.to_string(),
            });
        }
        let mut disabled = false;
        let mut model_disabled = false;
        for skill in matching {
            if skill.detail.summary.status == SkillStatus::Disabled {
                disabled = true;
                continue;
            }
            if skill.detail.disable_model_invocation {
                model_disabled = true;
                continue;
            }
            return Ok(skill);
        }
        if disabled {
            return Err(SkillError::Disabled {
                name: name.to_string(),
            });
        }
        if model_disabled {
            return Err(SkillError::ModelInvocationDisabled {
                name: name.to_string(),
            });
        }
        Err(SkillError::NotFound {
            name: name.to_string(),
        })
    }

    /// Loads the highest-precedence user-invocable skill with `name`.
    ///
    /// # Errors
    ///
    /// Returns [`SkillError::NotFound`] when absent, [`SkillError::Disabled`] when disabled,
    /// [`SkillError::InvalidInput`] when the skill is not user-invocable, and trust-ledger errors.
    pub fn load_user_invocable(
        &self,
        config: &ConfigV1,
        workspace: Option<&Path>,
        name: &SkillName,
    ) -> Result<LoadedSkill, SkillError> {
        let loaded = self.discover_loaded(config, workspace)?;
        let matching: Vec<LoadedSkill> = loaded
            .into_iter()
            .filter(|skill| skill.detail.summary.name == *name)
            .collect();
        if matching.is_empty() {
            return Err(SkillError::NotFound {
                name: name.to_string(),
            });
        }
        let mut disabled = false;
        let mut not_invocable = false;
        for skill in matching {
            if skill.detail.summary.status == SkillStatus::Disabled {
                disabled = true;
                continue;
            }
            if !skill.detail.summary.user_invocable {
                not_invocable = true;
                continue;
            }
            return Ok(skill);
        }
        if disabled {
            return Err(SkillError::Disabled {
                name: name.to_string(),
            });
        }
        if not_invocable {
            return Err(SkillError::InvalidInput {
                reason: format!("skill `{name}` is not user-invocable"),
            });
        }
        Err(SkillError::NotFound {
            name: name.to_string(),
        })
    }

    /// Renders the compact model prompt listing enabled model-invocable skills.
    ///
    /// # Errors
    ///
    /// Returns [`SkillError`] when discovery or trust-ledger reads fail.
    pub fn catalog_prompt(
        &self,
        config: &ConfigV1,
        workspace: Option<&Path>,
    ) -> Result<String, SkillError> {
        let loaded = self.discover_loaded(config, workspace)?;
        let mut seen = std::collections::BTreeSet::new();
        let mut lines: Vec<String> = Vec::new();
        let mut omitted = 0usize;
        for skill in loaded
            .iter()
            .filter(|skill| skill.detail.summary.model_invocable)
        {
            let name = skill.detail.summary.name.clone();
            if !seen.insert(name.clone()) {
                continue;
            }
            if lines.len() >= MAX_CATALOG_PROMPT_ENTRIES {
                omitted += 1;
                continue;
            }
            let description = skill
                .detail
                .summary
                .description
                .to_string()
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ");
            lines.push(format!("- {name}: {description}"));
        }
        if lines.is_empty() {
            return Ok(String::new());
        }
        let header = "## Available skills\nLoad a skill with tools.skills.load(name=...) only when relevant.";
        let mut output = format!("{header}\n{}", lines.join("\n"));
        if omitted > 0 {
            output.push_str(&format!(
                "\n- … and {omitted} more skill(s); use tools.skills.load(name=...) with a known name"
            ));
        }
        Ok(output)
    }

    /// Returns visible skills whose normalized name collides with `candidate`.
    ///
    /// # Errors
    ///
    /// Returns [`SkillError`] when discovery or trust-ledger reads fail.
    pub fn collision_check(
        &self,
        config: &ConfigV1,
        workspace: Option<&Path>,
        candidate: &str,
    ) -> Result<Vec<SkillCollisionEntry>, SkillError> {
        let key = normalize_skill_collision_key(candidate);
        let loaded = self.discover_loaded(config, workspace)?;
        let mut entries: Vec<SkillCollisionEntry> = loaded
            .iter()
            .filter(|skill| {
                normalize_skill_collision_key(skill.detail.summary.name.as_ref()) == key
            })
            .map(|skill| SkillCollisionEntry {
                name: skill.detail.summary.name.clone(),
                scope: skill.detail.summary.scope,
                origin: skill.detail.summary.origin,
                rank: skill.detail.summary.rank,
            })
            .collect();
        entries.sort_by(|left, right| {
            left.rank
                .cmp(&right.rank)
                .then_with(|| left.name.cmp(&right.name))
                .then_with(|| left.origin.cmp(&right.origin))
        });
        Ok(entries)
    }

    /// Returns the native store directory for `name`, without creating it.
    ///
    /// # Errors
    ///
    /// Returns [`SkillError::TrustRequired`] for an untrusted or missing project workspace, or
    /// trust-ledger errors.
    pub fn native_skill_dir(
        &self,
        scope: SkillScope,
        workspace: Option<&Path>,
        name: &SkillName,
    ) -> Result<PathBuf, SkillError> {
        match scope {
            SkillScope::Global => Ok(self.xdg.skills_dir().join(name.as_ref())),
            SkillScope::Project => {
                let Some(workspace) = workspace else {
                    return Err(SkillError::TrustRequired {
                        workspace: PathBuf::new(),
                    });
                };
                let canonical = canonical_workspace_path(workspace);
                if !self.trust.is_trusted(&canonical)? {
                    return Err(SkillError::TrustRequired {
                        workspace: canonical,
                    });
                }
                let root = project_skill_root_checked(&canonical, false)?
                    .unwrap_or_else(|| canonical.join(".agents").join("skills"));
                Ok(root.join(name.as_ref()))
            }
        }
    }

    /// Moves a native skill bundle to Trash and removes the original directory.
    ///
    /// # Errors
    ///
    /// Returns [`SkillError::ReadOnly`] for non-native skills, [`SkillError::Locked`] for locked
    /// skills, [`SkillError::NotFound`] when absent, [`SkillError::TrustRequired`] for untrusted
    /// project workspaces, and copy/IO errors.
    pub fn move_to_trash(
        &self,
        config: &ConfigV1,
        name: &SkillName,
        scope: SkillScope,
        workspace: Option<&Path>,
    ) -> Result<SkillTrashEntry, SkillError> {
        let native_dir = self.native_skill_dir(scope, workspace, name)?;
        let origin = native_origin(scope);
        if key_matches(&config.skills.locked, name, scope) {
            return Err(SkillError::Locked {
                name: name.to_string(),
            });
        }
        let metadata = match fs::symlink_metadata(&native_dir) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == ErrorKind::NotFound => {
                let loaded = self.discover_loaded(config, workspace)?;
                if let Some(skill) = loaded.iter().find(|skill| {
                    skill.detail.summary.name == *name && skill.detail.summary.read_only
                }) {
                    return Err(SkillError::ReadOnly {
                        path: skill.detail.summary.path.clone(),
                    });
                }
                return Err(SkillError::NotFound {
                    name: name.to_string(),
                });
            }
            Err(source) => {
                return Err(SkillError::Io {
                    path: native_dir,
                    source,
                });
            }
        };
        if metadata.file_type().is_symlink() {
            return Err(SkillError::SymlinkRejected { path: native_dir });
        }
        if !metadata.is_dir() {
            return Err(SkillError::NotFound {
                name: name.to_string(),
            });
        }
        let stored_workspace = match scope {
            SkillScope::Project => workspace.map(canonical_workspace_path),
            SkillScope::Global => None,
        };
        let entry = self.trash.backup(
            &native_dir,
            name.clone(),
            scope,
            origin,
            stored_workspace.as_deref(),
            None,
        )?;
        fsutil::remove_dir_safe(&native_dir)?;
        Ok(entry)
    }

    /// Lists all recoverable Trash entries.
    ///
    /// # Errors
    ///
    /// Returns [`SkillError`] when reading Trash metadata fails.
    pub fn trash_list(&self) -> Result<Vec<SkillTrashEntry>, SkillError> {
        self.trash.list()
    }

    /// Restores one Trash entry, backing up any occupant, and returns a fresh catalog.
    ///
    /// # Errors
    ///
    /// Returns [`SkillError::TrashNotFound`], [`SkillError::TrustRequired`], copy/IO errors, or
    /// discovery errors.
    pub fn trash_restore(
        &self,
        config: &ConfigV1,
        id: SkillTrashId,
        workspace: Option<&Path>,
    ) -> Result<SkillsCatalogView, SkillError> {
        let entry = self.trash.get(id)?;
        if key_matches(&config.skills.locked, &entry.name, entry.scope) {
            return Err(SkillError::Locked {
                name: entry.name.to_string(),
            });
        }
        let destination = match entry.scope {
            SkillScope::Global => self.xdg.skills_dir().join(entry.name.as_ref()),
            SkillScope::Project => {
                let original_workspace = entry
                    .workspace
                    .clone()
                    .or_else(|| {
                        entry
                            .original_path
                            .parent()
                            .and_then(Path::parent)
                            .map(Path::to_path_buf)
                    })
                    .ok_or_else(|| SkillError::TrustRequired {
                        workspace: PathBuf::new(),
                    })?;
                let original_canonical = canonical_workspace_path(&original_workspace);
                if let Some(requested) = workspace
                    && canonical_workspace_path(requested) != original_canonical
                {
                    return Err(SkillError::InvalidInput {
                        reason: format!(
                            "trash entry belongs to workspace {}",
                            original_canonical.display()
                        ),
                    });
                }
                self.native_skill_dir(SkillScope::Project, Some(&original_canonical), &entry.name)?
            }
        };
        let mut displaced: Option<PathBuf> = None;
        match fs::symlink_metadata(&destination) {
            Ok(_) => {
                self.trash.backup(
                    &destination,
                    entry.name.clone(),
                    entry.scope,
                    native_origin(entry.scope),
                    entry.workspace.as_deref(),
                    Some("replaced by trash restore".to_owned()),
                )?;
                let temporary = fsutil::temp_sibling(&destination, "displaced");
                fs::rename(&destination, &temporary).map_err(|source| SkillError::Io {
                    path: destination.clone(),
                    source,
                })?;
                displaced = Some(temporary);
            }
            Err(error) if error.kind() == ErrorKind::NotFound => {}
            Err(source) => {
                return Err(SkillError::Io {
                    path: destination,
                    source,
                });
            }
        }
        if let Err(error) = self.trash.restore(id, &destination) {
            if let Some(previous) = displaced.take() {
                drop(fs::rename(&previous, &destination));
            }
            return Err(error);
        }
        if let Some(previous) = displaced {
            drop(fsutil::remove_dir_safe(&previous));
        }
        self.catalog(config, workspace.or(entry.workspace.as_deref()))
    }

    /// Permanently deletes one Trash entry.
    ///
    /// # Errors
    ///
    /// Returns [`SkillError::TrashNotFound`] when absent, or I/O errors.
    pub fn trash_delete(&self, id: SkillTrashId) -> Result<(), SkillError> {
        self.trash.delete(id)
    }

    /// Validates, scans, backs up any occupant, and atomically installs a bundle directory.
    ///
    /// # Errors
    ///
    /// Returns scan/validation errors, [`SkillError::TrustRequired`], or copy/IO errors.
    pub fn install_bundle_from_dir(
        &self,
        source_dir: &Path,
        name: &SkillName,
        scope: SkillScope,
        workspace: Option<&Path>,
        previous_sha: Option<Sha256Digest>,
        note: Option<String>,
    ) -> Result<(PathBuf, Sha256Digest, Option<Sha256Digest>), SkillError> {
        self.install_bundle_from_dir_with_config(
            &ConfigV1::default(),
            source_dir,
            name,
            scope,
            workspace,
            previous_sha,
            note,
        )
    }

    /// Validates, scans, checks `[skills].locked`, backs up any occupant, and atomically installs.
    ///
    /// # Errors
    ///
    /// Returns [`SkillError::Locked`] when the skill is locked, scan/validation errors,
    /// [`SkillError::TrustRequired`], or copy/IO errors.
    #[expect(
        clippy::too_many_arguments,
        reason = "install keeps the typed bundle metadata and lock check parameters explicit"
    )]
    pub fn install_bundle_from_dir_with_config(
        &self,
        config: &ConfigV1,
        source_dir: &Path,
        name: &SkillName,
        scope: SkillScope,
        workspace: Option<&Path>,
        previous_sha: Option<Sha256Digest>,
        note: Option<String>,
    ) -> Result<(PathBuf, Sha256Digest, Option<Sha256Digest>), SkillError> {
        if key_matches(&config.skills.locked, name, scope) {
            return Err(SkillError::Locked {
                name: name.to_string(),
            });
        }
        let target = self.native_skill_dir(scope, workspace, name)?;
        if fs::canonicalize(source_dir).ok() == fs::canonicalize(&target).ok()
            && fs::canonicalize(source_dir).is_ok()
        {
            return Err(SkillError::InvalidInput {
                reason: "source and target are the same directory".to_owned(),
            });
        }
        let parent = target.parent().unwrap_or_else(|| Path::new("."));
        fsutil::ensure_dir(parent)?;
        // Stage first, then validate/scan the exact bytes that will be installed.
        let temporary = fsutil::temp_sibling(&target, "install");
        if let Err(error) = fsutil::copy_dir_safe(source_dir, &temporary) {
            if temporary.exists() {
                drop(fsutil::remove_dir_safe(&temporary));
            }
            return Err(error);
        }
        let validated = match validate_bundle_and_scan(&temporary, Some(name.as_ref())) {
            Ok(validated) => validated,
            Err(error) => {
                if temporary.exists() {
                    drop(fsutil::remove_dir_safe(&temporary));
                }
                return Err(error);
            }
        };
        let target_exists = match fs::symlink_metadata(&target) {
            Ok(metadata) => {
                if metadata.file_type().is_symlink() {
                    drop(fsutil::remove_dir_safe(&temporary));
                    return Err(SkillError::SymlinkRejected { path: target });
                }
                true
            }
            Err(error) if error.kind() == ErrorKind::NotFound => false,
            Err(source) => {
                drop(fsutil::remove_dir_safe(&temporary));
                return Err(SkillError::Io {
                    path: target,
                    source,
                });
            }
        };
        let mut prior = previous_sha;
        let displaced = if target_exists {
            if prior.is_none() {
                prior = validate_bundle(&target)
                    .ok()
                    .map(|bundle| bundle.bundle_sha256);
            }
            if let Err(error) = self.trash.backup(
                &target,
                name.clone(),
                scope,
                native_origin(scope),
                workspace,
                note,
            ) {
                drop(fsutil::remove_dir_safe(&temporary));
                return Err(error);
            }
            let old = fsutil::temp_sibling(&target, "displaced");
            if let Err(source) = fs::rename(&target, &old) {
                drop(fsutil::remove_dir_safe(&temporary));
                return Err(SkillError::Io {
                    path: target,
                    source,
                });
            }
            Some(old)
        } else {
            None
        };
        if let Err(source) = fs::rename(&temporary, &target) {
            if let Some(old) = displaced {
                drop(fs::rename(&old, &target));
            }
            if temporary.exists() {
                drop(fsutil::remove_dir_safe(&temporary));
            }
            return Err(SkillError::Io {
                path: target,
                source,
            });
        }
        if let Some(old) = displaced {
            drop(fsutil::remove_dir_safe(&old));
        }
        Ok((target, validated.bundle_sha256, prior))
    }

    fn discover_loaded(
        &self,
        config: &ConfigV1,
        workspace: Option<&Path>,
    ) -> Result<Vec<LoadedSkill>, SkillError> {
        let workspace_trusted = match workspace {
            Some(path) => self.trust.is_trusted(path)?,
            None => false,
        };
        let mut roots: Vec<RootSpec> = Vec::new();
        if workspace_trusted && let Some(workspace) = workspace {
            let canonical = canonical_workspace_path(workspace);
            for root in project_skill_roots(&canonical)? {
                roots.push(RootSpec {
                    path: root,
                    origin: SkillOrigin::Project,
                    rank: PROJECT_RANK,
                    scope: SkillScope::Project,
                });
            }
        }
        for path in &config.skills.extra_paths {
            if !path.is_absolute() {
                tracing::warn!(path = %path.display(), "skipping relative extra skill path");
                continue;
            }
            match fs::symlink_metadata(path) {
                Ok(metadata) if metadata.file_type().is_symlink() => {
                    tracing::warn!(path = %path.display(), "skipping symlink extra skill path");
                    continue;
                }
                Ok(metadata) if metadata.is_dir() => {}
                Ok(_) => continue,
                Err(error) if error.kind() == ErrorKind::NotFound => continue,
                Err(error) => {
                    tracing::warn!(path = %path.display(), error = %error, "skipping unreadable extra skill path");
                    continue;
                }
            }
            roots.push(RootSpec {
                path: path.clone(),
                origin: SkillOrigin::ExtraPath,
                rank: EXTRA_PATH_RANK,
                scope: SkillScope::Global,
            });
        }
        roots.push(RootSpec {
            path: self.xdg.skills_dir(),
            origin: SkillOrigin::NativeGlobal,
            rank: NATIVE_GLOBAL_RANK,
            scope: SkillScope::Global,
        });
        roots.push(RootSpec {
            path: self.xdg.home().join(".agents").join("skills"),
            origin: SkillOrigin::UserAgents,
            rank: USER_AGENTS_RANK,
            scope: SkillScope::Global,
        });
        roots.push(RootSpec {
            path: self.xdg.home().join(".skills"),
            origin: SkillOrigin::UserSkills,
            rank: USER_SKILLS_RANK,
            scope: SkillScope::Global,
        });

        let mut loaded = Vec::new();
        for root in roots {
            match discover_root(&root, config) {
                Ok(mut skills) => loaded.append(&mut skills),
                Err(error) => {
                    tracing::warn!(path = %root.path.display(), error = %error, "skipping unreadable skill root");
                }
            }
        }
        loaded.push(bundled_loaded(config)?);
        loaded.sort_by(|left, right| {
            left.detail
                .summary
                .rank
                .cmp(&right.detail.summary.rank)
                .then_with(|| left.detail.summary.name.cmp(&right.detail.summary.name))
                .then_with(|| left.detail.summary.path.cmp(&right.detail.summary.path))
        });
        let mut seen_names = std::collections::BTreeSet::new();
        let tuples: Vec<(SkillName, SkillScope, SkillDescription)> = loaded
            .iter()
            .filter(|skill| {
                skill.detail.summary.model_invocable
                    && skill.detail.summary.status != SkillStatus::Disabled
            })
            .filter(|skill| seen_names.insert(skill.detail.summary.name.clone()))
            .map(|skill| {
                (
                    skill.detail.summary.name.clone(),
                    skill.detail.summary.scope,
                    skill.detail.summary.description.clone(),
                )
            })
            .collect();
        let duplicate_findings = linter::lint_duplicate_descriptions(&tuples);
        for finding in duplicate_findings {
            for skill in &mut loaded {
                let marker = format!("`{}`", skill.detail.summary.name);
                if finding.message.contains(&marker) {
                    skill.detail.summary.lint_findings.push(finding.clone());
                }
            }
        }
        Ok(loaded)
    }
}

struct RootSpec {
    path: PathBuf,
    origin: SkillOrigin,
    rank: u32,
    scope: SkillScope,
}

fn discover_root(root: &RootSpec, config: &ConfigV1) -> Result<Vec<LoadedSkill>, SkillError> {
    let metadata = match fs::symlink_metadata(&root.path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
        Err(source) => {
            return Err(SkillError::Io {
                path: root.path.clone(),
                source,
            });
        }
    };
    if metadata.file_type().is_symlink() {
        tracing::warn!(path = %root.path.display(), "skipping symlink skill root");
        return Ok(Vec::new());
    }
    if !metadata.is_dir() {
        return Ok(Vec::new());
    }
    let read_dir = fs::read_dir(&root.path).map_err(|source| SkillError::Io {
        path: root.path.clone(),
        source,
    })?;
    let mut entries = Vec::new();
    for entry in read_dir {
        entries.push(entry.map_err(|source| SkillError::Io {
            path: root.path.clone(),
            source,
        })?);
    }
    entries.sort_by_key(|entry| entry.file_name());
    let mut skills = Vec::new();
    for entry in entries {
        let path = entry.path();
        let Some(directory_name) = path.file_name().and_then(|name| name.to_str()) else {
            continue;
        };
        let metadata = match fs::symlink_metadata(&path) {
            Ok(metadata) => metadata,
            Err(error) => {
                tracing::warn!(path = %path.display(), error = %error, "skipping unreadable skill entry");
                continue;
            }
        };
        if metadata.file_type().is_symlink() {
            tracing::warn!(path = %path.display(), "skipping symlink skill entry");
            continue;
        }
        if !metadata.is_dir() {
            continue;
        }
        let skill_md = path.join("SKILL.md");
        match fs::symlink_metadata(&skill_md) {
            Ok(metadata) if metadata.is_file() && !metadata.file_type().is_symlink() => {}
            _ => continue,
        }
        match validate_bundle(&path) {
            Ok(bundle) => {
                if bundle.parsed.frontmatter.name.as_ref() != directory_name {
                    tracing::warn!(path = %path.display(), "skipping skill with mismatched directory name");
                    continue;
                }
                match scanner::scan_validated_bundle(&bundle) {
                    Ok(scan_findings) => {
                        skills.push(make_loaded(
                            bundle,
                            root.origin,
                            root.rank,
                            root.scope,
                            config,
                            scan_findings,
                        ));
                    }
                    Err(error) => {
                        tracing::warn!(path = %path.display(), error = %error, "skipping unreadable skill bundle");
                    }
                }
            }
            Err(error) => {
                tracing::warn!(path = %path.display(), error = %error, "skipping invalid skill bundle");
            }
        }
    }
    Ok(skills)
}

fn make_loaded(
    bundle: ValidatedBundle,
    origin: SkillOrigin,
    rank: u32,
    scope: SkillScope,
    config: &ConfigV1,
    scan_findings: Vec<SkillScanFinding>,
) -> LoadedSkill {
    let parsed = bundle.parsed.clone();
    let frontmatter = &parsed.frontmatter;
    let lint_findings = linter::lint_skill(&parsed, &bundle);
    let status = if key_matches(&config.skills.disabled, &frontmatter.name, scope) {
        SkillStatus::Disabled
    } else if key_matches(&config.skills.locked, &frontmatter.name, scope) {
        SkillStatus::Locked
    } else {
        SkillStatus::Enabled
    };
    let user_invocable = status != SkillStatus::Disabled && frontmatter.user_invocable;
    let summary = SkillSummary {
        name: frontmatter.name.clone(),
        description: frontmatter.description.clone(),
        scope,
        origin,
        status,
        rank,
        path: bundle.root.clone(),
        read_only: origin.is_read_only(),
        model_invocable: status != SkillStatus::Disabled && !frontmatter.disable_model_invocation,
        user_invocable,
        lint_findings,
        scan_findings,
    };
    let files = bundle
        .files
        .iter()
        .map(|file| file.relative_path.clone())
        .collect();
    let detail = SkillDetail {
        summary,
        body: parsed.body.clone(),
        license: frontmatter.license.clone(),
        compatibility: frontmatter.compatibility.clone(),
        metadata: frontmatter.metadata.clone(),
        allowed_tools: frontmatter.allowed_tools.clone(),
        disable_model_invocation: frontmatter.disable_model_invocation,
        user_invocable,
        files,
    };
    LoadedSkill { detail, bundle }
}

fn bundled_loaded(config: &ConfigV1) -> Result<LoadedSkill, SkillError> {
    let content = bundled::bundled_writing_for_agents();
    let parsed = bundled::parse_bundled_skill()?;
    let file_sha = Sha256Digest::from_bytes(content.as_bytes());
    let mut hasher = Sha256::new();
    hasher.update(b"SKILL.md");
    hasher.update([0u8]);
    hasher.update((content.len() as u64).to_le_bytes());
    hasher.update([0u8]);
    hasher.update(content.as_bytes());
    let mut output = [0u8; 32];
    output.copy_from_slice(&hasher.finalize());
    let bundle = ValidatedBundle {
        root: bundled::bundled_skill_dir(),
        files: vec![BundleFile {
            relative_path: "SKILL.md".to_owned(),
            bytes: content.len() as u64,
            sha256: file_sha,
        }],
        parsed,
        bundle_sha256: Sha256Digest::from_array(output),
    };
    let scan_findings = scanner::scan_text("SKILL.md", content);
    Ok(make_loaded(
        bundle,
        SkillOrigin::Bundled,
        BUNDLED_RANK,
        SkillScope::Global,
        config,
        scan_findings,
    ))
}

fn build_collisions(skills: &[SkillSummary]) -> Vec<SkillCollision> {
    let mut groups: BTreeMap<String, Vec<SkillCollisionEntry>> = BTreeMap::new();
    for skill in skills {
        let key = normalize_skill_collision_key(skill.name.as_ref());
        groups.entry(key).or_default().push(SkillCollisionEntry {
            name: skill.name.clone(),
            scope: skill.scope,
            origin: skill.origin,
            rank: skill.rank,
        });
    }
    groups
        .into_iter()
        .filter_map(|(key, mut entries)| {
            if entries.len() < 2 {
                return None;
            }
            entries.sort_by(|left, right| {
                left.rank
                    .cmp(&right.rank)
                    .then_with(|| left.name.cmp(&right.name))
                    .then_with(|| left.origin.cmp(&right.origin))
            });
            Some(SkillCollision { key, entries })
        })
        .collect()
}

fn project_skill_roots(canonical_workspace: &Path) -> Result<Vec<PathBuf>, SkillError> {
    let mut ancestors: Vec<&Path> = Vec::new();
    let mut stop = canonical_workspace;
    for ancestor in canonical_workspace.ancestors().take(8) {
        ancestors.push(ancestor);
        if fs::symlink_metadata(ancestor.join(".git")).is_ok() {
            stop = ancestor;
            break;
        }
    }
    if let Some(position) = ancestors.iter().position(|ancestor| *ancestor == stop) {
        ancestors.truncate(position + 1);
    }
    let mut roots = Vec::new();
    for ancestor in ancestors.into_iter().rev() {
        if let Some(root) = project_skill_root_checked(ancestor, true)? {
            roots.push(root);
        }
    }
    Ok(roots)
}

fn project_skill_root_checked(
    canonical_workspace: &Path,
    for_discovery: bool,
) -> Result<Option<PathBuf>, SkillError> {
    let agents = canonical_workspace.join(".agents");
    match fs::symlink_metadata(&agents) {
        Ok(metadata) if metadata.file_type().is_symlink() => {
            return Err(SkillError::SymlinkRejected { path: agents });
        }
        Ok(metadata) if metadata.is_dir() => {}
        Ok(_) => return Ok(None),
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
        Err(source) => {
            return Err(SkillError::Io {
                path: agents,
                source,
            });
        }
    }
    let skills = agents.join("skills");
    match fs::symlink_metadata(&skills) {
        Ok(metadata) if metadata.file_type().is_symlink() => {
            Err(SkillError::SymlinkRejected { path: skills })
        }
        Ok(metadata) if metadata.is_dir() => Ok(Some(skills)),
        Ok(_) => Ok(None),
        Err(error) if error.kind() == ErrorKind::NotFound => {
            if for_discovery {
                Ok(None)
            } else {
                Ok(Some(skills))
            }
        }
        Err(source) => Err(SkillError::Io {
            path: skills,
            source,
        }),
    }
}

fn key_matches(keys: &[String], name: &SkillName, scope: SkillScope) -> bool {
    let scoped = format!("{}:{}", scope.as_str(), name.as_ref());
    keys.iter()
        .any(|key| key == name.as_ref() || key == &scoped)
}

fn native_origin(scope: SkillScope) -> SkillOrigin {
    match scope {
        SkillScope::Project => SkillOrigin::Project,
        SkillScope::Global => SkillOrigin::NativeGlobal,
    }
}

/// Validates and scans a bundle directory with an optional expected name.
///
/// # Errors
///
/// Returns [`SkillError::SecretScanBlocked`] for blocking findings or bundle validation errors.
pub fn validate_and_scan_bundle(
    root: &Path,
    expected_name: Option<&str>,
) -> Result<ValidatedBundle, SkillError> {
    validate_bundle_and_scan(root, expected_name)
}

pub use crate::bundle::validate_bundle_and_scan;
