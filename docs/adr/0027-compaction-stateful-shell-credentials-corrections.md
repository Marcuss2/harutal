# ADR-0027: Compaction enforcement, stateful Responses, shell, and credential corrections

- **Status:** Accepted
- **Date:** 2026-12-23
- **Deciders:** Harutal maintainers
- **Amends:** [ADR 0018](0018-v1-image-input.md), [ADR 0021](0021-credential-fallback.md), [ADR 0024](0024-block-aware-selfcompact.md), [ADR 0025](0025-block-scoped-reasoning-and-reminders.md), [ADR 0026](0026-stateful-responses.md); corrects the MSRV consequence in [ADR 0019](0019-own-openai-wire-crate.md) and the history policy in [docs/adr/README.md](README.md)
- **Amended by:** [ADR 0028](0028-compaction-spans-summary-recompaction-and-recovery.md) — valid compaction for enforcement requires a committed effect; no-op/rejected calls never reset chains or clear violations
- **Related:** [design/agent-runtime.md](../design/agent-runtime.md), [design/sessions.md](../design/sessions.md), [design/llm.md](../design/llm.md), [design/tools.md](../design/tools.md), [design/security.md](../design/security.md), [design/skills-and-config.md](../design/skills-and-config.md)

## Context

Review of the v1 compaction, stateful Responses, shell, and credential specifications found six correctness issues:

1. **Stateful Responses collisions.** ADR 0025 appends one active reminder at the tail of every request, but with ADR 0026's `store: true` + `previous_response_id`, every request input becomes part of the provider chain, so repeated reminders accumulate until a chain reset. Violation withholding (ADR 0024) edits the projection without defining how the provider chain tip is rolled back. Incomplete, failed, and cancelled streams also had no explicit chain-advance rule.
2. **Enforcement amnesia.** ADR 0024 withholds a violating enforcement-tier step's model-visible output while keeping its filesystem and Monty side effects. The retry then lacks knowledge of edits, shell commands, and program variables already applied, inviting duplicate edits, non-idempotent commands, or stale assumptions.
3. **Shell execution.** Specs still used a login shell (`/bin/bash -lc`), which reads profile/rc files and can re-inject environment variables or emit noise, and left the scope of **Allow for session** undefined.
4. **Step ordering.** The lifecycle evaluated after-step compaction/reminder state before appending `block/completed`, so the just-completed block was absent from the compactable summary and retained-tail selection.
5. **Image cutoff edge cases.** A previously removed block id was not explicitly valid as a `drop_images_before` cutoff, and a cancelled turn with images and no later completed block had no cutoff that could drop older images.
6. **Credential stale-store writes.** Saving to the keychain after a prior fallback-file save left the old file entry in place; a later keychain outage would silently use the stale secret. Temp-file permissions were also not required at open time.

Two housekeeping findings accompanied these: ADR 0010 was intentionally removed to purge third-party SDK references, leaving a numbering gap inconsistent with the index's history rule; and the declared workspace MSRV of 1.88 cannot compile the pinned v1 stack (eframe 0.38.1 requires Rust 1.95; `monty`/`monty-pool` 1.7.0 require Rust 1.98; `reqwest` 0.13.5 requires Rust 1.85).

## Decision

### 1. Stateful Responses chain tips and ephemeral reminders

- **Chain tip advances only on a completed, accepted response.** Record/advance `response/chain` only after a normal `response.completed` whose output enters the projection. Never advance on failed, cancelled (including Stop mid-stream), incomplete, interrupted, or malformed responses; keep the previous usable chain tip or start a new chain from full projected history if it is unusable. Any projection edit (compaction, history edit, tool-result/image drop, or another withheld/removed output) emits `response/chain-reset` before the next request and starts a new chain from full projected history.
- **Stateless reminders remain per-request.** With `response_state = "stateless"`, the host still appends the single currently active reminder at the request tail on every request when due; reminders are never replayed at historical positions.
- **Stateful reminders are transition-only.** With `response_state = "stateful"` and `api = "responses"`, a reminder input is appended only when the active tier first rises to soft (0.40), hard (0.50), or enforced (0.60) on the current chain, or once on the first request of a new chain if the tier is still due. Do not repeat an unchanged tier on every step. A violation notice is sent once per violation. Between transitions the model uses `context.stats` / `context.recall` for fresh block data and token state. `compaction/reminder` events remain log-only audit records of delivered reminders.
- If a tier is skipped in one step, send only the highest applicable tier's reminder once. Chain resets clear the set of tiers already sent for that chain.

### 2. Enforcement without output withholding (Option A)

- Remove projection withholding and `blocked_seqs` from enforcement. A completed step's output always remains in the projection; its disk, Monty worker, history, and stateful chain state stay in sync.
- `compaction/violation` becomes audit-only: `{ step_id, reason }` (for example `no_compaction` or `invalid_compaction`). It is never projected and never changes history.
- At projected tokens `>= enforce_ratio * E` (0.60 default), tool calls run normally under policy. A valid committed `context.compact` for enforcement means a transaction ending in `compaction/end { status: "ok" }` that actually changes history; a rejected call or `NOOP_COMPACTION` does not count, resets no chain, and does not clear violation state (ADR 0028). If a completed step ends without a valid committed `context.compact`:
  - append `compaction/violation`;
  - before the next model request, append one enforced tail notice stating that the previous step did not commit `context.compact` and that the next step must commit a valid compaction or complete compaction will run automatically;
  - if the next non-final step still commits no valid `context.compact`, the host runs complete compaction before the following request;
  - a final-text answer ends the turn and does not trigger an extra summarization request.
- A valid committed `context.compact` clears the violation state. Enforcement reapplies only if projected tokens remain at or above `enforce_ratio * E`. Because violation no longer edits the projection, it needs no stateful chain rollback.

### 3. Step ordering

- Append `block/completed` immediately when a top-level step completes — after `program/end` and the outer `tool/result` for a tool step, or after the final `assistant/message` for a final-text step — and before any after-step threshold, reminder, enforcement, or complete-compaction evaluation.
- Final-text blocks are recorded with zero tool results before `turn/end`; no forced compaction follows a final answer because no next request exists.

### 4. `drop_images_before` edge cases

- A block id `bN` whose `block/completed` record exists is a valid cutoff even if its content was already shadowed/removed by an earlier `remove_block`; the cutoff uses the immutable `first_seq` from `block/completed`. Unknown or never-completed blocks are rejected.
- Add `drop_images_before = "active"`: resolve it at call time to the active user message's seq and replace image blocks in every user message with seq strictly before it. The active user message's own images stay protected. `"active"` combines atomically with `ranges` and still follows the validation that the cutoff must match at least one undropped image.
- All existing rules remain: ranges are inclusive, protected content is untouched, and originals stay in the log.

### 5. Shell execution and session approvals

- `shell.exec` runs `/bin/bash --noprofile --norc -c <command>` (not a login shell). Profile/rc files are never sourced, preventing environment re-injection and profile output noise.
- **Allow for session** grants only the identical tool call: the exact tool name and canonical arguments represented by the approval card (resolved secrets are redacted in the display, but the grant binds the raw canonical arguments). For `shell.exec` that is the exact command string and resolved cwd; it is not a prefix, glob, command family, or all-shell grant. Any different arguments re-prompt.
- Session grants live in memory, are logged, and are cleared at session end and on permission-mode changes. A grant only satisfies the approval gate; it never overrides hard denials (read-only mode, `.git` write protection for file tools, credentials-file protection, workspace containment). An approved shell command still runs as the user without an OS sandbox.

### 6. Credentials: stale entries, precedence, and file creation

- A successful keychain save deletes any same-name entry from the fallback `credentials.toml`. Cleanup failure is never silent: report it to the user and retry cleanup on the next save.
- The latest explicit save wins. While a fallback-file entry for a name exists, it takes precedence over a keychain entry (it can only be present after a fallback save that could not reach the keychain, or legacy state). A later successful keychain save removes it and restores keychain precedence. Resolution while a file entry is present reports source `file` and shows the existing unencrypted-file warning.
- Create the fallback temp file with `OpenOptionsExt::mode(0o600)` (and `O_CREAT|O_EXCL`) at open time; never rely on umask followed by `chmod`. Existing symlink or group/other-readable files are refused as before.
- Clearing a credential removes Harutal-owned entries from both stores.

### 7. Toolchain MSRV and ADR numbering

- The workspace MSRV tracks the current stable Rust toolchain (`1.100.1` at the time of this decision). Pinned dependencies demand at least 1.98 (`monty`/`monty-pool` 1.7.0), 1.95 (`eframe` 0.38.1), and 1.85 (`reqwest` 0.13.5); supporting older compilers has no benefit.
- ADR 0010 was intentionally removed to purge third-party SDK references. The ADR index records the gap; numbers are never reused and removed records are the only exception to keeping old records for history.

## Consequences

- Stateful chains hold at most the transition reminders and violation notices, not a growing reminder trail. Active reasoning items and tool results keep their block-scoped replay rules.
- Enforcement still bounds context: it never bricks the loop, never desynchronizes state, and escalates to complete compaction after one failed follow-up step at the threshold. A model could exceed the threshold for one extra step before forced complete compaction, which is acceptable because the fallback is mandatory before the following request.
- Stateful session state and projection stay consistent on every response boundary; incomplete/stopped streams leave no phantom chain tip.
- Shell commands are reproducible without user profile side effects; session grants are narrow and auditable.
- Credentials never silently fall back to a stale alternate-store value; file creation is race-free with user-only permissions.
- The workspace can build the pinned eframe/Monty stack on the current stable compiler.

## Tests

- Stateful Responses: transition-only reminders (no repeated tier input), resend on new chain when still due, violation notice once, chain tip unchanged on incomplete/failed/cancelled/Stop, chain reset on projection edits, expiry recovery.
- Enforcement: no projection withholding, output and file side effects stay visible, `compaction/violation { step_id, reason }` audit-only, enforced follow-up notice, forced complete compaction after a second failing non-final step, final-text exception, reset after valid compaction.
- Step ordering: `block/completed` before reminder/compactable summary/complete retained-tail selection, including final-text blocks.
- `drop_images_before`: previously removed block id accepted, unknown/in-progress rejected, `"active"` cutoff with cancelled turn, active user message protection, no-match rejection.
- Shell: profile-less non-interactive invocation, no profile output/env injection, session grant matches only identical command+cwd, changed arguments re-prompt, grants cleared on mode change/session end, hard denials unaffected.
- Credentials: keychain save removes file entry, cleanup failure surfaced, file entry overrides stale keychain until a later keychain save, temp file mode 0600 at creation, symlink/broad-permission refusal, clear removes both.

## Alternatives considered

| Alternative | Why not chosen |
|---|---|
| Repeat reminders every request in stateful mode | They persist in the provider chain until reset and accumulate unboundedly. |
| Send reminders via `instructions` | Mutates the stable system prefix and cache behavior; contradicts ADR 0025. |
| Option B: block mutating tools while enforcement is active | Requires a mid-program mutation gate, ambiguous classification for arbitrary shell commands, and blocks useful verification steps before compaction; Option A keeps state in sync and still guarantees complete-compaction fallback. |
| Roll back `previous_response_id` on violation withholding | Complex provider-side rollback with no clean way to unlink an already completed response; removing withholding eliminates the need. |
| Login shell `bash -lc` | Sources profile/rc files, can re-inject environment variables, and adds nondeterministic noise. |
| "Allow for session" = all shell commands or command prefixes | A single click would silently broaden to unrelated commands and bypass the narrow approval shown on the card. |
| Keep keychain precedence regardless of fallback saves | Uses a stale key after the keychain was locked during a newer save; latest-write-wins avoids silent stale use. |
| Keep MSRV 1.88 | Cannot compile the pinned eframe 0.38.1 and monty 1.7.0 stack. |

## References

- [ADR 0018](0018-v1-image-input.md), [ADR 0019](0019-own-openai-wire-crate.md), [ADR 0021](0021-credential-fallback.md), [ADR 0024](0024-block-aware-selfcompact.md), [ADR 0025](0025-block-scoped-reasoning-and-reminders.md), [ADR 0026](0026-stateful-responses.md)
- [design/agent-runtime.md](../design/agent-runtime.md), [design/sessions.md](../design/sessions.md), [design/llm.md](../design/llm.md), [design/tools.md](../design/tools.md), [design/security.md](../design/security.md), [design/skills-and-config.md](../design/skills-and-config.md)
