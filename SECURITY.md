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
- Secrets stay out of `config.toml`, logs, session events, errors, rendered output, and tool results; resolved values are redacted. Persistent credentials are referenced as `credential:<name>` and resolved host-side. The OS keychain (`service = "harutal"`, account `<name>`) is the preferred store. Resolution uses a present entry in the host-owned unencrypted fallback file `$XDG_DATA_HOME/harutal/credentials.toml` (default `~/.local/share/harutal/credentials.toml`; TOML `version = 1` with a `[credentials]` table, mode `0600`, symlinks and group/other permissions refused, written atomically with temp files opened `0600`) first, because it is the latest explicit save; otherwise it uses the keychain entry; if neither store holds the entry, resolution is a typed error. A fallback-file entry takes precedence over a stale keychain entry until a later successful keychain save removes it. Saves try the keychain first and fall back to the file only when the keychain is unavailable, unsupported, or fails and the file write succeeds. Explicit `env:<VAR>` references are a separate intentional source; there is no automatic environment fallback.
- The fallback file is unencrypted and protected only by user-account permissions, so processes running as the user (and root) can read it. Settings shows the effective source (`keychain`, `file`, or `env`), the fallback path, a host-generated masked preview, and warnings whenever the file is used; after a save it reports whether the destination was the keychain or the fallback file and surfaces any failure to clean a stale fallback entry (retried on the next save). A successful keychain save deletes any same-name fallback entry; a fallback save cannot delete an unreachable keychain entry, and switching a provider to `env:<VAR>` does not delete an older stored key. Clearing a credential removes Harutal-owned entries from both stores. File tools are denied access to the credentials file, though without an OS sandbox an approved shell command running as the user can still read user files.
- There is no OS process sandbox, network proxy, MCP, plugin/hook execution, web fetching, or media helper in v1.

## Supported versions

No releases exist yet. Security fixes will be applied to the current main branch and the latest release once releases begin.
