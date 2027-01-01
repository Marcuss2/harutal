# Config, home layout, and instructions (v1)

Implements [ADR 0005](../adr/0005-config-and-home-layout.md) with the v1 reductions in [ADR 0017](../adr/0017-v1-bootstrap-scope.md), image input in [ADR 0018](../adr/0018-v1-image-input.md), credential fallback in [ADR 0021](../adr/0021-credential-fallback.md), block-aware compaction in [ADR 0024](../adr/0024-block-aware-selfcompact.md) / [ADR 0025](../adr/0025-block-scoped-reasoning-and-reminders.md), stateful Responses in [ADR 0026](../adr/0026-stateful-responses.md), and corrections in [ADR 0027](../adr/0027-compaction-stateful-shell-credentials-corrections.md). Skills, Agent Plugins, trust ledgers, MCP config, and post-v1 instructions features are not part of v1; the post-v1 target remains in ADRs 0005, 0013, and 0014.

## Home and workspace layout

Linux roots follow XDG (`XDG_CONFIG_HOME`, `XDG_DATA_HOME`, `XDG_STATE_HOME`, `XDG_CACHE_HOME`); only absolute values are used, while unset, empty, or relative values fall back to the defaults below. There is no `--home`/`HARUTAL_HOME` override in v1.

```text
$XDG_CONFIG_HOME/harutal/          # default ~/.config/harutal
├── config.toml                    # all v1 settings; version = 1; no secrets
└── AGENTS.md                      # optional user-global instructions

$XDG_DATA_HOME/harutal/            # default ~/.local/share/harutal
├── credentials.toml               # fallback credential store when OS keychain is unavailable (0600)
└── sessions/<session-id>/
    ├── events.jsonl               # header + append-only events
    ├── session.lock               # single-writer lock
    └── blobs/<sha256>             # immutable user-image bytes (PNG/JPEG/WebP)

$XDG_STATE_HOME/harutal/           # default ~/.local/state/harutal
└── logs/                          # redacted local diagnostics

$XDG_CACHE_HOME/harutal/           # default ~/.cache/harutal
└── models.json                    # rebuildable discovery cache
```

Workspace integration is only `AGENTS.md` plus an optional `AGENTS.local.md` beside it. Harutal never creates or reads a workspace `.harutal/`, `.harutal.toml`, `.agents/`, or project config/agent files in v1. No project data is written into the repository.

## Config precedence and edits

| Layer | Location | Notes |
|---|---|---|
| Built-in defaults | compiled schema | Every setting has a default |
| User config | `$XDG_CONFIG_HOME/harutal/config.toml` | GUI's only write target |
| Model discovery | `$XDG_CACHE_HOME/harutal/models.json` | Rebuildable defaults; never overrides config |

- Every value resolves to a provenance shown in the GUI: `default`, `discovered`, or `user`. Model capability resolution is field-level: conservative fallback < discovered metadata < user override. "Reset to default" removes the user key rather than writing the default value.
- Unknown keys are preserved by GUI writes and surfaced as diagnostics; they are never silently dropped.
- `version` is mandatory and must be `1`. A file with a newer/unknown version is opened read-only with an error; lossless migrations are added only when the format changes.
- GUI writes use `toml_edit` so comments, key order, and unknown keys survive. Writes are atomic: temporary file in the same directory, fsync, rename, fsync directory. Validation errors block only the affected save.
- Settings changed mid-conversation apply to the next model request; the in-flight request keeps its snapshot. Prefix-affecting changes (model, protocol, system prompt, tools, reasoning) log a warning and invalidate provider reasoning items from the old origin. The GUI warns when the user changes model/protocol mid-session.
- All v1 settings are live for the next request; there are no restart-only settings.

## `config.toml` (v1 schema)

```toml
version = 1

[agent]
provider = "openai"                 # key in [providers]
model = "accounts/fireworks/models/deepseek-v4p1-flash-1214" # wire model id (optional; unset by default until configured)
reasoning = "medium"                # optional; omit or "" to use the model default
system_prompt = "You are a careful coding agent working in the current workspace."
output_limit_tokens = 128000        # requested output per request; also compaction reserve O
max_steps_per_turn = 100

[permissions]
mode = "workspace-write"            # read-only | workspace-write | danger-full-access

[compaction]
auto = true
reminder_ratio = 0.40               # soft reminder; ratio of native window W (0..1) or exact token integer
hard_push_ratio = 0.50              # harsher reminder; ratio of W or exact token integer
enforce_ratio = 0.60                # enforcement tier; ratio of W or exact token integer
complete_ratio = 0.80               # triggers host complete summary; ratio of W or exact token integer
retain_ratio = 0.20                 # recent tail kept verbatim by complete summary (of projected chars)
safety_margin_tokens = 2048         # B in E = max(0, W - O - B)
max_summary_chars = 128000          # exact Unicode character cap for summaries
reminder_interval_tokens = 50000    # min new input tokens before the same reminder tier repeats (0 = every due request)

[limits]
program_timeout_ms = 300000
max_timeout_ms = 600000
max_output_bytes = 67108864         # program logs + result
max_memory_mb = 512
max_tool_calls = 2048
shell_timeout_ms = 300000
max_shell_output_bytes = 1048576
shell_priority = "low"              # low | normal; low runs shell.exec child process groups at nice +10 and Linux best-effort I/O priority 7 (ADR 0048)
max_image_bytes = 10485760              # per user image (PNG/JPEG/WebP)
max_images_per_message = 8
max_message_image_bytes = 20971520      # total raw image bytes per user message

[providers.openai]
display_name = "OpenAI"
base_url = "https://api.openai.com/v1"
api = "responses"                   # responses | chat_completions
response_state = "stateful"        # autodetect (default) | stateless | stateful; Responses only, recommended for media-heavy use
prompt_cache_key = true            # false (default) | true; send the session id as prompt_cache_key (ADR 0033)
credential = "credential:openai"    # or "env:OPENAI_API_KEY"; resolved only in the host
timeout_ms = 600000
max_retries = 3

[providers.openai.models."gpt-5.2"]
# Optional user overrides. Omitted capabilities come from discovery or fallback; no bundled catalog.
display_name = "GPT-5.2"            # optional local alias; never sent on the wire, defaults to the wire id's last `/` segment
context_window = 1000000            # fallback is 1,000,000; windows below 1M warn
max_output_tokens = 128000
tool_calling = true
image_input = true

[providers.openai.models."gpt-5.2".reasoning]
supported = true
levels = ["none", "low", "medium", "high", "xhigh"]   # ordered
default = "medium"
```

### Field semantics

- **Agent:** `provider` and `model` select the route; `reasoning` is optional and must be one of the model's `levels`. `system_prompt` is the user agent prompt (not the harness instructions or `AGENTS.md`). `output_limit_tokens` is the requested output reserve `O`; it is clamped to `max_output_tokens` and must be > 0. `max_steps_per_turn` ends the turn with reason `limit` when reached.
- **Permissions:** one session-wide mode; see [security.md](security.md) and [tools.md](tools.md).
- **Compaction:** validated `CompactionThresholds` accepting either finite ratios in `(0, 1)` of native context window `W` (`CompactionThreshold::Ratio`) or exact positive `u64` token counts (`CompactionThreshold::Tokens`) for `reminder_ratio`, `hard_push_ratio`, `enforce_ratio`, and `complete_ratio` (with `retain_ratio` strictly a `Ratio` in `(0, 1)`). Thresholds must increase strictly in order (including when resolved against the active model's `W` for mixed ratio/token configs), and resolved token triggers are capped to live input budget `E = max(0, W - O - B)` with a visible warning whenever a threshold exceeds `E`; the Settings budget preview names capped/collapsed tiers and each limit's provenance. Windows below 1,000,000 are allowed and show a visible warning. A zero input budget shows a recovery hint, top-bar alert, and pre-send composer warning but never blocks or clamps deliberate settings automatically. See [agent-runtime.md](agent-runtime.md).
- **Limits:** program timeout defaults/caps (`Duration`); worker output and memory caps; tool-call cap; shell timeout/output caps; `shell_priority` (`ShellPriority` enum: `low` (default) | `normal`) for `shell.exec` scheduling; image byte/count and per-message caps. Values above hard ceilings are rejected in the GUI. Image defaults are 10 MiB per image, 8 images per message, and 20 MiB raw images per message (no approximate per-image token estimate).
- **Provider:** `base_url` is a validated `BaseUrl` (HTTP(S) `url::Url`, trailing slash normalized once on construction, URL userinfo rejected so credentials stay out of config and request headers); `api` is explicit; `response_state` is `autodetect` (default since ADR 0031), `stateless`, or `stateful`; `stateful` is accepted only with `api = "responses"` and `autodetect` is inert for Chat Completions (which is always stateless); `autodetect` starts stateful, probes with a synthetic nonexistent `previous_response_id` before the first stateful request to catch silent ignores and cache a positive `stateful` or `stateless` result, falls back to stateless once after an explicit `store`/`previous_response_id` unsupported rejection or a detected expiry, caches that per route (provider/model/base URL/api) in the rebuildable `$XDG_CACHE_HOME/harutal/response_state.json`, and emits a retention/privacy warning while the chain is stateful (ADR 0026, ADR 0031, ADR 0037, ADR 0038); explicit `stateful` probes unless a positive cache entry exists and fails the turn on an ignored or unsupported probe; explicit `stateless` and Chat Completions never probe and never send `store: true` or `previous_response_id`; `prompt_cache_key` is a boolean (default `false`) that sends the session id as `prompt_cache_key` on every request for providers that document prefix-cache support (ADR 0033); an OpenCode inference `base_url` (`https://opencode.ai/inference` or `/inference/go`) automatically gets the `x-opencode-session` and Harutal user-agent headers with no setting (ADR 0039); `credential` is a typed `CredentialRef` (`KeychainOrFallback(CredentialName)` | `EnvVar(EnvVarName)`) resolving to a `secrecy::SecretString` (zeroized, `[REDACTED]` `Debug`, explicit `.expose_secret()`); `timeout_ms` (`Duration`) applies to connect/read/total request; `max_retries` is 0–10 (default 3).
- **Models:** `models.<id>` entries are user overrides only. `display_name` is an optional local display alias (default: the wire model id's final `/` segment, so `accounts/fireworks/models/deepseek-v4p1` shows as `deepseek-v4p1`); it is shown in Settings and the model selector, survives refresh/discovery, is never sent on the wire, and never affects capability resolution (ADR 0004). `context_window` and `max_output_tokens` accept positive 64-bit integers (`NonZeroU64`); a configured or discovered `context_window` below 1,000,000 is allowed but shows a visible warning and recomputed thresholds; `tool_calling` must be true in v1 (code mode requires function tools; false is rejected at validation with a clear diagnostic); `image_input` is a boolean user override (default off for unknown models, enabling the composer's image attachments). `reasoning_replay` is a `ReasoningReplayRequirement` enum (`none` | `reasoning_content` | `tool_call_signature`) selecting pre-HTTP validation for routes that require a carrier during thinking-with-tools or current-turn tool calling; it defaults to `none`, never gates sending stored replay items, and is never inferred from names. `reasoning` is a typed `ReasoningCapability` enum (`Unsupported` | `Supported { levels: Vec<ReasoningLevel>, default: Option<ReasoningLevel> }` enforcing non-empty unique `levels` and `default ∈ levels`). Missing fields fall back to discovery or defaults: 1,000,000 context baseline, 128,000 max output, reasoning off, replay requirement `none`, tool calling on, image input off.
- **Discovery:** explicit `Refresh models` opens the searchable model picker dialog and calls `GET {base_url}/models`, following `has_more`/`after` pagination within the shared 4 MiB/5,000-model/50-page caps; recognized fields (including explicit image-modality metadata) prefill the editor with provenance `discovered`; only models picked in the dialog are written as config entries; user overrides always win. No provider-specific adapter and no automatic polling in v1.

## Model resolution and provenance

`harutal-config` plus `harutal-llm` resolve each capability field as:

```text
conservative fallback  <  discovered metadata (models.json)  <  user override (config.toml)
```

Each resolved field records its source. Fallback values are clearly labelled `default` (not discovered). A discovered field never overwrites a user override; if the endpoint stops reporting a discovered field, the fallback applies again unless the user overrode it.

## Credentials

- Persistent credentials are referenced as `credential:<name>`. The OS keychain (service `harutal`, account `<name>`) is the preferred store; a present fallback-file entry at `$XDG_DATA_HOME/harutal/credentials.toml` (default `~/.local/share/harutal/credentials.toml`; `version = 1`, `[credentials]` map, mode `0600`) is the latest explicit save and takes precedence until a later successful keychain save removes it. Saves write to the OS keychain when usable, otherwise to the fallback file; a keychain write failure falls back only if the file write succeeds. A successful keychain save deletes any same-name fallback entry (cleanup failure is reported and retried on the next save); a fallback save cannot delete an unreachable keychain entry. If neither store has the entry, resolution fails with a typed error (ADR 0021/0027).
- The fallback file is unencrypted and relies on user-account/file permissions (processes running as the user, and root, can read it). It is written atomically with temp files opened at mode `0600` via `OpenOptionsExt::mode(0o600)` and `O_CREAT|O_EXCL` (never umask + `chmod`), fsynced, renamed, and directory-fsynced; symlinks and group/other permissions are refused. The GUI shows the effective source (`keychain`, `file`, or `env`), the fallback path, a host-generated masked preview, and a visible warning when the file is used; after a save it reports the destination (keychain or fallback file) and any stale-fallback cleanup result. Clearing a credential removes Harutal-owned entries from both stores. File tools must deny reading or writing the credentials file; an approved shell command running as the user can still technically access user files.
- Explicit `env:<VAR>` references are an intentional user-selected source. They are resolved only in the host at use time and reported as that source; there is no automatic environment fallback. In the Settings GUI, users toggle a "Use environment variable" checkbox that displays the deterministically derived variable name `<PROVIDER_ID_UPPER_SNAKE>_API_KEY` (e.g. `fireworks-nexus` → `FIREWORKS_NEXUS_API_KEY`); leaving it unchecked uses a direct write-only API key stored under `credential:<provider_id>`. Existing custom `env:<VAR>` entries in `config.toml` remain respected on load. Changing the checkbox changes only the reference: it does not delete an older keychain or fallback-file copy, and a later save under `credential:<name>` may leave the other store's copy until a successful keychain save cleans it up.
- The GUI's API key field is write-only: saved values show a host-generated masked preview (configured, source, last 4 characters/length) and are never read back into the UI. Typing replaces the effective value; a successful keychain save removes any same-name fallback entry (with cleanup failure surfaced and retried), while a fallback-file save cannot remove an unreachable keychain entry. A clear action deletes Harutal-owned entries from both stores only when Harutal owns them.
- Resolved credential values are redacted from logs, errors, tool results, and session events. Never write a secret into `config.toml` or a project file.

## Instructions: `AGENTS.md`

- **Chain:** `$XDG_CONFIG_HOME/harutal/AGENTS.md` (if present), then `AGENTS.md` in each directory from the workspace root down to the working directory (in v1 the working directory is the workspace root), plus a sibling `AGENTS.local.md` beside a project `AGENTS.md` if present.
- **Bound:** read at most 64 KiB total (4096 bytes per included file minimum may be truncated only at a line boundary; excess produces a visible warning naming the file). File input is bounded before allocation/UTF-8 processing, candidates open with `O_NOFOLLOW`, and symlinks/non-regular files are rejected with warnings instead of being read. Project instruction paths must remain within the canonical workspace, and the Harutal fallback credentials path is explicitly denied. Files must be valid UTF-8; invalid files produce a warning and are skipped. Missing files are normal.
- **Placement:** injected immediately **after** the system prompt and tools (`run_code` + generated SDK) as a host-pinned leading `<project-instructions>...</project-instructions>` context block (recorded durably in `instructions/snapshot` at session start; omitted when empty). It is project instructions and may direct the agent; model/tool output cannot modify it. On opening a session whose workspace supplies project instruction files, the GUI shows a non-blocking notice naming the loaded files.
- **No other instruction files:** `CLAUDE.md`, `.cursorrules`, `.agents/skills`, and Agent Plugins are not read or modified in v1. The post-v1 warning/rewrite and skill offers remain in ADRs 0005/0013.
- **Pinning and refresh on head replacement:** once `block 0` exists, the `AGENTS.md` snapshot stays pinned across normal steps so editing `AGENTS.md` on disk does not gratuitously bust the KV cache, invalidate `ProviderItem`s, or reset stateful chains mid-session. Whenever a committed compaction replaces the **first compactable unit** (`block 0` or the leading summary starting at `block 0`, via model `remove_block` with `from == "block 0"` or complete compaction covering `block 0`), the host re-reads the `AGENTS.md` chain from disk after commit; if its digest (`sha256`) changed (modified, added, or removed), it appends a new `instructions/snapshot` event and projection replaces the pinned block with the newer version (without changing `prompt_sha256` or invalidating untouched later blocks' `ProviderItem`s). Before `block 0` exists (e.g. a fresh session or retry after an errored initial turn with no block), disk changes are picked up on the next request.

## Tests

- XDG resolution (unset/empty/relative fallback, absolute overrides), layout paths, no project writes.
- TOML parse/round-trip preserving comments/unknown keys; validation failures; version/newer-version handling; atomic write failure leaves original intact.
- Precedence and provenance for defaults, discovery, and user overrides, including `image_input`, `response_state`, `limits.shell_priority` (`low` default, `normal` override, enum schema values, reset removes key), image limits, and the 1,000,000 context fallback; reset removes key.
- Compaction ratio validation ordering, sub-1M window warning with recomputed thresholds, and `response_state` validation/autodetect + stateful retention warning; the response-state detection cache round-trips both `stateless` and validated `stateful` results per provider/base URL/api and ignores corrupt or origin-mismatched entries; the preflight probe is not logged as a session request.
- Credential references: OS keychain preferred; unavailable/unsupported keychain or missing keychain entry falls back to 0600 `credentials.toml`; keychain save removes the fallback entry and cleanup failure is reported; a fallback entry overrides a stale keychain entry until a later keychain save; temp file opened at mode 0600; file permission/symlink rejection and atomic writes; source provenance and warning; missing in both stores typed error; explicit env resolution; write-only mask; redaction; no secrets in `config.toml`/logs/session events; file tools denied access to the credentials file.
- `AGENTS.md` chain order, local overlay, byte cap/truncation warning, invalid UTF-8 skip, placement right after system+tools (`instructions/snapshot`), pinning across normal mid-session edits, refresh when the first compactable unit is replaced, no `CLAUDE.md`/skills/plugins reads.
- State-to-view mapping of schema fields to GUI controls, including the per-model `display_name` alias (default falls to the wire-id tail, user alias wins, reset removes it, wire id unchanged).

## Post-v1: Skills layout & `[skills]` config (ADR 0005 / 0013 / 0023)

When `harutal-skills` is active, additional XDG paths are used (still zero `.harutal/` project files):

```text
$XDG_DATA_HOME/harutal/
├── skills/<name>/                    # Harutal-native global skills (read/write)
├── pending/skills/<suggestion-id>/
│   └── suggestion.json               # Pending suggestion (name, description, blocks, source session)
├── trash/skills/<trash-id>/          # Replaced or deleted skills (recoverable)
└── projects/trusted-workspaces.toml  # Revocable workspace trust ledger

$XDG_STATE_HOME/harutal/
├── skill-approvals.jsonl             # Approval / handoff / rejection ledger
└── skill-installs.jsonl              # SHA-pinned repo install ledger
```

Optional `[skills]` table in `config.toml`:

```toml
[skills]
agent_authoring = "suggest"  # suggest (default) | off
extra_paths = []             # additional read-only global skill directories
disabled = []                # disabled skill keys ("<scope>:<name>" or "<name>")
locked = []                  # locked/pinned skill keys

[[skills.repos]]
id = "owner/repo"
url = "https://github.com/owner/repo.git"
pinned_sha = "2e5809a..."
```

Roots and precedence (highest first): project `.agents/skills` (trust-gated, rank 100) > `extra_paths` (rank 200) > Data-root `skills/` (rank 300) > `~/.agents/skills` (rank 400) > `~/.skills` (rank 500) > bundled `writing-for-agents` (rank 600, read-only). External shared roots (`~/.agents/skills`, `~/.skills`, `extra_paths`) and bundled skills are read-only. `CLAUDE.md` is never read or loaded; presence is surfaced only as an app/workspace diagnostic in the Warnings drawer (ADR 0041).
