# ADR-0048: Low-priority execution for `shell.exec` (`limits.shell_priority`)

- **Status:** Accepted
- **Date:** 2026-12-29
- **Deciders:** Harutal maintainers
- **Related:** [tools.md](../design/tools.md), [skills-and-config.md](../design/skills-and-config.md), [ADR 0017](0017-v1-bootstrap-scope.md), [ADR 0008](0008-security-and-sandboxing.md)

## Context

Agent `shell.exec` commands are where Rust builds, test suites, and git operations
run. A single `cargo test` saturates every core and the disk queue, so the desktop
compositor, the Harutal GUI, and any other session sharing the machine stutter for
minutes. Harutal usually has idle capacity to spare while a build is running: the
build is throughput work, not latency work, and it does not need to win the CPU or
I/O scheduler to finish at nearly the same wall-clock time on an otherwise idle
machine.

Two obvious levers are wrong:

- **Idle scheduling classes** (`SCHED_IDLE`, `ionice -c 3`) only run when the CPU or
  the disk is otherwise idle. Cargo, rustc, and git serialize on lock files
  (`target/.cargo-lock`, `.git/index.lock`); a build demoted into an idle class can
  be starved by any unrelated nice-0 task, which turns into priority inversion and
  in the worst case a build that never makes progress while the machine looks busy
  with other work.
- **macOS `PRIO_DARWIN_BG`** pins the process to the efficiency cores on Apple
  Silicon, so a build runs on a fraction of the machine's throughput and never
  migrates back to performance cores, even when the machine is completely idle.

The setting must also be user-overridable: benchmarks, latency-sensitive probes,
and timing-sensitive tests want the machine's full default priority.

## Decision

Run `shell.exec` child process groups at low CPU and (on Linux) low best-effort I/O
priority by default.

- **Default (`limits.shell_priority = "low"`):**
  - CPU, on every Unix: `nice +10`. The child is spawned in its own process group
    (`.process_group(0)`) and, immediately after `spawn()`, the group's nice value is
    lowered to `max(10, current nice)` with
    `rustix::process::setpriority_pgrp(Some(pgid), 10)`. `rustix` keeps this free of
    `unsafe` (`unsafe_code = "deny"` stays intact; no `CommandExt::pre_exec`).
    `ESRCH` (a fast command already exited) and `EPERM` (restricted container or
    sandbox) are non-fatal: priority adjustment is best-effort and must never break
    `shell.exec`.
  - I/O, on Linux only: when an `ionice` binary is available (`/usr/bin/ionice`,
    `/bin/ionice`, or a `PATH` lookup), the child is
    `ionice -c 2 -n 7 -t /bin/bash --noprofile --norc -c <command>` instead of
    `/bin/bash`. Best-effort class 2 priority 7 is the classic "background but not
    starved" slot. `-t` (`--ignore`) makes `ionice` proceed silently when
    `ioprio_set` returns `EPERM` in a sandbox or container, and `ionice` `exec`s
    `/bin/bash` in place, so `PID == PGID`, `.process_group(0)`, exit codes,
    `stdout`/`stderr`, and process-group termination on Stop or timeout are
    unchanged. Without an `ionice` binary the host falls back to `/bin/bash`
    directly.
- **`limits.shell_priority = "normal"`:** `/bin/bash` directly, with no nice or
  `ionice` adjustment.
- The value is a typed `ShellPriority` enum (`low` | `normal`, default `low`) in
  `harutal-config`, registered as a schema setting, editable in Settings →
  Limits with provenance and Reset to default, and applied to the next `shell.exec`
  call (live semantics, like every other v1 setting).

## Consequences

- Builds and test runs no longer monopolize the CPU or the disk queue, so the
  compositor and the GUI stay responsive while several sessions build in parallel.
- Builds finish at nearly the same wall-clock time when the machine is idle: nice
  is only a share of the CPU under contention, and best-effort class 2 still gets
  the disk when nobody else wants it.
- Starvation and priority inversion on Cargo/git lock files are avoided: nice +10
  and best-effort class 2 always make progress, unlike `SCHED_IDLE` / `ionice -c 3`.
- Priority adjustment is best-effort by construction. A sandbox that denies
  `setpriority`/`ioprio_set` degrades to normal priority instead of failing the
  command; a container without `ionice` loses only the I/O hint.
- Every `shell.exec` child is at nice ≥ 10 by default, so a timing-sensitive task
  must set `limits.shell_priority = "normal"` explicitly.
- Linux-only I/O priority means macOS and the BSDs get CPU priority only.

## Alternatives considered

| Alternative | Why not chosen |
|---|---|
| `SCHED_IDLE` / `ionice -c 3` (idle class) | Only runs when the CPU/disk is otherwise idle; a build can be starved behind unrelated nice-0 work and priority inversion on Cargo/git lock files can stall it indefinitely. |
| macOS `PRIO_DARWIN_BG` | Pins the process to Apple Silicon efficiency cores for its whole lifetime, permanently cutting build throughput even on an idle machine. |
| `CommandExt::pre_exec` to `nice()` before `exec` | Requires `unsafe`, which the workspace denies; the post-spawn process-group `setpriority_pgrp` achieves the same result without `unsafe` and covers grandchildren too. |
| Always-low with no setting | Benchmarks and latency-sensitive commands need full priority; a per-call override would leak priority policy into every tool argument. |
| A per-call `shell.exec` priority argument | Priority is a host/user policy about the machine, not something the model should tune per command; a single schema setting with provenance is auditable in Settings. |
| Wrapping every command in `nice -n 10` | Changes the command line the user sees and the `argv` bash receives, adds a wrapper process per call, and still needs `ionice` for I/O; the post-spawn syscall is cheaper and invisible. |

## References

- [setpriority(2)](https://man7.org/linux/man-pages/man2/getpriority.2.html) — accessed 2026-12-29
- [ionice(1)](https://man7.org/linux/man-pages/man1/ionice.1.html) — accessed 2026-12-29
- [rustix `process` module](https://docs.rs/rustix/latest/rustix/process/index.html) — accessed 2026-12-29
