# Session and event log (v1)

A session is an append-only event log. Everything the model sees and the GUI shows is a projection of that log. User image bytes live in per-session content-addressed blobs referenced by events; v1 has no search index, analytics/cost, skills, memory, team, or plugin events.

## On-disk layout

```text
$XDG_DATA_HOME/harutal/sessions/<session-id>/     # default ~/.local/share/harutal/sessions/<session-id>/
├── events.jsonl     # active segment: header record + one event per line, append-only
├── segments/        # immutable compressed sealed segments after compaction splits
│   └── <first>-<last>-<sha256>.jsonl.zst
├── session.lock     # advisory single-writer lock (pid + host)
└── blobs/
    └── <sha256>     # immutable image bytes, one file per content hash
```

- Session ids are time-sortable UUIDv7 strings.
- `events.jsonl` starts with a header record, then event records. Each line is one complete JSON object terminated by `\n`.
- A record is appended with a single write and flushed at event boundaries. Crash recovery keeps the longest valid, gap-free prefix; a malformed line after a valid prefix is recoverable, while a malformed line before a later valid event is a hard error. New records carry a SHA-256 checksum over the record without the checksum field; legacy records without one remain readable, and any present checksum is verified.
- **Segment split:** after a committed compaction, when the active segment has reached 20,000 top-level events, the active file is compressed with zstd into `segments/<first>-<last>-<sha256>.jsonl.zst` and replaced atomically by a format-2 active file. The new header references the sealed segment and the first active event is a `context/checkpoint` carrying the live events needed to reconstruct the current context. Sealed segments are immutable and verified by compressed and uncompressed SHA-256, event count, and sequence range when read.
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
  "app_version": "0.0.0",
  "checksum": "<64 lowercase hex characters>"
}
```

A segmented active header (format 2) adds the previous-segment reference:

```json
{
  "kind": "header",
  "format": 2,
  "session_id": "0190f3a0-7c1e-7b2a-9d55-2f7a5f0b6c11",
  "created_at": "2026-12-23T10:00:00Z",
  "workspace": "/home/user/project",
  "app_version": "0.0.0",
  "segment": {
    "index": 1,
    "first_seq": 20003,
    "previous": {
      "path": "segments/0-20002-<compressed-sha256>.jsonl.zst",
      "first_seq": 0,
      "last_seq": 20002,
      "event_count": 20003,
      "sha256": "<compressed-sha256>",
      "uncompressed_sha256": "<uncompressed-sha256>"
    }
  },
  "checksum": "<64 lowercase hex characters>"
}
```

### Event envelope

```json
{
  "kind": "event",
  "seq": 42,
  "ts": "2026-12-23T10:00:03.120Z",
  "type": "tool/result",
  "data": { },
  "checksum": "<64 lowercase hex characters>"
}
```

- `seq` is a 0-based per-session monotonic `u64` (`0, 1, 2, …`); gaps are invalid. The global sequence spans all segments; a segmented active segment starts at `segment.first_seq` (greater than zero after the first split).
- `ts` is UTC RFC 3339 with milliseconds.
- Unknown event types and unknown fields are preserved and skipped by projections that do not understand them.
- `checksum` is an additive storage field: lowercase SHA-256 hex over the canonical JSON of the record (including `kind` and all other fields) with `checksum` omitted. Current writers emit it for headers and events. Headers without it open as legacy sessions; a header checksum makes event checksums mandatory for that session, while legacy sessions still verify any event checksum that is present. A checksum mismatch on the final record is a repairable truncated tail; a mismatch before a later record is fatal `CorruptLog` and is never repaired.

### Schema versioning

`header.format` is a monotonically increasing integer for the log layout and event vocabulary. New single-file sessions are written as format 1; a split active segment is written as format 2 with `segment` metadata. Readers accept formats 1 and 2; a session with a newer format than the app supports opens read-only. Additive fields that older logs deserialize with compatible defaults (for example the `RangeStats` paging fields absent from pre-paging `context.stats` results) do not increment `format`; they need a tested legacy-shape deserialization fixture. A breaking event change increments `format` and ships a deterministic, tested one-step converter that writes a new-format file atomically without editing the source log; unknown event types/fields are preserved. Exports/conversions are post-v1.

## Event types

Data fields are illustrative but names are stable once implemented. Event payloads use narrow domain types rather than one catch-all content enum: `user/message` uses `Vec<UserContentPart>` (`text` or `image`), `assistant/message` uses `Vec<AssistantPart>` (`text` or `reasoning`), and single-text events (`system/message`, `instructions/snapshot`, `compaction/summary`) carry plain `text: String`. Cryptographic hashes are `Sha256Digest([u8; 32])` (backed by `sha2` + `const-hex`, serialized as strict 64 lowercase hex chars), `seq` and `block_id` are 0-based `u64` (`seq` starts at `0`; blocks start at `block 0`), timestamps (`created_at`, `ts`) are `jiff::Timestamp` (UTC RFC 3339 ms), host-generated IDs (`turn_id`, `step_id`, `request_id`, `approval_id`, `compaction_id`, `chain_id`) are `newtype-uuid` UUIDv7 newtypes, provider IDs (`call_id`, `response_id`) are `nutype` non-empty string newtypes, and durations (`duration_ms`, `timeout_ms`, `delay_ms`) are `std::time::Duration` serialized as integer milliseconds via `serde_with::DurationMilliSeconds`.

### Session, turns, messages

| Type | Data |
|---|---|
| `system/message` | `{ text: String, sha256: Sha256Digest }` — appended when the rendered system prompt (harness + agent prompt + generated SDK) changes; the newest one is the current prompt |
| `instructions/snapshot` | `{ sha256: Sha256Digest, files: [PathBuf], text: String }` — appended at session start (and before `block 0` exists if needed) and refreshed whenever a committed compaction replaces the first compactable unit (`block 0` or leading `[summary block 0–N]`) and the on-disk `AGENTS.md` chain changed; empty `files`/`text` if all files were removed; only the newest snapshot is projected right after system+tools |
| `turn/start` | `{ turn_id: TurnId }` |
| `turn/end` | `{ turn_id: TurnId, reason: TurnEndReason }` (`complete` \| `cancelled` \| `limit` \| `error` \| `interrupted`) |
| `user/message` | `{ turn_id: TurnId, content: Vec<UserContentPart> }` |
| `assistant/message` | `{ turn_id: TurnId, step_id: StepId, content: Vec<AssistantPart>, provider_items: Vec<ProviderItem>, finish_reason?: FinishReason }` — completed assistant text/reasoning; provider items are opaque, non-tool-call, and origin-tagged |
| `context/checkpoint` | `{ source_seq: Seq, events: Vec<EventEnvelope> }` — first event of a segmented active file; embedded live events retain their original sequence numbers and are not top-level records. Carries the latest system prompt, instructions snapshot, live non-shadowed history, and compaction transactions needed to reconstruct current context without loading older segments. |

### Requests and usage

| Type | Data |
|---|---|
| `model/switch` | `{ request_id: RequestId, turn_id: TurnId, step_id: StepId, from_provider: ProviderId, from_model: ModelId, to_provider: ProviderId, to_model: ModelId }` — appended immediately before `request/header` only when a request actually uses a different provider or model than the previous request in the session; settings edits without a request and switching back and forth without sending a request record nothing, while a request that later fails still records the switch |
| `request/header` | `{ request_id: RequestId, turn_id: TurnId, step_id: StepId, origin: OriginIdentity, protocol: RequestProtocol, reasoning?: ReasoningLevel, prompt_cache_key?: PromptCacheKey }` — `prompt_cache_key` is recorded only when the provider opted in (ADR 0033) — `RequestProtocol` is `ChatCompletions` (always stateless) or `Responses { state: Stateless \| Stateful { previous_response_id?: ResponseId } }`, making Chat+stateful and stateless+`previous_response_id` unrepresentable (no pre-request approximate token estimate) |
| `request/attempt` | `{ request_id: RequestId, attempt: NonZeroU32, max_attempts: NonZeroU32, provider: ProviderId, model: ModelId, api: ApiProtocol, reasoning?: ReasoningLevel }` — one per provider attempt |
| `request/retry` | `{ request_id: RequestId, attempt: NonZeroU32, max_attempts: NonZeroU32, delay_ms: Duration, error: ProviderErrorSummary }` |
| `request/failed` | `{ request_id: RequestId, turn_id: TurnId, step_id: StepId, attempts: NonZeroU32, error: ProviderErrorSummary }` — final failure; user may resend manually |
| `usage` | `{ request_id: RequestId, attempt: NonZeroU32, input_tokens: u64, output_tokens: u64, reasoning_tokens?: u64, cached_input_tokens?: u64 }` — exact 64-bit provider-reported usage (no cost/pricing) |
| `response/chain` | `{ chain_id: ChainId, response_id: ResponseId, provider: ProviderId, model: ModelId, api: "responses", request_id: RequestId }` — recorded only after a completed, accepted response (`response.completed`); the chain advances on that response. Never advanced for incomplete, failed, cancelled/Stop, or malformed responses; chain ids are origin-bound and never leave the provider |
| `response/chain-reset` | `{ reason: ChainResetReason, previous_response_id?: ResponseId }` — emitted before the next request when a projection edit or configuration change invalidates the chain; that request sends the full projected history with `store: true` and starts a new chain (ADR 0026/0027) |

### Programs, tools, approvals

| Type | Data |
|---|---|
| `tool/call` | `{ call_id: CallId, turn_id: TurnId, step_id: StepId, payload: ToolCallPayload }` — `ToolCallPayload` is `RunCode(RunCodeArgs)` (outer model call) or `HostTool { parent_call_id: CallId, call: HostToolCall }` (typed nested SDK call for all 10 v1 tools), eliminating untyped `args: JsonValue` and parentless nested calls |
| `tool/result` | `{ call_id: CallId, outcome: ToolOutcome, duration_ms: Duration }` — `ToolOutcome` is `Ok(ToolResultPayload)` (`RunCode { text }` \| `HostTool(HostToolOutput)`) or `Err(ToolError)` (serialized as `ToolErrorRecord { code, message, details? }` on disk/wire; host-settled Stop/crash results use `ToolError::Cancelled` / `ToolError::Interrupted`) |
| `program/start` | `{ call_id: CallId, code: String, timeout_ms: Duration }` |
| `program/output` | `{ call_id: CallId, stream: OutputStream, text: String }` — coalesced chunks (`stdout` \| `stderr`) |
| `program/end` | `{ call_id: CallId, outcome: ProgramOutcome, duration_ms: Duration }` — `ProgramOutcome` carries typed variants (`Ok { value: Option<ProgramValue> }` where `None` is Python `None` and `ProgramValue` uses deterministic `BTreeMap` maps, `Error { message }`, `Timeout`, `Abort`, `OutputLimit`, `WorkerExit { exit_code? }`) |
| `runtime/reset` | `{ reason: ResetReason }` (`stop` \| `timeout` \| `output_limit` \| `tool_call_limit` \| `worker_exit` \| `idle_eviction` \| `tool_set_change` \| `app_restart`) — log-only; one event per lost worker state; projection injects a host runtime notice at its position unless a summary span shadows it |
| `block/completed` | `{ block_id: BlockId, first_seq: Seq, last_seq: Seq, chars: u64, tool_results: u32, tools: BTreeMap<ToolName, u32>, preview: String }` — one per completed top-level step, including steps settled after committed content by Stop or crash recovery; ids are 0-based sequential `block 0`, `block 1`, `block 2`, … (`u64`); `chars` is the exact projected character count at completion and `preview` is a bounded one-line summary |
| `approval/requested` | `{ approval_id: ApprovalId, call_id: CallId, call: HostToolCall, grant_key: SessionGrantKey, reason?: String }` |
| `approval/decided` | `{ approval_id: ApprovalId, decision: ApprovalDecision, decided_by: ApprovalActor }` (`once` \| `session` \| `deny`; `user` \| `policy` \| `cancelled`) |

A top-level `run_code` call is a `tool/call` (`ToolCallPayload::RunCode`) whose program emits nested `tool/call` events (`ToolCallPayload::HostTool { parent_call_id, call }`). Nested calls are never separate model-visible tool messages; only outer `run_code` results are sent to the model. A top-level step may contain multiple outer `run_code` calls from one assistant response; they share one block and each gets one result. A completed top-level step (including a final-text step with no tool call) is a block with a stable `block_id`; nested tool calls share their step's block. `block/completed` records the block's exact character count at completion and nested tool counts (`BTreeMap` for deterministic ordering) when the step completes and is appended before any after-step threshold/reminder/compaction evaluation, so that evaluation sees the just-completed block; stats and shrink checks use exact current projected characters while compaction tiers use exact provider-reported `usage.input_tokens` (ADR 0024/0027/0028).

### Compaction

| Type | Data |
|---|---|
| `compaction/reminder` | `{ tier: ReminderTier, message: String, input_tokens: u64, effective_input_tokens: u64, images: ImageAggregate, compactable: CompactableAggregate, summaries: SummaryAggregate }` — log-only audit event recording exact provider-reported `input_tokens` (`compactable.span: Option<BlockRange>` is `None` when `count == 0`); never projected at its historical position. In stateless mode the host appends the active reminder at the request tail on every request when due; in stateful Responses mode it is appended only on a tier transition or first request of a new chain when still due (ADR 0025/0027/0028) |
| `compaction/start` | `{ compaction_id: CompactionId, trigger: CompactionTrigger }` (`model_blocks` \| `threshold` \| `overflow` \| `manual_complete`) |
| `compaction/prune` | `{ compaction_id: CompactionId, target_seq: Seq, action: PruneAction }` — `PruneAction` is `ToolResultsDropped { block_id: BlockId, replacement_text: String }` or `ImagesDropped { replacement: Vec<UserContentPart> }`; no separate `ImagesDropped` event is needed for an image that disappears with a shadowed user message |
| `compaction/summary` | `{ compaction_id: CompactionId, block_range: BlockRange, anchor_seq: Seq, shadowed_seqs: Vec<Seq>, text: String, chars: u64, chars_freed?: u64, model?: ModelId }` — `block_range` is required and covers every original block id folded in (including subsumed summaries); `chars` is the exact Unicode character count of `text`; `shadowed_seqs` is the closure of blocks, subsumed summaries (each subsumed summary's own event `seq`, `anchor_seq`, and shadowed seqs), non-active user messages, and runtime resets covered by the span |
| `compaction/violation` | `{ step_id: StepId, reason: ViolationReason }` (`no_compaction` \| `invalid_compaction`) — audit-only record that an enforcement-tier step ended without a valid `context.compact`; it never withholds or changes projection, and the next non-final step without a valid compaction triggers complete compaction (ADR 0027) |
| `compaction/end` | `{ compaction_id: CompactionId, status: CompactionStatus }` — `CompactionStatus` is `Ok`, `Failed { error: String }`, or `Cancelled`; only `Ok` commits a transaction; recovery appends `Failed` for an unclosed start |

### Diagnostics

| Type | Data |
|---|---|
| `diagnostic/error` (`error`) | `DiagnosticError` — typed domain error record (`Image(ImageError)` \| `Provider(ProviderError)` \| `Store` \| `Config` \| `Runtime`) |
| `diagnostic/warning` (`warning`) | `DiagnosticWarning` — typed warning record (sub-1M context window, `O >= W - B`, `AGENTS.md` truncation/invalid UTF-8, dropped `ProviderItem`s, credential fallback/cleanup, warning-storm summary) |

Diagnostics never contain resolved secret values. `error`/`warning` fields are sanitized before append.

Provider-item drops are reported at most once per drop reason per projection pass: the durable `provider_items_dropped` warning's `count` is the total dropped items for that reason, not one event per assistant sequence. The actor seeds its diagnosed sequence set from the existing projection on open, so restarting the app does not re-emit historical drops (ADR 0032).

A per-turn warning-storm watchdog runs before durable append: more than 8 `diagnostic/warning` events in one turn replace the offending batch's warnings with a single `runtime_notice` summary, cancel the active operation, and end the turn as `error`; later warnings in that turn are dropped (ADR 0032).

## Content parts and provider items

V1 uses narrow, non-overlapping content types rather than a catch-all block union so invalid combinations (such as images inside assistant messages or tool results) are unrepresentable at compile time:

- `UserContentPart`: `Text { text: String }` | `Image(ImageRef)` where `ImageRef { sha256: Sha256Digest, media_type: ImageMediaType, bytes: NonZeroU64, width: NonZeroU32, height: NonZeroU32, name?: String }`. `Image` appears only inside `user/message` (and `PruneAction::ImagesDropped` preserves remaining text alongside image placeholders); raw bytes live solely in `blobs/<sha256>`.
- `AssistantPart`: `Text { text: String }` | `Reasoning { text: String }`.
- `system/message`, `instructions/snapshot`, `compaction/summary`, and outer `run_code` `tool/result` carry plain `text: String`; nested host tools carry typed `HostToolOutput` variants; Python return values in `program/end` carry `Option<ProgramValue>` (a deterministic `BTreeMap`-backed value enum, with `None` for Python `None`).

`ProviderItem` wraps an explicit `OpaqueProviderPayload` newtype alongside `origin: OriginIdentity` (`{ provider: ProviderId, base_url: BaseUrl, model: ModelId, api: ApiProtocol, prompt_sha256: Sha256Digest, sdk_sha256: Sha256Digest }`), anchored to the assistant message/block that produced it (ADR 0025). Alongside `SessionEvent::Unknown`, `OpaqueProviderPayload` is one of the only two intentionally dynamic JSON payloads in `harutal-core`. `BaseUrl` normalizes trailing slashes once on construction so projection and wire layers never compute mismatched origins. `ProviderItem` carries non-tool-call opaque items only (Responses reasoning/encrypted items, assistant `phase`/message metadata, and Chat `reasoning_content`); wire `function_call` items are reconstructed from committed `tool/call` events. Items are replayed in order only when the origin identity matches and the containing block remains untouched and non-crash-recovered in projection; compacting earlier blocks, pruning earlier tool results, or dropping earlier images does not invalidate untouched later/active blocks. Items are dropped for their own block when it is altered/removed/crash-recovered, or all items when the model, provider, base URL, protocol, system prompt, tools, or SDK change. There is no global `prefix_digest`. Items are sensitive user-derived data. Provider trace/raw HTTP capture is not stored in v1.

## Segmentation and checkpoints

When a committed compaction finishes and the active segment has at least 20,000 top-level events, the store splits it before any subsequent append:

1. The active file bytes are compressed with zstd into an immutable content-addressed segment at `segments/<first>-<last>-<compressed-sha256>.jsonl.zst`. The compressed and uncompressed SHA-256 digests, first/last sequence, and top-level event count are recorded in the new header's `segment.previous` reference.
2. A new format-2 active file is written atomically with the same session metadata, `segment.index = previous.index + 1`, `segment.first_seq = previous.last_seq + 1`, and a `context/checkpoint` event at that first sequence. The old active file remains untouched until the new active file is durably in place; sealed segments are never rewritten or truncated.
3. The checkpoint embeds the live events needed to reconstruct the current context: the latest rendered `system/message` (harness prompt, agent prompt, and generated SDK), the latest `instructions/snapshot` (the `AGENTS.md` chain), every non-shadowed event, live block/summary metadata, and the committed compaction transactions that keep the live summaries active. Shadowed history stays only in the sealed segment. Embedded events retain their original sequence numbers and are not top-level records; the checkpoint's own top-level sequence continues the session's gap-free sequence.
4. Reading the active segment alone (`JsonlLog::read_active_prefix()`), projections expand the checkpoint's embedded events and reconstruct the same live model context without decompressing older segments. Reading the complete session (`JsonlLog::scan()` / `read_valid_prefix()`) verifies every sealed segment against its reference, checks the sequence chain, and combines old events with the active segment; checkpoints are inert when the source events are already present. Full-history reads fail with `CorruptSegment` when a sealed segment is missing, truncated, decompressed incorrectly, or fails its hash/count/range checks, while the active segment remains readable for context recovery and new appends. Old data is loaded only when a full-history read or explicit segment load is requested.
5. Appends and `JsonlWriter` validation use the active segment only (plus its `segment.first_seq`), so a damaged sealed segment cannot block new writes to the active file. Tail repair operates on the active segment only.

## Projections

### Model history

`derive_model_history(events)` walks events in `seq` order and yields the messages sent to the model.

1. Compute the active shadow/replacement map and use only committed compaction transactions. A transaction is active only when `compaction/end { status: "ok" }` is present; an unclosed start plus any prune/summary events appended after it are ignored. Process committed `compaction/summary` events in chronological `event.seq` order: each `compaction/summary` shadows its `shadowed_seqs` and emits its content plus frozen tag at `anchor_seq`; when a summary subsumes an earlier live summary, its `shadowed_seqs` includes the older summary's own event `seq`, `anchor_seq`, and shadowed seqs so the newer summary deterministically supersedes the older one (even when both share `anchor_seq`). `compaction/prune` replaces `target_seq` content with its placeholder. Newest active replacement wins; originals stay in the log. `compaction/violation` is audit-only and never changes projection.
2. Emit `user/message`, completed `assistant/message`, and projected `tool/call`/`tool/result` pairs. Only outer `run_code` calls/results are model-visible; multiple outer calls in one step are emitted in order with one result each. A final-text step's `assistant/message` is emitted in order without a synthetic tool result. If crash recovery ever leaves a partial `assistant/message` with empty content and zero committed outer `tool/call`s, omit that empty assistant wire item. A shadowed `user/message` is omitted entirely, including its images; only non-shadowed user messages are emitted. A summary span never crosses the protected current user message.
3. The newest `system/message` supplies the current system prompt (harness + agent prompt + SDK); an older prompt is not replayed as history. Immediately after system prompt and tools, the newest `instructions/snapshot` (if non-empty) emits the pinned `AGENTS.md` chain as `<project-instructions>...</project-instructions>` (native user-role item coalesced in order with any leading user-role item while preserving image parts); older snapshots are never replayed historically and `instructions/snapshot` is never shadowed by compaction.
4. Provider items are replayed in order only when their origin identity `{provider, base_url, model, api, prompt_sha256, sdk_sha256}` matches the current request and their containing block remains untouched in projection; otherwise they are dropped and a warning is logged. Compacting earlier blocks, pruning earlier tool results, shadowing earlier user messages, or dropping earlier images never drops items for untouched later/active blocks. Items for a block are dropped when that block's output is altered/removed, and all items are dropped on provider/base URL/model/protocol/system-prompt/tools/SDK changes (ADR 0025).
5. User image blocks resolve to their session blobs and are sent as inline base64 image content when the current model's `image_input` capability is true. If any projected image exists and `image_input` is false, request assembly fails with typed `CAPABILITY_UNSUPPORTED`; images are never silently omitted. A `compaction/prune` with `reason: "images-dropped"` replaces image blocks with their text placeholder, and images inside shadowed user messages are not sent. The blob is not included in requests after it is dropped or shadowed.
6. When a completed tool-step block's outer `run_code` result is projected, truncate its content to the model-visible 64 KiB cap first (1/3 head + 2/3 tail on UTF-8 line boundaries with an exact omitted lines/bytes marker), then append the immutable bare block-id footer (`[block 14]`) to the final result of the block. The footer is included before the result is sent, never clipped or recomputed, carries no approximate token counts, and disappears when the block is shadowed/removed. A result replaced by `drop_tool_results` emits the recoverable placeholder naming block id, call id, and original seq instead of content+footer. Final-text blocks have no `run_code` result and therefore no footer (their ids appear in `context.stats`/reminders).
7. `compaction/summary` is emitted as tagged user content (`<compacted-summary>...</compacted-summary>`) and carries no provider items. `compaction/reminder` is log-only and is never emitted at its historical position: in stateless mode the host appends one currently active reminder at the request tail after projected history; in stateful Responses mode the reminder is appended only on a tier transition (highest applicable tier once if skipped) or on the first request of a new chain while still due, never repeated unchanged. Wire roles and suffixes follow [llm.md](llm.md).
8. A `runtime/reset` event emits a short host runtime notice (`<harutal-runtime>...</harutal-runtime>`) at its position unless shadowed by a summary span; it is runtime content, never a `user/message` or system instructions. It explains that Python variables/imports were lost for the recorded reason, while files and the event log remain. Wire placement attaches it to an adjacent tool result or as tagged user text.
9. Stateful Responses (`response_state = "stateful"`) sends only new input items against the current chain (`previous_response_id`) using the same projection as its source of truth. The chain tip advances only after a completed, accepted response (`response.completed`), never on incomplete, failed, cancelled/Stop, or malformed responses. Any committed compaction/history edit, model/provider/protocol/system-prompt/tools change, state toggle, manual reset, or chain-expiry recovery emits `response/chain-reset` before the next request and starts a new chain from the full projected history (ADR 0026/0027). Rejected or no-op compaction calls do not reset the chain.

The projection is deterministic for the same log and committed transaction set. The GUI may show shadowed events and partial/failed compaction transactions separately without changing the model projection.

### UI projection

The GUI rebuilds from the session log on open and applies live events afterward: conversation items, program/tool cards, approval queue, inline retry/failure status, compaction markers, token meter, and running/idle state. UI-only state (scroll position, collapsed cards, drafts) is not part of the session log.

### Incremental reads

Reading the whole `events.jsonl` and re-parsing it on every appended event is quadratic in the session length (a 30 MB log is ~460 ms of `serde_json` work in a debug build, and a long session appends thousands of events), so both the GUI and the agent read incrementally:

- `JsonlLog::read_suffix(LogCursor)` reads and validates only the events appended after a previously validated prefix (`LogCursor::after_prefix(&prefix)` records `valid_bytes` and the next expected `seq`). It re-checks that the file still contains the cursor and that the cursor sits on a line boundary; anything it cannot describe returns `StoreError::InvalidCursor`, and the caller falls back to a full strict read. A malformed or unterminated record at the very end of the file is reported as `LogSuffix::trailing` (the returned `valid_bytes` stops at the last complete valid line), and a sequence gap or mid-log corruption is still fatal.
- `JsonlLog::read_header()` reads only line 1 with a buffered reader; it never loads the rest of the log.
- `JsonlLog::scan()`, `JsonlLog::read_suffix()`, and explicit tail repair stream records through a buffered line reader instead of reading the whole file into memory. `scan()` reads the complete segment chain (decompressing sealed segments in order); `read_active_prefix()` reads only the active file. Both still return parsed event vectors, but raw file bytes are never held in memory beyond the active segment being read; repair reads only the damaged active tail after the streaming scan.
- The GUI keeps one cursor per session. A reload reads the suffix and applies only the appended events; a cursor that no longer matches (repaired, rewritten, or damaged log) falls back to a full replay and drops the cursor. Reloads are coalesced: a burst of appended events triggers one reload, and the next reload waits at least `max(120 ms, 4 × previous reload cost)` so a long session cannot spend the whole UI thread re-deriving its projection. A session that ends a turn or goes idle bypasses the wait so its final state is shown immediately. The UI projection itself is still derived from the full event list, so the reload remains linear in the session length; the cursor removes the re-read and re-parse, not the derivation.
- The agent's turn context holds an `EventCache` that keeps the parsed events and continues from a cursor, so the several full-event reads each step performs (system-message check, projection, request history, after-step decision, block completion) cost one file-length check instead of one full parse each. A cursor that no longer matches falls back to `read_valid_prefix`, so callers see exactly the errors a direct read would return. `context.stats`, `context.recall`, `context.compact`, and complete compaction still read the whole log per tool call.

## Compaction semantics

- **Blocks:** each completed top-level step (including a final-text step with no tool call, and a step settled by Stop or crash recovery after committed content) gets a sequential `block N` id in block completion order, recorded by `block/completed` with exact `chars: u64`, nested tool counts, and a one-line preview; `block/completed` is appended before after-step threshold/reminder/compaction evaluation. A block in progress, the protected current user message, and the system prompt are protected. A final-text block has zero tool results, so `drop_tool_results` leaves it unchanged and only `remove_block` can compact it; a final-text answer ends the turn without a forced compaction request (ADR 0024/0027/0028).
- **Thresholds:** effective input budget `E = max(0, W - O - B)` (all token counts `u64` / `NonZeroU64`, zero approximate token estimation) where `W` is the model context window (unknown fallback 1,000,000), `O` is `output_limit_tokens` (default 128,000; clamped to model `max_output_tokens`, fallback 128,000), and `B` is `safety_margin_tokens` (default 2,048). Ratios of `E` (evaluated solely against exact provider-reported `last_input_tokens: Option<u64>`, invalidated to `None` on every committed compaction until the next provider response): `reminder_ratio = 0.40` (soft), `hard_push_ratio = 0.50`, `enforce_ratio = 0.60`, `complete_ratio = 0.80`; `retain_ratio = 0.20` (of current projected characters); `max_summary_chars = 128_000`. Configured/discovered windows below 1M trigger a visible warning and recomputed/clamped thresholds (warning if `O >= W - B`). On a 1M window (`E = 869,952`) the tiers are about 348k, 435k, 522k, and 696k tokens. All `context.stats` sizes, `retain_ratio` slicing, and shrink checks use exact current projected Unicode character counts.
- **Reminders (soft/hard/enforced):** appended by the host after a completed step when automatic compaction is enabled and exact provider-reported `last_input_tokens` reach `reminder_ratio * E`. Each tier records its `tier`, exact `input_tokens`, and message for audit, summarises compactable blocks (from/to ids, count, exact chars, tool results), projected image count/bytes, and the coding SelfCompact rubric without listing every block. `compaction/reminder` is log-only and never projected at a historical position. In stateless mode one active reminder is appended at the request tail while due, replaced when the tier rises and cleared when a committed compaction invalidates `last_input_tokens`. In stateful Responses mode input persists in the provider chain, so reminders are appended only on tier transitions or the first request of a new chain while still due; unchanged tiers are not repeated and the model uses `context.stats`/`context.recall` for fresh block state (ADR 0027). Wire placement follows [llm.md](llm.md).
- **Enforcement:** at exact provider-reported `last_input_tokens >= enforce_ratio * E`, tool calls run normally under policy (including `context.recall`), and a completed step's model-visible output is never withheld. Only a committed, effective `context.compact` (`compaction/end { status: "ok" }`) satisfies enforcement; rejects/NOOPs do not count or reset chains. If a step ends without a valid committed `context.compact`, the host appends audit-only `compaction/violation { step_id, reason }` and one enforced tail notice for the next request; if that next non-final step also commits no valid compaction, the host runs complete compaction before the following request. A final-text answer ends the turn without a forced summarization request. A valid compaction clears the violation state and invalidates `last_input_tokens` until the next provider response; enforcement reapplies only if fresh reported `input_tokens` remain at or above the enforce threshold. Side effects, Monty state, output, and any stateful chain stay in sync (ADR 0027/0028).
- **Model-driven range compaction:** the model calls `context.compact` in a program with inclusive block ranges and/or `drop_images_before` (`"block N"` or `"active"`; a previously removed completed block id remains valid, and `"active"` cuts before the active user message). Ranges select live blocks and whole live summaries by `block_range`; non-overlapping ranges may leave untouched blocks between them, while unknown/uncompleted endpoints, partial overlap with a live summary, and ranges selecting nothing are rejected (never clamped). Each range sets `drop_tool_results` and/or `remove_block` (which requires a non-empty summary `<= max_summary_chars` strictly smaller in exact Unicode characters than everything removed, including selected summaries and folded user/reset content — or any valid summary when the span shadows images). A `drop_tool_results`-only range matching zero current outer tool results, and any batch that changes nothing, return `NOOP_COMPACTION`. Summaries are inline in v1, never warm-KV host calls. Every summary has a required `block_range` and exact `chars: u64`, and shadows its whole span: selected blocks, selected live summaries' event seqs/anchors/closures, and non-active user messages/runtime resets inside; images in shadowed user messages disappear with them. If and only if a model `remove_block` range selects the first compactable unit (`from == "block 0"`, whether live `block 0` or leading summary `[summary block 0–N]`), the protected-free non-compactable head prefix (first user messages, leading resets) is absorbed too — never silently swallowing an unselected live summary; a span may never cross a protected message. Whenever any committed compaction (`compaction/end { status: "ok" }`) replaces the first compactable unit (model `from == "block 0"` or complete compaction covering `block 0`), the host re-reads the `AGENTS.md` chain from disk after commit and appends a new `instructions/snapshot` if its `sha256` changed. Accepted batches append `compaction/start {trigger:"model_blocks"}` → `compaction/prune` events for dropped tool results (`reason:"tool-results-dropped"`, block-scoped) or explicitly dropped user images (`reason:"images-dropped"`, target is the `user/message` seq), and/or one or more `compaction/summary` events → `compaction/end {status:"ok"}`. Rejected validation appends nothing and resets nothing. Originals stay in the log; `context.recall` reconstructs original blocks (shadowed user messages remain in the log/GUI and are not addressed by `context.recall(block_id=...)` in v1).
- **Complete compaction:** triggers are `threshold` (exact provider-reported `last_input_tokens >= complete_ratio * E`), `overflow` (context-overflow error), or `manual_complete` (GUI Full compaction, including idle). The host always retains at least the newest complete block and treats live summaries as indivisible: `threshold` and `overflow` both retain newest units up to `retain_ratio * current_compactable_and_summary_chars` (exact current projected characters, so overflow recovers even when `W` was overestimated); `manual_complete` retains only the newest complete block (plus the protected current prompt). The host then summarizes the prefix in protected-free spans split at the active user message or, while idle, the most recent user message. Fixed template; summaries include live summary text and use image placeholders only, never image bytes. Each span has a required `block_range`; non-active user messages and runtime resets in it are shadowed with it (images go with shadowed messages; retained-message images stay). Append `compaction/start` → `compaction/summary` per span → `compaction/end`. If any span is empty, fails, or does not shrink, append `failed` and leave history unchanged. An automatic trigger (`threshold`, `overflow`) that finds nothing eligible to summarize (only the newest block exists, and it is always retained) also appends `compaction/start` + a failed `compaction/end`; a `threshold` no-op then emits a warning notice and continues the turn with the reminder state untouched so the next completed block can be compacted, while an `overflow` no-op still ends the turn as `error`. A manual Full compaction with nothing eligible returns a typed no-op without appending events. Originals remain in the log.
- **Idle Full compaction:** there is no active turn; the most recent user message is the protected current prompt and is never shadowed. The host summarizes every eligible span before the retained suffix (older turns before that prompt, and earlier blocks of its turn after the prompt as a separate summary when retained), keeping at least the newest complete block and the current prompt. If no block/summary is eligible, it fails with a typed no-op/error and changes nothing.
- **Protected content:** the protected current user message (active user message, or latest user message during idle Full), system prompt, and in-flight step are never shadowed. Blocks/summaries in the retained tail are kept per `retain_ratio` (at least newest block).
- **Transaction atomicity and recovery:** every compaction is bracketed by start/end; only `ok` ends commit. Recovery appends `compaction/end {status:"failed"}` for an unclosed start and ignores its partial prune/summary events; history stays readable.
- **Segment split:** after a committed compaction, if the active segment has at least 20,000 top-level events, the store seals it and starts a new active segment with a self-contained `context/checkpoint` (see [Segmentation and checkpoints](#segmentation-and-checkpoints)).

## Cancellation and crash recovery

- **Stop.** Stop is a session command available while work is active. It interrupts retry/backoff sleeps, the in-flight model stream, the running Python program (kill worker process tree), pending host/shell calls and their process groups, approval waits, compaction summarization, and model discovery. It appends `turn/end {reason:"cancelled"}` or the operation's cancelled/failed event, discards uncommitted partial output, and never auto-retries. Completed effects remain logged.
- **Stop settlement.** Once an assistant message or any outer `tool/call` is committed, the step must be settled before `turn/end`: every committed outer call gets exactly one `tool/result` (completed calls real; aborted/unexecuted calls `is_error: true, error_code: "CANCELLED"`), then `block/completed`, then `turn/end {reason:"cancelled"}`. If Stop arrives before any assistant message/tool call is committed, no partial message, result, or block is created.
- If a request fails after retries or has an unrecoverable stream error, `request/failed` is appended; the turn ends with `error` and the user can send again. There is no automatic Resume.
- **Crash recovery.** A step's completed `assistant/message` and all of its outer `tool/call` events are appended as one atomic write batch, and wire `function_call` items are reconstructed from committed `tool/call` events rather than duplicated inside `assistant/message.provider_items`. On startup or before accepting the next turn/request, the writer scans sessions and repairs the longest valid prefix: append a host recovery `tool/result` with `is_error:true, error_code:"INTERRUPTED"` for every unmatched outer `tool/call`, append missing `block/completed` for persisted steps with assistant messages/tool calls, close an unclosed turn with `turn/end {reason:"interrupted"}`, and append failed `compaction/end` for unclosed compaction starts. Crash-recovered blocks drop opaque `provider_items` (ADR 0025), and any partial empty `assistant/message` with zero committed outer `tool/call`s is omitted from wire projection. Recovery is append-only, idempotent, never runs in a read-only viewer, and never rewrites/deletes history. Interrupted turns/programs/compactions are marked interrupted in the UI.
- **Sealed segments.** Sealed segments are immutable and are never repaired in place; a corrupt or missing sealed segment is a typed `CorruptSegment` error for full-history reads. The active segment's checkpoint still reconstructs the live model context, and active appends/tail repair continue to operate on `events.jsonl`.
- **Crash artifacts.** Crash recovery keeps the longest valid prefix and does not delete unreadable tails; damaged files are reported to the user. Every recovery-created `block/completed` is immediately preceded by a typed `diagnostic/warning {kind:"crash_recovered_block", block_id}` marker, deduplicated on retry, so a durable recovered block cannot lose its marker during another crash; only those marked blocks and blocks with synthetic `INTERRUPTED` results discard their opaque provider items. A normally completed block on a turn later closed as interrupted retains its origin-matching items. A truncated log does not open normally for writing. Explicit repair first preserves the exact unreadable trailing bytes in the sibling `events.jsonl.truncated` artifact using a durable no-clobber write, then truncates only the active log to its valid prefix and fsyncs the file and directory. An existing artifact is never overwritten; mid-log corruption and sequence gaps are fatal and are never repaired. `runtime/reset {reason:"app_restart"}` is appended when prior program state was lost.
