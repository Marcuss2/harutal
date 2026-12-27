# ADR-0021: Credential fallback when the OS keychain is unavailable

- **Status:** Accepted
- **Date:** 2026-12-23
- **Deciders:** Harutal maintainers
- **Amends:** [ADR 0005](0005-config-and-home-layout.md), [ADR 0017](0017-v1-bootstrap-scope.md)
- **Amended by:** [ADR 0027](0027-compaction-stateful-shell-credentials-corrections.md) — stale-store cleanup, latest-write-wins fallback entry, and mode-at-open temp files
- **Related:** [design/security.md](../design/security.md), [design/skills-and-config.md](../design/skills-and-config.md)

## Context

ADR 0005 made the OS keychain the only persistent credential store and treated an unavailable keychain as a typed error. Not all Linux environments provide a keychain/Secret Service backend, so that rule blocks users from saving model API credentials in Harutal. The rule should allow a file-based fallback without putting secrets in `config.toml`, logs, or session events, and without silent environment fallbacks.

## Decision

- **Primary store remains the OS keychain.** The OS keychain (service `harutal`, account `<name>`) is the preferred store; a present fallback-file entry is a latest-write override until a later keychain save removes it (see Resolution and writes). Explicit `env:<VAR>` references remain an intentional separate source; never fall back automatically to environment variables.
- **Fallback store: a user-only credentials file.** Saves that cannot use the keychain write to `$XDG_DATA_HOME/harutal/credentials.toml` (default `~/.local/share/harutal/credentials.toml`). The file is host-owned, contains a mandatory `version = 1` and a `[credentials]` table mapping names to secret strings, and is created/rewritten atomically with mode `0600`. Temp files are opened with `OpenOptionsExt::mode(0o600)` and `O_CREAT|O_EXCL` at creation time (never default umask + `chmod`), fsynced, renamed, and followed by a directory fsync. Existing files with group/other permissions or symlink paths are refused with a typed error; Harutal never writes secrets to `config.toml` or any project file.
- **Resolution and writes.** For `credential:<name>`, a present fallback-file entry is the most recent explicit save and is used (source `file`); otherwise use the OS keychain entry; if neither exists, a typed credential error. GUI saves write to the OS keychain when usable, otherwise to the fallback file; a keychain write failure may fall back to the file only if the file write succeeds. A successful keychain save deletes any same-name fallback-file entry; cleanup failure is reported to the user and retried on the next save. A fallback-file save cannot delete an unreachable keychain entry, so that file entry stays authoritative until a later keychain save removes it. Clearing a credential removes Harutal-owned entries from both stores. The GUI shows the effective source (`keychain`, `file`, or `env`) and the file path when applicable.
- **Explicit warning.** Using the fallback file is never silent: Settings and the credential row label it as an unencrypted local file protected by user-only permissions, warn when the keychain is unavailable, and state that processes running as the user (and root) can read it. Users who need stronger protection should use an OS keychain or explicit `env:<VAR>`. Redaction still applies to resolved values in logs, errors, tool results, and session events.
- **Host-only file.** Harutal's file tools must deny reading or writing the credentials file even if a path were otherwise allowed; it is not exposed to Monty or as a tool input. Without an OS sandbox in v1, an approved shell command still runs as the user and can technically access user files; the GUI warning states this limitation.
- **No plaintext in config; no legacy `secrets/` directory.** The fallback is one explicitly named, permission-checked credentials file under Data, not an arbitrary secrets folder.
- **API-key-first GUI and derived env-var opt-in (amended 2026-12-27).** Because v1 OpenAI-compatible providers authenticate exclusively with API keys, the Settings GUI hides raw `credential:<name>` / `env:<VAR>` syntax and shows a direct write-only API key input (saved under `credential:<provider_id>`) together with an explicit "Use environment variable" checkbox that displays the deterministically derived variable name `<PROVIDER_ID_UPPER_SNAKE>_API_KEY` (e.g. `fireworks-nexus` → `FIREWORKS_NEXUS_API_KEY`). Checking the box writes `env:<DERIVED_VAR>` to `config.toml`; unchecking writes `credential:<provider_id>`. Existing custom `env:<VAR>` entries in `config.toml` remain honored on load, and Harutal still never falls back automatically to environment variables.

## Consequences

- Harutal works on Linux desktops without Secret Service/KWallet. Credentials saved there are protected only by user-account permissions and filesystem access controls.
- Tests must cover keychain-unavailable fallback, file permissions/`0600`-at-open, atomic write, keychain save cleanup of the fallback entry, fallback-entry precedence over a stale keychain entry, cleanup-failure reporting, explicit env refs, source provenance, and redaction.
- The fallback file becomes part of the XDG Data layout and must be included in documentation/backups guidance and security warnings.

## Alternatives considered

| Alternative | Why not chosen |
|---|---|
| Keep keychain-only (ADR 0005) | Blocks users on systems without a keychain backend. |
| Require `env:<VAR>` only | Works but forces shell/profile setup for every user; GUI credential entry would not function. |
| Store secrets in `config.toml` | Violates the config/secret separation and complicates redaction/backups. |
| Passphrase-encrypted local vault | Stronger at rest but adds unlock UX and crypto storage design; can be added later if needed. |
| Silent fallback to environment variables | Hidden credential source and accidental use of unrelated environment variables. |
| Keep keychain precedence when a newer fallback-file save exists | Serves a stale keychain value after a save while the keychain was locked; latest-write-wins avoids silent stale use. |

## References

- [ADR 0005](0005-config-and-home-layout.md), [ADR 0017](0017-v1-bootstrap-scope.md), [ADR 0027](0027-compaction-stateful-shell-credentials-corrections.md)
- [design/security.md](../design/security.md), [design/skills-and-config.md](../design/skills-and-config.md)
