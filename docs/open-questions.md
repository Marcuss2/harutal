# Open questions

V1 scope is set by [ADR 0017](adr/0017-v1-bootstrap-scope.md). The v1 design docs currently use the recommended values below; confirm or correct them. Post-v1 questions are tracked in their ADRs and research notes and do not block v1.

| # | Question | Recommended for v1 | Why it matters |
|---|---|---|---|
| V1-1 | Platform target for v1: Linux-only, built from source? | **Linux desktop (X11/Wayland), built from source; no installers or macOS/Windows** | Matches the current machine, keeps the first release buildable, and avoids cross-platform sandbox/packaging work. |
| V1-2 | Should shell commands run under an OS sandbox in v1? | **Deferred: approval-gated `shell.exec` with approval/path policy and Monty's language sandbox only** | OS sandboxing adds platform/toolchain friction before the coding loop works; explicit approvals remain the v1 boundary. |
| V1-3 | Protocol behavior: both Chat Completions and Responses, explicit selection, no auto fallback? | **Both via `rig-core`; default `responses`; user switches protocol on error; no auto fallback** | Keeps both required APIs without mapping/fallback complexity; errors name the unsupported protocol. |
| V1-4 | Retry policy and error UX? | **Default 3 retries (2 s exponential base + jitter, honor `Retry-After`), before output only; no Resume button; user resends after failure** | Bounded waits with Stop; avoids building inline attempt history/Resume in v1. |
| V1-5 | Non-text media in v1? | **Deferred: text-only sessions and tools; no images/audio/video attachments or FFmpeg** | Media pipelines are independent and not required for agentic coding. |
| V1-6 | Compaction defaults and policy? | **Agent-driven block-range `context.compact` + complete-summary fallback; reminders and stats use an aggregate block index and range detail; reminder at 0.70 of effective input, complete at 0.90; output limit 8192, safety margin 2048, max summary 4096 tokens; no hard-push enforcement** | Gives the model control while guaranteeing a deterministic fallback for small and large windows. |
| V1-7 | Agent/config shape: one default agent, one `config.toml`, `AGENTS.md` chain only? | **Yes; no named agents, skills, plugins, MCP, trust ledger, or project config files in v1** | Minimizes config and UI surface while keeping project instructions. |
| V1-8 | Project instructions trust: load workspace `AGENTS.md` automatically on open? | **Yes, as project instructions with a visible notice; no separate trust gate in v1** | Simple and expected for a coding harness; plugins/MCP/hooks that need trust are deferral. |

## Deferred questions

Post-v1 open points remain in [research notes](research/README.md) and ADRs, including: OAuth client registration (CIMD vs pre-registration vs deprecated DCR fallback), MCP Tasks/Server Cards scope, sandbox backends and cross-platform minimums, memory scope/write policies, skill authoring/browser policies, and RLM/teams budgets.
