# Harutal terminology glossary

Canonical definitions for terms used across Harutal ADRs, v1 design specs, and code. V1 scope is controlled by [ADR 0017](adr/0017-v1-bootstrap-scope.md) (amended by ADRs 0018, 0020, 0021, 0024–0028); post-v1 terms are explicitly grouped at the end so they are not confused with v1 deliverables.

---

## 1. Sessions, turns, steps, and events

| Term | Definition |
|---|---|
| **Session** | A single append-only conversation stored under `$XDG_DATA_HOME/harutal/sessions/<session-id>/` containing `events.jsonl`, `session.lock`, and content-addressed image `blobs/<sha256>`. The session log is the sole authority for model history and GUI state. |
| **Event (`seq`)** | One immutable, UTC-timestamped JSONL record in `events.jsonl` with a 0-based per-session gap-free monotonic `u64` `seq` (`0, 1, 2, …`). History is never mutated in place; compaction and corrections append new events that shadow or replace earlier ones. |
| **Turn** | One user-initiated interaction bounded by `turn/start` + `user/message` and `turn/end` (`complete`, `cancelled`, `limit`, `error`, or `interrupted`). Only one turn runs at a time per session. |
| **Step** | One model request/response cycle inside a turn, including the completed `assistant/message`, all outer `run_code` calls/results from that response, and all nested host tool calls executed inside them. A turn consists of one or more steps. |
| **Active turn / Idle** | A session is **active** while a turn is open (between `turn/start` and `turn/end`), and **idle** otherwise. |
| **Projection** | A deterministic in-memory view derived solely from `events.jsonl` and its committed (`status: "ok"`) compaction transactions — either **model history projection** (`derive_model_history`) or **UI projection**. Never persisted as authority. |
| **Image blob** | Immutable raw bytes of a validated user-attached PNG/JPEG/WebP image stored at `blobs/<sha256>` and referenced by metadata in `user/message` events; base64 is never written to `events.jsonl` or logs. |
| **Crash recovery** | Deterministic, idempotent, append-only repair run by the session writer when opening an incomplete session (appending `INTERRUPTED` outer `tool/result`s for unmatched outer `tool/call`s, missing `block/completed`, `turn/end { reason: "interrupted" }`, `compaction/end { status: "failed" }` for unclosed compactions, and `runtime/reset { reason: "app_restart" }` when worker state was lost). Read-only viewers never write recovery events. |

---

## 2. Blocks, summaries, and compaction units

| Term | Definition |
|---|---|
| **Block (`block N`)** | One completed top-level step — its `assistant/message`, all outer `run_code` `tool/call`/`tool/result` pairs from that response, and all nested host tool calls executed in that step — recorded durably by `block/completed` with 0-based sequential id `block 0`, `block 1`, `block 2`, … in completion order, `first_seq`, `last_seq`, exact `chars` at completion, nested `tools` counts, and a bounded one-line `preview`. Final-text steps and Stop/crash-settled steps with committed content are blocks. System prompts, `user/message`s, and `runtime/reset` notices are **not** blocks. |
| **Final-text block** | A completed block with no outer `run_code` calls (`tool_results == 0`). It receives no inline block footer, is unaffected by `drop_tool_results`, can only be compacted via `remove_block` or complete compaction, and ends the turn without triggering forced compaction. |
| **In-flight step** | The currently executing step before its `block/completed` event is appended. Always protected; has no `block N` id yet. |
| **Live block** | A completed block (`block N`) whose events are not shadowed by any live `compaction/summary`. A block whose outer tool results were pruned by `drop_tool_results` remains a live block until shadowed by a summary. |
| **User source (`UserMessageRef`)** | A typed reference to one original `user/message` event by its 0-based event `Seq` (never a synthetic block id). `context.source(seq=...)` reads it as bounded, redacted historical reference data with state **live** (unshadowed in projection), **summarized** (shadowed by the named active summary), or **archived** (only in sealed history; unavailable sealed history is typed `SOURCE_UNAVAILABLE`). |
| **Explicit reattachment (`source/reattach`)** | A user action that stages a bounded, redacted original user-message quote into the outgoing `user/message` (newest seq, protected current prompt) and records an additive audit event `{source, state, sha256, chars, truncated, redacted}`. It is the only path that promotes historical source text into a new user instruction; model retrieval stays historical and newer user messages win. |
| **Removed (shadowed) block** | A completed block (`block N`) whose events are shadowed by a live `compaction/summary`. Original events stay in `events.jsonl`, remain readable via `context.recall(block_id="block N")`, and its immutable `first_seq` remains valid for `drop_images_before="block N"`. |
| **First live block** | The smallest-id currently live (unshadowed) completed block (e.g. `block 0` before any head summary, or `block 20` if `block 0..19` are covered by a live summary). Distinct from **first compactable unit**. |
| **Live summary** | An active `compaction/summary` from a committed (`status: "ok"`) compaction transaction that has not been superseded by a newer committed summary. Carries a required continuous `block_range: { from, to }` covering every original block folded into it and renders with a frozen **summary tag**. Indivisible under complete compaction and selectable whole by `context.compact`. |
| **Subsumed (inactive) summary** | An older `compaction/summary` whose own event `seq`, `anchor_seq`, and transitive `shadowed_seqs` are shadowed by a newer committed summary. Retained in `events.jsonl` for audit/UI and omitted from model projection. |
| **Compactable unit** | Either a **live block** (`block N`) or a **live summary** (`[summary block I–J]`). Live blocks and live summaries partition all completed blocks `block 0..K` into disjoint, contiguous intervals in projected history. |
| **First compactable unit** | The earliest compactable unit in projected history: always either live block `block 0` or the unique live summary whose `block_range.from == "block 0"`. |
| **Block footer** | Host-owned, immutable tag appended on first projection to the **last** outer `run_code` result of a tool-step block **after** 64 KiB head+tail content truncation: `[block 14]` (block id only — no approximate token counts). KV-cache-safe; never truncated or rewritten; omitted once dropped (replaced by a placeholder naming `block N`) or shadowed. |
| **Summary tag** | Host-owned immutable tag appended to a projected live summary: `[summary block 0–39]` (block range only — no approximate token counts). |

---

## 3. Compaction spans, protection, budgets, and tiers

| Term | Definition |
|---|---|
| **Protected events** | Content that compaction can never shadow or prune: the system prompt, the in-flight step, and the **protected current user message**. |
| **Protected current user message** | The active turn's `user/message` while a turn is active, or the session's most recent `user/message` during idle manual Full compaction. Never shadowed or image-dropped; no summary span may bridge across it. |
| **Protected-free segment** | A maximal contiguous slice of projected history containing no protected events. Every summary span lies strictly inside one protected-free segment. |
| **Summary span** | The contiguous projected event range `[span_first_seq, span_last_seq]` replaced by one `compaction/summary` anchored at `anchor_seq = span_first_seq`. Shadows all selected blocks, subsumed live summaries (their own event `seq`, `anchor_seq`, and transitive `shadowed_seqs`), and every non-active `user/message` (with its images) and `runtime/reset` inside the span. |
| **Head absorption** | Model-compaction rule: if and only if a `remove_block` range selects the **first compactable unit** (`from == "block 0"`, either live `block 0` or leading `[summary block 0–N]`), extend the span backward over the protected-free non-compactable leading prefix (initial non-active `user/message`s and leading `runtime/reset`s), stopping at any protected message. Never silently swallows an unselected live summary (see [ADR 0028](adr/0028-compaction-spans-summary-recompaction-and-recovery.md)). |
| **`AGENTS.md` snapshot (`instructions/snapshot`)** | Durable event capturing the active `AGENTS.md` / `AGENTS.local.md` chain (`sha256`, `files`, `content`), projected immediately **after** the system prompt and tools as `<project-instructions>...</project-instructions>`. Pinned once `block 0` exists so mid-session disk edits do not bust KV cache or `ProviderItem` origins; refreshed automatically from disk whenever a committed compaction replaces the **first compactable unit** (`from == "block 0"` or complete compaction covering `block 0`) and the on-disk digest changed. Never shadowed by head absorption. |
| **Shadowing vs. Pruning** | **Shadowing** (`compaction/summary.shadowed_seqs`) removes whole events from projection and substitutes a summary at `anchor_seq`. **Pruning** (`compaction/prune`) replaces only a single `target_seq`'s payload in place with a recoverable placeholder (`tool-results-dropped` on an outer `tool/result`, or `images-dropped` on a retained `user/message`). Originals remain untouched in `events.jsonl`. |
| **Compaction transaction** | Atomic event bracket `compaction/start` → `compaction/prune` / `compaction/summary` events → `compaction/end { status: "ok" \| "failed" \| "cancelled" }`. Only transactions closed with `status: "ok"` take effect in projection, clear violations, or reset stateful chains. |
| **Exact usage (`u64`)** | Provider-reported `usage.input_tokens` (from Chat `stream_options.include_usage: true` or Responses `response.completed`), stored as `u64` with zero approximate token estimation. Drives SelfCompact tiers (`0.40`/`0.50`/`0.60`/`0.80 * E`) and the GUI context meter; invalidated to `None` upon any committed compaction until the next provider response reports fresh exact usage. |
| **Current projected characters** | Exact Unicode character count (`text.chars().count()`) of currently projected content (reflecting prior `drop_tool_results`, image drops, and summary merges). Drives `context.stats` sizes, shrink checks, `max_summary_chars` (`128,000`), and complete-compaction `retain_ratio` (`0.20`). |
| **Effective input budget (`E`)** | `E = max(0, W - O - B)` (all `u64` / `NonZeroU64`), where `W` is model `context_window` (fallback `1,000,000`), `O` is `output_limit_tokens` (default `128,000`; clamped to model `max_output_tokens`, fallback `128,000`), and `B` is `safety_margin_tokens` (default `2,048`). |
| **SelfCompact tiers** | Thresholds defined as ratios of `E`: **soft reminder** (`reminder_ratio = 0.40`), **hard push** (`hard_push_ratio = 0.50`), **enforcement** (`enforce_ratio = 0.60`), and **complete compaction** (`complete_ratio = 0.80`). |
| **Coding SelfCompact rubric** | Advisory guidance in the harness prompt and reminders: compress on closed subtasks (C1), bulky/dead-end cleanup (C2), and batches whose freed characters exceed the retained ones (C3, since a compaction resets the prompt cache); suppress mid-edit/debug (N1) or while stuck/looping (N2); compact the oldest distilled blocks and keep a recall map of block ids in the summary. |
| **Enforcement (Option A)** | Behavior at `>= enforce_ratio * E`: tools (including `context.recall`) run normally and completed step output is never withheld. A step without a committed effective `context.compact` logs audit-only `compaction/violation` and sends one enforced tail notice; if the next non-final step also fails to compact, host complete compaction runs. |
| **Complete compaction (Full compaction)** | Host-driven summarization of the prefix before the **retained suffix**, split into protected-free spans around the protected current user message using the fixed summary template and image placeholders only. Triggers: `threshold`, `overflow`, and `manual_complete` (GUI Full compaction, including idle). |
| **Retained suffix** | Trailing complete blocks and indivisible live summaries kept verbatim by complete compaction (always at least the newest complete block): `threshold` and `overflow` both retain newest units up to `retain_ratio * current_compactable_and_summary_chars` (exact projected chars); `manual_complete` retains only the newest complete block plus the protected current prompt. |
| **Shrink check** | Validation requiring a new summary's exact Unicode character count to be at most `max_summary_chars` (`128,000`) and strictly smaller than the current projected character count of everything its span removes (blocks, subsumed summaries, folded user/reset content — or any non-empty summary `<= max_summary_chars` when the span shadows images). |
| **`NOOP_COMPACTION`** | Typed catchable `ToolError` returned when a `drop_tool_results`-only range matches zero currently un-dropped outer tool results, or when a `context.compact` batch changes nothing. Appends no events, resets no chain, and never satisfies enforcement. |

---

## 4. Code mode, runtime, tools, and security

| Term | Definition |
|---|---|
| **Code mode** | Harutal's sole tool-execution model: the model receives one function tool (`run_code`) and writes Python against a generated async `tools.*` SDK executed in a Monty worker. |
| **Outer call** | A model-emitted `run_code` invocation (`tool/call` with `ToolCallPayload::RunCode(RunCodeArgs)`). Outer calls and their `tool/result`s are the only tool messages sent on the LLM wire. Multiple outer calls returned in one assistant response belong to one step and one block. |
| **Nested call** | A host tool called from Python via `await tools.<ns>.<name>(...)` (`tool/call` with `ToolCallPayload::HostTool { parent_call_id, call }`). Passes through host policy, approval, and logging, and executes sequentially in v1 (`asyncio.gather` queues in initiation order); never sent as a separate wire tool message. |
| **Generated SDK** | Deterministic Python typing declarations (`TypedDict`, `Literal`, `list`, `dict`, unions) and async keyword-only bindings generated by `harutal-runtime` directly from `ToolDescriptor`'s typed `ParamSpec`/`ValueType` IR (not raw JSON Schema), embedded in the system prompt and digested as `sdk_sha256`. |
| **Persistent Monty worker** | A per-session crash-isolated child process running Pydantic Monty (`monty`/`monty-pool`) so Python variables, functions, and imports survive across steps. Untrusted, zero ambient OS/network/fs access, and never restored from the event log. |
| **Runtime reset (`runtime/reset`)** | Log-only event appended once whenever prior worker program state is lost (`stop`, `timeout`, `output_limit`, `tool_call_limit`, `worker_exit`, `idle_eviction`, `tool_set_change`, `app_restart`). Projected as `<harutal-runtime>...</harutal-runtime>` unless folded into a summary span. |
| **Permission mode** | Session-wide host policy level: `read-only`, `workspace-write` (default), or `danger-full-access`. Deny always wins; file paths are canonicalized against symlink escapes; `.git/` internals are write-protected by default. |
| **Exact-call session grant** | In-memory **Allow for session** approval matching only the exact tool name and canonical arguments represented by the approval card (for `shell.exec`, exact command string and resolved `cwd` — never a prefix, glob, or all-shell grant). Resolved secrets are redacted in the display, but the grant binds the raw canonical arguments. Cleared on permission-mode change or session end; never bypasses hard denials. |
| **Credential reference** | Host-only pointer to a secret stored in `config.toml`: `credential:<name>` (OS keychain preferred, with user-only `0600` fallback file `$XDG_DATA_HOME/harutal/credentials.toml`, latest explicit save wins) or explicit `env:<VAR>`. Resolved values are redacted and never written to config, logs, or events. |
| **Provenance** | Origin badge (`default`, `discovered`, `user`) tracked per setting and model capability field and shown in the GUI. |

---

## 5. LLM wire layer, reasoning replay, and provider state

| Term | Definition |
|---|---|
| **API protocol (`api`)** | Explicit per-provider OpenAI-compatible wire dialect: `responses` (default) or `chat_completions`. No automatic protocol fallback in v1. |
| **Response state (`response_state`)** | Explicit per-provider statefulness setting: `autodetect` (default since ADR 0031; starts stateful when the route has no cached resolution (or its positive `stateful` validation expired), sends a synthetic one-token preflight probe before the first stateful request, falls back to stateless once when the provider rejects or ignores stateful continuation, then caches the resolved mode per provider; an inconclusive probe continues stateful without a cache entry), `stateless` (`store: false`, sends full projected history, never probes or sends `previous_response_id`), or `stateful` (`api = "responses"` only; `store: true` + `previous_response_id`, sends only new input items while the local log remains source of truth). Chat Completions is always stateless and never probes. |
| **Prompt cache key (`prompt_cache_key`)** | Per-provider opt-in boolean (default off, ADR 0033). When enabled, every request sends `prompt_cache_key` = the session id so a provider with automatic prefix caching can reuse the conversation prefix; omitted entirely when disabled, and recorded on `request/header` when sent. |
| **Response-state detection cache (`response_state.json`)** | Rebuildable per-route record of an `autodetect` result: route key (provider id, base URL, api, model), `resolved_response_state` (`"stateless"` fallback or validated `"stateful"`), and detection time; legacy provider-wide entries are ignored and a positive `stateful` validation expires after its TTL. Never authoritative; deleting it costs one probe per route. |
| **Stateful chain / Chain tip (`response/chain`)** | Provider-side Responses continuation anchored at the last `response_id` whose stream finished with `response.completed` and whose output was accepted into projection. Never advances on incomplete, failed, cancelled/Stop, or malformed responses. |
| **Chain reset (`response/chain-reset`)** | Event emitted before the next stateful Responses request when the chain is invalidated (committed compaction/history edit, config/origin/prompt/tool change, state toggle, manual reset, restart without usable state, or chain-expiry recovery), causing a fresh `store: true` chain built from the full projected history. Rejected/no-op compactions never reset the chain. |
| **Origin identity** | Tuple `{ provider, base_url, model, api, prompt_sha256, sdk_sha256 }` binding opaque `ProviderItem`s and stateful chain ids. Any change invalidates prior opaque items and resets stateful chains. |
| **Provider item (`ProviderItem`)** | Opaque, origin-tagged, block-anchored provider output payload (Responses reasoning/encrypted items, assistant phase/message metadata; Chat `reasoning_content`). Replayed in order only while origin matches and its containing block is untouched; dropped for altered, removed, or crash-recovered blocks, or on origin changes. Wire `function_call` items are reconstructed from committed `tool/call` events, not duplicated here. |
| **Ephemeral tail reminder** | Active reminder text injected at the request tail when due; `compaction/reminder` is log-only audit and never replayed at historical positions. Stateless mode appends it when due again: first delivery, a tier increase, or after the exact provider input grew by `reminder_interval_tokens` (default `50,000`; `0` = every due request) since the last delivered reminder (ADR 0034); stateful Responses sends **transition-only reminders** (once on a tier increase, highest tier if skipped, or once on the first request of a new chain while still due). |
| **Host content wire tags** | Native-role text wrappers used because OpenAI Chat/Responses expose no `summary` or `runtime` wire role: `<project-instructions>...</project-instructions>` (pinned `AGENTS.md` snapshot right after system+tools, native `user` message), `<compacted-summary>...</compacted-summary>` (native `user` message, coalesced in order with adjacent user-role items while preserving multimodal image parts), and `<harutal-runtime>...</harutal-runtime>` (suffixed onto an adjacent/trailing `tool` / `function_call_output` after truncation and block footer, or emitted as coalesced user-tagged text). |

---

## 6. Post-v1 terms (deferred — not implemented in v1)

Defined in target-architecture ADRs and research notes; **must not** enter v1 crates before v1 exit criteria pass ([ADR 0017](adr/0017-v1-bootstrap-scope.md)).

| Term | Definition | Owning ADR |
|---|---|---|
| **MCP** | Model Context Protocol external tool/resource/prompt servers projected into code mode (`tools.<server>.*`). | [ADR 0006](adr/0006-mcp-and-code-mode.md) |
| **Skills (`.agents`)** | Portable instruction/resource packages with agent-suggested authoring and a skill browser. | [ADR 0005](adr/0005-config-and-home-layout.md), [ADR 0013](adr/0013-skill-suggestions-and-browser.md), [ADR 0023](adr/0023-skill-name-collision-warning.md) |
| **Agent Plugins / Hooks** | Namespaced bundles of skills, hooks, and integrations under `.agents/plugins` with a workspace trust ledger. | [ADR 0014](adr/0014-agent-plugins-and-hooks.md) |
| **Built-in memory (`tools.memory.*`)** | Native code-mode memory tools backed by local Turso + FTS storage (not in-process MCP). | [ADR 0011](adr/0011-builtin-memory-server.md), [ADR 0012](adr/0012-memory-storage-engine.md), [ADR 0022](adr/0022-native-memory-tools.md) |
| **Named agents / RLM / Teammates / Task board** | Multi-agent roles, recursive sub-call children (RLM), concurrent peers, and shared task coordination. | [ADR 0007](adr/0007-agents-rlm-teams-compaction.md) |
| **Handoff / Warm-KV summarization** | Session-branch transfer and host-driven KV-preserving summarization beyond inline v1 summaries. | [ADR 0007](adr/0007-agents-rlm-teams-compaction.md), [ADR 0024](adr/0024-block-aware-selfcompact.md) |
| **OS process sandbox** | Kernel-enforced isolation (Landlock/seccomp/namespaces) around shell/worker/stdio MCP processes. | [ADR 0008](adr/0008-security-and-sandboxing.md) |
| **Web search / fetch** | Host-side search provider trait (Exa first) and `web.fetch` tool. | [ADR 0016](adr/0016-web-search-provider-trait.md) |
| **Audio / video & image output** | Non-image media inputs and model-generated/tool-read images. | [ADR 0015](adr/0015-audio-video-support.md), [ADR 0018](adr/0018-v1-image-input.md) |
| **Historical action view** | Review view of recorded session file-tool actions (typed outcomes, attempts, block/turn provenance, recorded diffs); records operations, never claims current workspace state. | [ADR 0045](adr/0045-workspace-delta.md) |
| **Workspace delta** | Read-only comparison of the current non-ignored workspace against an explicit reference (turn start, session start, or named Git revision), with freshness, missing-baseline state, and conservative attribution. | [ADR 0045](adr/0045-workspace-delta.md) |
| **Workspace baseline** | Bounded working-tree snapshot/manifest captured at session or turn start in disposable cache, described by a small log-only `workspace/baseline` event; pre-existing staged/unstaged/untracked work is included so it is not reported as delta. | [ADR 0045](adr/0045-workspace-delta.md) |
