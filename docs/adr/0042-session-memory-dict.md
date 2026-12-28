# ADR-0042: Session memory dict (`memory.session`)

- **Status:** Accepted
- **Date:** 2026-12-28
- **Deciders:** Harutal maintainers
- **Reopens:** [ADR 0011](0011-builtin-memory-server.md), [ADR 0012](0012-memory-storage-engine.md), [ADR 0022](0022-native-memory-tools.md)
- **Related:** [design/memory.md](../design/memory.md), [design/sessions.md](../design/sessions.md), [design/agent-runtime.md](../design/agent-runtime.md), [ADR 0036](0036-segmented-session-log.md), [ADR 0034](0034-reminder-cadence-and-compact-rows.md)

## Context

Monty worker state is never restored from the session log: whenever a worker is discarded or the app restarts, the host appends `runtime/reset` and every variable, function, and import is gone (ADR 0020). Files persist, but they live in the workspace and carry path, permission, and repository-pollution costs. There is no session-scoped place to keep structured working state across steps, resets, and restarts.

The memory feature designed in ADR 0011/0012/0022 (Turso store, `tools.memory.*` tools, project/shared scopes, pinned injection) was decided before code mode existed in practice and is **reopened** by this ADR. The first memory surface Harutal needs is a session-scoped dictionary the model uses directly from code mode.

The session memory dict is its own feature. It is a core capability, always present, and not gated by a memory mode setting.

## Decision

Add a session-scoped, JSON-valued dictionary exposed to every program as the global `memory.session`, whose changes are recorded in the append-only session log and restored on every worker start.

### Surface

- **Worker global `memory.session`.** Injected as a program input (the same mechanism that injects the `tools` module), never a host tool binding: reads and writes are synchronous and consume no host-tool calls. `memory` is a module object; `session` is an attribute holding a plain Python `dict`.
- **A plain `dict`, not a custom class.** Monty has no inheritance and no `__len__` dispatch on instances, so a wrapper class would break `len()`, `bool()`, `{**d}`, `f(**d)`, `json.dumps`, and `isinstance(x, dict)`. The value is a real dict and behaves like one.
- **Top level is always a dict.** Assigning a non-dict to `memory.session` (or replacing the `memory` global) is rejected: the program's memory change is discarded and the model receives a typed error. Assigning a *new dict* to `memory.session` is allowed and is treated as a whole-state replacement. `del` statements are not implemented in Monty, so removal is `memory.session.pop(key)` / `memory.session.clear()`.
- **JSON data model only.** Allowed values: `None`, `bool`, `int`, `float`, `str`, `list`, `dict` with `str` keys. Rejected with a typed error: `NaN`/`Infinity`, cyclic references, non-string keys, sets, bytes, tuples (or tuples converted to lists — see Consequences), values deeper than `max_depth`, and any value over the byte caps.
- **Order.** Top-level key order is the model's insertion order and is replayed exactly. Nested object key order is normalized (canonical JSON sorts object keys). Aliasing between values is not preserved across a restore.

### Capture and commit

- **Writes are visible in the program immediately** because the dict is a live in-worker object.
- **The host diffs the final state against the authoritative state at `program/end`** and appends one `memory/session.commit` event with ordered `ops`, in the same atomic write batch as `program/end`.
- **The diff is order-aware.** If surviving keys keep their relative order, emit minimal ops. If a key moved (deleted and re-inserted), emit `delete` then `set` for the affected keys in new iteration order. Otherwise emit a full delete-and-set rewrite in new order. A value-only diff cannot reproduce `del d["a"]; d["a"] = 2` moving `a` to the end.
- **All-or-nothing per program.** Any failure — Python error, timeout, abort, output limit, worker exit, Stop — discards the program's memory writes (and any deferred compaction) and tells the model that the memory writes were reverted because the program failed. Only a program that ends with `Ok` commits.
- **Re-injection at program start.** Before each program runs, the host syncs `memory.session` in place from the authoritative state (mutating the existing dict object, not rebinding it) so aliases held in earlier globals stay valid and a failed program's dirty state is replaced.
- **Cap violation is an error.** A final state over a cap rejects the whole commit (never clamps); the model gets a typed error naming the key, the cap, and that its memory writes were discarded.

### Compaction, resets, and RLM

- **Compaction never touches memory.** Memory is outside the compacted span, is never shadowed by a `compaction/summary` span's `shadowed_seqs`, and a committed compaction has no effect on the dict or on memory reminder state.
- **A committed compaction does not reset memory reminder state.**
- **`runtime/reset` notice** changes to: variables, functions, and imports from earlier programs are gone while files and session history remain, **and `memory.session` is restored from the session log (N keys, M bytes)**.
- **RLM children are separate sessions** with their own logs, linked to the parent session and spawn point by a session-log addition to be specified with RLM. There is **no automatic inheritance** of `memory.session`; the parent may pass a JSON deep copy programmatically at spawn. The parent's dict is unaffected by the child.

### Events

Payloads follow the existing event conventions: host ids are `TypedUuid` newtypes (`StepId`), provider ids are non-empty string newtypes (`CallId`), positions are `Seq`, counts and sizes are `u64`, deterministic maps are `BTreeMap`, tagged enums use `#[serde(tag = "kind", rename_all = "snake_case")]`, and `serde_json::Value` is used for the dict value — the one place an untyped JSON value is the right type.

```rust
/// The payload of a `memory/session.commit` event (`memory/session.commit`).
pub struct MemorySessionCommit {
    /// The outer `run_code` call whose program produced the change.
    pub call_id: CallId,
    /// The step that owns the program.
    pub step_id: StepId,
    /// Ordered ops that transform the previous state into the new state.
    pub ops: Vec<MemoryOp>,
    /// Post-commit key count.
    pub keys: u32,
    /// Post-commit serialized byte size.
    pub bytes: u64,
}

/// One ordered change to `memory.session`; order is semantic, so `Vec`, not a map.
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum MemoryOp {
    /// Insert or replace a key in place.
    Set { key: MemoryKey, value: serde_json::Value },
    /// Remove a key.
    Delete { key: MemoryKey },
}

/// A non-empty `memory.session` key (`non_empty_string_id!`, bounded by `max_key_chars`).
pub struct MemoryKey(String);

/// The payload of a `memory/session.snapshot` event.
pub struct MemorySessionSnapshot {
    /// Ordered key/value pairs (a JSON object would sort its keys).
    pub entries: Vec<MemoryEntry>,
    /// The `seq` of the commit that last set each key.
    pub updated: BTreeMap<MemoryKey, Seq>,
    /// Key count.
    pub keys: u32,
    /// Serialized byte size.
    pub bytes: u64,
}

/// One ordered key/value pair inside a snapshot.
pub struct MemoryEntry {
    pub key: MemoryKey,
    pub value: serde_json::Value,
}

/// The payload of a `memory/session.rejected` event.
pub struct MemorySessionRejected {
    pub call_id: CallId,
    pub reason: MemoryRejectReason,
}

/// Why a program's memory change was discarded.
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum MemoryRejectReason {
    /// `memory.session` was not a dict (or `memory` was replaced).
    NotADict,
    /// A value was outside the JSON data model.
    InvalidValue { key: MemoryKey, error: MemoryValueError },
    /// A cap was exceeded.
    LimitExceeded { limit: MemoryLimit, key: Option<MemoryKey>, actual: u64, max: u64 },
}

/// Which cap was exceeded.
#[serde(rename_all = "snake_case")]
pub enum MemoryLimit {
    ValueBytes,
    TotalBytes,
    Depth,
    Keys,
    KeyChars,
}

/// Why a value was rejected.
#[serde(rename_all = "snake_case")]
pub enum MemoryValueError {
    Cycle,
    NonFiniteNumber,
    NonStringKey,
    UnsupportedType,
    TooDeep,
}

/// The payload of a `memory/reminder` event (log-only audit, never projected historically).
pub struct MemoryReminder {
    pub level: MemoryReminderLevel,
    pub bytes: u64,
    pub max_bytes: NonZeroU64,
    pub keys: u32,
    pub max_keys: NonZeroU32,
    /// Up to N largest keys, names only.
    pub largest: Vec<MemoryKey>,
    /// Up to N oldest keys by last `updated` seq, names only.
    pub oldest: Vec<MemoryKey>,
    pub input_tokens: u64,
    pub message: String,
}

/// The memory reminder level, raised like a compaction tier.
#[serde(rename_all = "snake_case")]
pub enum MemoryReminderLevel {
    Soft,
    Hard,
}
```

- `memory/session.commit` — one per program that changed memory, appended in the same atomic batch as `program/end`.
- `memory/session.snapshot` — emitted when the commit chain grows past a threshold so restore and the checkpoint stay bounded.
- `memory/session.rejected` — audit record for a rejected commit.
- `memory/reminder` — log-only audit; cadence per ADR 0034.
- `context/checkpoint` (ADR 0036) gains `memory: MemorySessionSnapshot` so a session opened from the active segment alone can restore the dict.

```json
{
  "kind": "event",
  "seq": 412,
  "ts": "2026-12-28T10:00:03.120Z",
  "type": "memory/session.commit",
  "data": {
    "call_id": "call_01H8Z…",
    "step_id": "0190f3a0-7c1e-7b2a-9d55-2f7a5f0b6c11",
    "ops": [
      { "kind": "delete", "key": "scratch" },
      { "kind": "set", "key": "plan", "value": { "steps": ["read", "edit"] } },
      { "kind": "set", "key": "notes", "value": "tests pass on main" }
    ],
    "keys": 2,
    "bytes": 148
  },
  "checksum": "…"
}
```

### Limits, reminder, and config

```toml
[session_memory]
max_value_bytes = 16384
max_total_bytes = 65536
max_depth = 8
max_keys = 256
max_key_chars = 128
reminder_soft_ratio = 0.60
reminder_hard_ratio = 0.85
```

- All fields are schema-defined, GUI-editable, provenance-tagged, validated (`0 < reminder_soft_ratio < reminder_hard_ratio <= 1`).
- **Size reminder.** When total bytes or key count crosses the soft/hard ratio of the cap, a `memory/reminder` is delivered telling the model to delete low-value entries, with capped lists of the largest and oldest keys (names only, no values). Cadence follows ADR 0034: first delivery immediate, on level rise, or when exact provider `input_tokens` has grown by `compaction.reminder_interval_tokens` (default 50,000) since the last delivered memory reminder; stateful Responses stays transition-only. It keeps its own `ReminderState`, is not a compaction tier, and is not a `diagnostic/warning` so it never trips the warning-storm watchdog.
- **Harness prompt.** The system prompt documents `memory.session`: a JSON dict persisted in the session log and restored in every program and after restarts; free to read and write inside a program; committed when the program ends; discarded if the program fails; use `.pop()`/`.clear()` because Monty has no `del`. Not free, but cheap: the dict is not injected into the context, only values the model pulls into a program's output cost tokens.

### Reopened memory ADRs

ADR 0011 (scopes, tools, injection), ADR 0012 (Turso storage engine), and ADR 0022 (`tools.memory.*` native namespace) are reopened. The Turso store, project/shared scopes, pinned injection, and the `harutal-memory` scaffold are not part of this decision and remain deferred pending a new decision.

## Consequences

- The model has durable, structured, session-scoped state that survives worker resets and app restarts without touching the workspace.
- Memory is reconstructible from the session log and from a session export; it dies with the session.
- Per-write history inside one program collapses to the net change; the log records one ordered diff per program, not every intermediate assignment.
- Validation is deferred to program end: a bad value discards the program's whole memory change with a precise error.
- Top-level order is exact; nested object order and aliasing are not.
- `del` is unavailable in Monty, so the model must use `pop`/`clear`.
- The reopened memory ADRs leave the durable/project/shared memory design open.

## Alternatives considered

| Alternative | Why not chosen |
|---|---|
| Custom class wrapping a dict ("white lie") | Monty has no `__len__` dispatch on instances, so `len()` fails; `{**d}`, `f(**d)`, `json.dumps`, and `isinstance(x, dict)` also fail; nested values stay plain dicts anyway. |
| Per-write host calls (write-through proxy) | Every assignment becomes a host round-trip and a policy/approval decision; nested mutation is still invisible; burns the 2048 host-call budget. |
| Per-write journaling in the worker | Requires overriding every dict mutator, which requires dict subclassing, which Monty does not have. |
| Persist the whole Monty heap | Code plus state; Monty persistence is not guaranteed and the runtime invariant is that worker state is never restored from the log. |
| Value-only diff (no order) | Cannot reproduce delete-and-reinsert order; top-level insertion order would drift after a restore. |
| Session scratch directory on disk | Needs a path carve-out in workspace confinement and gives no structured audit or provenance. |
| Keep ADR 0011/0012/0022 as decided | Decided before code mode existed in practice; the tool-based surface and Turso engine are heavier than the first memory surface Harutal needs. |

## References

- [ADR 0011](0011-builtin-memory-server.md), [ADR 0012](0012-memory-storage-engine.md), [ADR 0022](0022-native-memory-tools.md)
- [ADR 0020](0020-code-mode-runtime-refinements.md), [ADR 0034](0034-reminder-cadence-and-compact-rows.md), [ADR 0036](0036-segmented-session-log.md)
- [design/memory.md](../design/memory.md), [design/sessions.md](../design/sessions.md), [design/agent-runtime.md](../design/agent-runtime.md)
- Monty 1.7.0 `types/dict.rs` (insertion order), `types/instance.rs` (`py_len` returns `None`), `parse.rs` (`Stmt::Delete` not implemented), `bytecode/vm/collections.rs` (`dict_merge` requires a dict) — inspected 2026-12-28.
