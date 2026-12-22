# Agent Plugins, `.agents`, and hooks

> **Decision update (2026-12-22):** Adopted in [ADR 0014](../adr/0014-agent-plugins-and-hooks.md). Harutal uses Agent Plugins 1.1.0 packages under project `.agents/plugins` (trusted workspaces only) and user `~/.agents/plugins`, plus standalone project skills in `.agents/skills`; there is no `.harutal/` project directory and no `.harutal.toml`. Hooks support all five events behind global `plugins.enable_hooks = false`, explicit per-plugin hash-pinned approval, trusted-workspace gating, and a fresh sandboxed handler process per event; hook `deny` wins and `allow` is advisory in v1. Project config/named agents are not provided. See [design/plugins.md](../design/plugins.md).

- **Accessed:** 2026-12-22
- **Scope:** what the existing `.agents` conventions actually specify, whether they include hooks, what supporting those hooks requires, and how Harutal should relate to them. Related: [skills-agents-config.md](skills-agents-config.md), [security-sandboxing.md](security-sandboxing.md), [mcp-integration.md](mcp-integration.md), [ADR 0005](../adr/0005-config-and-home-layout.md), [ADR 0008](../adr/0008-security-and-sandboxing.md).
- **Rule followed:** specification text is authoritative over vendor summaries and community adapters.

## Summary

- **Agent Skills** defines the `SKILL.md` bundle format. It does **not** define a `.agents/` directory layout or hooks. `.agents/skills` is a widely adopted cross-client convention, not a mandated location ([Agent Skills specification](https://agentskills.io/specification); [client implementation guide](https://agentskills.io/client-implementation/adding-skills-support)).
- **Agent Plugins 1.1.0** is the published vendor-neutral package format for skills, MCP servers, and hooks. A plugin root has `plugin.json` plus fixed optional components `skills/`, `mcp.json`, and `hooks.json` ([specification](https://agent-plugins.org/specification); [README](https://github.com/agentplugins/agent-plugins-spec)). Version 1.1 adds portable hooks to the skills/MCP package format from 1.0.
- **The Agent Plugins specification leaves installation, discovery, permissions, trust, and sandboxing to clients.** Its worked path example is `~/.agents/plugins/<plugin>`, with plugin data under `~/.agents/plugins/data/<plugin>`, but that is an example, not a mandated install root ([spec §9.1](https://agent-plugins.org/specification#91-subprocess-environment)).
- **Hooks are supported in the standard and are feasible for Harutal**, but they are executable code at five lifecycle points, including `PreToolUse` allow/deny and `Stop` continuation. Harutal must make them opt-in, content-pinned, policy-bounded, and sandboxed; the spec does not provide those controls.
- **Project layout direction:** project skills belong in `<project>/.agents/skills/<name>/SKILL.md`. Portable project plugins belong in `<project>/.agents/plugins/<plugin>/`. Hoisting a Harutal-only `.harutal/` directory into every project is unnecessary; if a Harutal-specific project config layer remains, it should be a single explicitly created file, not a default directory (open question).
- **Community `.agents/hooks.json` files** (Claude-style hook objects used by third-party adapters) are not the Agent Plugins format. Harutal should not implement that as a second specification; it can read only Agent Plugins packages.
- **`tools.web.fetch` remains mandatory and host-side.** Provider-hosted search is not a substitute (see [web-search-providers.md](web-search-providers.md)).

## 1. What exists

### 1.1 Agent Skills

- Canonical format: a directory with `SKILL.md` (YAML frontmatter + Markdown) and optional `scripts/`, `references/`, `assets/` ([specification](https://agentskills.io/specification)).
- Required frontmatter: `name` (lowercase kebab-case, matches directory) and `description`. Optional standard fields include `license`, `compatibility`, `metadata`, and experimental `allowed-tools` (informational only in Harutal; policy remains host-owned).
- The spec calls progressive disclosure: catalog (name + description) at startup, `SKILL.md` body when selected, resources on demand ([specification § Progressive disclosure](https://agentskills.io/specification)).
- The spec does not mandate where skills live. The client guide recommends the client-native path and the cross-client convention `.agents/skills/`, at both project and user scope ([client guide § Where to scan](https://agentskills.io/client-implementation/adding-skills-support)).
- No MCP, hooks, plugin manifest, or trust model is defined by Agent Skills.

### 1.2 Agent Plugins 1.1.0

Agent Plugins 1.1.0 is published under LF Projects governance with an initial TSC including maintainers from Amazon, Cursor, Microsoft, OpenAI, and Vercel ([README](https://github.com/agentplugins/agent-plugins-spec); [agent-plugins.org](https://agent-plugins.org)).

**Package model.** One directory is one plugin:

```text
my-plugin/
|-- plugin.json                 # required, closed manifest
|-- skills/<name>/SKILL.md      # optional; immediate child directories only
|-- mcp.json                    # optional; MCP server definitions
|-- hooks.json                  # optional; hook handlers
|-- hooks/                      # optional; conventional handler location
|-- assets/                     # optional; portable icon/assets
|-- <extension-namespace>/      # optional; client extension data
```

- Required manifest fields: `$schema` identifying the Agent Plugins version and `name`; metadata fields include `displayName`, `version`, `description`, `author`, `homepage`, `repository`, `license`, `privacyPolicyUrl`, `termsOfServiceUrl`, `keywords` ([spec §5](https://agent-plugins.org/specification#5-manifest)).
- Unknown top-level manifest fields are reported and ignored; any other schema violation rejects the whole plugin. Missing component locations are not errors; an invalid component is isolated so independently valid components still load ([spec §6](https://agent-plugins.org/specification#6-component-discovery); [spec §11.3](https://agent-plugins.org/specification#113-unsupported-components-and-failures)).
- `plugin.json`, `mcp.json`, and `hooks.json` must agree on the `$schema` version. Clients must not retrieve schemas at load time; unsupported versions are rejected ([spec §10](https://agent-plugins.org/specification#10-versioning)).
- Package paths and plugin-relative commands/cwd must stay within the plugin root; the spec requires path containment checks ([spec §4.1](https://agent-plugins.org/specification#41-general-requirements)).
- Clients may support components incrementally (a skills-only client is conformant), but a client **that supports hooks must implement all five hook events** ([spec §11.1-11.2](https://agent-plugins.org/specification#11-client-conformance)).
- Installation root is client-defined. The specification's example loads `devtools` from `/home/alex/.agents/plugins/devtools` and assigns data `/home/alex/.agents/plugins/data/devtools`; the spec docs repeatedly leave installation/distribution to clients ([spec §9.1](https://agent-plugins.org/specification#91-subprocess-environment); [Agent Plugins overview](https://agent-plugins.org)).
- Extensions are namespaced on the reverse-domain model; unimplemented namespaces must be ignored without inspecting contents. A client may define its own extension namespace, but should not rely on it for portable behavior ([spec §8](https://agent-plugins.org/specification#8-extensions)).

### 1.3 Community `.agents/hooks.json`

- Several third-party adapters map `.agents/hooks.json` (project or user scope) to Claude Code's hooks JSON schema, sometimes with `.agents/hook.json` registration. Example: [agent-harness-adapter hooks-file reference](https://six5536.github.io/agent-harness-adapter/reference/hooks-file).
- This is **not** the Agent Plugins format: Agent Plugins puts `hooks.json` at a plugin root with its own `$schema` and handler schema, and hooks live alongside a plugin manifest.
- Harutal should not claim support for arbitrary community `.agents/hooks.json` conventions; one well-specified loader is enough for v1.

## 2. Portable hooks contract

Source: [Agent Plugins 1.1.0 §7.3](https://agent-plugins.org/specification#73-hooks) and [Hooks guide](https://agent-plugins.org/plugin-authors/hooks).

### 2.1 Events

| Event | When | Handler output |
|---|---|---|
| `SessionStart` | Once before the first model request of a new root agent session; not for subagent sessions or resuming the same session id | `additional_context` |
| `UserPromptSubmit` | Before a newly submitted external request is processed, including follow-up and programmatic submissions; covers requests to a subagent where the client controls delivery | `additional_context`, or `decision: "deny"` with `reason` |
| `PreToolUse` | For root-agent and subagent tool calls the client can intercept, before execution or discretionary permission requests | `decision: "allow"`, or `decision: "deny"` with `reason` |
| `PostToolUse` | For mediated root/subagent tool calls after a completed result, including error results; not for denied calls | `additional_context` |
| `Stop` | When the root agent completes a response normally and would yield; not for subagents, cancellation, interruption, or failure | `decision: "continue"` with `reason` |

Inputs include `hook_event_name`, `session_id`, `cwd`, and event-specific fields (`prompt`, `tool_name`, `tool_input`, `tool_result`, `continuation_active`). `PreToolUse`/`PostToolUse` may include a portable `tool_profile`: `mcp`, `shell`, `file.read`, `file.modify`, `web.fetch`, or `web.search` ([spec §7.3.6](https://agent-plugins.org/specification#736-tool-profiles)).

### 2.2 Execution

- `hooks.json` has `$schema` and `hooks`; each event maps to a nonempty array of handlers. A handler is a closed object: `command` (single executable token, bare or `./`-relative to plugin root), optional `args[]`, optional `extensions`.
- Each invocation starts a fresh process in the plugin root. `${PLUGIN_ROOT}` and `${PLUGIN_DATA}` are expanded in `args` (and in MCP `args`, configured `env` values, and `cwd`), single-pass and non-recursive. The client supplies `PLUGIN_ROOT` and `PLUGIN_DATA` env vars; `PLUGIN_DATA` is persistent writable client-managed state.
- One JSON object is written to stdin and stdin is closed. Exit status 0 returns either nothing/whitespace (no opinion) or one JSON object with allowed fields. Nonzero exit, invalid output, launch failure, or exceeded client limits is an invocation failure (no portable result).
- Handlers for one event occurrence run across all enabled plugins; they may run concurrently and their order is not guaranteed. Handler failures cannot turn a successful denial into an allow. Clients may limit continuations.
- Failure effects vary by event: `SessionStart`/`PostToolUse` failures normally do not block; `UserPromptSubmit` failure may cause the client to prevent the request; `PreToolUse` failure may cause denial; `Stop` failure contributes no decision/continuation.

### 2.3 What the spec does not define

- Trust, approval, sandboxing, credentials, environment policy, network access, handler timeouts/limits, and result size caps are client-owned.
- The spec says headers/env values are visible package data and plugins must not embed credentials or secrets in headers/args/env. It defines no credential-reference or OAuth mechanism for plugin components.
- Installation/distribution/discovery roots are client-owned. The spec notes that distribution, installation, permissions, and UX remain with each client.

## 3. Security and trust analysis

- A hook is **arbitrary executable code**. It runs on the host in the harness's execution context unless the client isolates it. It sees tool inputs/results, can deny calls, can contribute context, and with `Stop` can request another agent continuation.
- A repository-provided plugin can therefore escalate from untrusted repo content to local execution if a user trusts the repo or approves a plugin without understanding hooks. Project trust alone must not automatically run hooks.
- `additional_context` is untrusted model input; it must not become system/developer instructions or policy. `PreToolUse` decisions must not override Harutal deny rules, sandbox rules, or mandatory approval.
- `Stop` continuation can loop or burn budget; it must be bounded and must never block the user's Stop button or cancellation.
- Harutal's existing rules apply: OS sandbox for untrusted processes, no network by default, credentials never passed to plugin processes, no silent execution, content-hash approvals, protected `.agents`/`.git` paths, redacted logs ([ADR 0008](../adr/0008-security-and-sandboxing.md); [security.md](../design/security.md)).
- If no sandbox backend is available, hook execution should be unavailable (fail closed), not silently unsandboxed.

## 4. Recommended Harutal integration (proposed; decisions open)

1. **Discovery roots.** Project root is `<project>/.agents`, trust-gated. Standalone skills: `.agents/skills/`. Portable plugins: `.agents/plugins/<plugin>/` (and any explicitly configured roots). User roots: Harutal-native user skills under XDG data, `~/.agents/skills`, `~/.skills`, and `~/.agents/plugins`. Do not write a `.harutal/` directory into projects; keep any Harutal-only project config in an explicit single file if needed.
2. **Precedence.** Direct project `.agents/skills` > project plugin-bundled skills > user-native skills > `~/.agents/skills` > `~/.skills` > plugin skills at user scope (or equivalent deterministic order to be finalized); project wins over user. Warn on shadowing. Plugin-skill names should not be merged; identify plugin provenance in the GUI/browser.
3. **One loader.** Parse `plugin.json` first with strict schema validation and version selection; then independently discover supported components with the spec's error isolation. Report unsupported components without rejecting valid ones. Ignore unknown extensions.
4. **Component approvals.** A plugin's install is an explicit user action. Project plugins require a trusted workspace; MCP servers in `mcp.json` still follow per-server approval; hooks require a separate, explicit hook approval bound to a hash of `plugin.json`, `hooks.json`, and handler bytes. Any change requires re-approval.
5. **Hook runtime.** Opt-in, default off or ask. Run each handler under the Harutal OS sandbox with no network by default, read-only plugin root and workspace reads as required, private writable `PLUGIN_DATA`, minimal env with no credentials, and time/output limits. Fresh process per invocation, as the spec defines. Never inherit host secrets.
6. **Policy semantics.** Hook `deny` always wins. Hook `allow` may satisfy only a discretionary permission request; it never overrides user/org policy, sandbox denial, or a required explicit approval. Hook context is a capped, escaped user-role block. Stop continuations are bounded by a user-visible continuation budget and halted by Stop/cancellation.
7. **Hooks scope.** If supported, implement all five events to claim hook conformance. Because hooks add a large execution/approval surface, the v1 question is whether to support all five behind an explicit setting or ship skills + MCP first and defer hooks (still permitted incremental adoption under the Agent Plugins spec).
8. **MCP mapping.** Plugin `mcp.json` stdio/HTTP entries map through Harutal's MCP manager and policy. The plugin spec allows `env`/`headers` literals but forbids secrets; user credential references are supplied by Harutal's own configuration when needed.
9. **Plugin data.** Choose between `~/.agents/plugins/data/<plugin>` (matching the spec example) and an XDG data directory; keep it writable only to the hook/MCP subprocess and persistent across updates.
10. **Hooks in code mode.** Hooks remain host lifecycle extensions, not tools exposed to `run_code`; the code worker still talks only to the host broker. Hook handlers never run inside the Monty worker.

## 5. Open questions

1. Support Agent Plugins 1.1 in v1: full hooks or skills + MCP first? If hooks, default off/ask and what global setting gates them?
2. Per-plugin approval granularity for hooks: one approval covering all handlers or per-handler approvals; how to present hash/model changes to the user?
3. Hook sandbox read scope: workspace read-only, read-write in trusted workspaces, or no workspace access except explicit plugin input? Recommended: workspace read-only; `PLUGIN_DATA` writable only.
4. `Stop` continuation limit and whether hook continuations consume normal session/turn budgets; should the user see a hook-triggered continuation marker?
5. Plugin install roots: `~/.agents/plugins`, Harutal-native XDG data, or both? Do project plugins live in `.agents/plugins` only?
6. Project Harutal-only config location: none, explicit `.harutal.toml`, or another file; and whether named project agents live there.
7. User skill precedence for `~/.skills` relative to `~/.agents/skills` and Harutal-native skills; read-only status and trust.
8. Version support policy for Agent Plugins (`$schema` versions) and whether to accept future component types by ignoring them.

## Sources

All URLs accessed **2026-12-22**.

- [Agent Skills specification](https://agentskills.io/specification) — `SKILL.md` format, frontmatter, progressive disclosure, validation.
- [Agent Skills client implementation guide](https://agentskills.io/client-implementation/adding-skills-support) — discovery, `.agents/skills/` convention, trust considerations, lenient loading.
- [Agent Plugins specification 1.1.0](https://agent-plugins.org/specification) / [raw spec](https://raw.githubusercontent.com/agentplugins/agent-plugins-spec/main/spec/1.1.0.md) — package model, manifest, component discovery, hooks, env expansion, versioning, client conformance.
- [Agent Plugins README](https://github.com/agentplugins/agent-plugins-spec) and [agent-plugins.org](https://agent-plugins.org) — scope, governance, package overview, install/client ownership.
- [Agent Plugins hooks guide](https://agent-plugins.org/plugin-authors/hooks) — event contracts, handler I/O, tool profiles, failure semantics.
- [Agent Plugins loading and discovery guide](https://agent-plugins.org/client-implementers/loading-and-discovery) — manifest-first loading and failure boundaries.
- [agent-harness-adapter `.agents/hooks.json` reference](https://six5536.github.io/agent-harness-adapter/reference/hooks-file) — non-normative community convention using Claude-style hooks.
- [Tuff hooks primitive](https://tuffcli.dev/primitives/hooks) — example of community `.agents/hooks` conventions; not an official Agent Plugins feature.
- [Lukk17/agent-standards hooks contract](https://github.com/Lukk17/agent-standards/blob/master/docs/hooks-contract.md) — another community proposal; put in context, not treated as standard.

Internal references: [ADR 0005](../adr/0005-config-and-home-layout.md), [ADR 0008](../adr/0008-security-and-sandboxing.md), [ADR 0013](../adr/0013-skill-suggestions-and-browser.md), [skills-and-config.md](../design/skills-and-config.md), [security.md](../design/security.md), [mcp.md](../design/mcp.md).
