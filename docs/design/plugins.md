# Plugins and portable hooks

> **Post-v1 (not implemented in v1):** Agent Plugins 1.1, hooks, and workspace trust are deferred by [ADR 0017](../adr/0017-v1-bootstrap-scope.md). This document remains the target design for ADR 0014. In Harutal v1 the only project integration is `AGENTS.md`. References to “v1” inside this document mean the plugin feature's first release.

Implements [ADR 0014](../adr/0014-agent-plugins-and-hooks.md). Research: [agent-plugins-and-hooks.md](../research/agent-plugins-and-hooks.md). This is a post-v1 target design; the v1 specs in [skills-and-config.md](skills-and-config.md), [security.md](security.md), and [gui.md](gui.md) cover only the v1 subset. Skills discovery is post-v1 (ADRs 0005/0013); MCP transports are in [mcp.md](mcp.md).

## Roots and package discovery

Agent Plugins 1.1.0 packages are directories with `plugin.json` at their root. Harutal discovers them at:

- **Project:** `<workspace>/.agents/plugins/<plugin>/` — only when the workspace is trusted; the project `.agents/` tree is read-only to code-mode workers.
- **User:** `~/.agents/plugins/<plugin>/` — user-installed or user-managed packages.

Discovery is one level deep (immediate child directories containing `plugin.json`); symlinks are not followed. A plugin can be disabled in Settings, which removes all of its components from the catalog without touching its files. Harutal does not create plugin directories in projects and does not download/update packages automatically. Installing an update is an explicit user action; any content change invalidates hook approval.

## Package model and loading

1. **Manifest first.** Read `plugin.json`; validate the closed manifest against the supported schema identifier. v1 supports the `https://agent-plugins.org/schemas/1.1.0/plugin.schema.json` version. Unknown top-level fields are reported and ignored; any other schema violation rejects the plugin. Unsupported `$schema` versions reject the plugin. Schemas are compiled into Harutal and never fetched at load time.
2. **Fixed component locations.** Discover skills from immediate child directories of `skills/` that contain a regular `SKILL.md`; MCP definitions from `mcp.json`; hooks from `hooks.json`. Missing locations are not errors. A file at a fixed location with the wrong filesystem kind invalidates only that component.
3. **Version agreement.** `mcp.json` and `hooks.json` must declare the same Agent Plugins version as `plugin.json`; a mismatch invalidates only that component.
4. **Containment.** Resolve and verify every package path, command, argument, cwd, and symlink target stays inside the plugin root (or the allowed `PLUGIN_DATA` directory where the spec permits). Invalid entries are skipped/isolated as the spec requires.
5. **Failure isolation.** Invalid skills, MCP entries, or hook handlers do not prevent independently valid components from loading. Errors appear in the Plugins settings panel and diagnostics.
6. **Extensions.** Unknown extension namespaces are ignored without inspecting their contents. Harutal implements no extension namespaces in v1.
7. **Not supported.** The community `.agents/hooks.json` convention is not read; only `hooks.json` inside an Agent Plugins package at one of the roots above is recognized.

Component catalog changes use the existing skill/MCP catalog refresh rules. Package changes are announced as a catalog delta on the next model boundary, never by rewriting the active prompt prefix.

## Components

### Skills

Plugin skills are ordinary Agent Skills under `<plugin>/skills/<name>/SKILL.md`. They are read-only, tagged with plugin name/version/source, and ranked after direct skills in the same scope (post-v1 ranking; ADR 0005/0013). The Skills browser shows a **Plugin** badge and provenance; plugin skills cannot be edited in place. Copying a plugin skill to user/project skills is an explicit action.

### MCP servers

`mcp.json` entries map into the MCP manager. Harutal supports `stdio` and `streamable-http` entries; legacy `sse` entries are reported and skipped in v1. Mapping rules:

- Each server is a normal MCP server with canonical id derived from plugin name, server key, and origin scope; its discovered tools become `mcp__<server>__<tool>` bindings. Definition pinning and per-server approval apply as in [mcp.md](mcp.md), even in a trusted workspace.
- `command` is one executable token resolved relative to the plugin root or via platform executable search when bare; commands are never passed to a shell. `args`, `cwd`, and `env` follow the Agent Plugins containment/placeholder rules; `${PLUGIN_ROOT}` and `${PLUGIN_DATA}` are expanded only where permitted.
- `mcp.json` must not contain credentials or secrets. Harutal never injects its own credentials automatically; users may bind credential references to a server through Harutal's own MCP configuration where needed.
- Tool descriptions, schemas, annotations, and results remain untrusted external data. A changed server definition or tool hash requires re-approval.

### Hooks

## Hook configuration and approval

Settings:

```toml
[plugins]
enable_hooks = false                 # global opt-in; hooks never run while false
max_stop_continuations = 3           # per turn; Stop continuation budget
hook_timeout_ms = 30000              # per handler invocation
max_hook_output_bytes = 262144       # stdout cap before parse failure
max_hook_context_bytes = 8192        # per additional_context value
max_hook_context_per_turn_bytes = 16384
```

All fields are schema-defined and GUI-editable under Settings → Plugins. Hooks additionally require, for each plugin:

- the workspace to be trusted (project plugins only);
- `enable_hooks = true`;
- an explicit **Approve hooks** action for that plugin, stored in the State-root `plugin-approvals.jsonl` ledger. The approval is bound to a SHA-256 over `plugin.json`, `hooks.json`, each handler's resolved command/args, and the bytes of each bundled handler file (including referenced executables). Any change to those bytes or the schema requires re-approval; the previous approval is logged and invalidated.
- an available OS sandbox backend. If the sandbox is unavailable, hooks are disabled and the package's hooks are not executed (skills/MCP remain usable under their own rules).

Disabling hooks, disabling the plugin, removing trust, or changing the package stops future invocations; in-flight hooks are cancelled.

## Events and semantics

All five Agent Plugins 1.1.0 events are implemented for conformance; any one may return no opinion.

| Event | Harutal behavior |
|---|---|
| `SessionStart` | Runs once before the first model request of a new root session (not subagents or resumed session ids). Each handler's `additional_context` is appended as untrusted user-role hook context before the request. Failure is logged; the session proceeds. |
| `UserPromptSubmit` | Runs before a newly submitted external prompt is accepted/queued. Any successful `deny` prevents the submission (including attachments) and shows the reason; the user may disable the plugin/hooks to proceed. Handler failure/timeouts are treated as a denial (fail closed) with a visible reason. `additional_context` is attached to the submitted request as untrusted hook context. |
| `PreToolUse` | Runs for every host/MCP tool call the host mediates (including `run_code`-generated binding calls), after hard policy checks (protected paths, explicit user deny, disabled tools, sandbox constraints) and before discretionary approval/execution. Any `deny` blocks the call; `allow` is advisory only and never replaces Harutal approval in v1. Handler failure/timeout fails closed (call denied, reason logged). |
| `PostToolUse` | Runs after a completed tool result is committed, for the root and subagents. `additional_context` is appended for the next model request of the receiving agent; it cannot replace the result, retry the call, or force a new turn. Failure is logged and contributes nothing. |
| `Stop` | Runs when a root-agent response completes normally and would yield. A successful `continue` appends a hook-continuation event and starts another bounded model step with the reason as untrusted context. Cancelled/failed turns and subagents do not fire `Stop`. The user Stop button cancels hooks and continuations immediately. |

Event input/output shapes, handler input fields, and tool-profile objects follow Agent Plugins 1.1.0 §7.3 and its schema. Input JSON includes `hook_event_name`, `session_id` (Harutal session id), `cwd` (absolute workspace cwd), and the event-specific fields. Harutal supplies portable `tool_profile` objects when the call maps unambiguously to `mcp`, `shell`, `file.read`, `file.modify`, `web.fetch`, or `web.search`; otherwise the profile is omitted. Native tool names/inputs/results are Harutal's canonical names.

## Execution envelope

Each enabled, approved handler runs as a fresh subprocess per event occurrence:

- Executable resolved as one token; no shell, no shell expansion. `args` has `${PLUGIN_ROOT}` and `${PLUGIN_DATA}` expanded single-pass; placeholders are not expanded in `command`, env, or stdin.
- `PLUGIN_ROOT` = read-only plugin directory; `PLUGIN_DATA` = writable persistent directory under the Data root (`$XDG_DATA_HOME/harutal/plugin-data/<plugin-key>/`, created before launch). Environment is otherwise minimal and contains no host credentials or inherited secrets.
- Sandbox: same backend selection as shell/tools, with network off by default, read-only workspace and plugin root, writable only `PLUGIN_DATA`, bounded process count/CPU/memory, cwd = plugin root (per spec; the event input `cwd` carries the agent workspace). Network, if ever allowed by an explicit policy grant, follows the allowlist proxy; v1 UI has no hook network grant.
- stdin receives one UTF-8 JSON object; stdout is read up to `max_hook_output_bytes` and parsed as one JSON object or empty/whitespace only; stderr is logged (redacted, bounded). Nonzero exit, timeout, oversized output, invalid JSON, schema-invalid output, launch failure, or sandbox denial is an invocation failure with no portable result.
- Handlers across enabled plugins run with isolated processes and may overlap; Harutal does not rely on handler order. Some event outputs (context, decisions) are combined as the spec defines; any deny wins.
- Kill/cancel kills the process group/tree and discards partial output. Hook execution does not occur inside the Monty worker.

## Context handling and precedence

- `additional_context` is untrusted external text, escaped and framed with plugin/handler provenance, injected as a user-role runtime block (never system/developer). Per-contribution and per-turn caps apply; content beyond the cap is truncated/rejected with a warning, not silently injected.
- Hook context never grants permissions, alters system instructions, or counts as a user message for approval. Tool descriptions and outputs remain data.
- A PreToolUse `deny` always wins. `allow` is recorded but does not satisfy a required Harutal approval. Explicit user/policy denies and sandbox denials are evaluated before hooks and cannot be overridden. Changing this to let `allow` satisfy discretionary approvals requires a future explicit user setting.
- `UserPromptSubmit` denial blocks the submission with a visible hook reason; no model call is made. Existing session history is untouched.
- `Stop` `continue` requests are capped by `max_stop_continuations` per turn; each continuation is a new step with normal budgets, logged with hook provenance, and interruptible by Stop. Excess continue requests are ignored with a logged warning.

## Audit, GUI, and errors

- Ledger `plugin-approvals.jsonl` under the State root records plugin id/path/scope, package hash, approval kind (`hooks`), approver, timestamp, and revocation/invalidations.
- Each invocation appends a `hook/event` session event: plugin id/source, event name, handler digest, outcome (`context`, `no_opinion`, `allow`, `deny`, `continue`), reason, context size/digest, duration, and failure class. Context text is retained as a logged user-role block; secrets never enter hook env or logs.
- Settings → Plugins lists packages (user/project), manifest version, components and their approval states, enable/disable, re-scan, open folder for user packages, and an **Approve hooks** / **Revoke** control. A review dialog shows each handler's event, command/args, hash, and the warning that handlers execute arbitrary code. A visible badge shows when hooks are globally disabled or no sandbox is available.
- Project trust dialog mentions when the workspace contains `.agents/plugins` with MCP or hook components; trust never auto-enables hooks.
- Hook failure notices are inline and actionable (retry applies only to a new event occurrence; the failed tool/prompt remains denied as described). No silent fallback to unsandboxed execution.

## Tests

Manifest validation/rejection, schema version mismatch, component failure isolation, path containment, one-level discovery, package hash invalidation, project trust gating, hook approval/revocation, all five events' outputs, fail-closed PreToolUse/UserPromptSubmit failures, denied-vs-allowed precedence, context escaping/caps/untrusted role, executable resolution and no-shell launch, env minimalism/no credentials, `PLUGIN_ROOT`/`PLUGIN_DATA` expansion and containment, timeouts/output caps, Stop cancellation killing process trees, Stop-continuation cap, and no hooks when sandbox unavailable.
