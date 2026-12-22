# Modern context compaction methods: a survey and comparison

- **Date:** 2026-12-22
- **Status:** Research note. Feeds [ADR 0007](../adr/0007-agents-rlm-teams-compaction.md) and [docs/design/agent-runtime.md](../design/agent-runtime.md). Extends the DSH / Prime Agent / SelfCompact / Infinite Context comparison in [rlm-teams-compaction.md](rlm-teams-compaction.md#3-context-compaction).
- **Scope:** in-session context compaction for coding and general agents, plus adjacent techniques often conflated with it: tool-result clearing, offloading, cross-session memory consolidation, and inference-level token/KV compression. Anthropic API features are included for design comparison only; Harutal supports OpenAI-compatible Chat Completions and Responses only.
- **Access date:** all web sources accessed 2026-12-22 unless a publication date is given. Claude Code internals and Codex thresholds marked "third-party" come from reverse-engineered analyses, not official documentation; treat them as descriptive evidence, not contracts.

## 1. Key findings

1. **Compaction is a cascade, not a single call.** Production harnesses try the cheapest step first and escalate only when pressure remains: cache-aware reordering, tool-result clearing, head/tail pruning, offloading to files, archival, section-level summaries, full summarization, and finally one reactive recovery on a provider context error. Claude Code is the clearest example (five tiers); Gemini CLI, LangChain, OpenHands, Cursor, and Codex all implement two or more of these steps.
2. **Tool results are the biggest and cheapest win.** Anthropic's context editing, LangChain's offloading, Cursor's file-backed tool output, Gemini CLI's saved truncated outputs, and Claude Code's compressed bash output all target tool output before touching conversation text. Clearing is a sub-transcript edit; summarization is a whole-transcript rewrite.
3. **Recoverability separates good from brittle compaction.** Originals in an append-only log, offload with a readable pointer, and Cursor exposing chat history as files during summarization all reduce the cost of a bad summary. LangChain states the principle plainly: "Compaction should be recoverable." The EMNLP 2026 survey names the failure **F3: Post-compression Access Failure**.
4. **Who decides matters as much as what is dropped.** Fixed threshold/interval compaction can fire mid-derivation. SelfCompact shows a model-invoked compaction tool plus a short rubric (when to fire, when to suppress) matches or exceeds fixed-interval summarization at 30–70% lower per-question cost. Strong systems combine an automatic pressure trigger, a model-facing tool, and a deterministic fallback.
5. **Cache economics change the design.** Manus calls KV-cache hit rate the single most important production metric: stable prefix, append-only context, mask tools instead of removing them. Replacing history invalidates the cached suffix; Anthropic's `clear_at_least` exists to ensure a clearing step frees enough tokens to justify the cache write. Compaction is not automatically cheaper.
6. **Provider-native compaction is now real and stateless-compatible.** OpenAI Responses accepts `context_management: [{type: "compaction", compact_threshold: N}]` and emits an encrypted opaque compaction item; it is ZDR-friendly with `store: false`, and there is a standalone stateless `POST /responses/compact` endpoint. Anthropic has threshold compaction (beta `compact-2026-01-12`) and on-demand compaction (beta `compact-2026-09-04`). rig-core 0.47.2 already exposes OpenAI `context_management` and compaction input items.
7. **Academic methods split into trainable and inference-time.** Context-Folding, AgentFold, SWE-Pruner, FoldAct, and SUPO need training or a learned compressor. ReSum, ACON's guideline optimization, SelfCompact, and ACE offer inference-time lessons a harness can adopt without fine-tuning.
8. **Handoff is a real alternative for task boundaries.** Amp removed compaction in favor of Handoff (goal-directed extraction into a new thread, user-editable draft); Cline's `new_task` does the same with a structured context block. This suits "start the next task cleanly" better than mid-task compaction, but does not replace staying inside one long task.
9. **Memory consolidation is complementary, not a replacement.** Letta's dreaming / sleep-time compute, Mem0, and Zep/Graphiti consolidate cross-session knowledge in the background. They do not keep one long task inside the window; Harutal's in-session pipeline still needs to exist.
10. **A stable failure taxonomy has emerged.** The EMNLP 2026 survey groups failures as **F1** pre-compression decision error, **F2** in-compression information loss, and **F3** post-compression access failure. Harutal's design addresses parts of each; the missing pieces are a recoverable offload/archive path and an explicit retrieval path from summaries.

## 2. Taxonomy

| Dimension | Options | Examples |
|---|---|---|
| **Layer** | Harness/input context; provider API; inference (KV cache) | Claude Code tiers; OpenAI Responses compaction; H2O/StreamingLLM |
| **Compression target** | Tool results/observations; reasoning traces; whole messages/turns; sub-trajectories; cross-session memory | Context editing; clear_thinking; summarization; Context-Folding; Letta dreaming |
| **Mechanism** | Drop/clear; prune/truncate; archive with marker; offload to file with pointer; extractive token/line pruning; abstractive summarization; staged/hierarchical section summaries; trajectory folding; playbook/memory update; handoff/restart; provider opaque compaction | clear_tool_uses; head/tail pruner; Claude Code snip; LangChain offload; SWE-Pruner; DSH summary; Claude Code context collapse; Context-Folding; ACE; Amp handoff; OpenAI compaction item |
| **Control** | Automatic threshold; fixed interval; model-decided with rubric; user-triggered; reactive on provider error | Codex 90% trigger; early fixed-interval compaction; SelfCompact; `/compact`; Claude Code reactive tier |
| **Recoverability** | Destructive rewrite; append-only shadowing; archive + retrieval pointer; provider opaque item | Naive summarization; Harutal/DSH log; Cursor history files; OpenAI encrypted item |

Two distinctions matter for design:

- **Compaction vs clearing/offloading.** Compaction replaces older conversation turns with a summary. Clearing replaces specific tool results or thinking blocks without summarizing the rest. Offloading writes the full payload to a file and leaves a preview + path. Clearing and offloading are cheaper and more recoverable; use them first.
- **Compaction vs memory vs handoff.** Memory persists knowledge across sessions. Handoff starts a fresh thread with a goal-directed extraction. Compaction keeps one session going under a fixed window. They solve different problems and should be separate UI actions and settings.

## 3. Production harnesses

### 3.1 Claude Code (third-party analysis)

The reverse-engineered analysis describes five tiers ordered from free to expensive ([Context Compaction – Inside Claude Code](https://y-agent.github.io/inside-claude-code/04-context-compaction.html)):

| Tier | Trigger | Mechanism | Model call | Recovery |
|---|---|---|---|---|---|
| **T1 Microcompact** | Continuous | Rearranges volatile content (e.g., changing system reminders) to the end so the stable prefix stays cached; does not reduce conversation size | None | Nothing lost |
| **T2 Snip Compact** | Token buffer exceeds target (analysis says ~13K over) | Archives oldest messages to a separate store and leaves a lightweight marker (LRU-style) | None | Archived messages remain retrievable |
| **T3 Context Collapse** | Usage above ~90%, then 92%, 94% | Identifies logical sections (debugging session, file edit sequence) and summarizes each independently — progressive degradation | LLM calls | Summaries replace sections |
| **T4 Auto Compact** | Usage ~90%+ | Full summarization sub-agent; keeps the last 4 messages; structured 9-section prompt; `<analysis>` scratchpad is stripped and only `<summary>` is injected; sub-agent shares the parent model and cache prefix | One sub-agent call | Original transcript kept; model sees summary |
| **T5 Reactive Compact** | Provider returns 413 Prompt Too Long | Emergency: keep last 4 messages, summarize everything else, retry once (one-attempt guard) | One call | Error surfaces if insufficient |

Additional details from the same analysis: token warning states (0–60% normal, 60–75% shortened outputs, 75–90% aggressive summarization, 90%+ auto-compact); `tokenSaverOutput` on BashTool sends a compressed version to the model while the UI shows full output; a `sessionMemoryCompact` module preserves session memory across compaction; the 9-section prompt covers primary request and intent, key technical concepts, files and code sections, errors and fixes, problem-solving approaches, all user messages verbatim, pending tasks, current work, and optional next step.

**Lesson:** progressive degradation and cache-aware ordering beat a single cliff. Keep the original transcript. Strip the summarizer's scratchpad before injection.

### 3.2 OpenAI Codex CLI

- Official slash command: `/compact` "Summarize the visible chat to free tokens" ([slash commands](https://learn.chatgpt.com/docs/cli/slash-commands.md)).
- Official prompt template ([compact/prompt.md](https://github.com/openai/codex/blob/main/codex-rs/prompts/templates/compact/prompt.md)): "You are performing a CONTEXT CHECKPOINT COMPACTION. Create a handoff summary for another LLM that will resume the task." Fields: current progress and key decisions; important context, constraints, or user preferences; what remains to be done (clear next steps); critical data, examples, or references needed to continue. Concise and structured.
- Source ([compact.rs](https://github.com/openai/codex/blob/main/codex-rs/core/src/compact.rs)): `COMPACT_USER_MESSAGE_MAX_TOKENS: usize = 20_000`; `AutoCompactionDisabled` policy; pre/post compact hooks; compaction metadata separate from replacement history; a `compact_remote_v2` module works over Responses items and retains certain tool outputs and agent messages.
- Third-party analysis ([codex-pulse](https://codex-pulse.com/guides/codex-context-window), last updated 2026-12-09, checked against codex rust-v0.174.0): default total-scope auto-compaction fires at **90%** of the resolved context window, ahead of a **95%** hard cap; on a 272,000-token window that is 244,800 tokens.

**Lesson:** a short, explicit handoff-summary template works well for coding; keep a user-message token cap on compact requests; hooks before/after compaction are useful extension points.

### 3.3 Gemini CLI

Source ([chatCompressionService.ts](https://github.com/google-gemini/gemini-cli/blob/main/packages/core/src/context/chatCompressionService.ts)):

- `DEFAULT_COMPRESSION_TOKEN_THRESHOLD = 0.5` — compress when chat history exceeds half the model's token limit.
- `RECENT_TURNS_PROTECTED = 3` — recent tool-response turns stay at full fidelity.
- Retrieval tools are exempt from collapsing into snippets (`read_file`, `read_many_files`, `get_internal_docs`, `read_mcp_resource`, `grep`, `rip_grep`, `glob`, `search_file_content`, `find_files`).
- Truncated tool output is saved to a file (`saveTruncatedToolOutput` / `formatTruncatedToolOutput`) instead of being discarded.
- Pre-compress hooks and telemetry events exist.

**Lesson:** threshold at half the window is aggressive but safe; protect recent tool turns and retrieval outputs specifically, and persist truncated tool output.

### 3.4 OpenHands

([Context Condenser](https://docs.openhands.dev/sdk/guides/context-condenser), [Condenser architecture](https://docs.openhands.dev/sdk/arch/condenser)):

- Condenser abstraction: history compression, threshold detection, condensation workflow.
- Default `LLMSummarizingCondenser`: keeps first N events + last M events, summarizes the middle with a dedicated LLM (often a cheaper model than the reasoning model); event-count threshold `max_size` (default 120), `keep_first` default 4.
- Produces a `Condensation` event containing the summary and `forgotten_event_ids`; `View.from_events()` filters forgotten events and inserts the summary.
- `PipelineCondenser` chains multiple condensers (remove old events → summarize → truncate).
- Manual trigger via a `CondensationRequest` event.

**Lesson:** keep an explicit forgotten-ids record and a composable pipeline; a dedicated cheaper summarizer is a first-class configuration.

### 3.5 LangChain / Deep Agents

- [Summarization middleware](https://reference.langchain.com/python/langchain/agents/middleware/summarization): triggers and keep amounts can be fractions, token counts, or message counts; a `TriggerClause` is AND within a clause, OR across clauses; keeps AI/Tool message pairs together; summary calls retry up to 3 times; on a `ContextOverflowError` the call is retried once with the middle of the history cut out; if it still fails the error propagates rather than fabricating a summary.
- [Context engineering with Deep Agents](https://www.langchain.com/blog/context-engineering-deep-agents-remember): offloading large tool results (roughly >20,000 tokens) to `/large_tool_results/{tool_call_id}` with a short preview and file path; oversized user messages (~50,000 tokens) to `/conversation_history/`; summarization when near the limit; skills loaded on demand; subagents isolate noisy work; a long-term memory file carries over across conversations. Stated principles: "Large inputs should be offloaded, not truncated"; "Compaction should be recoverable"; "Know-how should load on demand"; "Noisy work should be isolated"; "You should own the memory."

**Lesson:** offload rather than truncate; expose a read/paging path; preserve tool pairs; fail loudly if summary generation fails.

### 3.6 Cursor

[Dynamic context discovery](https://cursor.com/blog/dynamic-context-discovery) (published 2026-01-06):

- Long tool responses (shell, MCP) are written to files; the agent sees the path and can `tail`/read as needed, avoiding premature summarization.
- On summarization, the agent gets a reference to conversation history files; if a detail is missing from the summary it can search the history to recover it.
- MCP tool descriptions are synced to a folder; the agent receives a short static context (tool names) and looks up details on demand. An A/B test reported **46.9% lower total token consumption** in runs that call MCP tools (statistically significant, varies with number of installed MCP servers).
- Agent Skills are supported as files; terminal sessions are synced to files.
- Stated abstraction: "files are a simple and powerful primitive"; dynamic discovery beats static preloading.

**Lesson:** files as the context primitive; summary + retrievable history; lazy-load tool descriptions.

### 3.7 Cline

[Cline's `new_task` tool](https://cline.bot/blog/unlocking-persistent-memory-how-clines-new_task-tool-eliminates-context-window-limitations) (2025-04-15):

- Agent monitors context usage; rules (e.g., `.clinerules`) can set a trigger such as ">50%" and define what structured context to carry.
- The agent proposes creating a new task showing the planned `<context>` block (summary, file state, next steps); the user approves.
- `new_task` ends the current session and starts a new one preloaded with that context.

**Lesson:** user-approved handoff with an editable structured context block; a good pattern for task boundaries.

### 3.8 Amp

[Handoff (No More Compaction)](https://ampcode.com/news/handoff) (2025-10-23):

- Compaction was removed. Stated reasons: lossy summaries; summary-on-summary stacking; long meandering threads.
- Handoff: the user specifies a goal for the new thread; Amp analyzes the current thread and generates a prompt to start the new thread plus a list of relevant files. The generated prompt appears as an editable draft in the new thread.
- Examples: `/handoff now implement this for teams as well`, `/handoff execute phase one of the created plan`.

**Lesson:** for task boundaries, goal-directed extraction into a fresh thread is cleaner than compressing a long thread. It is not a substitute for keeping one long task alive.

### 3.9 Manus

[Context Engineering for AI Agents: Lessons from Building Manus](https://manus.im/blog/Context-Engineering-for-AI-Agents-Lessons-from-Building-Manus):

- KV-cache hit rate is called the single most important production metric; stable prompt prefix, append-only context, deterministic serialization, no timestamp churn in the prefix.
- Mask tools (logit masking) rather than removing them from the tool list, which would invalidate the prefix.
- File system as context: large observations are written to files and only paths are kept in context; the agent can read them back later.
- Recitation: maintain a `todo.md` and rewrite it during the task, pushing the global plan into the recent attention window and avoiding "lost in the middle".
- Keep errors in context; use few-shot examples for repetitive patterns.

**Lesson:** cache discipline and offloading can prevent many compactions; recitation is a cheap attention-management trick.

### 3.10 DSH, Prime Agent, SelfCompact, Infinite Context

These are covered in detail in [rlm-teams-compaction.md](rlm-teams-compaction.md#3-context-compaction); summary:

- **DSH:** pressure trigger; deterministic tool-result pruner and image offload first; deterministic summarizer with fixed sections and a warm-prefix call; bracketed append-only events; no model-facing compaction tool.
- **Prime Agent:** auto threshold 95%, reserve 16,384, keep recent 20,000 tokens; `compact.run()` / `compact.status()` exposed to the model; split-turn prefix summarization; overflow and empty-reply recovery.
- **SelfCompact:** model-invoked compaction tool + rubric; 30–70% lower per-question cost vs fixed-interval; up to +18.1 points on competition math and +5–9 points on agentic search.
- **Infinite Context:** model-authored `block_compact({ids, content})` over `run_code` blocks; no auxiliary model; warns that smaller context does not guarantee cache hits or lower cost.

## 4. Provider-side API compaction

### 4.1 OpenAI Responses API

From [OpenAI's Compaction guide](https://platform.openai.com/docs/guides/compaction) and [OpenRouter's compaction reference](https://openrouter.ai/docs/api_reference/responses/compaction):

- **Server-side compaction:** set `context_management: [{type: "compaction", compact_threshold: N}]` on `POST /responses`. When the rendered token count crosses the threshold, the server runs compaction, emits an encrypted `compaction` output item in the same stream, and prunes context before continuing inference. No separate call is needed.
- **Stateless chaining:** append output items (including compaction items) to the input array as usual. With `previous_response_id`, pass only the new user message.
- **Privacy:** server-side compaction is ZDR-friendly when `store: false` is set.
- **Opaque item:** the compaction item carries forward prior state and reasoning using fewer tokens; it is opaque and not human-interpretable.
- **Standalone `POST /responses/compact`:** fully stateless and ZDR-friendly; send the full context window and receive a canonical compacted window (encrypted compaction item plus retained items). Do not prune the output. It rejects histories containing `configuration_update` items; strip them, compact, then append one fresh `configuration_update` with the latest effort/format. `additional_tools` are not restored.
- **Compatibility:** OpenRouter notes compaction is supported for OpenAI models served by OpenAI or Azure; providers translated to Chat Completions or Anthropic Messages drop the field and return a normal response; other Responses-compatible providers receive it as-is with no guarantee.
- **rig-core 0.47.2:** `OpenAiResponsesOptions::context_management([ContextManagement::compaction(None)])` builds the request; compaction input items can be passed through `input(Vec<Value>)`; opaque provider items are represented by `AssistantContent::Opaque` / `ProviderItem`.

### 4.2 Anthropic Messages API (informational; not supported by Harutal)

From [Compaction](https://platform.claude.com/docs/en/build-with-claude/compaction), [Compaction at a token threshold](https://platform.claude.com/docs/en/build-with-claude/compaction-threshold), [Compaction on demand](https://platform.claude.com/docs/en/build-with-claude/compaction-on-demand), and [Context editing](https://platform.claude.com/docs/en/build-with-claude/context-editing):

- **Threshold compaction:** beta `compact-2026-01-12`; `context_management.edits: [{type: "compact_20260112"}]`. Default trigger 150,000 input tokens (minimum 50K per the cookbook); knobs `trigger`, `instructions`, `pause_after_compaction`. The API creates a `compaction` block containing the summary and continues; on subsequent requests it drops content before the block. Stateless round-trip through the response.
- **On-demand compaction:** beta `compact-2026-09-04`; send `compaction: {type: "summarize"}` with the conversation; the response is a single signed `compaction` block (readable summary + signature), not a reply. Put the block first in `messages` in place of the summarized messages. Supports keeping recent turns word for word, background compaction, and preserved thinking.
- **Context editing:** `clear_tool_uses_20250919` with `trigger` (input tokens), `keep` (default 3 tool uses), `clear_at_least`, `exclude_tools`, `clear_tool_inputs`; never clears async tool calls that are still running. `clear_thinking_20251015` manages earlier thinking blocks. Tool-result clearing invalidates cached prefixes, so `clear_at_least` ensures the clearing frees enough to justify the cache write; thinking blocks that are kept preserve the cache.
- **Memory tool:** `memory_20250818`, a model-driven file-based memory (view/create/str_replace/insert/delete/rename) implemented by the client.
- **Cookbook framing:** compaction is a whole-transcript operation; tool-result clearing is a sub-transcript operation; memory is cross-session; each targets a different kind of context growth ([cookbook](https://platform.claude.com/cookbook/tool-use-context-engineering-context-engineering-tools), published 2026-03-20).

### 4.3 Provider-side vs harness-side

| Aspect | Harness-side (local) | Provider-side (OpenAI Responses / Anthropic) |
|---|---|---|
| Control and audit | Full events, prompts, summary text in the session log | Opaque item or signed block; provider-defined summary |
| Portability | Works across every provider | Provider-specific; translated gateways may drop it |
| Quality | Depends on summarizer model and prompt | Model-native compaction; reasoning carried forward |
| Extra call | Usually one summarizer call (unless model-driven) | None in threshold mode; on-demand is a dedicated call |
| Cache | Can reuse warm prefix for the summary call; replacement invalidates suffix | Server manages cache and prefix behavior |
| Stateless / ZDR | Yes | OpenAI: ZDR-friendly with `store: false`; item round-tripped statelessly |
| Recovery | Originals in the append-only log | Opaque, not human-readable; only the producing provider can read it |
| Verdict | **Authoritative default** for Harutal | **Optional per-provider/agent** capability; never the sole strategy |

## 5. Academic methods

### 5.1 Inference-time methods

| Method | Mechanism | Reported result | Harness applicability |
|---|---|---|---|
| [SelfCompact](https://arxiv.org/abs/2606.23525) | Model-invoked compaction tool + lightweight rubric (fire when a sub-task resolves or trajectory converges; suppress mid-derivation or when stuck) | Matches/exceeds fixed-interval at 30–70% lower per-question cost; up to +18.1 points math, +5–9 agentic search | Direct: adopt the rubric and tool; no training needed |
| [ReSum](https://arxiv.org/abs/2509.13313) | Periodic external tool condenses interaction history into compact summaries; ReSum-GRPO trains summarization-aware agents | +4.5% over ReAct training-free; +8.2% with GRPO; 30B agent with 1K samples competitive | Direct: periodic summarization tool + prompt; RL variant not available to a harness |
| [ACON](https://arxiv.org/abs/2510.00615) | Optimizes compression guidelines in natural language from failure analysis; compresses observations and history; distills compressor into smaller models | Peak tokens −26–54%; up to +46% for smaller LMs on AppWorld/OfficeBench/Multi-objective QA | Partial: optimize the summary prompt from failures; distillation needs training |
| [ACE](https://arxiv.org/abs/2510.04618) | Evolving playbooks; structured incremental updates avoid brevity bias and context collapse | +10.6% on agents, +8.6% on finance; matches top AppWorld agent with a smaller model | Partial: use incremental structured notes rather than one-shot rewrites |
| [SWE-Pruner](https://arxiv.org/abs/2601.16746) | Agent gives a goal hint; a 0.6B neural skimmer selects relevant lines from code context | 23–54% token reduction on SWE-Bench Verified with improved success; up to 14.84x on LongCodeQA | Low for v1: requires a trained skimmer; watch as optional local compressor |

### 5.2 Training-based folding and RL

| Method | Mechanism | Reported result | Harness applicability |
|---|---|---|---|
| [Context-Folding](https://arxiv.org/abs/2510.11967) | Agent branches into a sub-trajectory for a subtask and folds it on completion into a concise outcome summary; FoldGRPO trains the behavior | Matches/outperforms ReAct with 10× smaller active context; outperforms summarization-based management | Direct structural idea: RLM/teammate subtasks already produce summaries; fold them |
| [AgentFold](https://arxiv.org/abs/2510.24699) | Proactive multi-scale folding: granular condensations or deep consolidation of whole subtasks; SFT only | AgentFold-30B-A3B 36.2% BrowseComp, 47.3% BrowseComp-ZH; beats larger open models and o4-mini | Structural idea: let the model choose fold granularity; training not available |
| [FoldAct](https://arxiv.org/abs/2512.22733) | Addresses RL non-stationarity of summary actions: separated loss, full-context consistency loss, selective segment training | Stable long-horizon training with 5.19× speedup | Not applicable to a harness; explains why summary actions need care |
| [SUPO](https://arxiv.org/abs/2510.06727) | End-to-end RL optimizing tool use and summarization strategies together | Improves success with same or lower working context | Not applicable; confirms summarization policy can be learned |

### 5.3 Memory consolidation (cross-session)

- **Letta / sleep-time compute:** background subagents review recent conversations, consolidate lessons, and update memory without interrupting active work; trigger after a number of steps or when the context window is compacted; optional agent review before applying; memory graph, `persona.md` and other MemFS files editable; git history/diffs ([Letta docs](https://docs.letta.com/configuration/memory), [Sleep-time compute](https://www.letta.com/blog/sleep-time-compute/)).
- **Mem0:** dynamically extracts, consolidates, and retrieves salient information; graph memory variant; 26% relative improvement in LLM-as-a-Judge over OpenAI memory, graph ~2% higher ([arXiv:2504.19413](https://arxiv.org/abs/2504.19413)).
- **Zep / Graphiti:** temporally aware knowledge graph synthesizing conversational and business data; DMR 94.8% vs MemGPT 93.4%; up to 18.5% accuracy improvement on LongMemEval with 90% lower latency than baseline ([arXiv:2501.13956](https://arxiv.org/abs/2501.13956)).

These are complementary to in-session compaction: they carry knowledge between sessions rather than keeping one task inside the window.

### 5.4 Token and KV-cache compression (inference-level; orthogonal)

- **LLMLingua:** coarse-to-fine prompt compression with a budget controller and token-level iterative compression; up to 20× compression with little performance loss ([arXiv:2310.05736](https://arxiv.org/abs/2310.05736)).
- **LLMLingua-2:** task-agnostic token classification with a bidirectional encoder; lower latency ([arXiv:2403.12968](https://arxiv.org/abs/2403.12968)).
- **H2O:** KV-cache eviction retaining heavy hitters plus recent tokens ([arXiv:2306.14048](https://arxiv.org/abs/2306.14048)).
- **StreamingLLM:** attention sinks plus a rolling KV window; stable generation up to 4M tokens ([arXiv:2309.17453](https://arxiv.org/abs/2309.17453)).

These operate inside the model server or tokenizer. They are not harness features and are out of scope for Harutal v1; they can be mentioned in provider capability notes.

## 6. Comparison matrix

### 6.1 Harnesses and APIs

| Method | Control | Mechanism | Recoverable | Extra call | Cache posture | Fit for Harutal |
|---|---|---|---|---|---|---|
| Claude Code cascade | Auto thresholds + manual `/compact` + reactive | Cache reorder → archive → staged section summaries → full summary → 413 recovery | Yes: archive + original transcript | Yes (summarizer sub-agent) | Prefix-preserving; scratchpad stripped | **Reference design**; adopt cascade, archive, scratchpad |
| OpenAI Codex `/compact` | Manual + auto 90% (third-party) | Handoff summary prompt; 20K user-message cap; remote compaction path | Transcript kept; remote items opaque | Yes | Warm prefix via remote path | Adopt concise handoff template and hooks |
| Gemini CLI compression | Auto at 0.5 window | Summarize history; protect 3 recent tool turns; exempt retrieval tools; save truncated output | Saved truncated tool output | Yes | Pre-compress hooks | Adopt retrieval-tool exemption + saved output |
| OpenHands condenser | Event-count threshold + manual request | Keep first N + last M; summarize middle with dedicated LLM; forgotten_event_ids | Event log with forgotten ids | Yes (often cheaper model) | — | Adopt forgotten-ids record and pipeline condenser |
| LangChain / Deep Agents | Token/message/fraction triggers | Offload >20K results to files; summarize; skills on demand; subagents; memory file | Yes: files + paging | Yes | — | Adopt offload-not-truncate and pair preservation |
| Cursor dynamic discovery | On demand + summarization step | Long tool responses to files; history files during summary; MCP tools lazy-loaded | Yes: files, history search | Yes | — | **Adopt files as context primitive** |
| Cline `new_task` | Rule-driven threshold + user approval | Structured context block into a fresh task | Old task retained | Yes | — | Adopt as handoff UI/action |
| Amp Handoff | User-triggered | Goal-directed extraction into a new thread + relevant files; editable draft | Old thread retained | Yes | — | Adopt as explicit handoff command |
| Manus context engineering | Continuous | Stable prefix, append-only, mask tools, file system, recitation | Files retain raw data | No | **Cache-first** | Adopt cache discipline and recitation |
| DSH / Prime / SelfCompact / Infinite Context | Pressure + model tool + fallback | Prune/offload → rubric-driven tool → fallback; block compaction | Append-only log | Mixed | Warm prefix summarizer; block replacement | Already the core of ADR 0007 |
| OpenAI server-side compaction | Threshold in request or standalone endpoint | Server emits encrypted compaction item; prunes before continuing | Opaque item; provider-only | No | Server-managed; ZDR with `store:false` | Optional per-provider/agent; rig supports it |
| Anthropic threshold/on-demand compaction | API threshold or explicit request | Signed compaction block; server drops earlier messages | Signed block; readable summary text | On-demand call only | Server-managed | Informational (API not supported) |
| Anthropic context editing | Threshold rules | Clear old tool results/thinking blocks; `clear_at_least`, `exclude_tools` | Originals not in request; client holds history | No | Invalidates prefix unless enough cleared | Adopt rule shape for Harutal clearing |
| Letta dreaming / Mem0 / Zep | Background or on compaction | Cross-session memory consolidation (graph/files) | Memory store | Yes | — | Future opt-in; separate from compaction |

### 6.2 Research methods

| Method | Mechanism | Training | Reported result | Harness takeaway |
|---|---|---|---|---|
| SelfCompact | Tool + rubric | None | 30–70% lower cost vs fixed interval; +18.1 math / +5–9 search | Adopt rubric and suppress conditions |
| ReSum | Periodic external summary tool | Optional GRPO | +4.5% training-free; +8.2% with GRPO | Periodic summarization is a valid fallback |
| ACON | Guideline optimization in natural language | None for guidelines; optional distillation | −26–54% peak tokens; +46% smaller LMs | Optimize summary prompt from failures |
| ACE | Evolving structured playbooks | None | +10.6% agents; +8.6% finance | Incremental notes beat one-shot rewrite |
| SWE-Pruner | Goal-hint neural skimmer | Yes (0.6B) | 23–54% tokens on SWE-Bench Verified, success up | Optional local compressor later |
| Context-Folding | Sub-trajectory fold | Yes (FoldGRPO) | 10× smaller active context; beats summarization | Fold RLM/teammate subtasks into outcomes |
| AgentFold | Multi-scale proactive folding | Yes (SFT) | 36.2% BrowseComp; 47.3% ZH | Let model choose fold granularity |
| FoldAct / SUPO | RL for summary actions | Yes | Stable training; 5.19× speedup / better success | Not harness-level; confirms policy matters |
| EMNLP 2026 survey | Taxonomy + failure modes | — | F1/F2/F3 failure taxonomy | Use as eval checklist |

## 7. Failure modes and mitigations

| Failure | Sources | Mitigation for Harutal |
|---|---|---|
| **F1 Pre-compression decision error** (mistimed compaction, mid-derivation) | SelfCompact; EMNLP survey; DSH balanced pairs | Pressure reminder + model tool with rubric; suppress mid-derivation; host rejects unbalanced tool pairs and protected items |
| **F2 In-compression information loss** (dropped facts, brevity bias, summary drift) | EMNLP survey; ACE; Claude Code structured prompt; Amp summary-on-summary | Fixed section template; exact paths/commands/errors/user corrections; shrink check; analysis scratchpad stripped; incremental updates; keep originals |
| **F3 Post-compression access failure** (omitted info unavailable later) | EMNLP survey; Cursor; LangChain "recoverable" | Offload with readable path; archive with retrieval pointer; transcript file/search; GUI shadowed-event viewer |
| Cache invalidation makes compaction cost more | Manus; Anthropic `clear_at_least`; Infinite Context | Stable prefix; append-only; clear only enough to justify the cache write; warm-prefix summarizer; report cache metrics |
| Stale summary / race with a new user message | Infinite Context; DSH revalidation | Revalidate the selected span at commit; keep injected context outside the span |
| Truncated or failed summary | DSH; Prime Agent | Output cap awareness; retry once with shorter instruction; mark twice-capped; typed error instead of silent truncation |
| Orphaned lock / crash between start and end | DSH | Bracket every operation; unmatched start is failed on recovery; never rewrite history |
| Estimator drift (CJK, JSON schemas) | DSH; context-rot research | Prefer provider usage anchors for identical envelopes; show uncertainty; conservative headroom |
| Permanent image offload | DSH | Log the path; make manual restore possible or clearly mark permanent |
| Provider opaque item portability | OpenAI/OpenRouter docs; design/llm.md | Tag with origin; invalidate on model/protocol switch; fallback to local; never prune a standalone compact window |
| Summary stacking / long meandering threads | Amp | Handoff for task boundaries; cap repeated compactions; keep original thread accessible |
| Over-compaction cost/latency | ACON; ReSum; SelfCompact | Cheap steps first; model-driven timing; metrics per task |

## 8. Recommendations for Harutal

1. **Keep local compaction authoritative.** Add provider-native compaction only as an explicit per-provider/agent opt-in. Local compaction stays deterministic, auditable, portable, and replayable.
2. **Expand the pipeline into a cheap-first cascade** (each stage independently logged and reversible in the projection):
   - **Measure** (existing): token meter, provider usage anchors, trigger formula.
   - **Cache discipline:** stable prefix, append-only, volatile content at the end, mask tools instead of removing them; a minimum-freed threshold (`clear_at_least`-style) before a cache-invalidating edit.
   - **Tool-result clearing:** clear the oldest tool results above a threshold, keep the last N (e.g., 3), exclude configured tools (memory, read), optionally clear tool inputs, never clear running async calls; record a `compaction/prune` event with shadowed seqs; originals stay in the log.
   - **Offload:** write large tool results or outputs to a readable file and leave a preview + path (LangChain ~20K tokens; Cursor; Gemini CLI saved output); the agent can read the file back.
   - **Head/tail pruning** (existing 8192/4096/1024 chars) for over-budget text.
   - **Image offload** (existing): log the attachment path; allow manual restore or mark permanent.
   - **Archive/snip tier (new, optional):** when still above pressure, move the oldest eligible spans to an archive store and replace with a marker + retrieval pointer, with no model call (Claude Code snip / OpenHands forgotten ids).
   - **Progressive section summaries (optional):** summarize logical sections at staged thresholds (e.g., 0.75/0.85/0.9) rather than one cliff (Claude Code context collapse).
   - **Model-driven `context.compact` with rubric** (existing): add SelfCompact-style trigger and suppress conditions; the reminder includes the compact index, budget, and rules; the host validates protected items, balanced pairs, retention, shrink, and budget.
   - **Deterministic fallback summarizer** (existing): fixed section template, warm-prefix call, retry once on output-cap truncation, mark twice-capped, typed error on failure.
   - **Reactive overflow recovery:** one compaction and retry on a provider context-length error, then a typed error.
3. **Make compaction recoverable by default.** Offloaded payloads get a path; the summary includes retrieval pointers; the session transcript is searchable via a redacted history file or the GUI shadowed-event viewer; a summary may reference history files (Cursor pattern). Never silently drop data that the model may need later.
4. **Summary format:** keep the existing sections (Goal; Constraints & Preferences; Progress; Outstanding Work with recovery pointers; Key Decisions; Next Steps; Critical Context) and add Codex-style concise handoff fields for short compactions. Preserve exact paths, commands, errors, identifiers, numbers, and user corrections. Do not inject the summarizer's analysis scratchpad. Require the summary to shrink its source.
5. **Handoff / new-thread action:** add a user-triggered "Handoff" (GUI and command) that extracts goal-relevant context into a new session draft with relevant files, user-editable, linked to the parent session. It complements compaction and handles task boundaries cleanly (Amp, Cline).
6. **Provider-native compaction (optional):** when enabled for a provider/agent, pass OpenAI Responses `context_management` with a configured threshold; treat the returned compaction item as an opaque `ProviderItem` with origin tags; do not prune a standalone `/responses/compact` window; invalidate items on model/protocol switch; fall back to local compaction if the gateway drops the field. rig-core 0.47.2 supports the request shape and opaque items.
7. **Memory / background consolidation:** keep out of v1. Design hooks for a future opt-in background "dreaming" step (Letta-style) that consolidates cross-session notes after a task or on compaction; keep it separate from in-session compaction and schema-defined.
8. **Expose every knob with provenance:** `threshold_ratio`, `retain_ratio`, `headroom_tokens`, tool-result clear trigger/keep/exclude/`clear_at_least`/clear inputs, offload threshold, prune sizes, archive on/off, progressive stages, model-driven on/off, fallback summarizer model, provider compaction on/off/threshold, handoff, image offload. The GUI renders from the schema.
9. **Build a compaction eval suite before tuning defaults.** Metrics: task success, context occupancy over time, tokens freed, cost per task, cache hit rate, retrieval/re-read rate, count of F1/F2/F3 failures, compaction count per task. Compare policies (fixed threshold vs rubric vs cascade) on long-horizon tasks; use the survey's failure taxonomy and Chroma-style long-context tasks.
10. **Guardrails:** never compact across unbalanced tool pairs; never shadow the system prompt, active user message, or retained tail; bracket operations with start/end events; revalidate before commit; failures leave the log readable; no silent truncation.

## 9. Open questions

1. **Provider-native compaction opt-in:** default off in v1, or a per-provider switch in the model editor? Recommended: off in v1; opt-in per agent/provider with a visible warning that the item is opaque and non-portable.
2. **Cascade thresholds:** one 0.8 trigger with cheap stages, or staged thresholds (0.75/0.85/0.9)? Recommended: keep one trigger for v1, run cheap stages first, add progressive section summaries behind a setting.
3. **Archive/snip tier:** add a deterministic archive-with-marker tier before summarization? Recommended: yes, configurable and off only for small windows.
4. **Tool-result clearing defaults:** keep last 3 tool uses, `clear_at_least` ~5K tokens, exclude memory/read tools? Recommended: start with keep 3, clear_at_least 5K, exclude memory tool.
5. **History file for summarization:** should the summarizer and the model get a redacted session-history file path (Cursor pattern)? Recommended: yes for the summarizer; model access through a read/grep tool on a redacted export.
6. **Handoff UI:** ship the handoff command in v1 or after the core loop? Recommended: after core loop; it is a new session flow.
7. **Background memory consolidation:** future opt-in, separate store; which format (files vs graph)? Recommended: defer until sessions/memory design.
8. **Summary scratchpad:** allow an `<analysis>` block stripped before injection? Recommended: yes for the fallback summarizer.
9. **Offload retention and redaction:** where do offloaded payloads live and how long? Recommended: under the session attachments area, logged, with secret redaction and a retention setting.
10. **Learned compressor integration:** watch ACON/SWE-Pruner; allow an optional local compressor only if it can run in the sandbox and preserve structure. Not v1.

## 10. Sources

**Anthropic**
- [Effective context engineering for AI agents](https://www.anthropic.com/research/effective-context-engineering-for-ai-agents) (2025-09-29)
- [Context engineering: memory, compaction, and tool clearing](https://platform.claude.com/cookbook/tool-use-context-engineering-context-engineering-tools) (2026-03-20)
- [Context editing](https://platform.claude.com/docs/en/build-with-claude/context-editing)
- [Compaction overview](https://platform.claude.com/docs/en/build-with-claude/compaction)
- [Compaction at a token threshold](https://platform.claude.com/docs/en/build-with-claude/compaction-threshold)
- [Compaction on demand](https://platform.claude.com/docs/en/build-with-claude/compaction-on-demand)
- [Memory tool](https://platform.claude.com/docs/en/agents-and-tools/tool-use/memory-tool)
- [Context Compaction – Inside Claude Code](https://y-agent.github.io/inside-claude-code/04-context-compaction.html) (third-party analysis)

**OpenAI / Codex**
- [Compaction guide](https://platform.openai.com/docs/guides/compaction)
- [Responses compaction on OpenRouter](https://openrouter.ai/docs/api_reference/responses/compaction)
- [Codex compact prompt](https://github.com/openai/codex/blob/main/codex-rs/prompts/templates/compact/prompt.md)
- [Codex compact.rs](https://github.com/openai/codex/blob/main/codex-rs/core/src/compact.rs)
- [Codex compact_remote_v2.rs](https://github.com/openai/codex/blob/main/codex-rs/core/src/compact_remote_v2.rs)
- [Codex CLI slash commands](https://learn.chatgpt.com/docs/cli/slash-commands.md)
- [Codex context window and compaction](https://codex-pulse.com/guides/codex-context-window) (third-party, updated 2026-12-09)

**Other harnesses**
- [Gemini CLI chatCompressionService.ts](https://github.com/google-gemini/gemini-cli/blob/main/packages/core/src/context/chatCompressionService.ts)
- [OpenHands context condenser](https://docs.openhands.dev/sdk/guides/context-condenser)
- [OpenHands condenser architecture](https://docs.openhands.dev/sdk/arch/condenser)
- [LangChain summarization middleware](https://reference.langchain.com/python/langchain/agents/middleware/summarization)
- [LangChain: Context Engineering with Deep Agents](https://www.langchain.com/blog/context-engineering-deep-agents-remember)
- [Cursor: Dynamic context discovery](https://cursor.com/blog/dynamic-context-discovery) (2026-01-06)
- [Cline: new_task and persistent memory](https://cline.bot/blog/unlocking-persistent-memory-how-clines-new_task-tool-eliminates-context-window-limitations) (2025-04-15)
- [Amp: Handoff (No More Compaction)](https://ampcode.com/news/handoff) (2025-10-23)
- [Manus: Context Engineering for AI Agents](https://manus.im/blog/Context-Engineering-for-AI-Agents-Lessons-from-Building-Manus)

**Research**
- [Context Compression for LLM Agents: A Survey of Methods, Failure Modes, and Evaluation](https://aclanthology.org/2026.emnlp-main.2396/) (EMNLP 2026)
- [Self-Compacting Language Model Agents](https://arxiv.org/abs/2606.23525)
- [ReSum: Unlocking Long-Horizon Search Intelligence via Context Summarization](https://arxiv.org/abs/2509.13313)
- [ACON: Optimizing Context Compression for Long-horizon LLM Agents](https://arxiv.org/abs/2510.00615) (ICML 2026)
- [Agentic Context Engineering (ACE)](https://arxiv.org/abs/2510.04618) (ICLR 2026)
- [SWE-Pruner: Self-Adaptive Context Pruning for Coding Agents](https://arxiv.org/abs/2601.16746)
- [Scaling Long-Horizon LLM Agent via Context-Folding](https://arxiv.org/abs/2510.11967)
- [AgentFold: Long-Horizon Web Agents with Proactive Context Management](https://arxiv.org/abs/2510.24699) (ICLR 2026)
- [FoldAct: Efficient and Stable Context Folding for Long-Horizon Search Agents](https://arxiv.org/abs/2512.22733)
- [Scaling LLM Multi-turn RL with End-to-end Summarization-based Context Management (SUPO)](https://arxiv.org/abs/2510.06727)
- [Context Rot: How Increasing Input Tokens Impacts LLM Performance](https://www.trychroma.com/research/context-rot) (2025-07-14)
- [Mem0: Building Production-Ready AI Agents with Scalable Long-Term Memory](https://arxiv.org/abs/2504.19413)
- [Zep: A Temporal Knowledge Graph Architecture for Agent Memory](https://arxiv.org/abs/2501.13956)
- [LLMLingua](https://arxiv.org/abs/2310.05736), [LLMLingua-2](https://arxiv.org/abs/2403.12968), [H2O](https://arxiv.org/abs/2306.14048), [StreamingLLM](https://arxiv.org/abs/2309.17453)
- [Letta: Memory & dreaming](https://docs.letta.com/configuration/memory), [Sleep-time compute](https://www.letta.com/blog/sleep-time-compute/)
