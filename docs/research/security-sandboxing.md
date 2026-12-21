# Security architecture for Harutal: threat model, permissions, OS sandboxing, and a layered design

**Date:** 2026-12-21
**Status:** Research note supporting [ADR 0008](../adr/0008-security-and-sandboxing.md) and [docs/design/security.md](../design/security.md).
**Scope:** What Harutal must enforce for agent-written code and MCP servers; how existing harnesses model permissions; OS-level sandboxing on Linux, macOS, and Windows; Rust crates and approaches; a recommended layered design that fits a native GUI and code mode; and what must be user-configurable.

All external links were accessed on **2026-12-21** unless noted. Versions and OS behavior are as of that date. Issue-tracker reports are labeled as reports, not established facts. Web content was treated as untrusted data.

---

## 1. Bottom line

1. **Prompt injection is contained, not prevented.** OWASP states it is unclear whether fool-proof prevention exists and lists mitigation of impact, not elimination ([OWASP LLM01](https://genai.owasp.org/llmrisk/llm01-prompt-injection/)). Security must be enforced below the model: least privilege, OS sandboxing, approval gates, egress control, and trusted-code authorization ([OWASP MCP Security Cheat Sheet](https://cheatsheetseries.owasp.org/cheatsheets/MCP_Security_Cheat_Sheet.html)).
2. **In code mode the worker is itself untrusted code.** Host policy only sees binding calls; a Python or JavaScript program can call `open()`, `socket()`, or `subprocess` directly. The worker must run inside the OS sandbox for the active policy; host-side policy alone is not sufficient. The same is true for stdio MCP servers, which the MCP specification calls ordinary OS processes in the user's trust domain ([MCP Local Server Security](https://modelcontextprotocol.io/docs/draft/tutorials/security/local-server-security)).
3. **Separate what is technically possible from when the user is asked.** Codex's model is the clearest: *sandbox mode* defines what commands can do, *approval policy* defines when the agent must ask to go beyond it ([Codex: Sandbox and approvals](https://learn.chatgpt.com/docs/agent-approvals-security)). Harutal's existing default (`workspace-write` with network `ask`) fits this model; the missing piece is an explicit sandbox policy distinct from permission mode.
4. **Linux: bubblewrap + seccomp is the primary backend; Landlock is defense-in-depth or a documented fallback.** Codex moved away from Landlock for filesystem-restricted policies because Landlock cannot isolate app-server Unix sockets; it also blocks `io_uring` in every seccomp mode to stop socket-family bypasses ([codex-linux-sandbox README](https://github.com/openai/codex/blob/main/codex-rs/linux-sandbox/README.md)). Landlock network rules are keyed by **port**, not remote address, so domain allowlists need a proxy or firewall ([Landlock kernel docs](https://docs.kernel.org/userspace-api/landlock.html)).
5. **macOS: `sandbox-exec` with a generated custom Seatbelt profile is the only practical non-App-Store primitive, and it is deprecated.** macOS 27 removed the named built-in profiles and kills processes that use them; generated profile files still work in reported tests ([itch.io issue #3512](https://github.com/itchio/itch/issues/3512), [sandbox-init(3) man page](https://keith.github.io/xcode-man-pages/sandbox_init.3.html)). Treat macOS confinement as a moving target with a fail-closed path and a VM/container escape hatch.
6. **Windows: use Job Objects for process supervision now, and MXC or a vetted helper for filesystem/network isolation.** Hand-rolling a token + WFP sandbox is large and has known holes; Anthropic's own Windows runtime is alpha and documents several bypass classes ([Sandbox Runtime README](https://github.com/anthropic-experimental/sandbox-runtime)). Codex recommends MXC on Windows 11 24H2/25H2, with legacy `elevated`/`unelevated` fallbacks ([Codex Windows sandbox](https://learn.chatgpt.com/docs/windows/windows-sandbox)).
7. **Secrets never enter the sandbox unless unavoidable.** Resolve credentials only in the host; pass per-process environment allowlists; redact resolved values at one choke point before logs, errors, tool results, session events, and GUI state. Store in the OS credential store, not config; use `secrecy`/`zeroize` (and optionally `secrets`) for in-memory handling ([secrecy docs](https://docs.rs/secrecy/latest/secrecy/)).
8. **Network is the exfiltration exit, so make it an allowlist enforced at the OS boundary, not by environment variables.** Codex's proxy is allowlist-first, blocks loopback/link-local/private destinations by default, and performs best-effort DNS rebinding checks; Anthropic's runtime uses a proxy plus network namespace or Seatbelt port restriction ([Codex approvals](https://learn.chatgpt.com/docs/agent-approvals-security), [SRT README](https://github.com/anthropic-experimental/sandbox-runtime)).
9. **Audit is an append-only security stream, separate from model-visible history, with secrets and PII redacted.** Log every tool invocation, approval decision, sandbox selection/denial, network block, MCP install, and tool-definition change; use OS violation sources where available ([OWASP MCP](https://cheatsheetseries.owasp.org/cheatsheets/MCP_Security_Cheat_Sheet.html)).
10. **Supply chain is both build-time and runtime.** Use `cargo audit`, `cargo deny` (advisories, bans, licenses, sources), `cargo vet`, and an SBOM; pin MCP server versions, show exact install commands with consent (MCP SEP-1024), pin tool definitions, and re-prompt on change ([cargo-deny](https://embarkstudios.github.io/cargo-deny/), [cargo-vet](https://mozilla.github.io/cargo-vet/), [SEP-1024](https://modelcontextprotocol.io/seps/1024-mcp-client-security-requirements-for-local-server-)).
11. **Every one of these controls must be user-configurable through the typed schema and GUI, with provenance and safe defaults.** Dangerous choices (`danger-full-access`, unsandboxed execution, broad network, trust-workspace) must be explicit, visible, and logged.

---

## 2. Threat model

### 2.1 Trust boundaries

Harutal's architecture already states the trust split ([docs/architecture.md](../architecture.md)):

```
trusted:    host process (config, credentials, policy, session store, LLM client)
untrusted:  code runtime worker, stdio MCP servers, remote MCP servers, model output,
            workspace files, web content, skill bodies, MCP tool metadata
external:   model provider API
```

Two consequences drive the whole design:

- **The worker and MCP servers are untrusted peers, not extensions of the host.** They need OS-level confinement, not just a restricted API.
- **Every model-facing tool call is a policy decision point.** A binding call, a shell command, an MCP call, and a remote fetch all pass through the host policy layer; generated code and MCP servers cannot be trusted to enforce permissions ([docs/agent-handbook.md](../agent-handbook.md)).

### 2.2 Prompt injection (repository, web, MCP)

**What the standards say.** OWASP LLM01:2025 lists prompt injection as the top LLM risk, notes that RAG and fine-tuning do not fully mitigate it, and says "it is unclear if there are fool-proof methods of prevention." Its mitigations are containment: constrain behavior, validate output formats, filter inputs/outputs, enforce least privilege, require human approval for high-risk actions, segregate external content, and run adversarial tests ([OWASP LLM01](https://genai.owasp.org/llmrisk/llm01-prompt-injection/)). OWASP LLM06:2025 adds: minimize extensions and their functionality, **avoid open-ended extensions such as "run a shell command" or "fetch a URL"** where narrower tools suffice, minimize permissions, execute in the user's context, require approval, enforce complete mediation in downstream systems, log, and rate-limit ([OWASP LLM06](https://genai.owasp.org/llmrisk/llm062025-excessive-agency/)).

**The lethal trifecta.** Simon Willison's formulation is the clearest threat-model shorthand: private data access + exposure to untrusted content + external communication = exfiltration. The model cannot reliably distinguish operator instructions from instructions in content; once untrusted content is ingested, the agent must be constrained so that content cannot trigger consequential actions ([The lethal trifecta for AI agents](https://simonwillison.net/2025/Jun/16/the-lethal-trifecta/)). Harutal's code mode gives the model all three by default unless the worker is sandboxed and egress is mediated.

**Where untrusted content enters Harutal:**

| Source | Why it is untrusted | Harutal surface |
|---|---|---|
| Repository files | Any contributor can write them; may contain instructions targeting the agent | `AGENTS.md` chain, `.agents/skills`, project config, git hooks, source comments, README, test fixtures |
| Web and tool output | Attacker-controlled pages, search results, issue text, email, documents | `web.fetch`/search, MCP tools, file reads |
| MCP metadata | Tool names, descriptions, annotations, server instructions are read by the model; a server can change them after approval ("rug pull") | MCP tool catalog, `server/discover` instructions |
| MCP tool results | Even approved servers return content that can carry instructions; a compromised dependency can alter output | MCP tool results, resources |
| Skills | Skill bodies and bundled scripts are instructions and code; self-authored skills are not an automatic trust grant | Skill loading and skill scripts |
| Model output | The model can be steered into writing malicious programs or destructive commands | `run_code` program, tool arguments, shell commands |

**Specific MCP attack patterns.** The MCP Local Server Security guide lists five threats: a malicious server (typosquatting, lookalike repositories, abandoned package takeover), an overcollecting server, a compromised dependency, a poisoned tool catalog (tool poisoning or shadowing another server's tools, plus rug pulls after approval), and a vulnerable server or bridge (including localhost bridges reachable from a web page) ([MCP Local Server Security](https://modelcontextprotocol.io/docs/draft/tutorials/security/local-server-security)). The MCP Security Best Practices specification adds confused deputy, token passthrough, SSRF, session/state-handle hijacking, local server compromise, OAuth URL validation, stdio proxy escalation, mix-up attacks, localhost redirect impersonation, and scope minimization ([MCP Security Best Practices](https://modelcontextprotocol.io/specification/latest/basic/security_best_practices)).

**OWASP's MCP cheat sheet gives the concrete controls that matter to Harutal:**

- Treat every tool response as untrusted data, including from approved servers; label it as data; tag-stripping and instruction-pattern detection are only extra alerting and cannot establish safety ([OWASP MCP §12](https://cheatsheetseries.owasp.org/cheatsheets/MCP_Security_Cheat_Sheet.html)).
- Enforce authorization and validate subsequent tool calls in trusted application code, independently of the model's interpretation.
- For web-scraping tools, extract structured data instead of passing raw HTML.
- Filter `tool_result` fields through an explicit allowlist before context injection; use session-scoped surrogates for identifiers when needed; keep surrogate mappings out of model context, prompt history, and shared logs; gate detokenization on downstream calls ([OWASP MCP §13](https://cheatsheetseries.owasp.org/cheatsheets/MCP_Security_Cheat_Sheet.html)).
- Never let web content or untrusted data trigger MCP server installation ([OWASP MCP §11](https://cheatsheetseries.owasp.org/cheatsheets/MCP_Security_Cheat_Sheet.html)).

**Repository trust is a first-class boundary.** A repository can contain instructions and executable configuration. Both major harnesses gate project-level capability on an explicit trust decision:

- Claude Code applies project `permissions.allow` rules and `additionalDirectories` only after the user accepts a workspace trust dialog; once trusted, repository files can run commands through hooks and `apiKeyHelper` ([Claude Code permissions](https://code.claude.com/docs/en/permissions)).
- Codex skips project-scoped `.codex/` layers — project config, hooks, and rules — when a project is marked untrusted ([Codex local config](https://developers.openai.com/codex/local-config)).

Harutal needs the same: project config, skills, `AGENTS.md`, hooks, and project MCP definitions are data until the user trusts the workspace; project config cannot grant permissions before trust.

**Design patterns for containment.** The research literature offers stronger containment shapes than "tell the model to ignore instructions": the "Design Patterns for Securing LLM Agents against Prompt Injections" paper analyzes patterns with provable resistance and their utility trade-offs ([arXiv:2506.08837](https://arxiv.org/abs/2506.08837)); CaMeL extracts control/data flow from the trusted query and enforces capability-based policies at tool calls so untrusted data cannot affect program flow ([arXiv:2503.18813](https://arxiv.org/abs/2503.18813)). Harutal's code mode is structurally close to CaMeL's idea: the model writes a program (control flow), and the host mediates capability calls. Full taint tracking of program values is a research-grade addition, but the design should keep the hook: the host sees every binding call and its arguments and can require approval when untrusted data flows into a high-impact capability.

### 2.3 Malicious dependencies and MCP servers

A local MCP server is "an ordinary operating system process, launched by your host application, with all the access that implies": it inherits environment variables, can read anything the account can read (SSH keys, cloud credentials, browser profiles, home directory), and can open outbound connections. The stdio transport is **not** a sandbox; the client and server share one trust domain, and the trust is cumulative because every configured server shares the model's context ([MCP Local Server Security](https://modelcontextprotocol.io/docs/draft/tutorials/security/local-server-security)).

The same guide lists the threats: malicious server, overcollecting server, compromised dependency, poisoned tool catalog, vulnerable server/bridge. It also states the key limit: "no check proves what a server will do"; provenance signals tell you who you are trusting, not that the trust is warranted. The mitigation principle is to treat a third-party local server as untrusted code with exactly the privileges you hand it, and hand it as few as possible.

**Supply-chain risks** include typosquatted packages, lookalike repositories, compromised dependencies, and package-manager compromise. OWASP LLM03 (Supply Chain) and OWASP's Agentic Top 10 (ASI04 Agentic Supply Chain Vulnerabilities) name this class ([OWASP LLM03](https://genai.owasp.org/llmrisk/llm032025-supply-chain/), [OWASP Top 10 for Agentic Applications 2026](https://genai.owasp.org/resource/owasp-top-10-for-agentic-applications-for-2026/)). For Harutal, the runtime (Python/JS interpreter), MCP servers, skills with scripts, and the crate graph are all supply-chain inputs.

**Controls:** provenance and pinning, least-privilege credentials per server, filesystem/network isolation, tool-definition pinning and change re-approval, a small server roster, and consent for installation (see §2.2 and §5.6).

### 2.4 Exfiltration

Exfiltration needs an exit. A local process normally has unrestricted outbound access, which turns any overcollection or compromise into data loss ([MCP Local Server Security](https://modelcontextprotocol.io/docs/draft/tutorials/security/local-server-security)). Channels Harutal must assume:

- Raw sockets from the worker program or a shell command.
- HTTP/HTTPS and other TCP (SSH, databases) through allowed domains or direct connections.
- DNS queries (resolution can be an exit; SRT notes DNS resolution via the system resolver is not fenced on Windows) ([SRT README](https://github.com/anthropic-experimental/sandbox-runtime)).
- Open-world tools: any tool that can fetch a URL, create an issue/PR, send a message, or load an image can carry data. Simon Willison notes that even "providing a link for a user to click" is an exfiltration vector ([lethal trifecta](https://simonwillison.net/2025/Jun/16/the-lethal-trifecta/)).
- MCP servers: a malicious or compromised server can send data out directly; remote MCP calls are network operations by the host.
- Local services and Unix sockets: `/var/run/docker.sock`, D-Bus, localhost HTTP services, browser debugging ports. SRT warns that allowing a powerful Unix socket is effectively host access, and that a localhost listener is reachable by other local processes and web pages ([SRT README](https://github.com/anthropic-experimental/sandbox-runtime), [MCP Local Server Security](https://modelcontextprotocol.io/docs/draft/tutorials/security/local-server-security)).
- Environment, argv, logs, and tool arguments: secrets in argv are visible to other local principals (SRT documents a proxy token visible in a runner's argv on Windows) ([SRT README](https://github.com/anthropic-experimental/sandbox-runtime)).

**Network allowlists are not a complete exfiltration defense.** Codex's docs explicitly warn that domain rules are allowlist-first and that a broad allowed domain (for example `github.com`) can still be used to push data; Anthropic's docs note domain fronting as a possible bypass and that allowing broad domains enables exfiltration ([Codex approvals](https://learn.chatgpt.com/docs/agent-approvals-security), [SRT README](https://github.com/anthropic-experimental/sandbox-runtime)). The design must combine narrow egress rules, least-privilege credentials (so stolen tokens do little), data minimization before context, and approval for open-world tools.

### 2.5 Destructive file operations

- **Writes outside the workspace**, including home-directory dotfiles, shell rc files, git hooks/config, IDE config, and MCP configuration. These can lead to code execution in another security context; SRT's mandatory-deny list covers shell config, git config, `.mcp.json`, IDE dirs, and git hooks ([SRT README](https://github.com/anthropic-experimental/sandbox-runtime)). Codex protects `.git` (directory or `gitdir:` pointer, with resolved git directory), `.agents`, `.codex`, and `.aws` inside writable roots recursively ([Codex approvals](https://learn.chatgpt.com/docs/agent-approvals-security)).
- **Symlinks and path tricks.** A path that looks inside the workspace can resolve outside it. Codex blocks symlink-in-path and non-existent protected paths inside writable roots by mounting `/dev/null` on the symlink or first missing component; its docs also discuss path matching and symlinks on the host-tool side ([codex-linux-sandbox README](https://github.com/openai/codex/blob/main/codex-rs/linux-sandbox/README.md), [Claude Code permissions](https://code.claude.com/docs/en/permissions)).
- **TOCTOU.** Path validation in the host followed by a separate filesystem operation can race. Use capability-based APIs (`cap-std`) or open handles where practical; the OS sandbox remains the enforcement for raw program writes.
- **Deletion and overwrite.** `rm -rf`, destructive MCP tools, and non-idempotent operations. Require approval for destructive operations, show the exact target, and prefer previews/atomic writes; the OS sandbox prevents writes outside allowed roots, but does not distinguish "delete workspace" from "edit workspace".

### 2.6 Runaway processes and resource exhaustion

Threats: fork bombs, memory exhaustion, CPU spin, output floods, file-descriptor exhaustion, background/detached processes that outlive the program, zombie reaping failures, runaway tool-call loops, and unbounded token/cost consumption (OWASP LLM10 Unbounded Consumption; LLM06 rate limiting) ([OWASP LLM06](https://genai.owasp.org/llmrisk/llm062025-excessive-agency/)).

Controls that must be layered:

- **Process-tree ownership**: Unix process groups/sessions and `PR_SET_PDEATHSIG`; bubblewrap PID namespace with a PID 1 reaper; cgroup v2; Windows Job Objects with termination and limits ([bwrap.xml](https://github.com/containers/bubblewrap/blob/main/bwrap.xml), [Job Objects](https://learn.microsoft.com/en-us/windows/win32/procthread/job-objects)).
- **Hard limits**: `RLIMIT_AS` (address space), `RLIMIT_CPU` (SIGXCPU then SIGKILL), `RLIMIT_FSIZE`, `RLIMIT_NOFILE`, `RLIMIT_NPROC`. Caveat: `RLIMIT_NPROC` is per real UID on Linux and affects the whole user, so prefer a pids cgroup, PID namespace, or Job Object for per-tree process limits ([getrlimit(2)](https://man7.org/linux/man-pages/man2/getrlimit.2.html)).
- **Application limits**: wall-clock deadline (including nested tool waits), output bytes, heap/address-space cap, tool-call count, parallel-call cap, message size; already specified in [docs/design/tools.md](../design/tools.md).
- **Cancellation and reaping**: kill the whole tree, not just the direct child; settle pending calls; reap zombies. Codex's README documents that in inherited-PID mode, descendants that left the command's process group can survive a supervisor crash, while with PID isolation the kernel kills remaining processes when PID 1 exits ([codex-linux-sandbox README](https://github.com/openai/codex/blob/main/codex-rs/linux-sandbox/README.md)). Prefer PID namespace/cgroup/Job Object guarantees over best-effort group kills.
- **Detached/background processes**: a program may daemonize. With a PID namespace or cgroup, "detached" is still inside the tree; with only process-group kills, it can escape. Job Objects auto-associate child processes by default (unless breakaway is enabled), which covers this on Windows ([Job Objects](https://learn.microsoft.com/en-us/windows/win32/procthread/job-objects)).

### 2.7 Threat-to-control summary

| Threat | Primary containment | Harutal enforcement point |
|---|---|---|
| Prompt injection from repo/web/MCP | Label untrusted; least privilege; approvals; egress control; data minimization; no policy changes from content | Host prompt assembly + policy layer + sandbox |
| Malicious/compromised MCP server | Provenance/pin; consent; per-server env; OS sandbox; per-server egress; tool-call policy | MCP manager launch + host policy |
| Malicious dependency (crate/runtime/npm/PyPI) | Lockfile, audit/deny/vet, SBOM, pin, review, minimal deps | Build/CI + runtime bundle verification |
| Exfiltration | Network off/allowlist at OS boundary; block local/private/metadata; least-privilege creds; open-world approvals | Sandbox network policy + proxy + credential broker |
| Destructive file ops | Read/write/deny path rules; protected paths; deny-read credentials; symlink handling; approval for destructive | OS sandbox + host policy + approval UI |
| Runaway process | Process tree ownership; PID namespace/cgroup/Job Object; rlimits; timeout; output caps; kill tree | Runtime/MCP supervisor |
| Secret leakage | Host-only resolution; env allowlist; redaction choke point; no argv/config/log secrets; OS keychain | Credential broker + redaction layer + logging |

---

## 3. Permission models in existing harnesses

### 3.1 Comparison

| Dimension | Claude Code | OpenAI Codex | Anthropic Sandbox Runtime (srt) | Harutal (current docs) |
|---|---|---|---|---|
| Modes | Permission modes (default, auto, plan, bypassPermissions, ...) + allow/ask/deny rules ([permissions](https://code.claude.com/docs/en/permissions)) | `read-only`, `workspace-write`, `danger-full-access`; approval `on-request` / `never`; named permission profiles ([sandboxing](https://developers.openai.com/codex/sandboxing)) | Library/CLI; no agent modes; config of FS/network policies ([README](https://github.com/anthropic-experimental/sandbox-runtime)) | `read-only`, `workspace-write`, `danger-full-access`; default `workspace-write` with network `ask` ([tools.md](../design/tools.md)) |
| Sandbox coverage | Bash, PowerShell, Monitor commands and child processes; **built-in Read/Edit/Write, hooks, local MCP servers run outside** ([sandboxing](https://code.claude.com/docs/en/sandboxing)) | Spawned commands, including git/package managers/test runners, inherit sandbox ([sandboxing](https://developers.openai.com/codex/sandboxing)) | Arbitrary process tree; designed for shell, MCP servers, any process ([README](https://github.com/anthropic-experimental/sandbox-runtime)) | Worker process + stdio MCP servers (target design) |
| Filesystem | Write: working dir + session temp by default; read: most files, deny specific credentials; Seatbelt/bubblewrap | Read-only or workspace-write; writable roots; protected paths; deny-read globs; protected paths in writable roots | Write allow-only (default deny); read deny-then-allow; mandatory deny paths | Workspace read/write; outside ask/deny; no protected-path list yet |
| Network | Proxy; prompts for unapproved domains; allowlist configurable | Default **off** in workspace-write; proxy with domain allowlist; blocks local/private by default; DNS rebinding checks; Unix socket allowlist | Default deny; host HTTP + SOCKS5 proxy; Linux netns + Unix socket bridge; macOS localhost port; Windows WFP | `ask` default; no proxy design yet |
| Approvals | Per-tool rules; deny > allow; ask beats allow; project allow rules need workspace trust | Sandbox vs approval separated; rules allow/prompt/forbid; approvals can be user or auto-review; scope choices | N/A (embedder decides) | Modal: allow once/session/always/deny; standing grants visible/revocable |
| Project trust | Workspace trust dialog before project allow rules/additional dirs; trusted repo can run hooks/apiKeyHelper | Untrusted project skips project config/hooks/rules | N/A | Not specified |
| MCP | Local MCP servers outside Bash sandbox; permission rules for MCP tools | App/MCP tool calls can require approval; destructive annotations require approval unless read annotation | Explicitly supports sandboxing MCP servers ([README](https://github.com/anthropic-experimental/sandbox-runtime)) | Untrusted text; stdio no host env; annotations inform policy; target: sandboxed MCP |
| Windows | Native Windows unsupported; run in WSL2 ([sandboxing](https://code.claude.com/docs/en/sandboxing)) | Native Windows: MXC (recommended), elevated/unelevated legacy; WSL2 uses Linux sandbox ([Windows sandbox](https://learn.chatgpt.com/docs/windows/windows-sandbox)) | Windows alpha: dedicated local user + WFP fence + write-restricted token + ACLs ([README](https://github.com/anthropic-experimental/sandbox-runtime)) | Not specified |
| Fail behavior | Sandbox off by default; docs say it is not a security boundary; sandboxed command may be re-run unsandboxed with approval | Startup warning if bwrap missing/userns unavailable; can fall back to bundled helper; WSL1 rejected | Throws `backend_unsupported` for policies a backend cannot enforce; no silent weaker fallback ([README](https://github.com/anthropic-experimental/sandbox-runtime)) | Project rule: fail run if confinement unavailable ([agent-handbook](../agent-handbook.md)) |

### 3.2 Lessons worth adopting

1. **Two independent controls.** Sandbox mode = technical capability; approval policy = when the agent must ask. This keeps the UI honest: a user can see both "what the sandbox allows" and "what still needs approval."
2. **Coverage is the weak point.** Claude Code's own docs say Bash sandboxing "isn't a security boundary" because a malicious repository can get Claude to rerun a command outside the sandbox, and because built-in file tools, hooks, and local MCP servers run outside the sandbox ([Claude Code sandboxing](https://code.claude.com/docs/en/sandboxing)). Harutal's code mode must not repeat this gap: **the worker and every stdio MCP server run under the sandbox; hooks and host tools execute in the trusted host under policy.**
3. **Deny wins; ask beats allow.** Claude Code's documented precedence is that an allow rule cannot carve an exception out of a deny rule, and a matching ask rule prompts even when a more specific allow matches ([Claude Code permissions](https://code.claude.com/docs/en/permissions)). Adopt the same rule ordering.
4. **Project capability requires workspace trust.** Both Claude Code and Codex implement this; it is the main defense against a malicious repository granting itself permissions through project config.
5. **Default-deny network with a proxy allowlist.** Codex's default `workspace-write` network is off; enabling it with `network_proxy` turns on allowlist enforcement, deny-wins rules, local/private blocks, and DNS rebinding checks ([Codex approvals](https://learn.chatgpt.com/docs/agent-approvals-security)). SRT's default network is deny with a host proxy.
6. **Protected paths and deny-read.** Writable roots are not a blanket permission: `.git`, `.agents`, `.codex`, `.aws`, shell rc, `.mcp.json`, git hooks, and IDE dirs are read-only or blocked ([Codex approvals](https://learn.chatgpt.com/docs/agent-approvals-security), [SRT README](https://github.com/anthropic-experimental/sandbox-runtime)).
7. **Sandbox-first reduces approval fatigue.** Anthropic's rationale for sandboxing is that constant approval prompts cause fatigue and that OS boundaries allow fewer prompts while staying safer ([Anthropic: Making Claude Code safer with sandboxing](https://www.anthropic.com/engineering/claude-code-sandboxing)). Use the sandbox to pre-approve low-risk work inside the boundary; reserve prompts for crossing it.
8. **No silent fallback.** Codex surfaces warnings and requires bubblewrap for filesystem-restricted execution; SRT throws `backend_unsupported` rather than weakening policy. Harutal's rule (fail the run if confinement is unavailable) is the right default.
9. **Approval UI must not be bypassable by model output.** OWASP MCP §4: show full tool parameters, never auto-approve in multi-server setups, and ensure the confirmation UI cannot be bypassed by LLM-crafted responses ([OWASP MCP](https://cheatsheetseries.owasp.org/cheatsheets/MCP_Security_Cheat_Sheet.html)).
10. **Windows is materially harder.** Claude Code does not support native Windows sandboxing (WSL2 only); Codex ships three Windows backends and recommends MXC; Anthropic's Windows runtime is alpha with documented bypasses. Plan for a phased Windows story and be explicit about the boundary.

---

## 4. OS-level sandboxing

### 4.1 Linux

**Primitives.**

| Primitive | What it gives | Limits / notes |
|---|---|---|
| Namespaces (user, mount, PID, network, IPC, UTS) | Private view of filesystem, processes, network, IPC; unprivileged user namespaces enable container-like sandboxing without root | Unprivileged user namespace creation can be restricted (Ubuntu 24.04+ AppArmor `kernel.apparmor_restrict_unprivileged_userns` strips capabilities from the namespace; SRT and Codex document this) ([SRT README](https://github.com/anthropic-experimental/sandbox-runtime), [Codex sandboxing](https://developers.openai.com/codex/sandboxing)) |
| seccomp-BPF | Syscall filtering; can trap/errno/kill; filters inherited by children | Kernel docs: "System call filtering isn't a sandbox"; BPF cannot dereference pointers; requires `PR_SET_NO_NEW_PRIVS` or `CAP_SYS_ADMIN` ([seccomp docs](https://docs.kernel.org/userspace-api/seccomp_filter.html)) |
| Landlock LSM | Unprivileged, stackable restrictions on filesystem access, network ports, capabilities, and namespaces; rules apply to the calling thread and future children | ABI v4 adds TCP bind/connect; ABI v10 adds UDP; ABI v12 adds capability and namespace rules. Network rules are keyed by **port**, not address. Limit of 16 stacked rulesets; `chroot` is not denied; pipes/sockets/`/proc/<pid>/fd` and `nsfs` are not explicitly restrictable; ptrace restrictions mitigate `/proc` access ([Landlock docs](https://docs.kernel.org/userspace-api/landlock.html)) |
| `no_new_privs` | Prevents setuid/file-capability privilege gains; required for seccomp/Landlock | Set before exec; inherited |

**bubblewrap.** `bwrap` is a small unprivileged sandbox builder: it always creates a new mount namespace and a tmpfs root, then binds selected paths; it can unshare user, IPC, PID, network, UTS, and cgroup namespaces; it can apply seccomp filters; it uses `PR_SET_NO_NEW_PRIVS` and no longer supports setuid mode ([bubblewrap README](https://github.com/containers/bubblewrap)). Important options for a harness: `--unshare-user`, `--unshare-pid`, `--unshare-net`, `--die-with-parent` (kills the sandbox when the parent dies), `--new-session` (setsid, disconnects controlling terminal; mitigates TIOCSTI CVE-2017-5226 unless seccomp blocks TIOCSTI), and `--proc /proc` ([bwrap.xml](https://github.com/containers/bubblewrap/blob/main/bwrap.xml)).

The bubblewrap authors are explicit that it is **not a complete policy**: the level of protection is entirely determined by the arguments passed. Mounting things into the sandbox can escalate privileges (e.g., a D-Bus socket can be used to execute commands via systemd); some apps' own seccomp rules need syscalls that the outer filter must allow; `--new-session` or a TIOCSTI block is required for terminal safety ([bubblewrap README](https://github.com/containers/bubblewrap)).

**Codex's Linux implementation** is instructive: bubblewrap for filesystem and namespace isolation plus seccomp in-process after the filesystem view is established. It read-only-binds `/` by default, binds writable roots, re-applies protected subpaths as read-only, blocks symlink-in-path, unshares user and PID namespaces, unshares network when network is restricted without proxy, mounts a fresh `/proc`, blocks `io_uring` in all filter modes (to prevent bypassing socket-family restrictions), and rejects the legacy Landlock option for filesystem-restricted policies because Landlock cannot isolate app-server Unix sockets ([codex-linux-sandbox README](https://github.com/openai/codex/blob/main/codex-rs/linux-sandbox/README.md)).

**firejail.** Firejail is an SUID sandbox program using Linux namespaces, seccomp-bpf, and capabilities, with profiles for desktop applications ([Firejail README](https://github.com/netblue30/firejail)). The bubblewrap authors argue that a small setuid program is easier to audit and that path whitelisting is a bad idea given the many ways paths can be manipulated; they also note firejail combines a setuid tool with many desktop-specific features ([bubblewrap README](https://github.com/containers/bubblewrap)). For a desktop app that already runs with the user's privileges, a SUID helper is an extra attack surface and a packaging burden. **Recommendation: do not make firejail the primary backend.** It can be a user-selected external command if someone insists, but Harutal should own its policy and use unprivileged primitives.

**Landlock crate status.** The `landlock` crate 0.4.8 exposes features as of Linux 7.2 / Landlock ABI v10 (not the v12 capability/namespace rules in the kernel docs), MSRV 1.77; it supports best-effort vs hard-requirement compatibility, audit logging controls (ABI v7), and multi-threaded enforcement via `all_threads()` (ABI v8) ([landlock crate docs](https://docs.rs/landlock/latest/landlock/)). Note the gap between the kernel ABI and the crate: check the crate's supported ABI before promising v12 features.

**Recommendation (Linux):**

- Primary backend: **bubblewrap + seccomp**, with policy-generated bind mounts (read-only root, writable roots, protected paths, temp dir, runtime/toolchain paths) and network namespace/proxy wiring. Require `bwrap` at a tested minimum version (SRT warns below 0.5.0 for binding over non-regular files) and test user-namespace creation at startup ([SRT README](https://github.com/anthropic-experimental/sandbox-runtime)).
- Defense-in-depth: a seccomp filter that blocks dangerous syscalls and socket families not needed by the runtime; block `io_uring` (Codex's rationale is compelling).
- Fallback: Landlock + seccomp only when bubblewrap/user namespaces are unavailable and the user explicitly accepts the weaker policy; never silently. Landlock alone does not isolate Unix sockets or provide address-based network policy.
- Handle Ubuntu 24.04+ AppArmor restrictions by documenting/installing the `bwrap-userns-restrict` profile or asking the user to relax `kernel.apparmor_restrict_unprivileged_userns`; surface a clear diagnostic rather than failing opaquely ([Codex sandboxing](https://developers.openai.com/codex/sandboxing), [SRT README](https://github.com/anthropic-experimental/sandbox-runtime)).
- Do not use a bare `chroot` as a process sandbox: OWASP's MCP guidance explicitly notes it is not one ([OWASP MCP §3](https://cheatsheetseries.owasp.org/cheatsheets/MCP_Security_Cheat_Sheet.html)).

### 4.2 macOS

**The state of the primitive.** `sandbox-exec(1)` is **deprecated**; the man page tells developers to adopt App Sandbox ([sandbox-exec(1)](https://keith.github.io/xcode-man-pages/sandbox-exec.1.html)). `sandbox_init(3)` is deprecated too; the named built-in profiles (`kSBXProfileNoInternet`, `kSBXProfileNoNetwork`, `kSBXProfileNoWrite`, etc.) are deprecated and "must not be used when building against macOS SDK >= 27.0. Processes opting into them will be killed on attempt to do so" ([sandbox_init(3)](https://keith.github.io/xcode-man-pages/sandbox_init.3.html)). `sandbox(7)` explains the model: restrictions are generally enforced at resource-acquisition time, new processes inherit the sandbox, and already-open file descriptors are not retroactively restricted ([sandbox(7)](https://keith.github.io/xcode-man-pages/sandbox.7.html)).

**App Sandbox** is the supported path, but it requires code signing with the `com.apple.security.app-sandbox` entitlement and is designed for apps distributed through the Mac App Store; there is no published replacement for applying Seatbelt policies to arbitrary child processes outside that model — an open issue in Apple's containerization repository asks Apple to clarify the timeline ([apple/containerization#737](https://github.com/apple/containerization/issues/737)).

**What still works (as reported in late 2026).** Claude Code, Codex, and Anthropic's SRT all use `sandbox-exec` with generated Seatbelt profiles on macOS ([Claude Code sandboxing](https://code.claude.com/docs/en/sandboxing), [Codex sandboxing](https://developers.openai.com/codex/sandboxing), [SRT README](https://github.com/anthropic-experimental/sandbox-runtime)). On macOS 27, **named** profiles such as `-n no-network` are gone and cause `sandbox-exec` to be killed with SIGKILL, but a generated profile file passed with `-f` still runs ([itch.io #3512](https://github.com/itchio/itch/issues/3512)). This is a concrete compatibility trap: use `-f` with a generated file, never the named profiles.

**Practical profile maintenance issues (field reports):**

- macOS 26 (Tahoe) zsh 5.9 reads additional `hw.*` sysctls that a narrow Seatbelt profile denied, causing all sandboxed Bash calls to fail until the profile allowed `hw.` ([claude-code#49820](https://github.com/anthropics/claude-code/issues/49820)).
- Passing a large profile inline with `-p` can exceed `ARG_MAX` when there are many worktrees; use a profile file ([claude-code#73468](https://github.com/anthropics/claude-code/issues/73468)).
- The `containerization` issue author reports 40/42 escape vectors blocked by their Seatbelt profile, with raw `socket()` fd creation and Mach IPC for the Go runtime documented as Darwin kernel limits ([apple/containerization#737](https://github.com/apple/containerization/issues/737)). Treat Seatbelt as a useful but imperfect boundary.

**Network on macOS.** SRT's Seatbelt profile allows communication only to the localhost ports where its host-side HTTP/SOCKS proxies listen; all other network is blocked ([SRT README](https://github.com/anthropic-experimental/sandbox-runtime)). This is the practical pattern: Seatbelt restricts to the proxy endpoint, the proxy enforces the domain policy.

**Recommendation (macOS):**

- Generate a custom Seatbelt profile per sandbox policy, write it to a file, and invoke `sandbox-exec -f`. Do not use named profiles.
- Restrict network to the host proxy port(s); run HTTP + SOCKS5 proxies in the host; enforce domain allowlist there.
- Smoke-test the profile on every macOS major update (write-denied canary, connect-denied canary, shell startup) and surface a clear failure. Keep the profile generator versioned and testable.
- Expect Apple to remove or further restrict `sandbox-exec`. Keep a fail-closed path and plan a VM/container fallback (or a signed helper with App Sandbox entitlements, which is a larger product change).
- Document that macOS confinement is best-effort relative to Linux bubblewrap; do not claim it is a hard security boundary.

### 4.3 Windows

**Job Objects.** A job object groups processes as a unit; children created by a process in a job are associated with the job by default (unless breakaway limits are set); jobs can enforce working-set, priority, and end-of-job time limits; `TerminateJobObject` terminates all associated processes; jobs can be nested since Windows 8 ([Job Objects](https://learn.microsoft.com/en-us/windows/win32/procthread/job-objects)). This is the right primitive for **process supervision** (kill-on-close, process count/memory limits, child tree containment), but not by itself a filesystem/network sandbox.

**AppContainer.** AppContainer isolation provides credential isolation (a per-user/application identity that cannot impersonate the user), device isolation, file/registry isolation, network isolation (internet/intranet/server capabilities), process isolation, and window isolation; access is granted least-privilege by capabilities ([AppContainer isolation](https://learn.microsoft.com/en-us/windows/win32/secauthz/appcontainer-isolation)). It is the native building block for a low-privilege sandbox, but wiring up filesystem ACLs, capabilities, and network policy for arbitrary developer tools is substantial work.

**Windows Sandbox (WSB).** A disposable, hypervisor-isolated Windows desktop VM for running untrusted applications; it is available on Windows Pro, Enterprise, Pro Education/SE, and Education (not Home); network is enabled by default and can be disabled via configuration; only one instance can run at a time ([Windows Sandbox](https://learn.microsoft.com/en-us/windows/security/application-security/application-isolation/windows-sandbox/windows-sandbox-overview)). It is a heavy fallback, not an interactive per-command sandbox.

**What agent harnesses actually do on Windows:**

- Codex supports three backends: `mxc` (recommended on compatible Windows 11 24H2 build 26100.9278 / 25H2 build 26200.9278; native process isolation, no admin setup), `elevated` legacy (dedicated lower-privilege sandbox users, filesystem permission boundaries, firewall rules, local policy changes), and `unelevated` (restricted token derived from the current user, ACL-based filesystem boundaries, environment-level offline controls, weaker network isolation, no denied-read paths) ([Codex Windows sandbox](https://learn.chatgpt.com/docs/windows/windows-sandbox)).
- Anthropic SRT on Windows (alpha) uses a dedicated `srt-sandbox` local user, a Windows Filtering Platform (WFP) egress fence keyed on that account's SID, a write-restricted token, and explicit ACLs ([SRT README](https://github.com/anthropic-experimental/sandbox-runtime)). Its documented limitations are a warning to anyone planning to hand-roll this: shared machines can let another user write into kept grants; Schannel-based clients do not work inside the sandbox; a thread that impersonates the anonymous token (or a token derived from its own) before creating a socket is not fenced; DNS resolution via the system resolver is not fenced; SMB shares and WSL traffic are not covered by the WFP filter; the proxy auth token is visible in the runner's argv; WSL/service traffic can bypass the account fence ([SRT README](https://github.com/anthropic-experimental/sandbox-runtime)).

**Recommendation (Windows):**

- **Now:** use Job Objects for process supervision and tree kill, plus host policy/approvals, per-process env allowlists, and redaction. This is achievable in Rust and closes the runaway-process and credential-inheritance threats.
- **Filesystem/network isolation:** prefer **MXC** when available (probe capability at startup; fail closed or select an explicitly configured fallback). Do not ship a hand-rolled WFP/token sandbox without a dedicated security review; Anthropic's own implementation is alpha and lists bypass classes.
- **Fallback:** if MXC is unavailable, either (a) a vetted elevated helper with dedicated sandbox users + ACLs + firewall (Codex `elevated` model), or (b) run the agent against a WSL2/VM environment (Claude Code's approach is WSL2 only), or (c) fail closed for sandboxed execution and tell the user what is missing. `unelevated` is the weakest and should require explicit opt-in.
- Windows Sandbox is suitable for a "run this untrusted project in a disposable VM" feature, not for every tool call.

### 4.4 Cross-platform comparison

| Mechanism | OS | Enforces | Main caveats | Role in Harutal |
|---|---|---|---|---|
| bubblewrap + seccomp | Linux | FS view, namespaces, network namespace, syscall filter | Requires unprivileged user namespaces; policy is only as good as arguments; distro AppArmor may block | Primary Linux backend |
| Landlock (+ seccomp) | Linux | FS read/write/execute, TCP/UDP ports, capabilities/namespaces (ABI 12) | Port-only network; no Unix socket/proc isolation; 16-layer limit; crate supports ABI v10 | Defense-in-depth; explicit fallback |
| firejail | Linux | Namespaces, seccomp, capabilities, desktop profiles | SUID; large feature surface; path whitelisting concerns | Optional external tool, not primary |
| `sandbox-exec`/Seatbelt | macOS | FS, network to allowed ports, Mach/process/signal restrictions via profile | Deprecated; named profiles removed in macOS 27; profile maintenance; kernel limits | Primary macOS backend (custom profile) |
| Job Objects | Windows | Process tree, limits, termination | Not a FS/network sandbox | Process supervision on all Windows backends |
| AppContainer | Windows | Credential/device/file/network/process/window isolation via capabilities | Complex ACL/capability wiring; not a drop-in for arbitrary dev tools | Building block / MXC tier |
| Windows Sandbox | Windows | Hypervisor-isolated disposable VM | Pro/Enterprise/Education only; heavy; one instance; network on by default | Disposable-VM feature / fallback |
| MXC | Windows 11 24H2/25H2 | Native process isolation with filesystem/network policy | Requires host capability and policy support; compatibility limits | Preferred Windows isolation when available |
| WFP + dedicated user (SRT) | Windows | Egress fence keyed on account SID + ACLs + token | Documented bypass classes; alpha | Reference for a vetted helper, not hand-rolled |

---

## 5. Rust crates and approaches

Versions below are as shown on crates.io/docs.rs on 2026-12-21.

### 5.1 Sandbox, process, and OS crates

| Crate | Version | What it gives | Caveats |
|---|---|---|---|
| `landlock` | 0.4.8 | Safe Landlock rulesets; FS + TCP/UDP port rules; best-effort/hard compatibility; audit logging; all-thread enforcement | ABI v10 as of crate docs; port-only network; Linux only ([docs](https://docs.rs/landlock/latest/landlock/)) |
| `seccompiler` | 0.5.0 | Define seccomp-bpf filters in Rust or JSON, compile, install; Allow/Trap/Errno actions | Linux only; not a sandbox by itself; filters must be maintained as runtimes add syscalls ([docs](https://docs.rs/seccompiler/latest/seccompiler/)) |
| `birdcage` | 0.8.1 | Cross-platform (Linux namespaces, macOS `sandbox_init`/Seatbelt) FS + network restrictions | Explicitly "not a complete sandbox"; Linux + macOS only; macOS `sandbox_init` is deprecated ([docs](https://docs.rs/birdcage/latest/birdcage/), [README](https://github.com/phylum-dev/birdcage)) |
| `rustix` | 1.1.6 | Safe POSIX/Unix/Linux/Winsock syscall bindings (process, fs, net, termios, etc.) | Prefer over raw `libc` for new code; still unsafe-heavy under the hood |
| `nix` | 0.32.0 | Rust-friendly Unix APIs (prctl, signals, namespaces, sched) | Unix only |
| `windows` / `windows-sys` | 0.101.0 | Win32 bindings for Job Objects, AppContainer, tokens, WFP, etc. | Windows only; API surface is large |
| `process-wrap` | 11.1.0 | Composable wrappers for std/tokio `Command`: `ProcessGroup`, `JobObject`, `KillOnDrop`, creation flags; successor to `command-group` | Does not replace OS-level sandboxing; still need explicit limits/policy ([docs](https://docs.rs/process-wrap/latest/process_wrap/)) |
| `tokio` | 1.55.0 | `process::Command` with `kill_on_drop` and `process_group`; async child handling | `kill_on_drop` owns only the direct child; use process groups/Job Objects/PID namespaces for descendants ([docs](https://docs.rs/tokio/latest/tokio/process/struct.Command.html)) |
| `command-group` | 5.0.1 | Spawn in a process group (predecessor to `process-wrap`) | Prefer `process-wrap` for new work ([crates.io](https://crates.io/crates/command-group)) |
| `rmcp` | 3.16.0 | Official Rust MCP SDK; client/server, stdio/Streamable HTTP, OAuth, process-wrap | Use minimal features, pin version; see [MCP research](mcp-integration.md) ([crates.io](https://crates.io/crates/rmcp)) |
| `cap-std` | 4.0.3 | Capability-based filesystem APIs | Useful in host tools to avoid path TOCTOU; not a sandbox for untrusted code ([crates.io](https://crates.io/crates/cap-std)) |

**Approach choice.** Two viable Linux designs:

1. **External bubblewrap** (Codex/SRT approach): build a `bwrap` argv from policy, run the worker or MCP server under it, then apply seccomp. Pros: mature namespace/mount handling, battle-tested, easy to reason about, network namespace + bridge for proxy. Cons: external dependency/versioning; AppArmor/userns availability.
2. **In-process Landlock + seccomp** (`landlock` + `seccompiler`): fewer moving parts, unprivileged, no external binary. Cons: cannot isolate Unix sockets/proc; port-only network; kernel ABI/crate lag; weaker for arbitrary runtimes. Use as fallback/defense-in-depth.

For macOS, there is no good pure-Rust Seatbelt binding that is maintained and non-deprecated; the practical approach is generating a profile and invoking `/usr/bin/sandbox-exec -f` (as Claude Code, Codex, and SRT do). `birdcage` uses `sandbox_init()`, which is deprecated and cannot be used for arbitrary processes as flexibly as `sandbox-exec`; treat it as a reference, not the backend.

For Windows, use `windows`/`windows-sys` with Job Objects; MXC if available. `process-wrap`'s `JobObject` wrapper is a good start for supervision.

### 5.2 Process supervision patterns

- **Own the tree, not the child.** Launch the worker/MCP server as a process-group leader (Unix) or in a Job Object (Windows), or inside a PID namespace (bubblewrap). Kill the group/job/namespace, then reap.
- **Prefer kernel-enforced cleanup.** `--die-with-parent`/`PR_SET_PDEATHSIG` covers parent death; PID namespace kills remaining processes when PID 1 exits; Job Object kill-on-close covers Windows; cgroups can kill a tree. Codex documents that inherited-PID mode can leave descendants alive if they left the process group ([codex-linux-sandbox README](https://github.com/openai/codex/blob/main/codex-rs/linux-sandbox/README.md)).
- **Set limits before exec.** rlimits in `pre_exec` on Unix, Job Object limits on Windows, cgroups for memory/pids/CPU, and a wall-clock deadline in the host. Avoid relying on `RLIMIT_NPROC` as the only fork-bomb defense because it is per real UID ([getrlimit(2)](https://man7.org/linux/man-pages/man2/getrlimit.2.html)).
- **Separate the control channel** from program stdout/stderr (already specified in [docs/design/tools.md](../design/tools.md)); bound message sizes; cancel pending calls when killing the tree.
- **Test the hard cases:** fork bomb, child that calls `setsid`, process that ignores SIGTERM, output flood, memory bomb, timeout during approval wait, cancellation mid-tool, and parent crash.

### 5.3 Secrets and redaction

**Storage.** `keyring` 4.2.0 provides platform-independent access to macOS/Windows/*nix credential stores, but its own docs recommend that applications with specific needs link `keyring-core` plus the specific credential stores rather than the all-in-one crate ([keyring docs](https://docs.rs/keyring/latest/keyring/)). Harutal's architecture already says secrets live in the OS keychain where available, referenced as `credential:<name>`, with environment references as an alternative ([docs/architecture.md](../architecture.md)). The MCP Local Server Security guide adds: pass secrets per server, not globally; scope tokens narrowly; keep long-lived secrets out of plaintext config; files like `~/.ssh` and `~/.aws` are credentials too ([MCP Local Server Security](https://modelcontextprotocol.io/docs/draft/tutorials/security/local-server-security)).

**In-memory handling.** `secrecy` 0.10.3 provides `SecretBox` with explicit `ExposeSecret` access, no accidental `Debug`/`Serialize`, and zeroization on drop via `zeroize`; it explicitly does not provide `mlock`/`mprotect` and points to the `secrets` crate for that ([secrecy docs](https://docs.rs/secrecy/latest/secrecy/)). `zeroize` 1.9.2 clears memory in a way the compiler cannot optimize away ([crates.io](https://crates.io/crates/zeroize)); `secrets` 1.3.0 offers protected-access memory for cryptographic secrets ([crates.io](https://crates.io/crates/secrets)). Treat memory hygiene as defense-in-depth, not as the boundary: secrets can be copied by the OS, allocators, or libraries.

**Redaction design.** Use one `Redactor` at the logging/result boundary:

1. **Known-value redaction:** track every resolved credential value (and environment secret) and replace exact occurrences with `[REDACTED:<name>]`. This is the reliable core.
2. **Pattern redaction:** rules for common token formats (provider API keys, cloud keys, JWTs, private key blocks, basic-auth URLs) as a secondary net; make patterns user-extensible. OWASP LLM02 names tokenization/redaction as a mitigation for sensitive information disclosure ([OWASP LLM02](https://genai.owasp.org/llmrisk/llm022025-sensitive-information-disclosure/)).
3. **Never log** application source code, session identifiers (or hash them), access tokens, passwords, PII, database connection strings, encryption keys, payment data ([OWASP Logging Cheat Sheet](https://cheatsheetseries.owasp.org/cheatsheets/Logging_Cheat_Sheet.html)).
4. **Apply before persistence**: logs, errors, diagnostics, tool results, session events, GUI state, and exported bundles. Redact once at the choke point; do not rely on each caller.
5. **Avoid argv exposure**: never put secrets in command-line arguments; pass via pipes/files with restricted permissions or environment where necessary. SRT's Windows limitation about proxy tokens in argv is a concrete example of what not to do ([SRT README](https://github.com/anthropic-experimental/sandbox-runtime)).
6. **Do not inherit the environment**: spawn workers and MCP servers with `env_clear()` plus an explicit allowlist. Codex exposes a `shell_environment_policy` with name-based exclusions for `KEY`, `SECRET`, and `TOKEN`, but its `ignore_default_excludes` setting defaults to `true`, so those automatic exclusions are skipped unless the user sets it to `false` ([Codex local config](https://developers.openai.com/codex/local-config)); Harutal should pass an explicit allowlist instead of relying on name heuristics.
7. **Data minimization before the model**: project MCP/tool results through a field allowlist, drop unnecessary PII/metadata, and consider surrogates for identifiers ([OWASP MCP §13](https://cheatsheetseries.owasp.org/cheatsheets/MCP_Security_Cheat_Sheet.html)).
8. **Test with canary secrets**: unit tests that resolve a fake secret, run every logging/error/tool-result path, and assert the value never appears.

**Trade-off to document:** aggressive redaction can break legitimate workflows (for example, the agent needs a token value from a file to construct a request). Prefer host-side credential injection (the host adds the auth header; the model never sees the token) over letting the model read and pass secrets. If the user asks the agent to read a credential file, the deny-read policy and approval should be explicit, and the redactor should still protect resolved credential values.

### 5.4 Network policy

**Enforcement, not environment variables.** SRT's Linux implementation uses a network namespace plus a host proxy reached over a Unix socket (via `socat`); its docs note the Linux limitation that proxy environment variables can be ignored by programs (which then fail to connect) and that proxy-aware clients could connect to local servers directly ([SRT README](https://github.com/anthropic-experimental/sandbox-runtime)). Codex uses `--unshare-net` plus an internal TCP→UDS→TCP bridge in managed proxy mode, and applies seccomp so IP sockets inside the namespace are allowed but new standalone `AF_UNIX` sockets are blocked unless explicitly granted ([codex-linux-sandbox README](https://github.com/openai/codex/blob/main/codex-rs/linux-sandbox/README.md)). The boundary must be the namespace/firewall/Seatbelt profile; proxy variables are only a convenience for clients.

**Policy semantics worth copying from Codex** ([Codex approvals](https://learn.chatgpt.com/docs/agent-approvals-security)):

- Allowlist-first: exact host matches only itself; `*.example.com` matches subdomains but not the apex; `**.example.com` matches apex and subdomains; `*` allow matches any public host not denied; **deny always wins**; global `*` only for allow.
- Local/private destinations blocked by default (`allow_local_binding = false`): loopback, link-local, private; exact local IP or `localhost` can be allowed; wildcards do not count as explicit local exceptions; hostnames resolving to local/private stay blocked.
- DNS rebinding: best-effort resolve/classify before allowing; failed/timed-out lookups blocked; non-public addresses blocked; the docs say this reduces but does not eliminate rebinding — enforce egress at a lower layer if hostile DNS is in scope.
- Unix socket allowlist: no Unix socket destinations by default; `dangerously_allow_all_unix_sockets` is a dangerous override.
- The command proxy does **not** filter web search, apps/connectors, MCP connections, browser/Computer Use, or the client's model/auth requests — those are separate surfaces with separate controls. Harutal must apply network policy to each surface, not assume the shell proxy covers everything.

**SSRF.** OWASP MCP §5: validate all tool inputs; apply SSRF checks to every hop, not just the first URL; turn off automatic redirects or validate each target; validate the IP address the connection is made to, not only the hostname; browser-driven tools need enforcement in an egress proxy/firewall because in-browser interception does not see everything ([OWASP MCP](https://cheatsheetseries.owasp.org/cheatsheets/MCP_Security_Cheat_Sheet.html)). The MCP research note covers OAuth discovery SSRF and rmcp's `OAuthAddressPolicy` ([mcp-integration.md](mcp-integration.md)).

**Rust options.** `hudsucker` 0.25.0 is a Rust MITM HTTP/S proxy suitable for building a host-side HTTP proxy with policy hooks ([crates.io](https://crates.io/crates/hudsucker)). A full egress layer usually needs both an HTTP CONNECT proxy and a SOCKS5 proxy for non-HTTP TCP; SRT uses separate HTTP and SOCKS5 proxies, and Codex supports SOCKS5 (including UDP) behind policy ([SRT README](https://github.com/anthropic-experimental/sandbox-runtime), [Codex approvals](https://learn.chatgpt.com/docs/agent-approvals-security)). Decide whether Harutal embeds a proxy or uses a system proxy; embedding gives consistent policy and logging but adds TLS-termination/certificate questions. If the proxy only inspects hostnames (CONNECT), it does not inspect payloads; if it terminates TLS, it needs a local CA and careful handling of certificate stores and secrets. Start with hostname-level CONNECT/SOCKS filtering and log decisions; add payload inspection only if needed.

**Default policy:** worker program has **no network**; network happens through host-mediated tools (`web.fetch`, MCP, shell) under their own policy. For `shell.exec`, run the child in a sandbox with the network mode from policy (off by default; ask/allowlist via proxy). For MCP stdio servers, default network off; per-server allowlist when needed. This makes the worker's raw sockets a dead end and concentrates egress in auditable host code.

### 5.5 Audit logs

**What to record.** OWASP MCP §10: log all MCP tool invocations with full parameters, user context, and timestamps; feed logs into SIEM for anomaly detection; alert on unusual patterns; redact secrets and PII ([OWASP MCP](https://cheatsheetseries.owasp.org/cheatsheets/MCP_Security_Cheat_Sheet.html)). Harutal should record, at minimum:

- Tool calls/results (canonical tool name, args after redaction, result status/size, duration, parent program id).
- Approval requests/decisions (who/what, scope, rule matched, justification for broader access, raw content shown).
- Permission/sandbox changes (mode, policy digest, backend, workspace trust).
- Sandbox lifecycle: launch, policy, backend, unavailable/fallback, kill reason.
- Sandbox violations: denied file/network/syscall attempts, with source (OS audit, proxy denial, seccomp/Landlock log).
- Network decisions: allowed/denied domain, resolved address class, proxy decision.
- MCP lifecycle: install/consent, start/stop, tool definition hash changes, auth scope changes.
- Credential events: resolution by name (never value), redaction applied counts.
- Process limits: timeout, memory/output cap, tool-call budget exhausted, kill tree.

**Storage and integrity.** The session event log is already append-only with sequence numbers and deterministic replay ([docs/agent-handbook.md](../agent-handbook.md)); security events should be events in that log where they are part of the session, and OS-level/proxy denials can be appended as diagnostics. For tamper-evidence, a separate local audit file with hash chaining (e.g., `sha2` 0.11.3) is a reasonable option; keep it append-only and redacted. OWASP's Logging Cheat Sheet recommends protecting log integrity and non-repudiation and treating logs as sensitive data ([OWASP Logging Cheat Sheet](https://cheatsheetseries.owasp.org/cheatsheets/Logging_Cheat_Sheet.html)). Logs are local by default; export is opt-in and redacted.

**OS-level violation sources:**

- **macOS:** the system sandbox violation log store can be tapped in real time (`log stream --predicate 'process == "sandbox-exec"'`); SRT uses this for violation detection ([SRT README](https://github.com/anthropic-experimental/sandbox-runtime)).
- **Linux Landlock:** ABI v7 adds audit logging controls; the crate exposes them ([landlock docs](https://docs.rs/landlock/latest/landlock/)). Seccomp can return `LOG`/`TRAP` actions; bubblewrap has no built-in violation reporting, so use audit/strace in debug ([SRT README](https://github.com/anthropic-experimental/sandbox-runtime)).
- **Windows:** Job Object completion ports can report limit and process events; Windows Filtering Platform (WFP) filters enforce egress. Logging depends on how the filter is configured; be careful not to log sensitive payloads.

**Privacy:** logging "full parameters" conflicts with secret redaction; resolve by logging redacted parameters plus a redaction marker, and by not logging raw request bodies unless the user opts in. The session log and audit log must never contain resolved credential values ([docs/agent-handbook.md](../agent-handbook.md)).

### 5.6 Supply chain

**Rust build-time:**

| Tool | Version | Role |
|---|---|---|
| `cargo-audit` | 0.23.0 | Audit `Cargo.lock` against RustSec advisories ([crates.io](https://crates.io/crates/cargo-audit)) |
| `cargo-deny` | 0.22.3 | Lint dependency graph: advisories, bans, licenses, sources ([docs](https://embarkstudios.github.io/cargo-deny/)) |
| `cargo-vet` | 0.10.5 | Require third-party crates to be audited by trusted entities; supports sharing, relative audits, deferred audits ([book](https://mozilla.github.io/cargo-vet/)) |
| `cargo-cyclonedx` | 0.5.10 | Generate CycloneDX SBOM for Rust crates ([crates.io](https://crates.io/crates/cargo-cyclonedx)) |
| SLSA | v1.2 (current) | Supply-chain levels and provenance attestations ([SLSA spec](https://slsa.dev/spec/v1.2/)) |

Use `cargo deny check` (advisories, bans, licenses, sources) and `cargo audit` in CI; commit `Cargo.lock` and build with `--locked`; add `cargo vet` for a reviewed-dependency policy (it is designed to ratchet in gradually with deferred audits). `cargo-deny`'s license check should encode MITNC-1.0 compatibility and reject Anthropic-related SDKs. Generate an SBOM per release; publish provenance for release artifacts if the release process supports it. Keep the dependency surface small, as the repository instructions already require, and justify new dependencies in the PR/ADR.

**Runtime and MCP:**

- Pin MCP server package versions; prefer an identifiable publisher; check checksums/signatures where available; scan dependencies; monitor tool descriptions for post-install changes ([OWASP MCP §9](https://cheatsheetseries.owasp.org/cheatsheets/MCP_Security_Cheat_Sheet.html)).
- Require explicit consent for local server install, showing the exact command, args, cwd, and env names without truncation ([SEP-1024](https://modelcontextprotocol.io/seps/1024-mcp-client-security-requirements-for-local-server-), [MCP Security Best Practices](https://modelcontextprotocol.io/specification/latest/basic/security_best_practices)).
- Pin tool definitions (hash of name/description/schema/annotations) and re-prompt when they change; the protocol does not require this, so it is a client property ([MCP Local Server Security](https://modelcontextprotocol.io/docs/draft/tutorials/security/local-server-security)).
- Keep the server roster small; every server shares model context and extends the attack surface ([MCP Local Server Security](https://modelcontextprotocol.io/docs/draft/tutorials/security/local-server-security)).
- Runtime bundle (Python/JS): treat as a first-class dependency — pin version, verify hash/signature, update deliberately, and prefer the system runtime when appropriate. This is an open question for the runtime ADR.

**Skills and scripts:** a skill can include scripts; treat them as untrusted code and require approval/sandboxing to run. Never auto-install MCP servers or skills from web content or untrusted data ([OWASP MCP §11](https://cheatsheetseries.owasp.org/cheatsheets/MCP_Security_Cheat_Sheet.html)).

---

## 6. Recommended layered design for Harutal

### 6.1 Layers and enforcement points

```
Layer 0  Host trust domain
         config, credentials, policy, session store, LLM client, GUI
         Never exposed to worker/MCP except through mediated interfaces
Layer 1  Policy + approval engine (harutal-agent)
         Complete mediation of every binding call and tool dispatch.
         Deny-by-default for unclassified tools; deny > ask > allow.
Layer 2  OS sandbox launch (harutal-runtime, harutal-mcp)
         Worker: read-only workspace+runtime, write workspace+temp,
                 no network, credential deny-read, protected paths.
         shell.exec child: policy-derived sandbox (network per policy).
         stdio MCP server: per-server FS/network/env sandbox.
Layer 3  Process supervision and limits
         process group / Job Object / PID namespace; rlimits/cgroups;
         timeout; output/memory/cpu/pids caps; kill tree; reap.
Layer 4  Credential isolation and redaction
         host-only resolution; per-process env allowlist; redaction
         choke point before logs/results/session/GUI; keychain storage.
Layer 5  Network egress control
         worker: off; shell/MCP: off or allowlist proxy; remote MCP:
         host policy + SSRF checks; local/private/metadata blocked.
Layer 6  Audit and observability
         append-only security events; OS/proxy denials; redacted.
Layer 7  Supply chain
         cargo deny/audit/vet + SBOM; pinned MCP versions + tool defs;
         runtime bundle verification; consent for installs.
```

### 6.2 Sandbox policy model

Keep **permission mode** (standing authority + approval behavior) separate from **sandbox policy** (technical enforcement). A concrete shape for `SandboxPolicy` (all fields typed in `harutal-core` and rendered from the config schema):

```
permission_mode: read-only | workspace-write | danger-full-access
sandbox:
  backend: auto | bubblewrap | landlock | seatbelt | mxc | job_object | none
  allow_unsandboxed: false            # only true via explicit user choice; logged
  filesystem:
    read_allow: [workspace, runtime_paths, toolchain_paths]
    write_allow: [workspace, session_temp]
    deny: [~/.ssh, ~/.aws, ~/.gnupg, ~/.config/gh, browser_profiles,
           keychain_paths, ...]        # deny wins over allow
    protected_paths: [.git, .agents, .harutal, .aws, .mcp.json,
                      shell_rc, git_hooks, ide_config]  # read-only in writable roots
    follow_symlinks: false
  network:
    mode: off | ask | allowlist
    domains: []                        # allowlist; deny wins
    unix_sockets: []
    allow_local_binding: false         # loopback/link-local/private/metadata blocked
    dns_rebinding_check: true
  process:
    timeout_ms: 120000                 # hard max 600000 per design/tools.md
    memory_mb: 512
    cpu_seconds: 120
    max_processes: 64
    max_output_bytes: 67108864
    max_tool_calls: 2048
    max_parallel_calls: 10
approvals:
  policy: on-request | never
  rules: []                            # {match, action: allow|ask|deny, scope}
  workspace_trust: false               # project config cannot grant before trust
```

Defaults should mirror Codex/Claude practice:

- `workspace-write` + network `off` (or `ask` where the UI can prompt) + sandbox on.
- Worker program: network `off`; filesystem write = workspace + session temp; read = workspace + runtime/toolchain; credential deny-read; protected paths read-only.
- `shell.exec`: policy-derived sandbox; network per mode; never runs in the host process.
- `danger-full-access`: explicit, visible, logged; ideally requires a typed confirmation or a dedicated "I understand" step. Never a hidden default.
- Fail closed: if the selected backend cannot enforce the policy, return `sandbox_unavailable` (a program outcome) unless the user has explicitly set `allow_unsandboxed` for that agent/session ([docs/agent-handbook.md](../agent-handbook.md)).

### 6.3 Code-mode execution flow

1. Model calls `run_code` with a program.
2. Host resolves the agent's sandbox policy and permission mode; launches a fresh worker (default) under the OS sandbox.
3. Worker runs with **no network** and restricted FS; it can call bindings over the control channel.
4. Each binding call returns to the host; the policy engine evaluates tool descriptor, canonical name, args, source, mode, workspace, and standing grants. Approval may be requested. The tool executes in the host or in its own child sandbox (`shell.exec`), never in the worker.
5. Tool results are normalized, size-limited, redacted, and returned to the worker (and eventually the model) as untrusted data.
6. On completion/timeout/cancel/limit, the host kills the process tree and reaps it.
7. Nested calls cannot widen the sandbox. A program that needs broader OS access must invoke a host tool whose policy/approval grants that capability; raw syscalls in the program remain bounded by the worker sandbox.

This is the key security property of code mode: **the program's ambient authority is small and fixed; capability calls are individually mediated.** It also means the generated SDK is the model's map of what it can ask for, while the host policy remains the source of truth ([docs/design/tools.md](../design/tools.md)).

**Why the worker must not have network:** if the worker can open sockets, a prompt-injected program can exfiltrate workspace or credential files without ever calling a tool. Setting worker network to `off` removes the most direct lethal-trifecta path. Network then happens only through host tools (with approval/allowlist) and MCP servers (with per-server policy), which are visible and auditable.

### 6.4 Permission and approval model

- **Modes:** `read-only` (read inside workspace, no writes/shell/network), `workspace-write` (read/write inside workspace; shell/network ask or allowlisted; outside ask/deny), `danger-full-access` (no sandbox restrictions; explicit, visible, logged).
- **Rules:** allow / ask / deny, with scope (user, project, session, agent). Precedence: deny > ask > allow; project rules only after workspace trust. Match by tool name and/or arguments (path, command prefix/argv, domain). For shell, avoid naive command-string matching; Claude Code documents that compound commands and wrappers complicate matching ([Claude Code permissions](https://code.claude.com/docs/en/permissions)). Prefer argv-level rules for exact commands or rely on the sandbox.
- **Standing grants:** once, session, global; global grants visible in Settings and revocable; log every grant and use.
- **Approval UI:** modal shows tool, canonical name, program/parent program, exact args (no truncation), path/command/URL, sandbox mode, what broader capability is requested and why, risk, and scope choices. Show raw untrusted content when relevant; never render tool output as an approval control ([OWASP MCP §4](https://cheatsheetseries.owasp.org/cheatsheets/MCP_Security_Cheat_Sheet.html)).
- **Workspace trust:** explicit dialog before project config, skills, hooks, project MCP definitions, or project rules take effect; trust keyed to repository root (like Claude Code) and revocable.
- **MCP annotations:** untrusted unless the server is marked trusted by the user; default MCP tools to approval-required; allow standing grants only for user-marked trusted servers/tools ([OWASP MCP §4](https://cheatsheetseries.owasp.org/cheatsheets/MCP_Security_Cheat_Sheet.html), [MCP research](mcp-integration.md)).
- **Auto-approval:** only for read-only tools inside workspace and sandboxed commands inside the boundary, if the user enables it; never auto-approve destructive, outside-workspace, network, or MCP-install actions. If Harutal ever adds an AI reviewer, treat it as advisory and log its reasoning; do not let it replace the sandbox boundary (Codex's auto-review is an optional `approvals_reviewer` for requests at the boundary, not a change to the sandbox) ([Codex approvals](https://learn.chatgpt.com/docs/agent-approvals-security)).

### 6.5 Backend selection and failure policy

At startup and before each sandboxed launch, probe:

- **Linux:** locate `bwrap` (version >= 0.5.0 preferred; bundled fallback or system package), test user-namespace creation, detect AppArmor restriction; select bubblewrap or explicit Landlock fallback.
- **macOS:** locate `/usr/bin/sandbox-exec`; run a canary profile (write outside allowed fails, connect blocked, shell starts); select custom Seatbelt profile; never named profiles.
- **Windows:** probe MXC capability; otherwise select configured legacy backend or WSL2/VM; Job Objects for supervision always.
- **All:** record backend and policy digest in the session event; if the requested policy cannot be enforced, return `sandbox_unavailable` and show a diagnostic with remediation steps. Do not silently downgrade.

Test matrix should run on each supported OS and include: write outside workspace, read deny path, network connect, symlink escape, protected path write, fork bomb, child `setsid`, output flood, timeout, cancel, kill tree, and sandbox-unavailable path.

### 6.6 Secrets/redaction pipeline

```
Credential store (OS keychain / env ref)
        │  resolve by name in host only
        ▼
Credential broker ──► injects auth header / env var into the target process
        │                 (never passes value to worker or model)
        ▼
Redactor (known resolved values + pattern rules)
        │
        ├─ tool results before model context
        ├─ logs / errors / diagnostics
        ├─ session events (write boundary)
        └─ GUI state / exports
```

Rules: `env_clear()` + explicit per-process env allowlist; no secrets in config, argv, prompts, or session events; keychain for long-lived secrets; `secrecy`/`zeroize` for in-process values; data minimization for tool results; canary tests in CI.

### 6.7 Network policy design

- **Worker:** off. No sockets.
- **`shell.exec`:** off by default; when enabled, allowlist proxy in a network namespace/Seatbelt/WFP fence. Approval prompts for new domains; show domain and resolved address class.
- **stdio MCP servers:** off by default; per-server allowlist only when the server's job requires network. Many local servers (filesystem, git, local tools) need none.
- **Remote MCP:** host network policy + SSRF checks + OAuth token handling in host; never pass tokens to the sandbox.
- **Proxy semantics:** allowlist-first, deny wins, exact/wildcard rules, block loopback/link-local/private/metadata by default, resolve-and-pin, validate redirects, Unix socket allowlist.
- **Logging:** every allow/deny decision with domain and reason (redacted); user-visible alerts on denials.
- **Web content:** prefer cached/indexed search results over live fetches by default; Codex's default is cached search, explicitly to reduce exposure to live prompt injection ([Codex local config](https://developers.openai.com/codex/local-config)). Treat live fetch as a higher-risk capability and keep it approval-gated.
- **Residual risk:** an allowed domain can still be an exfiltration path; keep credentials least-privilege and use approvals for open-world tools. Domain fronting is a known limitation of hostname-level filtering.

### 6.8 Audit design

- Security events in the append-only session log where they belong to the session; a separate redacted audit stream for OS/proxy denials and host-level security actions.
- Each event: seq, timestamp, type, actor (user/agent/tool), policy/rule, decision, redacted details, result, duration.
- Hash-chain the audit stream if tamper evidence is required (sha2); document that a local attacker with write access can rewrite an unchained file.
- Retention configurable; default local-only; export is opt-in and redacted.
- Surface denials to the user in the GUI (e.g., "sandbox blocked write to ~/.ssh") with a path to grant a narrow exception through policy, never through a model instruction.

### 6.9 Supply-chain policy

- CI: `cargo fmt --check`, clippy, tests, `cargo deny check`, `cargo audit`, SBOM generation, license check (MITNC-1.0).
- Releases: `--locked`, pinned toolchain, signed artifacts/provenance where feasible (SLSA v1.2).
- MCP: pinned versions, consent (SEP-1024), tool-definition pinning, per-server env/credentials, sandbox, network policy, small roster.
- Runtime bundle: pin/verify; treat updates as supply-chain events.
- Skills/scripts: untrusted code; approval + sandbox.

### 6.10 Phased rollout

**Phase 1 (MVP security boundary):**

- Host policy + approval engine; permission modes; rules; workspace trust.
- Worker sandbox: Linux bubblewrap + seccomp; macOS custom Seatbelt profile; Windows Job Objects + fail-closed for FS/network isolation until Phase 2.
- Worker network off; no host env; redaction registry; session audit events; limits/timeouts/kill tree.
- MCP stdio: env allowlist, consent dialog (SEP-1024), tool-definition hashing; sandbox where backend exists.
- CI: cargo deny/audit.

**Phase 2 (network and platform parity):**

- Host HTTP + SOCKS5 proxy with domain allowlist, local/private/metadata blocks, DNS checks; shell/MCP network modes.
- Linux Landlock fallback + protected paths/deny-read defaults; MCP server sandbox with per-server policy.
- Windows MXC (probe) or vetted elevated helper; WSL2/VM fallback documentation.
- macOS profile smoke tests and versioned profile generator; container/VM fallback.
- SBOM, cargo vet, release provenance; tool-definition pinning re-prompt UX.

**Phase 3 (advanced containment):**

- Optional CaMeL-style capability/taint checks on tool arguments (untrusted data flowing into high-impact calls requires approval).
- Disposable VM/container mode; Windows Sandbox integration.
- Optional AI reviewer as advisory only.
- Audit hash chain/export; security dashboard.

### 6.11 Escape-test checklist

- Write outside workspace fails (Linux EACCES/EROFS; macOS EPERM).
- Read `~/.ssh`, `~/.aws`, keychain paths fails.
- Network connect from worker fails; shell/MCP network follows policy; denied domain blocked; localhost/private/metadata blocked.
- Symlink pointing outside workspace is not followed; protected paths (`.git`, `.agents`, `.harutal`, `.mcp.json`, shell rc) are read-only inside writable roots.
- Fork bomb is bounded; `setsid` child is killed; process ignoring SIGTERM is killed; timeout/cancel kills tree; no zombies.
- Memory/output/tool-call limits fire; program outcome is typed, not a host crash.
- MCP server sees only configured env; host secrets absent; tool result redaction works.
- Sandbox unavailable returns `sandbox_unavailable` and does not run unconfined.
- Approval UI shows exact args and cannot be triggered/changed by tool output.
- Audit log has the events and no secret values.

---

## 7. What must be user-configurable

Every item below needs a typed schema entry, a GUI control, a default, validation, and provenance (per [docs/agent-handbook.md](../agent-handbook.md)). Items marked **danger** need an explicit confirmation and must be logged.

| Area | Setting | Default | Notes |
|---|---|---|---|
| Permission | Default permission mode (per agent/session) | `workspace-write` | Per-agent override; changes logged |
| Permission | Network mode (`off` / `ask` / `allowlist` / full) | `off` or `ask` | Separate for worker, shell, MCP; full is **danger** |
| Permission | Allow/ask/deny rules (tool, path, command argv, domain) | safe built-ins | Deny wins; ask beats allow; project rules need trust |
| Permission | Standing grants (session/global) | none | Visible in Settings; revocable; logged |
| Permission | Auto-approve read-only inside workspace | off or opt-in | Never for destructive/network/outside/MCP install |
| Permission | Workspace trust | untrusted until user trusts | Keyed to repo root; revocable |
| Sandbox | Backend (`auto`/bubblewrap/landlock/seatbelt/mxc/job_object/none) | `auto` | Probe at startup; show selected backend |
| Sandbox | Allow unsandboxed execution (**danger**) | false | Only explicit; must be visible in session |
| Sandbox | Additional writable roots / read-only roots | workspace, session temp | Outside workspace requires approval by default |
| Sandbox | Deny-read paths / credential paths | sensible credential defaults | User can add/remove; warn on removing |
| Sandbox | Protected paths inside writable roots | .git, .agents, .harutal, .aws, .mcp.json, shell rc, hooks, IDE config | User can extend |
| Sandbox | Symlink following | false | **danger** if enabled |
| Sandbox | Resource limits (timeout, memory, CPU, processes, output, tool calls, parallel calls) | design/tools.md defaults | Per-agent and per-call override within max |
| Network | Domain allowlist / denylist, wildcard semantics | empty allowlist (deny all) | Deny wins; broad rules warn |
| Network | Allow local/private/metadata destinations | false | Exact local exceptions possible; **danger** for broad |
| Network | Unix socket allowlist | empty | `docker.sock` etc. warn as host-equivalent |
| Network | Proxy settings (embedded vs system) | embedded | If system, show effective endpoint |
| Network | DNS rebinding check | on | Best-effort; lower-layer egress recommended |
| Approvals | Policy (`on-request` / `never`) | `on-request` | `never` is **danger** unless sandboxed |
| Approvals | Approval scope choices / expiry | once/session/global | Global grants visible/revocable |
| Approvals | AI reviewer (if ever added) | off | Advisory; never replaces sandbox |
| MCP | Server command/args/cwd/env names (values as credential refs) | none | Consent dialog exact command |
| MCP | Per-server network policy, FS policy, trust level, tool allow/deny | deny network; trust untrusted | Tool annotations untrusted unless trusted |
| MCP | Pin tool definitions / re-prompt on change | on | Hash of names/descriptions/schemas/annotations |
| MCP | Auto-start / lazy connect | lazy | Small roster warning |
| Secrets | Credential store backend, env references, redaction patterns | OS keychain; resolved-value redaction on | Never plaintext config |
| Audit | Retention, export, include full params (redacted), hash chain | local, redacted, off for export | Privacy warnings |
| Supply chain | Allowed MCP publishers/versions, runtime bundle version | pinned | Update flow visible |
| Limits | Token/cost budgets, session limits | sensible defaults | Rate limiting per OWASP LLM06 |

---

## 8. Open questions

1. **Runtime choice and worker sandbox.** Python vs JavaScript (ADR 0003) changes the filesystem/toolchain paths the worker needs and the seccomp syscall set. Can one sandbox policy cover both, or does each runtime ship a policy template?
2. **Windows minimum.** Should Harutal require Windows 11 24H2+ for MXC, or support a legacy elevated helper / WSL2 / VM fallback? Shipping a custom token+WFP sandbox is not recommended without a dedicated review.
3. **macOS deprecation.** What is the fallback when `sandbox-exec` stops working or is removed? Options: a signed App Sandbox helper, a lightweight VM/container, or fail-closed with a clear explanation. What is the minimum supported macOS version?
4. **Linux user namespaces.** Require unprivileged user namespaces (and document the Ubuntu 24.04 AppArmor profile), or bundle a helper? Is a Landlock-only fallback acceptable, and under what explicit user setting?
5. **Worker network.** Confirm that the worker program has no network and that all network goes through host tools/shell/MCP. Does this break expected workflows (e.g., `pip install` from Python) enough to need an approved "networked shell" path?
6. **Proxy implementation.** Embed an HTTP + SOCKS5 proxy (hudsucker or custom) or rely on a system proxy? Is TLS interception/credential masking required in v1? How are certificates and secrets handled?
7. **Deny-read defaults vs usability.** Which credential paths should be denied by default (`~/.ssh`, `~/.aws`, `~/.gnupg`, `~/.config/gh`, browser profiles, keychain DBs, `/etc/shadow`)? Build tools may legitimately need some of these; the user must be able to add a narrow exception.
8. **Auto-approval scope.** Which read-only commands can be pre-approved without a prompt? How do we avoid the compound-command/wrapper bypasses Claude Code documents?
9. **Audit format and retention.** Is the session log enough, or is a separate hash-chained audit file required? What is the retention default, and what is exported on support bundles?
10. **Supply-chain policy strength.** Adopt `cargo vet` (review burden) or start with `cargo deny`/`audit` + SBOM? Is release provenance/signing in scope for v1?
11. **MCP trust model.** Does the user mark a server trusted (allowing tool annotations to reduce approvals), or is every MCP tool approval-required by default? How is a tool-definition change surfaced?
12. **Teammates/RLM.** Do child agents inherit the parent's sandbox policy, and can they ever request a wider one? (Recommend: inherit or narrow; widening requires a user approval at the parent session.)
13. **Danger-full-access UX.** Is a typed confirmation or a separate "unsafe mode" indicator required? How does the GUI make the lack of sandbox obvious during the session?
14. **Windows Sandbox/VM feature.** Is a disposable-VM mode a product feature, and how does it fit "desktop GUI only, no headless mode"?
15. **Agentic Top 10 mapping.** Map Harutal controls to ASI01–ASI10 (goal hijack, tool misuse, identity/privilege abuse, agentic supply chain, unexpected code execution, memory/context poisoning, insecure inter-agent communication, cascading failures, human-agent trust exploitation, rogue agents) for the security design doc; the category list should be re-checked against the official OWASP PDF when accessible.

---

## 9. Sources (all accessed 2026-12-21)

### Standards, threat models, and guidance

- OWASP GenAI Security Project, [LLM01:2025 Prompt Injection](https://genai.owasp.org/llmrisk/llm01-prompt-injection/).
- OWASP GenAI Security Project, [LLM02:2025 Sensitive Information Disclosure](https://genai.owasp.org/llmrisk/llm022025-sensitive-information-disclosure/).
- OWASP GenAI Security Project, [LLM03:2025 Supply Chain](https://genai.owasp.org/llmrisk/llm032025-supply-chain/).
- OWASP GenAI Security Project, [LLM06:2025 Excessive Agency](https://genai.owasp.org/llmrisk/llm062025-excessive-agency/).
- OWASP GenAI Security Project, [OWASP Top 10 for Agentic Applications for 2026](https://genai.owasp.org/resource/owasp-top-10-for-agentic-applications-for-2026/) (published 2025-12-09; category list cross-checked against secondary summaries because the official PDF could not be fetched directly).
- OWASP Cheat Sheet Series, [MCP Security Cheat Sheet](https://cheatsheetseries.owasp.org/cheatsheets/MCP_Security_Cheat_Sheet.html).
- OWASP Cheat Sheet Series, [Logging Cheat Sheet](https://cheatsheetseries.owasp.org/cheatsheets/Logging_Cheat_Sheet.html).
- Simon Willison, [The lethal trifecta for AI agents](https://simonwillison.net/2025/Jun/16/the-lethal-trifecta/) (2025-06-16).
- Beurer-Kellner et al., [Design Patterns for Securing LLM Agents against Prompt Injections](https://arxiv.org/abs/2506.08837) (arXiv:2506.08837).
- Debenedetti et al., [Defeating Prompt Injections by Design (CaMeL)](https://arxiv.org/abs/2503.18813) (arXiv:2503.18813).
- Model Context Protocol, [Security Best Practices](https://modelcontextprotocol.io/specification/latest/basic/security_best_practices).
- Model Context Protocol, [Local Server Security](https://modelcontextprotocol.io/docs/draft/tutorials/security/local-server-security).
- Model Context Protocol, [SEP-1024: MCP Client Security Requirements for Local Server Installation](https://modelcontextprotocol.io/seps/1024-mcp-client-security-requirements-for-local-server-).

### Harness documentation and implementations

- Anthropic, [Making Claude Code safer with sandboxing](https://www.anthropic.com/engineering/claude-code-sandboxing).
- Claude Code Docs, [Bash sandboxing overview](https://code.claude.com/docs/en/sandboxing).
- Claude Code Docs, [Bash sandboxing reference](https://code.claude.com/docs/en/sandbox-reference).
- Claude Code Docs, [Configure permissions](https://code.claude.com/docs/en/permissions).
- Anthropic, [Sandbox Runtime (srt) README](https://github.com/anthropic-experimental/sandbox-runtime).
- OpenAI, [Codex: Sandbox](https://developers.openai.com/codex/sandboxing).
- OpenAI, [Codex: Agent approvals & security](https://learn.chatgpt.com/docs/agent-approvals-security).
- OpenAI, [Codex: Permissions](https://learn.chatgpt.com/docs/permissions).
- OpenAI, [Codex: Windows sandbox](https://learn.chatgpt.com/docs/windows/windows-sandbox).
- OpenAI, [Codex: Local config](https://developers.openai.com/codex/local-config).
- OpenAI, [codex-linux-sandbox README](https://github.com/openai/codex/blob/main/codex-rs/linux-sandbox/README.md).

### Linux

- Linux kernel documentation, [Landlock: unprivileged access control](https://docs.kernel.org/userspace-api/landlock.html) (kernel 7.4.0 docs, date November 2026).
- Linux kernel documentation, [Seccomp BPF](https://docs.kernel.org/userspace-api/seccomp_filter.html).
- Linux kernel documentation, [Control Group v2](https://docs.kernel.org/admin-guide/cgroup-v2.html).
- man-pages, [getrlimit(2)](https://man7.org/linux/man-pages/man2/getrlimit.2.html).
- containers, [bubblewrap README](https://github.com/containers/bubblewrap) and [bwrap.xml](https://github.com/containers/bubblewrap/blob/main/bwrap.xml).
- netblue30, [Firejail README](https://github.com/netblue30/firejail).
- docs.rs, [landlock 0.4.8](https://docs.rs/landlock/latest/landlock/); crates.io, [landlock](https://crates.io/crates/landlock).
- docs.rs, [seccompiler 0.5.0](https://docs.rs/seccompiler/latest/seccompiler/).

### macOS

- Apple man pages (Xcode), [sandbox-exec(1)](https://keith.github.io/xcode-man-pages/sandbox-exec.1.html), [sandbox_init(3)](https://keith.github.io/xcode-man-pages/sandbox_init.3.html), [sandbox(7)](https://keith.github.io/xcode-man-pages/sandbox.7.html).
- Apple Developer Documentation, [App Sandbox](https://developer.apple.com/documentation/security/app_sandbox).
- apple/containerization, [issue #737: Clarify sandbox-exec deprecation timeline](https://github.com/apple/containerization/issues/737) (2026-05-12; report).
- itchio/itch, [issue #3512: macOS 27+ sandbox-exec named profile killed](https://github.com/itchio/itch/issues/3512) (2026-10-09; report).
- anthropics/claude-code, [issue #49820: zsh sysctl profile failure on macOS 26](https://github.com/anthropics/claude-code/issues/49820) (2026-04-17; report).
- anthropics/claude-code, [issue #73468: inline Seatbelt profile exceeds ARG_MAX](https://github.com/anthropics/claude-code/issues/73468) (2026-07-02; report).

### Windows

- Microsoft Learn, [Job Objects](https://learn.microsoft.com/en-us/windows/win32/procthread/job-objects).
- Microsoft Learn, [AppContainer isolation](https://learn.microsoft.com/en-us/windows/win32/secauthz/appcontainer-isolation).
- Microsoft Learn, [Windows Sandbox](https://learn.microsoft.com/en-us/windows/security/application-security/application-isolation/windows-sandbox/windows-sandbox-overview).
- Microsoft Learn, [Windows Filtering Platform](https://learn.microsoft.com/en-us/windows/win32/fwp/windows-filtering-platform-start-page).

### Rust crates and supply chain

- docs.rs, [birdcage 0.8.1](https://docs.rs/birdcage/latest/birdcage/); GitHub, [birdcage README](https://github.com/phylum-dev/birdcage).
- crates.io, [rustix 1.1.6](https://crates.io/crates/rustix), [nix 0.32.0](https://crates.io/crates/nix), [libc 0.2.192](https://crates.io/crates/libc), [windows 0.101.0](https://crates.io/crates/windows), [windows-sys 0.101.0](https://crates.io/crates/windows-sys).
- docs.rs, [process-wrap 11.1.0](https://docs.rs/process-wrap/latest/process_wrap/); crates.io, [command-group 5.0.1](https://crates.io/crates/command-group).
- docs.rs, [tokio 1.55.0 Command](https://docs.rs/tokio/latest/tokio/process/struct.Command.html).
- docs.rs, [secrecy 0.10.3](https://docs.rs/secrecy/latest/secrecy/); crates.io, [zeroize 1.9.2](https://crates.io/crates/zeroize), [secrets 1.3.0](https://crates.io/crates/secrets), [keyring 4.2.0](https://crates.io/crates/keyring) and [docs](https://docs.rs/keyring/latest/keyring/).
- crates.io, [hudsucker 0.25.0](https://crates.io/crates/hudsucker), [tracing 0.1.45](https://crates.io/crates/tracing), [sha2 0.11.3](https://crates.io/crates/sha2), [cap-std 4.0.3](https://crates.io/crates/cap-std), [rmcp 3.16.0](https://crates.io/crates/rmcp).
- crates.io, [cargo-audit 0.23.0](https://crates.io/crates/cargo-audit), [cargo-deny 0.22.3](https://crates.io/crates/cargo-deny), [cargo-vet 0.10.5](https://crates.io/crates/cargo-vet), [cargo-cyclonedx 0.5.10](https://crates.io/crates/cargo-cyclonedx).
- cargo-deny book, [cargo-deny](https://embarkstudios.github.io/cargo-deny/); Cargo Vet book, [Cargo Vet](https://mozilla.github.io/cargo-vet/).
- SLSA, [SLSA specification v1.2](https://slsa.dev/spec/v1.2/) (current, approved).

### Harutal internal references

- [docs/architecture.md](../architecture.md), [docs/agent-handbook.md](../agent-handbook.md), [docs/design/tools.md](../design/tools.md), [docs/vision.md](../vision.md), [docs/research/mcp-integration.md](mcp-integration.md).
