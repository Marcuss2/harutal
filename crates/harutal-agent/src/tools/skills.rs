//! Host tool handlers for `skills.load` and `skills.suggest` (ADR 0013).

use std::collections::BTreeSet;
use std::path::PathBuf;
use std::sync::Arc;

use harutal_config::ConfigStore;
use harutal_config::schema::ConfigV1;
use harutal_config::xdg::XdgRoots;
use harutal_core::error::ToolError;
use harutal_core::events::SessionEvent;
use harutal_core::ids::{BlockId, Seq, SessionId, SkillSuggestionId, ToolName};
use harutal_core::skills::{
    PendingSkillSuggestion, SkillAuthoringMode, SkillDescription, SkillsCatalogView,
};
use harutal_core::tools::{
    FieldSpec, ParamSpec, SkillsLoadArgs, SkillsLoadOutput, SkillsSuggestArgs, SkillsSuggestOutput,
    ToolAnnotations, ToolDescriptor, ValueType,
};
use harutal_skills::{PendingSuggestionsStore, SkillError, SkillsEngine};
use harutal_store::fs::SessionDir;
use harutal_store::jsonl::JsonlLog;
use harutal_store::projection::expand_context_checkpoints;
use jiff::Timestamp;

use crate::redactor::SecretRedactor;
use crate::tools::pipeline::EventSink;

/// Maximum number of blocks accepted in one `skills.suggest` citation.
const MAX_SUGGEST_BLOCKS: u64 = 256;

/// Concrete host-tool handler for skill loading and suggestion recording.
pub struct SkillsTools {
    xdg: XdgRoots,
    workspace: PathBuf,
    config: ConfigV1,
    sessions_root: PathBuf,
    session_id: SessionId,
    sink: Arc<dyn EventSink>,
    redactor: SecretRedactor,
}

impl SkillsTools {
    /// Creates a skills tool handler for one session.
    #[must_use]
    pub fn new(
        xdg: XdgRoots,
        workspace: PathBuf,
        config: ConfigV1,
        sessions_root: PathBuf,
        session_id: SessionId,
        sink: Arc<dyn EventSink>,
        redactor: SecretRedactor,
    ) -> Self {
        Self {
            xdg,
            workspace,
            config,
            sessions_root,
            session_id,
            sink,
            redactor,
        }
    }

    /// Executes `skills.load(name)`.
    ///
    /// # Errors
    ///
    /// Returns typed validation/permission/I/O tool errors when the skill is missing, disabled,
    /// model invocation is disabled, the workspace is untrusted for a project skill, or the
    /// bundle cannot be read safely.
    pub fn execute_load(&self, args: &SkillsLoadArgs) -> Result<SkillsLoadOutput, ToolError> {
        let config = self.live_config();
        let engine = SkillsEngine::new(self.xdg.clone());
        let loaded = engine
            .load(&config, Some(&self.workspace), &args.name)
            .map_err(|error| map_skill_error("skills.load", &error))?;
        Ok(SkillsLoadOutput {
            detail: loaded.detail,
        })
    }

    fn live_config(&self) -> ConfigV1 {
        if self.xdg.config_file().exists()
            && let Ok(loaded) = ConfigStore::from_roots(&self.xdg).load()
        {
            return loaded.into_config();
        }
        self.config.clone()
    }

    /// Executes `skills.suggest(name, description, blocks)`.
    ///
    /// Validates the name/description and every cited block range against active, compacted, and
    /// sealed-segment completed blocks, persists the pending suggestion, and appends
    /// `skill/suggested` to the session log. Never defers compaction.
    ///
    /// # Errors
    ///
    /// Returns typed validation/permission/I/O tool errors when authoring is off, the cited
    /// blocks are invalid, or persistence fails.
    pub fn execute_suggest(
        &self,
        args: &SkillsSuggestArgs,
    ) -> Result<SkillsSuggestOutput, ToolError> {
        let config = self.live_config();
        if config.skills.agent_authoring != SkillAuthoringMode::Suggest {
            return Err(ToolError::PermissionDenied {
                tool: tool_name("skills.suggest"),
                reason: "skills.agent_authoring = off disables model skill suggestions".to_owned(),
            });
        }
        if args.blocks.is_empty() {
            return Err(ToolError::Validation {
                message: "skills.suggest requires at least one cited block range".to_owned(),
            });
        }
        let mut cited: BTreeSet<BlockId> = BTreeSet::new();
        for range in &args.blocks {
            let span = range.to.0.saturating_sub(range.from.0).saturating_add(1);
            if span > MAX_SUGGEST_BLOCKS {
                return Err(ToolError::Validation {
                    message: format!(
                        "skills.suggest block range {}..={} spans {span} blocks; at most {MAX_SUGGEST_BLOCKS} are allowed",
                        range.from, range.to
                    ),
                });
            }
            for id in range.from.0..=range.to.0 {
                cited.insert(BlockId::new(id));
            }
        }
        if cited.len() as u64 > MAX_SUGGEST_BLOCKS {
            return Err(ToolError::Validation {
                message: format!(
                    "skills.suggest cites {} blocks; at most {MAX_SUGGEST_BLOCKS} are allowed in total",
                    cited.len()
                ),
            });
        }
        let active = self.active_completed_blocks()?;
        let missing: Vec<BlockId> = cited
            .iter()
            .filter(|block| !active.contains(block))
            .copied()
            .collect();
        if !missing.is_empty() {
            let full = self.full_completed_blocks()?;
            for block in &missing {
                if !full.contains(block) {
                    return Err(ToolError::Validation {
                        message: format!(
                            "skills.suggest cited {block}, which is not a completed block in this session"
                        ),
                    });
                }
            }
        }
        let snapshot_seq = self.current_last_seq()?;
        let engine = SkillsEngine::new(self.xdg.clone());
        let collisions = engine
            .collision_check(&config, Some(&self.workspace), args.name.as_ref())
            .map_err(|error| map_skill_error("skills.suggest", &error))?;
        let collision_note = if collisions.is_empty() {
            None
        } else {
            let listed: Vec<String> = collisions
                .iter()
                .map(|entry| format!("`{}` ({})", entry.name, entry.scope))
                .collect();
            let skill_word = if listed.len() == 1 { "skill" } else { "skills" };
            Some(format!(
                "This name matches existing {skill_word} {}. Launching will replace or override it (with a backup in Trash).",
                listed.join(", ")
            ))
        };
        let mut description_text = args.description.to_string();
        self.redactor.redact_in_place(&mut description_text);
        let description =
            SkillDescription::try_new(description_text).map_err(|error| ToolError::Validation {
                message: format!("skills.suggest description is invalid after redaction: {error}"),
            })?;
        let collision_note = collision_note.map(|mut note| {
            self.redactor.redact_in_place(&mut note);
            note
        });
        let now = harutal_core::ids::MillisTimestamp::new(Timestamp::now());
        let id = SkillSuggestionId::new_v7(uuid::Timestamp::now(uuid::NoContext));
        let suggestion = PendingSkillSuggestion {
            id,
            source_session_id: self.session_id,
            snapshot_seq,
            name: args.name.clone(),
            description: description.clone(),
            blocks: args.blocks.clone(),
            created_at: now,
            updated_at: now,
            collision_note: collision_note.clone(),
        };
        let store = PendingSuggestionsStore::new(self.xdg.pending_skills_dir());
        store
            .save(&suggestion)
            .map_err(|error| map_skill_error("skills.suggest", &error))?;
        let event = SessionEvent::SkillSuggested {
            suggestion_id: id,
            source_session_id: self.session_id,
            snapshot_seq,
            name: args.name.clone(),
            description: description.clone(),
            blocks: args.blocks.clone(),
            collision_note: collision_note.clone(),
        };
        if let Err(error) = self.sink.append_batch(&[event]) {
            let _ignored = store.remove(id);
            return Err(error);
        }
        Ok(SkillsSuggestOutput {
            suggestion_id: id,
            name: args.name.clone(),
            description: description.clone(),
            blocks: args.blocks.clone(),
            snapshot_seq,
            collision_note,
        })
    }

    fn current_last_seq(&self) -> Result<Seq, ToolError> {
        let dir = SessionDir::for_session(&self.sessions_root, &self.session_id);
        let log = JsonlLog::for_session(&dir);
        let prefix = log.read_active_prefix().map_err(|error| ToolError::Io {
            message: format!("failed to read session log: {error}"),
        })?;
        Ok(prefix.last_seq().unwrap_or(Seq(0)))
    }

    fn active_completed_blocks(&self) -> Result<BTreeSet<BlockId>, ToolError> {
        let dir = SessionDir::for_session(&self.sessions_root, &self.session_id);
        let log = JsonlLog::for_session(&dir);
        let prefix = log.read_active_prefix().map_err(|error| ToolError::Io {
            message: format!("failed to read session log: {error}"),
        })?;
        Ok(block_ids(&expand_context_checkpoints(&prefix.events)))
    }

    fn full_completed_blocks(&self) -> Result<BTreeSet<BlockId>, ToolError> {
        let dir = SessionDir::for_session(&self.sessions_root, &self.session_id);
        let log = JsonlLog::for_session(&dir);
        let full = log
            .read_full_history_context_prefix()
            .map_err(|error| ToolError::Io {
                message: format!("failed to read session history: {error}"),
            })?;
        Ok(block_ids(&expand_context_checkpoints(&full.prefix.events)))
    }
}

fn block_ids(events: &[harutal_core::events::EventEnvelope]) -> BTreeSet<BlockId> {
    events
        .iter()
        .filter_map(|envelope| match &envelope.event {
            SessionEvent::BlockCompleted { block_id, .. } => Some(*block_id),
            _ => None,
        })
        .collect()
}

fn map_skill_error(tool: &str, error: &SkillError) -> ToolError {
    let message = error.to_string();
    match error {
        SkillError::NotFound { .. } | SkillError::SecretScanBlocked { .. } => {
            ToolError::Validation {
                message: format!("{tool}: {message}"),
            }
        }
        SkillError::Disabled { .. }
        | SkillError::ModelInvocationDisabled { .. }
        | SkillError::Locked { .. } => ToolError::PermissionDenied {
            tool: tool_name(tool),
            reason: message,
        },
        SkillError::TrustRequired { .. } => ToolError::PermissionDenied {
            tool: tool_name(tool),
            reason: format!("{message}; trust this workspace to load project skills"),
        },
        SkillError::Io { .. } | SkillError::Ledger { .. } | SkillError::Git { .. } => {
            ToolError::Io { message }
        }
        _ => ToolError::Validation { message },
    }
}

fn tool_name(name: &str) -> ToolName {
    #[expect(
        clippy::expect_used,
        reason = "canonical tool names are non-empty literals"
    )]
    ToolName::try_new(name.to_owned()).expect("canonical tool name literal is non-empty")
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

/// Returns the deterministic descriptors for `skills.load` and `skills.suggest`.
#[must_use]
pub fn descriptors() -> Vec<ToolDescriptor> {
    vec![
        ToolDescriptor {
            name: tool_name("skills.load"),
            display_name: "skills.load".to_owned(),
            description: "Load one enabled skill's validated SKILL.md content, metadata, and relative file list. Respects workspace trust, disabled status, and disable-model-invocation.".to_owned(),
            params: vec![param(
                "name",
                ValueType::Str,
                true,
                "Skill name from the session skill catalog (lowercase kebab-case).",
            )],
            returns: object(
                "SkillsLoadResult",
                vec![
                    field("summary", ValueType::Any, true, "Skill summary metadata."),
                    field("body", ValueType::Str, true, "Markdown body after frontmatter."),
                    field("files", list(ValueType::Str), true, "Relative bundle file paths."),
                    field("metadata", ValueType::Dict(Box::new(ValueType::Str)), true, "String metadata map."),
                ],
            ),
            annotations: ToolAnnotations {
                read_only: true,
                destructive: false,
                idempotent: true,
                open_world: false,
            },
            version: "1".to_owned(),
        },
        ToolDescriptor {
            name: tool_name("skills.suggest"),
            display_name: "skills.suggest".to_owned(),
            description: "Suggest a reusable skill for user approval by supplying only a name, brief description, and cited completed block ranges. Never writes a skill bundle or defers compaction.".to_owned(),
            params: vec![
                param(
                    "name",
                    ValueType::Str,
                    true,
                    "Proposed lowercase kebab-case skill name (1-64 chars).",
                ),
                param(
                    "description",
                    ValueType::Str,
                    true,
                    "Brief routing description of what the skill does and when to use it (1-1024 chars).",
                ),
                param(
                    "blocks",
                    list(object(
                        "BlockRange",
                        vec![
                            field("from", ValueType::Str, true, "Inclusive start block id, such as `block 0`."),
                            field("to", ValueType::Str, true, "Inclusive end block id, such as `block 3`."),
                        ],
                    )),
                    true,
                    "Inclusive completed block ranges that support the suggestion.",
                ),
            ],
            returns: object(
                "SkillsSuggestResult",
                vec![
                    field("suggestion_id", ValueType::Str, true, "Host-generated suggestion id."),
                    field("name", ValueType::Str, true, "Recorded skill name."),
                    field("description", ValueType::Str, true, "Recorded description."),
                    field("snapshot_seq", ValueType::Int, true, "Source-session sequence observed."),
                ],
            ),
            annotations: ToolAnnotations {
                read_only: false,
                destructive: false,
                idempotent: false,
                open_world: false,
            },
            version: "1".to_owned(),
        },
    ]
}

/// Builds a catalog view for host/test callers using the same engine defaults.
///
/// # Errors
///
/// Returns typed skill discovery errors when the roots cannot be scanned.
pub fn catalog_view(
    xdg: &XdgRoots,
    config: &ConfigV1,
    workspace: Option<&std::path::Path>,
) -> Result<SkillsCatalogView, SkillError> {
    SkillsEngine::new(xdg.clone()).catalog(config, workspace)
}

/// Formats a compact session-start skill catalog prompt for the model.
///
/// # Errors
///
/// Returns typed skill discovery errors when the roots cannot be scanned.
pub fn catalog_prompt(
    xdg: &XdgRoots,
    config: &ConfigV1,
    workspace: Option<&std::path::Path>,
) -> Result<String, SkillError> {
    SkillsEngine::new(xdg.clone()).catalog_prompt(config, workspace)
}

#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::sync::Mutex;

    use harutal_config::schema::ConfigV1;
    use harutal_config::xdg::XdgRoots;
    use harutal_core::events::{EventEnvelope, SessionEvent, SessionHeader};
    use harutal_core::ids::{BlockId, BlockRange, Seq, SessionId};
    use harutal_core::tools::SkillsSuggestArgs;
    use harutal_skills::WorkspaceTrustLedger;
    use harutal_store::fs::SessionDir;
    use harutal_store::jsonl::JsonlLog;
    use jiff::Timestamp;

    use super::*;
    use crate::tools::pipeline::EventSink;

    struct RecordingSink {
        events: Mutex<Vec<SessionEvent>>,
    }

    impl EventSink for RecordingSink {
        fn append_batch(&self, events: &[SessionEvent]) -> Result<Vec<Seq>, ToolError> {
            let mut stored = self.events.lock().unwrap();
            let mut seqs = Vec::new();
            for event in events {
                let seq = Seq(stored.len() as u64);
                stored.push(event.clone());
                seqs.push(seq);
            }
            Ok(seqs)
        }
    }

    fn fixture() -> (
        tempfile::TempDir,
        XdgRoots,
        std::path::PathBuf,
        SessionId,
        std::sync::Arc<RecordingSink>,
    ) {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let xdg = XdgRoots::from_paths(
            Some(root),
            Some(&root.join("config")),
            Some(&root.join("data")),
            Some(&root.join("state")),
            Some(&root.join("cache")),
        )
        .unwrap();
        let workspace = root.join("workspace");
        std::fs::create_dir_all(&workspace).unwrap();
        WorkspaceTrustLedger::new(xdg.trusted_workspaces_path())
            .set_trust(&workspace, true)
            .unwrap();
        let session_id = SessionId::new_v7(uuid::Timestamp::now(uuid::NoContext));
        let dir = SessionDir::for_session(&xdg.sessions_dir(), &session_id);
        dir.ensure_layout().unwrap();
        let log = JsonlLog::for_session(&dir);
        let header = SessionHeader::new(
            session_id,
            Timestamp::now(),
            workspace.clone(),
            "test".to_owned(),
        );
        log.create(&header).unwrap();
        let envelope = EventEnvelope::new(
            Seq(0),
            Timestamp::now(),
            SessionEvent::BlockCompleted {
                block_id: BlockId(0),
                first_seq: Seq(0),
                last_seq: Seq(0),
                chars: 5,
                tool_results: 0,
                tools: std::collections::BTreeMap::new(),
                preview: "hello".to_owned(),
            },
        );
        log.append_batch(&[envelope]).unwrap();
        let sink = std::sync::Arc::new(RecordingSink {
            events: Mutex::new(Vec::new()),
        });
        (tmp, xdg, workspace, session_id, sink)
    }

    fn write_skill(workspace: &Path, name: &str, frontmatter_extra: &str, body: &str) {
        let dir = workspace.join(".agents").join("skills").join(name);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("SKILL.md"),
            format!(
                "---\nname: {name}\ndescription: Test skill.{frontmatter_extra}\n---\n\n{body}\n"
            ),
        )
        .unwrap();
    }

    fn make_tools(
        xdg: &XdgRoots,
        workspace: &Path,
        session_id: SessionId,
        sink: std::sync::Arc<RecordingSink>,
        config: ConfigV1,
    ) -> SkillsTools {
        SkillsTools::new(
            xdg.clone(),
            workspace.to_path_buf(),
            config,
            xdg.sessions_dir(),
            session_id,
            sink,
            SecretRedactor::empty(),
        )
    }

    #[test]
    fn load_respects_trust_disabled_and_model_invocation() {
        let (_tmp, xdg, workspace, session_id, sink) = fixture();
        write_skill(&workspace, "demo-skill", "", "Use when testing.");
        write_skill(
            &workspace,
            "hidden-skill",
            "\ndisable-model-invocation: true",
            "Use only when invoked by user.",
        );
        let tools = make_tools(&xdg, &workspace, session_id, sink, ConfigV1::default());
        let loaded = tools
            .execute_load(&SkillsLoadArgs {
                name: harutal_core::skills::SkillName::try_new("demo-skill".to_owned()).unwrap(),
            })
            .unwrap();
        assert_eq!(loaded.detail.summary.name.as_ref(), "demo-skill");
        assert!(loaded.detail.body.contains("Use when testing."));
        assert!(loaded.detail.files.contains(&"SKILL.md".to_owned()));

        let hidden = tools.execute_load(&SkillsLoadArgs {
            name: harutal_core::skills::SkillName::try_new("hidden-skill".to_owned()).unwrap(),
        });
        assert!(matches!(hidden, Err(ToolError::PermissionDenied { .. })));

        let missing = tools.execute_load(&SkillsLoadArgs {
            name: harutal_core::skills::SkillName::try_new("missing".to_owned()).unwrap(),
        });
        assert!(matches!(missing, Err(ToolError::Validation { .. })));
    }

    #[test]
    fn suggest_validates_blocks_persists_and_honors_authoring_mode() {
        let (_tmp, xdg, workspace, session_id, sink) = fixture();
        write_skill(&workspace, "demo-skill", "", "Use when testing.");
        let mut config = ConfigV1::default();
        let tools = make_tools(
            &xdg,
            &workspace,
            session_id,
            Arc::clone(&sink),
            config.clone(),
        );
        let name = harutal_core::skills::SkillName::try_new("demo-skill".to_owned()).unwrap();
        let args = SkillsSuggestArgs {
            name: name.clone(),
            description: SkillDescription::try_new("Reusable demo workflow.".to_owned()).unwrap(),
            blocks: vec![BlockRange::new(BlockId(0), BlockId(0)).unwrap()],
        };
        let out = tools.execute_suggest(&args).unwrap();
        assert_eq!(out.name, name);
        assert_eq!(out.blocks, args.blocks);
        let stored = PendingSuggestionsStore::new(xdg.pending_skills_dir())
            .get(out.suggestion_id)
            .unwrap();
        assert_eq!(stored.name, name);
        assert!(
            sink.events
                .lock()
                .unwrap()
                .iter()
                .any(|event| matches!(event, SessionEvent::SkillSuggested { .. }))
        );

        let bad = tools.execute_suggest(&SkillsSuggestArgs {
            name: name.clone(),
            description: SkillDescription::try_new("Reusable demo workflow.".to_owned()).unwrap(),
            blocks: vec![BlockRange::new(BlockId(5), BlockId(5)).unwrap()],
        });
        assert!(matches!(bad, Err(ToolError::Validation { .. })));

        config.skills.agent_authoring = SkillAuthoringMode::Off;
        let off = make_tools(&xdg, &workspace, session_id, sink, config);
        let denied = off.execute_suggest(&args);
        assert!(matches!(denied, Err(ToolError::PermissionDenied { .. })));
    }
}
