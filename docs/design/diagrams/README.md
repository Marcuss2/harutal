# Harutal v1 architecture & core design diagrams

PlantUML source files (`.puml`) and pre-rendered `.svg` diagrams covering the **v1** crate layout, `harutal-core` type system, persistence/projection pipeline, runtime sequence, and state machines (with cross-crate trait seams ready for Milestones 1–6 and post-v1 extensions).

| Diagram | Kind | Scope / Milestones | Source | Rendered SVG |
|---|---|---|---|---|
| **Workspace & Module Architecture** | Component / Package | All 7 v1 crates, internal modules, strictly acyclic deps, OS/network boundaries, M1–M6 map, post-v1 boundary | [v1-workspace-modules.puml](v1-workspace-modules.puml) | [v1-workspace-modules.svg](v1-workspace-modules.svg) |
| **`harutal-core` Types & Events** | Class | Idiomatic validated IDs (`Sha256Digest` via `sha2 + const-hex`, 0-based `u64` `Seq`/`BlockId`, `newtype-uuid` UUIDv7 host IDs, `nutype` non-empty IDs, `BaseUrl`, `secrecy::SecretString`), `LogRecord` (`#[serde(tag = "kind")]`) + `jiff::Timestamp`, narrow `UserContentPart`/`AssistantPart`/`ProgramValue`, `ProviderItem`/`OriginIdentity`, full append-only `SessionEvent` union (`u64` tokens, `ToolCallPayload`, `ToolResultPayload`, `ProgramOutcome`), and `thiserror` domain error enums (`CompactionError`, `ImageError`, `ToolError`, `SessionDiagnostic`) (M1) | [core-types-and-events.puml](core-types-and-events.puml) | [core-types-and-events.svg](core-types-and-events.svg) |
| **`harutal-core` Contracts & Traits** | Class | `ToolDescriptor` (`ParamSpec`/`ValueType` IR), typed `RunCodeArgs`/`HostToolCall`/`HostToolOutput`, `SessionGrantKey`, `WireToolMode`, `RequestProtocol`, `u64`/`NonZeroU64` token budgets & `max_summary_chars`, `nutype` `Ratio`, `ImageDropCutoff`, and cross-crate trait seams including `BlobReader` & `ToolExecutor` (M1–M5) | [core-traits-and-contracts.puml](core-traits-and-contracts.puml) | [core-traits-and-contracts.svg](core-traits-and-contracts.svg) |
| **Store, Projection & Wire Mapping** | Class | `events.jsonl` + `SessionDir::blob_path` / `BlobStore`, idempotent writer crash recovery, deterministic projection + chronological summary supersession + exact `last_input_tokens: Option<u64>`, native wire mapping (M1, M2, M4) | [store-projection-and-compaction.puml](store-projection-and-compaction.puml) | [store-projection-and-compaction.svg](store-projection-and-compaction.svg) |
| **Turn, Step, Code Mode & Stop** | Sequence | End-to-end streaming, atomic step commit, Monty async bindings, approval clock pause, `context.compact` + `AGENTS.md` head refresh, Stop settlement (M2–M5) | [turn-step-and-stop-sequence.puml](turn-step-and-stop-sequence.puml) | [turn-step-and-stop-sequence.svg](turn-step-and-stop-sequence.svg) |
| **Session, Turn & Stateful Chain** | State Machine | Session open/recovery/idle/turn/manual-Full states, Stop from every active state, orthogonal stateful Responses chain lifecycle (M1–M5) | [session-and-turn-state-machine.puml](session-and-turn-state-machine.puml) | [session-and-turn-state-machine.svg](session-and-turn-state-machine.svg) |
| **SelfCompact Decision Graph** | Activity | Tier thresholds (`0.40`/`0.50`/`0.60`/`0.80`), Option A enforcement, model range compaction, and host complete compaction (M4) | [selfcompact-decision-graph.puml](../selfcompact-decision-graph.puml) | [selfcompact-decision-graph.svg](../selfcompact-decision-graph.svg) |

## Re-rendering

```bash
plantuml -tsvg docs/design/diagrams/*.puml docs/design/selfcompact-decision-graph.puml
```
