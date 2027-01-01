# Architecture Decision Records

One decision per record. Status is `Proposed`, `Accepted`, or `Superseded by ADR-NNNN`. A changed decision gets a new ADR; old records normally stay for history, except a record intentionally removed to satisfy a product constraint (noted below).

**[ADR 0017](0017-v1-bootstrap-scope.md) controls v1 scope, amended by [ADR 0018](0018-v1-image-input.md), [ADR 0020](0020-code-mode-runtime-refinements.md), [ADR 0021](0021-credential-fallback.md), [ADR 0024](0024-block-aware-selfcompact.md), [ADR 0025](0025-block-scoped-reasoning-and-reminders.md), [ADR 0026](0026-stateful-responses.md), [ADR 0027](0027-compaction-stateful-shell-credentials-corrections.md), [ADR 0028](0028-compaction-spans-summary-recompaction-and-recovery.md), [ADR 0031](0031-autodetect-responses-state.md), [ADR 0033](0033-prompt-cache-key.md), [ADR 0034](0034-reminder-cadence-and-compact-rows.md), [ADR 0035](0035-block-id-spelling.md), [ADR 0037](0037-stateful-unsupported-fallback.md), and [ADR 0038](0038-stateful-preflight-probe.md).** Other records describe the full target architecture; the **V1 role** column shows whether a record is implemented in v1, only partly, or deferred. Post-v1 designs remain valid but must not leak into v1 milestones.

| ADR | Title | Status | V1 role |
|---|---|---|---|
| [0001](0001-rust-desktop-and-mitnc.md) | Rust desktop harness under MITNC-1.1 | Accepted (license amended by ADR 0053) | Core |
| [0002](0002-gui-framework.md) | Native GUI framework | Accepted (egui/eframe 0.38.x) | Core (minimal shell) |
| [0003](0003-code-mode-runtime.md) | Code-mode runtime and language | Accepted (Python/Monty only, persistent worker; amended by ADR 0020, ADR 0029) | Core |
| [0004](0004-openai-wire-protocol.md) | OpenAI Chat Completions and Responses layer | Accepted (amended by ADR 0015, ADR 0016, ADR 0018, ADR 0019, ADR 0025, ADR 0026, ADR 0028, ADR 0031, ADR 0037, ADR 0038, ADR 0039, ADR 0040) | Core subset (ADR 0017–ADR 0019, ADR 0025, ADR 0026, ADR 0028, ADR 0040) |
| [0005](0005-config-and-home-layout.md) | Configuration, XDG home layout, skills, and instructions | Accepted (amended by ADR 0013, ADR 0014, ADR 0021) | Config/AGENTS.md subset (ADR 0017) |
| [0006](0006-mcp-and-code-mode.md) | MCP integration and code-mode projection | Accepted | Deferred |
| [0007](0007-agents-rlm-teams-compaction.md) | Named agents, RLM, teammates, and compaction | Accepted (amended by ADR 0024, ADR 0025, ADR 0049) | Compaction subset (ADR 0024/0025); RLM and Swarm Board peers shipped under ADR 0049; Named agent TOML files and shared task board deferred |
| [0008](0008-security-and-sandboxing.md) | Security, permissions, and sandboxing | Accepted | Basic permission subset in ADR 0017; sandbox/most security deferred |
| [0009](0009-no-headless-mode.md) | Headless mode dropped in favor of `pi` | Superseded by ADR-0051 | Core boundary (historical) |
| [0011](0011-builtin-memory-server.md) | Built-in local-first memory tools | Accepted (storage engine amended by ADR 0012; native tool surface amended by ADR 0022) | Deferred |
| [0012](0012-memory-storage-engine.md) | Memory storage engine: Turso with the native crate | Accepted | Deferred |
| [0013](0013-skill-suggestions-and-browser.md) | Agent-suggested skills, handoff authoring, and skill browser | Accepted (amended by ADR 0023, ADR 0056, 2027-01-01 cited-blocks + visible handoff + 4-phase rollout) | Active post-v1 (`harutal-skills`) |
| [0014](0014-agent-plugins-and-hooks.md) | Agent Plugins 1.1, `.agents` project root, and portable hooks | Accepted | Deferred |
| [0015](0015-audio-video-support.md) | Audio and video support | Accepted | Deferred |
| [0016](0016-web-search-provider-trait.md) | Host-side web search provider trait with Exa first | Accepted | Deferred |
| [0017](0017-v1-bootstrap-scope.md) | V1 bootstrap scope — minimal self-hosting coding harness | Accepted (amended by ADR 0018, ADR 0020, ADR 0021, ADR 0024, ADR 0025, ADR 0026, ADR 0027, ADR 0028, ADR 0031, ADR 0033, ADR 0034, ADR 0037, ADR 0038) | V1 scope |
| [0018](0018-v1-image-input.md) | V1 image input for UI screenshots | Accepted (amended by ADR 0019, ADR 0027, ADR 0028) | Core (user image attachments) |
| [0019](0019-own-openai-wire-crate.md) | Own OpenAI-compatible wire crate | Accepted (amended by ADR 0027) | Core |
| [0020](0020-code-mode-runtime-refinements.md) | V1 code-mode refinements: reset notices, keyword-arg SDK, asyncio.gather | Accepted (amended by ADR 0028, ADR 0029, ADR 0030) | Core |
| [0021](0021-credential-fallback.md) | Credential fallback when the OS keychain is unavailable | Accepted (amended by ADR 0027) | Core |
| [0022](0022-native-memory-tools.md) | Built-in memory as native code-mode tools, not MCP | Accepted | Deferred |
| [0023](0023-skill-name-collision-warning.md) | Skill-name collision warning in authoring UI | Accepted | Deferred |
| [0024](0024-block-aware-selfcompact.md) | Block-aware SelfCompact: footers, rubric, recall, 1M ratios, v1 tiers | Accepted (amended by ADR 0027, ADR 0028, ADR 0035) | Core |
| [0025](0025-block-scoped-reasoning-and-reminders.md) | Block-scoped reasoning replay and ephemeral tail reminders | Accepted (amended by ADR 0027, ADR 0028, ADR 0040) | Core |
| [0026](0026-stateful-responses.md) | Stateful Responses mode, encouraged for media-heavy use | Accepted (amended by ADR 0027, ADR 0028, ADR 0031, ADR 0037, ADR 0038) | Core (`autodetect` default since ADR 0031; explicit stateless/stateful) |
| [0027](0027-compaction-stateful-shell-credentials-corrections.md) | Compaction enforcement, stateful Responses, shell, and credential corrections | Accepted (amended by ADR 0028) | Core |
| [0028](0028-compaction-spans-summary-recompaction-and-recovery.md) | Compaction spans, summary re-compaction, recovery, wire mapping, and text tool edges | Accepted (amended by ADR 0035) | Core |
| [0029](0029-monty-tool-error-projection.md) | Monty builtin-exception tool error projection | Accepted | Core |
| [0030](0030-monty-taskgroup-v1-scope.md) | Monty TaskGroup deferred from v1 concurrency surface | Accepted | Core subset (gather/create_task) |
| [0031](0031-autodetect-responses-state.md) | Autodetect Responses state with a per-route detection cache | Accepted (amended by ADR 0037, ADR 0038, ADR 0043) | Core (default `response_state`) |
| [0032](0032-warning-storm-watchdog.md) | Aggregate provider-item drop diagnostics and stop warning storms | Accepted (amended by ADR 0041) | Core diagnostics + GUI timeline |
| [0033](0033-prompt-cache-key.md) | Per-provider `prompt_cache_key` opt-in for cache-aware requests | Accepted | Core (provider setting) |
| [0034](0034-reminder-cadence-and-compact-rows.md) | Compaction reminder cadence and compact timeline rows | Accepted | Core (reminder interval) + GUI timeline |
| [0035](0035-block-id-spelling.md) | Block ids are written `block N` (tolerant `bN` alias) | Accepted | Core ids + model-facing text |
| [0036](0036-segmented-session-log.md) | Segmented session logs with self-contained context checkpoints | Accepted | Core storage + recovery |
| [0037](0037-stateful-unsupported-fallback.md) | Explicit stateful rejection falls back immediately | Accepted | Core Responses state handling |
| [0038](0038-stateful-preflight-probe.md) | Stateful preflight probe for silent `previous_response_id` ignores | Accepted (amended by ADR 0043) | Core Responses state handling |
| [0039](0039-opencode-inference-url-override.md) | OpenCode inference base-URL override for session header and user agent | Accepted | Core wire headers |
| [0040](0040-always-on-reasoning-replay-and-tool-call-extras.md) | Always-on reasoning replay, explicit replay requirement, and tool-call extras | Accepted | Core reasoning replay |
| [0041](0041-turn-header-warning-summary.md) | Warnings summarize on the turn header and top-bar drawer | Accepted (amended 2027-01-01: top-bar Warnings drawer; amended by ADR 0056: skill findings moved to Skills page) | Core GUI timeline + header |
| [0042](0042-session-memory-dict.md) | Session memory dict (`memory.session`) backed by the session log | Accepted (reopens ADR 0011, ADR 0012, ADR 0022) | Core |
| [0044](0044-independent-ci-jobs.md) | Independent CI jobs for lint, tests, and docs | Accepted | CI scheduling |
| [0045](0045-workspace-delta.md) | Current workspace delta is separate from recorded edit history | Accepted | Post-v1 design |
| [0043](0043-model-scoped-response-state-cache.md) | Per-model Responses-state detection cache with positive-resolution expiry | Accepted | Core Responses state handling (finding 09) |
| [0046](0046-traceable-user-corrections.md) | Traceable user corrections, explicit reattachment, and bounded source retrieval | Accepted | Post-v1 (finding 16) |
| [0047](0047-tagged-releases-and-changelog.md) | Tagged releases and harness-only changelog | Accepted | Release process |
| [0048](0048-shell-process-priority.md) | Low-priority `shell.exec` execution (`limits.shell_priority`) | Accepted | Core (`shell.exec` scheduling) |
| [0049](0049-rlm-subagents-and-swarm.md) | RLM subagents, worktrees, structured data passing, and hybrid swarm board | Accepted (amends ADR 0007; amended 2026-12-30, 2026-12-31 — subagent personas dropped) | Post-v1 (implemented: reactive `spawn_rlm`, `get_result`/`cancel`, Swarm Board, per-model concurrency; builtin subagent-task skills deferred to skills milestone) |
| [0050](0050-mvu-gui-and-host-seam.md) | MVU GUI architecture and `HostClient` seam | Accepted | Post-v1 (`harutal-host-proto`, `harutal-host`, `harutal-app`) |
| [0051](0051-local-harutald-daemon.md) | Opt-in local `harutald` daemon over NDJSON JSON-RPC 2.0 | Accepted (supersedes ADR 0009; amended by ADR 0052) | Post-v1 (default off; local Unix socket only) |
| [0052](0052-thin-cli-client.md) | Official thin CLI client (`harutal-cli`) over `HostClient` | Accepted (amends ADR 0051) | Post-v1 (`harutal-cli`, default `InProcessHost`) |
| [0053](0053-gpl-3-0-license-and-ai-contribution-disclosure.md) | GNU GPL v3 license and AI-authorship contribution disclosure | Accepted (amends ADR 0001) | Core (`LICENSE`, `Cargo.toml`, `CONTRIBUTING.md`) |
| [0054](0054-readonly-git-tools-and-fs-read-grep-ergonomics.md) | Read-only `tools.git.*` tools and `fs.read`/`fs.grep` ergonomics | Accepted (amends ADR 0017 and ADR 0028 tool surface) | Post-v1 (`git.status`/`diff`/`log`/`show`, `fs.grep` `paths`/context, `fs.read` `end_line`) |
| [0055](0055-turn-notice-pipeline-and-permission-notices.md) | Universal Turn Notice Pipeline and Permission Mode Notices | Accepted (amends ADR 0025/0027 delivery mechanism and ADR 0049 `session/route` scope) | Core (`notices.rs` tail notice coalescing, `PermissionMode` notices, root `session/route`) |
| [0056](0056-skill-finding-lints-and-skills-page-diagnostics.md) | Skill finding lints, Skills-page diagnostics, and Paradox finding tooltips | Accepted (amends ADR 0013 and ADR 0041) | Post-v1 (`harutal-skills` lints/scanner, Skills page, Warnings drawer) |
| [0057](0057-composer-slash-palette-and-inline-skill-invocation.md) | Composer slash palette and inline skill invocation | Accepted (amends ADR 0013) | Post-v1 (`slash_palette.rs`, composer `/` autocomplete, inline `/skill-name` expansion) |
| [0058](0058-ast-grep-structural-tools.md) | Thin `tools.ast.{search,replace}` structural tools via `ast-grep` | Accepted (amends ADR 0017 and ADR 0054) | Post-v1 (`tools.ast.search`/`replace`, `agent.ast_tools_enabled`, `--ast`/`--no-ast` A/B flags) |
| [0059](0059-context-efficiency-prompt-sdk-dedup.md) | Context efficiency: live `context.source` warning, reset-notice wording, compact SDK/prompt | Accepted (amends ADR 0020, ADR 0024, ADR 0046; stdout dedup/`force` removed after bench) | Core (`context.source` `warning`, non-destructive `<harutal-runtime>` reset notice, compact SDK & prompt) |

**Numbering note:** ADR 0010 was intentionally removed to purge third-party SDK references; numbers are never reused. Its superseded decisions are recorded in ADR 0004, ADR 0019, ADR 0025, and ADR 0026.

Use [TEMPLATE.md](TEMPLATE.md) for new records.
