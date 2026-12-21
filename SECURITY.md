# Security

Harutal executes model-written code and connects to MCP servers. Treat every workspace, web page, MCP server, skill, and model output as untrusted input.

## Reporting a vulnerability

Do not open a public issue for a vulnerability. Contact the maintainers privately (for example through the repository's security advisory channel) with:

- a description of the issue and affected version/commit,
- reproduction steps or a proof of concept,
- the impact and any suggested fix,
- whether the issue is already public.

We will acknowledge, investigate, and coordinate disclosure. Please do not include real credentials or private data in a report.

## Security model

See [docs/design/security.md](docs/design/security.md) and [ADR 0008](docs/adr/0008-security-and-sandboxing.md). Key properties:

- The host process owns credentials, policy, and session writes; code workers and stdio MCP servers are untrusted and run under an OS sandbox.
- The code worker has no network; host tools and shell/MCP egress are policy-gated.
- Permission modes and sandbox policy are separate; deny wins over ask, ask beats allow.
- Sandbox unavailability fails closed; `danger-full-access` is explicit, visible, and logged.
- Secrets never enter config, logs, session events, tool results, or the sandbox environment; a redaction choke point runs at every write boundary.
- MCP tool metadata and annotations are untrusted; definitions are pinned and re-approved on change.

## Supported versions

No releases exist yet. Security fixes will be applied to the current main branch and the latest release once releases begin.
