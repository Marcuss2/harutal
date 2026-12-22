# Session and event log

A session is an append-only event log plus a small metadata file. Everything the model sees and everything the GUI shows is a projection of that log.

## On-disk layout

```text
$XDG_DATA_HOME/harutal/sessions/<session-id>/      # default ~/.local/share/harutal/sessions/<session-id>/
├── meta.json       # session metadata; atomically replaced
├── events.jsonl    # header line + one event per line, append-only
├── blobs/          # content-addressed payloads (attachments, large prompts/results)
└── session.lock    # advisory writer lock (pid + host)
```

- Session ids are time-sortable UUIDv7 strings.
- `events.jsonl` starts with a header record, then event records. Each line is a complete JSON object terminated by `\n`.
- A record is appended with a single write; the log is flushed at event boundaries. Crash recovery truncates to the longest valid, gap-free prefix. A malformed line after a valid prefix is recoverable; a malformed line before a later valid event is a hard error.
- Payloads above 256 KiB (attachments, rendered prompts, large tool results) are stored as blobs named by SHA-256. Events carry `{ "blob": "<sha256>", "bytes": N, "preview": "..." }` and the store resolves the full value on read. Blobs are immutable and garbage-collected only when no session references them.

### Header

```json
{
  "kind": "header",
  "format": 1,
  "session_id": "0190f3a0-7c1e-7b2a-9d55-2f7a5f0b6c11",
  "created_at": "2026-12-21T22:00:00Z",
  "workspace": "/home/user/project",
  "parent": null,
  "app_version": "0.0.0"
}
```

`parent` links a teammate or RLM child session to its creator. Root sessions have `null`.

### Event envelope

```json
{
  "kind": "event",
  "seq": 42,
  "ts": "2026-12-21T22:00:03.120Z",
  "type": "tool/result",
  "data": { }
}
```

- `seq` is a per-session monotonic integer starting at 1. Gaps are invalid.
- `ts` is UTC RFC 3339 with milliseconds.
- Unknown event types and unknown provider payload fields are preserved and skipped by projections that do not understand them.

### Schema versioning and conversions

- `header.format` is a monotonic integer schema version for the event vocabulary. The app writes the current version; older versions are read through deterministic, tested one-step converters. A breaking event-shape or semantics change increments `format` and ships a converter.
- Conversion writes a new-format file atomically, keeps the original and a backup, and never edits the source log in place. Converters preserve unknown event types and raw provider fields; they do not silently drop data they do not understand.
- A session with a newer `format` than the app supports is opened read-only and refuses writes until a newer app converts it. Exports are read-only projections of the current format.

### Metadata

`meta.json` holds the session title, workspace, selected agent/model, parent session, child sessions, last-updated timestamp, and event count. It is a cache of derivable facts for the sidebar; the log remains authoritative.

## Event types

The initial vocabulary is below. Data fields are illustrative but names are stable once implemented.

### Session and turn

| Type | Data |
|---|---|
| `session/title` | `{ title, source: "user" \| "model" }` |
| `session/agent-selected` | `{ agent, model, reasoning? }` |
| `session/workspace-changed` | `{ workspace }` |
| `session/memory-mode` | `{ mode: "off" \| "session" \| "project" \| "shared", source: "default" \| "project" \| "session-override", previous?: "off" \| "session" \| "project" \| "shared" }` |
| `session/settings-changed` | `{ changes: { key: { from, to } }, source: "user" \| "session", prefix_invalidated: bool, reasoning_invalidated: bool, cache_invalidated: bool }` — non-secret values only; applies to the next model request |
| `workspace/trust-changed` | `{ workspace, trusted: bool, approved_by: "user", warning_acknowledged: bool }` |
| `turn/start` | `{ turn_id }` |
| `turn/end` | `{ turn_id, reason: "complete" \| "cancelled" \| "limit" \| "error" }` |

### Messages and requests

| Type | Data |
|---|---|
| `user/message` | `{ turn_id, content: ContentBlock[], source?: "user" \| "system" \| "team" }` |
| `assistant/message` | `{ turn_id, step_id, content: ContentBlock[], finish_reason?, usage? }` |
| `system/message` | `{ content: ContentBlock[], digest: string }` (logged when the rendered system prompt changes) |
| `runtime/reminder` | `{ kind: "context-pressure" \| "skill" \| "team" \| "other", content: ContentBlock[] }` |
| `request/header` | `{ request_id, turn_id, step_id, provider, model, model_alias?, reasoning?, api, agent, tool_sdk_digest, prompt_digest, context_tokens }` |
| `request/attempt` | `{ request_id, turn_id, step_id, attempt, max_retries, provider, model, model_alias?, api, retry_of?, resumed_from? }` — one per provider attempt; `resumed_from` records a user-triggered Resume, a fresh budget, and no new `user/message` |
| `request/retry` | `{ request_id, attempt, max_retries, delay_ms, next_attempt_at, error: { code, http_status?, message } }` — log-only; drives the inline retry entry and countdown |
| `request/failed` | `{ request_id, turn_id, step_id, attempts, resumable, error: { code, http_status?, message }, partial_output? }` — shown inline with copy and Resume when `resumable` |
| `usage` | `{ request_id, attempt, turn_id, step_id, provider, model, model_alias?, api, input_tokens, cached_input_tokens?, output_tokens, reasoning_tokens?, cost?: { amount, currency, source: "preset" \| "provider" \| "user", pricing_snapshot? } }` — cost is optional; unknown is never stored as zero |
| `cost/adjustment` | `{ request_id?, turn_id?, amount, currency, source: "user", note? }` — optional manual cost correction; the original `usage` stays immutable and totals use the latest adjustment |

`ContentBlock` is a tagged union: `text`, `reasoning`, `tool_call`, `tool_result`, `image`, `audio`, `video`, `file`, `attachment_ref`, `summary`. Images and files are normally `attachment_ref` blocks pointing to blobs; text may be inline or a blob reference. Concrete media blocks (ADR 0015): `audio { attachment_id, mime, duration_ms, channels, sample_rate_hz, source: "user" | "model", transcript? }` and `video { attachment_id, mime, duration_ms, width?, height?, frames?: [{ attachment_id, timestamp_ms }], source: "user" }`. Media bytes live in content-addressed blobs; raw capture elides inline base64 to blob references.

### Tools, programs, approvals

| Type | Data |
|---|---|
| `tool/call` | `{ call_id, turn_id, step_id, name, args, parent_call_id?, source: "model" \| "program" \| "mcp" }` |
| `tool/result` | `{ call_id, name, content: ContentBlock[], value?: JsonValue, is_error, error_code?, duration_ms, attachments? }` |
| `program/start` | `{ call_id, language, code, timeout_ms, sandbox }` |
| `program/output` | `{ call_id, stream: "stdout" \| "stderr", text }` (coalesced chunks) |
| `program/end` | `{ call_id, outcome: "ok" \| "error" \| "timeout" \| "abort" \| "output-limit" \| "sandbox-unavailable", duration_ms, value?, error? }` |
| `approval/requested` | `{ approval_id, call_id, tool, args, risk, sandbox, justification? }` |
| `approval/decided` | `{ approval_id, decision: "once" \| "session" \| "always" \| "deny", decided_by: "user" \| "policy" \| "timeout" }` |
| `plugin/approval-decided` | `{ plugin_id, plugin_source: "user" \| "project", package_hash, decision: "hooks-approved" \| "hooks-revoked" \| "hooks-invalidated" \| "denied", decided_by: "user" \| "policy", reason? }` |
| `hook/event` | `{ plugin_id, plugin_source, hook_event: "SessionStart" \| "UserPromptSubmit" \| "PreToolUse" \| "PostToolUse" \| "Stop", handler_digest, outcome: "context" \| "no_opinion" \| "allow" \| "deny" \| "continue" \| "failure", reason?, context?, context_bytes?, duration_ms, error? }` — appended for every invocation; additional context is recorded as an untrusted user-role block with provenance, never as system text |

A top-level `run_code` call is a `tool/call` whose program emits nested `tool/call` events with `parent_call_id` set to the top-level call id. Nested calls are not visible to the LLM as separate tool messages; only the program's final result is.

### Compaction

| Type | Data |
|---|---|
| `compaction/reminder` | `{ kind: "soft" \| "hard", source: "schedule" \| "command", enforced: bool, estimated_tokens, context_window, next_reminder_tokens, complete_compact_tokens, message, index: [{ block_id, seqs, tokens, tool_results, images, audio?, video?, protected? }] }` |
| `compaction/start` | `{ compaction_id, trigger: "model_blocks" \| "threshold" \| "manual_blocks" \| "manual_complete" \| "overflow", model? }` |
| `compaction/violation` | `{ reminder_seq, attempt, reason: "no-block-action" \| "disallowed-tool", tool?, call_id? }` |
| `compaction/summary` | `{ compaction_id, block_id?, kind: "block" \| "complete", anchor_seq, shadowed_seqs: [u64], content: ContentBlock[], model?, usage?, tokens_freed?, truncated? }` |
| `compaction/prune` | `{ compaction_id, block_id?, target_seq, replacement: ContentBlock[], reason: "tool-results-dropped" \| "images-dropped" \| "audio-dropped" \| "video-dropped" \| "tool-output" \| "image" \| "audio" \| "video" \| "manual" }` |
| `compaction/end` | `{ compaction_id, status: "ok" \| "failed" \| "cancelled", tokens_freed?, error? }` |

### Skills

| Type | Data |
|---|---|
| `skill/suggestion` | `{ suggestion_id, name, description, source: "agent" \| "background", snapshot_seq, author_agent, author_session }` |
| `skill/suggestion-edited` | `{ suggestion_id, name, description, edited_by: "user" }` |
| `skill/suggestion-accepted` | `{ suggestion_id, target: "project" \| "global", name, description, path, approver: "user" }` |
| `skill/suggestion-failed` | `{ suggestion_id, target, path, error, attempt }` (destination untouched; suggestion stays pending) |
| `skill/suggestion-resolved` | `{ suggestion_id, outcome: "installed" \| "rejected", target?, path?, bundle_hash?, previous_hash?, lint?, decided_by: "user" \| "host", reason? }` |

A suggestion exists in the session log as name, description, snapshot seq, edits, accepted target, and outcome; no skill content exists at suggestion time. Only after acceptance does the internal authoring subagent write a bundle under Data `pending/skills/<suggestion-id>/bundle/`, which holds the full `SKILL.md`, supporting files, scan results, and lint findings until atomic promotion or rejection. The session log never stores a resolved secret value. Resolution is appended to the originating session (immediately if active, otherwise when the store next appends) and to State-root `skill-approvals.jsonl` (including bundle and previous hashes).

### Memory

| Type | Data |
|---|---|
| `memory/write` | `{ entry_id, scope: "session" \| "project" \| "shared:<name>", kind, hash, preview, source_session, source_seq, author, trust }` |
| `memory/update` | `{ entry_id, version, old_hash, new_hash, preview, source_session, source_seq, author }` |
| `memory/forget` | `{ entry_id, tombstone: true, reason?, source_session, source_seq, author }` |

Memory tool calls are also logged as ordinary `tool/call`/`tool/result` events (`mcp__memory__*`). The `memory/*` events are log-only audit records; they carry ids, scope, hashes, and redacted previews, never full content or secrets. The memory database keeps its own append-only audit journal; the session log and memory store are cross-referenced by entry id and source seq. Pinned-memory injection is recorded in `request/header` by content hash, not as a user message.

### Team

| Type | Data |
|---|---|
| `team/member` | `{ agent_id, name, parent_agent_id?, agent_def, session_id, status }` |
| `team/message` | `{ message_id, from, to, content: ContentBlock[], delivered_seq? }` |
| `team/task` | `{ task_id, revision, title, description, status, owner?, blocked_by, write_scopes, lease_expires_at? }` |
| `rlm/call` | `{ call_id, parent_agent_id, child_agent_id, depth, agent, model, usage?, stop_reason, duration_ms }` |

### Diagnostics

`error` and `warning` carry `{ code, message, details? }`. Diagnostics never contain resolved secret values.

## Projections

### Model history

`derive_model_history(events, options)` walks events in `seq` order and yields the messages sent to the model.

1. Compute the active shadow map. A `compaction/summary` shadows its `shadowed_seqs`; a `compaction/prune` shadows its `target_seq` with replacement content. Later compactions may shadow an earlier summary event; the newest active replacement wins.
2. Walk events in order. If an event is shadowed:
   - If it is the `anchor_seq` of an active summary, emit that summary's content once at this position.
   - If it is the `target_seq` of an active prune, emit the replacement content at this position.
   - Otherwise skip it.
3. Emit user, assistant, system, and runtime-reminder messages in order. Tool calls/results become the protocol's native assistant/tool messages (Chat Completions) or function-call items (Responses). Nested program calls are not emitted; only the outer `run_code` result is.
4. The newest `system/message` is emitted as the system prompt; an older system message is replaced only when a new one is logged. The model provider receives one system prompt at the start of the request.

The projection is deterministic: same events and same format version produce the same history. The GUI can ask for a different view (for example, "show shadowed events") without changing the model projection. Opaque provider items (Responses reasoning/encrypted content, assistant `phase`, Chat `reasoning_content`) are carried with the message that produced them and are replayed only while the provider/model/protocol/prefix digest is unchanged; compaction or pruning invalidates them and logs a warning.

### UI projection

The UI receives live events and maintains derived views: conversation items, inline request retry/failure entries with Resume, tool/program cards, approval queue, compaction markers, pending suggestions with editable name/description and authoring status, resolved suggestions, agent tree, task board, usage totals. Every active operation shows a live status with Cancel/Stop; Stop is always available while work is in flight. The GUI rebuilds these views from a session snapshot on open. UI-only state (scroll position, collapsed cards, drafts) is not part of the session log.

### Analytics projection

Analytics is derived from `request/attempt`, `request/failed`, `usage`, and `cost/adjustment` events. Every attempt is attributed to its provider, protocol, wire model ID, and local alias snapshot, including failed attempts. It reports request counts, latency, tokens (input, output, reasoning, cached input), cache hit rate, optional cost, and stop/retry counts, per request, session, model, provider, and agent tree. Cost is summed only when known; unpriced requests are counted separately and never treated as zero. Historical rows keep the pricing snapshot recorded at the time; a later price change creates new rows, not rewritten history. Attribution and token usage are always recorded locally; telemetry to external services stays off.

### Search index

A rebuildable SQLite FTS5 database indexes message text, tool results, and summaries. It is derived data under the Cache root (`$XDG_CACHE_HOME/harutal/search.sqlite`, default `~/.cache/harutal/search.sqlite`): deleting it loses nothing and the index rebuilds from session logs. Search results link to `session_id` and `seq`.

## Compaction semantics

- **Reminders.** After each tool-call step, the host compares estimated projected tokens with the reminder schedule: first at `reminder_start_tokens` (default 350,000), then every `reminder_step_tokens` (default 50,000). Below `soft_until_tokens` (default 500,000) the reminder is soft; at or above it the reminder is a hard push. A reminder is a log-only `compaction/reminder` event plus an injected runtime message in the next request; it is never stored as a user message.
- **Skill suggestions.** Pending suggestions and accepted authoring never defer reminders, hard-push enforcement, complete compaction, overflow recovery, or manual compaction. The suggestion record stores its own `snapshot_seq` and context snapshot, and an accepted authoring subagent holds a frozen snapshot, so compaction cannot lose the review or authoring material.
- **Hard enforcement.** With `hard_push_enforcement` enabled (default off), a hard push restricts the next program's nested tool calls to `context.compact`, `context.stats`, and the built-in memory server's read/write tools; other calls fail with `compaction_required`. Memory writes are allowed beforehand but do not satisfy the required block action. If the program ends without a valid block action, the host appends `compaction/violation`, returns a typed error, allows one retry, then falls back to complete compaction (or a typed turn error). `/compact` turns on the same enforcement for the next step regardless of the global setting; `/compact override` (alias `/compact-hard`) runs complete compaction immediately.
- **Model-driven per-block compaction.** The model calls `context.compact({ blocks: [...] })` from code mode. Each block entry sets booleans `drop_tool_results`, `drop_images`, `drop_audio`, `drop_video`, `remove_block`; `summary` is required if and only if `remove_block` is true. The host validates block membership, protected blocks (system prompt, active user message, in-flight block), boolean combinations, summary size/shrink, and applies the batch atomically. Drops produce placeholder replacements naming the original attachment/seq (video frames are images; `drop_video` drops the video block and its derived frames); `remove_block` produces a block summary. It appends one bracketed transaction (`compaction/start` with trigger `model_blocks`, per-block `compaction/prune` or `compaction/summary`, `compaction/end`).
- **Complete compaction (last resort).** At `complete_compact_tokens` (user-set; default derived from the model window using the requested output reservation), on `/compact override` (alias `/compact-hard`) or GUI "Full compaction", or after a context-overflow error, the host summarizes the oldest eligible span with a designated summarization model (or the current model), keeping the retained tail, and appends `compaction/start` (trigger `threshold`/`manual_complete`/`overflow`), `compaction/summary`, `compaction/end`. If summarization fails, the turn fails with a clear error rather than silently truncating.
- **Pruning.** Oversized tool results are replaced in the projection with head + marker + tail; originals remain in the log. Images may be offloaded to placeholders when the model's image budget is exceeded; audio/video attachments follow the same blob/offload rules. Per-block drops replace tool results, images, audio, or video with placeholders naming the original seq/attachment; originals remain in the log.
- **Retention.** Complete compaction keeps the most recent span (configured by ratio or tokens) verbatim. The active user message, system prompt, and in-flight block are never shadowed; per-block actions may target older completed blocks.
- **Bracketing.** `compaction/start` and `compaction/end` bracket every operation. A crash between them leaves an unmatched start; on recovery the operation is treated as failed and the log remains readable.

Every compaction event is part of the append-only trajectory and audit log: reminders (soft/hard, token counts, block index), enforcement violations, block actions (booleans, summary, shadowed seqs), placeholders, complete compactions (trigger, span, model, usage, tokens freed), and failures. The trajectory view shows them in order alongside input/model/tool lanes.

Exact trigger thresholds and the compaction tool schema are in [agent-runtime.md](agent-runtime.md).

## Cancellation and crash recovery

- Cancellation is a session command and a user promise. Stop is available while any work is active and preempts every wait: retry/cooldown sleeps, protocol fallback, an in-flight model stream, program execution (kill the process tree), pending tool and MCP calls, approval waits, compaction, skill authoring, plugin hook handlers (kill process tree), media recording/decoding/streaming/playback, owned child work, and model discovery/fetch. It appends `turn/end` with reason `cancelled` (or the matching operation-end event) and discards uncommitted partial output. Completed effects remain logged. Cancelled work is never auto-retried.
- **Resume after exhausted retries.** When `request/failed` is `resumable`, the failure entry offers Resume. It appends a new `request/attempt` with `resumed_from`, a fresh retry budget, and no new `user/message`; provisional partial output is discarded or marked shadowed before the attempt. The failed attempt and its events remain in the log. Stop during retry waits or streaming behaves like any other cancellation.
- On startup, the store scans unfinished sessions, verifies the valid prefix, and marks unmatched starts (turns, programs, compactions) as interrupted in the UI. It never rewrites history.
- Only one writer may own a session at a time. A second app instance opens the session read-only or refuses to write until the lock is released.
