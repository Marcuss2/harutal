# Session and event log (v1)

A session is an append-only event log. Everything the model sees and the GUI shows is a projection of that log. User image bytes live in per-session content-addressed blobs referenced by events; v1 has no search index, analytics/cost, skills, memory, team, or plugin events.

## On-disk layout

```text
$XDG_DATA_HOME/harutal/sessions/<session-id>/     # default ~/.local/share/harutal/sessions/<session-id>/
├── events.jsonl     # header record + one event per line, append-only
├── session.lock     # advisory single-writer lock (pid + host)
└── blobs/
    └── <sha256>     # immutable image bytes, one file per content hash
```

- Session ids are time-sortable UUIDv7 strings.
- `events.jsonl` starts with a header record, then event records. Each line is one complete JSON object terminated by `\n`.
- A record is appended with a single write and flushed at event boundaries. Crash recovery keeps the longest valid, gap-free prefix; a malformed line after a valid prefix is recoverable, while a malformed line before a later valid event is a hard error.
- Only one writer may own a session at a time. A second app instance opens it read-only or refuses writes until the lock is released.
- No metadata file is authoritative; the sidebar derives workspace/updated/last-message from the header and log.
- **Image blobs:** user image attachments are stored as immutable content-addressed files at `blobs/<sha256>` (SHA-256 of raw bytes), never inside `events.jsonl`. Before appending a `user/message` that references an image, the host validates the file (PNG/JPEG/WebP magic bytes, dimensions, size/count limits), writes a temp file in `blobs/`, fsyncs, and renames it to `blobs/<sha256>`. Duplicate images in the session reuse the blob. Events carry only metadata (`sha256`, media type, byte count, width, height, optional display name), never base64. Missing or corrupt blobs are reported as typed attachment errors and shown as placeholders; they are never silently dropped. Blobs are local unencrypted files; v1 has no blob GC or cross-session deduplication.

### Header

```json
{
  "kind": "header",
  "format": 1,
  "session_id": "0190f3a0-7c1e-7b2a-9d55-2f7a5f0b6c11",
  "created_at": "2026-12-23T10:00:00Z",
  "workspace": "/home/user/project",
  "app_version": "0.0.0"
}
```

### Event envelope

```json
{
  "kind": "event",
  "seq": 42,
  "ts": "2026-12-23T10:00:03.120Z",
  "type": "tool/result",
  "data": { }
}
```

- `seq` is a per-session monotonic integer starting at 1; gaps are invalid.
- `ts` is UTC RFC 3339 with milliseconds.
- Unknown event types and unknown fields are preserved and skipped by projections that do not understand them.

### Schema versioning

`header.format` is a monotonically increasing integer for the event vocabulary. The app writes the current version. A breaking event change increments `format` and ships a deterministic, tested one-step converter that writes a new-format file atomically without editing the source log; unknown event types/fields are preserved. A session with a newer format than the app supports opens read-only. Exports/conversions are post-v1.

## Event types

Data fields are illustrative but names are stable once implemented. V1 message content is text, reasoning, summary, and user image blocks; tool call/result blocks are projection helpers.

### Session, turns, messages

| Type | Data |
|---|---|
| `system/message` | `{ content: ContentBlock[], sha256: string }` — appended when the rendered system prompt changes; the newest one is the current prompt |
| `turn/start` | `{ turn_id }` |
| `turn/end` | `{ turn_id, reason: "complete" \| "cancelled" \| "limit" \| "error" }` |
| `user/message` | `{ turn_id, content: ContentBlock[] }` |
| `assistant/message` | `{ turn_id, step_id, content: ContentBlock[], provider_items?: ProviderItem[], finish_reason? }` — completed assistant text/reasoning; provider items are opaque and origin-tagged |

### Requests and usage

| Type | Data |
|---|---|
| `request/header` | `{ request_id, turn_id, step_id, provider, model, api, reasoning?, prompt_sha256, sdk_sha256, estimated_input_tokens }` |
| `request/attempt` | `{ request_id, attempt, max_attempts, provider, model, api, reasoning? }` — one per provider attempt |
| `request/retry` | `{ request_id, attempt, max_attempts, delay_ms, error: { code, http_status?, message } }` |
| `request/failed` | `{ request_id, turn_id, step_id, attempts, error: { code, http_status?, message } }` — final failure; user may resend manually |
| `usage` | `{ request_id, attempt, input_tokens, output_tokens, reasoning_tokens?, cached_input_tokens? }` — no cost/pricing |

### Programs, tools, approvals

| Type | Data |
|---|---|
| `tool/call` | `{ call_id, turn_id, step_id, name, args, parent_call_id?, source: "model" \| "program" }` — `run_code` has `source:"model"`; nested host tools have `source:"program"` and parent id |
| `tool/result` | `{ call_id, name, content: ContentBlock[], value?: JsonValue, is_error, error_code?, duration_ms }` |
| `program/start` | `{ call_id, code, timeout_ms }` |
| `program/output` | `{ call_id, stream: "stdout" \| "stderr", text }` — coalesced chunks |
| `program/end` | `{ call_id, outcome: "ok" \| "error" \| "timeout" \| "abort" \| "output-limit" \| "worker-exit", duration_ms, value?, error? }` |
| `runtime/reset` | `{ reason: "stop" \| "timeout" \| "output_limit" \| "tool_call_limit" \| "worker_exit" \| "idle_eviction" \| "tool_set_change" \| "app_restart" }` — log-only; one event per lost worker state; projection injects a host runtime notice at its position |
| `approval/requested` | `{ approval_id, call_id, tool, args, reason? }` |
| `approval/decided` | `{ approval_id, decision: "once" \| "session" \| "deny", decided_by: "user" \| "policy" \| "cancelled" }` |

A top-level `run_code` call is a `tool/call` (`source:"model"`) whose program emits nested `tool/call` events (`source:"program"`, `parent_call_id`). Nested calls are never separate model-visible tool messages; only the outer `run_code` result is sent to the model.

### Compaction

| Type | Data |
|---|---|
| `compaction/reminder` | `{ message, estimated_tokens, effective_input_tokens, images: { count, bytes }, compactable: { from, to, count, tokens, tool_results } }` — log-only event; its message is injected as a runtime message in the next model request |
| `compaction/start` | `{ compaction_id, trigger: "model_blocks" \| "threshold" \| "overflow" \| "manual_complete" }` |
| `compaction/prune` | `{ compaction_id, block_id?, target_seq, replacement: ContentBlock[], reason: "tool-results-dropped" \| "images-dropped" }` — `target_seq` is the `tool/result` or `user/message` event whose content is replaced; `block_id` is present for tool results |
| `compaction/summary` | `{ compaction_id, block_range?: { from, to }, anchor_seq, shadowed_seqs: [u64], content: ContentBlock[], tokens_freed?, model? }` |
| `compaction/end` | `{ compaction_id, status: "ok" \| "failed" \| "cancelled", error? }` |

### Diagnostics

| Type | Data |
|---|---|
| `error` | `{ code, message, details? }` |
| `warning` | `{ code, message }` |

Diagnostics never contain resolved secret values. `error`/`warning` fields are sanitized before append.

## Content blocks and provider items

`ContentBlock` is a tagged union in v1: `text { text }`, `reasoning { text }`, `image { sha256, media_type: "image/png" | "image/jpeg" | "image/webp", bytes, width, height, name? }`, `tool_call { id, name, arguments }`, `tool_result { call_id, name, content }`, `summary { text }`. `image` blocks appear only inside `user/message` content (never assistant messages or tool results) and refer to session blobs; the other message events contain only text/reasoning/summary. Tool call/result blocks are used in projection data where convenient. Replacing an image block produces a text placeholder naming the attachment; the original `user/message` event remains in the log.

`ProviderItem` is an opaque JSON value with `origin: { provider, base_url, model, api, prefix_digest }` and `item`. It carries Responses reasoning/encrypted items, assistant `phase`, and Chat `reasoning_content`/provider reasoning fields. Items are sensitive user-derived data. Provider trace/raw HTTP capture is not stored in v1.

## Projections

### Model history

`derive_model_history(events)` walks events in `seq` order and yields the messages sent to the model.

1. Compute the active shadow map from `compaction/summary` (`shadowed_seqs` → emits at `anchor_seq`) and `compaction/prune` (`target_seq` → replacement). Newest active replacement wins; originals stay in the log.
2. Emit `user/message`, completed `assistant/message`, and projected `tool/call`/`tool/result` pairs. Only the outer `run_code` call/result is model-visible. A `compaction/reminder` emits its message as a runtime message at that point.
3. The newest `system/message` supplies the current system prompt; an older prompt is not replayed as history.
4. Provider items are replayed in order only when `origin` matches the current request's provider/base URL/model/protocol and `prefix_digest`; otherwise they are dropped and a warning is logged. `origin.prefix_digest` changes on any history edit (compaction/prune, prompt/tool change) and on model/protocol changes.
5. User image blocks resolve to their session blobs and are sent as inline base64 image content when the current model's `image_input` capability is true. If any projected image exists and `image_input` is false, request assembly fails with typed `CAPABILITY_UNSUPPORTED`; images are never silently omitted. A `compaction/prune` with `reason: "images-dropped"` replaces image blocks with their text placeholder, and the blob is no longer included in requests.
6. A `runtime/reset` event emits a short host runtime notice at its position (runtime content, never a `user/message` or system instructions); it explains that Python variables/imports were lost for the recorded reason, while files and the event log remain.

The projection is deterministic for the same log and format version. The GUI may show shadowed events separately without changing the model projection.

### UI projection

The GUI rebuilds from the session log on open and applies live events afterward: conversation items, program/tool cards, approval queue, inline retry/failure status, compaction markers, token meter, and running/idle state. UI-only state (scroll position, collapsed cards, drafts) is not part of the session log.

## Compaction semantics

- **Reminders:** appended by the host after a completed step when automatic compaction is enabled and estimated tokens reach `reminder_ratio * E` (default 0.70). The message is advisory and summarizes compactable blocks (from/to ids, count, tokens, tool results) and projected image count/bytes without listing every block; it is injected into the next request by projection and never stored as a user message.
- **Model-driven range compaction:** the model calls `context.compact` in a program with inclusive block ranges and/or `drop_images_before`. Accepted batches append `compaction/start {trigger:"model_blocks"}` → `compaction/prune` events for dropped tool results (`reason:"tool-results-dropped"`, block-scoped) or dropped user images (`reason:"images-dropped"`, target is the `user/message` seq; text blocks stay and image blocks become placeholders), and/or one `compaction/summary` per removed range (`block_range`, anchored at the first selected block's first seq, shadowing all selected blocks' seqs) → `compaction/end {status:"ok"}`. Validation and protection rules are in [agent-runtime.md](agent-runtime.md).
- **Complete compaction:** triggers are `threshold` (estimated tokens ≥ `complete_ratio * E`), `overflow` (context-overflow error), or `manual_complete` (GUI Full compaction). The host summarizes the oldest eligible span with the fixed template and keeps the recent tail; in the same transaction it replaces images in user messages before the retained tail with placeholders (excluding the active user message). Append `compaction/start` → image `compaction/prune` events → `compaction/summary` → `compaction/end`. The summarizer sees text placeholders, never image bytes. If summarization fails, append `failed` and leave history unchanged. Originals remain in the log.
- **Protected content:** the active user message, system prompt, and in-flight step are never shadowed. The most recent completed blocks are retained verbatim per `retain_ratio` (at least one complete block if available).
- **Bracketing:** every operation is bracketed by start/end. An unmatched start after a crash is treated as failed/interrupted on recovery; history stays readable.

## Cancellation and crash recovery

- Stop is a session command available while work is active. It interrupts retry/backoff sleeps, the in-flight model stream, the running Python program (kill worker process tree), pending host/shell calls and their process groups, approval waits, compaction summarization, and model discovery. It appends `turn/end {reason:"cancelled"}` or the operation's cancelled/failed event, discards uncommitted partial output, and never auto-retries. Completed effects remain logged.
- If a request fails after retries or has an unrecoverable stream error, `request/failed` is appended; the turn ends with `error` and the user can send again. There is no automatic Resume.
- On startup the store scans sessions and verifies the valid prefix; interrupted turns/programs/compactions are marked interrupted in the UI. It never rewrites history.
- Crash recovery keeps the longest valid prefix and does not delete unreadable tails; damaged files are reported to the user.
