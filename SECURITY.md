# Security

Harutal executes model-written Python and host tools. In v1 there is no MCP, web, memory, skill, plugin, or media service; treat every workspace file, tool output, `AGENTS.md` instruction, and model output as untrusted input within the v1 boundary.

## Reporting a vulnerability

Do not open a public issue for a vulnerability. Contact the maintainers privately (for example through the repository's security advisory channel) with:

- a description of the issue and affected version/commit,
- reproduction steps or a proof of concept,
- the impact and any suggested fix,
- whether the issue is already public.

We will acknowledge, investigate, and coordinate disclosure. Please do not include real credentials or private data in a report.

## Security model

See [docs/design/security.md](docs/design/security.md) and [ADR 0017](docs/adr/0017-v1-bootstrap-scope.md). The full target (OS sandboxing, network policy, MCP/plugin controls, audit) is deferred in [ADR 0008](docs/adr/0008-security-and-sandboxing.md) and is not a v1 promise.

Key v1 properties:

- The host process owns credentials, policy, approvals, and session writes. The Monty worker has no ambient host filesystem, process, or network access; only generated host-tool bindings reach tools.
- File tools are confined to the workspace by default with symlink-escape checks and protected `.git` writes; permission modes are `read-only`, `workspace-write` (default), and `danger-full-access`.
- `shell.exec` requires explicit approval in `workspace-write` and runs as the user with a minimal environment and no OS sandbox in v1. Approved shell commands can access the host user's files and network; `danger-full-access` removes approvals and is explicit, visible, and logged.
- Secrets live only in the OS keychain (`credential:<name>`) or explicit `env:<VAR>` references; an unavailable keychain is an error with no plaintext fallback. Resolved values are redacted from logs, session events, errors, and tool results.
- There is no OS process sandbox, network proxy, MCP, plugin/hook execution, web fetching, or media helper in v1.

## Supported versions

No releases exist yet. Security fixes will be applied to the current main branch and the latest release once releases begin.
