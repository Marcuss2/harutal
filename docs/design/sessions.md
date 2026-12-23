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
| `request/header` | `{ request_id, turn_id, step_id, provider, model, api, response_state, previous_response_id?, reasoning?, prompt_sha256, sdk_sha256, estimated_input_tokens }` — `response_state` is `stateless` or `stateful`; `previous_response_id` is present only for a stateful Responses chain continuation |
| `request/attempt` | `{ request_id, attempt, max_attempts, provider, model, api, reasoning? }` — one per provider attempt |
| `request/retry` | `{ request_id, attempt, max_attempts, delay_ms, error: { code, http_status?, message } }` |
| `request/failed` | `{ request_id, turn_id, step_id, attempts, error: { code, http_status?, message } }` — final failure; user may resend manually |
| `usage` | `{ request_id, attempt, input_tokens, output_tokens, reasoning_tokens?, cached_input_tokens? }` — no cost/pricing |
| `response/chain` | `{ chain_id, response_id, provider, model, api: "responses", request_id }` — recorded only after a completed, accepted response (`response.completed`); the chain advances on that response. Never advanced for incomplete, failed, cancelled/Stop, or malformed responses; chain ids are origin-bound and never leave the provider |
| `response/chain-reset` | `{ reason: "compaction" \| "history_edit" \| "model" \| "provider" \| "protocol" \| "prompt" \| "tools" \| "response_state" \| "manual" \| "chain_expired" \| "restart", previous_response_id? }` — emitted before the next request when a projection edit or configuration change invalidates the chain; that request sends the full projected history with `store: true` and starts a new chain (ADR 0026/0027) |

### Programs, tools, approvals

| Type | Data |
|---|---|
| `tool/call` | `{ call_id, turn_id, step_id, name, args, parent_call_id?, source: "model" \| "program" }` — `run_code` has `source:"model"`; nested host tools have `source:"program"` and parent id |
| `tool/result` | `{ call_id, name, content: ContentBlock[], value?: JsonValue, is_error, error_code?, duration_ms }` |
| `program/start` | `{ call_id, code, timeout_ms }` |
| `program/output` | `{ call_id, stream: "stdout" \| "stderr", text }` — coalesced chunks |
| `program/end` | `{ call_id, outcome: "ok" \| "error" \| "timeout" \| "abort" \| "output-limit" \| "worker-exit", duration_ms, value?, error? }` |
| `runtime/reset` | `{ reason: "stop" \| "timeout" \| "output_limit" \| "tool_call_limit" \| "worker_exit" \| "idle_eviction" \| "tool_set_change" \| "app_restart" }` — log-only; one event per lost worker state; projection injects a host runtime notice at its position |
| `block/completed` | `{ block_id, first_seq, last_seq, tokens, tool_results, tools: { <name>: count }, preview }` — one per completed top-level step; ids are sequential `b1`, `b2`, ...; `tokens` is a frozen approximate count and `preview` is a bounded one-line summary |
| `approval/requested` | `{ approval_id, call_id, tool, args, reason? }` |
| `approval/decided` | `{ approval_id, decision: "once" \| "session" \| "deny", decided_by: "user" \| "policy" \| "cancelled" }` |

A top-level `run_code` call is a `tool/call` (`source:"model"`) whose program emits nested `tool/call` events (`source:"program"`, `parent_call_id`). Nested calls are never separate model-visible tool messages; only the outer `run_code` result is sent to the model. A completed top-level step (including a final-text step with no tool call) is a block with a stable `block_id`; nested tool calls share their step's block. `block/completed` freezes the block's approximate tokens and nested tool counts when the step completes and is appended before any after-step threshold/reminder/compaction evaluation, so that evaluation sees the just-completed block; later estimates never rewrite it (ADR 0024/0027).

### Compaction

| Type | Data |
|---|---|
| `compaction/reminder` | `{ tier: "soft" \| "hard" \| "enforced", message, estimated_tokens, effective_input_tokens, images: { count, bytes }, compactable: { from, to, count, tokens, tool_results } }` — log-only audit event of a delivered reminder; never projected at its historical position. In stateless mode the host appends the active reminder at the request tail on every request when due; in stateful Responses mode it is appended only on a tier transition or first request of a new chain when still due (ADR 0025/0027) |
| `compaction/start` | `{ compaction_id, trigger: "model_blocks" \| "threshold" \| "overflow" \| "manual_complete" }` |
| `compaction/prune` | `{ compaction_id, block_id?, target_seq, replacement: ContentBlock[], reason: "tool-results-dropped" \| "images-dropped" }` — `target_seq` is the `tool/result` or `user/message` event whose content is replaced; `block_id` is present for tool results |
| `compaction/summary` | `{ compaction_id, block_range?: { from, to }, anchor_seq, shadowed_seqs: [u64], content: ContentBlock[], tokens_freed?, model? }` |
| `compaction/violation` | `{ step_id, reason }` (e.g. `no_compaction`, `invalid_compaction`) — audit-only record that an enforcement-tier step ended without a valid `context.compact`; it never withholds or changes projection, and the next non-final step without a valid compaction triggers complete compaction (ADR 0027) |
| `compaction/end` | `{ compaction_id, status: "ok" \| "failed" \| "cancelled", error? }` |

### Diagnostics

| Type | Data |
|---|---|
| `error` | `{ code, message, details? }` |
| `warning` | `{ code, message }` |

Diagnostics never contain resolved secret values. `error`/`warning` fields are sanitized before append.

## Content blocks and provider items

`ContentBlock` is a tagged union in v1: `text { text }`, `reasoning { text }`, `image { sha256, media_type: "image/png" | "image/jpeg" | "image/webp", bytes, width, height, name? }`, `tool_call { id, name, arguments }`, `tool_result { call_id, name, content }`, `summary { text }`. `image` blocks appear only inside `user/message` content (never assistant messages or tool results) and refer to session blobs; the other message events contain only text/reasoning/summary. Tool call/result blocks are used in projection data where convenient. Replacing an image block produces a text placeholder naming the attachment; the original `user/message` event remains in the log.

`ProviderItem` is an opaque JSON value with origin `{ provider, base_url, model, api, prompt_sha256, sdk_sha256 }` and `item`, anchored to the assistant message/block that produced it (ADR 0025). It carries Responses reasoning/encrypted items, assistant `phase`, and Chat `reasoning_content`/provider reasoning fields. Items are replayed in order only when the origin identity matches and the containing block remains untouched in projection; compacting earlier blocks, pruning earlier tool results, or dropping earlier images does not invalidate untouched later/active blocks. Items are dropped for their own block when it is altered/removed, or all items when the model, provider, base URL, protocol, system prompt, tools, or SDK change. There is no global `prefix_digest`. Items are sensitive user-derived data. Provider trace/raw HTTP capture is not stored in v1.

## Projections

### Model history

`derive_model_history(events)` walks events in `seq` order and yields the messages sent to the model.

1. Compute the active shadow map from `compaction/summary` (`shadowed_seqs` → emits at `anchor_seq`) and `compaction/prune` (`target_seq` → replacement). Newest active replacement wins; originals stay in the log. `compaction/violation` is audit-only and never changes projection.
2. Emit `user/message`, completed `assistant/message`, and projected `tool/call`/`tool/result` pairs. Only the outer `run_code` call/result is model-visible. A final-text step's `assistant/message` is emitted in order without a synthetic tool result.
3. The newest `system/message` supplies the current system prompt; an older prompt is not replayed as history.
4. Provider items are replayed in order only when their origin identity `{provider, base_url, model, api, prompt_sha256, sdk_sha256}` matches the current request and their containing block remains untouched in projection; otherwise they are dropped and a warning is logged. Compacting earlier blocks, pruning earlier tool results, or dropping earlier images never drops items for untouched later/active blocks. Items for a block are dropped when that block's output is altered/removed, and all items are dropped on provider/base URL/model/protocol/system-prompt/tools/SDK changes (ADR 0025).
5. User image blocks resolve to their session blobs and are sent as inline base64 image content when the current model's `image_input` capability is true. If any projected image exists and `image_input` is false, request assembly fails with typed `CAPABILITY_UNSUPPORTED`; images are never silently omitted. A `compaction/prune` with `reason: "images-dropped"` replaces image blocks with their text placeholder, and the blob is no longer included in requests.
6. When a completed tool-step block's outer `run_code` result is first projected, append its frozen footer (`[block b14 · ~12.4k tok · fs.read×3 · shell.exec×1]`) to that result. It is included before the result is ever sent, never recomputed, and disappears when the block is shadowed/removed. Final-text blocks have no `run_code` result and therefore no footer (their ids appear in `context.stats`/reminders).
7. `compaction/reminder` is log-only and is never emitted at its historical position: in stateless mode the host appends one currently active reminder (soft, hard, or enforced) at the request tail after projected history; in stateful Responses mode the reminder is appended only on a tier transition (highest applicable tier once if skipped) or on the first request of a new chain while still due, never repeated unchanged. Old reminder events are not replayed.
8. A `runtime/reset` event emits a short host runtime notice at its position (runtime content, never a `user/message` or system instructions); it explains that Python variables/imports were lost for the recorded reason, while files and the event log remain.
9. Stateful Responses (`response_state = "stateful"`) sends only new input items against the current chain (`previous_response_id`) using the same projection as its source of truth. The chain tip advances only after a completed, accepted response (`response.completed`), never on incomplete, failed, cancelled/Stop, or malformed responses. Any compaction/history edit, model/provider/protocol/system-prompt/tools change, state toggle, manual reset, or chain-expiry recovery emits `response/chain-reset` before the next request and starts a new chain from the full projected history (ADR 0026/0027).

The projection is deterministic for the same log and format version. The GUI may show shadowed events separately without changing the model projection.

### UI projection

The GUI rebuilds from the session log on open and applies live events afterward: conversation items, program/tool cards, approval queue, inline retry/failure status, compaction markers, token meter, and running/idle state. UI-only state (scroll position, collapsed cards, drafts) is not part of the session log.

## Compaction semantics

- **Blocks:** each completed top-level step (including a final-text step with no tool call) gets a sequential `bN` id in block completion order, recorded by `block/completed` with frozen approximate tokens, nested tool counts, and a one-line preview; `block/completed` is appended before after-step threshold/reminder/compaction evaluation. Blocks in progress, the active user message, and the system prompt are protected. A final-text block has zero tool results, so `drop_tool_results` leaves it unchanged and only `remove_block` can compact it; a final-text answer ends the turn without a forced compaction request (ADR 0024/0027).
- **Thresholds:** effective input budget `E = max(0, W - O - B)` where `W` is the model context window (unknown fallback 1,000,000), `O` is `output_limit_tokens`, and `B` is `safety_margin_tokens`. Ratios of `E`: `reminder_ratio = 0.40` (soft), `hard_push_ratio = 0.50`, `enforce_ratio = 0.60`, `complete_ratio = 0.80`; `retain_ratio = 0.20`; `max_summary_tokens = 4096`. Configured/discovered windows below 1M trigger a visible warning and recomputed/clamped thresholds. On a 1M window the tiers are about 396k, 495k, 594k, and 792k tokens.
- **Reminders (soft/hard/enforced):** appended by the host after a completed step when automatic compaction is enabled and estimated tokens reach `reminder_ratio * E`. Each tier records its `tier` and message for audit, summarises compactable blocks (from/to ids, count, tokens, tool results), projected image count/bytes, and the coding SelfCompact rubric without listing every block. `compaction/reminder` is log-only and never projected at a historical position. In stateless mode one active reminder is appended at the request tail while due, replaced when the tier rises and cleared when compaction drops tokens below the tier. In stateful Responses mode input persists in the provider chain, so reminders are appended only on tier transitions or the first request of a new chain while still due; unchanged tiers are not repeated and the model uses `context.stats`/`context.recall` for fresh block state (ADR 0027). Hard-push text is harsher than soft; enforced adds the enforcement rules (ADR 0024/0025).
- **Enforcement:** at `>= enforce_ratio * E`, the step's tool calls run normally (including `context.recall`), and a completed step's model-visible output is never withheld. If a step ends without a valid committed `context.compact`, the host appends audit-only `compaction/violation { step_id, reason }` and one enforced tail notice for the next request; if that next non-final step also commits no valid compaction, the host runs complete compaction before the following request. A final-text answer ends the turn without a forced summarization request. A valid compaction clears the violation state; enforcement reapplies only if projected tokens remain at or above the enforce threshold. Side effects, Monty state, output, and any stateful chain stay in sync (ADR 0027).
- **Model-driven range compaction:** the model calls `context.compact` in a program with inclusive block ranges and/or `drop_images_before` (`"bN"` or `"active"`; a previously removed completed block id remains valid, and `"active"` cuts before the active user message). Each range sets `drop_tool_results` and/or `remove_block` (which requires a non-empty smaller `summary`); summaries are inline in v1, never warm-KV host calls. Accepted batches append `compaction/start {trigger:"model_blocks"}` → `compaction/prune` events for dropped tool results (`reason:"tool-results-dropped"`, block-scoped) or dropped user images (`reason:"images-dropped"`, target is the `user/message` seq; text blocks stay and image blocks become placeholders), and/or one `compaction/summary` per removed range (`block_range`, anchored at the first selected block's first seq, shadowing all selected blocks' seqs) → `compaction/end {status:"ok"}`. `context.recall` can reconstruct original text of any block from the log. Validation and protection rules are in [agent-runtime.md](agent-runtime.md).
- **Complete compaction:** triggers are `threshold` (estimated tokens ≥ `complete_ratio * E`), `overflow` (context-overflow error), or `manual_complete` (GUI Full compaction). The host summarizes the oldest eligible span with the fixed template and keeps the recent tail; in the same transaction it replaces images in user messages before the retained tail with placeholders (excluding the active user message). Append `compaction/start` → image `compaction/prune` events → `compaction/summary` → `compaction/end`. The summarizer sees text placeholders, never image bytes. If summarization fails, append `failed` and leave history unchanged. Originals remain in the log.
- **Protected content:** the active user message, system prompt, and in-flight step are never shadowed. The most recent completed blocks are retained verbatim per `retain_ratio` (at least one complete block if available).
- **Bracketing:** every operation is bracketed by start/end. An unmatched start after a crash is treated as failed/interrupted on recovery; history stays readable.

## Cancellation and crash recovery

- Stop is a session command available while work is active. It interrupts retry/backoff sleeps, the in-flight model stream, the running Python program (kill worker process tree), pending host/shell calls and their process groups, approval waits, compaction summarization, and model discovery. It appends `turn/end {reason:"cancelled"}` or the operation's cancelled/failed event, discards uncommitted partial output, and never auto-retries. Completed effects remain logged.
- If a request fails after retries or has an unrecoverable stream error, `request/failed` is appended; the turn ends with `error` and the user can send again. There is no automatic Resume.
- On startup the store scans sessions and verifies the valid prefix; interrupted turns/programs/compactions are marked interrupted in the UI. It never rewrites history.
- Crash recovery keeps the longest valid prefix and does not delete unreadable tails; damaged files are reported to the user.
