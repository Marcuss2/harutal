# ADR-0008: Security, permissions, and sandboxing

- **Status:** Accepted

> **V1 scope (ADR 0017):** only permission modes, workspace path containment, approval-gated shell, minimal env, and credential redaction are in v1. OS sandbox backends, network levels/proxy, post-v1 Full access network/sandbox behavior, audit hardening, and supply-chain/signing work are post-v1.
- **Date:** 2026-12-21
- **Decided:** 2026-12-23
- **Deciders:** Harutal maintainers
- **Supersedes:** none

## Context

Harutal runs model-written code and MCP servers. Prompt injection from repositories, web content, and MCP metadata is expected; host-side tool policy alone cannot contain a program that calls `open()`, `socket()`, or `subprocess` directly. Research: [security-sandboxing.md](../research/security-sandboxing.md).

## Decision

- **Two independent controls:** permission mode (what the agent may do / when it asks) and sandbox policy (the technical boundary). Deny wins over ask; ask beats allow. A permission grant never weakens the sandbox. The explicit Full access mode is the sole exception that disables the OS sandbox for the code worker and `shell.exec`.
- **Every untrusted process runs sandboxed:** code workers, `shell.exec` children, stdio MCP servers, and Agent Plugins hook handlers (ADR 0014). The host process owns credentials, policy, and session writes. Remote MCP uses host-side auth/SSRF/network policy. Hook handlers run a fresh subprocess per invocation inside the sandbox with no network by default, no credentials, a read-only plugin root and workspace, and only `PLUGIN_DATA` writable; hooks are unavailable if no sandbox is available. Stdio MCP servers and hook handlers always require a sandbox and fail closed, including in Full access.
- **Fail closed:** if the selected sandbox backend cannot enforce the policy, return `sandbox_unavailable`. Lower permission modes never fall back to unsandboxed execution. The only unsandboxed path is the explicit Full access mode below; it is never silent or automatic.
- **Platform backends:** target Linux, macOS, and Windows post-v1, with Linux first. Linux = bubblewrap + seccomp (Landlock fallback only with explicit user acceptance); macOS = generated Seatbelt profile via `sandbox-exec -f` (best-effort; fail closed when unavailable); Windows = Job Objects for supervision + MXC where supported (WSL2/VM fallback documented, no hand-rolled token/WFP sandbox). All platforms run startup probes and escape tests; exact OS/tool version minimums are implementation-time decisions.
- **Full access (YOLO) mode:** `danger-full-access`, displayed as **Full access**, is the explicit opt-in user choice. It disables the OS sandbox for the code worker and `shell.exec`, forces network to `unrestricted`, and disables ordinary approval gates for the session. Selecting it requires an explicit typed confirmation, shows a persistent warning in the session UI, and is logged with the turn. Host-only credential resolution, redaction, and session logging continue; stdio MCP servers and hook handlers are still never run unsandboxed.
- **Network access levels:** schema-defined per agent/session: `none` (default), `read`, or `unrestricted`.
  - `none`: no outbound network for child processes; host `web.fetch`/`web.search` and remote MCP retain their own policy.
  - `read`: read-only retrieval through the host allowlist proxy: approved domains only; new domains require approval; loopback/link-local/private/metadata blocked by default; DNS-rebinding checks; no arbitrary-domain egress.
  - `unrestricted`: arbitrary outbound egress; forced by Full access.
  - Per-tool, per-server, and host web/MCP policies can narrow the level but never widen it; deny wins. The Monty worker has no raw network API; network applies to child processes and host-mediated network tools.
- **Filesystem:** worker read = workspace + runtime/toolchain, write = workspace + session temp; deny-read credential paths; protected paths inside writable roots read-only; no symlink following by default; outside-workspace access requires approval. Default deny-read paths: `~/.ssh`, `~/.aws`, `~/.gnupg`, `~/.azure`, `~/.kube`, `~/.config/gh`, `~/.docker/config.json`, OS keychain stores, and browser profiles; narrow per-session exceptions require approval. Protected paths inside writable roots (read-only): `.git`, `.agents`, `.mcp.json`, shell rc files, git hooks, and IDE config.
- **Approvals:** exact args/path/command/URL, sandbox mode, risk, and requested capability; allow once/session/always/deny; pending approval pauses the program clock and denies after a default 5-minute timeout (configurable); Stop cancels immediately. UI never rendered from model/tool output. Auto-approval defaults off and, when enabled, is limited to read-only or sandboxed actions inside the boundary; never destructive, network, outside-workspace, MCP-install, credential, or config writes. Full access disables ordinary approval gates for the session.
- **Credentials and redaction:** host-only resolution; OS keychain is primary for persisted credentials, with the host-owned 0600 fallback file per [ADR 0021](0021-credential-fallback.md) when the keychain is unavailable/unsupported or has no entry; missing in both is a typed error; explicit `env:<VAR>` references remain explicit sources. The fallback file and other keychain stores are deny-read paths for sandboxed workers. Per-process env allowlist; single redaction choke point before logs/errors/results/session/GUI; `secrecy`/`zeroize` in memory.
- **Audit:** append-only session security events plus a separate redacted JSONL audit stream covering tool calls, approvals, sandbox selection/denials, network blocks, MCP installs, and definition changes; local-only by default; optional SHA-256 hash chain; configurable retention; export opt-in and redacted.
- **Supply chain:** CI runs `cargo deny`, `cargo audit`, license checks, and SBOM; skip `cargo vet` initially; release provenance/signing when packaging lands; MCP server versions and tool definitions are pinned and re-approved on change; Agent Plugins packages and hook handlers are hash-pinned and re-approved on change (ADR 0014); runtime bundles are verified.
- **Agent children** inherit or narrow the caller/root policy and can never widen it; only the user can widen the root/parent policy, and the child remains bounded by it (ADR 0007). MCP tools follow their per-tool permissions (ADR 0006).

## Consequences

- The GUI must show permission mode, network level, and sandbox backend/status, plus a persistent Full access / unsandboxed warning while `danger-full-access` is active.
- Linux packaging must locate/verify `bwrap`; Ubuntu AppArmor user-namespace restrictions need a clear diagnostic.
- macOS confinement is a moving target; keep the profile generator versioned and smoke-tested per OS update, with a fail-closed path.
- Windows native sandboxing is the hardest target; plan a phased story and be explicit about the boundary.
- The policy schema and approval rules must be fully represented in the config schema and GUI.
- Tests must include escape/canary cases and sandbox-unavailable behavior.

## Alternatives considered

| Alternative | Why not chosen |
|---|---|
| Host-side tool policy only | A worker can bypass bindings via `open`/`socket`/`subprocess`; policy only sees binding calls. |
| Sandbox off by default | Unsafe for a code-mode harness; fail closed is the default. |
| Landlock-only on Linux | Cannot isolate Unix sockets or address-based network; kept as an explicit fallback. |
| Firejail as primary | SUID helper and desktop-specific complexity; extra attack surface. |
| Hand-rolled Windows token+WFP | Large and known bypass classes; use Job Objects + MXC/legacy/vetted helper. |
| Silent fallback to unsandboxed | Violates the security model; breaks user trust. |

## References

- [Security research](../research/security-sandboxing.md) — accessed 2026-12-21
- [OWASP LLM01: Prompt Injection](https://genai.owasp.org/llmrisk/llm01-prompt-injection/)
- [OWASP MCP Security Cheat Sheet](https://cheatsheetseries.owasp.org/cheatsheets/MCP_Security_Cheat_Sheet.html)
- [Codex sandboxing](https://developers.openai.com/codex/sandboxing)
- [bubblewrap](https://github.com/containers/bubblewrap)
- [Landlock](https://docs.kernel.org/userspace-api/landlock.html)
- [Windows Job Objects](https://learn.microsoft.com/en-us/windows/win32/procthread/job-objects)
- [MCP Local Server Security](https://modelcontextprotocol.io/docs/2026-07-28/tutorials/security/local-server-security)
