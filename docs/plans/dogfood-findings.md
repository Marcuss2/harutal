# Dogfooding findings — live session `01a2b21e` (2026-12-26)

Findings from a long live session driving Harutal on its own repository through the GUI
(provider `fireworks-nexus` → DeepSeek v4.1 Flash, Responses API). Recorded here so later
sessions and agents can act on them without re-reading the session log.

## Session data

| Metric | Value |
|---|---|
| Events / log size | 11,166 events, 14.7 MB (`events.jsonl`) |
| Blocks | 723 (`b0`–`b722`) |
| `usage` events | 728; peak `input_tokens` 647,976 with `cached_input_tokens` 647,436 (99.8 %) |
| `request/header` | 1,195 for 724 assistant messages (1.65×) |
| `request/failed` | 470 — 468 `expired_previous_response_id`, 2 `not_found` |
| `response/chain-reset` | 468 `expiry_recovery`, 3 `compaction`, 1 `model_change` |
| Compactions | 4 model-block compactions (seq 600, 752, 7414, 10537) |
| Reminders | 9 soft; four of them inside 461,056–464,591 tokens before ADR 0034 |
| Diagnostics | 180 `provider_items_dropped` (now aggregated), 4 `runtime_notice` |

Cache behaviour around compaction (exact provider `usage`):

| Compaction seq | Input before → after | Cached before → after |
|---|---|---|
| 752 | 85,622 → 87,550 | 84,108 → 5,090 |
| 7414 | 465,593 → 222,199 | 464,180 → 5,088 |
| 10537 | 647,976 → 234,064 | 647,436 → 5,148 |

The cache-prefix reset re-reads the **retained** prefix uncached once (~217k tokens after
freeing 243k at seq 7414), not the freed part.

## Findings

| # | Finding | Status |
|---|---|---|
| P1 | `response_state = "stateful"` was dead weight and silent: 468 `expiry_recovery` resets and 470 failed requests in this session | **Fixed** — ADR 0031 `autodetect` + per-provider detection cache (`de6e24f`), keep-stateful-unless-never-continued (`660f41e`), continuation 404 reclassification (`f23d721`). Evidence: the autodetect warning fired at seq 8267 and after it 132 requests served 132 steps with zero `request/failed` |
| P2 | `block/completed.preview` is degenerate for tool blocks (`"run_code"`), gutting `context.stats(range)` | **Fixed** — preview is now the assistant text, else `tool_name first_argument` of the first nested host call, else the first code line |
| P3 | Cache-reset cost invisible: no `cached_input_tokens` in `ContextStats`/reminders, no `chars_freed` from `context.compact` | **Fixed** — `last_cached_input_tokens` in stats/reminders/GUI meter, `chars_freed` from `context.compact` |
| P4 | Head absorption / protected-boundary ergonomics: no `turn_id` per block row, no `protected_user_seq`, `PROTECTED_BOUNDARY` names only a seq | **Fixed** — block rows carry `turn_id`, stats carries `protected_user_seq`, the error suggests splitting the range |
| P5 | Monty environment undiscoverable: module allowlist, cwd/`open()` rules and limits are not in the prompt; `__import__("x")` routes to the host-tool dispatcher (`unknown tool '__import__'`) and reports every module as present | **Fixed** — the SDK runtime notes list the sandbox rules, the importable modules and the limits; the worker now answers `__import__` with a synchronous `ModuleNotFoundError` instead of creating a host-tool coroutine (so a `try: __import__(name)` probe fails as in CPython) |
| P6 | Small items: `context.stats(range)` accepts unknown endpoints, `block.chars` ≠ `context.recall.total_chars` is undocumented, tool errors only reach the model as `TOOL_ERROR {json}` text, rubric C3 is in tokens while tools report chars | **Fixed** — endpoints validated (`UNKNOWN_BLOCK`), recall char difference documented, C3 rewritten in chars, and `tools.parse_tool_error(str(err))` returns the parsed `{code, message, details?}` dict |
| P7 | `context.stats(range)` has no row limit: 723 blocks → one row per block in a single result | **Fixed** — `limit` default 40 (max 200) + `offset`, `blocks_total`, `truncated` |
| P8 | `cached_input_tokens` is recorded in every `usage` event but never surfaced (stats, reminders, GUI) | **Fixed** — see P3 |
| P9 | The hover block badge tells the user the block id but cannot copy it | **Fixed** — clicking the chip copies the id and its hint names `context.recall(block_id="b14")` |
| P10 | A committed compaction card with two summaries painted egui's `First use of ScrollArea ID …` / `Second use of …` clash warning over the summary text: every summary and every prune action inside a card reused one scroll-area salt | **Fixed** — scroll-area salts carry the event seq (`("summary-text", seq)`, `("prune-replacement", seq)`) and each timeline row renders inside its own `push_id` scope |
| P11 | Every appended event made the GUI re-read and re-parse the whole `events.jsonl`, and each model step read it ~5 more times (`/proc/<pid>/io` showed 23 GB read out of a 17 MB log): a 30 MB log costs ~460 ms of `serde_json` per read plus ~210 ms to re-derive the UI projection, so the whole app was quadratic in the session length. `JsonlLog::read_header()` also loaded the entire file to parse line 1 | **Fixed** — `LogCursor` + `JsonlLog::read_suffix` read only appended events (GUI keeps a cursor per session and coalesces reloads; the agent's `EventCache` serves every per-step read from a cursor), `read_header` reads only line 1, and `docs/design/sessions.md` documents the incremental read rules |

## Prompt / rubric additions

- C3 should be expressed in characters and compare freed vs **retained** size (see the table
  above), not "50k–100k freed tokens".
- The rubric should say how to compact: prefer blocks whose value is the tool output already
  distilled into the summary, keep the most recent blocks, and write a **recall map** in the
  summary (which block ids hold what) because `context.recall(block_id=…)` returns the original
  text of any block, compacted or not.

## Session-scale targets

- M6-W1B's stress session should be ~700 blocks (this session is 723 blocks / 14.7 MB) and can
  replay `~/.local/share/harutal/sessions/01a2b21e-0849-74d4-8440-6345eb9cf774/`.
- Timeline paging uses 40-row chunks (`TIMELINE_WINDOW_CHUNK`); ~1,500 rows means ~37
  "Load earlier messages" rounds.
