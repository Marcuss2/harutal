# ADR-0014: Agent Plugins, the `.agents` project root, and portable hooks

- **Status:** Accepted

> **Post-v1 (ADR 0017):** Agent Plugins, hooks, and the workspace trust ledger are not implemented in v1.
- **Date:** 2026-12-22
- **Deciders:** Harutal maintainers
- **Supersedes:** none; amends the project-layout and skill-root decisions in [ADR 0005](0005-config-and-home-layout.md) and the trust/security expectations in [ADR 0008](0008-security-and-sandboxing.md)
- **Research:** [agent-plugins-and-hooks.md](../research/agent-plugins-and-hooks.md), [skills-agents-config.md](../research/skills-agents-config.md)

## Context

A Harutal-only project directory (`.harutal/`) would duplicate an existing cross-client root and force teams to maintain parallel copies of skills and instructions. The existing ecosystem has two layers: the Agent Skills specification defines `SKILL.md` and the `.agents/skills/` convention is widely used, while the Agent Plugins 1.1.0 specification defines a portable package with `plugin.json`, `skills/`, `mcp.json`, and `hooks.json`. Its worked example installs packages under `.agents/plugins/` and leaves installation, trust, permissions, and sandboxing to clients.

The user directed on 2026-12-22 that Harutal adopt Agent Plugins, put project skills in the project `.agents` folder, and not create `.harutal/` or `.harutal.toml` project files. The research note concluded that the five portable hook events are implementable, but that hook handlers are arbitrary executable code and need Harutal-owned approval and confinement.

## Decision

- **No Harutal-specific project files.** A project contributes only `AGENTS.md` (and optional `AGENTS.local.md`) plus the `.agents/` root: standalone skills at `.agents/skills/<name>/SKILL.md` and Agent Plugins packages at `.agents/plugins/<plugin>/`. Harutal never creates `.harutal/` or `.harutal.toml`, and there is no project config or project named-agent layer. User configuration and named agents remain user-scope.
- **Project gating.** Project `AGENTS.md`, `.agents/skills/`, and `.agents/plugins/` are data until the workspace is trusted. Trusting a workspace never executes package code by itself; MCP servers still require per-server approval and hooks require the explicit hook approval below. Project `.agents` paths are protected/read-only to the code worker.
- **User roots.** User-native skills live under the Linux XDG data root (ADR 0005). Shared read-only roots are `~/.agents/skills`, `~/.skills`, and user plugins under `~/.agents/plugins`. Harutal writes only on explicit user/install actions; the authoring subagent follows ADR 0013 and never writes plugin roots.
- **Adopt Agent Plugins 1.1.0.** Load packages in `.agents/plugins/` (project) and `~/.agents/plugins/` (user) through one loader. Validate `plugin.json` first against supported `$schema` versions (`1.1.0` for v1; reject unsupported versions), then discover `skills/`, `mcp.json`, and `hooks.json` at fixed locations. Enforce package path containment, report/ignore unknown manifest fields, isolate invalid components without rejecting valid siblings, and ignore unimplemented extension namespaces. Never retrieve schemas over the network during load. Legacy HTTP+SSE MCP entries may be skipped with a report; stdio and Streamable HTTP are supported through the MCP manager.
- **Packages are pinned and explicit.** Installing or updating a plugin is an explicit user action; a package's manifest, component file, and handler bytes are hashed. A changed hash requires re-approval. Updates never happen automatically and never overwrite a changed local package silently. Plugin packages are not downloaded by default in the background.
- **Hooks are supported but opt-in.** `[plugins] enable_hooks = false` is the default. When disabled, packages still load skills and MCP definitions. When enabled, hooks run only for a plugin whose hook set has explicit approval (ledger `plugin-approvals.jsonl` under the state root), in a trusted workspace for project plugins, and only while Harutal's OS sandbox is available. If no sandbox is available, hooks are disabled with a visible error; there is no unsandboxed fallback.
- **All five hook events.** A hooks-enabled Harutal implements `SessionStart`, `UserPromptSubmit`, `PreToolUse`, `PostToolUse`, and `Stop` per Agent Plugins 1.1.0. Handler commands are single executable tokens, are launched without a shell, receive one JSON object on stdin, and return JSON on stdout or no opinion; nonzero exit, invalid output, or timeout is an invocation failure with the spec's isolation rules. `${PLUGIN_ROOT}` and `${PLUGIN_DATA}` expand only where the spec allows.
- **Hook confinement.** Each handler runs as a fresh subprocess under the Harutal OS sandbox with network off by default, a minimal environment plus `PLUGIN_ROOT`/`PLUGIN_DATA`, no credentials or host secrets, read-only plugin root, read-only workspace access, and write access only to its plugin data directory under the XDG data root. Time and output limits apply; stdout is parsed strictly; stderr is logged redacted. Plugins never execute inside the Monty worker, and hooks are not model-visible tools.
- **Policy precedence.** A hook `deny` always wins. A hook `allow` is advisory in v1: it never overrides an explicit user deny, sandbox restriction, protected path, or a Harutal policy that requires confirmation; a future explicit user setting may let hook allow satisfy discretionary approvals. Hook context (`additional_context`) is untrusted, escaped, per-contribution and per-turn size-capped, and injected as a user-role runtime block, never as system or developer instructions. `UserPromptSubmit` denials prevent the submission and show a reason; the user can disable the plugin to proceed.
- **Stop and continuation limits.** A `Stop` handler may request `continue`; continuations are bounded (`plugins.max_stop_continuations`, default 3), consume normal session budget, are recorded, and are always interrupted by the GUI Stop command and cancellation. Hooks do not run for cancelled or failed work and do not delay Stop.
- **Hook audit and GUI.** Every hook invocation appends a `hook/event` session event with plugin id, event, handler digest, outcome, decision/reason or context digest, duration, and failure class. Settings gains a Plugins section listing project/user packages, components, hashes, approval status, enable/disable, and a review dialog for hook approvals; project plugins show a trusted-workspace requirement. Hook failures are shown inline and never crash the agent loop.
- **Skills from plugins.** Skills bundled in `skills/` of a plugin are loaded like other Agent Skills, tagged with plugin provenance, and rank below standalone project `.agents/skills` and between the direct user roots and bundled skills as specified in [design/skills-and-config.md](../design/skills-and-config.md). Direct Harutal-authored skills target `~/.local/share/harutal/skills` (user) or `<workspace>/.agents/skills` (project).
- **Not supported.** Community `.agents/hooks.json` (Claude-style) is not a Harutal format; only Agent Plugins packages are read. Harutal does not implement plugin extensions beyond ignoring unknown namespaces in v1.

## Consequences

- `.agents/` is the only project integration root; teams can share skills and packaged MCP/hooks with other Agent Plugins/Skills clients without maintaining Harutal-specific project files.
- There is no project-level Harutal config or project named-agent file; teams needing those must keep them user-scope. This is a deliberate simplification.
- Hooks create an executable-code supply-chain surface. They are disabled unless the user opts in and explicitly approves a pinned package; missing sandboxing fails closed.
- Plugin packages can bundle skills, MCP servers, and hook handlers; the GUI must present provenance and separate trust (workspace), MCP approval, and hook approval.
- The new behavior needs fixture tests for manifest/version validation, component failure isolation, path containment, hook I/O and failures, sandbox limits, Stop interruption, and permission precedence.

## Alternatives considered

| Alternative | Why not chosen |
|---|---|
| Keep a `.harutal/` project directory | Duplicates `.agents`, splits team configuration across ecosystems, and conflicts with the user's directive. |
| Support `.agents/hooks.json` directly | Community convention, not a published package format; one loader is enough. |
| Run hooks without a sandbox | Executable repository/package code would bypass Harutal's confinement and audit model. |
| Enable hooks by default | Hook handlers can observe tool inputs/results and request continuations; explicit opt-in is required. |
| Skip hooks and support only skills/MCP | Allowed by Agent Plugins incremental conformance, but the user asked to adopt Agent Plugins and investigate hooks; hooks stay opt-in rather than omitted. |
| Let hook `allow` replace approvals | Would let a repository package silently approve permission-gated actions; v1 treats it as advisory only. |

## References

- [agent-plugins-and-hooks.md](../research/agent-plugins-and-hooks.md) — accessed 2026-12-22
- [Agent Plugins 1.1.0 specification](https://agent-plugins.org/specification) — accessed 2026-12-22
- [Agent Plugins hooks guide](https://agent-plugins.org/plugin-authors/hooks) — accessed 2026-12-22
- [Agent Skills specification](https://agentskills.io/specification) — accessed 2026-12-22
- [ADR 0005](0005-config-and-home-layout.md), [ADR 0008](0008-security-and-sandboxing.md), [ADR 0013](0013-skill-suggestions-and-browser.md)
- [design/plugins.md](../design/plugins.md)
