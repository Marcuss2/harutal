# ADR-0008: Security, permissions, and sandboxing

- **Status:** Proposed

> **V1 scope (ADR 0017):** only permission modes, workspace path containment, approval-gated shell, minimal env, and credential redaction are in v1. OS sandbox backends, network policy/proxy, audit hardening, and supply-chain/signing work are post-v1.
- **Date:** 2026-12-21
- **Deciders:** Harutal maintainers
- **Supersedes:** none

## Context

Harutal runs model-written code and MCP servers. Prompt injection from repositories, web content, and MCP metadata is expected; host-side tool policy alone cannot contain a program that calls `open()`, `socket()`, or `subprocess` directly. Research: [security-sandboxing.md](../research/security-sandboxing.md).

## Decision

- **Two independent controls:** permission mode (what the agent may do / when it asks) and sandbox policy (the technical boundary). Deny wins over ask; ask beats allow. A permission grant never weakens the sandbox.
- **Every untrusted process runs sandboxed:** code workers, `shell.exec` children, stdio MCP servers, and Agent Plugins hook handlers (ADR 0014). The host process owns credentials, policy, and session writes. Remote MCP uses host-side auth/SSRF/network policy. Hook handlers run a fresh subprocess per invocation inside the sandbox with no network by default, no credentials, a read-only plugin root and workspace, and only `PLUGIN_DATA` writable; hooks are unavailable if no sandbox is available.
- **Fail closed:** if the selected sandbox backend cannot enforce the policy, return `sandbox_unavailable`. `allow_unsandboxed` is explicit, visible, and logged; never a silent fallback.
- **Platform backends:** Linux = bubblewrap + seccomp (Landlock fallback only with explicit user acceptance); macOS = generated Seatbelt profile via `sandbox-exec -f` (best-effort; fail closed when unavailable); Windows = Job Objects for supervision + MXC where supported (legacy/WSL2/VM fallback); all platforms run startup probes and escape tests.
- **Network:** worker has no network; host tools (`web.fetch`/`web.search`) are policy-gated; shell/stdio MCP default network off; enabling uses an allowlist proxy that blocks loopback/link-local/private/metadata by default and checks DNS rebinding. Deny wins; exact/wildcard rules; Unix sockets allowlisted.
- **Filesystem:** worker read = workspace + runtime/toolchain, write = workspace + session temp; deny-read credential paths; protected paths inside writable roots read-only; no symlink following by default; outside-workspace access requires approval.
- **Approvals:** exact args/path/command/URL, sandbox mode, risk, and requested capability; allow once/session/always/deny; approval timeout denies; UI never rendered from model/tool output; pending approval pauses the program clock. Auto-approval is opt-in and limited to read-only/sandboxed actions; never destructive/network/outside/MCP-install/credential/config writes.
- **Credentials and redaction:** host-only resolution; OS keychain only for persisted credentials (no weak file fallback); unavailable keychain or missing credential is a typed error; explicit `env:<VAR>` references remain explicit sources (ADR 0005). Per-process env allowlist; single redaction choke point before logs/errors/results/session/GUI; `secrecy`/`zeroize` in memory.
- **Audit:** append-only session security events plus a separate redacted audit stream; optional SHA-256 hash chain; configurable retention; local-only default; export opt-in and redacted.
- **Supply chain:** CI runs `cargo deny`, `cargo audit`, SBOM, and license checks; MCP server versions and tool definitions are pinned and re-approved on change; Agent Plugins packages and hook handlers are hash-pinned and re-approved on change (ADR 0014); runtime bundles are verified.
- **Agent children** inherit or narrow the parent's policy; widening requires user approval at the parent session.

## Consequences

- The GUI must show both permission mode and sandbox backend/status, plus a persistent "unsandboxed" indicator for `danger-full-access`.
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
