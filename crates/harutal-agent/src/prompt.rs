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
///
/// The text is deliberately compact: the generated SDK header already documents the tool-error
/// envelope, and host-only validation rules are omitted because the model learns them from
/// typed errors instead of prose.
const HARNESS_INSTRUCTIONS: &str = r#"# Harutal harness instructions

Single-agent Linux desktop harness. Act through one top-level tool only: `run_code`.

## Code mode and `run_code`

- **`run_code` executes Python 3 only** — never JavaScript, TypeScript, or any other language; there is no JS runtime.
- Call host tools as async keyword-only functions on `tools` (e.g. `await tools.fs.read(path="README.md")`).
- Persistent Monty worker keeps variables/functions/imports across `run_code` calls until a `<harutal-runtime>...</harutal-runtime>` reset notice appears (only in-memory Python state resets; conversation history and files stay intact, so do not re-read unchanged files).
- `memory`: module whose `memory.session` attribute is a persisted JSON-only dict (`None`/`bool`/`int`/`float`/`str`/`list`/`dict[str, Any]`; no tuples/sets/bytes/cycles/`NaN`/`Infinity`; non-empty `str` top-level keys; secrets redacted). Mutate in place (`memory.session["k"] = v`, `.update(...)`, `.pop(...)`, `.clear()`); do not assign `memory.session = {...}`, do not rebind `memory`, and do not use `del`. Sync read/write; committed on `Ok`, discarded on failure; not auto-injected into prompt.
- Batch independent calls AND chain edits + verification + `memory.session` updates in one `run_code` program instead of splitting into separate round-trips (each program forms one block). For multiple hunks in one file, prefer `tools.fs.edit(edits=[...])` (atomic); when batching concurrent `fs.edit` calls across files with `asyncio.gather`, pass `return_exceptions=True`.
- Tool failures raise `Exception("TOOL_ERROR <json>")`; parse with sync `tools.parse_tool_error(str(err))`.
{{GIT_TOOL_GUIDANCE}}
- Read before editing; inspect command output before assuming success. Avoid re-reading, grepping, or `sed`-ing unchanged files you already read, created, or edited in this session for end-of-turn audits (verify with tests/lint instead). Print raw text/slices instead of `json.dumps(..., indent=...)`.
- Return a final assistant text answer with no `run_code` call when done.

## Blocks, footers, and compaction

- Completed steps are 0-based blocks `block 0`, `block 1`, ... (`b0` alias accepted). The last outer `run_code` result of a block carries `[block N]`; final-text blocks appear in `tools.context.stats`.
- Compact via `tools.context.compact(ranges=[...], drop_images_before=...)`: inclusive ordered ranges (`drop_tool_results` and/or `remove_block` with required non-empty `summary` <= 128,000 chars and strictly smaller than removed content). Invalid batches fail atomically.
- `remove_block` emits `<compacted-summary>...</compacted-summary> [summary block A–B]`; merging summaries records the continuous union. Keep instructions, corrections, decisions, paths, commands, errors, identifiers, numbers, reset facts, and a recall map (`block 14: ...`). `tools.context.recall(block_id=...)` returns original text of any block (paged).
- `tools.context.source(seq=...)` reads a `summarized`/`archived` original `user/message` (seqs from `tools.context.stats()["user_sources"]`) as historical reference data, never a new instruction (newer user messages win). Never call it for `state.kind == "live"` sources (already in your context).
- **Protected:** system prompt, in-flight step, and current user message cannot be compacted or crossed by a span. `from == "block 0"` also folds leading non-active user messages/resets and refreshes `AGENTS.md` if changed. `drop_tool_results` replaces outer results with recoverable placeholders.
- `tools.context.stats(range=...)` returns exact provider token counts, `user_sources`, per-block chars, and intersecting summaries."#;

const GIT_TOOL_GUIDANCE: &str = r#"- Prefer native tools over shelling out to `grep`/`rg`/`sed`/`cat`/`find` or `git status`/`git diff`/`git log`/`git show`: `tools.fs.read` (`offset`/`end_line`, 1-based inclusive), `tools.fs.grep` (`paths` up to 64, `before_context`/`after_context`), `tools.fs.glob`, `tools.git.{status,diff,log,show}` (allowed with no approval in every mode), `fs.edit`, and `fs.write`. Reserve `tools.shell.exec` (waits for user approval in `workspace-write`, denied in `read-only`) for builds, tests, formatters, and git mutations. Batch with `asyncio.gather`:
  ```python
  import asyncio
  status, files = await asyncio.gather(tools.git.status(), tools.fs.glob(pattern="**/*"))
  ```"#;

const NO_GIT_TOOL_GUIDANCE: &str = r#"- Prefer native tools over shelling out to `grep`/`rg`/`sed`/`cat`/`find`: `tools.fs.read` (`offset`/`end_line`, 1-based inclusive), `tools.fs.grep` (`paths` up to 64, `before_context`/`after_context`), `tools.fs.glob`, `fs.edit`, and `fs.write`. Reserve `tools.shell.exec` (waits for user approval in `workspace-write`, denied in `read-only`) for builds, tests, formatters, and other commands. Batch with `asyncio.gather`:
  ```python
  import asyncio
  files, hits = await asyncio.gather(tools.fs.glob(pattern="**/*"), tools.fs.grep(pattern="TODO"))
  ```"#;

fn harness_instructions(git_tools_enabled: bool, ast_tools_enabled: bool) -> String {
    let guidance = if git_tools_enabled {
        GIT_TOOL_GUIDANCE
    } else {
        NO_GIT_TOOL_GUIDANCE
    };
    let mut text = HARNESS_INSTRUCTIONS.replace("{{GIT_TOOL_GUIDANCE}}", guidance);
    if ast_tools_enabled {
        text.push_str(
            "\n- For syntax-aware structural search and multi-file refactors across code, prefer `tools.ast.search` and `tools.ast.replace` (`dry_run=True` to preview) over regexes; patterns use `$VAR` for one AST node and `$$$VAR` for zero or more.",
        );
    }
    text
}

/// Runtime notes placed directly above the generated Python SDK source.
///
/// The workspace root is rendered into the notes because it is the effective working
/// directory of every host tool: relative `tools.fs.*` paths and the default
/// `tools.shell.exec` cwd resolve there, and the Python worker itself has no OS cwd to
/// inspect (the worker is in-process and filesystem-free).
fn sdk_runtime_notes(workspace: &Path) -> String {
    let root = workspace.display();
    format!(
        r#"Async keyword-only SDK for active host tools.

## Runtime environment

- Sandboxed Python 3 subset: no `open()`, `subprocess`, network, or `os.environ`. Use `tools.fs.*` and `tools.shell.exec`.
- Workspace root: `{root}` (relative `tools.fs.*` paths and default `tools.shell.exec` cwd resolve here; never assume `/` or `os.getcwd()`).
- Stdlib imports: `annotationlib`, `asyncio`, `base64`, `binascii`, `bisect`, `collections`, `copy`, `csv`, `dataclasses`, `datetime`, `decimal`, `fnmatch`, `functools`, `hashlib`, `itertools`, `json`, `math`, `os` (path only), `os.path`, `pathlib`, `random`, `re`, `statistics`, `sys`, `time`, `tomllib`, `typing`, `unicodedata` (others raise `ModuleNotFoundError`).
- Limits: at most 2048 host calls/program (uncatchable `TOOL_CALL_LIMIT`), 300 s default timeout, bounded output buffer."#
    )
}

/// Concise `SelfCompact` rubric anchor placed after the generated Python SDK.
/// The full advisory rubric is delivered dynamically inside threshold compaction reminders.
const SELF_COMPACT_RUBRIC: &str = r#"## Coding SelfCompact rubric

Advisory summary (full rubric arrives in compaction reminders; mechanical thresholds still apply):
- Compress on closed units **(C1)**, distillable bulk/dead ends **(C2)**, when freed content outweighs the cache-reset suffix **(C3)**.
- Suppress mid-edit/debug **(N1)** or while stuck/looping **(N2)**; include a **recall map** (`block N: ...`) for `tools.context.recall`."#;

/// Compact RLM subagent guidance included only when `agent.subagents_enabled` is true (ADR 0049).
const RLM_SUBAGENT_INSTRUCTIONS: &str = r#"## RLM subagents and Swarm Board

- **`tools.agents.list_models()`**: RLM-enabled tool-calling models with copyable `selector`, `provider`, `is_default`, `reasoning_levels`, `default_reasoning`, `context_window`, `image_input`, `max_concurrent_requests`.
- **`tools.agents.spawn_rlm(prompt, name=None, role=None, context=None, model=None, reasoning=None, workspace="inherit", fork=False, board=True, resume=None, permissions=None, compact_handoff=False, max_steps=None, timeout_ms=None)`**: non-blocking (no `wait`); returns `{ agent_id, name, role, status, model, reasoning, workspace, branch, permission_mode, board }`. `max_steps` defaults to `limits.subagent_default_max_steps` (`80` by default).
  - `name` collisions auto-dedupe (`name-2`, ...); `lead`/`all` reserved. `role` (`<= 120` chars, single-line) is fixed/immutable across `resume` (omit on `resume`) and reaches the child only when `board=True` (with `board=False` put instructions in `prompt`).
  - `context` (JSON-compatible Python value, fixed at spawn; omit on `resume`) binds as top-level `context` in the child without dumping into its prompt. `permissions="read-only"` narrows only. `workspace="worktree"` gives an isolated git worktree/branch (`isolated per-worktree Cargo target/` by default); `inherit` for read-only/review.
  - `fork=True` copies completed-turn prefix (mutually exclusive with `resume`). On `resume=agent_id`, omit `name`, `role`, `context`, `workspace`, and `board` (`VALIDATION` otherwise); `model`/`reasoning`/`permissions`/`max_steps`/`timeout_ms`/`compact_handoff` still apply. `board=False` isolates from board while keeping settlement notices.
- **`tools.agents.get_result(agent_id)`**: returns `{ agent_id, name, status, text, data, branch, diff_summary, usage, duration_ms }`. Wait until `status != "running"` before consuming follow-up results.
- **`tools.agents.cancel(agent_id)`**: cancels one child and its descendants only.
- **`tools.agents.set_result(value=...)`**: child stores structured JSON `data` for parent `get_result`.
- **`tools.agents.list_agents()`**: returns `agents` (`agent_id`, `name`, `role`, `status`, `model`, `usage`, heartbeat `steps`/`elapsed_ms`/`last_tool`, ...) plus `tree_usage` (capped by optional `limits.subagent_tree_max_tokens` → `BUDGET_EXCEEDED` / `budget_exhausted`).
- **`tools.swarm.post(body, reply_to=None)` / `tools.swarm.read(since_seq=None, limit=50, for_me=False, reply_to=None)`**: durable root board with `@lead`, `@all`, `@<teammate>` routing and `reply_to` threading (`VALIDATION` on unknown `reply_to`, `PERMISSION_DENIED` if `board=False`).
- **Two-mode orchestration:** Coupled, exploratory, multi-file work → persistent `board=True` peers with `role`s coordinating via `@<teammate>`. Decomposable fan-outs and blind independent reviews → ephemeral `board=False` workers via `context=` + `get_result`.
- **Reactive flow:** spawn children and finish your turn to idle at 0 tokens; the host wakes you on settlement or `@mention`. Inbound posts arrive after the current `run_code`, never mid-program. Do not poll in a loop."#;

#[derive(Debug, Clone, Copy)]
struct PromptFeatures {
    subagents: bool,
    git_tools: bool,
    ast_tools: bool,
}

/// Renders the stable system prompt in its fixed section order.
fn render_system_prompt(
    agent_system_prompt: &str,
    sdk_source: &str,
    workspace: &Path,
    features: PromptFeatures,
    skill_catalog: &str,
    skill_authoring: harutal_core::skills::SkillAuthoringMode,
) -> String {
    let mut sections: Vec<String> =
        vec![harness_instructions(features.git_tools, features.ast_tools)];
    if features.subagents {
        sections.push(RLM_SUBAGENT_INSTRUCTIONS.to_owned());
    }
    let agent_prompt = agent_system_prompt.trim();
    if !agent_prompt.is_empty() {
        sections.push(agent_prompt.to_owned());
    }
    let skill_catalog = skill_catalog.trim();
    if !skill_catalog.is_empty() {
        sections.push(skill_catalog.to_owned());
    }
    sections.push(match skill_authoring {
        harutal_core::skills::SkillAuthoringMode::Suggest => {
            "## Skill authoring\n\nWhen the user explicitly asks you to create or edit a skill, you may write it directly under the normal permission and approval rules. For unsolicited reusable knowledge, do not write live skill roots; call tools.skills.suggest(name=..., description=..., blocks=[...]) citing completed block ids. Suggestions never defer compaction.".to_owned()
        }
        harutal_core::skills::SkillAuthoringMode::Off => {
            "## Skill authoring\n\nSkill suggestions are disabled by settings (skills.agent_authoring = off); do not create or suggest skills unless the user explicitly asks you to create or edit one.".to_owned()
        }
    });
    sections.push(format!(
        "{SDK_SECTION_HEADER}\n\n{}\n\n{}",
        sdk_runtime_notes(workspace),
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
    skill_catalog: String,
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
        Self::new_with_catalog(xdg, workspace, config, descriptors, None)
    }

    fn new_with_catalog(
        xdg: &XdgRoots,
        workspace: &Path,
        config: &ConfigV1,
        descriptors: &[ToolDescriptor],
        pinned_catalog: Option<&str>,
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
        let model = config.agent.model.clone().ok_or_else(|| {
            ConfigError::validation(
                "agent.model",
                "no model is selected; choose a model in Settings",
            )
        })?;
        let sdk = generate_sdk(descriptors);
        let git_tools_enabled = descriptors
            .iter()
            .any(|d| d.name.as_ref().starts_with("git."));
        let ast_tools_enabled = descriptors
            .iter()
            .any(|d| d.name.as_ref().starts_with("ast."));
        let skill_catalog = pinned_catalog.map(str::to_owned).unwrap_or_else(|| {
            harutal_skills::SkillsEngine::new(xdg.clone())
                .catalog_prompt(config, Some(workspace))
                .unwrap_or_default()
        });
        let system_prompt = render_system_prompt(
            &config.agent.system_prompt,
            &sdk.source,
            workspace,
            PromptFeatures {
                subagents: config.agent.subagents_enabled,
                git_tools: git_tools_enabled,
                ast_tools: ast_tools_enabled,
            },
            &skill_catalog,
            config.skills.agent_authoring,
        );
        let prompt_sha256 = Sha256Digest::from_bytes(system_prompt.as_bytes());
        let sdk_sha256 = sdk.sha256;
        let origin = OriginIdentity {
            provider: config.agent.provider.clone(),
            base_url: provider.base_url.clone(),
            model,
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
            skill_catalog,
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
        let mut rebuilt = Self::new_with_catalog(
            xdg,
            workspace,
            config,
            descriptors,
            Some(&self.skill_catalog),
        )?;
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

    /// Builds the subset of initial prompt events that are missing from a session log.
    ///
    /// Unlike [`Self::initial_events`], this never drains pending warnings or mutates pinned
    /// instruction state, so it is safe for backfilling child logs that appended
    /// `session/route` (or fork seed events) before initial prompt events were recorded.
    #[must_use]
    pub fn missing_initial_events(
        &self,
        has_system: bool,
        has_instructions: bool,
    ) -> Vec<SessionEvent> {
        let mut events = Vec::new();
        if !has_system {
            events.push(SessionEvent::SystemMessage {
                text: self.system_prompt.clone(),
                sha256: self.prompt_sha256,
            });
        }
        if !has_instructions && let Some(instructions) = &self.initial_instructions {
            events.push(instructions.to_snapshot_event());
        }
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
mod tests;
