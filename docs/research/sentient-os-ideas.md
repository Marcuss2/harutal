# SentientOS ideas and how they could plug into Harutal

> **Date:** 2026-12-28
> **Status:** Research note. Feeds [open-questions.md](../open-questions.md), [roadmap.md](../roadmap.md), and future ADRs for memory efficacy, retention gating, and outcome-driven development. No implementation decision is made here.
> **Scope:** The ideas in [Zombinator85/SentientOS][s-repo] (MIT, Python) and how each could fit Harutal's architecture, invariants, and post-v1 backlog. Earlier revisions of this note inspected the unrelated macOS app `Sentient-OS-Labs/sentient-os`; this revision replaces those findings.
> **Access date:** 2026-12-28. SentientOS source inspected at commit `559d2fd6dd44f2088f82136ac3b74356bb6ac9a8` (2026-12-28). Harutal sources are this repository's docs, ADRs, and code.
> **Method:** Primary sources only. SentientOS is MIT; Harutal is MITNC-1.1. This note borrows ideas and patterns only, not code, and any implementation must be clean-room.

## 1. What this SentientOS is

[SentientOS][s-repo] is not a personal assistant app. Its README describes a **continuing, world-coupled developmental operating environment**: a hosted Python system (with a native OS lower layer only as long-term intent) that aims for experience to become retained organization affecting later cognition, strategy, procedure, and conduct across replaceable models and software. [README][s-readme] [one-pager][s-onepager] [thesis][s-thesis]

Important structural facts from the inspected tree:

- **Large, multi-era Python repository.** ~4,573 Python files and ~2,439 test paths at the clone; many subsystems coexist, from current runtime owners to older cathedral/ritual/avatar/federation code. A capability registry has ~355 entries; the atlas distinguishes `implemented_bounded`, `service_composed`, `library_only`, and legacy surfaces. [atlas][s-atlas]
- **Hosted runtime.** `sentientosd` is an operator-gated maintenance daemon; `sentientos-chat` composes local model serving, durable conversations, and canonical memory. The docs explicitly separate implemented (mechanism exists), composed (owner-to-owner path wired), production-evidenced (qualifying real event), and projected (future hypothesis). Source and fixture tests do not establish production outcomes. [maturity][s-maturity] [overview][s-overview]
- **Five separate longitudinal substrates.** World-State (current sourced evidence), longitudinal self-model (evidence-bound claims about the system), developmental history (retained interpretations), canonical memory (explicitly retained user/conversation context), and persistent epistemic state (system-owned positions over propositions). None substitutes for another; none is current truth or authority by itself. [epistemic][s-epistemic] [self-model][s-selfmodel]
- **Canonical memory is narrow and explicit.** Ordinary chat does not write long-term memory. A user `retain` request creates a source-bound candidate; an independent admission gate must admit it; a terminal writer writes an immutable per-record JSON file and a receipt. Records are keyed by session/turn/request/operation and digest, with explicit correction links. There is no autonomous retention loop. [conversations][s-conv] [canonical memory code][s-can-mem]
- **Much of the richer memory apparatus is metadata-only or deferred.** Selective memory distillation, capsules, tombstones, forgetting curves, and live-memory writers are a long chain of contracts, gates, previews, and sandbox adapters; the governed writer adapter explicitly does not write live memory, and the atlas says many late-stage live-memory records are plans/readiness envelopes rather than canonical mutation proof. [distillation][s-distill] [writer][s-writer] [atlas][s-atlas]
- **Experimental apparatus is real and unusually explicit.** Preregistered protocols, history-present/withheld/restored interventions, five-condition A/B model replacement, deterministic fake invokers, independent scorers that do not import runtime code, receipt/digest verification, and saved artifacts exist in-tree. The README and maturity docs are careful that many runs are synthetic CPU-only or fixture-level and do not establish learning/improvement. [intervention][s-intervention] [replacement][s-replacement] [scoring][s-scoring] [README][s-readme]

The lesson for Harutal is less 'copy these organs' and more 'borrow the experimental discipline and a few memory/data-design patterns while rejecting the operating-system scope.'

## 2. Harutal constraints that decide what can plug in

Harutal is a local-first Rust desktop coding-agent harness. V1 is a Linux desktop, single-agent, code-mode-only harness with text and user-attached image input. [README][h-readme] [ADR 0017][h-0017]

- **Code mode only.** One top-level tool, `run_code`; host tools are generated Python SDK bindings. [architecture][h-arch]
- **OpenAI-compatible APIs only.** Chat Completions and Responses through `harutal-llm`; no Anthropic API/SDK and no provider-hosted tools. [ADR 0004][h-0004] [ADR 0019][h-0019]
- **Desktop GUI only.** No headless runner, server mode, or automation endpoint. [ADR 0009][h-0009]
- **Append-only session log is the source of truth.** Compaction shadows history; sealed segments and checkpoints keep the active log self-contained. [ADR 0036][h-0036]
- **Host owns trust.** Workspace confinement, permission modes, approval-gated shell, keychain/0600 credentials, redaction. [ADR 0008][h-0008] [ADR 0021][h-0021]
- **Settings are schema-driven and user-owned.** [ADR 0005][h-0005]
- **Post-v1 backlog:** MCP client, skills, Agent Plugins/hooks, built-in memory, audio/video, host-side web search/fetch, named agents/RLM/teams/task board, OS sandbox, and platform targets. [roadmap][h-roadmap]
- **Memory status today.** [ADR 0042][h-0042] defines `memory.session`, a session-scoped JSON dict, but it is **accepted design only**; no implementation exists in the crates. The older typed/Turso memory design ([ADR 0011][h-0011], [ADR 0012][h-0012], [ADR 0022][h-0022]) is reopened and deferred; `harutal-memory` is a post-v1 scaffold. [design/memory][h-memory]

Consequences for SentientOS ideas:

- SentientOS's `sentientosd` resident daemon, federation, native-OS/hardware/avatar/embodiment surfaces, and process-replacement lifecycle conflict with Harutal's desktop-only, single-process, coding-harness scope. **Reject** them.
- SentientOS's experiment-only typed-procedure DSL (`experimental_procedural_skill.py`, archives, composition search) is not a fit for Harutal skills; Harutal skills are `.agents`-format instructions authored on approval. **Do not import** the DSL.
- The usable ideas fit existing seams: the session log + ADR 0042, a retention/admission choke point in `harutal-agent`, a memory/correction protocol, `harutal-memory` (future), skills authoring (ADR 0013), post-turn hooks, and a separate eval harness.

## 3. Idea-by-idea map

| # | SentientOS idea | Fit | Harutal plug-in point | Recommendation |
|---|---|---|---|---|
| 1 | Explicit retention with source binding and admission gate | Adopt pattern | `harutal-agent` memory commit pipeline + future `memory.session`/`memory.*`; events; GUI confirmation | Commit only explicit user/model-nominated entries with source session/turn/text digest and a receipt; never auto-retain model output |
| 2 | Correction/supersession chains and competing branches | Adopt semantics | Future typed memory entries; `memory.session` protocol; prompt rendering; GUI | Corrections link to exact target IDs/digests; superseded entries stay for audit; treat a correction group as an atomic unit and fail closed if a target is missing |
| 3 | Separate typed evidence/context channels and precedence | Adapt minimally | `harutal-core` content/events, `harutal-agent` prompt projection, future memory rendering | Label memory/history as untrusted reference data; prompt states current user/workspace evidence outranks retained history; do not build a World-State OS |
| 4 | Persistent epistemic positions / longitudinal self-model | Defer | Future `harutal-memory` schema or project claims; new ADR | Useful long-term, but too heavy now; at most add `status`/`supersedes`/`freshness`/`source` fields to typed memory and keep model claims non-authoritative |
| 5 | Outcome-to-lesson developmental writeback | Adapt narrowly | Post-turn hook / task-board card / skills authoring (ADR 0013); later memory store | User-approved capture of verified outcomes into memory or skill suggestions, bound to source events; no automatic writeback, no auto-install, no model-authored truth |
| 6 | History present/withheld/restored intervention | Adopt for evals | New `harutal-eval` crate or `#[ignore]` live tests; trace from append-only log | Highest-value contribution from the image: an efficacy benchmark with controlled memory conditions and hidden scoring |
| 7 | Five-condition A/B model replacement and model provenance | Defer as harness; borrow identity binding | Existing `request/header`, `model/switch`, origin identity; eval report grouping | Do not build resident A/B serving; record enough model identity/digests for evals and comparisons, without claiming continuity |
| 8 | Independent scoring and receipt discipline | Adopt | Separate scorer process/tool, sealed answer keys, answer-free reports; Harutal session-log receipts | Score outside the agent workspace; never let the agent grade itself; test harness with fake providers; keep deterministic vs live tiers split |
| 9 | Procedural skill archives and composition search | Adapt later, not the DSL | Harutal skills (ADR 0013), future skill entries | Borrow versioned skill/archive metadata and qualification status for skill efficacy evals; do not copy executable procedure engine |
| 10 | Capability registry and maturity predicates | Borrow lightly | Research/eval reports and docs | Use implemented/composed/experimentally-tested/not-tested wording to avoid overclaiming; do not build a 355-entry registry |
| 11 | Many layered metadata-only gates for every write/effect | Reject excess | Harutal policy/approval already covers write gating | Keep minimal typed approval + audit; do not reproduce dozens of intermediate readiness envelopes |
| 12 | Resident daemon, federation, native kernel, hardware, avatar, rituals | Reject / defer | None | Outside Harutal's product scope; no server/automation endpoint |
| 13 | Memory distillation, tombstones, forgetting curves | Defer | Future typed memory design; export/import; GUI delete | Borrow deletion-recommendation != deletion and audit receipts; skip the large gated chain |

### 3.1 Explicit retention and canonical memory records

**What SentientOS does.** In `docs/architecture/persistent_governed_conversations.md`, ordinary chat never writes long-term memory. `retain: true` persists `retention_state="requested"` on the user turn and creates an exact source-bound candidate. `ExplicitRetentionAdmissionGate` controls admission; `AdmittedRetentionWriter.execute` (`sentientos/canonical_memory.py`) re-verifies candidate fields, operation binding, source-turn role/text digest/state, optional correction targets, and expected admission before writing an immutable `memory-<hash>.json` atomically (`O_EXCL`, fsync, hard link, directory fsync) with mode 0600. A receipt names memory id, source session/turn, source text digest, admission receipt digest, operation, canonical record digest, and root bindings. Retrieval is local, read-only, bounded, source-verified, and deterministic; queried text and retained text are separate labelled prompt blocks and retained text is never instructions. [conversations][s-conv] [canonical memory][s-can-mem]

**Fit.** Adopt the pattern. Harutal's ADR 0042 is a JSON dict in the log, not a separate store, so the exact file layout is not relevant. The transferable ideas are: explicit user intent (or explicit user-approved model proposal), source-turn binding, host redaction, an admission/confirmation step, fails-closed validation, and a receipt separating storage from truth. Harutal already has the append-only log and redaction choke point; the gap is the memory commit surface and a clear distinction between session-scratch dict (ADR 0042) and durable retained memory (future design).

**Plug-in.**

- Implement ADR 0042 first: `memory/session.commit` and `memory/session.snapshot` events, restore from log, caps, redaction, per-key stamps, compaction exclusion, tests. This gives agents structured session scratch state.
- For durable/cross-session memory, use a later ADR to define explicit retention: a `memory.retain`-style host action or a GUI-approved promotion from `memory.session`, source-bound to session/turn/text digest, redacted, confirmed, and logged with a receipt.
- Add session events such as `memory/retain` (with source IDs/digests and outcome) and show them in the timeline; keep source data out of logs where it is sensitive (use hashes/previews per Harutal's existing event style).

### 3.2 Corrections, supersession, and competing branches

**What SentientOS does.** Records can identify `meta.correction_schema = "sentientos.canonical_memory_correction:v1"` and `correction_targets` as `{memory_id, memory_record_digest}` pairs. The writer verifies each target exists and matches its digest. Retrieval treats a correction as one unit: if any target is missing, malformed, or digest-mismatched, the correction is omitted with `correction_context_incomplete`, and none of its links supersede older records. Competing branch groups are kept together when they fit and omitted whole when they do not; both paths identify unresolved alternatives so a later user can clarify. [canonical memory][s-can-mem] [conversations][s-conv]

**Fit.** Adopt semantics, not code. Harutal's deferred memory design already has `version`, `superseded_by`, and shadowed versions, but ADR 0042 has none of it. This is one of the most concrete ideas to borrow: an auditable correction graph is cheap and directly serves coding-project facts/preferences.

**Plug-in.** Add optional correction metadata to the future typed memory model (or to `memory.session` as a convention only after the base commits exist). Prompt rendering should show current plus explicitly linked superseded entries, never silently drop a target. The GUI should offer 'correct this memory' with the linked question. Tests should cover missing target, tampered digest, and branch groups.

### 3.3 Separate evidence channels and precedence

**What SentientOS does.** Resident cognition receives four separately typed channels: current World-State evidence, prior self-model, prior epistemic state, and developmental history. Instructions say current evidence takes precedence over conflicting prior claims for present-condition claims; conflicts should be surfaced as uncertainty; history is never current truth. Context hygiene packets label inclusion/exclusion reasons, provenance, freshness, and safety metadata. [epistemic][s-epistemic] [spine][s-spine] [epistemic-dev][s-epistemic-dev]

**Fit.** Adapt minimally. Harutal already separates system prompt, pinned `AGENTS.md`, projected history, tool results, and runtime/compaction notices. What it lacks is a first-class rendering convention for remembered or retrieved facts/preferences: provenance, date, trust, and 'historical, not current truth' framing. Do not import World-State facts or an epistemic ontology.

**Plug-in.** When the future memory store injects pinned entries or search results, render them as a labelled reference block with id, source session/time, kind, and trust; prompt states that memory is evidence and may be stale, and that current user instructions/workspace state win. Keep model-visible search results opt-in through tools, with a bounded pinned block only for user-approved entries. [design/memory][h-memory]

### 3.4 Persistent epistemic positions and longitudinal self-model

**What SentientOS does.** `PersistentEpistemicStateOwner` stores immutable proposition/evidence records and CAS state generations; it distinguishes unknown/supported/contested/superseded, support/contradiction/dependency/freshness, and refuses model-authored truth. `LongitudinalSelfModelOwner` makes evidence-bound claims about the system's own condition from validated World-State snapshots, with freshness, contradiction, withdrawal, and supersession, and no action authority. The registry says the self-model is a separate derived plane and not a default resident writer; epistemic evidence/state composition is opt-in. [epistemic][s-epistemic] [self-model][s-selfmodel] [registry][s-registry]

**Fit.** Defer as a full mechanism. It is overkill for a coding harness and depends on governance/evidence substrates Harutal will not have. The useful kernel is the claim shape: stable id, source evidence, status, freshness, supersedes links, and explicit non-authority. That could live as optional typed fields in Harutal's future memory entries.

**Plug-in.** If Harutal ever adds project memory, add `status` (`active`/`contested`/`superseded`/`withdrawn`), `source`, `supersedes`, and optional `expires_at`/`verified_at` to the typed entry schema. Do not build epistemic state or self-model owners in v1/post-v1 without a concrete product need.

### 3.5 Developmental writeback (outcome -> durable lesson)

**What SentientOS does.** A resident path can select World-State evidence, run a bounded governed local interpretation, create an untrusted candidate, consume a separate control-plane admission, append an immutable developmental-history record with a receipt, and retrieve it later; the intervention experiment then compares history present/withheld/restored. Even here, the docs state storage != truth, retrieval != causal proof, output difference != improvement; much evidence is synthetic; the writeback capability is `partial` under `bounded_state_transition`. [writeback][s-writeback] [writeback authority][s-writeback-auth]

**Fit.** Adapt narrowly as a **user-approved learning loop**, not an autonomous 'self'. Harutal has no durable skill/memory authoring except ADR 0013's on-approval skill authoring (post-v1). The valuable pattern is separating candidate, explicit approval/admission, durable storage, and later evaluation.

**Plug-in.** After a task completes, an opt-in post-turn hook or task-board card can propose: 'save this verified lesson as a project memory' or 'add this workflow as a skill suggestion'. Only user click approves; the authoring path follows ADR 0013 and keeps a link to the source session/turn/test result. Do not auto-write or auto-install. Evaluation of whether such lessons help belongs to the memory/skill efficacy benchmark.

### 3.6 History present/withheld/restored and other ablations

**What SentientOS does.** `developmental_history_intervention_experiment.py` preregisters exact task, projection, history, model, authority, and template digests, then runs the same evidence/model under `history_present`, `history_withheld`, and `history_restored` (unscheduled legacy order; newer protocols counterbalance six permutations), with receipt-checked scores and immutable cohort summaries. It can combine with model replacement into A+history/A-history/B+history/B-history/restored-A. Other ablations include raw-history vs candidate-rule vs sham vs empty-history arms and negative-example prompt ablations. [intervention][s-intervention] [replacement][s-replacement] [README][s-readme]

**Fit.** Adopt as evaluation design. This is the core of the image's point and the most directly useful idea for Harutal. Harutal's compaction tests verify preservation/reconstruction/wire mapping; they do not test downstream performance.

**Plug-in.** A new `harutal-eval` crate (or `#[ignore]` live tests in `harutal-agent`) with: same task/model/config, varying only memory state; condition arms `none`, `full`, `drop-one`, `sham`, `stale`, `compacted` (and optionally `raw-history` vs derived memory); hidden tests outside the workspace; fresh session/workspace per task; scoring after the run; receipts from the append-only log. Deterministic harness tests use a fake provider; live provider tests stay `#[ignore]` and report cost/tokens. See [memory efficacy fact-check][h-bench] for the detailed plan.

### 3.7 Model A/B replacement and provenance

**What SentientOS does.** `developmental_model_replacement_experiment.py` compares model A and B under frozen context and history, binds exact artifact/content/config/authority digests, checks temperature zero and budget, and classifies output differences/restoration; it is an experimental instrument, not production hot-swap. Provenance claims (teacher/student, distillation, etc.) are stored separately and never imply truth or authority. [replacement][s-replacement] [thesis][s-thesis]

**Fit.** Defer as a harness. Harutal already logs `request/header` and `model/switch`; it can compare models in an eval without building a resident replacement experiment. The borrow-worthy point is binding model/provider/base URL/API/config identity to evaluation runs so results are attributable and not mixed across models.

**Plug-in.** In the eval report, record provider id, model id, protocol, base URL, relevant settings digests, app version, and per-run usage. Group results by model. No new production event type is required for most of this; if missing, an eval-only manifest suffices.

### 3.8 Independent scoring

**What SentientOS does.** `tools/score_strategy_inclusion_pair_independent.py`, `tools/score_boolean_procedure_cycle_independent.py`, `tools/score_synthetic_conflict_history_intervention.py`, and `scripts/score_codex_*` are separate scorers that do not import runtime code, accept frozen private task plans/answer keys and receipts, recompute scores, and emit answer-free reports. Saved evidence is reverified by digest; several studies use a separate scoring process and custody process under the same operator/account, and explicitly note no independent operator. [scoring][s-scoring] [controls][s-controls]

**Fit.** Adopt. Harutal currently has behavioral harness tests (fake provider, fixtures), not task-performance scoring. The separation is practical even for a desktop app: keep the scorer code and hidden test data outside the agent workspace; score after the agent ends; never let the agent read or write the scorer.

**Plug-in.** Make `harutal-eval` a local GUI-triggered tool or a separate binary/crate, not a headless production runner. The eval harness prepares task repos and hidden tests, runs a normal Harutal session (fake provider for harness tests, live provider for `#[ignore]` runs), then scores using only the session log and hidden fixtures, writes an answer-free report. Add a `--deterministic` mode and a `--live` mode explicitly. No server endpoint is needed.

### 3.9 Procedural skills and archives

**What SentientOS does.** `sentientos/experimental_procedural_skill.py` defines a small whitelist of deterministic typed transformations serialised as programs; `experimental_procedural_skill_archive.py` stores/qualifies/selects them; composition search and binary-feedback acquisition search candidate procedures under frozen archives, then experiments test if prior outcomes reduce acquisition cost or improve selection. Results are mixed: positive selection effects inside a synthetic affine/text-DSL family, a **negative transfer** result in a cross-family pilot (more labels/evaluations at equal held-out success), and many in-family null/small effects. [procedure code][s-proc] [plasticity protocol][s-protocol] [result][s-plasticity] [binary result][s-binary] [README][s-readme]

**Fit.** Adapt later, not the DSL. Harutal skills are Markdown instructions and on-approval authoring; a procedure archive for arbitrary typed transforms does not map. But the idea of versioning a skill/entry, recording qualification/source outcomes, and testing whether it transfers is directly applicable to Harutal skills and memory.

**Plug-in.** When skills exist ([ADR 0013][h-0013]), add skill usage/efficacy evals: compare skill-on vs skill-off vs irrelevant skill vs raw-history instructions on hidden tasks; record skill version, source session, and outcomes. Until then, no procedural experiment machinery.

### 3.10 Capability maturity labels

**What SentientOS does.** The README/maturity report define implemented/composed/production-evidenced/projected and warn that source, composition, enablement, and measured outcomes are independent; capability registry entries declare implemented vs deferred surfaces and forbidden implications; the atlas maps each subsystem's maturity, liveness, activation, authority, effect, and persistence. [maturity][s-maturity] [atlas][s-atlas] [registry][s-registry]

**Fit.** Borrow wording discipline lightly, not the 355-row registry. Harutal's ADR/design docs and README already say 'post-v1', 'scaffold', 'not implemented'. Adding a short status line or predicate vocabulary to research/eval reports (for example 'implemented', 'tested deterministically', 'tested on live model', 'projected') reduces misreadings like the image's 'memory surviving compaction implemented'.

**Plug-in.** In research notes and future eval reports, state the evidence tier explicitly. Optionally add a 'Status' line to design docs where status is easy to misread (design/memory.md now has one). No code surface.

### 3.11 Reject or defer

- **Resident daemon, wake helper, process replacement, federation, native kernel, hardware/avatar/embodiment, cameras, rituals:** reject for Harutal's desktop coding-harness scope; they also conflict with ADR 0009 (no headless) and the one-desktop-process architecture. Even the in-GUI scheduler/proactive features from the earlier wrong-repo note would need a separate ADR; this SentientOS does not make a stronger case for them.
- **Huge metadata-only gate chains:** reject. Reuse Harutal's approval/policy plus a single admission point at the effect; the SentientOS chain is designed for a research instrument with many untrusted model-proposed effects, not a desktop coding harness.
- **Selective memory distillation / forgetting curve / tomb chain:** defer. The useful semantic is 'deletion recommendation is not deletion'; Harutal's memory design can implement forget/tombstone with audit and explicit user action when memory lands.
- **World-State/epistemic/self-model owners:** defer unless a concrete product requirement emerges. A lightweight status/supersession/freshness field is sufficient for now.

## 4. What Harutal would need to make the strongest idea real

If the goal is to adopt the image's core recommendation (measure whether memory improves later work), the ordering is:

1. **Implement ADR 0042** (`memory.session`): commit/restore/caps/redaction/stamps/compaction exclusion, deterministic tests. Without a memory surface there is nothing to ablate.
2. **Build a memory efficacy eval harness** (`harutal-eval` or `#[ignore]` live tests): deterministic tier with fake provider; live tier with hidden scorers; condition matrix and report. Start with coding tasks and decision-critical memory.
3. **Add explicit durable retention semantics** (separate from session scratch): source-bound, user-approved, redacted, audited, with corrections/supersession. Borrow SentientOS's admission/record-digest pattern, not its file layout.
4. **Add memory provenance and precedence in prompt rendering**: labelled reference block, source id/time/trust, 'historical not current truth', conflicts surfaced.
5. **Add an optional post-task outcome capture** into task-board suggestions or memory/skill proposals; user-approved only; tied to source session/tests.
6. **Only then** consider skills efficacy and procedural transfer. Do not build a resident daemon or A/B replacement service.

## 5. Open questions

- Should the first Harutal memory benchmark target only session memory (ADR 0042) or include future project/shared memory? Likely session first, with project in the design.
- Is the benchmark run from the GUI, a dev-only CLI, or ignored integration tests? ADR 0009 still forbids a production automation server; a local eval harness is a development tool.
- How many seeds/models/tasks are needed for a credible signal, and who pays for live-provider runs?
- Should memory efficacy be an advisory report or a release gate for compaction/memory changes?
- Which claims in the image's conversation were about a private research note? The public SentientOS repository contains much apparatus and many bounded results; ask for the specific paper/note if the author refers to unpublished findings.

## 6. Sources

All sources accessed 2026-12-28. SentientOS source links point to [Zombinator85/SentientOS][s-repo] at inspected commit `559d2fd6dd44f2088f82136ac3b74356bb6ac9a8`.

### SentientOS

- [Repository README][s-readme]
- [One-page thesis][s-onepager]
- [Project thesis][s-thesis]
- [Current system orientation][s-orient]
- [Public technical overview][s-overview]
- [Whole-system maturity report][s-maturity]
- [Current repository system atlas][s-atlas]
- [Persistent governed conversations][s-conv]
- [Canonical memory code][s-can-mem]
- [Persistent epistemic state][s-epistemic]
- [Resident epistemic development][s-epistemic-dev]
- [Self-model surfaces][s-selfmodel]
- [World-State evidence board][s-world]
- [Context hygiene spine][s-spine]
- [Selective memory distillation contract][s-distill]
- [Governed memory writer adapter][s-writer]
- [Resident developmental cognition][s-resident]
- [Resident developmental writeback authority][s-writeback-auth]
- [Developmental-history intervention experiment][s-intervention]
- [Developmental cognitive-model replacement experiment][s-replacement]
- [Durable learning condition branch design][s-durable]
- [Agent plasticity transfer protocol draft][s-protocol]
- [Exploratory cross-family acquisition-method result (negative transfer)][s-plasticity]
- [Binary policy history transfer pilot result][s-binary]
- [Frequency-prior transfer result][s-freq]
- [Qualified procedure source selection result][s-source-select]
- [Affine sequential qualified chain result][s-chain]
- [Strategy inclusion independent scoring][s-scoring]
- [Cognition experiment controls][s-controls]
- [Experimental procedural skill code][s-proc]
- [Capability registry][s-registry]
- [Durable goal-state contract][s-goal-state]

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
[h-0016]: ../adr/0016-web-search-provider-trait.md
[h-0017]: ../adr/0017-v1-bootstrap-scope.md
[h-0019]: ../adr/0019-own-openai-wire-crate.md
[h-0021]: ../adr/0021-credential-fallback.md
[h-0022]: ../adr/0022-native-memory-tools.md
[h-0036]: ../adr/0036-segmented-session-log.md
[h-0042]: ../adr/0042-session-memory-dict.md
[h-memory]: ../design/memory.md
[h-bench]: memory-efficacy-benchmark.md

[s-repo]: https://github.com/Zombinator85/SentientOS
[s-readme]: https://github.com/Zombinator85/SentientOS/blob/559d2fd6dd44f2088f82136ac3b74356bb6ac9a8/README.md
[s-onepager]: https://github.com/Zombinator85/SentientOS/blob/559d2fd6dd44f2088f82136ac3b74356bb6ac9a8/one_pager.md
[s-thesis]: https://github.com/Zombinator85/SentientOS/blob/559d2fd6dd44f2088f82136ac3b74356bb6ac9a8/docs/architecture/sentientos_project_thesis.md
[s-orient]: https://github.com/Zombinator85/SentientOS/blob/559d2fd6dd44f2088f82136ac3b74356bb6ac9a8/docs/architecture/current_system_orientation.md
[s-overview]: https://github.com/Zombinator85/SentientOS/blob/559d2fd6dd44f2088f82136ac3b74356bb6ac9a8/docs/architecture/public_technical_overview.md
[s-maturity]: https://github.com/Zombinator85/SentientOS/blob/559d2fd6dd44f2088f82136ac3b74356bb6ac9a8/docs/architecture/whole_system_maturity_report.md
[s-atlas]: https://github.com/Zombinator85/SentientOS/blob/559d2fd6dd44f2088f82136ac3b74356bb6ac9a8/docs/architecture/current_repository_system_atlas.md
[s-conv]: https://github.com/Zombinator85/SentientOS/blob/559d2fd6dd44f2088f82136ac3b74356bb6ac9a8/docs/architecture/persistent_governed_conversations.md
[s-can-mem]: https://github.com/Zombinator85/SentientOS/blob/559d2fd6dd44f2088f82136ac3b74356bb6ac9a8/sentientos/canonical_memory.py
[s-epistemic]: https://github.com/Zombinator85/SentientOS/blob/559d2fd6dd44f2088f82136ac3b74356bb6ac9a8/docs/architecture/persistent_epistemic_state.md
[s-epistemic-dev]: https://github.com/Zombinator85/SentientOS/blob/559d2fd6dd44f2088f82136ac3b74356bb6ac9a8/docs/architecture/resident_epistemic_development.md
[s-selfmodel]: https://github.com/Zombinator85/SentientOS/blob/559d2fd6dd44f2088f82136ac3b74356bb6ac9a8/docs/SELF_MODEL.md
[s-world]: https://github.com/Zombinator85/SentientOS/blob/559d2fd6dd44f2088f82136ac3b74356bb6ac9a8/docs/architecture/world_state_evidence_board.md
[s-spine]: https://github.com/Zombinator85/SentientOS/blob/559d2fd6dd44f2088f82136ac3b74356bb6ac9a8/docs/architecture/context_hygiene_spine.md
[s-distill]: https://github.com/Zombinator85/SentientOS/blob/559d2fd6dd44f2088f82136ac3b74356bb6ac9a8/docs/architecture/selective_memory_distillation_contract.md
[s-writer]: https://github.com/Zombinator85/SentientOS/blob/559d2fd6dd44f2088f82136ac3b74356bb6ac9a8/docs/architecture/governed_memory_writer_adapter.md
[s-resident]: https://github.com/Zombinator85/SentientOS/blob/559d2fd6dd44f2088f82136ac3b74356bb6ac9a8/docs/development/resident_developmental_cognition.md
[s-writeback-auth]: https://github.com/Zombinator85/SentientOS/blob/559d2fd6dd44f2088f82136ac3b74356bb6ac9a8/docs/development/resident_developmental_writeback_authority.md
[s-writeback]: https://github.com/Zombinator85/SentientOS/blob/559d2fd6dd44f2088f82136ac3b74356bb6ac9a8/sentientos/resident_developmental_writeback.py
[s-intervention]: https://github.com/Zombinator85/SentientOS/blob/559d2fd6dd44f2088f82136ac3b74356bb6ac9a8/docs/development/developmental_history_intervention_experiment.md
[s-replacement]: https://github.com/Zombinator85/SentientOS/blob/559d2fd6dd44f2088f82136ac3b74356bb6ac9a8/docs/development/developmental_model_replacement_experiment.md
[s-durable]: https://github.com/Zombinator85/SentientOS/blob/559d2fd6dd44f2088f82136ac3b74356bb6ac9a8/docs/development/durable_learning_condition_branch_design.md
[s-protocol]: https://github.com/Zombinator85/SentientOS/blob/559d2fd6dd44f2088f82136ac3b74356bb6ac9a8/docs/development/agent_plasticity_transfer_protocol_draft_20261224.md
[s-plasticity]: https://github.com/Zombinator85/SentientOS/blob/559d2fd6dd44f2088f82136ac3b74356bb6ac9a8/docs/development/agent_plasticity_exploratory_transfer_result_20261224.md
[s-binary]: https://github.com/Zombinator85/SentientOS/blob/559d2fd6dd44f2088f82136ac3b74356bb6ac9a8/docs/development/binary_policy_history_transfer_pilot_v2_result.md
[s-freq]: https://github.com/Zombinator85/SentientOS/blob/559d2fd6dd44f2088f82136ac3b74356bb6ac9a8/docs/development/frequency_prior_exploratory_transfer_result_20261224.md
[s-source-select]: https://github.com/Zombinator85/SentientOS/blob/559d2fd6dd44f2088f82136ac3b74356bb6ac9a8/docs/development/qualified_procedure_source_selection_transfer_result_20261221.md
[s-chain]: https://github.com/Zombinator85/SentientOS/blob/559d2fd6dd44f2088f82136ac3b74356bb6ac9a8/docs/development/affine_sequential_qualified_chain_v2_result.md
[s-scoring]: https://github.com/Zombinator85/SentientOS/blob/559d2fd6dd44f2088f82136ac3b74356bb6ac9a8/docs/development/strategy_inclusion_independent_scoring.md
[s-controls]: https://github.com/Zombinator85/SentientOS/blob/559d2fd6dd44f2088f82136ac3b74356bb6ac9a8/docs/development/cognition_experiment_controls.md
[s-proc]: https://github.com/Zombinator85/SentientOS/blob/559d2fd6dd44f2088f82136ac3b74356bb6ac9a8/sentientos/experimental_procedural_skill.py
[s-registry]: https://github.com/Zombinator85/SentientOS/blob/559d2fd6dd44f2088f82136ac3b74356bb6ac9a8/sentientos/capability_registry.py
[s-goal-state]: https://github.com/Zombinator85/SentientOS/blob/559d2fd6dd44f2088f82136ac3b74356bb6ac9a8/docs/development/durable_goal_state_contract.md
