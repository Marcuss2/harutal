# GUI specification (v1)

The GUI is a native egui/eframe desktop window. It renders projections of app/session state and sends typed commands; it does not own policy, credentials, or session history. Post-v1 UI (skill/memory/plugin/MCP/team panels, audio/video media, themes, analytics, trajectory view) is not part of v1. User image attachments are part of v1.

## Window layout

```text
┌──────────────────────────────────────────────────────────────────────────┐
│ Workspace path  |  model · reasoning  |  permission mode  |  context %  │
├──────────────────┬───────────────────────────────────────────────────────┤
│ Sidebar          │ Conversation timeline                                 │
│  + New session   │  user message                                         │
│  Sessions        │  assistant text + collapsible reasoning               │
│  Settings        │  run_code / tool / approval / compaction cards        │
│                  ├───────────────────────────────────────────────────────┤
│                  │ Composer (text + image attachments)        Send/Stop │
│                  │ Bottom bar: mode · context meter · model · status     │
└──────────────────┴───────────────────────────────────────────────────────┘
```

- **Sidebar:** Open workspace, New session, session list (workspace name, updated time, last-message preview, running marker), Settings. At most one workspace is open at a time in v1.
- **Top bar:** workspace path, active provider/model and reasoning, permission mode, context pressure, and session state. The composer's Stop button is always usable while work is active.
- **Center timeline:** virtualized list that renders only visible items; streaming updates affect only the active item. It loads progressively: the newest rows are shown first (a bounded trailing window), and older rows load in chunks when the user scrolls to the top (or presses **Load earlier messages**), with the view anchored on the same row so nothing jumps; the chunk starts at 40 rows and grows with the loaded window (half the window, capped at 320) so a several-hundred-block session reaches its first row in a few loads. The scroll viewport stays pinned to the bottom ("following the conversation") until the user scrolls up; while following, the single live item (streaming reasoning or the running `run_code` program card) is expanded so it streams in view, and it collapses when the next reasoning starts. All details sections — reasoning, program details, nested tool details — are collapsed by default. A narrow **turn minimap** strip at the left of the timeline draws one vertical guide line through one rounded marker per user message, highlights the turn at the viewport center, previews the message on hover, and jumps to that turn on click; the guide line ends in a teardrop marker at the bottom that jumps to the newest message and resumes following.

## Conversation timeline

- **User messages:** plain text/Markdown plus attached images. Images render as bounded thumbnails/previews from session blobs (no external fetch); missing/corrupt blobs show a placeholder; captions show the untrusted filename, size, and dimensions.
- **Assistant messages:** flat transcript text (no card frame or heading) rendered incrementally as Markdown, with inline code as monospace chips and code blocks monospaced (syntax highlighting optional); a small `streaming…` hint trails the live text. Reasoning deltas stream into the collapsed `Think · …` row (expandable; not shown as answer). Only completed content is committed to the log. Expanding or collapsing any row keeps the clicked header where it is and pushes the rest of the log down under it — the viewport does not jump, and a measured row height repaints once so the layout settles immediately.
- **Program cards:** one compact collapsible line (`run_code · ok · 1.5 s · block 0 · 2 tool calls (fs.edit ×1, shell.exec ×1)`) that is collapsed by default (auto-opened only while the program is the live streaming item); expanding shows the Python source, live/complete stdout/stderr, duration, final JSON value or typed error. Failures show the error kind and log excerpt.
- **Reasoning and tool rows:** reasoning is one compact line (`Think · <first line preview>`) that expands to the full text; each nested host tool is one compact line (`Read file · src/lib.rs · ok · 20 ms`, `Find text · pattern · ok`, `Run command · cmd · ok`) that expands to arguments and result. Long previews are truncated to one line.
- **Edited files summary:** a program step whose nested tools edited or wrote files adds one compact row (`Edited · 2 files · +12 -3`) after the program card; expanding lists each file with its own `+added -removed` counts taken from the recorded unified diffs.
- **Hover block badge:** hovering any row paints a small monospace chip at its top-right naming the block the row belongs to (`block 14`), including the assistant's response message, so the user can name it for `context.recall`; clicking the chip copies the block id to the clipboard and its hover hint reads `Click to copy block 14 · context.recall(block_id="block 14")`. Content before `block 0` — the pre-block-0 header (instructions, leading user messages, runtime resets) — is the exception and shows `before block 0`; rows with no block (notices, the live streaming row, compaction cards) show nothing.
- **Compaction reminder rows:** each `compaction/reminder` audit entry is its own compact block (`Context reminder · soft · 400000/869952 tokens (45%) · 2 blocks / 1200 chars · 0 summaries`) that expands to tier, exact input/effective tokens, compactable/summary aggregates, and the log-only note; it is never an inline text label.
- **Tool cards:** nested under their parent program; name, arguments (pretty JSON), result summary or error, duration; `fs.write`/`fs.edit` show a diff when available; `shell.exec` shows the command, cwd, exit code, timeout flag, and captured output.
- **Approval cards:** pinned at the bottom of the timeline; show the exact tool name, full arguments (including the full shell command and cwd, with resolved secrets redacted), reason, and **Allow once**, **Allow for session**, **Deny** buttons. **Allow for session** explains that it applies only to the identical tool call (for `shell.exec`, the exact command and cwd; never a prefix or all shell commands), is cleared on permission-mode changes/session end, and never bypasses hard denials. Keyboard: Enter = Allow once, Escape = Deny when the card has focus. The card remains until answered or cancelled; Stop cancels and denies. Cards are host-rendered, never built from model/tool text.
- **Compaction markers:** show block-range prune/summary actions and complete summaries, with summary preview, `block_range`, and exact characters freed where available; merged summaries show their consolidated range and `[summary block I–J]` tag. Reminder events are log-only audit entries and are never replayed as historical messages; the currently active tail reminder tier is indicated in the context meter/top bar (soft/hard/enforced). `compaction/violation` is audit-only and never removes completed output; an enforced follow-up notice appears in the active tail indicator. Completed program cards show their block id (`block 14`) and exact nested tool counts, with the bare `[block 14]` footer shown after result truncation; tapping a marker toggles details, and originals remain visible in the raw event view (read-only). The protected current user message (active user message, or latest user message for idle Full compaction), in-flight step, and system prompt are not marked compactable. Failed/unclosed compaction transactions are visible in the raw event view as failed/interrupted and do not alter the transcript.
- **Retry/failure entries:** while a request is retrying, show an inline entry `Retrying request (2/3) · 4s` with the sanitized error summary; expandable for full details with copy. On final failure, show an inline failure entry with a clear error and instruct the user they can send again; there is no Resume button in v1. Streams without a terminal event are labelled interrupted and never auto-retried.
- **Errors/warnings:** typed, actionable, sanitized; secrets redacted. A killed worker or failed restart is shown inline without corrupting the transcript. Contiguous `provider_items_dropped` diagnostics (including legacy sessions) collapse into one summary warning row showing the total item count, record count, and per-reason counts (ADR 0032).
- **Project instructions notice:** when the workspace supplies `AGENTS.md` or `AGENTS.local.md`, a non-blocking notice at the top of the timeline names the loaded files; no approval or trust gate is required in v1.

## Composer and bottom bar

- Multi-line input with Markdown text and user image attachments; Enter sends, Shift+Enter inserts a newline; no @-mentions, audio, or video.
- **Image attachments:** file picker, drag-and-drop, and clipboard paste accept PNG/JPEG/WebP images; the composer shows previews with name, size, dimensions, and a remove control; an image-only message is allowed. Limits and format validation follow `[limits]`; rejection shows an inline error and never appends a message. When the active model's `image_input` capability is false, attach controls are disabled with a short reason pointing to Settings; Send validates capability and limits again. Sending images shows that they will be sent to the configured provider.
- Send becomes **Stop** whenever any work is active (streaming, retry wait, program execution, shell process, approval wait, compaction, model discovery). Stop is enabled immediately and interrupts without confirmation. When idle, the session input is editable and Send sends a new user message.
- Bottom bar: permission mode selector, context meter, active model/reasoning, and a short status text (`idle`, `streaming`, `running`, `awaiting approval`, `compacting`, `retrying`).
- **Context meter:** shows exact provider-reported `last_input_tokens` divided by effective input budget `E` (the hover text also reports the exact `last_cached_input_tokens` of that usage and notes that a compaction resets the cached prefix) (or `—` before the first provider `usage`, immediately after a committed compaction until the next response, or if an endpoint omits `usage` — never a synthetic estimate), percentage, and the active reminder/enforcement tier; clicking opens a small popover with exact token/model details (`u64`), ratios/thresholds, live summary count/chars, projected image count/bytes, and a **Full compaction** action (enabled when idle; it triggers complete compaction and shows progress; Stop cancels it). When the effective model context window is below 1,000,000, show a visible warning that the 1M baseline does not apply and thresholds were recomputed.
- Drafts are preserved per session while switching sessions in the run; restart persistence of drafts is not required.

## Settings

Settings are generated from the config schema. Every row shows label, help text, control, effective value, provenance badge (`default`, `discovered`, `user`), reset-to-default, and validation error inline; saving writes through `toml_edit` and applies to the next request. All v1 fields are live (no restart-only settings).

Sections:

1. **Provider & model** — provider selector/add/edit/delete, `display_name`; `base_url`, `api` (`responses` default / `chat_completions`), `prompt_cache_key` (boolean, default off: send the session id as the provider's `prompt_cache_key` for prefix-cache reuse; ADR 0033), `response_state` (`autodetect` default / `stateless` / `stateful`; `autodetect` starts stateful, explains the stateless fallback, and once a detection exists shows an "Autodetected: ... using stateless Responses" note refreshed from the response-state cache file; `stateful` carries recommended-for-media-heavy guidance, a retention/privacy caveat, and a persistent stateful indicator in the session header; the row is pinned to `stateless` for Chat Completions), `credential` (write-only key entry, masked preview, effective source `keychain`/`file`/`env`, fallback/retention warning, saving cleans stale alternate-store entries; or explicit `env:VAR`), `timeout_ms`, `max_retries`; model list with **Refresh models** / manual model add, model ID, `context_window` (1,000,000 fallback; sub-1M warning), `max_output_tokens`, `tool_calling` (required true), `image_input` (default off for unknown models), reasoning `supported`/ordered levels/default. Discovered/metadata fields show a `discovered` badge; overrides show `user`; resets remove the override.
2. **Agent** — `provider`/`model`, `reasoning`, `system_prompt` (multi-line), `output_limit_tokens`, `max_steps_per_turn`.
3. **Permissions** — `mode` (`read-only` / `workspace-write` / `danger-full-access`) with a clear warning for `danger-full-access`.
4. **Compaction** — `auto`, `reminder_ratio`, `hard_push_ratio`, `enforce_ratio`, `complete_ratio`, `retain_ratio`, `safety_margin_tokens`, `max_summary_chars` (`128,000` default), `reminder_interval_tokens` (`50,000` default; minimum new provider-reported input tokens before the same reminder tier repeats, `0` = every due request), with ordering validation (`0 < reminder < hard_push < enforce < complete < 1`, `retain` in `(0,1)`), sub-1M window warning and recomputed threshold values.
5. **Limits** — program timeout/max timeout, max output bytes, memory, tool calls, shell timeout, shell output cap, `max_image_bytes`, `max_images_per_message`, `max_message_image_bytes`.
6. **Data & About** — resolved XDG paths, workspace session count, app version, MITNC-1.0 license, log folder. No telemetry/update checks in v1.

Changing provider/model/protocol/`response_state` or compaction ratios mid-session opens a confirmation warning that the prompt cache/prefix, opaque reasoning items from the old origin, and any stateful Responses chain are invalidated; **Switch anyway / Cancel**. Settings changes never abort an in-flight request.

## Empty, loading, and error states

- **No workspace:** welcome card with **Open workspace** and a short note to configure a provider; Settings is still usable.
- **No provider/model configured:** composer disabled with a link to Settings.
- **Empty session:** composer focused, no placeholder assistant message.
- **Session load/replay error:** show filename/diagnostic, offer Open logs, do not overwrite the log. When the failure is a repairable truncated trailing record, also offer an explicit Repair truncated log action that first preserves the exact unreadable trailing bytes in the sibling `events.jsonl.truncated` artifact (never overwriting an existing artifact), truncates only those trailing bytes, reports the preserved artifact, and reloads the session; mid-log corruption and sequence gaps remain fatal and offer no repair.
- **Saving errors:** inline field error; config file unchanged.
- **App start:** load config and sessions; no network calls until the user sends a message or presses Refresh models.

## Accessibility and keyboard

- Logical focus order; every interactive control has a label; dialogs/cards trap focus and restore it. Keyboard shortcuts for new session, focus composer, send/stop (Escape while active), approve/deny, and opening Settings. IME/CJK input should work through egui's text input; basic high-DPI scaling is supported. Full screen-reader/AT-SPI certification, localization, and theme systems are post-v1.

## Not in v1

Skill browser/suggestions, memory browser, MCP/plugin settings, audio/video and other non-image attachments, image tools/output/generation, agent tree/task board, trajectory/audit timeline, cost/analytics dashboards, search index, themes/docking/multi-window, and export/import are post-v1. See [ADR 0017](../adr/0017-v1-bootstrap-scope.md) and [ADR 0018](../adr/0018-v1-image-input.md).

## Tests

- State-to-view mapping for idle/streaming/retrying/tool/approval/compacting/error states.
- Approval card actions and Stop cancellation (including exact-call session-grant explanation and re-prompt on changed command/cwd); Send/Stop state transitions; settings form validation, reset-to-default, provenance badges, save through `toml_edit`; credential fallback warning and stale-store cleanup.
- Image composer mapping: picker/paste/drop, preview/remove, image-only send, limit/format/capability inline errors, `image_input` toggle, provider-send notice, and timeline thumbnails/placeholders.
- Replay/rebuild of timeline from recorded sessions; compaction markers (block ranges, merged summary ranges, failed/unclosed transactions, bare `[summary block I–J]` tags) and context meter values (exact provider `last_input_tokens` or `—` when unmeasured/post-compaction, summary counts/chars, tier indicator, `<1M` warning); idle Full compaction with no eligible content shows a typed no-op/error without changing the timeline; stateful Responses toggle, retention/privacy caveat, persistent indicator, and chain-reset on config change; empty/error states.
