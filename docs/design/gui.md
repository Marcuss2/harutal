# GUI specification

The GUI is a native desktop window. It renders projections of app state and session events and sends typed commands. It does not own policy, credentials, or session history. The framework choice is ADR 0002; this spec is framework-independent.

## Window layout

```text
┌──────────────────────────────────────────────────────────────────────────────┐
│ Title bar / workspace switcher                         model + agent + mode  │
├───────────────┬──────────────────────────────────────────────┬───────────────┤
│ Sidebar       │ Conversation                                 │ Inspector     │
│               │                                              │               │
│ Workspaces    │  user message                                │ Files         │
│ Sessions      │  assistant message (Markdown, reasoning)     │ Changes       │
│ Search        │  run_code card (code, logs, nested calls)    │ Agent tree    │
│               │  approval card (when needed)                 │ Task board    │
│               │  compaction marker                           │ Terminal      │
│               │                                              │ Preview       │
│               ├──────────────────────────────────────────────┤               │
│               │ Composer: text, attachments, send/stop       │               │
└───────────────┴──────────────────────────────────────────────┴───────────────┘
```

- **Left sidebar:** workspace switcher, new session, session list with title/workspace/updated/status, search, settings entry.
- **Center:** virtualized conversation timeline and composer. Streaming text, reasoning (collapsible), code blocks, tool/program cards, diffs, errors, compaction markers, and approval cards appear in chronological order.
- **Right inspector:** tabs or stacked panels for files, changes/diff, agent tree, task board, memory, terminal, and preview (Markdown, image, video, PDF, file metadata). Panels are collapsible; the layout persists in `state/gui.toml`.
- **Top bar:** workspace path, active agent, model, reasoning effort, permission mode, context pressure indicator, and a global stop button.

## Conversation timeline

- **Messages** render Markdown incrementally while streaming. Code fences use syntax highlighting; images/video render inline; attachments show name, size, and preview.
- **Reasoning** is collapsed by default; users can show it. It is labeled as model reasoning, not an answer.
- **Program cards** show the language, code, stdout/stderr, result/error, duration, and nested tool calls. They can be expanded/collapsed. A failed program shows the error kind and stack/log excerpt.
- **Tool cards** show tool name, arguments (pretty JSON), result summary, diff for edits, and duration. Nested calls are grouped under their parent program.
- **Approval cards** are pinned at the bottom of the timeline and also raise a notification. They show the tool, program context, exact arguments/command/path/URL, sandbox mode, risk, and justification. Actions: **Allow once**, **Allow for session**, **Always allow** (with scope), **Deny**. Keyboard: Enter allow once, Escape deny. The card remains until answered or cancelled; an unanswered approval eventually times out and denies.
- **Compaction markers** show reminders (soft/hard push), per-block actions (tool results/images dropped, block replaced with summary), and complete compactions, with tokens freed and a summary preview. Clicking opens the shadowed events in a read-only history view. The active context remains visually distinct.

## Trajectory and audit view

A dedicated Trajectory tab shows the session's append-only event stream in order, with lanes for input, model, tools, and compaction (analogous to a timeline with duration bars) and a searchable list of event rows.

- Every event appears: turn/step boundaries, model requests, tool calls and nested subtool calls, reminders, enforcement violations, per-block `compaction/prune` and `compaction/summary` events, placeholders, complete compactions, shadowed seqs, token counts, durations, and usage.
- Selecting a row shows its full JSON payload, related seqs, and shadowed events. Compaction rows link to the affected blocks and summary.
- The view is read-only and exportable; filters by event type, turn, block, or model. No compaction action is hidden from the trajectory.
- **Errors** are typed and actionable: provider auth, rate limit, context overflow, sandbox unavailable, runtime crash, MCP disconnected, etc. A retry action appears only when it is safe.
- **Virtualization:** only visible items are rendered; streaming updates affect only the active item. Markdown re-parses on block boundaries, not on every token.

## Composer

- Multi-line text input with Markdown, file drop/paste, image/video/audio attachments, and @-mentions for files and skills.
- Agent selector (named agents), model selector (route/model), reasoning effort selector, permission mode selector, and runtime language indicator.
- Send/Stop: Enter sends, Shift+Enter newline; while a turn is running, the primary button becomes Stop, with a secondary "Send next" queue action.
- A context-pressure meter shows estimated tokens vs the model window and opens compaction controls.
- Drafts are per session and preserved across navigation.

## Settings

Settings are generated from the config schema. Each setting row shows label, help text, control, current value, provenance badge (`default`, `user`, `project`, `agent`, `session`), reset-to-default, and a restart badge when needed.

Sections:

1. **General** — language, telemetry (off by default), update check, default agent.
2. **Providers** — base URL, API protocol (`auto`/`chat_completions`/`responses`), credential (write-only; masked preview), organization/project, headers, timeout, retries, compatibility switches, "Refresh models" and discovery diagnostics.
3. **Models** — per-provider model list with discovered models and user overrides. Each model editor exposes: context window, max output tokens, API protocol, reasoning support/default/levels, input and output modalities, tool calling, structured outputs, pricing, tokenizer/estimation, and compatibility switches. Overridden fields show a badge and a reset button. A custom model can be added manually.
4. **Agents** — list and editor for named agents (model, reasoning, prompt or prompt file, tools, skills, MCP servers, permission mode, limits). Project agents appear only in trusted workspaces and are marked as project-scoped.
5. **MCP servers** — list, add, edit, enable/disable, test connection, show discovered tools/resources and their annotations, allow/deny lists, timeout/reconnect, credential references. A server's tools can be inspected before enabling.
6. **Skills** — discovered skills (name, description, root, scope, invocation policy), validation warnings, enable/disable, "reload", and a pending-review queue for agent-authored skills with diff and approve/reject.
7. **Runtime** — language (Python/JavaScript), per-call vs persistent, timeouts, memory/output/tool-call limits, parallel calls.
8. **Permissions & sandbox** — default mode, network policy, shell/MCP approval rules, command allowlist, workspace trust list, standing grants (revocable), sandbox diagnostics ("available", "partial", "unavailable" with reason).
9. **Compaction** — auto, reminder start/step, soft-until and hard-push thresholds and templates, hard-push enforcement toggle (default off), complete-compact threshold, output reservation, retention, headroom, agent-driven toggle, per-block action defaults, pruner limits, summarizer model, "Compact" (enforced per-block compaction), "Full compaction" (complete override).
10. **Memory** — built-in memory server mode (`off` / `session` / `project` / `shared`), scope descriptions and storage locations, memory browser (search, inspect, edit, delete, export), provenance and scope badges, and clear-store actions. Each session header has a memory mode selector that overrides the default for that session and logs `session/memory-mode`.
11. **Web search** — optional provider and credential.
12. **Appearance** — theme, density, font size, reasoning visibility, code font.
13. **Data** — home path, session storage, export/import, clear cache, rebuild search index, backups, open logs.
14. **About** — version, license (MITNC-1.0), update channel, credits.

Settings changes apply live where marked; restart-required fields show a banner. Validation errors appear inline and prevent saving only that field.

## Approvals and notifications

- **Approval queue:** if multiple approvals are pending, show the oldest first with a count. A program with parallel calls may generate several; each is independent.
- **Risk display:** path outside workspace, network host, shell command, destructive MCP tool, write to global config/skills, or credential use are highlighted.
- **Standing grants:** "Always allow" writes a scoped rule (tool + pattern, e.g. command prefix or path) to the user config; it is listed in Settings and revocable. "Allow for session" is a session-scoped grant logged in the session.
- **Notifications:** background teammate completion, approval needed, runtime failure, MCP disconnect, and update available. Native OS notifications are opt-in.
- **No silent fallback:** if the sandbox is unavailable or a permission rule cannot be evaluated, the run fails with a visible error; it never runs unconfined or auto-approves.

## Agent tree and task board

- **Agent tree:** root `lead` and descendants with name, agent definition, status (running/inactive), model, token usage, and current task. Clicking a node opens its session in a secondary view. RLM nodes are labeled separately from teammates.
- **Task board:** columns for pending/in-progress/completed, task revision, owner, blockers, and write-scope overlap warnings. Users can inspect; the lead can reassign. The board updates live.
- **Messages:** a teammate message log shows sender, recipient, content, and delivery state. Users can send a message to a teammate from the GUI if the session permits it.

## Accessibility, i18n, and performance

- Keyboard-first: command palette (Ctrl/Cmd+K), session switch, new session, focus composer, stop, approve/deny, open settings, search.
- Focus order is logical; modals trap focus and restore it; controls have labels and accessible names. Where the GUI framework lacks native screen-reader support, the app provides an accessibility tree for key views and documents the gap.
- IME/CJK input is tested; text shaping uses a Unicode-capable text stack; no ASCII-only assumptions.
- High-DPI scaling, reduced motion, light/dark/system themes, and configurable font size.
- Streaming target: 60 fps UI while tokens arrive; no full-timeline re-render per token; Markdown and syntax highlighting are incremental.
- Memory target: a 10,000-event session scrolls smoothly; offscreen media is unloaded.

## Empty, error, and loading states

- **Empty workspace:** recent workspaces, "Open folder", "Trust workspace" explanation.
- **Untrusted workspace:** banner explaining that project instructions/skills are not loaded; action to trust or review.
- **No providers/models:** guided setup card; the app remains usable in read-only settings mode.
- **Provider errors:** auth (open provider settings), rate limit (retry with countdown), context overflow (compact/retry), model missing (open model picker).
- **Runtime unavailable:** explain which runtime/sandbox is missing and how to fix it; no fallback to unsandboxed execution.
- **MCP errors:** server card shows last error, reconnect status, and logs.
- **Crash recovery:** interrupted sessions are marked; user can inspect the valid prefix or export it.

## Framework requirements (for ADR 0002)

The selected framework must support: native rendering without a web engine; Linux/macOS/Windows; custom widgets for a virtualized timeline and code editor; Unicode/IME text input; image/video display; theming; keyboard shortcuts; accessible labels; async integration with a Rust backend; and a test strategy. It must not require a web server or embedded browser.
