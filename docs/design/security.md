# Security, permissions, and sandboxing

Research: [security-sandboxing.md](../research/security-sandboxing.md). Decision: [ADR 0008](../adr/0008-security-and-sandboxing.md).

## Model

Prompt injection is contained, not prevented. Security is enforced below the model: least privilege, OS sandboxing, approval gates, egress control, credential isolation, and an append-only audit trail. The model's output is never an authorization decision.

Two independent controls are visible in the UI:

- **Permission mode** — what the agent is allowed to do and when it must ask (`read-only`, `workspace-write`, `danger-full-access`).
- **Sandbox policy** — the technical boundary that makes the allowed capability real (filesystem, network, process, resource limits).

A permission grant never weakens the sandbox; a sandbox never auto-approves a cross-boundary action. Deny wins over ask, and ask beats allow.

## Trust boundaries

```text
trusted host process
  config, credentials, policy/approval engine, session store, LLM client, GUI
  ├─ worker process (untrusted)          code mode: Monty (persistent worker per agent)
  ├─ shell.exec child (untrusted)        spawned from host policy, never in host
  ├─ stdio MCP server (untrusted)        ordinary OS process; per-server env/sandbox
  ├─ plugin hook handler (untrusted)     fresh process per event; explicit hook approval + sandbox
  └─ remote MCP server (untrusted)       HTTP; host-side auth/SSRF/network policy

untrusted data read by the model
  workspace files, web pages, MCP tool descriptions/instructions/results,
  skill bodies, plugin manifests/hook outputs, AGENTS.md, provider error text, images/audio/video
```

Every binding call and tool dispatch is mediated by the host. The worker has no ambient authority: Monty's language-level sandbox omits filesystem, network, environment, process, FFI, and C-extension access unless the host exposes a host function or mount, and the worker still runs in the OS-sandboxed subprocess for crash isolation and defense in depth. The worker's program stdout/stderr is captured and capped; Monty's binding transport is separate.

## Permission modes

| Mode | Read inside workspace | Write inside workspace | Shell / execute | Host network tools | Outside workspace |
|---|---|---|---|---|---|
| `read-only` | allow | deny | deny | deny | ask/deny |
| `workspace-write` | allow | allow | ask (allowlist may pre-approve) | ask | ask |
| `danger-full-access` | allow | allow | allow | allow | allow |

- Default: `workspace-write`, sandbox on, worker network off, host network tools ask.
- `danger-full-access` requires an explicit confirmation and shows a persistent "unsandboxed" indicator in the session. It is logged.
- Project instructions, skills, and Agent Plugins packages take effect only in a trusted workspace; the trust dialog carries a warning that repository content can influence the agent and (after explicit approval) execute plugin/MCP code. Trust is keyed to the repository root, shown as a persistent indicator, and revocable. Project MCP servers still need per-server approval; project plugin hooks need explicit per-plugin hook approval and an available sandbox (ADR 0014).
- Child agents (teammates/RLM) inherit or narrow the parent's policy; widening requires user approval at the parent session.

### Rule evaluation

Rules match tool name and/or arguments (path, argv, domain). Precedence: **deny > ask > allow**. For shell, prefer argv-level rules or rely on the sandbox; naive command-string matching is bypassable by wrappers and compound commands. Standing grants are once, session, or global; global grants are listed in Settings and revocable. Every grant and use is logged.

### Approvals

The approval card shows the tool, canonical name, parent program, exact arguments (no truncation), path/command/URL, sandbox mode, the capability requested and why, and risk. Actions: allow once, allow for session, always allow (with scope), deny. The approval UI is never rendered from model/tool output; untrusted content is shown as data, not as a control. If no answer arrives before the approval timeout, the request is denied. A pending approval pauses the program execution clock (ADR 0003) but not the session budget. The GUI **Stop** button cancels a pending approval immediately; cancellation settles it as denied/cancelled and the tool never runs.

Auto-approval is opt-in and limited to read-only tools inside the workspace and sandboxed commands inside the boundary. Destructive, outside-workspace, network, MCP-install, credential, or config/skill writes never auto-approve.

**Skill roots are permission-gated, not categorically agent-unwritable.** When the user explicitly asks the agent to create or edit a skill and the agent has the required permission/approval for that target path, direct writes through `fs.*`, `shell.exec`, MCP, or skill tools are permitted under the normal approval and sandbox rules. There is no universal `use_skills_suggest` rejection; skill writes are never auto-approved, and sandbox/protected-path rules still apply. Unsolicited authoring uses suggestions: pending suggestions are host-owned records under Data `pending/skills/`; after the user clicks Add as project or Add as global, the host spawns the internal authoring subagent. That subagent may read the frozen suggestion-time context snapshot, the session prefix up to `snapshot_seq`, and the workspace/skills read-only, but may write only its staging bundle — never a live skill root, config, memory, workspace, or session. The host validates/scans and atomically promotes the resulting bundle to the user-selected store: Data-root `skills/` for global or `.agents/skills/` in a trusted workspace for project. Ordinary workers cannot write `pending/` staging. Agent Plugins package roots (`~/.agents/plugins/`, project `.agents/plugins/`) and hook handler files are read-only to workers and to the skill-author subagent; plugin hooks execute only after explicit hash-pinned approval (ADR 0014, [plugins.md](plugins.md)).

## Sandbox policy

```rust
pub struct SandboxPolicy {
    pub backend: SandboxBackend,          // Auto | Bubblewrap | Landlock | Seatbelt | Mxc | JobObject | None
    pub allow_unsandboxed: bool,          // explicit danger
    pub filesystem: FilesystemPolicy {
        pub read_allow: Vec<PathRule>,    // workspace, runtime, toolchain paths
        pub write_allow: Vec<PathRule>,   // workspace, session temp
        pub deny: Vec<PathRule>,          // credentials, browser profiles, keychain, /etc/shadow
        pub protected: Vec<PathRule>,     // read-only inside writable roots: .git, .agents, hooks, shell rc (no .harutal project dir)
        pub follow_symlinks: bool,        // false
    },
    pub network: NetworkPolicy {
        pub mode: Off | Allowlist,
        pub domains: Vec<String>,         // deny wins; exact/wildcard semantics
        pub unix_sockets: Vec<String>,
        pub allow_local: bool,            // loopback/link-local/private/metadata blocked by default
        pub dns_rebinding_check: bool,
    },
    pub process: ProcessLimits {
        pub timeout_ms: u64,              // default 120_000, max 600_000
        pub memory_mb: u64,               // default 512
        pub cpu_seconds: u64,
        pub max_processes: u32,
        pub max_output_bytes: u64,
        pub max_tool_calls: u32,
        pub max_parallel_calls: u32,
    },
}
```

Defaults:

- Worker program: filesystem read = workspace + runtime/toolchain; write = workspace + session temp; deny credential paths; protected paths read-only; **network off**; no host environment.
- `shell.exec`: policy-derived sandbox, network off or allowlist; never runs in the host process.
- Plugin hook handlers: fresh subprocess per invocation in the OS sandbox; network off by default, read-only plugin root and workspace, only Data-root `plugin-data/<plugin-key>/` writable, minimal env with `PLUGIN_ROOT`/`PLUGIN_DATA` and no credentials, time/output limits; hooks unavailable if no sandbox exists. A hook `allow` never satisfies a required Harutal approval (v1); `deny` always wins.
- stdio MCP server: per-server env allowlist, filesystem/network sandbox where the backend supports it; default network off; plugin-provided servers use Harutal's MCP manager with per-server approval.
- Remote MCP: host-side network policy + SSRF checks; tokens stay in the host.
- `danger-full-access`: explicit, visible, logged; no silent default.

### Platform backends

| Platform | Primary | Fallback | Notes |
|---|---|---|---|
| Linux | **bubblewrap + seccomp** | Landlock + seccomp (explicit user acceptance) | Read-only root, writable roots, protected paths, private `/proc`, PID/user/network namespaces, `--die-with-parent`, block `io_uring`; require a tested `bwrap` version and user-namespace support. Landlock cannot isolate Unix sockets or address-based network policy. |
| macOS | **sandbox-exec with a generated Seatbelt profile file** (`-f`) | Fail closed; plan a signed helper/VM | `sandbox-exec` is deprecated; named profiles are killed on macOS 27. Use generated profiles, restrict network to the host proxy port, smoke-test on each macOS major update. Treat as best-effort. |
| Windows | **Job Objects** for process supervision + **MXC** where supported | Legacy elevated/unelevated helper, WSL2, or VM | Job Objects are not a filesystem/network sandbox by themselves. Hand-rolling token+WFP isolation is not recommended without dedicated review. |
| All | Fail closed: `sandbox_unavailable` if the requested policy cannot be enforced | Explicit `allow_unsandboxed` only | Never silently downgrade. Show backend and policy digest in the session. |

Startup probes: locate/verify the backend, run a canary (write outside allowed fails, connect blocked, shell starts), detect AppArmor user-namespace restrictions, and surface remediation. Record the backend/policy digest in `request/header` or a security event.

## Network policy

- The code worker has **no network**. Network is a host tool (`web.fetch`, `web.search`) or a shell/MCP capability subject to policy.
- `shell.exec` network defaults off; enabling it uses an allowlist proxy in a network namespace/Seatbelt/WFP fence. Approvals show the domain and resolved address class.
- Allowlist-first, deny wins, exact/wildcard rules, block loopback/link-local/private/metadata by default, resolve-and-pin, validate redirects, allowlist Unix sockets (e.g. `docker.sock` is host-equivalent and warns).
- Every allow/deny is logged with domain and reason (redacted). An allowed domain can still exfiltrate; keep credentials least-privilege and use approvals for open-world tools.
- Host-side `web.fetch` is required and always registered; `web.search` is host-side only and uses the configured `SearchProvider` adapter (Exa first, ADR 0016). Both are approval-gated by default and use the single redaction/policy choke point. Fetch checks block loopback, link-local, private, and metadata addresses, pin DNS, revalidate every redirect, cap response bytes/time, and treat snippets, pages, and citations as untrusted data. Search adapters are explicit (no silent cross-provider failover), credentials stay in the host, and provider queries are only sent after the user configures that provider. Provider-hosted/server-side search tools and other hosted tools are never used.

## Credentials and redaction

- Resolve credentials only in the host; pass per-process env allowlists (`env_clear()` + explicit values), never the full host environment.
- Store persistent credentials only in the OS keychain (ADR 0005). An unavailable keychain or missing entry is a typed error; never fall back to plaintext files or automatically to environment variables. Explicit `env:<VAR>` references are an intentional user-selected source. Use `secrecy`/`zeroize` for in-memory values.
- A single redaction choke point runs before logs, errors, diagnostics, tool results, session events, and GUI state. Redact known resolved values and common key patterns; provider error bodies are untrusted and may echo headers.
- Never put secrets in config, argv, prompts, or session events. GUI fields are write-only; the host generates the masked preview.

## Audit

- Security events belong in the append-only session log when session-scoped; a separate redacted audit stream records OS/proxy denials and host-level security actions.
- Event fields: seq, timestamp, type, actor (user/agent/tool), policy/rule, decision, redacted details, result, duration.
- Optional hash chain (SHA-256) for tamper evidence; document that a local attacker with write access can rewrite an unchained file. Retention configurable; local-only by default; export opt-in and redacted.
- Denials are surfaced in the GUI ("sandbox blocked write to ~/.ssh") with a path to grant a narrow exception through policy, never through a model instruction.

## Supply chain

- CI: `cargo fmt --check`, clippy, tests, `cargo deny check`, `cargo audit`, SBOM, license check compatible with MITNC-1.0.
- Releases: `--locked`, pinned toolchain, signed artifacts/provenance where feasible.
- MCP: pinned server versions, exact install-command consent, tool-definition pinning, per-server env/credentials, sandbox, network policy, small roster.
- Runtime bundle: pin/verify; updates are supply-chain events. Skills/scripts are untrusted code: approval + sandbox.
- Agent Plugins: explicit install/update only; manifest/component/handler hashes pinned; changed bytes require re-approval; unknown extensions ignored; schemas never fetched at load; hooks disabled by default and require a working sandbox.

## Escape-test checklist

Run on each supported OS: write outside workspace; read denied credential path; network connect; symlink escape; protected-path write; fork bomb; child `setsid`; output flood; timeout; cancel; kill process tree; sandbox-unavailable path; proxy bypass; DNS rebinding; MCP tool-definition change; plugin hook path containment; hook env credential leak; hook write outside `PLUGIN_DATA`; hook corrupt/oversized output; hook Stop kill; hook blocked when sandbox unavailable; hook `deny`/`allow` precedence over policy. Add these to CI where the platform supports it.

## Phased rollout

1. Policy engine + approval UI + process supervision + fail-closed `sandbox_unavailable`.
2. Linux bubblewrap + seccomp backend and escape tests.
3. macOS generated Seatbelt profile + canary; Windows Job Objects + MXC probe.
4. Network proxy allowlist, deny-read/protected paths, audit stream, redaction canaries.
5. Supply-chain gates, SBOM, signed releases, MCP definition pinning.
