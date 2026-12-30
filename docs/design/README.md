# Design specifications

Concrete behavior and schemas. If a behavior is not specified here (or in an accepted ADR), it is not ready to implement. [ADR 0017](../adr/0017-v1-bootstrap-scope.md) records the completed v1 baseline; files marked **Post-v1** are target designs for post-v1 work.

## V1 specifications

| Spec | Covers |
|---|---|
| [sessions.md](sessions.md) | Event envelope, v1 event types, append-only log, image blobs, block/completed and block footers, re-compactable summaries/tags, response chain events and chain-tip rules, runtime reset events, projections, stateless tail reminders / stateful transition-only reminders, compaction spans/head absorption, audit-only violations, Stop/crash recovery, transaction commit |
| [tools.md](tools.md) | Tool descriptors, generated keyword-argument SDK, code-mode runtime, limits, v1 policy/approvals (exact-call session grants, profile-less `/bin/bash --noprofile --norc -c`), built-in tools including footers/summaries, `context.recall`, `drop_images_before` `"active"`, fs ignore rules, and binary/NOT_TEXT rejection |
| [llm.md](llm.md) | Canonical LLM types, own Chat Completions/Responses wire crate, stateless vs stateful Responses chains (chain tip only on completed accepted responses; transition-only reminders), streaming, block-scoped reasoning replay, image parts, host content wire mapping (`<compacted-summary>`, `<harutal-runtime>` suffixes, `parallel_tool_calls: false`), 1M baseline discovery, retries |
| [skills-and-config.md](skills-and-config.md) | XDG layout, v1 config schema (compaction ratios, `response_state`, 1M context baseline), provenance, credential fallback (latest-write-wins, stale-store cleanup, 0600-at-open), image limits, `AGENTS.md` instructions (skills are post-v1) |
| [agent-runtime.md](agent-runtime.md) | Default agent loop, Stop/cancellation and crash settlement, runtime reset notices, block-aware SelfCompact (footers after truncation, summary tags/re-compaction, head absorption, rubric, recall, soft/hard/enforcement tiers without output withholding, 1M ratios, `drop_images_before` `"active"`/removed block ids, `NOOP_COMPACTION`), complete compaction fallback and idle Full, image token accounting |
| [gui.md](gui.md) | Minimal egui layout, timeline, composer with image attachments/Stop, approvals (exact-call session-grant explanation), settings (including `response_state` and compaction tiers), states |
| [ui-guidelines.md](ui-guidelines.md) | Anti-slop UI rules, native OS theming, 4K/HiDPI scaling, Paradox hover tooltips, `egui` performance/stability pitfalls, and mandatory `wgpu` visual verification |
| [security.md](security.md) | V1 trust model, permission modes, path policy, image attachment safety, credential fallback and stale-store cleanup, autodetect-default stateful Responses retention/chain-tip caveat and preflight probe, profile-less shell approvals with exact-call session grants, redaction |

## Post-v1 specifications (not in v1)

| Spec | Covers |
|---|---|
| [plugins.md](plugins.md) | Agent Plugins 1.1 packages, `.agents/plugins`, hooks, approvals, sandbox and audit |
| [mcp.md](mcp.md) | MCP transports, lifecycle, tool projection, security, OAuth (deferred) |
| [memory.md](memory.md) | Built-in memory tools: storage, scopes, native code-mode tool surface, injection, compaction, security |
| [workspace-delta.md](workspace-delta.md) | Post-v1 read-only workspace delta vs historical actions: references, baselines, capture limits/retention, attribution, non-Git and missing-baseline behavior |
| [host.md](host.md) | Post-v1 `HostClient` seam (`harutal-host-proto`/`harutal-host`), bounded NDJSON JSON-RPC 2.0, chunked blobs, paginated snapshots, multi-client CAS, opt-in local `harutald` daemon, and 4-wave MVU migration plan |

## Test instructions, diagrams, and glossary

| Document | Covers |
|---|---|
| [diagrams/README.md](diagrams/README.md) | PlantUML (`.puml` + `.svg`) v1 module, `harutal-core` class, store/projection, sequence, and state-machine diagrams |
| [compaction-behavioral-tests.md](compaction-behavioral-tests.md) | Behavioral mock-LLM-server scenarios and event-log assertions required for ADR 0028 compaction, recovery, wire-mapping, and text-tool fixes |
| [workspace-delta-test-matrix.md](workspace-delta-test-matrix.md) | Deterministic fixture, reference/edge-case matrix, and non-mutation/UI assertions for ADR 0045 workspace delta |
| [glossary.md](../glossary.md) | Canonical definitions for session, block/summary, compaction, code-mode, LLM wire, and post-v1 terms |
