# Configuration, home layout, skills, and instructions

This spec implements ADR 0005. Research: [skills-agents-config.md](../research/skills-agents-config.md).

## Home and project layout

Linux roots (resolved from the XDG base-directory environment variables; only absolute values are used, while unset, empty, or relative values fall back to the defaults):

```text
$XDG_CONFIG_HOME/harutal/          # default ~/.config/harutal
├── config.toml                    # user configuration; version = 1; no secrets
├── AGENTS.md                      # user-global instructions
├── agents/<name>.toml             # named agent records
├── prompts/<name>.md              # prompt files referenced by agents
└── mcp.toml                       # MCP server definitions; credential references only

$XDG_DATA_HOME/harutal/            # default ~/.local/share/harutal
├── skills/<name>/                 # Harutal-native user skills (Agent Skills format)
├── pending/skills/<suggestion-id>/{suggestion.json,bundle/}
├── sessions/<session-id>/{meta.json,events.jsonl,blobs/}
├── memory/memory.db
├── projects/trusted-workspaces.toml
├── plugin-data/<plugin-key>/      # writable PLUGIN_DATA for plugin subprocesses
└── backups/                       # migration and manual backups

$XDG_STATE_HOME/harutal/           # default ~/.local/state/harutal
├── gui.toml
├── skill-approvals.jsonl
├── skill-installs.jsonl
├── plugin-approvals.jsonl
└── logs/                          # redacted local diagnostics

$XDG_CACHE_HOME/harutal/           # default ~/.cache/harutal
├── models.json
├── search.sqlite
└── temp/
```

Project side (trust-gated):

```text
<project>/
├── AGENTS.md
├── AGENTS.local.md                  # optional untracked overlay
└── .agents/
    ├── skills/<name>/SKILL.md       # standalone project skills
    └── plugins/<plugin>/            # Agent Plugins 1.1 packages
        ├── plugin.json
        ├── skills/
        ├── mcp.json
        └── hooks.json
```

- **Home resolution:** on Linux each root follows XDG (`XDG_CONFIG_HOME`, `XDG_DATA_HOME`, `XDG_STATE_HOME`, `XDG_CACHE_HOME`); unset/empty/relative variables use the defaults above. There is no `--home` CLI flag or `HARUTAL_HOME` variable in v1; tests override the XDG variables. Resolved roots are shown in Settings. Non-Linux mappings are decided when those targets are added.
- **Data carries project and session data:** sessions, memory, project trust records, plugin data, backups, user skills, and pending skill staging live under the Data root; state ledgers/logs live under State; caches are rebuildable.
- **Shared roots:** `~/.agents/skills`, `~/.skills`, `~/.agents/plugins`, and `~/.agents/AGENTS.md` are read for cross-client compatibility. Harutal never writes those shared/plugin roots automatically; its own assets live under the XDG roots above.
- **No project Harutal files:** Harutal never creates `<project>/.harutal/` or `<project>/.harutal.toml`, and there is no project config or project named-agent layer. Project integration is `AGENTS.md`/`AGENTS.local.md` plus `.agents/` (skills and Agent Plugins, ADR 0014); see [plugins.md](plugins.md).
- **Project trust:** the first time a workspace is opened, the GUI shows an explicit warning that trusting a repository lets its instructions, skills, MCP definitions, and (after separate approval) executable plugins/hooks influence the agent, with **Trust** / **Keep untrusted**. The decision is stored in Data `projects/trusted-workspaces.toml`, logged as a session event, shown as a persistent trusted indicator, and revocable. Until trusted, project `AGENTS.md`, `.agents/skills`, and `.agents/plugins` are not loaded. Project MCP servers still need per-server approval; project hooks need trusted workspace plus explicit hook approval (ADR 0014).
- **Source of truth:** TOML, Markdown, and JSONL. Cache is rebuildable; state is local GUI/approval state, not session authority.

## Config files and precedence

| Layer | Location | Notes |
|---|---|---|
| Built-in defaults | compiled schema | Every setting has a default |
| User config | `$XDG_CONFIG_HOME/harutal/config.toml` (default `~/.config/harutal/config.toml`) | GUI's default write target |
| Named agent | `$XDG_CONFIG_HOME/harutal/agents/<name>.toml` | User-scope agent fields |
| Session override | Logged in the session event log | Model, agent, reasoning, permission mode |

There is **no project config layer** and no project-scoped named agents: project integration is `AGENTS.md` plus `.agents/` (ADR 0005, ADR 0014).

- Environment variables are not a general config layer. XDG base-directory variables choose roots; secrets use explicit `credential:<name>` or `env:<VAR>` references.
- Each resolved value carries provenance: `default`, `user`, `agent`, or `session`. "Reset to default" removes the key from the writable layer; defaults are never materialized into the file.
- Unknown keys are preserved on write and surfaced as diagnostics, not silently dropped.
- Every file has a mandatory `version` field. A file from a newer version is opened read-only; migrations run on read, back up the original under Data `backups/`, and are lossless.
- Model capability resolution is field-level: `conservative assumed fallback < live discovered metadata < user < agent < session`, plus non-layered `probed`/`observed` evidence. There is no bundled model catalog/preset layer and rig's catalog is not used; live discovery is the only automatic source, cached in the rebuildable `models.json` under the Cache root. Provider-reported metadata prefills only fields the endpoint reports; the user fills missing details such as reasoning levels, context window, and maximum output tokens. Only overrides are stored in TOML. Unknown models use conservative fallback assumptions: 128,000 context, 16,384 output, text-only input, reasoning off, tool calling on (code mode requires it), structured output off. Every resolved field carries provenance in the GUI (unknown/assumed, discovered, user, agent, or session).

### `config.toml` (initial schema)

```toml
version = 1

[general]
default_agent = "default"
language = "en"
telemetry = false
update_check = true

[ui]
theme = "system"             # system | light | dark
density = "comfortable"      # comfortable | compact
font_size = 14
show_reasoning = true

[runtime]
# Python/Monty with a persistent worker per agent is fixed (ADR 0003);
# there is no language/backend/mode/fallback selector.
timeout_ms = 120000
max_timeout_ms = 600000
max_output_bytes = 67108864
max_memory_mb = 512
max_tool_calls = 2048
max_parallel_tool_calls = 10
idle_evict_ms = 300000
approval_timeout_ms = 600000

[permissions]
mode = "workspace-write"     # read-only | workspace-write | danger-full-access
network = "ask"              # host-tool network approval: deny | ask | allow
approve_shell = true
approve_outside_workspace = true
approve_mcp = "ask"          # never | ask | always
auto_approve_read_only = false
allow_network_hosts = []
command_allowlist = []

[sandbox]
backend = "auto"             # auto | bubblewrap | landlock | seatbelt | mxc | job_object | none
allow_unsandboxed = false    # danger; explicit, visible, logged
follow_symlinks = false
protected_paths = [".git", ".agents", ".aws", ".mcp.json", ".git/hooks", ".vscode", ".idea"]
deny_read_paths = ["~/.ssh", "~/.aws", "~/.gnupg", "~/.config/gh"]
extra_write_roots = []
extra_read_roots = []
network = "off"              # worker/shell/stdio-MCP sandbox network: off | allowlist
network_allowlist = []
allow_local_network = false
dns_rebinding_check = true
max_processes = 64
cpu_seconds = 120
proxy = "embedded"           # embedded | system

[compaction]
auto = true
agent_driven = true
reminder_start_tokens = 350000
reminder_step_tokens = 50000
soft_until_tokens = 500000
reminder_soft_template = ""    # empty = built-in soft reminder
reminder_hard_template = ""    # empty = built-in hard-push message
hard_push_enforcement = false  # require a block action on hard push
complete_compact_tokens = 0     # 0 = derive from the model window
threshold_ratio = 0.8          # used when complete_compact_tokens = 0
retain_ratio = 0.16
headroom_tokens = 8192
output_reserve_tokens = 65536  # requested output reservation; not the model's advertised max
tool_result_threshold_chars = 8192
tool_result_head_chars = 4096
tool_result_tail_chars = 1024
max_summary_tokens = 8192
compaction_retries = 1
max_overflow_retries = 1
image_offload = true
summarizer_provider = ""
summarizer_model = ""

[memory]
mode = "session"              # off | session | project | shared
pinned_budget_tokens = 2000
default_write_scope = "session"  # session | project
audit_retention_days = 30
shared_scopes = []             # user config only; names available to shared mode

[skills]
extra_paths = []
scan_ancestors = true
agent_authoring = "suggest"  # off | suggest; governs suggestions only, not direct writes
author_model = ""            # empty = inherit the suggesting agent's model
description_max_chars = 500
max_skill_bytes = 1048576
max_suggestions_per_turn = 3  # pending suggestions a turn may create
max_pending_suggestions = 20  # global pending-suggestion cap
skill_repos = []              # user-added git repositories of skills
discover_network = false      # opt-in network catalogs for the Discover tab

[plugins]
enable_hooks = false          # global opt-in; hooks also need per-plugin approval
max_stop_continuations = 3
hook_timeout_ms = 30000
max_hook_output_bytes = 262144
max_hook_context_bytes = 8192
max_hook_context_per_turn_bytes = 16384

[media]
audio_input = true            # harness support; model capability stays opt-in
microphone = true
audio_output = true
video_frames = true
ffmpeg_path = ""              # empty = discover ffmpeg/ffprobe on PATH; no bundled FFmpeg
audio_max_bytes = 26214400
audio_max_duration_ms = 300000
video_max_frames = 12
video_max_frame_edge_px = 1024

[instructions]
max_bytes = 65536
max_source_bytes = 1048576
large_file_warning_bytes = 16384  # per file; warns and offers rewrite via writing-for-agents
files = ["AGENTS.md"]
local_files = ["AGENTS.local.md"]

[providers.openai]
display_name = "OpenAI"
base_url = "https://api.openai.com/v1"
api = "responses"               # responses (default) | chat_completions
credential = "credential:openai" # or "env:OPENAI_API_KEY"; resolved only in the host
timeout_ms = 600000
max_retries = 10                # retries after the initial attempt; quadratic 2s base + jitter
default_model = "gpt-5.2"
discovery = "manual"            # manual | startup | 24h

[providers.openai.models."gpt-5.2"]
# User overrides only; omitted fields come from live discovery, other user entries, or conservative fallbacks. No bundled catalog.
alias = "GPT-5.2"               # local display name only; never sent on the wire
context_window = 400000
max_output_tokens = 128000
tool_calling = true

[providers.openai.models."gpt-5.2".reasoning]
supported = true
kind = "effort"                 # toggle | effort | budget | effort_and_budget
levels = ["none", "low", "medium", "high", "xhigh"]
default = "medium"
always_on = false
stream_field = "reasoning_content"
interleaved = false

[providers.openai.models."gpt-5.2".input]
text = true
image = true
audio = false
video = false
pdf = false

[providers.openai.models."gpt-5.2".output]
text = true
audio = false
image = false
video = false

[providers.openai.models."gpt-5.2".structured_output]
json_object = true
json_schema = true
strict = true

[providers.openai.models."gpt-5.2".pricing]
# Optional: when known, prefill estimated cost; user edits win. Unknown cost is not zero.
input_per_million = 1.75
output_per_million = 14.0
cache_read_per_million = 0.175
cache_write_per_million = 0.0
currency = "USD"

[providers.openai.compat]
# Protocol-scoped switches only; reject switches the chosen api cannot read.
# max_tokens_field = "max_completion_tokens"  # or "max_tokens"
# reasoning_format = "openai"                # openai | deepseek | openrouter | none
# streaming_usage = true
# parallel_tool_calls = true
# tool_choice = true

[web]
# Host-side only; provider-hosted/server-side web search is never used.
# tools.web.fetch is required and always available. tools.web.search registers only
# when the selected provider is enabled and its credential resolves.
search_provider = "exa"      # exa (first adapter) | none
search_credential = "credential:exa"  # resolved only in the host from the OS keychain

[telemetry]
enabled = false
```

The final schema is generated from the config crate's types and metadata; the block above is illustrative. Dynamic maps (providers, models, agents, MCP servers) have item schemas and dedicated editors.

### Named agent file

```toml
version = 1
display_name = "Implementer"
description = "Implements features in the workspace."
model = "openai/gpt-5.2"
reasoning = "medium"
prompt = "You are a careful coding agent."
# prompt_file = "prompts/implementer.md"  # mutually exclusive with prompt
tools = ["*"]
skills = ["*"]
mcp = ["*"]
permission_mode = "inherit"                # inherit | read-only | workspace-write | danger-full-access
max_steps = 100
max_depth = 2
max_children = 8
output_limit = 32000                      # run policy, clamped to the model's max output
context_budget = 200000                   # run policy, used by compaction

# Capability overrides for this agent, keyed by "provider/model"; apply only while
# the agent uses that model, stale keys warn.
[agents.reviewer.model_overrides."openai/gpt-5.2"]
context_window = 200000
```

Agent files are loaded by name from the Config-root `agents/` directory. There are no project agent files. The agent editor in Settings writes these files through `toml_edit`. Capability claims (`context_window`, modalities, reasoning support) stay separate from run policy (`reasoning` selection, `output_limit`, `context_budget`).

### MCP file

```toml
version = 1

[servers.github]
display_name = "GitHub"
transport = "stdio"          # stdio | streamable_http
command = "npx"
args = ["-y", "@modelcontextprotocol/server-github"]
env = { GITHUB_TOKEN = "credential:github-token" }   # or "env:GITHUB_TOKEN"
enabled = true
timeout_ms = 60000
tools = { allow = ["*"], deny = [] }

[servers.docs]
transport = "streamable_http"
url = "https://example.com/mcp"
headers = { Authorization = "Bearer ${credential:docs-token}" }  # expanded host-side
enabled = true
```

Credential references are expanded only in the host, only at use, and are redacted from diagnostics.

## GUI and hand edits

- All GUI writes use `toml_edit`; only touched keys change. Comments, key order, and unknown keys survive.
- Writes are atomic: temp file in the same directory, fsync, rename, fsync directory, preserve mode.
- The GUI remembers the last-read content hash. If the file changed externally:
  - disjoint keys → re-apply the pending edits to the latest file;
  - same key changed → show a conflict (keep hand edit, keep GUI edit, or open a diff).
- The config root is watched with `notify` (debounced); a parse/validation error keeps the last-good config and never overwrites the broken file.
- Each schema field is marked **live** or **restart**. Live fields apply on the next request; restart fields show a pending-restart badge.
- Secrets are write-only in the GUI: saved keys show a masked preview and are never read back into an input field. The host generates the mask; the full value never reaches the view-model layer. Persistent credentials live only in the OS keychain. If the OS keychain is unavailable or the named entry is missing, `credential:<name>` fails with a typed error; there is no plaintext `secrets/` file and no automatic environment fallback. Explicit `env:<VAR>` references remain an intentional user-selected source. The effective source is shown in the GUI.

## Skills

Harutal implements the [Agent Skills specification](https://agentskills.io/specification) (accessed 2026-12-21):

```text
skill-name/
├── SKILL.md          # required: YAML frontmatter + Markdown body
├── scripts/          # optional
├── references/       # optional
└── assets/           # optional
```

Required frontmatter: `name` (1–64 chars, lowercase letters/digits/hyphens, matching the directory) and `description` (1–1024 chars, what + when). Optional: `license`, `compatibility`, `metadata` (string map), `allowed-tools` (informational; never bypasses policy), plus Harutal/Claude invocation extensions `disable-model-invocation` and `user-invocable`.

### Discovery roots and precedence

| Rank | Scope | Root | Trust |
|---|---|---|---|
| 100 | Project direct | `<project>/.agents/skills` | Trusted workspace |
| 200 | Project plugin | `<project>/.agents/plugins/<plugin>/skills` | Trusted workspace; plugin package |
| 300 | User custom | `skills.extra_paths` | User config |
| 400 | User native | Data-root `skills/` (`$XDG_DATA_HOME/harutal/skills`) | Always |
| 500 | User shared | `~/.agents/skills` | Always (read-only) |
| 510 | User shared extra | `~/.skills` | Always (read-only) |
| 550 | User plugin | `~/.agents/plugins/<plugin>/skills` | Always; package provenance |
| 600 | Bundled | packaged assets | Always |

- Discovery reads frontmatter only; the body is read on activation.
- Project skills override user skills by name; within a rank, first wins and a warning is logged for shadowed names.
- Monorepo support: when `skills.scan_ancestors` is true, scan from the working directory up to the project root, nearest directory first, then native before shared within a directory. Bounds: depth 6, at most 2,000 directories. Discovery skips `.git`, `node_modules`, and hidden staging directories.
- Flat `<name>.md` skills are not part of v1; directory bundles only. Plugin-bundled skills use Agent Plugins 1.1 discovery (immediate child directories of `skills/` containing `SKILL.md`) and keep plugin provenance; see [plugins.md](plugins.md).
- Discovery is watched at depth 1 per root (skill bundle add/remove, `SKILL.md` add/remove/change). Resource-subtree edits do not change the catalog. Missing roots are followed from the nearest existing ancestor. Project plugin skills follow the same rules via the plugins loader.

### Progressive disclosure

| Tier | Loads | When |
|---|---|---|
| Catalog | `name` + capped `description` | Session start, for every model-invocable skill |
| Instructions | Full `SKILL.md` body + base directory | On `skills.load` or explicit user invocation |
| Resources | Individual files under `references/`, `scripts/`, `assets/` | When the body references them |

- The catalog is a durable user-role message scanned at session start (or rebuilt at the next turn/compaction). Mid-turn catalog changes append a short delta note naming added/removed skills instead of rewriting the active turn's cached prefix; removing all skills appends an empty catalog.
- The model loads a skill through `tools.skills.load({ name })`. The result is wrapped in a canonical `<skill_content name="...">` block with the skill's base directory so relative resource paths resolve.
- Skill content is protected from compaction/pruning while active, unless the user explicitly compacts it.
- `allowed-tools` is informational; every tool call still passes policy and approval.

### Skill authoring

Two authoring paths implement [ADR 0013](../adr/0013-skill-suggestions-and-browser.md): unsolicited **suggestions** that the user approves before any authoring runs, and **direct writes** on explicit user request under normal permissions.

#### Unsolicited suggestions

- **Tool:** `tools.skills.suggest({ name, description })`, callable in code mode at any point during a turn. The model supplies only a name and brief description — no body, files, rationale, or scope. It returns `{ suggestion_id, status: "pending" }` immediately and does not block the turn. `skills.agent_authoring` is `suggest` (default) or `off` (`off` hides the tool; it does not affect explicit direct writes).
- **No authoring before approval.** A suggestion starts no subagent and writes no skill content. The host validates the name and description, records the suggestion, and captures `snapshot_seq` plus a reproducible frozen projection of the suggesting agent's context at the suggestion point. Pending suggestions live at Data `pending/skills/<suggestion-id>/suggestion.json` with name, edited description, provenance (agent/session/turn/step/model/timestamp), `snapshot_seq`, and state; no `bundle/` exists yet. Pending suggestions survive restarts and compaction and never depend on the transcript window. Clicking **Add as project skill** or **Add as global skill** is the approval that starts authoring.
- **Limits:** default maximum 3 suggestions per turn and 20 pending suggestions overall (`skills.max_suggestions_per_turn`, `skills.max_pending_suggestions`); exceeding either returns a typed `suggestion_limit` error. Duplicate name/description suggestions collapse to the existing pending item.
- **Editable fields:** name and description follow Agent Skills frontmatter rules (name 1–64 chars lowercase letters/digits/hyphens; description 1–1024 chars). The user can edit both in the widget before accepting; edits persist to `suggestion.json` and are passed verbatim to the authoring subagent. Invalid fields show an inline error and disable both Add buttons.
- **Acceptance:** clicking **Add as project skill** or **Add as global skill** is the approval to author and the explicit choice of destination: Data-root `skills/<name>/` for global, or `<active-workspace>/.agents/skills/<name>/` for project. Only then does the host spawn the internal `skill-author` subagent. The project button is disabled with a hover/tooltip explanation when there is no active project workspace, the workspace is untrusted, or the target store is unavailable; there is no default destination. The GUI **Stop** button cancels in-flight authoring at any moment: the target stays untouched, the pending suggestion remains, and the user can retry or reject. Cancellation is logged and never auto-retried.
- **Authoring subagent:** host-owned, internal (not a teammate, not on the task board, not messageable, cannot spawn agents). It gets the frozen snapshot at `snapshot_seq`, read-only access to the session log/blobs only up to `snapshot_seq`, read-only workspace and skills catalog access (including a same-name skill in the destination so it can update rather than duplicate), the approved name and description, and the bundled **`writing-for-agents`** skill as its pinned guide. Its only write access is Data `pending/skills/<suggestion-id>/bundle/`; no live roots, config, memory, or session writes; no shell, network, MCP, or credentials. The host enforces this policy. `[skills] author_model = ""` inherits the suggesting agent's model when empty; the authoring work counts against the session budget and is logged.
- **Finish and promotion:** the subagent returns a complete Agent Skills bundle (`SKILL.md` plus optional `references/`, `scripts/`, `assets/`), merging updates into an existing same-name skill in the chosen store. The host validates frontmatter, name/directory match, paths/symlink safety, size limits, and supported file types; runs secret/content security scanning; and runs advisory lint. Validation, security, or policy failures block promotion, leave the target untouched, and show the error in the widget; the suggestion stays pending for retry or rejection. On success the host atomically promotes the bundle to the selected root with no second confirmation. If the destination already had that skill name, the accepted result replaces it and the prior version is retained in Trash/backups. State-root `skill-approvals.jsonl` records suggestion id, target path/scope, bundle hash, previous hash when replacing, approver, and timestamp.
- **Catalog effect:** after promotion the host invalidates the catalog. The active turn keeps its prefix; the change is announced with a short delta note and becomes part of the full catalog at the next turn or compaction. The installed skill is loadable immediately by name. Bundled scripts never run automatically; they execute through the normal code-mode tool pipeline and policy.
- **Lint rules (advisory, never blocking):** incident-log shape (body dense in PR/issue numbers or narration instead of generalizable rules), oversized body (>~24k chars), reference sprawl (>60 reference files), near-duplicate/overlap with an existing skill, and missing "when to use" context. Findings are recorded and shown on the installed skill row. Patch-first and class-level naming guidance is in the authoring prompt and `writing-for-agents`.
- **After a change:** the ledger binds the installed hash. If a user later edits the skill, that is a user action and allowed; any later unsolicited change goes through a new suggestion. No compaction deferral exists: `compaction.defer_on_skill_suggestion`, `compaction/deferred`, and any paused-compaction UI are removed. Reminders, enforcement, complete compaction, overflow recovery, and manual compaction run normally while suggestions are pending or being authored.

#### Direct authoring

- When the user explicitly asks the agent to create or edit a skill and the agent has permission for the target path, the agent may write the live skill root through `fs.*`, `shell.exec`, MCP, or other normal tools under the ordinary permission, approval, and sandbox rules. The universal `use_skills_suggest` rejection is removed; skill writes are never auto-approved, and an explicit target-path approval or standing grant is still required.
- Prompt guidance: use direct writes only on an explicit user request; unsolicited reusable procedures use `skills.suggest`. Directly written skills are validated when discovered or loaded, and lint/scan findings appear in the browser.

#### Bottom-bar suggestion widget

- A valid pending suggestion places a non-modal widget in the composer bottom bar: **“A skill is available”** (or “2 skills are available”). Directly under that heading are editable **Name** and **Description** fields and exactly three buttons: **Reject**, **Add as project skill**, and **Add as global skill**. There is no default target, no **Later** button (leaving it unresolved is later), and no **Edit & Approve** or content preview before authoring.
- The widget does not steal focus or open a modal. **Reject** removes the pending suggestion and records the rejection. **Add as project skill** is grayed out with a hover/tooltip explanation when unavailable (no workspace, untrusted workspace, or unavailable store); **Add as global skill** is available whenever name and description are valid. During authoring after Add, the fields and buttons are locked and progress is shown; Stop cancels authoring and leaves the pending suggestion; success collapses into a confirmation/catalog update, and failure shows an error while allowing retry or reject.
- The suggestion is announced through an accessible live region; another session's pending suggestion is marked on its sidebar/session row. Native OS notifications are opt-in. A suggestion from a teammate or RLM child appears in the root session's widget with provenance naming the child. The same editable controls and three buttons appear in the browser's Pending queue.

### Skill browser and discovery

- A dedicated **Skills** page (not only a Settings subsection) is opened from the sidebar and Settings:
  - **Global skills** — Data-root `skills/`, `~/.agents/skills`, `~/.skills`, custom `extra_paths`, plugin-provided skills (`~/.agents/plugins/<plugin>/skills`, with a **Plugin** badge), and bundled skills. Each row shows name, description, source root, scope, status, and provenance; bundled rows carry a **Bundled** badge and are read-only.
  - **Project skills** — trusted workspace roots (`.agents/skills`, project plugin skills under `.agents/plugins/<plugin>/skills`, ancestors when enabled). In an untrusted workspace the page explains why they are not loaded and offers trust.
  - **Discover Skills** — remote provider browser with provider tabs **Git Repos**, **ClawHub**, and **skills.sh**; search and refresh are explicit and only work when `skills.discover_network` is enabled (plus configured `skills.skill_repos`). Every install is scanned before activation, pinned to a bundle hash, and recorded in State-root `skill-installs.jsonl`; refresh checks for updates without overwriting local edits, and old copies go to Trash/backups.
  - **Trash** — replaced or deleted user/project skills with restore and permanently-delete (confirmation required). Prior versions replaced by an accepted suggestion are restorable. Bundled skills are restored from the app.
- A visible **Pending** count/badge opens the pending queue, which lists unresolved suggestions with editable name/description, the same three buttons, and an authoring progress/error state after acceptance. Installed store rows use statuses Enabled, Disabled, Stale, Locked, and Archived; search matches names, descriptions, and tags.
- Actions on installed rows: enable/disable, reload, open folder, reveal in file manager, export, lock/pin, delete to Trash, restore, change invocation policy, and view lint/scan results. Hooks/plugin-provided skills can appear as read-only rows with provenance.
- Network discovery is off by default; no background fetch at startup. Provider responses are untrusted data. Install/quarantine records and content scans are mandatory.
- The UI mirrors the plugin manager layout: title, subtitle, top tabs, provider chips, status filter, search box, list, and a note that refresh/update checks do not replace local files and that backups/Trash use extra disk space.

### Bundled skills

- **`writing-for-agents` is required.** It is embedded, read-only, versioned with the app at lowest precedence (rank 600), and is the authoring subagent's pinned guide for every accepted suggestion, and the pinned guide for the `AGENTS.md` write/rewrite sessions offered by the instruction warnings. Its source asset is [crates/harutal-skills/bundled/writing-for-agents/SKILL.md](../../crates/harutal-skills/bundled/writing-for-agents/SKILL.md). It covers both skill-bundle authoring and `AGENTS.md` authoring, with progressive disclosure as the central rule (AGENTS.md is an always-loaded short map; details live in skills/docs and load on demand). The host always uses the bundled copy; a user skill of the same name does not replace it for authoring. Users can view/copy it to user skills but cannot edit the bundled asset.
- The remaining bundled set is deferred; no other bundled skills are fixed in this decision. No large bundled catalog.

### Future self-improvement loops

- A background post-turn review (Hermes-style) and a curator (usage tracking, stale/archive, optional consolidation) are deferred. If added, they may only create the same suggestion records (name and description) through the pending queue; they never spawn authoring, write skill roots, or auto-approve before the user accepts. Curator archival is recoverable via Trash; no automatic deletion. No background review or LLM consolidation runs by default.

## Plugins and hooks

Agent Plugins 1.1 packages in `<project>/.agents/plugins/` (trusted workspace only) and `~/.agents/plugins/` supply skills, MCP server definitions, and optional portable hooks. The loader, package approvals, all five hook events, sandbox envelope, and GUI controls are specified in [plugins.md](plugins.md). Hooks are globally disabled by default (`plugins.enable_hooks = false`) and additionally require per-plugin approval; project trust alone never executes them.

## AGENTS.md

- Primary file name: `AGENTS.md`; local overlay: `AGENTS.local.md`. **No fallback instruction files are loaded.** `CLAUDE.md` is never read, loaded, or modified (always-detected only for the warning/move offer below); there is no `instructions.fallback_files` setting.
- User-global chain: `$XDG_CONFIG_HOME/harutal/AGENTS.md` (default `~/.config/harutal/AGENTS.md`), then `~/.agents/AGENTS.md` if present. Identical content is deduplicated.
- Project chain: from the project root (nearest ancestor with `.git`, else cwd) down to the session cwd, broad to specific, loading `AGENTS.md` then `AGENTS.local.md` in each directory. Nested files below cwd are discovered when a file operation touches that directory.
- Injection: one durable user-role message with explicit `Instructions from: <path>` headers. More specific files appear later and take precedence. Literal `</system-reminder>` text in files is escaped so repository content cannot close the harness frame.
- Budget: 65,536 bytes per chain (user-global and project separately), 1 MiB per source file. Over budget, broader files are omitted before the most specific file is truncated, with a visible budget notice naming omitted/truncated paths.
- Refresh: touch-driven (successful file operations) plus session resume. The GUI offers **Reload instructions**. External edits are picked up on the next step after a file operation or reload, not continuously; there is no filesystem watcher for instruction files in v1.
- Instructions from files are untrusted content. They never override the harness system prompt, policy, or explicit user instructions.

### Instruction guidance and offers

- **Missing `AGENTS.md`.** At project open (and when the project root chain has no `AGENTS.md` at any level from repo root to cwd), if no `CLAUDE.md` exists beside it, show a dismissible warning that the project has no agent instructions and offer **Write AGENTS.md**. Accepting starts a new visible session whose task is pinned to the bundled `writing-for-agents` skill and the target path; that session proposes the file/diff and writes only with normal permission/approval (nothing is auto-overwritten).
- **`CLAUDE.md` detected without `AGENTS.md`.** When `CLAUDE.md` exists where `AGENTS.md` is missing, show a warning explaining that Harutal does not read `CLAUDE.md`, with **Move to AGENTS.md** (explicit user confirmation renames the file; Harutal never reads its contents to generate instructions) or **Dismiss**. If both exist, no warning and `CLAUDE.md` is ignored. The move is never automatic; if the move fails, report the error and leave both files untouched.
- **Large `AGENTS.md`.** Any loaded `AGENTS.md` file larger than `instructions.large_file_warning_bytes` (default 16,384 bytes per file) triggers a warning naming the file, size, and estimated context cost, with **Rewrite AGENTS.md** opening a new visible session pinned to the bundled `writing-for-agents` skill. The session proposes a progressive-disclosure rewrite (short always-loaded map, detailed procedures moved to or linked from skills/docs) and applies it under normal permissions after user approval. The warning can be dismissed until that file changes.
- **New-session link.** The warning/offer records the originating session id and target path; the new session is a normal user session (not hidden, not a teammate) whose prompt names the pinned `writing-for-agents` skill and target path. Stop in the new session works like any other session.
- **Trust warning.** Omitting the trust warning is not allowed: project `AGENTS.md` is not loaded until the workspace is trusted (see Home and project layout), and the trust dialog warns that repository content can influence the agent.
