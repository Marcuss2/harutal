# Open questions

These are the decisions that still need the user (or a later eval). Proposed defaults are in the ADRs; "recommended" is the maintainers' current choice, not a silent decision.

## Decisions needed before or during Phase 2

| # | Question | Recommended | Why it matters |
|---|---|---|---|
| 1 | **Resolved 2026-12-22:** GUI framework — egui/eframe 0.38.x as single primary ([ADR 0002](adr/0002-gui-framework.md); [mockup receipts](../experiments/gui-mockups/README.md)); GPUI not maintained as a parallel fallback | **Decided: egui/eframe 0.38.x** | Lower footprint, far lower raw render cost, comparable visual fidelity and fast headless tests; GPUI is contingency only if a hard gate fails. |
| 2 | **Resolved 2026-12-22:** Code-mode language/runtime — Python with Pydantic Monty only, no fallback runtime, no other language ([ADR 0003](adr/0003-code-mode-runtime.md)) | **Decided: Python + Monty only** | Monty is fast and a language-level sandbox; CPython fallback and JavaScript/QuickJS are out of scope as scope creep. |
| 3 | **Resolved 2026-12-22:** Should the code runtime be persistent per agent or fresh per call? | **Decided: persistent worker per agent only** (idle-evicted; discarded/replaced per ADR 0003) | Persistent enables context-as-variable RLM; there is no fresh-per-call mode. |
| 4 | Support trust-gated project `.harutal/` (config, agents, MCP, skills) or only user `~/.harutal` + project `.agents/skills`? | **Trust-gated project `.harutal/`** | Team-shareable agents/MCP; never loads from a cloned repo until trusted. |
| 5 | Team mode default for a new root session: off or on? RLM depth default? | **Team mode off; RLM depth 2** | Team tools add context; RLM depth 2 matches Prime Agent. Both are GUI-editable. |
| 6 | Host network tools default: ask or deny? Sandbox network default? | **Host tools ask; worker/shell/stdio MCP off** | Ask is usable; the sandbox still prevents direct exfiltration. |
| 7 | Web search provider in v1: none, or one configured provider (Brave/Tavily/etc.)? | **None by default; `web.fetch` only** | Avoids adding a search API dependency; users can configure one. |
| 8 | Model catalog: ship a bundled preset snapshot, or live discovery only? | **Small built-in presets (optionally seeded from the rig catalog) + explicit discovery** | Presets help first run; live discovery can be metered/offline. |
| 9 | Credential fallback when no OS keychain is available: explicit weak file or env-only? | **Env-only by default; weak file only with explicit consent** | Avoids silently storing plaintext secrets on Linux without Secret Service. |
| 10 | Platform priority and minimum OS: Linux first? Windows 11 24H2+ for MXC? macOS minimum? | **Linux first; Windows 11 24H2+ for full sandbox; macOS best-effort with fail-closed** | Windows/macOS sandboxing is materially harder; be explicit about the boundary. |
| 11 | Is video input/output in v1? | **Defer (see #36 and [media-support.md](research/media-support.md))** | No plain video content part in Chat/Responses; `video_read` is a hosted tool; frame sampling needs an optional FFmpeg path and adds player/codec work. |
| 12 | Telemetry and update checks: off by default? | **Telemetry off; update check opt-in** | Privacy and local-first defaults. |
| 13 | Agent-authored skills: how do unsolicited suggestions, authoring subagents, and direct writes relate? | **Suggestions carry name/description only; the user edits name/description and chooses Add as project/global or Reject; the authoring subagent starts only after acceptance; explicit direct writes follow normal permissions** ([ADR 0013](adr/0013-skill-suggestions-and-browser.md)) | Preserves user agency and supports legitimate direct edits; no compaction deferral is needed. |
| 14 | **Resolved 2026-12-22:** CPython licensing/bundling — is bundling `python-build-standalone` (MPL-2.0) acceptable, or should CPython be user-provided / PSF-2.0 built? | **Decided: no CPython runtime or bundle** | Python/Monty is the only runtime (ADR 0003), so no CPython licensing/bundling work is needed. |
| 15 | **Resolved 2026-12-22:** Protocol policy — user selects Responses (default) or Chat Completions with Chat fallback on unsupported protocol before output; stateless only (`store:false`, no `previous_response_id`), stable prefix/caching, 10 retries default, stop always available, host-side web search only ([ADR 0004](adr/0004-openai-wire-protocol.md)) | **Decided** | Responses is the default and required for some models; stateless keeps Harutal in control of history, privacy, compaction, and caching; provider-hosted tools bypass policy. |
| 16 | **Resolved 2026-12-22:** LLM wire layer — adopt `rig-core` 0.47.2 behind `harutal-llm` ([ADR 0010](adr/0010-rig-as-llm-wire-layer.md)) | **Decided: `rig-core`; own crate is the contingency** | rig covers Responses/Chat, caller-built input, opaque replay, lenient streaming, errors, and a model catalog; caveats: MSRV 1.97.1, all providers compiled incl. Anthropic (rig#2237), fast 0.x churn. |
| 17 | Compaction cascade: add an archive/snip tier and progressive section summaries before full summarization? | **Archive tier yes; progressive sections behind a setting** | Cheaper than summarizing and reduces cliff-edge loss; adds settings and events. |
| 18 | Tool-result clearing defaults: keep last N, minimum freed tokens, excluded tools? | **Keep last 3 tool uses, clear at least 5K tokens, exclude memory/read tools** | Clears the dominant bloat without touching retrieval or memory results. |
| 19 | Handoff / new-thread action in v1? | **After the core loop** | Clean task-boundary UX (Amp/Cline pattern), but a new session flow. |
| 20 | Background memory consolidation ("dreaming") and cross-session memory? | **Defer; separate store, opt-in** | Complementary to compaction; needs memory design and privacy rules. |
| 21 | With `hard_push_enforcement` on and the model still ignoring after one retry, should the host run complete compaction immediately or end the turn with a typed error? | **Run complete compaction** | The user opted into enforcement; complete compaction is the deterministic backstop. |
| 22 | For small-window models where 350k/500k exceed effective input, should the host clamp reminder thresholds to effective input or switch to ratio-based reminders? | **Clamp + warn; per-model override** | Absolute defaults remain; small windows need effective values. |
| 23 | Built-in memory server default mode: `session`, `off`, or `project`? | **`session`** | Safe default with no cross-session leakage; project/shared are opt-in, off is available. |
| 24 | Memory server surface: built-in MCP server (`mcp__memory__*`) or a first-class `memory.*` namespace? | **Built-in in-process MCP server** | Reuses MCP policy, audit, and code-mode bindings; appears in the server list as built-in. |
| 25 | Project memory storage: user-home store keyed by project, or project-local `.harutal/memory`? | **User-home store keyed by canonical project id** | Avoids committing sensitive memory with the repository; trust-gated project config cannot relocate it. |
| 26 | Shared memory: allow project config to enable it, or only user config/session override? | **User config or session override only** | A cloned repo must not be able to enable cross-project memory visibility. |
| 27 | Memory inheritance in a team/RLM tree: do teammates and children share the root session scope read/write? | **Same root tree scope; siblings isolated** | Team members need shared facts; unrelated sessions must not see them. |
| 28 | Shared-memory writes: per-write approval or first-write approval plus a standing grant? | **First write approval, then standing grant with revocation/audit** | Avoids repeated prompts without granting silent cross-project writes. |
| 29 | Before complete compaction, should the host run a bounded model turn to flush memory? | **No in v1** | Soft/hard reminders give the model its window; measure whether that is enough before adding a call. |
| 30 | Untrusted workspace: force memory `off` or allow a fresh `session` scope? | **Allow session scope only; no project/shared** | Keeps memory useful without exposing persisted project or shared data. |
| 31 | Authoring subagent default model and budget? | **Inherit the suggesting agent's model (`skills.author_model` override); count authoring tokens against the session budget; keep read scope bounded to the suggestion-time snapshot, session prefix, and workspace** | Keeps authoring aligned with the model that had the context while isolating cost and permissions; the user can override the model in Settings. |
| 32 | Discover Skills providers in v1 and network policy? | **Git repos, ClawHub, and skills.sh behind opt-in `discover_network`; scan and pin every install; no background fetch** | Mirrors the desired browser while keeping network and third-party supply-chain risk explicit. |
| 33 | Bundled skills beyond `writing-for-agents`? | **None required now; `writing-for-agents` is the only fixed bundled skill, and the rest of the set is deferred** | It is already the required authoring guide; adding more later is cheap once chosen. |
| 34 | Background review and curator: v1 or deferred; if added, do they only create suggestions? | **Deferred; future versions create only name/description suggestion records, never authoring, live writes, or auto-approval** | Same benefit with user agency; avoids default background model calls and silent drift. |
| 35 | Host-side web search provider set and default: which adapters ship in v1, and what is the default? | **No provider configured by default; `web.fetch` always available; optional user-configured SearXNG or keyed providers (Tavily first; others on demand); no silent failover** | Search APIs differ sharply in price, retention, jurisdiction, and licensing; an unconfigured default avoids third-party data sharing. See [web-search-providers.md](research/web-search-providers.md). |
| 36 | Audio/video scope: stay out of v1 or promote a feature, and in what order? | **Stay out of v1 for now; capability fields default off. If promoted: audio input via Chat content part (15–21 eng-days), optional mic (+6–8), audio output playback (18–25), video frame sampling (15–21, optional system FFmpeg, no bundling); no speech/transcription endpoint or `video_read` without an ADR exception** | Preserves Chat/Responses-only, hosted-tools-off, and bounded dependencies; OpenAI audio/video support is narrow and speech models deprecate in early 2027. See [media-support.md](research/media-support.md). |

## Deferred research / later decisions

- **Token accounting accuracy:** provider usage anchors vs. heuristics for CJK/JSON; cost/cache economics; per-tree rollups.
- **Monty maturity:** pin version, track issues/upgrades, and measure unsupported-feature failure rates for the supported Python subset.
- **Windows sandbox:** MXC availability, legacy elevated helper, WSL2/VM fallback, minimum build.
- **macOS deprecation:** fallback if `sandbox-exec` is removed; signed App Sandbox helper vs. VM.
- **Linux user namespaces:** require them and document Ubuntu AppArmor profile, or offer Landlock fallback.
- **Network proxy:** embedded HTTP/SOCKS5 proxy, TLS interception/credential masking, certificate handling.
- **Audit:** separate hash-chained stream vs. session log; retention; support-bundle export.
- **Supply chain strength:** `cargo deny`/`audit` + SBOM first; `cargo vet` and signed provenance later.
- **MCP trust model:** server-level trust vs. per-tool grants; how definition changes are surfaced; MCP Tasks/elicitation scope.
- **Monorepo skills:** ancestor scanning default and bounds; flat `<name>.md` compatibility; `CLAUDE.md` fallback; AGENTS.md watcher.
- **Config versioning:** per-file version vs. one shared schema version; frontmatter aliases (`when_to_use` vs. `whenToUse`).
- **Suggestion/approval ledger:** per-machine vs. exportable; retention and export of suggestion name/description edits and authoring provenance.
- **Agent/team semantics:** child sandbox inheritance (recommend inherit/narrow), task lease TTL, wake-on-assignment opt-in.
- **Continual harness:** persistent goals, schedules, heartbeats, memory, rollback — future research; not v1.
- **Extension model:** plugin API vs. MCP/skills/agents only; A2A export/interop.
- **GUI:** binary/RSS budgets, Linux AT-SPI coverage, GPUI contingency trigger, diff/PDF components.
- **Model probing:** opt-in active capability tests; when to run them; cache identity.
- **Opaque provider items:** retention/export/redaction rules for encrypted reasoning, compaction items, and `reasoning_content`; how long to keep invalidated items after a model-family switch.
- **Provider-side state:** whether `store:true`/`previous_response_id`/Conversations should ever be offered, given retention and portability tradeoffs. Provider-side compaction is out of scope.
- **Provider OAuth/device flows** beyond API keys, if a gateway requires them.
- **rig-core lifecycle:** exact-version upgrade cadence, binary-level exclusion of rig's non-OpenAI providers (rig#2237), and the trigger for publishing Harutal's own wire crate (ADR 0010).
- **Turso build purity and upgrades:** monitor native build steps (`aegis`/`simsimd`/`bindgen`/`zstd-sys`) across Turso 0.9/1.0; fall back to `redb` + `tantivy` if zero-C build dependencies become a hard requirement (ADR 0012).
