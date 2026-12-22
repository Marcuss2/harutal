# Vision and vocabulary

## The product in one paragraph

Harutal is a desktop application for running AI agents against a local workspace. Unlike harnesses that expose each tool as a separate function call, Harutal gives the model one capability: **write a program**. Inside that program, the model calls host tools (files, shell, web, skills) and MCP tools through a generated, typed SDK. The user sees the same conversation, tool activity, diffs, and approvals that a modern coding agent provides, but the execution model is code-first, the runtime is Rust, and every knob is visible and editable in the GUI.

## Who it is for

- **Developers and power users** who want a local, inspectable agent harness they can configure completely.
- **People running local or third-party OpenAI-compatible models** who need to declare capabilities that providers do not advertise reliably.
- **Teams that already use `.agents` skills and `AGENTS.md`** and want those assets to work in a native desktop harness.
- **Researchers** exploring recursive delegation (RLM), teammate collaboration, and agent-driven context management.

## What makes Harutal different

1. **Code mode is the only mode.** There is no parallel JSON tool-calling path. This keeps the policy/approval/logging pipeline single and makes the model's program the unit of work.
2. **Native desktop, not a web app in a shell.** The GUI is rendered by a Rust UI framework with no browser engine.
3. **Everything is configurable.** Auto-discovery is a convenience, never an authority. Every discovered or built-in value has a visible override in the GUI and a provenance label.
4. **Sessions are durable event logs.** Compaction, pruning, and edits shadow history instead of erasing it. A session can be replayed, inspected, forked, and searched.
5. **Recursion and teammates are first-class.** Agents can spawn bounded subagents, message named teammates, and coordinate through a shared task board.
6. **Compaction is collaborative.** The model is reminded when context pressure rises and can choose per-block actions; a deterministic fallback protects against model failure.
7. **Memory is explicit, local, and scoped.** The built-in memory server stores durable facts only when the model or user writes them, with `off`, `session`, `project`, and `shared` scopes and a per-session override; memory is evidence, never instructions.
8. **No headless mode.** Programmatic/CI use is delegated to `pi`. Harutal optimizes for the desktop experience.

## Vocabulary

| Term | Meaning |
|---|---|
| **Workspace** | A project directory opened in Harutal. The project root is found by walking up to a marker such as `.git`. |
| **Session** | A durable conversation and execution history for one workspace, stored as an append-only event log. |
| **Agent** | A named configuration: model route, reasoning effort, system prompt, tool/skill permissions, runtime policy, and limits. |
| **Agent run** | One live execution of an agent, identified by an agent id. Root agents and subagents are both agent runs. |
| **Turn** | One user input (or queued message) through to the point where no more work is owed. |
| **Step** | One model request plus the tool calls (code runs) it produces. |
| **Program** | The Python source written by the model in code mode, executed by the Monty runtime. |
| **Tool** | A host capability callable from a program, e.g. reading a file, running a shell command, fetching a URL, or loading a skill. |
| **SDK** | The generated, typed description of the tools and MCP servers available to a particular agent. It is the model's source of truth for tool arguments and results. |
| **Skill** | A reusable instruction bundle in the `.agents` format: a `SKILL.md` with YAML frontmatter, optional references, scripts, and assets. |
| **MCP server** | An external Model Context Protocol server whose tools/resources are projected into the SDK. |
| **Provider / route** | An OpenAI-compatible endpoint plus credentials and wire protocol (`chat_completions` or `responses`). |
| **Model** | A model id on a route, with a capability record (context window, output cap, reasoning levels, modalities, tool support). |
| **Teammate** | A named subagent that can exchange messages with its parent and siblings and claim work from the shared task board. |
| **RLM** | Recursive Language Model: large context lives as variables in a persistent code environment; code can inspect/chunk it and recursively call a fresh-context agent on slices, receiving a bounded result. |
| **Compaction** | Replacing a span of model-visible history with a summary or shadow marker while keeping the original events in the log. |
| **Memory** | A durable, scope-bound entry stored by the built-in memory server and retrieved by the model or pinned by the user; it is untrusted reference data, never an instruction. |
| **Permission mode** | The standing authority for a session: `read-only`, `workspace-write`, or `danger-full-access`, plus per-capability rules. |
| **Credential reference** | A named reference to a secret stored outside the config file (OS keychain or environment), resolved only when needed. |

## User promises

- **I can see what the agent did.** Every program, tool call, approval, compaction, and memory write is visible in the session timeline.
- **I can control memory.** Memory is disabled, session-scoped, project-scoped, or shared between projects; I can override it per session, inspect, edit, export, and delete entries.
- **I can stop it.** A persistent Stop button interrupts any active work at any time: retry cooldowns and protocol fallback, model streaming, program execution, tool and MCP calls, approval waits, compaction, skill authoring, and discovery or fetch. Cancellation returns control promptly, keeps completed effects in the log, and never auto-retries the cancelled work.
- **I can control its reach.** The sandbox and permission mode are visible and changeable; broader access requires an explicit choice.
- **I can change any setting.** No hidden defaults that only exist in code or environment variables.
- **I can leave.** Configuration is plain TOML, skills are Markdown, sessions are JSONL, and exports are readable without Harutal.
