# Vision and vocabulary

## The product

Harutal is a local-first desktop AI-agent harness written in Rust. It gives the model one capability: **write a Python program** using a generated SDK for host tools, instead of emitting one native tool call per action. The user gets a native GUI with a durable, inspectable record of every request, program, tool call, approval, and compaction.

## Who it is for

- Developers who want a local, inspectable coding agent they can fully configure.
- People using OpenAI-compatible hosted or local models who need to declare model capabilities reliably.
- Researchers and builders who want code mode with straightforward, explicit controls.

## V1 focus

V1 is deliberately small: a Linux desktop, single-agent coding harness with text and user-attached image input that can maintain Harutal itself. See [ADR 0017](adr/0017-v1-bootstrap-scope.md) and the [roadmap](roadmap.md). It keeps the core that makes a coding agent trustworthy:

1. **Code mode only.** One model-visible tool, `run_code`; every host call still passes through policy, approval, logging, and cancellation.
2. **Native desktop.** egui/eframe, no browser engine.
3. **Inspectable sessions.** Append-only JSONL event logs; compaction shadows history instead of erasing it.
4. **Agent-driven compaction.** The model can drop tool output or summarize blocks when reminded; a host-owned complete summary protects against overflow.
5. **User-owned settings.** Discovery prefills; GUI overrides win with provenance.
6. **One stop control.** Stop cancels every active wait and process immediately.

## Long-term direction (post-v1)

After the v1 coding loop works, the target architecture adds: named agent TOML records and a shared task board (resumable RLM subagents and Swarm Board peers have already landed via ADR 0049); `.agents` skills and Agent Plugins with opt-in hooks; MCP over stdio and HTTPS with OAuth; built-in local memory tools; host-side web search/fetch; audio/video support; OS sandboxing and cross-platform packaging. Those decisions are recorded in the ADRs and research notes and are not v1 requirements.

## Vocabulary

| Term | Meaning |
|---|---|
| **Workspace** | The project directory opened by the user. |
| **Session** | A durable append-only event log for one conversation/workspace. |
| **Agent** | The model, prompt, and policy configuration that runs a session. V1 has one default agent. |
| **Turn** | One user message through to completion, cancellation, or error. |
| **Step** | One model request and the program/tool work it produces. |
| **Program** | Python source written by the model and executed by Monty. |
| **Tool** | A host capability callable from a program (for example `fs.read` or `shell.exec`). |
| **SDK** | The generated typed Python declarations for the active tools. |
| **Block** | A completed step's model-visible record plus its tool results; the unit of agent-driven compaction. |
| **Compaction** | Replacing older model-visible history with a summary or shadowing dropped content while keeping originals in the log. |
| **Provider / route** | An OpenAI-compatible endpoint, protocol, credential reference, and model list. |
| **Model** | A model ID on a provider plus user overrides for capabilities such as context window, max output tokens, tool calling, image input, and reasoning levels. |
| **Image attachment** | A user-selected PNG/JPEG/WebP image stored as a session blob and sent as inline image content to a model with `image_input` enabled. |
| **Permission mode** | Standing session authority: `read-only`, `workspace-write`, or `danger-full-access`. |
| **Credential reference** | A reference such as `credential:<name>` (OS keychain, or a user-only 0600 fallback file when the keychain is unavailable; latest explicit save wins) or `env:<VAR>` resolved only in the host. |
| **Post-v1 terms** | Skills, MCP servers, plugins/hooks, memory entries, teammates, RLM, and audio/video media are described in their ADRs and research notes; they are not part of v1. |

## User promises in v1

- **I can see what the agent did.** Every program, tool call, approval, error, and compaction is in the session timeline and log.
- **I can stop it.** A persistent Stop button interrupts any wait or work and never auto-retries cancelled work.
- **I can change any v1 setting.** Settings are schema-defined, editable in the GUI, and show provenance.
- **I stay in control of access.** Files are workspace-confined by default; shell commands need approval unless the mode explicitly grants them.
- **I can leave with my data.** Config is TOML, instructions are Markdown, and sessions are JSONL plus content-addressed image blobs.
- **I can show the agent what I see.** Images attach to user messages, stay in local session blobs, are sent to the configured provider only when I send, and can be replaced by recoverable placeholders during compaction.
