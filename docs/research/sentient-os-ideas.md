# Sentient OS ideas and how they could plug into Harutal

> **Date:** 2026-12-28
> **Status:** Research note. Feeds [open-questions.md](../open-questions.md), [roadmap.md](../roadmap.md), and future ADRs for background/proactive runs, memory export, and MCP sharing. No implementation decision is made here.
> **Scope:** The ideas in Sentient OS (YC F26), a macOS personal AI, and how each could fit Harutal's architecture, invariants, and post-v1 backlog.
> **Access date:** 2026-12-28. Sentient OS sources are the public repository, its feature docs, and the README screenshots; Harutal sources are this repository's docs and ADRs.
> **Method:** Primary sources only. Sentient OS is AGPL-3.0; Harutal is MITNC-1.1. This note borrows ideas and patterns only, not code, and any implementation must be clean-room.

## 1. What Sentient OS is

[Sentient OS][s-site] (YC F26) is an open-source ([AGPL-3.0][s-license]) macOS personal AI app. Its README describes an on-device model that reads selected local sources overnight, a Markdown knowledge base, proactive morning cards, computer-use Sidekick, Magic Reply, Summarize/Proofread, an overnight scheduler, and optional encrypted MCP sharing. [README][s-readme] [docs map][s-docs] [SECURITY][s-security] [YC launch][s-yc]

The four public README screenshots inspected for this note show:

- **Morning home** ([`proactive.jpg`][s-proactive-shot]): cards such as an overdue reply, a subscription renewal, a train booking, expense receipts, a group trip plan, and a sealed gift letter, plus a `Computer use` composer. This is proactive intelligence plus computer use.
- **Knowledge window** ([`knowledge.jpg`][s-knowledge-shot]): "Sentient's on-device LLM understands your life overnight", a `README.md` portrait, folders, and a constellation graph, with "Saved locally on your Mac". This is on-device ingestion plus the Markdown vault.
- **Under the hood** ([`under-the-hood.png`][s-under-the-hood-shot]): local sources -> on-device model (Gemma 4 E4B) -> summaries -> `codex cli` -> GPT-5.6 Sol through a ChatGPT subscription -> knowledge base -> morning cards and Sidekick; "Sentient's servers: there's nothing here." This is the architecture, and it also shows the dependencies Harutal cannot adopt.
- **Cloud MCP sharing** ([`mcp.png`][s-mcp-shot]): "Give your AIs your knowledge base" with AES-256-GCM encryption, a relay, read-only MCP access, a 30-day expiry, and no accounts. This is the MCP mirror.

The architecture is macOS/Swift and depends on `codex exec` and `claude -p` as frontier engines, ChatGPT/Claude subscriptions, OpenAI's signed native computer-use helper, and optional hosted services (Anthropic inference, Composio connectors, Sentient relays). [docs map][s-docs] [SECURITY][s-security]

## 2. Harutal constraints that decide what can plug in

Harutal is a local-first Rust desktop coding-agent harness. V1 is a Linux desktop, single-agent, code-mode-only harness with text and user-attached image input. [README][h-readme] [ADR 0017][h-0017]

- **Code mode only.** The model sees one function tool, `run_code`, and writes Python against a generated host-tool SDK. [architecture][h-arch]
- **OpenAI-compatible APIs only.** Chat Completions and Responses through `harutal-llm`; no Anthropic API/SDK, no provider-hosted tools, no third-party provider wire code. [ADR 0004][h-0004] [ADR 0019][h-0019]
- **Desktop GUI only.** No headless runner, server mode, JSON-RPC/ACP endpoint, or automation server. [ADR 0009][h-0009]
- **The append-only session log is the source of truth.** Compaction shadows history; sealed segments and checkpoints keep the active log self-contained. [ADR 0036][h-0036]
- **The host owns trust.** Workspace confinement, permission modes, approval-gated shell, keychain/0600 credentials, and redaction. [ADR 0008][h-0008] [ADR 0021][h-0021] [design/security][h-security]
- **Settings are schema-driven and user-owned.** Every setting has a schema and GUI control with provenance. [ADR 0005][h-0005]
- **Post-v1 backlog:** MCP client, skills, Agent Plugins/hooks, built-in memory, audio/video, host-side web search/fetch, named agents/RLM/teams/task board, OS sandbox, and cross-platform targets. [roadmap][h-roadmap]

Consequences for Sentient OS ideas:

- Anything that requires `codex`/`claude` CLIs, ChatGPT/Claude subscription auth, Anthropic inference, provider-hosted computer use, or a hosted connector gateway is **not adoptable as-is**.
- Anything that requires a background daemon, root wake helper, cloud relay, or automation server conflicts with ADR 0009 and the one-desktop-process architecture; it needs a new ADR and a strong reason.
- Ideas that fit are those expressible as a host-side tool namespace, a host-initiated utility call, a background session inside the GUI process, a task-board card, an MCP client/server, a config schema section, or a GUI view over existing events.

## 3. Idea-by-idea map

| # | Sentient OS idea | Fit | Harutal plug-in point | Recommendation |
|---|---|---|---|---|
| 1 | On-device ingestion and triage | Adapt (narrow) | Background job runner + utility model route + memory store; no personal-life sources | Start with explicit workspace indexing, not overnight life ingestion |
| 2 | Markdown knowledge vault | Adapt | `harutal-memory` export/import + GUI browser; keep Turso as source of truth | Borrow atomic staging, freshness checks, provenance tags; skip the constellation graph as core |
| 3 | Proactive intelligence | Adopt pattern | Task board + named agents + scheduler + new ADR for background runs | High value after task board/scheduler; read-only preparation, user-triggered execution |
| 4 | Sidekick computer use | Reject core; allow via MCP | `harutal-mcp` external computer-use server; new ADR for native automation if ever | Do not build native computer use now; provider-hosted computer use stays off |
| 5 | Magic Reply / Double Tap | Adapt as composer action | Composer draft action + optional style file + per-task model override | Low priority; no global hotkey, screen capture, or auto-paste |
| 6 | Summarize / Proofread | Adapt as GUI actions | Composer/transcript context actions using the configured provider | Low-medium priority; no separate cloud relay |
| 7 | Voice dictation / notch / hotkeys | Defer | ADR 0015 mic/audio path or a local transcription provider behind a new ADR | No notch; global hotkey is post-v1 GUI polish |
| 8 | Overnight scheduler / wake helper | Defer / reject root helper | In-app scheduler inside the GUI process; new ADR for scheduled runs | No root daemon, no wake-from-sleep; opt-in, visible queue, budget caps, Stop |
| 9 | MCP mirror / knowledge sharing | Adapt locally; reject cloud relay | Markdown/JSONL export first; optional local read-only MCP server behind a new ADR | No cloud relay or password-in-URL design |
| 10 | Direct MCP connectors / OAuth | Adopt (already planned) | `harutal-mcp` + `mcp.toml` + per-tool permissions (ADR 0006) | Borrow OAuth/PKCE/keychain details; reject hosted connector gateway |
| 11 | Local inference engine | Adapt via provider | Existing OpenAI-compatible provider config; utility model route | Do not embed LiteRT-LM; use LM Studio/Ollama/llama.cpp endpoints |
| 12 | Privacy and per-feature provider routing | Adopt principles | Per-task model overrides + data-flow view in Settings | Aligns with local-first; add explicit "what leaves this machine" disclosure |
| 13 | Gift letter / onboarding / morning home | Low priority | One-time workspace briefing; proactive cards are idea 3 | Optional; not a core feature |
| 14 | Codex/Claude CLI and hosted connectors | Reject | None | Violates OpenAI-compatible-only, no Anthropic, no provider-hosted tools, local-first custody |

### 3.1 On-device ingestion and triage

**What Sentient OS does.** A `Connector -> IterativeRun -> CycleStore` pipeline reads selected local sources (Files, WhatsApp, iMessage, Apple Notes, Apple Mail, Apple Calendar, SiYuan) and runs each item through an on-device Gemma 4 E4B model via LiteRT-LM. The model classifies each item as `survivor`, `junk`, or `sensitive`; a deterministic PII backstop (SSN, Luhn-valid card number, passport number) drops would-be survivors whose summary or title contains those identifiers. Useful summaries then go to the chosen frontier model to build knowledge. The pipeline has per-item timeouts, per-source budgets, checkpoints, GPU-wedge recovery, and a 3 AM scheduler. [ingestion][s-ingestion] [engine][s-engine] [scheduling][s-scheduling]

**Fit.** Adapt narrowly. Personal-life sources (mail, chats, calendar, notes) are outside Harutal's coding-harness scope and would require broad OS permissions and a new trust model. The useful pattern is background indexing of workspace artifacts (repo docs, `AGENTS.md`, git history, session summaries) into memory or a knowledge store, with deterministic redaction and bounded per-item context. Local inference should be an OpenAI-compatible provider (LM Studio, Ollama, llama.cpp), not an embedded LiteRT-LM engine.

**How it could plug in.**

- `harutal-config`: a new `[background]` or `[ingest]` section (sources, schedule, model route, budgets, enable flag), schema-defined and GUI-editable.
- `harutal-agent` (or a new `harutal-jobs` crate): a background job runner that runs as a separate session inside the GUI process, with read-only permission and no write tools unless the user starts an action.
- `harutal-store`: job state and events in the append-only log; reuse the session log's recovery and checkpoint patterns (ADR 0036).
- `harutal-memory` (post-v1): store summaries and extracted facts; reuse the memory design's provenance, trust, and redaction rules ([ADR 0011][h-0011], [ADR 0012][h-0012], [ADR 0022][h-0022], [design/memory][h-memory]).
- `harutal-core`: reuse `SecretRedactor` and add deterministic sensitive-content checks before any background write or export; model-based triage is advisory and must fail closed.
- `harutal-app`: Settings and a visible job/status surface; Stop cancels the job.
- A **utility model route** (a provider/model used for host-initiated, non-code-mode calls such as triage or summarization, where `tool_calling` may be off) needs a small ADR because the main agent's code mode requires tool calling. Complete-compaction summarization already anticipates a user override ([ADR 0007][h-0007]); this generalizes it.

**Reject.** Apple Mail/WhatsApp/iMessage/Notes/Calendar ingestion, Full Disk Access, LiteRT-LM embedding, and the macOS wake helper.

**Priority.** Medium. Start with an explicit "Index this workspace" action, not automatic overnight reading.

### 3.2 Markdown knowledge vault

**What Sentient OS does.** The knowledge base is a folder of ordinary Markdown files at `~/Sentient OS - Knowledge Base/`, with a root `README.md` written for an AI reader, roughly 80-120 notes, `[[wikilinks]]`, and a `writingstyle.md` support file. The chosen frontier model writes notes in a staging directory and the live folder is replaced by an atomic swap; an update run copies the live vault, checks its fingerprint at swap time, and aborts if the user edited a note during the run. The Knowledge window offers a reader and a constellation graph. [vault][s-vault]

**Fit.** Adapt. Harutal's memory design already chooses a Turso database with FTS, audit events, scopes, and Markdown/JSONL export ([ADR 0011][h-0011], [ADR 0012][h-0012], [ADR 0022][h-0022], [design/memory][h-memory]). [ADR 0042][h-0042] defines the first memory surface, a session-scoped `memory.session` dict in the log; the repository currently has no memory implementation in the v1 crates (`harutal-memory` is a post-v1 scaffold). Replacing Turso with Markdown as the source of truth would lose FTS, versioning, and audit; instead, add Markdown export/import and a memory browser, both already in the memory design. Borrow the atomic staging swap and freshness check for generated artifacts (skills already stage bundles and promote atomically in [ADR 0013][h-0013]), source-trust tags (memory provenance/trust already exists in the design), and the "README for an AI reader" idea (`AGENTS.md` already serves this role for projects).

**How it could plug in.**

- `harutal-memory`: export/import to Markdown + JSONL with frontmatter (id, scope, kind, tags, timestamps, provenance, supersedes), redacted; import creates new ids and records provenance. This is already in [design/memory.md](../design/memory.md).
- `harutal-app`: memory browser (search, inspect, edit, pin, delete, export) and an optional graph/constellation view over tags or links; the graph is UI sugar, not a storage requirement.
- `harutal-agent`: memory tools (`memory.write/search/get/update/forget/stats`) and the session dict; no new storage engine.
- If a "project knowledge" folder is wanted, keep it in the Data root or use existing `AGENTS.md` and repository docs; [ADR 0005][h-0005] forbids a project `.harutal/` directory.

**Reject.** Markdown as the primary store, the constellation graph as a core feature, and personal-life notes.

**Priority.** Medium; it rides on the post-v1 memory feature. The separate question of whether persisted memory actually improves later task performance is covered in [memory-efficacy-benchmark.md](memory-efficacy-benchmark.md).

### 3.3 Proactive intelligence

**What Sentient OS does.** Overnight, a hermetic judge reads the last 7 days of summaries and returns up to 8 ranked action items. A second read-only pass verifies each item against the live world (knowledge base, read-only Gmail MCP, web search, calendar) and prepares up to 5 ready-to-fire actions: a verbatim draft, a routing recipe, a recipient, button text, sources, and a review note. It never fires, never uses computer use, and strips write/destructive connector tools from the run. The home shows cards; clicking a card hands the reviewed request to the normal main agent. A one-time "gift letter" is generated from the knowledge base. [proactive][s-proactive]

**Fit.** Adopt the pattern; it maps well onto Harutal's post-v1 task board, named agents, RLM/teams, and scheduler ([ADR 0007][h-0007], [design/agent-runtime][h-agent-runtime]), but needs a new ADR for scheduled/background runs. The split is good: a hermetic read-only judge, a read-only verification/preparation pass, and user-triggered execution through the normal agent. Harutal's approval model, append-only log, and Stop control fit the "never auto-execute" rule.

**How it could plug in.**

- New ADR: **scheduled and proactive runs** (opt-in, GUI-process only, budget caps, quiet hours, no auto-execution, no computer use, read-only permission ceiling, visible queue, Stop).
- `harutal-agent`: background run orchestration; the judge can be a read-only named agent with no tools except memory search; the research/prepare pass can use `harutal-web` search/fetch ([ADR 0016][h-0016]) and read-only MCP tools ([ADR 0006][h-0006]).
- `harutal-core`: new events such as `proactive/run` and `proactive/suggestion`, or reuse task-board events from ADR 0007; suggestions reference the background session id and source events.
- `harutal-store`: persist suggestions/cards; they survive restarts and compaction.
- `harutal-app`: a Suggestions section or task-board column; Mission Control already exists as a workspace overview and could host suggestion tiles ([design/gui][h-gui]). Clicking "Run" starts a normal session with the card as context.
- `harutal-config`: schedule, sources, instructions, model route, token/cost budget, enable flag.
- Reuse the task board (ADR 0007) as the landing zone: a suggestion is a card in backlog/todo with a prepared prompt/plan; the user starts it.

**Reject.** Personal-life proactive cards, the gift letter, auto-firing actions, and computer use inside research.

**Priority.** High after task board/scheduler exist; start with a narrow opt-in "scheduled repo briefing / follow-up suggestions" feature.

### 3.4 Sidekick computer use

**What Sentient OS does.** Sidekick uses OpenAI's signed native helper through `codex exec` to see the screen, click, type, attach files, and move between apps and the logged-in browser. It captures a still of every display at fire time, has one app-wide task lock, shows progress in the notch, and provides STOP. App contents are treated as data, not instructions. [sidekick][s-sidekick] [native computer use][s-computer-use]

**Fit.** Reject for core now; allow via MCP later. Provider-hosted computer use is explicitly disabled in Harutal ([ADR 0004][h-0004], [design/tools][h-tools]), and there is no macOS helper or native screen/input tooling. A native desktop automation tool namespace would be a large security surface: screen capture of secrets, input injection, accessibility permissions, Wayland/X11 fragmentation, and per-action approval. It would need a new ADR, OS sandbox/permission work ([ADR 0008][h-0008]), redaction, and a Stop path. A safer path is computer use as an MCP server (for example Playwright/browser automation) once MCP lands, with per-tool permissions and a dedicated browser profile; that does not cover logged-in desktop apps. A narrow "capture a user-approved screen region" tool feeding image input could be considered later; Harutal already accepts user-attached images.

**How it could plug in.**

- `harutal-mcp`: an external computer-use MCP server, with per-tool `allow`/`ask`/`deny` permissions and definition-hash re-approval (ADR 0006).
- `harutal-agent`: policy/approval and Stop; no provider-hosted tools.
- `harutal-core`: tool descriptors only if a native namespace is ever added; that needs a new ADR.

**Reject.** OpenAI's native helper, `codex`/`claude` CLIs, provider-hosted computer use, and the "own cursor" UX.

**Priority.** Low; defer.

### 3.5 Magic Reply / Double Tap

**What Sentient OS does.** Double-tapping the Sidekick key (right Command by default) reads the visible conversation, the knowledge base, and a one-time `writingstyle.md` snapshot, then pastes an unsent draft into the focused field. It has its own provider setting, including local models. The agent-facing `magic_reply` tool returns draft text with `applied: false` and `sent: false`; sending stays with the user. [double tap][s-double-tap]

**Fit.** Adapt as a composer action, not an OS-wide feature. Harutal is a coding harness and has no global hotkey, accessibility paste, or screen capture ([design/gui][h-gui]). The useful subset is a GUI "Draft" action in the composer that uses selected text or the current session context plus an optional user-owned style file (or a skill) to insert an unsent draft. A separate provider maps to a per-task model override (for example a `[quick_actions]` provider/model) or simply the current model. Do not auto-collect sent messages from chats or mail.

**How it could plug in.**

- `harutal-app`: composer action; insert draft into the composer, never send.
- `harutal-config`: optional style file path and quick-action model override.
- `harutal-agent`: host-initiated utility call with an event/audit record; could be a skill instead of core.
- `harutal-core`: a `utility/request` event if host-initiated calls need their own audit shape.

**Reject.** Global double-tap hotkey, screen capture, auto-paste into other apps, and writing-style collection from chats/mail.

**Priority.** Low.

### 3.6 Summarize / Proofread

**What Sentient OS does.** Summarize reads the active document through accessibility APIs plus a window image and sends bounded content to a relay; Proofread copies the selected text, sends only the selection, requires an exact match before pasting the correction, and restores the clipboard. Both use separate cloud routes. [summarize][s-summarize] [proofread][s-proofread]

**Fit.** Adapt as GUI actions ([design/gui][h-gui]). Summarize can act on the selected transcript, the current session, or an attached image; Proofread can act on selected composer text. Use the configured provider, not a separate relay. Host-initiated utility calls need an event/audit path; they could be a normal session turn with a hidden prompt or a new `utility/request` event. Proofread's exact-match verification before replacing text is a good safety pattern for any host text insertion.

**How it could plug in.**

- `harutal-app`: composer/transcript context actions.
- `harutal-agent`: utility call; no new model-visible tool.
- `harutal-core`: event type if needed.

**Reject.** Separate cloud relay, accessibility screen scraping, and clipboard hijacking.

**Priority.** Low-medium; easy GUI polish.

### 3.7 Voice dictation / notch / hotkeys

**What Sentient OS does.** Holding the Sidekick key or the physical notch for 250 ms starts dictation through ElevenLabs Scribe; the notch also supports click-to-type, physical tap calibration, and a global hotkey. [sidekick][s-sidekick] [SECURITY][s-security]

**Fit.** Defer. [ADR 0015][h-0015] includes microphone capture and audio input, but explicitly excludes `/v1/audio/transcriptions`, `/v1/audio/speech`, and `/v1/realtime` without a further ADR. Voice dictation would need a transcription route (a local Whisper server or a new ADR exception). A global hotkey or tray icon is post-v1 GUI polish; the notch is macOS hardware-specific.

**How it could plug in.**

- `harutal-app`: microphone capture and dictation UI (ADR 0015).
- `harutal-llm`: audio input path (ADR 0015), or a local transcription provider behind a new ADR.
- No notch, no physical tap, no global hotkey in the near term.

**Priority.** Low.

### 3.8 Overnight scheduler / wake helper

**What Sentient OS does.** At 3 AM, with the app running in the menu bar and the Mac plugged in, a root LaunchDaemon wakes the Mac (including with the lid closed), runs analysis, and returns to sleep. It uses `pmset -a disablesleep 1`, a deadman timer, a 6-hour awake ceiling, power gates, launch-at-login, checkpoints, and a morning-after caution. [scheduling][s-scheduling]

**Fit.** Defer; reject the root helper. Harutal has no scheduler in v1, and [ADR 0009][h-0009] forbids a headless runner or automation server. A root wake helper is a privileged daemon and platform-specific; it conflicts with the one-desktop-process architecture ([architecture][h-arch]) and with "Stop always works" unless carefully bounded. If scheduled work is wanted, it should run inside the GUI process while the app is open, with explicit opt-in, a visible queue, budget caps, and Stop. Checkpoints/resume can reuse the append-only log and background job state.

**How it could plug in.**

- New ADR for scheduled runs (GUI-process only, no root, no wake-from-sleep).
- `harutal-agent`: in-app scheduler; `harutal-config`: schedule, power/battery policy, budget, enable flag; `harutal-store`: job state; `harutal-app`: queue/status UI.
- No root daemon, no `pmset`/`disablesleep`, no wake-from-sleep.

**Priority.** Low; only after background runs exist.

### 3.9 MCP mirror / sharing knowledge

**What Sentient OS does.** An optional hosted MCP server exposes the knowledge folder to ChatGPT/Claude (including phone apps). The Mac encrypts the folder with AES-256-GCM before upload; the relay stores ciphertext and decrypts in memory per request. A single password in the share URL derives the user id and encryption key; the server exposes two read-only tools (`get_structure`, `get_files`); copies expire after 30 days without sync. [mirror][s-mirror]

**Fit.** Adapt locally; reject the cloud relay for now. Harutal is local-first ([design/security][h-security]) and its architecture says one desktop process with no server or automation endpoint ([ADR 0009][h-0009]). A cloud relay is a hosted service and adds key-management, password-in-URL, and relay-decryption risks. Better: local export (Markdown/JSONL) plus an optional local read-only MCP server over stdio or loopback for other local AI apps, behind explicit opt-in and a new ADR (ADR 0009 forbids a server mode, so this needs an explicit exception). Alternatively, other tools can read exported files with no server at all. If cloud sync is ever wanted, it needs a separate security ADR, key management in the OS credential store, no password-in-URL, explicit consent, and retention/expiry.

**How it could plug in.**

- `harutal-memory`: Markdown/JSONL export first.
- New `harutal-mcp` server mode (new ADR) exposing read-only memory/session search to local clients; per-client consent and audit.
- `harutal-app`: sharing settings and a clear data-flow explanation.
- No cloud relay, no password-in-URL design.

**Priority.** Medium; export first, local MCP server later.

### 3.10 Direct MCP connectors / OAuth

**What Sentient OS does.** Direct MCP connections let Sentient own a user's OAuth grant to a remote MCP service (for example Granola or Notion), store it in Keychain, and supply access headers to the selected engine per run. It uses OAuth discovery, PKCE, a bounded loopback callback, pinned HTTPS origins, tool inventory, connection generations, and read-only background attachments. Hosted connectors use Composio. [connectors][s-connectors] [SECURITY][s-security]

**Fit.** Adopt; this is already planned. [ADR 0006][h-0006] specifies an MCP client with OAuth 2.1/PKCE/CIMD, stdio and Streamable HTTP, per-tool permissions, definition-hash re-approval, and sandboxed stdio servers. Sentient's Direct MCP validates the design; borrow implementation notes (PKCE, loopback callback, keychain grants, connection-generation binding, read-only background policy). Reject the hosted connector gateway (Composio): third-party credential custody conflicts with local-first/keychain custody and per-tool approval. Local source connectors (Apple Mail, etc.) are macOS/personal-life; coding-relevant connectors (GitHub, Linear, Notion, Slack) can be ordinary MCP servers.

**How it could plug in.**

- `harutal-mcp` + `harutal-config` `mcp.toml` + GUI settings (ADR 0006).
- `harutal-agent`: per-tool permissions and approvals.
- `harutal-core`: tool descriptors and definition hashes.

**Priority.** High; already on the post-v1 backlog.

### 3.11 Local inference engine

**What Sentient OS does.** The local pipeline runs Gemma 4 E4B through a customized LiteRT-LM integration: Metal for text and vision, speculative decoding with multi-token prediction, a tuned visual-token budget, bounded context and KV-cache budgets, a fresh conversation per item, a loaded engine reused across a batch, checkpoints, output limits, and GPU-wedge recovery. [engine][s-engine]

**Fit.** Adapt via provider, not embedded. Harutal already supports OpenAI-compatible local endpoints (LM Studio, Ollama, llama.cpp) as providers ([design/tools][h-tools]); embedding LiteRT-LM would add a Swift/Apple-only engine, a large dependency, and build/license complexity. Borrow the reliability patterns: bounded per-item context, a fresh conversation per item, output limits, checkpoint/resume, worker/GPU recovery, and model-download verification if Harutal ever bundles a model (probably not). Harutal's Monty worker crash recovery and session log already cover some of this.

**How it could plug in.**

- Existing provider/model config in `harutal-config` and `harutal-llm`; a local server is just another provider.
- A utility model route for host-initiated calls where `tool_calling` may be off; new ADR if it bypasses code mode.
- `harutal-agent`: background job runner with bounded per-item context and checkpoints.

**Priority.** Medium; local provider support already exists, the utility route is the new part.

### 3.12 Privacy and per-feature provider routing

**What Sentient OS does.** On-device first; separate provider routes for Magic Reply, Summarize, Proofread, and voice; explicit data-flow disclosure; no accounts; user-owned Markdown; optional sharing. [README][s-readme] [SECURITY][s-security]

**Fit.** Adopt the principles. This aligns with Harutal's local-first stance, user-owned config/sessions, keychain credentials, redaction, and explicit stateful Responses opt-in ([design/security][h-security]). Borrow per-task model/provider overrides (background, utility, compaction), a "Data & About" view showing what leaves the machine per feature, explicit consent for background/network work, and no silent fallback. Harutal already has Settings -> Data & About ([design/gui][h-gui]); it could add a data-flow summary.

**How it could plug in.**

- `harutal-config`: schema sections for per-task model overrides.
- `harutal-app`: Settings data-flow view.
- `harutal-agent`: routing and consent checks.

**Priority.** Medium.

### 3.13 Gift letter / onboarding / morning home

**What Sentient OS does.** A one-time frontier call reads the knowledge base and writes a short "gift letter" as `Gift from Sentient.md`, which the home renders as a sealed envelope. The morning home shows proactive cards; onboarding includes a film. [proactive][s-proactive] [README][s-readme]

**Fit.** Low priority / adapt. A one-time "workspace briefing" (repo overview) on first open, generated from `AGENTS.md` and a repo scan, could be a nice touch, but it is not core. Morning home cards are idea 3. The onboarding film is not relevant.

**How it could plug in.**

- `harutal-app`: onboarding/briefing view.
- `harutal-agent`: one-time utility call; no new storage.

**Priority.** Low.

### 3.14 Codex/Claude CLI and hosted connectors

**What Sentient OS does.** `codex exec` and `claude -p` are the frontier engines; users can use ChatGPT/Claude subscriptions; optional hosted inference uses Anthropic; hosted connectors use Composio. [docs map][s-docs] [SECURITY][s-security]

**Fit.** Reject. This violates Harutal's OpenAI-compatible-only rule, the no-Anthropic rule, the no-provider-hosted-tools rule, the no-third-party-CLI dependency, and local-first credential custody ([ADR 0004][h-0004], [ADR 0019][h-0019]). Harutal owns `harutal-llm` and uses API endpoints/keys.

**Priority.** Not applicable.

## 4. What I would build first

1. **Local/utility model routing** (small, high leverage). Allow a separate provider/model for host-initiated utility calls (background triage, summaries, quick actions) with `tool_calling` off; keep the main agent code-mode-only. Needs a small ADR. Plug-in: `harutal-config`, `harutal-llm`, `harutal-agent`.
2. **Memory export and browser** (post-v1 memory). Markdown/JSONL export with frontmatter, import, and a GUI browser; borrow atomic staging and freshness checks. Plug-in: `harutal-memory`, `harutal-app`.
3. **MCP client** (already ADR 0006). Unlocks connectors and computer-use-via-MCP; borrow Sentient's OAuth/PKCE/keychain/generation-binding details; reject the hosted gateway.
4. **Task board + named agents + scheduler** (ADR 0007 plus a new ADR). Then proactive suggestions as read-only background runs producing task cards; user-triggered execution; no auto-fire; budget caps.
5. **Quick actions** (draft/proofread/summarize selection) as composer actions using the configured provider; optional user-owned style file; no OS hotkeys or screen scraping.
6. **Local read-only MCP server / export** for sharing knowledge with other local AIs; new ADR; no cloud relay.
7. **Defer or reject:** personal-life ingestion, macOS wake helper, notch/hotkeys, embedded LiteRT-LM, cloud MCP relay, hosted connectors, provider-hosted computer use, and `codex`/`claude` CLIs.

## 5. Open questions

- Does Harutal want any background or autonomous work at all, or should it stay strictly user-turn-driven? (ADR 0009 tension.)
- Should background/utility calls use a separate model route, and how are cost and consent surfaced?
- Is a local read-only MCP server for memory acceptable under ADR 0009, or is file export enough?
- Should computer use be allowed only via MCP, or is a native desktop automation tool namespace ever in scope?
- What is the scope of "knowledge" for a coding harness: project memory, session summaries, repo docs, or personal-life data? (Recommendation: project/session only.)
- Should proactive suggestions be task-board cards, a separate inbox, or Mission Control tiles?
- How should AGPL-3.0 Sentient OS code be handled? Ideas only, clean-room; direct code reuse is incompatible with MITNC-1.1.

## Sources

All sources accessed 2026-12-28.

### Sentient OS

[s-readme]: https://github.com/Sentient-OS-Labs/sentient-os/blob/main/README.md
[s-docs]: https://github.com/Sentient-OS-Labs/sentient-os/blob/main/Sentient%20OS%20macOS/Documentation%20-%20General%20-%20README.md
[s-security]: https://github.com/Sentient-OS-Labs/sentient-os/blob/main/SECURITY.md
[s-proactive]: https://github.com/Sentient-OS-Labs/sentient-os/blob/main/Sentient%20OS%20macOS/Proactive/Documentation%20-%20Proactive%20Intelligence.md
[s-vault]: https://github.com/Sentient-OS-Labs/sentient-os/blob/main/Sentient%20OS%20macOS/Vault/Documentation%20-%20Knowledge%20Base%20(Vault).md
[s-mirror]: https://github.com/Sentient-OS-Labs/sentient-os/blob/main/Sentient%20OS%20macOS/Cloud/Documentation%20-%20Cloud%20-%20MCP%20Mirror.md
[s-double-tap]: https://github.com/Sentient-OS-Labs/sentient-os/blob/main/Sentient%20OS%20macOS/Double%20Tap/Documentation%20-%20Double%20Tap.md
[s-sidekick]: https://github.com/Sentient-OS-Labs/sentient-os/blob/main/Sentient%20OS%20macOS/Notch%20Magic/Documentation%20-%20Sidekick%20-%20General.md
[s-summarize]: https://github.com/Sentient-OS-Labs/sentient-os/blob/main/Sentient%20OS%20macOS/Summarize/Documentation%20-%20Summarize.md
[s-proofread]: https://github.com/Sentient-OS-Labs/sentient-os/blob/main/Sentient%20OS%20macOS/Proofread/Documentation%20-%20Proofread.md
[s-ingestion]: https://github.com/Sentient-OS-Labs/sentient-os/blob/main/Sentient%20OS%20macOS/Ingestion/Documentation%20-%20Ingestion%20Pipeline.md
[s-engine]: https://github.com/Sentient-OS-Labs/sentient-os/blob/main/Sentient%20OS%20macOS/Engine/Documentation%20-%20On-Device%20Engine%20%26%20Triage.md
[s-scheduling]: https://github.com/Sentient-OS-Labs/sentient-os/blob/main/Sentient%20OS%20macOS/Scheduling/Documentation%20-%20Overnight%20Scheduler%20%26%20Wake%20Helper.md
[s-computer-use]: https://github.com/Sentient-OS-Labs/sentient-os/blob/main/Sentient%20OS%20macOS/Driver/Documentation%20-%20Native%20Computer%20Use.md
[s-connectors]: https://github.com/Sentient-OS-Labs/sentient-os/blob/main/Sentient%20OS%20macOS/Connectors/Documentation%20-%20Connectors%20(Direct%20MCP).md
[s-site]: https://sentient-os.ai/
[s-yc]: https://www.ycombinator.com/launches/WUE-sentient-os-on-device-ai-that-knows-you-and-takes-over-your-work
[s-license]: https://github.com/Sentient-OS-Labs/sentient-os/blob/main/LICENSE
[s-proactive-shot]: https://github.com/Sentient-OS-Labs/sentient-os/blob/main/.github/readme/proactive.jpg
[s-knowledge-shot]: https://github.com/Sentient-OS-Labs/sentient-os/blob/main/.github/readme/knowledge.jpg
[s-under-the-hood-shot]: https://github.com/Sentient-OS-Labs/sentient-os/blob/main/.github/readme/under-the-hood.png
[s-mcp-shot]: https://github.com/Sentient-OS-Labs/sentient-os/blob/main/.github/readme/mcp.png

### Harutal

[h-readme]: ../../README.md
[h-arch]: ../architecture.md
[h-roadmap]: ../roadmap.md
[h-0004]: ../adr/0004-openai-wire-protocol.md
[h-0005]: ../adr/0005-config-and-home-layout.md
[h-0006]: ../adr/0006-mcp-and-code-mode.md
[h-0007]: ../adr/0007-agents-rlm-teams-compaction.md
[h-0008]: ../adr/0008-security-and-sandboxing.md
[h-0009]: ../adr/0009-no-headless-mode.md
[h-0011]: ../adr/0011-builtin-memory-server.md
[h-0012]: ../adr/0012-memory-storage-engine.md
[h-0013]: ../adr/0013-skill-suggestions-and-browser.md
[h-0015]: ../adr/0015-audio-video-support.md
[h-0016]: ../adr/0016-web-search-provider-trait.md
[h-0017]: ../adr/0017-v1-bootstrap-scope.md
[h-0019]: ../adr/0019-own-openai-wire-crate.md
[h-0021]: ../adr/0021-credential-fallback.md
[h-0022]: ../adr/0022-native-memory-tools.md
[h-0036]: ../adr/0036-segmented-session-log.md
[h-0042]: ../adr/0042-session-memory-dict.md
[h-memory]: ../design/memory.md
[h-tools]: ../design/tools.md
[h-gui]: ../design/gui.md
[h-agent-runtime]: ../design/agent-runtime.md
[h-security]: ../design/security.md
