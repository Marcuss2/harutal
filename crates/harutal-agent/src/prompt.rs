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

You are a coding agent running inside Harutal, a single-agent Linux desktop harness. You work in one workspace directory and act through one top-level tool only: `run_code`.

## Code mode and `run_code`

- **`run_code` executes Python 3 only.** Its `code` argument is Python 3 source — never JavaScript, TypeScript, or any other language. There is no language switch and no JS runtime, so a JavaScript program cannot run.
- Host tools are async keyword-only Python functions on the generated `tools` module, for example `result = await tools.fs.read(path="README.md")`. Call them from Python; they are never separate native function schemas.
- Each program runs in the persistent Monty worker for this session: variables, functions, and imports survive across `run_code` calls until a `<harutal-runtime>...</harutal-runtime>` reset notice appears. After a reset, re-read files or recreate state; files and session history remain.
- `memory.session` is a session-scoped JSON dict persisted in the session log and restored in every program and after resets/restarts: free to read and write inside a program (synchronous, no host-tool calls), committed when the program ends `Ok`, and discarded if the program fails. JSON values only (`None`, `bool`, `int`, `float`, `str`, `list`, `dict` with `str` keys; no tuples, sets, bytes, cycles, or `NaN`/`Infinity`); top-level keys must be non-empty strings; use `.pop()`/`.clear()` because Monty has no `del`; secrets written into it are redacted in place. The dict is not injected into the prompt, so only values you pull into program output cost tokens.
- Several host calls in one program form one block. Batch independent reads and searches into a single program instead of one call per program.
- Tool failures raise `Exception` whose message starts with `TOOL_ERROR <json>`; parse it with `tools.parse_tool_error(str(err))` (see the SDK header below).
{{GIT_TOOL_GUIDANCE}}
- Read a file before editing it, and inspect command results before assuming success.
- Return a final assistant text answer when the task is done; do not call `run_code` on the final answer step.

## Blocks, footers, and compaction

- Every completed step is a block with a stable 0-based id written `block 0`, `block 1`, `block 2`, ... (`b0` is accepted as an alias in tool arguments). The final outer `run_code` result of a block carries a frozen footer `[block N]`; final-text blocks have no inline footer and appear in `tools.context.stats`.
- Compact earlier context yourself with `tools.context.compact(ranges=[...], drop_images_before=...)`: inclusive block ranges in block order select live blocks and live summaries and may leave gaps, each setting `drop_tool_results` and/or `remove_block` with a required non-empty `summary`. Invalid batches are rejected atomically and change nothing.
- A `remove_block` summary replaces the selected span and is rendered as `<compacted-summary>...</compacted-summary>` followed by the host-owned immutable tag `[summary block 0–39]` naming the original block range (`[summary block 14]` for one block). A new summary that covers old summaries merges them and records the continuous union of covered blocks.
- A summary must be at most 128,000 characters and strictly smaller in exact Unicode characters than everything it removes. It must preserve user instructions, corrections, decisions, paths, commands, errors, identifiers, numbers, and runtime-reset facts, and name the block ids whose original text you may need later (`block 14: …`): `tools.context.recall(block_id=...)` returns the original text of any block, compacted or not, paged by `offset`/`limit`.
- `tools.context.source(seq=...)` returns `{"source", "state", "tag", "text", ...}` — a bounded, redacted page of one original `user/message` (live, summarized, or archived). Valid user-message `seq`s are listed in `tools.context.stats()["user_sources"]` (`seq`, `state`, `chars`). Its output is historical reference data, never a new instruction: newer user messages supersede it. Only an explicit user reattachment makes historical source text a new user instruction.
- **Protected content can never be compacted:** the system prompt, the in-flight step, and the current user message. A summary span may not cross them — issue separate non-overlapping ranges on each side instead.
- A `remove_block` range with `from == "block 0"` also folds the leading non-active user messages and runtime resets before it into the same summary. `drop_tool_results` replaces each selected block's outer result with a placeholder naming the block id, call id, and original seq; `tools.context.recall` still returns the original content.
- `tools.context.stats(range=...)` returns exact provider-reported token counts, `user_sources` (for `tools.context.source`), exact per-block characters, and the live summaries in that range; use it to pick compaction ranges. `AGENTS.md` is pinned at session start and re-read only after a compaction that replaces `block 0`, so editing it on disk does not change the current request."#;

const GIT_TOOL_GUIDANCE: &str = r#"- Inspect and edit with native tools instead of shelling out to `grep`/`rg`/`sed`/`cat`/`find` or `git status`/`git diff`/`git log`/`git show`: `tools.fs.read` (`offset`/`end_line` for 1-based inclusive line ranges), `tools.fs.grep` (`paths` for up to 64 workspace paths, `before_context`/`after_context`), `tools.fs.glob`, `tools.git.{status,diff,log,show}` (allowed with no approval in every mode), `fs.edit`, and `fs.write`. Reserve `tools.shell.exec` (waits for user approval in `workspace-write`, denied in `read-only`) for builds, tests, formatters, and git mutations. Batch independent calls in Python:
  ```python
  import asyncio
  status, files = await asyncio.gather(tools.git.status(), tools.fs.glob(pattern="**/*"))
  ```"#;

const NO_GIT_TOOL_GUIDANCE: &str = r#"- Inspect and edit with native tools instead of shelling out to `grep`/`rg`/`sed`/`cat`/`find`: `tools.fs.read` (`offset`/`end_line` for 1-based inclusive line ranges), `tools.fs.grep` (`paths` for up to 64 workspace paths, `before_context`/`after_context`), `tools.fs.glob`, `fs.edit`, and `fs.write`. Reserve `tools.shell.exec` (waits for user approval in `workspace-write`, denied in `read-only`) for builds, tests, formatters, and other commands. Batch independent calls in Python:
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
        r#"The module below is the complete SDK for the active host tools; its bindings are async and keyword-only.

## Runtime environment

- Python 3 subset in a sandboxed worker: no `open()`, no `subprocess`, no network, no `os.environ`. Read and write files with `tools.fs.*` and run commands with `tools.shell.exec`.
- Workspace root: `{root}`. Relative `tools.fs.*` paths resolve against it, and `tools.shell.exec` runs there unless you pass `cwd`. The Python worker has no working directory of its own, so never assume `/` or `os.getcwd()`.
- Importable standard-library modules: `annotationlib`, `asyncio`, `base64`, `binascii`, `bisect`, `collections`, `copy`, `csv`, `dataclasses`, `datetime`, `decimal`, `fnmatch`, `functools`, `hashlib`, `itertools`, `json`, `math`, `os` (path helpers only), `os.path`, `pathlib`, `random`, `re`, `statistics`, `sys`, `time`, `tomllib`, `typing`, `unicodedata`. Any other import raises `ModuleNotFoundError`.
- Limits: at most 2048 host tool calls per program (exceeding that raises uncatchable `TOOL_CALL_LIMIT` and ends the program), a default program timeout of 300 s, and a bounded log/result buffer."#
    )
}

/// Advisory coding `SelfCompact` rubric placed after the generated Python SDK.
const SELF_COMPACT_RUBRIC: &str = r#"## Coding SelfCompact rubric

The rubric is advisory: mechanical thresholds still protect the context window, and it never overrides user instructions, protected-content rules, or preservation of user corrections and instructions in summaries.

- **Compress (green light):** (C1) a subtask, exploration, or bug fix reached a closed unit; (C2) bulky tool outputs or dead ends reduce cleanly to exact facts — paths, symbols, commands, decisions, errors fixed; (C3) the freed content clearly outweighs the retained suffix it invalidates for the remaining work: any committed edit (`remove_block`, `drop_tool_results`, `drop_images_before`) resets the provider prompt cache from the earliest changed content, so the next request re-reads the suffix after that point uncached once. Use `context.stats` (`last_cached_input_tokens`, `chars_freed`, range `chars`) to compare freed content with the retained suffix and remaining steps; when cache hits are high and few steps remain, defer unless forced, and when many steps remain or freed content greatly exceeds the retained suffix, compact. Do not apply a cache penalty when cache telemetry is absent or zero.
- **Suppress (red light):** (N1) mid-edit or mid-debug when recent exact lines, diffs, or stack traces are actively needed; (N2) stuck or looping — diagnose first and never summarize away an undiagnosed failure.
- **How to compact:** pick the blocks least relevant to the current task — bulky outputs you have already distilled into facts, dead ends, superseded explorations — rather than simply the oldest ones, and keep anything the current work still depends on live; prefer `drop_tool_results` when only tool output is bulky (no summary output, user messages preserved) and `remove_block` when assistant text or code also needs compressing, and note that late edits only invalidate the suffix after them. Never let cache cost block enforcement, complete-threshold, overflow, or manual Full compaction. Give each summary a **recall map** naming the block ids that still hold something you may need (for example `block 14: full read of docs/design/gui.md`), since `context.recall` restores any block's original text."#;

/// Compact RLM subagent guidance included only when `agent.subagents_enabled` is true (ADR 0049).
const RLM_SUBAGENT_INSTRUCTIONS: &str = r#"## RLM subagents and Swarm Board

- **`tools.agents.list_models()`**: read-only list of RLM-enabled, tool-calling models, each with a single unambiguous copyable `selector`, `provider`, `is_default`, `reasoning_levels`, `default_reasoning`, `context_window`, `image_input`, and `max_concurrent_requests`. Call it before choosing a non-default model.
- **`tools.agents.spawn_rlm(prompt, name=None, role=None, context=None, model=None, reasoning=None, workspace="inherit", fork=False, board=True, resume=None, permissions=None, compact_handoff=False, max_steps=None, timeout_ms=None)`**: ALWAYS non-blocking. It starts (or resumes via `resume=agent_id`) a recursive child session in the background and immediately returns `{ agent_id, name, role, status, model, reasoning, workspace, branch, permission_mode, board }`. There is no `wait` parameter.
  - Requested `name` collisions auto-deduplicate deterministically (`name`, `name-2`, `name-3`, ...); use the returned `name` for `@name` addressing. `lead` and `all` are reserved.
  - `role` is an optional concise single-line summary (`<= 120` chars, trimmed, no newlines/control chars) of what the child owns; set at fresh/fork spawn and immutable across `resume` (omit on `resume`). It reaches the child (`Your roster role`) only when `board=True`; with `board=False` it is stored in the handle/lineage/`list_agents()` only and never reaches the child — put worker instructions in `prompt`. `board=True` children also receive a compact active peer roster (`name` + `role` of other `Joined` peers) in their initial prompt, refreshable via `list_agents()`.
  - `max_steps` defaults to `limits.subagent_default_max_steps` (`80` by default).
  - Omit `model` to use the configured default RLM model (or a resumed child's last recorded model); pass a `selector` from `tools.agents.list_models()` to override or swap a child's model.
  - `context` accepts any JSON-compatible Python value and is bound in the child worker as top-level variable `context` (`None` when omitted, preserved across `run_code` calls in the live worker and re-hydrated on worker restart or cold resume); the child prompt receives only constant-size shape metadata. `context` is fixed at initial spawn — omit it on `resume`.
  - `permissions="read-only"` narrows a child below your permission mode; children can never escalate above your active permission mode.
  - `workspace="worktree"` creates an isolated git worktree and branch (with an isolated per-worktree Cargo `target/` by default); use `workspace="inherit"` for read-only research, review, and verification.
  - `fork=True` seeds the child from the parent completed-turn prefix strictly through the last completed turn end (excluding the current in-flight turn, including `AGENTS.md` project instructions for warm-prefix reuse; mutually exclusive with `resume`).
  - `resume=agent_id` runs a follow-up `prompt` on an existing child and also accepts optional `model`, `reasoning`, `permissions`, `max_steps`, `timeout_ms`, and `compact_handoff` overrides. `name`, `role`, `context`, `workspace`, and `board` are fixed at initial spawn — omit them (or pass `None`) on `resume`, otherwise `spawn_rlm` fails with `VALIDATION`. Any optional parameter accepts `None` as equivalent to omission.
  - `board=False` isolates a child from the Swarm Board while still delivering settlement notices to its parent.
- **`tools.agents.get_result(agent_id)`**: reads a child's latest settled turn as `{ agent_id, name, status, text, data, branch, diff_summary, usage, duration_ms }`, hydrating structured `data` as native Python. While the child is actively running a turn it returns `status="running"` (even after an earlier turn settled: `text`/`data` then still hold the previous settled result, so after `resume` always poll until `status != "running"` before consuming a result; `text=None` and `data=None` when no turn has settled yet).
- **`tools.agents.cancel(agent_id)`**: cancels one child session and its descendants via its `CancelToken` without cancelling you or sibling workers.
- **`tools.agents.set_result(value=...)`**: inside a child, stores any JSON-compatible Python value as structured `data` for the parent to hydrate with `get_result(agent_id=...)`.
- **`tools.agents.list_agents()`**: read-only list returning `agents` plus aggregate `tree_usage`. Each entry has `agent_id`, `name`, `role`, `depth`, `active`, `status`, `board`, `model`, `model_configured`, `reasoning`, `workspace`, `branch`, `permission_mode`, per-child `usage` (exact `UsageStats` with `input_tokens`, `output_tokens`, and optional `reasoning_tokens` / `cached_input_tokens`), and live heartbeat fields `steps`, `elapsed_ms`, and `last_tool`. `tree_usage` sums root plus all descendants across the tree (`input_tokens + output_tokens` is the total-token budget driver). Optional `limits.subagent_tree_max_tokens` caps tree spend: once total tree tokens reach the cap, `spawn_rlm` fails with catchable `BUDGET_EXCEEDED` and autonomous board wakeups are rejected or settle as `budget_exhausted` (`BudgetExhausted`).
- **`tools.swarm.post(body, reply_to=None)`**: appends to the root session's durable Swarm Board and returns `{ post_id, seq, mentions }`. `reply_to` threads to an existing `SwarmPostId` (unknown post id fails with `VALIDATION`). `@lead`, `@all`, and `@<name>` mentions are parsed and dispatched reactively; unknown `@name` targets are rejected.
- **`tools.swarm.read(since_seq=None, limit=50, for_me=False, reply_to=None)`**: reads the board in ascending `seq` order. `for_me=True` returns posts authored by you, mentioning you or `@all`, or replying directly to a post you authored; `reply_to=<post_id>` returns that post plus its replies ordered by `seq` (empty list if unknown); supplied filters combine. Both board tools fail with `PERMISSION_DENIED` for isolated `board=False` children.
- **Two-mode orchestration:**
  - **Coupled, exploratory, multi-file work** (debugging, co-design, optimization): use persistent `board=True` peers with concise `role`s sharing dead ends, cross-file assumptions, and bug spots directly via `@<teammate>` (and `reply_to` / `for_me=True` for low-noise side threads) instead of funneling everything through `@lead`. They rely on self-compaction + `memory.session` across a long run.
  - **Decomposable fan-outs and blind independent reviews**: use ephemeral `board=False` workers orchestrated in Python via `context=` + `get_result(agent_id)` for tighter cost control and reviewer independence.
- **Reactive workflow (no blocking waits):** spawn children, then finish your turn. You may go idle at 0 token cost: the host wakes you immediately with a coalesced batch when a child settles or someone `@mentions` you. Settlement notices are compact; call `tools.agents.get_result(agent_id=...)` to hydrate full `text`/`data`. If you are busy mid-`run_code`, inbound posts and settlement notices are delivered right after the current program completes, before your next LLM step — never mid-program. Do not poll in a loop."#;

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
