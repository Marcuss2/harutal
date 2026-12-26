//! Stable system prompt assembly and pinned `AGENTS.md` snapshot management.
//!
//! The rendered system prompt is a deterministic function of the harness instructions, the
//! configured agent `system_prompt`, and the generated Python SDK for the active tools. The
//! `AGENTS.md` chain is pinned at session start and only re-read after an explicit committed
//! head replacement, so refreshing it never changes `prompt_sha256`.

use std::path::Path;

use harutal_config::{AgentsMdLoader, ConfigError, ConfigV1, InstructionsSnapshotData, XdgRoots};
use harutal_core::content::OriginIdentity;
use harutal_core::error::{DiagnosticWarning, SessionDiagnostic};
use harutal_core::events::SessionEvent;
use harutal_core::ids::Sha256Digest;
use harutal_core::tools::ToolDescriptor;
use harutal_runtime::generate_sdk;

use crate::protocol::AgentError;

/// Heading that opens the generated Python SDK section.
const SDK_SECTION_HEADER: &str = "## Generated Python SDK and runtime notes";

/// Fixed Harutal harness instructions placed before the configured agent prompt.
const HARNESS_INSTRUCTIONS: &str = r#"# Harutal harness instructions

You are a coding agent running inside Harutal, a single-agent Linux desktop harness. You work in one workspace directory and act through one top-level tool only: `run_code`.

## Code mode and `run_code`

- Your only native tool is `run_code`. It executes Python 3 in a persistent Monty worker for this session.
- Host tools are never separate native function schemas. Call them from Python through the generated `tools` namespace defined below.
- Variables, functions, and imports you define persist across `run_code` calls until a runtime reset notice (`<harutal-runtime>...</harutal-runtime>`) appears. After a reset, re-read files or recreate state before continuing; files and session history remain.
- A failed host tool call raises a catchable Python `Exception` whose message starts with `TOOL_ERROR` followed by compact JSON (`code`, `message`, optional `details`). Catch it with `except Exception as err:` and call `tools.parse_tool_error(str(err))` (synchronous, no `await`) for the parsed `{"code","message","details"}` dict, or `None` when the message is not an envelope. Exceeding the tool-call budget raises uncatchable `TOOL_CALL_LIMIT` and terminates the program.
- Prefer the dedicated filesystem and shell tools over ad-hoc workarounds. Read a file before editing it and inspect command results before assuming success.
- Return a final assistant text answer when the task is done; do not call `run_code` on the final answer step.

## Blocks, footers, and compaction

- Every completed step is a block with a stable 0-based id written `block 0`, `block 1`, `block 2`, ... (`b0` is still accepted as an alias in tool arguments).
- The final outer `run_code` result of a block carries a frozen footer `[block N]` naming its block id. Footers never change while the block remains visible and disappear when the block is compacted. Final-text blocks have no inline footer; their ids appear in `context.stats` and reminders.
- Compact earlier context yourself with `tools.context.compact(...)`: select inclusive block ranges (`from`/`to` in block-number order) and/or `drop_images_before`. Each range can set `drop_tool_results` and/or `remove_block` with an inline `summary`. Non-overlapping ranges may leave gaps; unknown or uncompleted endpoints, overlapping ranges, partial overlap with a live summary, and no-op batches are rejected without changing anything.
- A `remove_block` summary replaces the selected span. A live summary is rendered as `<compacted-summary>...</compacted-summary>` followed by a host-owned immutable tag `[summary block 0–39]` naming the original block range it covers (`[summary block 14]` for a single-block summary). Live summaries are selectable units by their full `block_range`; a new summary that covers old summaries merges them and records the continuous union of covered original blocks.
- A summary must be at most 128,000 characters and strictly smaller in exact Unicode characters than everything it removes. It must preserve user instructions, corrections, decisions, paths, commands, errors, identifiers, numbers, and material runtime-reset facts, and name the block ids that still hold content you may need to recall later (`block 14: …`) — `tools.context.recall(block_id=...)` returns the original text of any block, compacted or not.
- `tools.context.stats(...)` returns exact provider-reported token counts and exact current character counts; `tools.context.recall(block_id=...)` reads the original content of any block, including compacted or dropped blocks, with `offset`/`limit` paging.
- Protected content can never be compacted: the system prompt, the in-flight step, and the current user message. A summary span may not cross a protected message; issue separate non-overlapping ranges on each side instead.
- Head absorption: if and only if a `remove_block` range selects the first compactable unit (`from == "block 0"`, whether live block `block 0` or a leading summary starting at `block 0`), the host also folds the leading non-active user messages and runtime resets before it into the same summary. A range with `from != "block 0"` never absorbs an unselected leading summary or earlier content. `drop_tool_results`-only ranges never absorb the head.
- `drop_tool_results` replaces each selected block's outer result with a placeholder naming the block id, call id, and original seq; `tools.context.recall` still returns the original content.
- The host pins `AGENTS.md` instructions as a leading `<project-instructions>...</project-instructions>` context block. They stay pinned while you work and are re-read only after a committed compaction replaces the first compactable unit, so editing `AGENTS.md` on disk does not change the current request."#;

/// Runtime notes placed directly above the generated Python SDK source.
const SDK_RUNTIME_NOTES: &str = r#"The generated module below is the complete Python SDK for the active host tools. Bindings are async keyword-only functions that return typed dictionaries; call them through the `tools` namespace exactly as declared.

## Runtime environment

- Python 3 subset in a sandboxed worker: no `open()`, no `subprocess`, no network, no `os.environ`; the working directory is `/`. Read and write files with `tools.fs.*` and run commands with `tools.shell.exec`.
- Importable standard-library modules: `annotationlib`, `asyncio`, `base64`, `binascii`, `bisect`, `collections`, `copy`, `csv`, `dataclasses`, `datetime`, `decimal`, `fnmatch`, `functools`, `hashlib`, `itertools`, `json`, `math`, `os` (path helpers only), `os.path`, `pathlib`, `random`, `re`, `statistics`, `sys`, `time`, `tomllib`, `typing`, `unicodedata`. Any other import raises `ModuleNotFoundError`.
- Limits: at most 2048 host tool calls per program (exceeding that raises uncatchable `TOOL_CALL_LIMIT` and ends the program), a default program timeout of 300 s, and a bounded log/result buffer."#;

/// Advisory coding `SelfCompact` rubric placed after the generated Python SDK.
const SELF_COMPACT_RUBRIC: &str = r#"## Coding SelfCompact rubric

The rubric is advisory: mechanical thresholds still protect the context window, and it never overrides user instructions, protected-content rules, or preservation of user corrections and instructions in summaries.

- **Compress (green light):** (C1) a subtask, exploration, or bug fix reached a closed unit; (C2) bulky tool outputs or dead ends reduce cleanly to exact facts — paths, symbols, commands, decisions, errors fixed; (C3) the freed characters clearly exceed the characters that stay live, because a compaction resets the provider prompt cache and the next request re-reads the retained prefix once uncached — roughly 100k–200k freed characters is a worthwhile batch.
- **Suppress (red light):** (N1) mid-edit or mid-debug when recent exact lines, diffs, or stack traces are actively needed; (N2) stuck or looping — diagnose first and never summarize away an undiagnosed failure.
- **How to compact:** compact the oldest blocks whose bulk you have already distilled into facts (large `fs.read`/`context.stats`/search outputs, dead ends) and keep the newest blocks live; in the summary keep a **recall map** naming the block ids that still hold something you may need (for example `block 14: full read of docs/design/gui.md`), because `tools.context.recall(block_id=...)` returns the original text of any block, compacted or not."#;

/// Renders the stable system prompt in its fixed section order.
fn render_system_prompt(agent_system_prompt: &str, sdk_source: &str) -> String {
    let mut sections: Vec<String> = vec![HARNESS_INSTRUCTIONS.to_owned()];
    let agent_prompt = agent_system_prompt.trim();
    if !agent_prompt.is_empty() {
        sections.push(agent_prompt.to_owned());
    }
    sections.push(format!(
        "{SDK_SECTION_HEADER}\n\n{SDK_RUNTIME_NOTES}\n\n{}",
        sdk_source.trim_end()
    ));
    sections.push(SELF_COMPACT_RUBRIC.to_owned());
    sections.join("\n\n")
}

/// Stable system prompt, origin identity, and pinned `AGENTS.md` snapshot state for one session.
#[derive(Debug, Clone)]
pub struct PromptManager {
    system_prompt: String,
    prompt_sha256: Sha256Digest,
    sdk_sha256: Sha256Digest,
    origin: OriginIdentity,
    loader: AgentsMdLoader,
    pinned_sha256: Sha256Digest,
    initial_instructions: Option<InstructionsSnapshotData>,
    pending_warnings: Vec<DiagnosticWarning>,
}

impl PromptManager {
    /// Builds the stable system prompt, origin identity, and pinned instruction chain.
    ///
    /// The `AGENTS.md` chain is loaded once through the credentials-protected
    /// [`AgentsMdLoader::from_xdg`] and stays pinned until
    /// [`Self::refresh_instructions_if_changed`] observes a change.
    ///
    /// # Errors
    ///
    /// Returns [`AgentError::Config`] when the configured agent provider is missing from
    /// `config.providers`.
    pub fn new(
        xdg: &XdgRoots,
        workspace: &Path,
        config: &ConfigV1,
        descriptors: &[ToolDescriptor],
    ) -> Result<Self, AgentError> {
        let provider = config
            .providers
            .get(&config.agent.provider)
            .ok_or_else(|| {
                ConfigError::validation(
                    format!("providers.{}", config.agent.provider.as_ref()),
                    format!(
                        "provider `{}` is not configured",
                        config.agent.provider.as_ref()
                    ),
                )
            })?;
        let sdk = generate_sdk(descriptors);
        let system_prompt = render_system_prompt(&config.agent.system_prompt, &sdk.source);
        let prompt_sha256 = Sha256Digest::from_bytes(system_prompt.as_bytes());
        let sdk_sha256 = sdk.sha256;
        let origin = OriginIdentity {
            provider: config.agent.provider.clone(),
            base_url: provider.base_url.clone(),
            model: config.agent.model.clone(),
            api: provider.api,
            prompt_sha256,
            sdk_sha256,
        };
        let loader = AgentsMdLoader::from_xdg(xdg, workspace, workspace);
        let loaded = loader.load();
        let pinned_sha256 = loaded.snapshot.sha256;
        let pending_warnings = loaded.warnings;
        let initial_instructions = (!loaded.snapshot.is_empty()).then_some(loaded.snapshot);
        Ok(Self {
            system_prompt,
            prompt_sha256,
            sdk_sha256,
            origin,
            loader,
            pinned_sha256,
            initial_instructions,
            pending_warnings,
        })
    }

    /// Rebuilds the prompt, SDK, and origin for updated settings while keeping the
    /// session's original pinned instruction state.
    ///
    /// `UpdateSettings` may change the provider, model, agent prompt, or tool set, so
    /// the stable prompt and origin are rebuilt through [`Self::new`]. The previously
    /// pinned `AGENTS.md` digest and initial snapshot are then restored, so a later
    /// committed head replacement still compares against the pin from session start
    /// and does not forget a change that happened before the settings update.
    ///
    /// The rebuilt manager carries the warnings produced by the fresh loader load in its
    /// pending queue, while the preserved initial snapshot is emitted only once.
    ///
    /// # Errors
    ///
    /// Returns [`AgentError::Config`] when the configured agent provider is missing from
    /// `config.providers`; the previous state is left untouched.
    pub fn rebuild_with_pinned_state(
        &self,
        xdg: &XdgRoots,
        workspace: &Path,
        config: &ConfigV1,
        descriptors: &[ToolDescriptor],
    ) -> Result<Self, AgentError> {
        let mut rebuilt = Self::new(xdg, workspace, config, descriptors)?;
        rebuilt.pinned_sha256 = self.pinned_sha256;
        rebuilt.initial_instructions = self.initial_instructions.clone();
        Ok(rebuilt)
    }

    /// Returns the initial session events: `system/message`, the pinned
    /// `instructions/snapshot` when the loaded chain is non-empty, and typed diagnostic
    /// warnings produced while loading the instruction chain.
    ///
    /// Pending warnings are drained into the returned events, so later refreshes only
    /// deliver warnings from newly loaded instruction files.
    #[must_use]
    pub fn initial_events(&mut self) -> Vec<SessionEvent> {
        let mut events = vec![SessionEvent::SystemMessage {
            text: self.system_prompt.clone(),
            sha256: self.prompt_sha256,
        }];
        if let Some(instructions) = &self.initial_instructions {
            events.push(instructions.to_snapshot_event());
        }
        events.extend(
            self.take_pending_warnings()
                .into_iter()
                .map(|warning| SessionEvent::Diagnostic(SessionDiagnostic::Warning(warning))),
        );
        events
    }

    /// Borrows the origin identity bound to the stable prompt and SDK digests.
    #[must_use]
    pub fn origin(&self) -> &OriginIdentity {
        &self.origin
    }

    /// Returns the rendered system prompt text.
    #[must_use]
    pub fn system_prompt(&self) -> &str {
        &self.system_prompt
    }

    /// Returns the SHA-256 digest of the rendered system prompt.
    #[must_use]
    pub fn prompt_sha256(&self) -> Sha256Digest {
        self.prompt_sha256
    }

    /// Returns the SHA-256 digest of the generated Python SDK.
    #[must_use]
    pub fn sdk_sha256(&self) -> Sha256Digest {
        self.sdk_sha256
    }

    /// Re-reads the `AGENTS.md` chain and returns a new `instructions/snapshot` when it changed.
    ///
    /// Call this only after a committed compaction replaces the first compactable unit. The
    /// system prompt and its digest never change. When every instruction file was deleted, the
    /// returned snapshot has empty `files` and `text`, which projection treats as no pinned
    /// instructions.
    ///
    /// Warnings from every load are accumulated in the pending queue even when the snapshot is
    /// unchanged and this method returns `Ok(None)`, so a newly added invalid or truncated
    /// instruction file is still reported. Identical warnings are queued only once.
    ///
    /// # Errors
    ///
    /// Reserved by the shared actor API; instruction loading reports invalid or unreadable files
    /// as typed warnings instead of failing.
    pub fn refresh_instructions_if_changed(&mut self) -> Result<Option<SessionEvent>, AgentError> {
        let loaded = self.loader.load();
        for warning in loaded.warnings {
            if !self.pending_warnings.contains(&warning) {
                self.pending_warnings.push(warning);
            }
        }
        if loaded.snapshot.sha256 == self.pinned_sha256 {
            return Ok(None);
        }
        self.pinned_sha256 = loaded.snapshot.sha256;
        Ok(Some(loaded.snapshot.into_snapshot_event()))
    }

    /// Drains and returns the typed warnings accumulated since the last delivery.
    ///
    /// Callers append each returned warning as a `diagnostic/warning` session event. The
    /// initial load warnings are delivered by [`Self::initial_events`]; refresh warnings are
    /// delivered after a committed head-replacing compaction.
    #[must_use]
    pub fn take_pending_warnings(&mut self) -> Vec<DiagnosticWarning> {
        std::mem::take(&mut self.pending_warnings)
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::fs;
    use std::path::PathBuf;

    use harutal_config::credentials::CredentialRef;
    use harutal_config::schema::{ModelConfig, ProviderConfig, ResponseState};
    use harutal_core::ids::{ApiProtocol, BaseUrl, ModelId, ProviderId, ToolName};
    use harutal_core::tools::{FieldSpec, ParamSpec, ToolAnnotations, ValueType};

    use super::*;

    const AGENT_SENTINEL: &str = "CUSTOM AGENT PROMPT SENTINEL";
    const HARNESS_HEADER: &str = "# Harutal harness instructions";
    const SDK_MARKER: &str = "# Generated by Harutal. Do not edit.";
    const RUBRIC_HEADER: &str = "## Coding SelfCompact rubric";

    struct Fixture {
        _temp: tempfile::TempDir,
        xdg: XdgRoots,
        workspace: PathBuf,
    }

    impl Fixture {
        fn new() -> Self {
            let temp = tempfile::tempdir().unwrap();
            let root = temp.path().canonicalize().unwrap();
            let workspace = root.join("workspace");
            fs::create_dir_all(&workspace).unwrap();
            let xdg = XdgRoots::for_home(&root).unwrap();
            Self {
                _temp: temp,
                xdg,
                workspace,
            }
        }

        fn write_project_agents(&self, content: &str) -> PathBuf {
            let path = self.workspace.join("AGENTS.md");
            fs::write(&path, content).unwrap();
            path
        }

        fn write_global_agents(&self, content: &str) -> PathBuf {
            let path = self.xdg.user_agents_md();
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(&path, content).unwrap();
            path
        }

        fn manager(&self, config: &ConfigV1, descriptors: &[ToolDescriptor]) -> PromptManager {
            PromptManager::new(&self.xdg, &self.workspace, config, descriptors).unwrap()
        }
    }

    fn test_config(system_prompt: &str) -> ConfigV1 {
        let provider_id = ProviderId::try_new("mock").unwrap();
        let model_id = ModelId::try_new("mock-model").unwrap();
        let provider = ProviderConfig {
            display_name: "Offline Mock".to_owned(),
            base_url: BaseUrl::parse("https://example.test/v1/").unwrap(),
            api: ApiProtocol::Responses,
            response_state: ResponseState::Stateless,
            credential: CredentialRef::parse("credential:offline").unwrap(),
            timeout_ms: 5_000,
            max_retries: 0,
            prompt_cache_key: false,
            models: BTreeMap::from([(model_id.clone(), ModelConfig::default())]),
        };
        let mut config = ConfigV1::default();
        config.agent.provider = provider_id.clone();
        config.agent.model = model_id;
        config.agent.system_prompt = system_prompt.to_owned();
        config.providers.insert(provider_id, provider);
        config
    }

    fn test_descriptors() -> Vec<ToolDescriptor> {
        vec![ToolDescriptor {
            name: ToolName::try_new("fs.read").unwrap(),
            display_name: "fs.read".to_owned(),
            description: "Read a UTF-8 text file.".to_owned(),
            params: vec![ParamSpec {
                name: "path".to_owned(),
                ty: ValueType::Str,
                required: true,
                description: "Path to read.".to_owned(),
            }],
            returns: ValueType::Object {
                name: "FsReadResult".to_owned(),
                fields: vec![FieldSpec {
                    name: "content".to_owned(),
                    ty: ValueType::Str,
                    required: true,
                    description: "File content.".to_owned(),
                }],
            },
            annotations: ToolAnnotations::default(),
            version: "1".to_owned(),
        }]
    }

    #[test]
    fn prompt_sections_follow_fixed_order() {
        let fixture = Fixture::new();
        let config = test_config(AGENT_SENTINEL);
        let descriptors = test_descriptors();
        let manager = fixture.manager(&config, &descriptors);
        let prompt = manager.system_prompt();

        let harness = prompt.find(HARNESS_HEADER).unwrap();
        let agent = prompt.find(AGENT_SENTINEL).unwrap();
        let sdk = prompt.find(SDK_MARKER).unwrap();
        let rubric = prompt.find(RUBRIC_HEADER).unwrap();
        assert!(
            harness < agent,
            "harness instructions must precede the agent prompt"
        );
        assert!(agent < sdk, "agent prompt must precede the generated SDK");
        assert!(
            sdk < rubric,
            "generated SDK must precede the SelfCompact rubric"
        );
        assert!(prompt.contains(generate_sdk(&descriptors).source.trim_end()));

        for needle in [
            "run_code",
            "ModuleNotFoundError",
            "tools.parse_tool_error",
            "Importable standard-library modules",
            "no `open()`",
            "at most 2048 host tool calls",
            "## Code mode",
            "[block N]",
            "<compacted-summary>",
            "[summary block 0–39]",
            "from == \"block 0\"",
            "Protected content",
            "(C1)",
            "(C2)",
            "(C3)",
            "(N1)",
            "(N2)",
        ] {
            assert!(
                prompt.contains(needle),
                "prompt missing required rule: {needle}"
            );
        }
    }

    #[test]
    fn digests_and_origin_are_deterministic() {
        let fixture = Fixture::new();
        let config = test_config(AGENT_SENTINEL);
        let descriptors = test_descriptors();
        let first = fixture.manager(&config, &descriptors);
        let second = fixture.manager(&config, &descriptors);

        assert_eq!(first.system_prompt(), second.system_prompt());
        assert_eq!(first.prompt_sha256(), second.prompt_sha256());
        assert_eq!(first.sdk_sha256(), second.sdk_sha256());
        assert_eq!(first.origin(), second.origin());
        assert_eq!(
            first.prompt_sha256(),
            Sha256Digest::from_bytes(first.system_prompt().as_bytes())
        );
        assert_eq!(first.sdk_sha256(), generate_sdk(&descriptors).sha256);

        let origin = first.origin();
        assert_eq!(origin.provider.as_ref(), "mock");
        assert_eq!(origin.model.as_ref(), "mock-model");
        assert_eq!(origin.base_url.as_str(), "https://example.test/v1");
        assert_eq!(origin.api, ApiProtocol::Responses);
        assert_eq!(origin.prompt_sha256, first.prompt_sha256());
        assert_eq!(origin.sdk_sha256, first.sdk_sha256());

        let other_prompt = fixture.manager(&test_config("Another prompt"), &descriptors);
        assert_ne!(first.prompt_sha256(), other_prompt.prompt_sha256());
        assert_eq!(first.sdk_sha256(), other_prompt.sdk_sha256());

        let empty_sdk = fixture.manager(&config, &[]);
        assert_ne!(first.sdk_sha256(), empty_sdk.sdk_sha256());
        assert_ne!(first.prompt_sha256(), empty_sdk.prompt_sha256());
    }

    #[test]
    fn instructions_pin_at_start_and_refresh_only_on_change() {
        let fixture = Fixture::new();
        let config = test_config(AGENT_SENTINEL);
        let descriptors = test_descriptors();
        let global_path = fixture.write_global_agents("GLOBAL RULES\n");
        let project_path = fixture.write_project_agents("PROJECT RULES v1\n");

        let mut manager = fixture.manager(&config, &descriptors);
        let original_prompt_sha = manager.prompt_sha256();
        let original_origin = manager.origin().clone();

        let events = manager.initial_events();
        assert_eq!(events.len(), 2, "system message plus pinned snapshot");
        match &events[0] {
            SessionEvent::SystemMessage { text, sha256 } => {
                assert_eq!(text, manager.system_prompt());
                assert_eq!(*sha256, original_prompt_sha);
            }
            other => panic!("expected system/message, got {other:?}"),
        }
        let pinned = match &events[1] {
            SessionEvent::InstructionsSnapshot {
                sha256,
                files,
                text,
            } => {
                assert_eq!(*files, vec![global_path.clone(), project_path.clone()]);
                assert!(text.contains("GLOBAL RULES"));
                assert!(text.contains("PROJECT RULES v1"));
                assert!(
                    text.find("GLOBAL RULES").unwrap() < text.find("PROJECT RULES v1").unwrap()
                );
                assert_eq!(*sha256, Sha256Digest::from_bytes(text.as_bytes()));
                (*sha256, text.clone())
            }
            other => panic!("expected instructions/snapshot, got {other:?}"),
        };

        fixture.write_project_agents("PROJECT RULES v2\n");
        assert_eq!(manager.prompt_sha256(), original_prompt_sha);
        assert_eq!(manager.origin(), &original_origin);
        let still_pinned = manager.initial_events();
        match &still_pinned[1] {
            SessionEvent::InstructionsSnapshot { sha256, text, .. } => {
                assert_eq!(*sha256, pinned.0);
                assert_eq!(*text, pinned.1);
            }
            other => panic!("expected pinned instructions/snapshot, got {other:?}"),
        }

        let refreshed = manager.refresh_instructions_if_changed().unwrap().unwrap();
        match &refreshed {
            SessionEvent::InstructionsSnapshot {
                sha256,
                files,
                text,
            } => {
                assert_ne!(*sha256, pinned.0);
                assert!(text.contains("PROJECT RULES v2"));
                assert!(!text.contains("PROJECT RULES v1"));
                assert_eq!(*files, vec![global_path.clone(), project_path.clone()]);
                assert_eq!(*sha256, Sha256Digest::from_bytes(text.as_bytes()));
            }
            other => panic!("expected refreshed instructions/snapshot, got {other:?}"),
        }
        assert_eq!(manager.prompt_sha256(), original_prompt_sha);
        assert_eq!(manager.origin(), &original_origin);
        assert!(manager.refresh_instructions_if_changed().unwrap().is_none());

        fs::remove_file(&global_path).unwrap();
        fs::remove_file(&project_path).unwrap();
        let deleted = manager.refresh_instructions_if_changed().unwrap().unwrap();
        match &deleted {
            SessionEvent::InstructionsSnapshot {
                sha256,
                files,
                text,
            } => {
                assert!(files.is_empty());
                assert!(text.is_empty());
                assert_eq!(*sha256, Sha256Digest::from_bytes(b""));
            }
            other => panic!("expected empty instructions/snapshot, got {other:?}"),
        }
        assert_eq!(manager.prompt_sha256(), original_prompt_sha);
        assert_eq!(manager.origin(), &original_origin);
        assert!(manager.refresh_instructions_if_changed().unwrap().is_none());
    }

    #[test]
    fn no_instructions_emit_only_system_message() {
        let fixture = Fixture::new();
        let config = test_config(AGENT_SENTINEL);
        let mut manager = fixture.manager(&config, &test_descriptors());

        let events = manager.initial_events();
        assert_eq!(events.len(), 1);
        assert!(matches!(events[0], SessionEvent::SystemMessage { .. }));
        assert!(manager.refresh_instructions_if_changed().unwrap().is_none());

        fixture.write_project_agents("LATE RULES\n");
        let refreshed = manager.refresh_instructions_if_changed().unwrap().unwrap();
        match refreshed {
            SessionEvent::InstructionsSnapshot { files, text, .. } => {
                assert_eq!(files, vec![fixture.workspace.join("AGENTS.md")]);
                assert!(text.contains("LATE RULES"));
            }
            other => panic!("expected instructions/snapshot, got {other:?}"),
        }
    }

    #[test]
    fn missing_provider_is_a_config_error() {
        let fixture = Fixture::new();
        let config = ConfigV1::default();
        let error = PromptManager::new(&fixture.xdg, &fixture.workspace, &config, &[]).unwrap_err();
        assert!(matches!(error, AgentError::Config(_)));
    }

    #[test]
    fn rebuild_keeps_pinned_instructions_and_new_prompt() {
        let fixture = Fixture::new();
        let descriptors = test_descriptors();
        let project_path = fixture.write_project_agents("PROJECT RULES v1\n");
        let mut manager = fixture.manager(&test_config(AGENT_SENTINEL), &descriptors);
        let old_prompt_sha = manager.prompt_sha256();
        let old_pinned = match &manager.initial_events()[1] {
            SessionEvent::InstructionsSnapshot { sha256, text, .. } => (*sha256, text.clone()),
            other => panic!("expected instructions/snapshot, got {other:?}"),
        };

        // UpdateSettings changes the configured agent prompt, so prompt and origin change.
        let mut rebuilt = manager
            .rebuild_with_pinned_state(
                &fixture.xdg,
                &fixture.workspace,
                &test_config("UPDATED AGENT PROMPT SENTINEL"),
                &descriptors,
            )
            .unwrap();
        let new_prompt_sha = rebuilt.prompt_sha256();
        let new_origin = rebuilt.origin().clone();
        assert_ne!(new_prompt_sha, old_prompt_sha);
        assert!(
            rebuilt
                .system_prompt()
                .contains("UPDATED AGENT PROMPT SENTINEL")
        );
        assert_eq!(new_origin.prompt_sha256, new_prompt_sha);
        assert_eq!(new_origin.sdk_sha256, rebuilt.sdk_sha256());

        // The pin and initial snapshot from session start are preserved, not reloaded.
        let events = rebuilt.initial_events();
        assert_eq!(events.len(), 2);
        match &events[1] {
            SessionEvent::InstructionsSnapshot { sha256, text, .. } => {
                assert_eq!(*sha256, old_pinned.0);
                assert_eq!(*text, old_pinned.1);
                assert!(text.contains("PROJECT RULES v1"));
            }
            other => panic!("expected pinned instructions/snapshot, got {other:?}"),
        }
        assert!(rebuilt.refresh_instructions_if_changed().unwrap().is_none());

        // Editing AGENTS after the rebuild is still observed by one refresh, and the
        // rebuilt prompt digest never changes.
        fixture.write_project_agents("PROJECT RULES v2\n");
        let refreshed = rebuilt
            .refresh_instructions_if_changed()
            .unwrap()
            .expect("v2 snapshot after rebuild");
        match &refreshed {
            SessionEvent::InstructionsSnapshot {
                sha256,
                files,
                text,
            } => {
                assert_ne!(*sha256, old_pinned.0);
                assert!(text.contains("PROJECT RULES v2"));
                assert!(!text.contains("PROJECT RULES v1"));
                assert_eq!(*files, vec![project_path]);
            }
            other => panic!("expected refreshed instructions/snapshot, got {other:?}"),
        }
        assert!(rebuilt.refresh_instructions_if_changed().unwrap().is_none());
        assert_eq!(rebuilt.prompt_sha256(), new_prompt_sha);
        assert_eq!(rebuilt.origin(), &new_origin);

        // A rebuild with an invalid config fails without mutating anything.
        let error = rebuilt
            .rebuild_with_pinned_state(
                &fixture.xdg,
                &fixture.workspace,
                &ConfigV1::default(),
                &descriptors,
            )
            .unwrap_err();
        assert!(matches!(error, AgentError::Config(_)));
    }

    #[test]
    fn truncated_agents_md_emits_typed_diagnostic_warning() {
        let fixture = Fixture::new();
        let content = "line\n".repeat(20_000);
        assert_eq!(content.len(), 100_000);
        let project_path = fixture.write_project_agents(&content);
        let mut manager = fixture.manager(&test_config(AGENT_SENTINEL), &test_descriptors());

        let events = manager.initial_events();
        assert_eq!(events.len(), 3, "system, snapshot, and warning");
        assert!(matches!(events[0], SessionEvent::SystemMessage { .. }));
        assert!(matches!(
            events[1],
            SessionEvent::InstructionsSnapshot { .. }
        ));
        match &events[2] {
            SessionEvent::Diagnostic(SessionDiagnostic::Warning(
                DiagnosticWarning::AgentsMdTruncated {
                    file,
                    kept_bytes,
                    original_bytes,
                },
            )) => {
                assert_eq!(*file, project_path);
                assert_eq!(*original_bytes, 100_000);
                assert!(*kept_bytes > 0 && *kept_bytes < 100_000);
            }
            other => panic!("expected truncated warning, got {other:?}"),
        }
        assert!(
            manager.take_pending_warnings().is_empty(),
            "initial warnings are drained into initial_events"
        );
    }

    #[test]
    fn invalid_utf8_agents_md_emits_typed_diagnostic_warning() {
        let fixture = Fixture::new();
        let project_path = fixture.workspace.join("AGENTS.md");
        fs::write(&project_path, [0xff, 0xfe, b'\n']).unwrap();
        let mut manager = fixture.manager(&test_config(AGENT_SENTINEL), &test_descriptors());

        let events = manager.initial_events();
        assert_eq!(events.len(), 2, "system message plus warning, no snapshot");
        assert!(matches!(events[0], SessionEvent::SystemMessage { .. }));
        match &events[1] {
            SessionEvent::Diagnostic(SessionDiagnostic::Warning(
                DiagnosticWarning::AgentsMdInvalidUtf8 { file },
            )) => assert_eq!(*file, project_path),
            other => panic!("expected invalid UTF-8 warning, got {other:?}"),
        }
        assert!(manager.take_pending_warnings().is_empty());
    }

    #[test]
    fn refresh_accumulates_warnings_when_unchanged_and_dedups_identical_warnings() {
        let fixture = Fixture::new();
        let project_path = fixture.write_project_agents("PROJECT RULES v1\n");
        let mut manager = fixture.manager(&test_config(AGENT_SENTINEL), &test_descriptors());
        assert_eq!(manager.initial_events().len(), 2);
        assert!(manager.take_pending_warnings().is_empty());

        // A new invalid overlay is skipped, so the snapshot digest is unchanged and refresh
        // returns None; its warning must still accumulate.
        let local_path = fixture.workspace.join("AGENTS.local.md");
        fs::write(&local_path, [0xff, 0xfe, b'\n']).unwrap();
        assert!(manager.refresh_instructions_if_changed().unwrap().is_none());
        // A repeated unchanged refresh must not queue the identical warning twice.
        assert!(manager.refresh_instructions_if_changed().unwrap().is_none());
        assert_eq!(
            manager.take_pending_warnings(),
            vec![DiagnosticWarning::AgentsMdInvalidUtf8 {
                file: local_path.clone()
            }]
        );
        assert!(manager.take_pending_warnings().is_empty());

        // A changed truncated file returns its snapshot and accumulates its warning together.
        fs::remove_file(&local_path).unwrap();
        fixture.write_project_agents(&"line\n".repeat(20_000));
        let refreshed = manager.refresh_instructions_if_changed().unwrap();
        assert!(matches!(
            refreshed,
            Some(SessionEvent::InstructionsSnapshot { .. })
        ));
        let warnings = manager.take_pending_warnings();
        assert_eq!(warnings.len(), 1);
        match &warnings[0] {
            DiagnosticWarning::AgentsMdTruncated {
                file,
                original_bytes,
                ..
            } => {
                assert_eq!(*file, project_path);
                assert_eq!(*original_bytes, 100_000);
            }
            other => panic!("expected truncated warning, got {other:?}"),
        }
        assert!(manager.take_pending_warnings().is_empty());
    }

    #[test]
    fn rebuild_carries_new_loader_warnings_without_duplicating_initial_snapshot() {
        let fixture = Fixture::new();
        let descriptors = test_descriptors();
        fixture.write_project_agents("PROJECT RULES v1\n");
        let mut manager = fixture.manager(&test_config(AGENT_SENTINEL), &descriptors);
        let old_pinned = match &manager.initial_events()[1] {
            SessionEvent::InstructionsSnapshot { sha256, text, .. } => (*sha256, text.clone()),
            other => panic!("expected instructions/snapshot, got {other:?}"),
        };

        // The fresh load sees v2 plus a new invalid overlay, so it produces a warning and a
        // different snapshot; the rebuild keeps the session-start pin and snapshot.
        fixture.write_project_agents("PROJECT RULES v2\n");
        let local_path = fixture.workspace.join("AGENTS.local.md");
        fs::write(&local_path, [0xff, 0xfe, b'\n']).unwrap();
        let mut rebuilt = manager
            .rebuild_with_pinned_state(
                &fixture.xdg,
                &fixture.workspace,
                &test_config("UPDATED AGENT PROMPT SENTINEL"),
                &descriptors,
            )
            .unwrap();

        let events = rebuilt.initial_events();
        assert_eq!(
            events.len(),
            3,
            "system, one preserved snapshot, and the new loader warning"
        );
        match &events[1] {
            SessionEvent::InstructionsSnapshot { sha256, text, .. } => {
                assert_eq!(*sha256, old_pinned.0);
                assert_eq!(*text, old_pinned.1);
            }
            other => panic!("expected pinned instructions/snapshot, got {other:?}"),
        }
        match &events[2] {
            SessionEvent::Diagnostic(SessionDiagnostic::Warning(
                DiagnosticWarning::AgentsMdInvalidUtf8 { file },
            )) => assert_eq!(*file, local_path),
            other => panic!("expected invalid UTF-8 warning, got {other:?}"),
        }
        assert!(rebuilt.take_pending_warnings().is_empty());
    }
}
