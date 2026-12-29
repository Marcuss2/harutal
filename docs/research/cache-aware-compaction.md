# Cache-aware compaction: whole-task cost and quality

- **Date:** 2026-12-29
- **Status:** Research note for [finding 14](../../findings/14-cache-aware-compaction.md) (P2). Implemented: the advisory rubric amendment (ADR 0024) and the complete-compaction `compaction/summarizer` usage/latency audit event (ADR 0028), plus the deterministic harness. Hard limits, protected messages, completed answers, and manual Full are unchanged; live quality trials remain opt-in.
- **Scope:** Block-aware SelfCompact, older-result masking with recall, masking before summarizing, host complete compaction, prompt-cache accounting, and the cost-per-passing-patch experiment.
- **Sources:** Local repository during parallel-session work (`48224ed` at verification); recorded Harutal sessions `01a2b21e-0849-74d4-8440-6345eb9cf774` (the dogfood session in [dogfood-findings.md](../plans/dogfood-findings.md)) and `01a2b973-21a1-7076-8eef-9b7a93f0d962`; deterministic harness [`crates/harutal-agent/tests/cache_aware_compaction.rs`](../../crates/harutal-agent/tests/cache_aware_compaction.rs) (`cargo test -p harutal-agent --test cache_aware_compaction -- --nocapture`); [ADR 0024](../adr/0024-block-aware-selfcompact.md), [ADR 0027](../adr/0027-compaction-stateful-shell-credentials-corrections.md), [ADR 0028](../adr/0028-compaction-spans-summary-recompaction-and-recovery.md), [ADR 0033](../adr/0033-prompt-cache-key.md), [ADR 0034](../adr/0034-reminder-cadence-and-compact-rows.md), [compaction-methods.md](compaction-methods.md).

## Summary

The finding's arithmetic reproduces exactly, and recorded provider usage confirms that a compaction can cost more on the next request than it saves for many requests afterwards. Two additional facts change the design target:

1. **The cache loss depends on the earliest changed position, not on total retained size.** Editing a late block leaves the prefix before it cached; a head summary invalidates almost everything after the summary. The current rubric's C3 compares freed characters with *all* retained characters, which overstates the cost of late edits and understates it for early edits when the cache discount is large or few requests remain.
2. **Host complete compaction has a hidden model call.** The summarizer's input is the whole removed span (roughly 2.3M characters in one recorded case), its `usage` is discarded by `complete.rs`, and the summarization runs before `compaction/start` is appended. Cost and latency accounting currently undercounts complete compaction by potentially more than the visible cache reset.

Implemented: keep every hard limit, protected message, completed-answer rule, and manual Full path intact. The advisory rubric now accounts for earliest-changed position, observed cache telemetry, remaining work, and masking versus summarizing; no host-side cost gate suppresses overflow protection. Complete compaction now appends an audit-only `compaction/summarizer` event with exact provider usage and wall-clock latency per summarizer request. The deterministic harness in `tests/cache_aware_compaction.rs` reproduces the qualitative cost ordering: near-finished compaction costs more than continuing, long continuations pay back, and mask-then-summarize pays two resets. Live quality comparisons remain opt-in with a spend limit.

## 1. Recheck on current main

- The rubric is in `crates/harutal-agent/src/prompt.rs` (`SELF_COMPACT_RUBRIC`) and duplicated in `crates/harutal-agent/src/compaction/reminders.rs` (`RUBRIC`). Before this work C3 compared freed characters with all retained characters and suggested "roughly 100k–200k freed characters"; it now compares freed content with the retained suffix it invalidates and the remaining work (see §6). The C1–C3/N1–N2 clauses otherwise match the finding. Selection by relevance rather than recency is amended separately; this note assumes selection by relevance and focuses on the cache/cost gap.
- `context.stats` already exposes the relevant exact data: `last_input_tokens`, `last_cached_input_tokens`, `session_cache`, `since_compaction_cache`, `chars_freed`, and per-range `chars`. `CacheUsage::record` ignores `usage` events without `cached_input_tokens` (missing telemetry) while counting `Some(0)` as a measured zero-hit request, which matches the finding's requirement to distinguish missing cache data from zero hits.
- Every committed compaction is a projection edit: it changes the prompt at the earliest shadowed/pruned event and resets any stateful Responses chain. `context.compact` can also change the prefix through `drop_tool_results` and `drop_images_before`, not only through `remove_block`.
- Complete compaction (`crates/harutal-agent/src/compaction/complete.rs`) sends one stateless summarizer request per protected-free span with a fixed seven-section system prompt and the rendered span as a user message. `StreamEvent::Usage` is ignored in `CompleteCompactionDriver::summarize`, no `request/header` or `usage` event is appended for it, and the successful summaries are generated before `compaction/start` is appended.

## 2. Cost model

Let:

- `r` be the provider's cached-input price divided by its uncached-input price (`0 < r <= 1`; Harutal v1 records no prices, so `r` is a parameter, not a claimed bill).
- `T`, `C`, `U = T - C` be input, cached input, and uncached input of the last request before compaction.
- `T'`, `C'`, `U' = T' - C'` be the same values for the first request after compaction.
- `F = T - T'` be the tokens freed (approximately; the next request also adds the new step's tail).
- `N` be the number of later requests before the task ends.
- `R_tail` be the retained tokens after the earliest changed position in the new prompt. `C'` is the cached prefix before that position; `U'` is approximately `R_tail` plus the new tail.

The immediate difference in uncached-token equivalents is

```text
Δ0 = (U' - U) - (C - C') * r
```

and each later request saves `F * r` if both prefixes are fully cached after the change. The break-even number of later requests is

```text
N* = Δ0 / (F * r)        (when Δ0 > 0; otherwise compaction already saves on the next request)
```

If the stable prefix before the earliest change is negligible and the old request was almost fully cached, this simplifies to

```text
Δ0 ≈ R_tail * (1 - r) - F * r
compaction is net cheaper iff F / R_tail > (1 - r) / (r * (N + 1))
```

For the finding's seq 10537 case (`T=647,976`, `C=647,436`, `T'=234,064`, `C'=5,148`, `F=413,912`):

```text
Δ0 = 228,376 - 642,288 r
saving per later request = 413,912 r
r = 0.10 -> N* ≈ 4.0 requests
r = 0.01 -> N* ≈ 53.6 requests
```

Those match the finding's "about four" and "about 54" figures. The formula also shows why the C3 rule of thumb is incomplete:

| Cache ratio `r` | `N=0` (no later requests) | `N=4` | `N=10` | `N=50` | `N=100` |
|---:|---:|---:|---:|---:|---:|
| 0.50 | `F > 1.0 R_tail` | `F > 0.2 R_tail` | `F > 0.09 R_tail` | `F > 0.02 R_tail` | `F > 0.01 R_tail` |
| 0.10 | `F > 9.0 R_tail` | `F > 1.8 R_tail` | `F > 0.82 R_tail` | `F > 0.18 R_tail` | `F > 0.09 R_tail` |
| 0.01 | `F > 99 R_tail` | `F > 19.8 R_tail` | `F > 9.0 R_tail` | `F > 1.94 R_tail` | `F > 0.98 R_tail` |

`F > R` is therefore roughly right at `r ≈ 0.5` immediately, or at `r ≈ 0.1` with about ten later requests; it is far too weak at `r ≈ 0.01` or near the end of a task, and too strict for a late edit whose `R_tail` is much smaller than total retained characters.

Two costs are not in `Δ0`: the summary's output tokens (inline for model SelfCompact; a separate call for complete compaction) and, for complete compaction, the summarizer's input tokens for the whole span. In the recorded sessions inline summaries were 3.5k–25k characters (roughly 1k–7k output tokens), small relative to a 217k–347k-token cache re-read but not zero at `r = 0.01`. Complete compaction's summarizer input was on the order of the removed span (about 585k tokens for 2.3M characters), which can dominate the visible cache reset.

## 3. Recorded-session evidence

The two long sessions contain eight committed compactions. "Freed chars" and "summary chars" are exact event fields; "input freed" and "future reqs" are derived from the logged `usage` events after the transaction. Break-even is `Δ0 / (F * r)` from the model above; an entry of `0` means the next request already saves (or that the transaction reduced no tokens, marked "n/a" in that case).

| Session | Seq | Trigger | Action | Freed chars | Summary chars | Before in/cached | After in/cached | Uncached before→after | Input freed | Future reqs | Break-even r=0.01 | 0.05 | 0.10 | 0.25 | 0.50 |
|---|---:|---|---|---:|---:|---|---|---|---:|---:|---:|---:|---:|---:|---:|
| 01a2b21e | 600 | model_blocks | 2× tool_results_dropped | ~979 | 0 | 70,942 / 69,924 | 72,088 / 69,074 | 1,018 → 3,014 | n/a | 1,584 | n/a | n/a | n/a | n/a | n/a |
| 01a2b21e | 752 | model_blocks | summary b0 | 1,068 | 1,149 | 85,622 / 84,108 | 87,550 / 5,090 | 1,514 → 82,460 | n/a | 1,575 | n/a | n/a | n/a | n/a | n/a |
| 01a2b21e | 7414 | model_blocks | summary b1..b234 | 1,290,628 | 3,515 | 465,593 / 464,180 | 222,199 / 5,088 | 1,413 → 217,111 | 243,394 | 1,197 | 86.7 | 15.8 | 7.0 | 1.7 | 0 |
| 01a2b21e | 10537 | model_blocks | summary b235..b600 | 1,523,434 | 7,019 | 647,976 / 647,436 | 234,064 / 5,148 | 540 → 228,916 | 413,912 | 950 | 53.6 | 9.5 | 4.0 | 0.7 | 0 |
| 01a2b21e | 16811 | model_blocks | images_dropped | 0 | 0 | 351,046 / 350,330 | 351,109 / 3,968 | 716 → 347,141 | n/a | 452 | n/a | n/a | n/a | n/a | n/a |
| 01a2b21e | 17535 | manual_complete | 2 summaries | 2,361,233 | 23,095 | 395,562 / 394,446 | 14,459 / 3,968 | 1,116 → 10,491 | 381,103 | 391 | 1.4 | 0 | 0 | 0 | 0 |
| 01a2b973 | 3426 | threshold | 2 summaries | 2,319,699 | 25,326 | 738,453 / 735,686 | 158,719 / 6,016 | 2,767 → 152,703 | 579,734 | 139 | 24.6 | 3.9 | 1.3 | 0 | 0 |
| 01a2b973 | 3547 | model_blocks | summary b211..b266 | 559,677 | 3,547 | 186,998 / 186,654 | 49,443 / 13,662 | 344 → 35,781 | 137,555 | 128 | 24.5 | 3.9 | 1.3 | 0 | 0 |

Notes on the rows:

- **Seq 600 and 752 were tool-behavior tests**, not normal compaction decisions: the model was exercising `context.compact` in the dogfood session. They are still useful cache evidence. Seq 600 dropped two late tool results and kept about 69k cached tokens (only ~850 lost), while seq 752 replaced a small head block, dropped cached tokens from 84,108 to 5,090, and the next request's total input grew by 1,928 tokens. The compaction freed only 1,068 characters (~300 tokens); the next step added more.
- **Seq 7414 and 10537 were normal model compactions** driven by reminders. They freed 243k and 414k tokens and were clearly worthwhile: even at `r = 0.01` they paid back in 54–87 requests, and 950–1,197 requests remained. The observed post-compaction cache recovery was immediate (next-next request cached ~99.6%: 222,070/222,883 and 233,934/234,825).
- **Seq 16811 was user-requested image cleanup** (the user message at seq 16782 asked to compact images). It dropped two images totaling 8,887 bytes, freed no characters or tokens, and reset 350,330 cached tokens to 3,968. A cost heuristic must not override such an explicit user instruction, but the cost should be visible and measured.
- **Seq 17535 was manual Full compaction** with 391 requests remaining; it was worthwhile even with the hidden summarizer input included (the hidden ~600k input tokens are outweighed by ~1.49M uncached-equivalent savings at `r = 0.01`).
- **Seq 3426 was an automatic threshold complete compaction** in `01a2b973`. The main-loop immediate delta was 142,639 uncached-equivalent tokens at `r = 0.01` and 76,969 at `r = 0.10`; adding the estimated ~585k summarizer input tokens and ~25k characters of output raises the `r = 0.01` break-even from 24.6 to roughly 115–135 requests against the 139 actually remaining. At `r = 0.05` the break-even is about 24 requests, and at `r = 0.10` about 12. The summarizer's two calls also took about 49 seconds of wall time between the triggering violation and `compaction/start`, none of it covered by the 35 ms `compaction/start`–`compaction/end` span.

### Rubric effectiveness in these sessions

- In `01a2b21e`, the model responded to soft/hard/enforced reminders with the large compactions at 7414 and 10537; the new C3 wording appeared only late in that session (reminder seq 14761), after which the only model edit was the user-requested image drop.
- In `01a2b973`, the model received six reminders (soft, soft, soft, hard, hard, enforced) from seq 2235 to 3391 and committed no compaction until the enforced violation and automatic threshold complete compaction at 3426. It then made a good model compaction at 3547 (559k chars freed, 3.5k-char summary, 128 requests remaining). The sample is small and that session was itself investigating reminder delivery, but it shows that advisory text alone does not reliably trigger compaction before the mechanical threshold.
- There is no evidence in these sessions that the absolute "100k–200k freed characters" clause was the deciding factor; the two large compactions freed 1.29M and 1.52M characters. The risky decisions were small edits (752) or non-block edits (16811) that changed an early prefix for little token reduction.

## 4. Deterministic matched harness

The harness at [`crates/harutal-agent/tests/cache_aware_compaction.rs`](../../crates/harutal-agent/tests/cache_aware_compaction.rs) runs the real session actor, append-only store, generated SDK, persistent Monty worker, and a test-local `LlmClient` that computes exact deterministic usage from each `GenerateRequest`: four characters per token, a bounded cache of the last eight request prefixes, and reported/zero/missing cache telemetry modes. The scripts and token model are fixtures, not model behavior; the harness makes no efficacy claim and does not call a live provider.

It compares four arms on equivalent scripted histories:

- `no_compaction` — the control (continues without editing history).
- `selfcompact_summary` — `context.compact(remove_block)` with an inline summary over `block 0`..`block 3`.
- `mask_with_recall` — `context.compact(drop_tool_results)` over the same range, then one `context.recall(block_id="block 0")` to recover the marker needed for the final result.
- `mask_then_summarize` — the same `drop_tool_results` followed by `remove_block` over the same range in the next step.

The scenarios are `near_finished` (one continuation step after compaction), `long_continuation` (eight continuation steps), and `repeated_corrections` (four continuation steps, more assistant prose, and an early user correction that must survive). Every arm passes a hidden workspace check that `result.txt` contains the marker; a separate overflow test forces a deterministic provider `ContextOverflow` so complete compaction runs.

Results from the deterministic run (input/cached/output are summed provider tokens; costs are uncached-token equivalents with output priced at 3× input and cached input at `r`):

| Scenario | Arm | Main reqs | Input | Cached | Output | Cost r=0.01 | Cost r=0.10 | Cost r=0.50 | Passed |
|---|---|---:|---:|---:|---:|---:|---:|---:|---|
| near_finished | no_compaction | 8 | 285,390 | 231,148 | 593 | 58,332 | 79,136 | 171,595 | yes |
| near_finished | selfcompact_summary | 9 | 221,356 | 157,131 | 657 | 67,767 | 81,909 | 144,762 | yes |
| near_finished | mask_with_recall | 8 | 207,636 | 143,005 | 655 | 68,026 | 80,896 | 138,098 | yes |
| near_finished | mask_then_summarize | 10 | 236,849 | 162,180 | 702 | 78,397 | 92,993 | 157,865 | yes |
| long_continuation | no_compaction | 15 | 665,696 | 611,271 | 663 | 62,527 | 117,541 | 362,050 | yes |
| long_continuation | selfcompact_summary | 16 | 325,839 | 261,430 | 727 | 69,204 | 92,733 | 197,305 | yes |
| long_continuation | mask_with_recall | 15 | 315,998 | 251,183 | 725 | 69,502 | 92,108 | 192,582 | yes |
| long_continuation | mask_then_summarize | 17 | 341,762 | 266,908 | 772 | 79,839 | 103,861 | 210,624 | yes |
| repeated_corrections | no_compaction | 11 | 474,400 | 416,815 | 3,873 | 73,372 | 110,886 | 277,612 | yes |
| repeated_corrections | selfcompact_summary | 12 | 279,822 | 211,603 | 3,937 | 82,146 | 101,190 | 185,832 | yes |
| repeated_corrections | mask_with_recall | 11 | 280,099 | 209,524 | 3,935 | 84,475 | 103,332 | 187,142 | yes |
| repeated_corrections | mask_then_summarize | 13 | 298,766 | 217,503 | 3,982 | 95,384 | 114,959 | 201,960 | yes |

What the fixture shows:

- **Near-finished compaction is a net cost at high cache discounts.** At `r = 0.10`, all three compaction arms cost more than `no_compaction`; `selfcompact_summary` is 81,909 vs 79,136, and `mask_then_summarize` is 92,993 because it pays two resets. At `r = 0.01` all three are further above baseline. At `r = 0.50` (weak cache discount), the compaction arms win because the token reduction matters more than the reset.
- **Long continuations pay back only when enough requests remain for the cache discount.** At `r = 0.10`, all compaction arms beat the 117,541 baseline; `mask_with_recall` (92,108) is slightly cheaper than `selfcompact_summary` (92,733) because it has no summary output and fewer requests, while `mask_then_summarize` (103,861) is the most expensive. At `r = 0.01`, the same eight-step continuation is still below break-even (baseline 62,527 vs 69,204 for `selfcompact_summary`), matching the ~54-request break-even in the cost model.
- **Repeated corrections separate cost from access.** `mask_with_recall` keeps the user correction live and pays one recall call; `selfcompact_summary` relies on the summary containing the correction; `mask_then_summarize` pays two resets and only frees the masked remainder on the second call (`chars_freed` is 12,477 vs 168,181 for the one-step summary). At `r = 0.10` the one-step arms beat the 110,886 baseline while the two-step cascade is 114,959; at `r = 0.01` all compaction arms are above baseline, and at `r = 0.50` all are below it. All three pass the hidden result check because the scripted summaries and recall preserve the marker; the harness measures cost and access mechanics, not whether a real model would preserve it.
- **Complete compaction's summarizer usage is recorded in `compaction/summarizer`.** The overflow test triggers two deterministic `ContextOverflow` failures and two complete-compaction summarizer calls: provider total input is 340,220 tokens, of which 39,961 are summarizer input and 44 are summarizer output. The two `compaction/summarizer` events record exactly those totals and their durations; the 15 main-loop `usage` events still cover only completed main requests (the two failed attempts have no provider usage, as expected). A cost report must sum `usage` and `compaction/summarizer` separately because the latter is deliberately not a `usage` event.
- **Missing and zero cache telemetry stay distinct.** Running the same no-compaction case with `cached_input_tokens: null` and `cached_input_tokens: 0` produces `logged_cached_input_tokens: null` and `Some(0)` respectively; the harness's cost model treats missing as unknown and zero as a measured miss.

## 5. Comparing the three strategies

### Current SelfCompact (`remove_block` with an inline summary)

- One model response contains the Python program and the summary, so there is no extra summarizer request; the summary's output tokens are part of that response. The host shrink-checks the summary against the current projected characters of everything removed.
- It frees the selected blocks plus folded non-active user messages and runtime resets, and replaces them with a summary at the earliest shadowed position. It can free the most characters and can also fold large old user messages, but it is the riskiest for user corrections and exact details unless the summary preserves them (finding 16).
- Cache reset cost is set by the earliest shadowed event. Head summaries (`from == "block 0"`, or any old range) invalidate almost the entire retained suffix; a summary anchored late invalidates only the suffix after that anchor.
- In the recorded spans the inline summary was tiny compared with the reset (3.5k–7k characters vs 217k–229k uncached tokens), so summary output is a second-order cost for model SelfCompact, except at very low `r` or with very large summaries.

### Older-result masking with recall (`drop_tool_results`)

- No summary text is generated; the host replaces each outer `run_code` result with a short placeholder naming the block, call, seq, and `context.recall`. User messages, assistant text, `run_code` programs, block ids, and live summaries remain; recall can restore the original result later.
- It is strictly better for preserving user corrections and exact code/program context, and it is cheaper in output tokens. It frees only the tool-result share of the selected blocks (minus placeholder overhead), so it may not free enough when assistant prose or code dominates.
- Measured tool-result share of model-visible block characters in the recorded spans:
  - `01a2b973` b0..b206: 55.2% tool results; drop-only would free ~61.4% of block characters (1.40M of 2.29M) after placeholders.
  - `01a2b21e` b1..b234: 49.8% tool results; drop-only ~46.8% of block characters.
  - `01a2b21e` b235..b600: 43.8% tool results; drop-only ~39.9%.
  - `01a2b21e` b601..b665: 13.3% tool results; drop-only ~12.1% because assistant prose dominates.
  - `01a2b973` b211..b266: 31.9% tool results; drop-only ~30.3%.
- Cache reset cost is set by the earliest dropped result, not by the whole retained history. Dropping the last few results is cheap cache-wise; dropping results in an old head block invalidates the suffix after it just like a summary.
- `context.recall` re-enters the recalled text into the context and then must itself be cached or later compacted; recall is not free, but it is paid only when the model needs the detail.

### Masking before summarizing

This can mean either a live cascade (mask tool results in one step, summarize later if pressure remains) or masking tool results inside the host complete-compaction summarizer input. They have different economics:

- **Live cascade.** If the task continues long enough, masking first frees tool output with no summary output and may postpone or avoid summarization. If summarization follows in a later step, the second edit resets the cache again on the already-reduced suffix. For the same span, two separate edits usually pay two resets for one net replacement; if the model is going to summarize anyway, combining or skipping masking is cheaper. A cascade only wins when masking alone is sufficient for many subsequent requests, or when the task ends before summarization.
- **Summarizer-input masking.** Masking tool results in the span sent to the host summarizer would cut the hidden summarizer input by the tool-result share (about 30–55% in the measured spans), reducing the largest hidden cost of complete compaction. It also means the summary cannot preserve tool-result facts; recall remains available, but this is an F2 information-loss risk that needs a matched quality test.
- Rough example for `01a2b973` b0..b206 at `r = 0.10`: direct complete compaction pays ~152k uncached main reset plus ~585k hidden summarizer input (~737k total) and frees 580k tokens; mask-then-summarize pays an extra ~380k-token main reset, reduces the summarizer input to ~290k tokens (assistant/code only), and frees the same 580k tokens, for roughly ~650k–750k total. The difference is small and sensitive to `r`, span composition, and quality; at `r = 0.01` direct compaction is slightly better. This needs the deterministic fixture and a quality comparison before any policy choice.

## 6. Recommendations (implemented)

### Advisory rubric (implemented in ADR 0024 and prompt/reminder text)

Keep the mechanical thresholds, enforcement, complete compaction, protected boundaries, and manual Full untouched. The cache sentence in C3 (and the matching reminder text and ADR/design copies) now names the actual variables:

> Any committed edit (`remove_block`, `drop_tool_results`, `drop_images_before`) resets the provider prompt cache from the earliest changed content; the next request re-reads the retained suffix after that point uncached once. Use `context.stats` (`last_cached_input_tokens`, `chars_freed`, range `chars`) to compare what is freed with the retained suffix and the work you expect to remain. When cache hits are high and few steps remain, defer unless forced; when many steps remain or freed content greatly exceeds the retained suffix, compact. Prefer `drop_tool_results` when only tool output is bulky (it needs no summary output and preserves user messages), and `remove_block` when assistant text or code also needs compressing. Never let cache cost block enforcement, complete-threshold, overflow, or manual Full compaction.

The absolute "roughly 100k–200k freed characters" example was removed rather than kept as a rule because it is not tied to retained size, cache ratio, or remaining requests. The model should not apply a cache penalty when cache telemetry is missing or when `last_cached_input_tokens` is zero (no cache discount); high observed hit rates are the signal to be careful. Keep the recall-map and user-correction preservation rules unchanged.

### By route and budget

- **Stateless Chat Completions or Responses with prefix caching** (observed: 99.8% cached in the dogfood session and ~99% in `01a2b973`, including with `prompt_cache_key` set): the cache-aware model applies. Large head compactions at 40–70% of the window paid back in 4–7 requests at `r = 0.10` and 54–87 requests at `r = 0.01`; they were clearly right with hundreds of requests remaining. Near the end of a task, defer unless the freed content greatly exceeds the retained suffix or a hard limit forces compaction.
- **Stateless without cache telemetry, or with zero cached hits:** do not apply the cache penalty. Every freed token is an immediate saving; compaction still trades summary output and quality risk, but the cache reset cost is not a reason to defer.
- **Stateful Responses:** compaction resets the chain and sends the full projected history; prior input tokens are billed as input regardless of statefulness. The same token-cost model applies to the retained history, while the chain reset adds a full-history resend even when the provider caches. Statefulness is not a cost reason to skip compaction, and `prompt_cache_key` helps both routes where the provider supports it.
- **Model and budget:** on the default 1M window, a large head compaction with `F >> R` and many steps remaining is usually worth it; a small or non-block edit that changes an early prefix is usually not. On smaller windows, the thresholds cap against `E` and compaction may be forced earlier; correctness and overflow protection win over cache cost. A cost heuristic must never suppress the complete threshold, overflow recovery, enforcement escalation, or manual Full.

### Telemetry and measurement (implemented and remaining)

- **Implemented:** `CompleteCompactionDriver::summarize` now captures `StreamEvent::Usage` and its wall-clock duration, and every summarizer request that runs appends an audit-only `compaction/summarizer { compaction_id, block_range, usage?, duration_ms }` record (in the committed transaction after its `compaction/summary`, and in failed/cancelled transactions for calls that ran). It is not a `usage` event, so `last_input_tokens`, reminder tiers, and `session_cache`/`since_compaction_cache` remain main-loop only; cost reports sum it separately. This covers the `01a2b973` 49-second summarizer latency and the ~585k-token hidden input that `compaction/start`–`compaction/end` timestamps did not show.
- **Remaining:** `context.stats` and the GUI still expose only main-loop `usage` cache totals. Whether to aggregate `compaction/summarizer` into a separate stats field or the GUI compaction card is a UI/schema choice.
- No pricing metadata exists in v1 (ADR 0033); keep reporting uncached-token equivalents and observed cache hit rates, and use route-specific prices only where a route publishes them.

## 7. Experiment protocol

1. **Deterministic fixture first.** The harness in `tests/cache_aware_compaction.rs` implements the request-derived usage model, prefix cache, three arms, no-compaction control, near-finished/long-continuation/repeated-corrections scenarios, and the overflow case; it is test-only and production behavior is unchanged. Extend it with a configurable cache ratio/write/expiry model and more workspace fixtures before adding live trials; keep workspace, initial history, tool access, budget, and route fixed within each pair.
2. **Metrics.** Report cached and uncached input, output, summary output, retries, resets, requests, latency, and independent hidden-test patch success; distinguish missing cache data from zero hits; compute cost per passing patch including failed attempts; separate model SelfCompact from complete compaction and include the summarizer's usage from `compaction/summarizer` events. Use route-specific prices only where known; otherwise report the parameterized curve.
3. **Arms.** (a) Current SelfCompact; (b) `drop_tool_results` with recall; (c) masking before summarizing, with the two interpretations above tested separately (live cascade and summarizer-input masking). Include near-finished and correction-heavy tasks explicitly; do not let a cost heuristic alter hard safety limits.
4. **Live comparison.** Only with explicit opt-in, a pinned revision, and a spend limit; no automatic live calls. Publish tested model/route combinations and unknown combinations separately.

## 8. Open questions

- Should the rubric carry a numeric break-even heuristic, or is observed hit rate plus qualitative remaining-work guidance the right level given unknown prices? (Pricing is post-v1 per ADR 0033.)
- Should `context.stats` and the GUI aggregate `compaction/summarizer` usage separately, or keep it log-only? The record itself is implemented; only presentation and aggregation remain open.
- Should complete compaction mask tool results in the summarizer input to cut hidden cost, and what does that do to F2 summary quality? This needs the matched quality experiment.
- Should enforcement accept a very small `drop_tool_results` as satisfying the step, or should a valid compaction for enforcement have to reduce context by a meaningful amount? Currently any committed effective compaction counts; repeated tiny edits can still re-arm enforcement on the next response.
- Do any target routes publish cached/uncached price ratios that Harutal should use for a route-specific recommendation, or should the experiment report the parameterized `r` curve for all routes?
