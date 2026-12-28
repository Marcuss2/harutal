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
- **JSON data model only.** Allowed values: `None`, `bool`, `int`, `float`, `str`, `list`, `dict` whose keys are `str`. Rejected with a typed error: `NaN`/`Infinity`, cyclic references, non-string keys in nested dicts, `set`, `bytes`, and **tuples** (a tuple has no JSON identity and would silently become a list after a restore, so it is `UnsupportedType`; the model writes `list(...)`), values deeper than `max_depth`, and any value over the byte caps.
- **Key rules.** A top-level key must be a non-empty `str` of at most `max_key_chars` characters. `max_key_chars` is a live user setting, so it is enforced at commit validation, never as an invariant of the key type: lowering the setting must not make an older log undeserializable. Empty and non-string top-level keys are `InvalidKey`, not `InvalidValue`.
- **Order.** Top-level key order is the model's insertion order and is replayed exactly. Nested object key order is normalized (canonical JSON sorts object keys). Aliasing between values is not preserved across a restore.

### Capture and commit

- **Writes are visible in the program immediately** because the dict is a live in-worker object.
- **Commit pipeline (at `program/end`, host side):**
  1. Read the worker's final `memory.session` and check the top-level type (`NotADict` when it is not a dict or `memory` was replaced).
  2. Validate keys and values against the JSON data model (`InvalidKey`, `InvalidValue`).
  3. Run the host redaction choke point over the whole final state — keys and values — with the same `SecretRedactor` pass that scrubs every other appended event (`crates/harutal-agent/src/redact.rs`). Redaction is in place, never a rejection: the harness redacts tool output, recall text, and diagnostics rather than refusing them, and a commit loop over a secret is worse than a redacted value.
  4. Recompute sizes on the **redacted** state and validate the caps (`LimitExceeded`), so the recorded `bytes` always matches what is in the log.
  5. Diff the redacted state against the authoritative state and append one `memory/session.commit` event with ordered `ops`.
- **Redaction side effects.** A redacted key name changes state identity: if redaction makes two keys collide, the later key in iteration order wins. When redaction changed anything, the outer `run_code` result text names the affected keys (redacted labels only) so the model knows the value it stored is now `[REDACTED]`. The redaction pass covers `MemoryOp` keys and values, `MemoryEntry`, `MemoryKeyStamp` map keys, `MemoryManifest`/`MemoryKeyRow` names, `MemoryReminder` key lists, `MemorySessionRejected` labels, and the `runtime/reset` key list.
- **Exact byte sizes.**
  - `value_bytes(v) = utf8_len(canonical_json(v))`, where canonical JSON is compact (no insignificant whitespace), object keys sorted by UTF-8 byte order at every nesting level, strings escaped by the compact JSON escaper, numbers in shortest round-trip form.
  - `key_bytes(k) = utf8_len(k)`.
  - `total_bytes = Σ_k (key_bytes(k) + value_bytes(v_k))` — no separators, braces, or quotes counted.
  - `max_value_bytes` compares against `value_bytes(v)`; `max_total_bytes` against `total_bytes`; `bytes` in events is `total_bytes` of the committed state.
- **The diff is order-aware.** If surviving keys keep their relative order, emit minimal ops. If a key moved (deleted and re-inserted), emit `delete` then `set` for the affected keys in new iteration order. Otherwise emit a full delete-and-set rewrite in new order. A value-only diff cannot reproduce `del d["a"]; d["a"] = 2` moving `a` to the end.
- **Batch placement.** For each outer `run_code` call the atomic batch is: `program/end`, then `memory/session.commit` or `memory/session.rejected` (at most one, only when the program changed memory or was rejected), then any deferred `compaction/*` events queued by that program, then the outer `tool/result`. `memory/session.commit` is therefore appended **after** `program/end` and **before** the outer `tool/result`, and a `context.compact` deferred to program end commits **after** the memory commit.
- **All-or-nothing per program.** A program that ends in a Python error, timeout, abort, output limit, worker exit, or Stop discards its memory writes (and any deferred compaction) and tells the model that the memory writes were reverted because the program failed. Only a program that ends `Ok` reaches the commit pipeline.
- **A rejected memory commit does not fail the program.** When the program ended `Ok` — after side-effecting host tools such as `fs.edit` or `shell.exec` already succeeded — and only the memory commit is rejected, `program/end` stays `Ok` and the outer `tool/result` stays `Ok(RunCode { text })`: the program's effects and return value are real and must not be misreported as a Python failure. The rejection is delivered as a `<harutal-memory>…</harutal-memory>` notice appended to that result's text naming the reason, that the memory change was discarded, and that the previous state is unchanged; the structured reason is recorded in `memory/session.rejected`.
- **Deferred compaction survives a memory rejection.** The two features are independent: a `context.compact` queued by the same program still commits when the memory commit is rejected. A valid compaction must commit (ADR 0027 enforcement) and must not be lost to an unrelated memory validation failure. The notice names both outcomes when both occurred.
- **Re-injection at program start.** Before each program runs, the host syncs `memory.session` from the authoritative state by mutating the existing dict object in place (not rebinding it), so aliases held in earlier globals stay valid and a failed program's dirty state is replaced. When the previous program rebound `memory = 42` or `memory.session = 42` (the `NotADict` case), in-place mutation is impossible: the host restores the `memory` module binding and rebinds `memory.session` to a fresh dict populated from the authoritative state. A global alias taken from the previous dict object is then stale and does not see later commits; that only happens after a rejected rebinding.
- **Cap violation is an error.** A final state over a cap rejects the whole commit (never clamps); the model gets the rejection notice naming the key, the cap, and that its memory writes were discarded.

### Compaction, resets, and RLM

- **Compaction never touches memory.** Memory is outside the compacted span and is never added to a `compaction/summary` span's `shadowed_seqs`. Compaction projection skips `memory/session.*` and `memory/reminder` events even when their `seq` falls inside a compacted block's `[first_seq..=last_seq]` range, and `context.recall` does not reproduce them as block text.
- **Memory visibility for compaction.** `context.stats` and `compaction/reminder` each carry a capped, value-free `MemoryManifest` (key names, exact bytes, `updated_block`), so the model can prune stale keys or name surviving ones in a summary even when total memory stays below the reminder thresholds. `MemoryManifest` is `None` when `memory.session` is empty.
- **Staleness is tracked by block.** Each key's stamp records both the commit `Seq` (internal) and the `BlockId` of the step that set it, because models address `block N`. `memory/session.commit` is appended before that step's `block/completed`, so the block id is computed at commit time as the next sequential id (the count of `block/completed` events so far) — a forward reference that is exact because every step with a committed outer `tool/call` produces a block. `None` covers a host-initiated change outside a step (for example a future GUI clear or import).
- **A committed compaction does not reset memory reminder state.**
- **`runtime/reset` notice** changes to: variables, functions, and imports from earlier programs are gone while files and session history remain, **and `memory.session` was restored from the session log (N keys, M bytes): key, key, … (+K more)**, with the key list capped at 12 names so the model does not need an extra program just to list its keys. The key names are redacted like every other rendered field.
- **RLM children are separate sessions** with their own logs, linked to the parent session and spawn point by a session-log addition to be specified with RLM. There is **no automatic inheritance** of `memory.session`; the parent may pass a JSON deep copy programmatically at spawn. The parent's dict is unaffected by the child.

### Events

Payloads follow the existing event conventions: host ids are `TypedUuid` newtypes (`StepId`), provider ids are non-empty string newtypes (`CallId`), positions are `Seq`, counts are `u32`, sizes are `u64`, deterministic maps are `BTreeMap`, tagged enums use `#[serde(tag = "kind", rename_all = "snake_case")]`, additive fields use `#[serde(default, skip_serializing_if = "Option::is_none")]`, and `serde_json::Value` is used for the dict value — the one place an untyped JSON value is the right type.

```rust
/// The payload of a `memory/session.commit` event.
pub struct MemorySessionCommit {
    /// The outer `run_code` call whose program produced the change.
    pub call_id: CallId,
    /// The step that owns the program.
    pub step_id: StepId,
    /// Ordered ops that transform the previous state into the new state.
    pub ops: Vec<MemoryOp>,
    /// Key count after the commit.
    pub keys: u32,
    /// Exact serialized byte size after the commit.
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

/// A non-empty `memory.session` key.
///
/// Validates non-empty UTF-8 only. `max_key_chars` is a live setting and is checked at
/// commit validation, never at type construction, so lowering the setting cannot make an
/// older log undeserializable.
pub struct MemoryKey(String);

/// When a key was last set.
pub struct MemoryKeyStamp {
    /// The `seq` of the commit that last set the key.
    pub seq: Seq,
    /// The block whose program last set the key, when one was in progress.
    pub block: Option<BlockId>,
}

/// The payload of a `memory/session.snapshot` event.
pub struct MemorySessionSnapshot {
    /// Ordered key/value pairs (a JSON object would sort its keys).
    pub entries: Vec<MemoryEntry>,
    /// Per-key last-write stamps.
    pub updated: BTreeMap<MemoryKey, MemoryKeyStamp>,
    /// Key count.
    pub keys: u32,
    /// Exact serialized byte size.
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
    /// `memory.session` was not a dict, or the `memory` global was replaced.
    NotADict,
    /// A top-level key was not a valid key.
    InvalidKey { label: Option<String>, error: MemoryKeyError },
    /// A value was outside the JSON data model.
    InvalidValue { key: MemoryKey, error: MemoryValueError },
    /// A cap was exceeded.
    LimitExceeded { limit: MemoryLimit, key: Option<MemoryKey>, actual: u64, max: u64 },
}

/// Why a top-level key was rejected.
#[serde(rename_all = "snake_case")]
pub enum MemoryKeyError {
    /// The top-level key was not a `str`.
    NotAString,
    /// The key was the empty string.
    Empty,
    /// The key was longer than `max_key_chars`.
    TooLong,
}

/// Why a value was rejected.
#[serde(rename_all = "snake_case")]
pub enum MemoryValueError {
    /// A cyclic reference.
    Cycle,
    /// `NaN` or an infinity.
    NonFiniteNumber,
    /// A nested dict key was not a `str`.
    NonStringKey,
    /// A Python type with no JSON identity (set, bytes, tuple, ...).
    UnsupportedType,
}

/// Which cap was exceeded.
#[serde(rename_all = "snake_case")]
pub enum MemoryLimit {
    ValueBytes,
    TotalBytes,
    Depth,
    Keys,
}

/// A capped, value-free manifest of `memory.session` keys.
pub struct MemoryManifest {
    /// Total keys.
    pub keys: u32,
    /// Exact serialized byte size.
    pub bytes: u64,
    /// Capped key rows, oldest-updated first.
    pub rows: Vec<MemoryKeyRow>,
    /// Whether `rows` omits keys.
    pub truncated: bool,
}

/// One key row; never the value.
pub struct MemoryKeyRow {
    pub key: MemoryKey,
    /// Exact serialized byte size of the value.
    pub bytes: u64,
    /// The block whose program last set the key.
    pub updated_block: Option<BlockId>,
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
    /// Up to N oldest keys by last update, names only.
    pub oldest: Vec<MemoryKey>,
    /// Exact provider-reported input tokens at delivery; `None` before the first usage report
    /// or after a settings change until the next response.
    pub input_tokens: Option<u64>,
    pub message: String,
}

/// The memory reminder level, raised like a compaction tier.
#[serde(rename_all = "snake_case")]
pub enum MemoryReminderLevel {
    Soft,
    Hard,
}
```

- `memory/session.commit` — one per program that changed memory, appended after `program/end`.
- `memory/session.snapshot` — emitted when **64 commits** or **256 KiB of cumulative committed op bytes** have accumulated since the last snapshot, whichever comes first; it also bounds what a `context/checkpoint` has to carry.
- `memory/session.rejected` — audit record for a rejected commit (`label` is a redacted, length-bounded preview of an invalid key, `None` when the key was not a string).
- `memory/reminder` — log-only audit; cadence per ADR 0034.
- `context/checkpoint` (ADR 0036) gains `memory: Option<MemorySessionSnapshot>` with `#[serde(default, skip_serializing_if = "Option::is_none")]`, so existing format-2 checkpoints deserialize unchanged, and a session opened from the active segment alone can restore the dict.
- `ContextStats` gains `memory: Option<MemoryManifest>` and `compaction/reminder` gains `memory: Option<MemoryManifest>`, both `#[serde(default, skip_serializing_if = "Option::is_none")]` and both `None` when the dict is empty. Manifest rows are capped at 20 keys, oldest-updated first.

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

```json
{
  "kind": "event",
  "seq": 940,
  "ts": "2026-12-28T10:41:17.004Z",
  "type": "memory/session.snapshot",
  "data": {
    "entries": [
      ["plan", { "steps": ["read", "edit"] }],
      ["notes", "tests pass on main"]
    ],
    "updated": {
      "plan": { "seq": 412, "block": "block 7" },
      "notes": { "seq": 412, "block": "block 7" }
    },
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

- All fields are schema-defined, GUI-editable, provenance-tagged, validated (`0 < reminder_soft_ratio < reminder_hard_ratio <= 1`). In the Rust schema the caps are `NonZeroU64` (`max_value_bytes`, `max_total_bytes`) and `NonZeroU32` (`max_depth`, `max_keys`, `max_key_chars`); the ratios are `Ratio`.
- **Size reminder.** When total bytes or key count crosses the soft/hard ratio of the cap, a `memory/reminder` is delivered telling the model to delete low-value entries, with capped lists of the largest and oldest keys (names only, no values). Cadence follows ADR 0034: first delivery immediate, on level rise, or when exact provider `input_tokens` has grown by `compaction.reminder_interval_tokens` (default 50,000) since the last delivered memory reminder; stateful Responses stays transition-only. `input_tokens` is `Option<u64>` — `None` before the first usage report and after a settings change lowers the caps, so a newly due reminder is never recorded against a stale or sentinel count. It keeps its own `ReminderState`, is not a compaction tier, and is not a `diagnostic/warning` so it never trips the warning-storm watchdog.
- **Harness prompt.** The system prompt documents `memory.session`: a JSON dict persisted in the session log and restored in every program and after restarts; free to read and write inside a program; committed when the program ends; discarded if the program fails; JSON values only (no tuples, sets, bytes, or cycles); use `.pop()`/`.clear()` because Monty has no `del`; secrets written into it are redacted. Not free, but cheap: the dict is not injected into the context, only values the model pulls into a program's output cost tokens.

### Reopened memory ADRs

ADR 0011 (scopes, tools, injection), ADR 0012 (Turso storage engine), and ADR 0022 (`tools.memory.*` native namespace) are reopened. The Turso store, project/shared scopes, pinned injection, and the `harutal-memory` scaffold are not part of this decision and remain deferred pending a new decision.

## Consequences

- The model has durable, structured, session-scoped state that survives worker resets and app restarts without touching the workspace.
- Memory is reconstructible from the session log and from a session export; it dies with the session.
- Per-write history inside one program collapses to the net change; the log records one ordered diff per program, not every intermediate assignment.
- Validation is deferred to program end: a bad value discards the program's whole memory change with a precise error, but never fails a program whose own work succeeded.
- Secrets written to memory are redacted in place; the worker is re-synced to the redacted state before the next program, so the model can never see a value that is not in the log.
- Top-level order is exact; nested object order and aliasing are not.
- `del` is unavailable in Monty, so the model must use `pop`/`clear`.
- Tuples are rejected rather than converted, so a value's Python type never changes silently across a restore.
- The reopened memory ADRs leave the durable/project/shared memory design open.

## Alternatives considered

| Alternative | Why not chosen |
|---|---|
| Reject commits containing resolved secrets | Turns a secret in a value into a lost program's worth of memory and a retry loop; the harness redacts everywhere else, and re-syncing the worker to the redacted state keeps the log and the worker identical. |
| Custom class wrapping a dict ("white lie") | Monty has no `__len__` dispatch on instances, so `len()` fails; `{**d}`, `f(**d)`, `json.dumps`, and `isinstance(x, dict)` also fail; nested values stay plain dicts anyway. |
| Per-write host calls (write-through proxy) | Every assignment becomes a host round-trip and a policy/approval decision; nested mutation is still invisible; burns the 2048 host-call budget. |
| Per-write journaling in the worker | Requires overriding every dict mutator, which requires dict subclassing, which Monty does not have. |
| Convert tuples to JSON arrays (like `json.dumps`) | A tuple read back after a restart is a list, so the value's type changes silently; rejecting with `UnsupportedType` is loud and teaches `list(...)`. |
| Reject the program when the memory commit fails | Misreports successful host-tool side effects as a Python failure and hides the program's return value. |
| Discard a deferred compaction on memory rejection | Couples two independent features and can break the enforcement contract for an unrelated validation failure. |
| Persist the whole Monty heap | Code plus state; Monty persistence is not guaranteed and the runtime invariant is that worker state is never restored from the log. |
| Value-only diff (no order) | Cannot reproduce delete-and-reinsert order; top-level insertion order would drift after a restore. |
| Session scratch directory on disk | Needs a path carve-out in workspace confinement and gives no structured audit or provenance. |
| Keep ADR 0011/0012/0022 as decided | Decided before code mode existed in practice; the tool-based surface and Turso engine are heavier than the first memory surface Harutal needs. |

## References

- [ADR 0011](0011-builtin-memory-server.md), [ADR 0012](0012-memory-storage-engine.md), [ADR 0022](0022-native-memory-tools.md)
- [ADR 0020](0020-code-mode-runtime-refinements.md), [ADR 0034](0034-reminder-cadence-and-compact-rows.md), [ADR 0036](0036-segmented-session-log.md)
- [design/memory.md](../design/memory.md), [design/sessions.md](../design/sessions.md), [design/agent-runtime.md](../design/agent-runtime.md)
- Monty 1.7.0 `types/dict.rs` (insertion order), `types/instance.rs` (`py_len` returns `None`), `parse.rs` (`Stmt::Delete` not implemented), `bytecode/vm/collections.rs` (`dict_merge` requires a dict) — inspected 2026-12-28.
