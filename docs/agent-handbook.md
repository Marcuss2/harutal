# Agent handbook

Engineering rules for agents working on Harutal v1. `AGENTS.md` holds invariants and workflow; this file holds the deep rules. Scope is fixed by [ADR 0017](adr/0017-v1-bootstrap-scope.md), amended by [ADR 0018](adr/0018-v1-image-input.md), [ADR 0020](adr/0020-code-mode-runtime-refinements.md), [ADR 0021](adr/0021-credential-fallback.md), [ADR 0024](adr/0024-block-aware-selfcompact.md), [ADR 0025](adr/0025-block-scoped-reasoning-and-reminders.md), [ADR 0026](adr/0026-stateful-responses.md), and [ADR 0027](adr/0027-compaction-stateful-shell-credentials-corrections.md).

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
- Credentials are `credential:<name>` or explicit `env:<VAR>` references resolved only in the host. The OS keychain is preferred; a present fallback-file entry in `$XDG_DATA_HOME/harutal/credentials.toml` is the latest explicit save and takes precedence until a later keychain save removes it. A keychain save deletes any same-name fallback entry (cleanup failure is reported and retried next save); a fallback save occurs when the keychain is unavailable/unsupported/fails. Temp files are created with `OpenOptionsExt::mode(0o600)` and `O_CREAT|O_EXCL`, never umask + `chmod`; symlinks/broad permissions are refused, the GUI shows the source and warns when the file is used, and missing in both stores is a typed error (ADR 0021/0027). There is no automatic environment fallback. Never write a secret into `config.toml` or a session event; file tools must not read or write the credentials file.
- Redact resolved secret values from logs, errors, diagnostics, and tool results.
- See [design/skills-and-config.md](design/skills-and-config.md).

## Tools and code mode

- The only model-visible tool is `run_code`. Its Python runs in Monty; all host tools are generated SDK functions bound to the host policy pipeline. Provider-hosted tools are never advertised.
- Binding calls are async, cancellable, bounded by the program deadline, and return lossless JSON or typed `ToolError`. Denied calls raise an error and are logged; they never run.
- Generated SDK is deterministic for the active tool set; its digest is logged in `request/header`. Bindings take keyword-only arguments matching schema properties (no positional dicts); host-call concurrency is serialized, while `asyncio.gather`/task fan-out is accepted and resolved normally (ADR 0020).
- Worker Python state is never restored from logs. When prior worker state is lost (Stop, timeout/limit, worker exit, idle eviction, tool-set change, or app restart), append one `runtime/reset { reason }` event and inject the short host runtime notice into the next request (ADR 0020).
- Policy is evaluated in the host before execution. The runtime is never trusted to enforce permissions.
- V1 tool set: `fs.read`, `fs.list`, `fs.glob`, `fs.grep`, `fs.write`, `fs.edit`, `shell.exec`, `context.stats`, `context.compact`, `context.recall`. `context.recall` is read-only host-local, reconstructs redacted original block text (including compacted/removed blocks) from the append-only log, pages by Unicode-character offset/limit (default 8,000, max 16,000), renders images and provider-hidden reasoning as absent/placeholders, and returns typed `UNKNOWN_BLOCK`. Adding a tool requires permission classification, result shape, limits, and cancellation behavior in the spec.
- See [design/tools.md](design/tools.md).

## LLM wire and provider state (v1)

- `harutal-llm` is Harutal's own wire crate (`reqwest` + `serde_json`); no catalog, no third-party provider wire code, no Anthropic code. Chat Completions and Responses are explicit per provider; no automatic protocol fallback.
- Per-provider `response_state` is `stateless` (default; `store: false`, full projected history) or `stateful` Responses (`store: true` + `previous_response_id`, new input only; both configurable and visible with provenance; Chat always stateless). The GUI encourages stateful only where supported, shows provider retention warning, and keeps stateless for privacy/ZDR.
- The local append-only log is always the source of truth; no provider-side compaction, Conversations, background responses, or remote file IDs. A stateful chain tip advances only after a completed, accepted response (`response.completed`); never on incomplete, failed, cancelled/Stop, or malformed streams. A chain resets (logged as `response/chain-reset`) on any compaction/history edit, model/provider/protocol/response_state/system-prompt/tool change, manual reset, restart without usable chain state, or expiry recovery; expiry recovery is one logged full-history retry (`store: true`) and never loops. Prior input tokens in a chain are still billed as input; compaction remains mandatory (ADR 0027).
- Provider items carry origin identity `{provider, base_url, model, api, prompt_sha256, sdk_sha256}` plus block/assistant anchoring (ADR 0025). Replay only when identity matches and the containing block is untouched in projection; drop items for altered/removed blocks, or all items on origin/instruction/tool/SDK changes. Compacting earlier blocks must not drop untouched later/active-turn items. `prefix_digest` is not used.
- Active reminder text is ephemeral and never replayed at historical positions; `compaction/reminder` events are log-only audit records (ADR 0025). Stateless mode appends the active reminder at the request tail while due. Stateful Responses mode persists request input in the provider chain, so reminders are appended only on a tier transition (highest applicable tier once if skipped) or on the first request of a new chain when still due; never repeat an unchanged tier. Between transitions the model uses `context.stats`/`context.recall` for fresh block data.
- Unknown-model context fallback is 1,000,000 (Dec 2026 target model class); configured/discovered windows below 1M are allowed with a visible warning and recomputed thresholds (ADR 0024).

## Permissions and security (v1)

- Default mode `workspace-write`. `read-only`, `workspace-write`, and `danger-full-access` are the only modes; deny always wins.
- File tools canonicalize paths and block symlink escapes; writes to `.git` internals are denied by default. Outside-workspace access requires approval except in `danger-full-access`.
- `shell.exec` requires approval in `workspace-write` (once, session, or deny), runs `/bin/bash --noprofile --norc -c <command>` in a minimal environment with output/time limits, and kills its process group on Stop/timeout. Profile/rc files are never sourced (no environment re-injection or profile noise). A session grant matches only the exact tool name and canonical arguments (for shell, exact command and cwd), never a prefix/glob/all-shell grant; grants are cleared on permission-mode change and session end and never bypass hard denials. V1 has no OS sandbox; do not claim sandboxed shell execution. `danger-full-access` is explicit and logged.
- `AGENTS.md` is project guidance; model and tool output are untrusted data and cannot alter policy. Keep policy and approval UI in the host, never rendered from tool output.
- User images are untrusted local files: validate PNG/JPEG/WebP by magic bytes, dimensions, and byte/count limits; store raw bytes only in per-session `blobs/<sha256>`; keep base64 out of events/logs; gate requests on `image_input`; never fetch remote image URLs or execute image content. Redaction does not inspect pixels.
- No MCP, plugins/hooks, web tools, audio/video media, image tools/output, or skills exist in v1; do not add their security paths early.
- See [design/security.md](design/security.md).

## Compaction

- Agent-driven block-range compaction with append-only shadowing. Each completed top-level step is a block (including final-text steps with no tool call) with a stable `bN` id recorded by `block/completed` with frozen approximate tokens, nested tool counts, and a bounded preview; nested tool calls share their step's block. `block/completed` is appended before after-step reminder/compaction evaluation; a final-text step ends the turn without a forced compaction request. The current/in-flight step, system prompt, and active user message are protected. User images live in user messages (not blocks) and are dropped only via `drop_images_before` or complete compaction, replaced by recoverable placeholders.
- Block footers: when a completed tool-step block's outer `run_code` result is first projected, append a frozen one-line footer (e.g. `[block b14 · ~12.4k tok · fs.read×3 · shell.exec×1]`); never rewrite it, and omit it when the block is shadowed/removed. Final-text blocks have no inline footer; expose them via `context.stats`/reminders.
- Effective input `E = max(0, W − O − B)`; defaults `W` fallback 1,000,000, `O = 8192`, `B = 2048`, ratios `reminder_ratio = 0.40`, `hard_push_ratio = 0.50`, `enforce_ratio = 0.60`, `complete_ratio = 0.80`, `retain_ratio = 0.20`, `max_summary_tokens = 4096`. Validation requires strict ratio ordering; sub-1M windows warn and recompute/clamp thresholds. On 1M these are about 396k/495k/594k/792k tokens.
- Soft/hard/enforced reminders are tail-only and log-only (ADR 0025/0027): never emit a historical reminder. Stateless mode appends one active reminder at the request tail while due; stateful Responses appends it only on a tier transition (highest applicable tier once if skipped) or on the first request of a new chain when still due. Reminder content includes aggregate compactable summary (id span, count, tokens, tool results), projected image count/bytes, and the coding SelfCompact rubric (compress: closed unit, bulky/dead-end cleanup, 50k–100k batch; suppress: mid-edit/debug, stuck/looping).
- Enforcement (`>= enforce_ratio * E`, Option A): tool calls run normally under policy and a completed step's output is never withheld, so files, Monty state, history, and stateful chains stay in sync. A step without a valid committed `context.compact` logs audit-only `compaction/violation { step_id, reason }` and gets one enforced tail notice for the next request; if that next non-final step also commits no valid compaction, complete compaction runs automatically before the following request. A final-text answer ends the turn. A valid compaction clears violation state; enforcement reapplies only if still above the enforce threshold.
- `context.compact(ranges=[...], drop_images_before="bN" | "active")` requires at least one part; inclusive block-id ranges each set `drop_tool_results` and/or `remove_block` with a required non-empty smaller inline `summary`; `drop_images_before` accepts any completed block id (even content later removed by `remove_block`) or `"active"` (cut before the active user message). Host validates atomically and appends `compaction/start` → prune/summary events → `compaction/end`. `context.stats` returns ratios/aggregate and per-block rows only for a requested range; `context.recall` pages original text from the log.
- Complete summary fallback at `complete_ratio` (default 0.80), on context overflow (one retry), or via GUI Full compaction; fixed summary template; image placeholders only in summarizer input; old user images pruned in the same transaction; originals stay in the log.
- Compaction/history edits reset any stateful Responses chain; compaction never runs concurrently in a session and is cancellable by Stop; failures leave the session readable.
- See [design/agent-runtime.md](design/agent-runtime.md), [design/sessions.md](design/sessions.md), and ADRs 0024–0027.

## Testing

- Unit tests for pure logic; integration tests for event-log replay, config round-trips, permission decisions, and runtime limits/cancellation.
- Cancellation tests cover every wait/operation: model streaming, retry backoff, program execution, shell processes, approval waits, compaction, and model discovery. Use controlled clocks/gates to prove Stop unblocks promptly.
- Recorded LLM fixtures or a fake provider drive the agent loop deterministically; no test requires a live model or API key.
- Compaction tests cover block/completed records and frozen footers, ordering before after-step evaluation, aggregate and tail-only reminders with tier replacement/clearing, stats ratios/range queries/previews, image counts and `drop_images_before` (including removed block ids and `"active"`), range drops/removes, removed-block gaps, zero-tool-call blocks, malformed/overlapping ranges, missing/oversized/non-shrinking summaries, atomic rejection, `context.recall` paging/`UNKNOWN_BLOCK`/redaction/removed-block recall, and Option A enforcement (audit violation, notice, forced complete fallback, no withholding).
- LLM tests cover stateful Responses continuation/reset/expiry recovery/retention warning/origin-bound chain ids, chain tip advancing only on completed accepted responses (no advance on incomplete/failed/cancelled/Stop), transition-only reminder delivery, block-scoped reasoning replay across earlier-block compaction, origin identity changes, and the 1,000,000 fallback with sub-1M warning.
- Image tests cover PNG/JPEG/WebP validation, magic-byte/dimension/pixel/size/count limits, blob hashing/dedupe/atomic write, missing/corrupt blobs, capability gating (`CAPABILITY_UNSUPPORTED`), protocol data-URL assembly, and no base64 in events/logs.
- Runtime/code-mode tests cover keyword-only SDK signatures, positional/dict rejection, `asyncio.gather` ordered results/normal exceptions, `runtime/reset` event reasons and projection notices, and no duplicate resets.
- Credential tests cover keychain-first resolution, fallback file mode/atomic writes/0600-at-open/symlink and permission rejection, keychain-save cleanup of the fallback entry, fallback-entry precedence over stale keychain values, cleanup-failure reporting, typed missing-in-both errors, explicit env, source warning, host-only file policy, and redaction canaries.
- GUI work needs state-to-view tests; add visual/a11y checks when the framework supports them.
- Minimum gate: `cargo fmt --all --check`, `cargo clippy --workspace --all-targets -- -D warnings`, `cargo test --workspace`. CI also runs `cargo deny check` and builds/tests on the current stable Rust toolchain (workspace MSRV 1.100.1; pinned deps require at most 1.98).

## Documentation

- Research notes: primary sources, links, access dates, and open questions.
- ADRs: one decision per record; status proposed/accepted/superseded; link supporting research. ADR 0017 controls v1 scope (amended by ADRs 0018, 0020, 0021, 0024, 0025, 0026, 0027).
- Specs: concrete behavior, schemas, error cases, and user-visible surfaces. If a behavior is not specified, it is not ready to implement.
- Update [open-questions.md](open-questions.md) when a decision needs the user; do not hide it in prose.
