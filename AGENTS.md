# Harutal agent guide

Harutal is a local-first Rust native desktop coding-agent harness. Models work in code mode: they write Python against a generated host-tool SDK, running in Monty. The only wire protocols are OpenAI-compatible Chat Completions and Responses. License: MITNC-1.1 (MIT + No Capture License; source-available, not OSI open source).

**Status.** V1 is complete (Milestones 1–6 in [roadmap.md](docs/roadmap.md)). Work now follows the post-v1 backlog and the owning ADRs/design specs; the post-v1 `harutal-{skills,mcp,memory,web}` scaffolds remain outside the workspace until their feature has an owning spec.

## Orient first

| If you are changing... | Read first |
|---|---|
| Scope, feature placement, or post-v1 work | [roadmap.md](docs/roadmap.md), [ADR 0017](docs/adr/0017-v1-bootstrap-scope.md) (v1 baseline), [ADR index](docs/adr/README.md) |
| Crate boundaries, event flow, dependency direction | [architecture.md](docs/architecture.md) |
| An existing decision | [ADR index](docs/adr/README.md) and the owning ADR |
| User-visible behavior | [design index](docs/design/README.md) and the owning spec |
| Desktop GUI / `egui` changes | [ui-guidelines.md](docs/design/ui-guidelines.md), [gui.md](docs/design/gui.md), [ADR 0050](docs/adr/0050-mvu-gui-and-host-seam.md) |
| `HostClient` seam / local `harutald` daemon / `harutal-cli` | [host.md](docs/design/host.md), [ADR 0050](docs/adr/0050-mvu-gui-and-host-seam.md), [ADR 0051](docs/adr/0051-local-harutald-daemon.md), [ADR 0052](docs/adr/0052-thin-cli-client.md) |
| Event log, checksums, segments, recovery | [sessions.md](docs/design/sessions.md), [ADR 0036](docs/adr/0036-segmented-session-log.md) |
| Canonical terms | [glossary.md](docs/glossary.md) |
| An unresolved decision | [open-questions.md](docs/open-questions.md); ask the user before guessing |
| Cutting a tagged release | [release.md](docs/release.md), [CHANGELOG.md](CHANGELOG.md), [ADR 0047](docs/adr/0047-tagged-releases-and-changelog.md) |

Deep rules for the event log, config writes, security, compaction, and tests live in [docs/agent-handbook.md](docs/agent-handbook.md).

If no ADR or design spec owns the change, write the decision first, then implement it.

## Invariants

- **Desktop GUI default; opt-in local daemon and thin CLI only.** Default mode is single-process `InProcessHost` (no daemon/sockets). An opt-in local single-user `harutald` daemon (default off) over a Unix domain socket using bounded NDJSON JSON-RPC 2.0 is governed by [ADR 0051](docs/adr/0051-local-harutald-daemon.md), and the official thin local CLI client (`harutal-cli`) over `HostClient` is governed by [ADR 0052](docs/adr/0052-thin-cli-client.md); no internet-facing server or ACP server exists.
- **Code mode only.** The model's only top-level tool is `run_code`, running Python in Monty via the generated host-tool SDK. Every host tool call passes through host policy, approval, and logging.
- **OpenAI-compatible APIs only.** Chat Completions and Responses through Harutal's own wire crate; no Anthropic API or SDK and no provider-hosted tools.
- **The session log is the source of truth and append-only.** Compaction and corrections are new events that shadow earlier ones; sealed segments are immutable, and the active segment carries a self-contained context checkpoint (ADR 0036).
- **Stop always works.** Any active wait or work can be cancelled immediately; cancellation never auto-retries and kills child processes.
- **Settings are schema-driven.** Every user-facing setting has a schema and a GUI control; discovery fills defaults, the user can override every value, and provenance is visible.
- **Secrets stay out of config, logs, events, and rendered output.** Credentials resolve from the OS keychain, a 0600 fallback file, or explicit `env:` references; resolved values are redacted.
- **Warnings are budgeted.** Repetitive diagnostics aggregate, and a per-turn watchdog replaces a warning storm with one summary notice and stops the operation (ADR 0032).
- **Push back on bad ideas.** If a design is counter-productive, inconsistent with earlier decisions, or likely to hurt the product, say so directly and explain why before implementing it; do not bury the concern in soft caveats.

## Rust types

Prefer strong, named, domain types over primitives and free-form strings in event payloads, config, tool arguments, and public APIs. The session log is a wire format read by older and newer builds, so a type that says what it is — and rejects bad values at construction — is worth the newtype. Common cases (see `crates/harutal-core/src/ids.rs` and `crates/harutal-core/src/events/`):

- **Identifiers are newtypes, not `String` or `Uuid`.** Host-generated ids (`TurnId`, `StepId`, `RequestId`, `ApprovalId`, `CompactionId`, `ChainId`) use `newtype_uuid::TypedUuid` (UUIDv7). Provider-issued or configured strings (`CallId`, `ResponseId`, `ProviderId`, `ModelId`, `ToolName`, `ReasoningLevel`, `PromptCacheKey`) use the `non_empty_string_id!` nutype. A new kind of id gets a new newtype.
- **Positions and counts.** `Seq(pub u64)` for the 0-based event sequence, `BlockId(u64)` displayed as `block N`. Counts are `u32` (`count`, `tool_results`, `keys`); sizes and lengths are `u64` (`chars`, `bytes`, token counts); maxima, attempt numbers, and limits that can never be zero are `NonZeroU32` / `NonZeroU64`.
- **Hashes and digests.** `Sha256Digest([u8; 32])` — strict 64 lowercase hex chars, never a `String`.
- **Durations.** `std::time::Duration` serialized as integer milliseconds via `crate::ids::duration_millis` / `DurationMilliSeconds<u64>` — never a bare `u64` named `_ms`.
- **Timestamps.** `jiff::Timestamp` or `MillisTimestamp` (UTC RFC 3339, millisecond precision), not a string or an epoch integer.
- **Enums, not strings or bools, for modes, reasons, and outcomes.** `TurnEndReason`, `ResetReason`, `PruneAction`, `CompactionStatus`, `ViolationReason`, `ReminderTier` are the model. Tagged wire enums use `#[serde(tag = "kind", rename_all = "snake_case")]`; unit-only enums use `#[serde(rename_all = "snake_case")]`.
- **Structured payloads, not loose JSON.** Event `data` is a typed struct with narrow domain types. `serde_json::Value` is the exception, used only where the value is genuinely arbitrary JSON (for example a `memory.session` dict value) — never for tool arguments, config, or named event fields.
- **Deterministic maps and ordered lists.** `BTreeMap` when iteration or serialization order must be stable (`tools: BTreeMap<ToolName, u32>`); `Vec` when order is semantic (`shadowed_seqs`, `ops`). Never `HashMap` in anything serialized or compared.
- **Optional fields.** `Option<T>` with `#[serde(default, skip_serializing_if = "Option::is_none")]` for additive wire fields.
- **Paths, URLs, ranges.** `PathBuf` for filesystem paths, `BaseUrl(Url)` for normalized HTTP(S) base URLs, `BlockRange { from, to }` for a closed id range.
- **Errors are typed.** Enums or records with a stable code and a sanitized message (`ToolError`, `ToolErrorRecord`, `ProviderErrorSummary`) — never a stringly-typed error.

Validate at construction (`nutype` `validate(...)`, `FromStr`, a constructor) so an invalid value cannot reach the log or the wire.

## Workflow

1. **Orient.** Read the owning ADR/spec; name the crate, events, and settings affected. If none owns the change, write the decision first.
2. **Implement.** Put the change in its owning crate and follow the dependency direction in [architecture.md](docs/architecture.md). Use strong domain types, not primitives ([Rust types](#rust-types)). Declare dependency versions once in root `[workspace.dependencies]`; keep `unsafe_code = "deny"` and the workspace lints intact; production `expect`/`unwrap` needs an invariant-backed `#[expect(..., reason = "...")]`, not `#[allow]`. Keep `cargo deny` and `cargo machete` green; new licenses or advisory exceptions need explicit user approval.
3. **Verify.** Run `mise run check` (the full gate: mise-fmt, fmt, typos, clippy, tests, rustdoc, deny, machete). New behavior gets a deterministic test using a fake provider or recorded fixture; live-provider tests stay `#[ignore]`. GUI changes must follow [ui-guidelines.md](docs/design/ui-guidelines.md) and include state-to-view tests, inspected `wgpu` visual snapshots, and a run via `mise run app`.
4. **Record.** Update the owning spec or README; add or supersede an ADR when a decision changes.
5. **Commit.** Commit to `main` and push to `origin`. Keep hooks active; bypass them only on explicit user instruction.

To cut a tagged release, follow [docs/release.md](docs/release.md). The AI agent writes the `CHANGELOG.md` summary of added features and fixes for every release, limited to changes that made it into the Harutal harness; documentation, design specs, research notes, plans, and decisions/ADRs are exempt.
