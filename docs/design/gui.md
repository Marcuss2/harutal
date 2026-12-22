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
│               │  compaction marker                           │ Memory        │
│               │                                              │ Preview       │
│               ├──────────────────────────────────────────────┤               │
│               │ Composer: text, attachments, send/stop       │               │
└───────────────┴──────────────────────────────────────────────┴───────────────┘
```

- **Left sidebar:** workspace switcher, new session, session list with title/workspace/updated/status, search, settings entry.
- **Center:** virtualized conversation timeline and composer. Streaming text, reasoning (collapsible), code blocks, tool/program cards, diffs, errors, compaction markers, and approval cards appear in chronological order.
- **Right inspector:** tabs or stacked panels for files, changes/diff, agent tree, task board, memory, and preview (Markdown, image, audio player, video storyboard/frame metadata, PDF, file metadata). In-app video playback is deferred (ADR 0015); video attachments show sampled frames and metadata. Panels are collapsible; the layout persists in State-root `gui.toml`.
- **Top bar:** workspace path, active agent, model, reasoning effort, permission mode, context pressure indicator, and a global stop button.

## Conversation timeline

- **Messages** render Markdown incrementally while streaming. Code fences use syntax highlighting; images render inline, audio shows an inline player, and video shows its sampled-frame storyboard plus metadata (in-app video playback is deferred, ADR 0015); attachments show name, size, and preview.
- **Reasoning** is collapsed by default; users can show it. It is labeled as model reasoning, not an answer.
- **Program cards** show the Python code, stdout/stderr, result/error, duration, and nested tool calls. They can be expanded/collapsed. A failed program shows the error kind and stack/log excerpt.
- **Tool cards** show tool name, arguments (pretty JSON), result summary, diff for edits, and duration. Nested calls are grouped under their parent program.
- **Approval cards** are pinned at the bottom of the timeline and also raise a notification. They show the tool, program context, exact arguments/command/path/URL, sandbox mode, risk, and justification. Actions: **Allow once**, **Allow for session**, **Always allow** (with scope), **Deny**. Keyboard: Enter allow once, Escape deny. The card remains until answered or cancelled; an unanswered approval eventually times out and denies.
- **Compaction markers** show reminders (soft/hard push), per-block actions (tool results/images dropped, block replaced with summary), and complete compactions, with tokens freed and a summary preview. Clicking opens the shadowed events in a read-only history view. The active context remains visually distinct.
- **Skill suggestion markers** show when the agent proposed a skill (name and description), when the name/description were edited, when the user rejected it or chose Add as project/global, and the authoring result (installed or failed). Selecting one opens the pending entry; suggestions survive compaction and restarts via `pending/skills/` rather than the timeline.
- **Retry and failure entries** appear inline in the transcript, DSH-style: while a request is waiting, show `Retried model request (2/10) · 8s`, the retry delay, and the classified failure reason, expandable to the full sanitized error. Hovering or clicking the error offers copy. Failures after exhaustion show `This turn failed` with the last error, attempt count, and a **Resume turn** action when safe; Resume sends no new user message, starts a fresh budget, and appends a new attempt. An interrupted stream is labeled separately and is not silently regenerated. While a retry or cooldown is active, failed, or paused, Stop remains available.

## Trajectory and audit view

A dedicated Trajectory tab shows the session's append-only event stream in order, with lanes for input, model, tools, and compaction (analogous to a timeline with duration bars) and a searchable list of event rows.

- Every event appears: turn/step boundaries, model requests, tool calls and nested subtool calls, hook invocations/decisions/context, plugin approvals, reminders, enforcement violations, per-block `compaction/prune` and `compaction/summary` events, placeholders, complete compactions, skill suggestions, edits, authoring start/failure, and resolutions, shadowed seqs, token counts, durations, and usage.
- Selecting a row shows its full JSON payload, related seqs, and shadowed events. Compaction rows link to the affected blocks and summary.
- The view is read-only; a redacted export is planned for a later version. Filters by event type, turn, block, or model. No compaction action is hidden from the trajectory.
- **Errors** are typed and actionable: provider auth, rate limit, context overflow, sandbox unavailable, runtime crash, MCP disconnected, etc. A retry action appears only when it is safe.
- **Virtualization:** only visible items are rendered; streaming updates affect only the active item. Markdown re-parses on block boundaries, not on every token.

## Usage, cost, and analytics

- The session header/summary shows request count, token counts (input, output, reasoning, cached input), cache hit rate, and cost when known. Opening it shows the analytics view filtered by session, turn, agent, provider, model, protocol, and outcome; failed attempts and retries are included.
- Every request attempt is attributed to its provider, protocol, wire model ID, and the local alias at the time, so rollups remain stable when aliases or prices change later. Tree rollups cover RLM/teammate sessions and agent costs.
- Cost is optional. It is prefilled from provider-reported discovery data when available; the user can enter or edit pricing per provider/model or append a manual cost adjustment from the analytics row. Each value carries provenance (`provider`, `user`) and currency. Unknown cost is shown as `unpriced`, excluded from totals, and never displayed as zero. Changing prices does not rewrite historical rows; they keep the pricing snapshot recorded when the request ran.
- Local analytics are always recorded as part of the session log; external telemetry remains off by default.

## Composer

- Multi-line text input with Markdown, file drop/paste, image attachments (enabled by default when the model capability allows), and audio/video attachments. Audio accepts WAV/MP3 clips or a user-initiated microphone recording; video is attached for frame sampling. Pickers are visible but disabled with a reason when the model capability, harness media support, or (for video) system FFmpeg is unavailable; see ADR 0015. Audio/video file format, duration, size, or frame limits are shown before send, with a warning that media leaves the device. Audio/video model capabilities remain opt-in; @-mentions remain for files and skills.
- Agent selector (named agents), model selector (route/model), reasoning effort selector, permission mode selector, and runtime indicator (fixed Python/Monty).
- Send/Stop: Enter sends, Shift+Enter newline; whenever any work is active (streaming, retry/backoff wait, protocol fallback, program execution, tool/MCP call, approval wait, compaction, skill authoring, owned child work, or discovery/fetch), the primary button becomes **Stop** and is always enabled. Clicking Stop interrupts the operation immediately without confirmation; a secondary "Send next" queue action remains available. Stop is disabled only when the session is fully idle.
- **Bottom bar (composer status row):** a persistent row along the bottom of the composer, in the style of DeepSeek Harness's composer bar. It holds attachment add, permission mode (e.g. `Full access`), the context-pressure meter, any skill-suggestion widget, plugin/hook status badges when relevant, the agent/model and reasoning selector, the runtime indicator, and Send/Stop. At narrow widths secondary controls collapse into a menu; the suggestion widget and context meter are never hidden. During microphone recording the bar shows a recording indicator/timer and Stop cancels capture immediately.
- **Skill suggestion widget.** When the agent has proposed a skill, a non-modal widget appears in the bottom bar without stealing focus or blocking the turn: `A skill is available`, or `2 skills are available` when several are pending. Directly under that heading are editable **Name** and **Description** fields and three buttons: **Reject**, **Add as project skill**, and **Add as global skill**. The fields validate inline; invalid values disable both Add buttons. There is no default target, no **Later** button (leaving it unresolved keeps it pending), and no content preview before authoring. **Add as project skill** is grayed out with a hover/tooltip reason when there is no active project workspace, the workspace is untrusted, or the store is unavailable. Clicking an Add button approves authoring and the destination: the widget then shows authoring progress, and on completion either a success/installed state or an error with retry/reject. The widget remains until resolution; a small dot on the sidebar/session row indicates another session has pending suggestions. An assistive live region announces new suggestions.
- **Context-pressure meter** shows estimated tokens vs the model window and opens compaction controls (Compact, Full compaction, trajectory).
- Drafts are per session and preserved across navigation.

## Skill browser and review

The Skills page mirrors the plugin-manager layout: a title and subtitle, a tab row, provider chips on Discover, a status filter, a search field, and the list. It is reachable from the sidebar and from Settings → Skills.

- **Tabs:** **Global skills**, **Project skills**, **Discover Skills**, **Trash**. A **Pending** count badge appears beside the page title and in the tab row when suggestions await resolution (the bottom-bar widget deep-links to the same queue).
- **Global skills:** Data-root `skills/` (`$XDG_DATA_HOME/harutal/skills`), user shared `~/.agents/skills`, user shared extra `~/.skills`, custom `extra_paths`, plugin-provided skills under `~/.agents/plugins/<plugin>/skills`, and bundled skills. Rows show name, description, root, scope, status, and provenance; bundled rows carry a **Bundled** badge and are read-only; plugin skills carry a **Plugin** badge.
- **Project skills:** trust-gated workspace roots (`.agents/skills`, project plugin skills under `.agents/plugins/<plugin>/skills`, and ancestor directories when enabled). Untrusted workspaces show a trust explanation and do not list project skills as active.
- **Discover Skills:** provider chips **Git Repos**, **ClawHub**, and **skills.sh**; refresh/search runs only after network discovery is enabled and the user acts. Installing scans the bundle before it becomes active, pins the installed revision/hash, records provenance, and never overwrites local files.
- **Trash:** replaced or deleted skills from user/project stores with restore and permanently delete (confirmation required). A previous version replaced by an accepted suggestion is kept here for restore. Bundled skills are restored from the app; deleting a user/project skill moves it here first.
- **Status filter and search:** store-row statuses include Enabled, Disabled, Stale, Locked, and Archived; search matches name, description, and tags. The filter row also covers provider/source on Discover. Pending suggestions live in their own queue rather than as store rows.
- **Row actions:** enable/disable, open folder, export, copy to user skills (bundled/read-only rows), lock/pin, change invocation policy, delete to Trash, restore, view lint/scan results. Bundled `writing-for-agents` is read-only and visible with a **Bundled** badge.
- **Pending suggestions:** visible in the queue with the same editable name and brief description and the three buttons. Selecting one focuses the editor; while authoring after acceptance it shows the chosen destination and progress, with retry/reject on failure.
- Footer note mirrors the plugin manager: refresh checks repositories and updates without replacing local files; historical backups/Trash use extra disk space and are not cleaned automatically.

### Suggestion editor and authoring status

- The bottom-bar widget expands inline directly under the **“A skill is available”** heading (and appears identically in the Pending queue). It is non-modal and keyboard-operable, so the conversation stays visible and usable.
- Shows: editable Name, editable brief Description, provenance (agent, session, turn/step, model, timestamp), and the three buttons **Reject**, **Add as project skill**, **Add as global skill**. The heading does not open a separate review card. No skill content exists until after an Add click, so there is no content preview/diff before authoring.
- Inline validation enforces Agent Skills name/description rules. When **Add as project skill** is unavailable, the button is grayed out and hover/focus help names the reason (no active project workspace, workspace not trusted, or project skill store unavailable). The user can trust the workspace from the explanation and return.
- Clicking an Add button freezes the name/description and destination for that authoring run, disables edits/buttons, and displays **Writing skill…** while the internal authoring subagent works. **Stop** cancels authoring at any moment: the target stays untouched, the suggestion remains pending, and the widget returns to Retry/Reject. On success the suggestion is promoted atomically to the chosen store (no second overwrite confirmation; a replaced same-name skill goes to Trash/backups), the widget shows a success state, and the browser/pending badge/timeline update. The catalog delta is announced on the next model boundary.
- On authoring, validation, scan, or policy failure, the destination is untouched, the failure reason is shown, and the pending suggestion remains so the user can retry or reject. Reject at any time before promotion removes the pending suggestion and records the rejection.
- Empty/error cases: pending cap reached (suggestion tool returns a typed error, no partial stage), authoring budget exhausted, target store made unavailable between Add and promotion (failure with retry/reject).

## Settings

Settings are generated from the config schema. Each setting row shows label, help text, control, current value, provenance badge (`default`, `user`, `project`, `agent`, `session`), reset-to-default, and a restart badge when needed.

Sections:

1. **General** — language, telemetry (off by default), update check, default agent.
2. **Providers** — base URL, API protocol (`responses` default, or `chat_completions`), Chat fallback policy, credential (write-only; masked preview), organization/project, headers, timeout, max retries (default 10), compatibility switches, "Refresh models" and discovery diagnostics.
3. **Models** — per-provider model list with discovered models and user overrides, fetch/refresh and search, and a local editable alias. No bundled model presets/catalog: models come only from live discovery or manual entry; provider-reported metadata prefills fields, while missing details (context window, max output tokens, reasoning levels, etc.) remain unknown for the user to fill. Each model editor exposes: context window, max output tokens, API protocol, reasoning support/default/levels, input and output modalities (image on, audio/video off by default), tool calling, structured outputs, optional pricing/cost, tokenizer/estimation, and compatibility switches. Overridden fields show a badge and a reset button. A custom model can be added manually; fetched metadata never overwrites an override.
4. **Agents** — list and editor for user-scope named agents (model, reasoning, prompt or prompt file, tools, skills, MCP servers, permission mode, limits). There are no project-scoped agent files (ADR 0005/ADR 0014).
5. **MCP servers** — list, add, edit, enable/disable, test connection, show discovered tools/resources and their annotations, allow/deny lists, timeout/reconnect, credential references. Plugin-provided servers appear with their plugin provenance and are read-only except for enable/approval controls. A server's tools can be inspected before enabling.
6. **Skills** — opens the full Skills browser (Global / Project / Discover / Trash, pending queue, provider and status filters, search) plus authoring settings: suggestions on/off (`skills.agent_authoring`), authoring model (`skills.author_model`; empty inherits the suggesting agent's model), per-turn and pending caps, network discovery opt-in. Row actions and the pending editor are described under [Skill browser and review](#skill-browser-and-review). Project addition targets `.agents/skills` and is available only in a trusted workspace.
7. **Runtime** — fixed Python/Monty persistent worker per agent (no language, backend, or state-mode selector; ADR 0003), plus timeouts, memory/output/tool-call limits, parallel calls, idle eviction, and approval timeout.
8. **Permissions & sandbox** — default mode, network policy, shell/MCP approval rules, command allowlist, workspace trust list (with revoke and the trust warning text), standing grants (revocable), sandbox diagnostics ("available", "partial", "unavailable" with reason). Project trust records live in Data `projects/trusted-workspaces.toml`.
9. **Compaction** — auto, reminder start/step, soft-until and hard-push thresholds and templates, hard-push enforcement toggle (default off), complete-compact threshold, output reservation, retention, headroom, agent-driven toggle, per-block action defaults, pruner limits, summarizer model, "Compact" (enforced per-block compaction), "Full compaction" (complete override).
10. **Memory** — built-in memory server mode (`off` / `session` / `project` / `shared`), scope descriptions and storage locations, memory browser (search, inspect, edit, delete, export), provenance and scope badges, and clear-store actions. Each session header has a memory mode selector that overrides the default for that session and logs `session/memory-mode`.
11. **Web search** — host-side search and fetch only: provider selector (first adapter **Exa**; `none` to disable), Exa credential reference/status and test connection, result/cap settings, retention/privacy notice, network policy, SSRF/domain limits. `tools.web.fetch` is required and always available; `tools.web.search` is registered only when the selected provider is enabled and its credential resolves (ADR 0016). Provider-hosted/server-side web search is never supported.
12. **Appearance** — theme, density, font size, reasoning visibility, code font.
13. **Data** — shows resolved XDG roots (config, data, state, cache), session storage, export/import, clear cache, rebuild search index, backups, open logs. There is no `--home` override in v1.
14. **About** — version, license (MITNC-1.0), update channel, credits.
15. **Plugins** — Agent Plugins packages from project `.agents/plugins` (trusted workspaces only) and user `~/.agents/plugins`: list package name/version/source/trust gate, components (skills, MCP servers, hooks), package/handler hashes, enable/disable, scan/reload, open user package folder, and approve/revoke hooks. Shows the global hook switch (`plugins.enable_hooks`, default off), a warning that approved handlers execute code, hook limits, and when hooks are unavailable because no sandbox backend exists. See [plugins.md](plugins.md).
16. **Media** — harness support flags for audio input, microphone, audio output, and video frames; optional system FFmpeg path (with disabled state when absent); audio byte/duration and video frame/pixel caps. Per-model audio/video capabilities remain in each model editor and default off.

Settings changes apply live where marked; restart-required fields show a banner. Validation errors appear inline and prevent saving only that field. Mid-conversation changes apply to the next request; prefix-affecting changes (model, protocol, instructions, tools, skills, reasoning) show a warning that the prompt cache is invalidated and log the change. Changing the model opens a confirmation that recommends compaction, warns about reasoning-replay incompatibility and the new context limit, and offers **Compact and switch / Switch anyway / Cancel**. The in-flight request keeps its snapshot.

## Approvals and notifications

- **Approval queue:** if multiple approvals are pending, show the oldest first with a count. A program with parallel calls may generate several; each is independent. Hook denials are not approval cards; the hook reason is shown inline as a blocked action (with a path to disable the plugin/hooks).
- **Risk display:** path outside workspace, network host, shell command, destructive MCP tool, write to global config/skills, or credential use are highlighted.
- **Standing grants:** "Always allow" writes a scoped rule (tool + pattern, e.g. command prefix or path) to the user config; it is listed in Settings and revocable. "Allow for session" is a session-scoped grant logged in the session.
- **Notifications:** background teammate completion, approval needed, runtime failure, MCP disconnect, skill suggestion available, and update available. Skill suggestions use the persistent bottom-bar widget (not a modal or toast); native OS notifications are opt-in and, when enabled, are never the only record of a suggestion.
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
- **Untrusted workspace:** banner explaining that project instructions, skills, and plugin packages are not loaded; action to trust or review. Trust opens a warning dialog stating that trusting a repository lets its instructions, skills, MCP definitions, and (with explicit approval) executable plugins/hooks influence the agent, with **Trust** / **Keep untrusted**. A persistent **Trusted project** indicator with a revoke action shows in the workspace header; revoking unloads the project layer.
- **Instruction notices:** dismissible banners above the composer or in workspace header show when project instructions need attention:
  - no `AGENTS.md` and no `CLAUDE.md`: warn and offer **Write AGENTS.md**, which opens a new session with the bundled `writing-for-agents` skill pinned; the session proposes the file and writes only under normal permission/approval;
  - `CLAUDE.md` present while `AGENTS.md` is absent: warn that Harutal never reads `CLAUDE.md` and offer **Move to AGENTS.md** (explicit rename with confirmation) or **Dismiss**; never auto-move;
  - `AGENTS.md` over `instructions.large_file_warning_bytes` (default 16 KiB per file): show size/estimated context cost and offer **Rewrite AGENTS.md**, opening a new session pinned to `writing-for-agents` that proposes a progressive-disclosure rewrite for user approval.
  Dismissal is remembered until the relevant file hash changes. These notices never block the session.
- **No providers/models:** guided setup card; the app remains usable in read-only settings mode.
- **Provider errors:** auth (open provider settings), rate limit/transient (inline retry with countdown and Stop), retry exhaustion (inline failure with copy error and Resume turn), context overflow (compact/retry), model missing (open model picker).
- **Runtime unavailable:** explain which runtime/sandbox is missing and how to fix it; no fallback to unsandboxed execution.
- **MCP errors:** server card shows last error, reconnect status, and logs.
- **Crash recovery:** interrupted sessions are marked; the user can inspect the valid prefix (redacted export is planned for later).

## Component scope

The terminal is permanently dropped. The rest is split between v1 and later work:

### v1

- App shell: native resizable three-pane window, top bar, sidebar, right inspector; keyboard shortcuts and command palette.
- Sidebar: workspaces, sessions, new session, search, recents.
- Transcript: virtualized timeline; streaming Markdown (headings, paragraphs, lists, GFM tables, inline code, bold); syntax-highlighted code blocks; collapsible reasoning; user/assistant messages, timestamps, status line, errors.
- Composer: multiline input, send/stop/queue, image/audio/video attachments and microphone capture, agent/model/reasoning/permission selectors, context meter, runtime indicator (Python/Monty).
- Agent/tool UI: `run_code` program cards, tool cards, approval cards (allow once/session/always, deny), notifications.
- Agent features UI: agent tree, task board, compaction markers with trajectory/shadowed-event view, skill suggestion widget and pending queue, Plugins settings/approval, memory browser.
- Inspector: files tree, file viewer (Markdown/code/text), image preview, read-only diff view.
- Settings: generated from config schema with provenance, reset-to-default, and restart badges for every setting.
- Themes: built-in DSH dark and WAGECAGE.WTF dark/light; configurable design-language tokens; external theme files loaded at runtime with schema validation and a GUI selector/editor.
- Usage: token/cache/cost/tree rollups, stop reasons, versioned-log conversion; export deferred to later.

### Later (post-v1)

- Dockable/tabbed multi-panel layouts, layout presets, multi-window.
- Editable code/IDE editor (LSP, tree-sitter, inline diff editing).
- PDF preview (native pdfium dependency), in-app video playback (audio playback and video frame input are in scope, ADR 0015), image/video generation outputs.
- Rich task-board interactions (drag/drop, advanced lease/scheduling UI) and richer trajectory visualizations.
- Plugin extension namespaces and marketplace discovery UI, onboarding/tour, localization UI, advanced motion polish, remote sessions.

## Framework requirements (ADR 0002)

The selected stack is **egui / eframe 0.38.x** with **egui-wgpu / wgpu** (ADR 0002), without a web engine. Performance budgets are deferred to implementation and will be set from measured feature slices. The framework supports custom widgets for a virtualized timeline and code editor, Unicode/IME text input, image display, theming, keyboard shortcuts, accessible labels, async integration with the Rust backend, and headless tests; in-app video playback/PDF remain later components.
