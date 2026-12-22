# Configuration, home layout, skills, and instructions

This spec implements ADR 0005. Research: [skills-agents-config.md](../research/skills-agents-config.md).

## Home and project layout

```text
~/.harutal/
├── config.toml              # user configuration; version = 1; no secrets
├── AGENTS.md                # user-global instructions
├── skills/                  # user skills (Agent Skills format)
│   └── <skill-name>/
│       ├── SKILL.md
│       ├── scripts/
│       ├── references/
│       └── assets/
├── agents/                  # named agent records, one TOML file per agent
│   └── <agent-name>.toml
├── prompts/                 # prompt files referenced by agents
│   └── <agent-name>.md
├── mcp.toml                 # MCP server definitions; credential references only
├── pending/                 # staged agent skill suggestions (host-owned)
│   └── skills/<suggestion-id>/{suggestion.json,bundle/}  # bundle only after acceptance
├── sessions/                # append-only source of truth
│   └── <session-id>/{meta.json,events.jsonl,blobs/}
├── cache/                   # rebuildable: models.json, search.sqlite, temp files
├── state/                   # GUI/trust state; not session authority
│   ├── gui.toml
│   ├── trusted-workspaces.toml
│   ├── skill-approvals.jsonl
│   └── skill-installs.jsonl  # Discover/install provenance and hashes
├── secrets/                 # fallback credential store (OS keychain is primary)
├── logs/                    # redacted local diagnostics
└── backups/                 # pre-migration and manual config backups
```

Project side:

```text
<project>/
├── AGENTS.md
├── AGENTS.local.md                  # optional untracked overlay
├── .agents/skills/<name>/SKILL.md   # cross-client project skills
└── .harutal/                        # optional, trusted workspaces only
    ├── config.toml
    ├── agents/<name>.toml
    ├── mcp.toml
    └── skills/<name>/SKILL.md
```

- **Home resolution:** explicit override (tests/portable profile) → `$HARUTAL_HOME` → `~/.harutal`. Blank environment values are ignored. The resolved path is shown in Settings.
- **Shared roots:** `~/.agents/skills` and `~/.agents/AGENTS.md` are read for cross-client compatibility. Harutal writes its own assets under `~/.harutal`.
- **Project trust:** the first time a workspace is opened, the GUI asks whether to trust it. Until trusted, project `AGENTS.md`, project `.harutal/` config/agents/MCP, and project skills are not loaded into the model context. The decision is stored in `state/trusted-workspaces.toml` and logged as a session event. Project MCP servers still require per-server approval even in a trusted workspace.
- **Source of truth:** TOML, Markdown, and JSONL. `cache/` is rebuildable; `state/` is convenience/trust state, not session history.

## Config files and precedence

| Layer | Location | Notes |
|---|---|---|
| Built-in defaults | compiled schema | Every setting has a default |
| User config | `~/.harutal/config.toml` | GUI's default write target |
| Project config | `<project>/.harutal/config.toml` | Trusted workspaces only |
| Named agent | `~/.harutal/agents/<name>.toml`, shadowed by `<project>/.harutal/agents/<name>.toml` | Agent-scoped fields |
| Session override | Logged in the session event log | Model, agent, reasoning, permission mode |

- Environment variables are not a general config layer. `HARUTAL_HOME` changes path resolution; secrets use `credential:<name>` or `env:<VAR>` references.
- Each resolved value carries provenance: `default`, `user`, `project`, `agent`, or `session`. "Reset to default" removes the key from the writable layer; defaults are never materialized into the file.
- Unknown keys are preserved on write and surfaced as diagnostics, not silently dropped.
- Every file has a mandatory `version` field. A file from a newer version is opened read-only; migrations run on read, back up the original, and are lossless.
- Model capability resolution is field-level: `default < catalog < discovered < user < project < agent < session`, plus non-layered `probed`/`observed` evidence. Only overrides are stored in TOML; discovery lives in the rebuildable `cache/models.json`. Unknown models default conservatively: 128,000 context, 16,384 output, text-only input, reasoning off, tool calling on (code mode requires it), structured output off. Every resolved field carries provenance in the GUI.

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

[paths]
# Optional overrides. Defaults are under ~/.harutal.
# sessions = "~/.harutal/sessions"
# cache = "~/.harutal/cache"
# logs = "~/.harutal/logs"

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
protected_paths = [".git", ".agents", ".harutal", ".aws", ".mcp.json", ".git/hooks", ".vscode", ".idea"]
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

[instructions]
max_bytes = 65536
max_source_bytes = 1048576
files = ["AGENTS.md"]
local_files = ["AGENTS.local.md"]
fallback_files = []          # e.g. ["CLAUDE.md"]; off by default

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
# User overrides only; omitted fields come from catalog/discovery/defaults.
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
# Host-side only; provider-hosted web search is not supported.
# Empty provider = tools.web.search is not registered; tools.web.fetch is still available.
search_provider = ""         # none (default) | tavily | searxng | perplexity | brave | exa | kagi | you | firecrawl | jina | ...
search_credential = ""       # credential ref for keyed providers; empty for SearXNG
searxng_base_url = ""        # user-supplied self-hosted SearXNG base URL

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

Agent files are loaded by name. A project agent with the same name shadows a user agent only in a trusted workspace. The agent editor in Settings writes these files through `toml_edit`. Capability claims (`context_window`, modalities, reasoning support) stay separate from run policy (`reasoning` selection, `output_limit`, `context_budget`).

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
- The config directory is watched with `notify` (debounced); a parse/validation error keeps the last-good config and never overwrites the broken file.
- Each schema field is marked **live** or **restart**. Live fields apply on the next request; restart fields show a pending-restart badge.
- Secrets are write-only in the GUI: saved keys show a masked preview and are never read back into an input field. The host generates the mask; the full value never reaches the view-model layer. The credential store is the OS keychain where available; `~/.harutal/secrets/` is an explicit, labelled weak fallback (0700/0600, never silent). `credential:<name>` and `env:<VAR>` references pin the source; an omitted reference defaults to keychain first, then environment, with the effective source shown in the GUI.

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
| 100 | Project native | `<project>/.harutal/skills` | Trusted workspace |
| 200 | Project shared | `<project>/.agents/skills` | Trusted workspace |
| 300 | User custom | `skills.extra_paths` | User config |
| 400 | User native | `~/.harutal/skills` | Always |
| 500 | User shared | `~/.agents/skills` | Always (read-only) |
| 600 | Bundled | packaged assets | Always |

- Discovery reads frontmatter only; the body is read on activation.
- Project skills override user skills by name; within a rank, first wins and a warning is logged for shadowed names.
- Monorepo support: when `skills.scan_ancestors` is true, scan from the working directory up to the project root, nearest directory first, then native before shared within a directory. Bounds: depth 6, at most 2,000 directories. Discovery skips `.git`, `node_modules`, and hidden staging directories.
- Flat `<name>.md` skills are not part of v1; directory bundles only. (Open question.)
- Discovery is watched at depth 1 per root (skill bundle add/remove, `SKILL.md` add/remove/change). Resource-subtree edits do not change the catalog. Missing roots are followed from the nearest existing ancestor.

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
- **No authoring before approval.** A suggestion starts no subagent and writes no skill content. The host validates the name and description, records the suggestion, and captures `snapshot_seq` plus a reproducible frozen projection of the suggesting agent's context at the suggestion point. Pending suggestions live at `~/.harutal/pending/skills/<suggestion-id>/suggestion.json` with name, edited description, provenance (agent/session/turn/step/model/timestamp), `snapshot_seq`, and state; no `bundle/` exists yet. Pending suggestions survive restarts and compaction and never depend on the transcript window. Clicking **Add as project skill** or **Add as global skill** is the approval that starts authoring.
- **Limits:** default maximum 3 suggestions per turn and 20 pending suggestions overall (`skills.max_suggestions_per_turn`, `skills.max_pending_suggestions`); exceeding either returns a typed `suggestion_limit` error. Duplicate name/description suggestions collapse to the existing pending item.
- **Editable fields:** name and description follow Agent Skills frontmatter rules (name 1–64 chars lowercase letters/digits/hyphens; description 1–1024 chars). The user can edit both in the widget before accepting; edits persist to `suggestion.json` and are passed verbatim to the authoring subagent. Invalid fields show an inline error and disable both Add buttons.
- **Acceptance:** clicking **Add as project skill** or **Add as global skill** is the approval to author and the explicit choice of destination: `~/.harutal/skills/<name>/` for global, or `<active-workspace>/.harutal/skills/<name>/` for project. Only then does the host spawn the internal `skill-author` subagent. The project button is disabled with a hover/tooltip explanation when there is no active project workspace, the workspace is untrusted, or the target store is unavailable; there is no default destination. The GUI **Stop** button cancels in-flight authoring at any moment: the target stays untouched, the pending suggestion remains, and the user can retry or reject. Cancellation is logged and never auto-retried.
- **Authoring subagent:** host-owned, internal (not a teammate, not on the task board, not messageable, cannot spawn agents). It gets the frozen snapshot at `snapshot_seq`, read-only access to the session log/blobs only up to `snapshot_seq`, read-only workspace and skills catalog access (including a same-name skill in the destination so it can update rather than duplicate), the approved name and description, and the bundled **`writing-for-agents`** skill as its pinned guide. Its only write access is `~/.harutal/pending/skills/<suggestion-id>/bundle/`; no live roots, config, memory, or session writes; no shell, network, MCP, or credentials. The host enforces this policy. `[skills] author_model = ""` inherits the suggesting agent's model when empty; the authoring work counts against the session budget and is logged.
- **Finish and promotion:** the subagent returns a complete Agent Skills bundle (`SKILL.md` plus optional `references/`, `scripts/`, `assets/`), merging updates into an existing same-name skill in the chosen store. The host validates frontmatter, name/directory match, paths/symlink safety, size limits, and supported file types; runs secret/content security scanning; and runs advisory lint. Validation, security, or policy failures block promotion, leave the target untouched, and show the error in the widget; the suggestion stays pending for retry or rejection. On success the host atomically promotes the bundle to the selected root with no second confirmation. If the destination already had that skill name, the accepted result replaces it and the prior version is retained in Trash/backups. `state/skill-approvals.jsonl` records suggestion id, target path/scope, bundle hash, previous hash when replacing, approver, and timestamp.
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
  - **Global skills** — user native `~/.harutal/skills`, user shared `~/.agents/skills`, custom `extra_paths`, and bundled skills. Each row shows name, description, source root, scope, status, and provenance; bundled rows carry a **Bundled** badge.
  - **Project skills** — trusted workspace roots (`.harutal/skills`, `.agents/skills`, ancestors when enabled). In an untrusted workspace the page explains why they are not loaded and offers trust.
  - **Discover Skills** — remote provider browser with provider tabs **Git Repos**, **ClawHub**, and **skills.sh**; search and refresh are explicit and only work when `skills.discover_network` is enabled (plus configured `skills.skill_repos`). Every install is scanned before activation, pinned to a bundle hash, and recorded in `state/skill-installs.jsonl`; refresh checks for updates without overwriting local edits, and old copies go to Trash/backups.
  - **Trash** — replaced or deleted user/project skills with restore and permanently-delete (confirmation required). Prior versions replaced by an accepted suggestion are restorable. Bundled skills are restored from the app.
- A visible **Pending** count/badge opens the pending queue, which lists unresolved suggestions with editable name/description, the same three buttons, and an authoring progress/error state after acceptance. Installed store rows use statuses Enabled, Disabled, Stale, Locked, and Archived; search matches names, descriptions, and tags.
- Actions on installed rows: enable/disable, reload, open folder, reveal in file manager, export, lock/pin, delete to Trash, restore, change invocation policy, and view lint/scan results. Hooks/plugin-provided skills can appear as read-only rows with provenance.
- Network discovery is off by default; no background fetch at startup. Provider responses are untrusted data. Install/quarantine records and content scans are mandatory.
- The UI mirrors the plugin manager layout: title, subtitle, top tabs, provider chips, status filter, search box, list, and a note that refresh/update checks do not replace local files and that backups/Trash use extra disk space.

### Bundled skills

- **`writing-for-agents` is required.** It is embedded, read-only, versioned with the app at lowest precedence (rank 600), and is the authoring subagent's pinned guide for every accepted suggestion, together with the approved name and description. The source asset is [crates/harutal-skills/bundled/writing-for-agents/SKILL.md](../../crates/harutal-skills/bundled/writing-for-agents/SKILL.md). The host always uses the bundled copy; a user skill of the same name does not replace it for authoring. Users can view/copy it to user skills but cannot edit the bundled asset.
- The remaining bundled set is deferred; no other bundled skills are fixed in this decision. No large bundled catalog.

### Future self-improvement loops

- A background post-turn review (Hermes-style) and a curator (usage tracking, stale/archive, optional consolidation) are deferred. If added, they may only create the same suggestion records (name and description) through the pending queue; they never spawn authoring, write skill roots, or auto-approve before the user accepts. Curator archival is recoverable via Trash; no automatic deletion. No background review or LLM consolidation runs by default.

## AGENTS.md

- Primary file name: `AGENTS.md`; local overlay: `AGENTS.local.md`. Fallback files (for example `CLAUDE.md`) are opt-in via `instructions.fallback_files` and default off.
- User-global chain: `~/.harutal/AGENTS.md`, then `~/.agents/AGENTS.md` if present. Identical content is deduplicated.
- Project chain: from the project root (nearest ancestor with `.git`, else cwd) down to the session cwd, broad to specific, loading `AGENTS.md` then `AGENTS.local.md` in each directory. Nested files below cwd are discovered when a file operation touches that directory.
- Injection: one durable user-role message with explicit `Instructions from: <path>` headers. More specific files appear later and take precedence. Literal `</system-reminder>` text in files is escaped so repository content cannot close the harness frame.
- Budget: 65,536 bytes per chain (user-global and project separately), 1 MiB per source file. Over budget, broader files are omitted before the most specific file is truncated, with a visible budget notice naming omitted/truncated paths.
- Refresh: touch-driven (successful file operations) plus session resume. The GUI offers "Reload instructions". External edits are picked up on the next step after a file operation or reload, not continuously. (Open question: add a watcher.)
- Instructions from files are untrusted content. They never override the harness system prompt, policy, or explicit user instructions.
