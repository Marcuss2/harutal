# Agent handbook

Engineering rules for agents working on Harutal v1. `AGENTS.md` holds invariants and workflow; this file holds the deep rules. Scope is fixed by [ADR 0017](adr/0017-v1-bootstrap-scope.md), amended by [ADR 0018](adr/0018-v1-image-input.md), [ADR 0020](adr/0020-code-mode-runtime-refinements.md), and [ADR 0021](adr/0021-credential-fallback.md).

## Dependency direction (v1)

```text
harutal-core
  ↑ harutal-config, harutal-store, harutal-llm, harutal-runtime
  ↑ harutal-agent
  ↑ harutal-app
```

- `harutal-core` depends on no other Harutal crate.
- `harutal-app` may depend on everything; nothing depends on `harutal-app`.
- `harutal-agent` orchestrates config, store, llm, and runtime. It must not reach into runtime private protocol or provider wire types; shared vocabulary belongs in `harutal-core`.
- Post-v1 crates (`harutal-skills`, `harutal-mcp`, `harutal-memory`, `harutal-web`) are not v1 dependencies. Do not add them to the v1 dependency graph.
- See [architecture.md](architecture.md).

## Event log

- Append-only. Corrections, pruning, and compaction are new events referencing shadowed events; never rewrite history.
- Every event has a monotonic `seq`, UTC timestamp, `type`, and `data`; header format is versioned with tested converters when the schema changes.
- Projections (model history, UI, token estimates) are derived from events; never persist projection state as authority.
- A compaction is bracketed (`compaction/start` → prune/summary events → `compaction/end`). Unmatched starts are treated as failed/interrupted on recovery.
- One writer per session; crash recovery keeps the longest valid gap-free prefix.
- See [design/sessions.md](design/sessions.md).

## Config and credentials

- Config lives under `$XDG_CONFIG_HOME/harutal` (default `~/.config/harutal`): `config.toml`, `AGENTS.md`. Data holds sessions, their content-addressed image blobs, and the fallback `credentials.toml`; State holds logs; Cache holds `models.json`. There is no `--home` or `HARUTAL_HOME` override.
- Every file has mandatory `version`; unknown keys are preserved and reported, not dropped. GUI writes use `toml_edit` to preserve comments and ordering; writes are atomic.
- Every setting has type, default, description, validation, and live/restart semantics; the GUI renders from the schema.
- Precedence is built-in default < `config.toml`; model capabilities also merge discovered defaults < user override with provenance. No project config layer.
- Credentials are `credential:<name>` or explicit `env:<VAR>` references resolved only in the host. `credential:<name>` resolves from the OS keychain first, then the host-owned 0600 fallback file `$XDG_DATA_HOME/harutal/credentials.toml` when the keychain is unavailable/unsupported or has no entry; symlinks/broad permissions are refused, the GUI shows the source and warns when the file is used, and missing in both stores is a typed error (ADR 0021). There is no automatic environment fallback. Never write a secret into `config.toml` or a session event; file tools must not read or write the credentials file.
- Redact resolved secret values from logs, errors, diagnostics, and tool results.
- See [design/skills-and-config.md](design/skills-and-config.md).

## Tools and code mode

- The only model-visible tool is `run_code`. Its Python runs in Monty; all host tools are generated SDK functions bound to the host policy pipeline. Provider-hosted tools are never advertised.
- Binding calls are async, cancellable, bounded by the program deadline, and return lossless JSON or typed `ToolError`. Denied calls raise an error and are logged; they never run.
- Generated SDK is deterministic for the active tool set; its digest is logged in `request/header`. Bindings take keyword-only arguments matching schema properties (no positional dicts); host-call concurrency is serialized, while `asyncio.gather`/task fan-out is accepted and resolved normally (ADR 0020).
- Worker Python state is never restored from logs. When prior worker state is lost (Stop, timeout/limit, worker exit, idle eviction, tool-set change, or app restart), append one `runtime/reset { reason }` event and inject the short host runtime notice into the next request (ADR 0020).
- Policy is evaluated in the host before execution. The runtime is never trusted to enforce permissions.
- V1 tool set: `fs.read`, `fs.list`, `fs.glob`, `fs.grep`, `fs.write`, `fs.edit`, `shell.exec`, `context.stats`, `context.compact`. Adding a tool requires permission classification, result shape, limits, and cancellation behavior in the spec.
- See [design/tools.md](design/tools.md).

## Permissions and security (v1)

- Default mode `workspace-write`. `read-only`, `workspace-write`, and `danger-full-access` are the only modes; deny always wins.
- File tools canonicalize paths and block symlink escapes; writes to `.git` internals are denied by default. Outside-workspace access requires approval except in `danger-full-access`.
- `shell.exec` requires approval in `workspace-write` (once, session, or deny), runs in a minimal environment with output/time limits, and kills its process group on Stop/timeout. V1 has no OS sandbox; do not claim sandboxed shell execution. `danger-full-access` is explicit and logged.
- `AGENTS.md` is project guidance; model and tool output are untrusted data and cannot alter policy. Keep policy and approval UI in the host, never rendered from tool output.
- User images are untrusted local files: validate PNG/JPEG/WebP by magic bytes, dimensions, and byte/count limits; store raw bytes only in per-session `blobs/<sha256>`; keep base64 out of events/logs; gate requests on `image_input`; never fetch remote image URLs or execute image content. Redaction does not inspect pixels.
- No MCP, plugins/hooks, web tools, audio/video media, image tools/output, or skills exist in v1; do not add their security paths early.
- See [design/security.md](design/security.md).

## Compaction

- Agent-driven block-range compaction with append-only shadowing. Each completed top-level step is a block (including text-only steps with no tool call) with a stable id; nested tool calls share their step's block. The current/in-flight step, system prompt, and active user message are protected. User images live in user messages (not blocks) and are dropped only via `drop_images_before` or complete compaction, replaced by recoverable placeholders.
- Reminder at `reminder_ratio` (default 0.70) of effective input carries an aggregate compactable summary (id span, count, tokens, tool results) plus projected image count/bytes, never a full block listing. `context.compact(ranges=[...], drop_images_before="bN")` (either part optional) accepts inclusive block-id ranges with `drop_tool_results` and/or `remove_block` + required smaller per-range `summary`, and/or the image cutoff; host validates atomically. `context.stats` returns per-block rows only for a requested range and reports projected image count/bytes.
- Complete summary fallback at `complete_ratio` (default 0.90), on context overflow (one retry), or via GUI Full compaction; fixed summary template; image placeholders only in summarizer input; old user images pruned in the same transaction; originals stay in the log.
- Compaction never runs concurrently in a session and is cancellable by Stop; failures leave the session readable.
- See [design/agent-runtime.md](design/agent-runtime.md) and [design/sessions.md](design/sessions.md).

## Testing

- Unit tests for pure logic; integration tests for event-log replay, config round-trips, permission decisions, and runtime limits/cancellation.
- Cancellation tests cover every wait/operation: model streaming, retry backoff, program execution, shell processes, approval waits, compaction, and model discovery. Use controlled clocks/gates to prove Stop unblocks promptly.
- Recorded LLM fixtures or a fake provider drive the agent loop deterministically; no test requires a live model or API key.
- Compaction tests cover aggregate reminders, stats range queries, image counts and `drop_images_before`, range drops/removes, removed-block gaps, zero-tool-call blocks, malformed/overlapping ranges, and atomic rejection.
- Image tests cover PNG/JPEG/WebP validation, magic-byte/dimension/pixel/size/count limits, blob hashing/dedupe/atomic write, missing/corrupt blobs, capability gating (`CAPABILITY_UNSUPPORTED`), protocol data-URL assembly, and no base64 in events/logs.
- Runtime/code-mode tests cover keyword-only SDK signatures, positional/dict rejection, `asyncio.gather` ordered results/normal exceptions, `runtime/reset` event reasons and projection notices, and no duplicate resets.
- Credential tests cover keychain-first resolution, fallback file mode/atomic writes/symlink and permission rejection, typed missing-in-both errors, explicit env, source warning, host-only file policy, and redaction canaries.
- GUI work needs state-to-view tests; add visual/a11y checks when the framework supports them.
- Minimum gate: `cargo fmt --all --check`, `cargo clippy --workspace --all-targets -- -D warnings`, `cargo test --workspace`. CI also runs `cargo deny check`.

## Documentation

- Research notes: primary sources, links, access dates, and open questions.
- ADRs: one decision per record; status proposed/accepted/superseded; link supporting research. ADR 0017 controls v1 scope (amended by ADRs 0018, 0020, 0021).
- Specs: concrete behavior, schemas, error cases, and user-visible surfaces. If a behavior is not specified, it is not ready to implement.
- Update [open-questions.md](open-questions.md) when a decision needs the user; do not hide it in prose.
