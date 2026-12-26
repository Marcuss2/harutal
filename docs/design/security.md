# Security and permissions (v1)

This describes the v1 boundary in [ADR 0017](../adr/0017-v1-bootstrap-scope.md), amended by [ADR 0018](../adr/0018-v1-image-input.md) for image input, [ADR 0021](../adr/0021-credential-fallback.md) for credential fallback, [ADR 0026](../adr/0026-stateful-responses.md) for opt-in stateful Responses retention, and [ADR 0027](../adr/0027-compaction-stateful-shell-credentials-corrections.md) for shell, approval, and credential corrections. The full target (OS sandbox backends, network proxy, audit stream, hooks/plugins, MCP, multi-platform hardening) is in [ADR 0008](../adr/0008-security-and-sandboxing.md) and is post-v1.

## Trust model

- **Host process (trusted):** holds policy, permissions, credentials, session writes, approvals, and GUI state.
- **Model output (untrusted):** model-written Python and tool arguments are untrusted input. They cannot change policy or render approval UI.
- **Monty runtime worker (confined language sandbox):** no ambient host filesystem, process, or network access; only host-mediated bindings reach tools. It runs in a child process for crash isolation and receives no host environment or credentials.
- **Repository/tool output (untrusted data):** file contents, shell output, and project `AGENTS.md` guidance may contain prompt injection. `AGENTS.md` is explicit project guidance; everything else is data. None can modify policy or approvals.
- **Image attachments (untrusted data):** user-selected images are bounded local files validated by the host. They are data for the model, never instructions or code, and cannot alter policy, approvals, or tool results.
- **Provider-side response state (stateful Responses, opt-in):** opaque provider state retained under the provider's policy is a performance layer, never authority. The local append-only log remains the source of truth; chain ids are origin-bound; the mode is explicit with a visible retention caveat; stateless mode remains available for privacy/ZDR-sensitive work (ADR 0026).
- **Shell child processes (approved, otherwise unconfined):** in v1 `shell.exec` runs as the user under the same OS account, with no OS sandbox; the user's explicit approval is the boundary. This is a documented v1 limitation, not a hidden promise.
- **No other untrusted services in v1:** no MCP, plugins/hooks, web tools, audio/video media helpers, skills, memory tools, or background agents run.

## Permission modes

| Mode | Read in workspace | Write in workspace | `shell.exec` | Outside workspace |
|---|---|---|---|---|
| `read-only` | allow | deny | deny | deny |
| `workspace-write` (default) | allow | allow | ask | ask |
| `danger-full-access` | allow | allow | allow | allow |

- Default mode is `workspace-write`. Mode is shown in the session header and can be changed in Settings; changes apply to the next tool call. `danger-full-access` requires an explicit confirmation and a persistent visible indicator; the change is logged.
- Deny always wins. A policy decision and its reason are logged before a tool runs.

## Path policy

- The workspace root is canonicalized when opened. Every path argument is resolved relative to the workspace and canonicalized; `..` components are handled before resolution and symlinks are resolved before the containment check (symlink escapes are rejected).
- Inside the workspace, read tools are allowed in all modes; write tools are allowed in `workspace-write`/`danger-full-access` and denied in `read-only`.
- Writes to `.git` internals are denied by default in all modes. Reads are allowed. The host-owned fallback credentials file (`$XDG_DATA_HOME/harutal/credentials.toml`) is protected from file-tool reads and writes even when a path would otherwise be allowed; other protected paths are post-v1.
- Outside-workspace reads/writes require an approval in `workspace-write` (Allow once / Allow for session / Deny), are denied in `read-only`, and allowed in `danger-full-access`.
- File writes use temp-file + rename in the same directory where possible so a crash does not leave a partial file; the session log records the tool call and result.

## Image attachments

- **Validation:** the host accepts only PNG, JPEG, and WebP identified by magic bytes and valid dimensions; SVG, GIF, remote URLs, malformed files, images above 40,000,000 pixels, and limit violations are rejected with typed errors. Image files are never executed; metadata is not interpreted.
- **Bounded handling:** byte/count limits (`[limits]`) bound storage and requests; preview decoding is bounded and cancellable; raw image bytes never enter the Monty runtime or shell environment. Missing or corrupt session blobs are typed errors and visible placeholders, never silently skipped.
- **Storage and egress:** raw bytes live only in per-session `blobs/<sha256>` (immutable, unencrypted local files); session events store only metadata references. Images are sent as inline base64 to the configured provider only when the user sends a message, and the GUI warns that they leave the device. No remote image fetch, provider Files upload, or image tool exists in v1.
- **Redaction limits:** secret redaction covers text; it does not inspect image pixels. The composer warns users not to put secrets in screenshots. Stop cancels pending image decode/send/request work.

## Provider-side state (stateful Responses)

- Stateful Responses is an explicit per-provider setting (`response_state = "stateful"` with `api = "responses"`). Since ADR 0031 the default is `autodetect`, which starts stateful and falls back to stateless after one detected chain rejection, caching only provider id, base URL, api, resolved state, and a timestamp in `$XDG_CACHE_HOME/harutal/response_state.json` (no prompts, responses, or secrets); `stateless` remains the explicit zero-provider-state choice. Enabling it stores response state provider-side (for example, OpenAI's default retention window) and sends `store: true` with `previous_response_id`. The GUI shows a persistent stateful indicator and the retention/privacy warning; stateless remains available for ZDR/privacy-sensitive work.
- Harutal keeps the full append-only local history as the source of truth and never uses provider-side compaction or Conversations. Chain ids are origin-bound and never sent to another provider/base URL/model/protocol. The chain tip advances only after a completed, accepted response, never on incomplete/failed/cancelled/Stop streams. Any compaction/history edit, configuration change, manual reset, restart without usable chain state, or chain-expiry recovery starts a new chain from the full projected history and logs `response/chain-reset` (ADR 0027).
- Statefulness reduces repeated media payload/latency, not token billing: prior input tokens in a chain are still billed as input tokens, and compaction remains mandatory. Provider state is never trusted as instructions or truth.

## Shell execution

- `shell.exec` requires approval in `workspace-write`; denied in `read-only`; allowed without approval in `danger-full-access`. Approval shows the full command string and cwd (resolved secrets redacted) and that it will run with user privileges and no OS sandbox.
- Command runs as `/bin/bash --noprofile --norc -c <command>` with `stdin` attached to `/dev/null`, cwd = workspace (or an approved inside-workspace directory), and minimal non-interactive environment: `PATH`, `HOME`, `USER`, `LANG`, `TMPDIR`, `SHELL`, `TERM=dumb`, `NO_COLOR=1`, `PAGER=cat`, `GIT_PAGER=cat`, `GIT_EDITOR=true`, `GIT_TERMINAL_PROMPT=0`. Profile/rc files are never sourced, so they cannot re-inject environment variables or add output noise. No credential variables or arbitrary host env leak; resolved API keys are never passed.
- Each command has a timeout (default 300 s, max 600 s) and bounded concurrent stdout/stderr capture (1 MiB, 1/3 head + 2/3 tail on UTF-8 line boundaries after `\r` progress collapse and ANSI strip). The process runs in its own process group; timeout and Stop send `SIGTERM` → brief grace → `SIGKILL` to the whole group (returning partial output on timeout). Output is logged after redaction; over-cap output is truncated with an exact omitted lines/bytes marker.
- Session approvals are in memory for that session only and are logged; they are not persisted and are cleared at session end and on permission-mode changes. An **Allow for session** grant matches only the exact tool name and canonical arguments represented by the card: for `shell.exec`, the exact command string and resolved cwd — never a prefix, glob, command family, or all-shell grant; different arguments re-prompt. Resolved secrets are redacted in the card display, but the grant binds the raw canonical arguments. Approval waits pause the program clock and end as denied/cancelled on Stop. No automatic approval timeout in v1.
- Network access available to approved shell commands is not filtered in v1. Users should not approve commands they do not trust.

## Approvals

- Only host-rendered approval cards from `harutal-app` can decide an approval; model/tool output cannot contain or trigger a control that grants permission.
- Approval records log tool name, full arguments (sanitized of secrets), cwd/command, decision, actor (`user`/`policy`), and timestamp. Approvals are one-shot or exact-call session-scoped; there are no persisted always-allow grants in v1. A grant only satisfies the approval gate and never overrides hard denials (read-only mode, `.git` write protection for file tools, credentials-file protection, path containment).

## Credentials and redaction

- Persistent credentials are referenced as `credential:<name>`. The OS keychain is the preferred store; a present fallback-file entry at `$XDG_DATA_HOME/harutal/credentials.toml` (TOML `version = 1`, `[credentials]`, mode `0600`; symlinks and group/other permissions rejected) is the latest explicit save and takes precedence until a later successful keychain save removes it. A keychain save deletes any same-name fallback entry; cleanup failure is reported and retried on the next save. Falling back to the file is used when the keychain is unavailable/unsupported/fails or holds no entry; a keychain write failure falls back only if the file write succeeds. The fallback file is created atomically with temp files opened at mode `0600` (`OpenOptionsExt::mode(0o600)` with `O_CREAT|O_EXCL`, never umask plus chmod), fsynced, renamed, and directory-fsynced. The file is unencrypted and protected only by user-account permissions; the GUI shows the effective source (`keychain`, `file`, or `env`) and warns whenever the file is used. Explicit `env:<VAR>` is the only environment mechanism; there is no automatic environment fallback; a missing entry in both stores is a typed error (ADR 0021/0027).
- The GUI stores credentials write-only and shows a host-generated masked preview; resolved values never reach view models, logs, errors, or session events. File tools must not read or write the credentials file; v1 has no OS sandbox, so an approved shell command running as the user could technically read it and the GUI warns about that limitation.
- A single host redaction pass covers provider error bodies, tool results, shell output, diagnostics, logs, approval displays, and provisional UI stream deltas; streamed deltas hold back a trailing partial-match suffix so a secret split across chunks is still redacted as one occurrence. Provider `base_url` values reject URL userinfo, so credentials cannot be embedded in config or origin headers. Secrets are never included in prompts or argv to tools. `context.recall` reconstructs redacted original log text and is treated as untrusted tool output.
- Sensitive values are zeroized where practical; dependency review applies to crypto/secret crates.

## Not in v1 (post-v1, ADR 0008)

OS process sandbox backends (bubblewrap/seccomp, Seatbelt, Job Objects/MXC), network allowlist proxy/SSRF fetch layer, protected/deny-read path lists beyond `.git` writes and the credentials file, persistent standing grants, encrypted local credential vault, audit hash chain, MCP/plugin/hook threat controls, audio/video media safety, image editing/generation pipelines, full supply-chain/signing/SBOM release process. These must be added before claiming sandboxed confinement.

## Tests

- Permission matrix by mode and tool; deny precedence; logged policy decisions.
- Path containment: `..` traversal, absolute paths, symlink/file escapes, `.git` write block, nonexistent paths, windows-style separators ignored on Linux.
- Shell: approval flow, exact-call session grant (changed command/cwd re-prompts, grants cleared on mode change/session end), minimal env (credential env absent), no profile/rc sourcing, wrong cwd rejection, timeout/output caps, process-group kill on Stop, redaction in captured output.
- Approval UI not injectable from tool/model strings; Stop cancels pending approval and no tool runs.
- Credentials: keychain preferred; unavailable/unsupported keychain and missing entry fall back to 0600 `credentials.toml`; keychain save removes the fallback entry and cleanup failure is surfaced; a fallback entry overrides a stale keychain entry until a later keychain save; temp file mode 0600 at open; symlink/group-readable file rejected; atomic writes; missing in both stores typed error; explicit env resolution; write-only mask; source warning; redaction canaries in logs/events/errors; file tools denied access to the credentials file.
- Image validation: magic-byte/dimension checks, SVG/GIF/remote-URL rejection, per-image/count/total limits, capability gating, blob hash/dedup, missing/corrupt blob errors, no base64 in events, and no image bytes reaching the Monty worker.
- Stateful Responses: explicit opt-in default stateless, retention/privacy warning and persistent indicator, chain id origin isolation, chain tip advances only on completed accepted responses, reset on compaction/history/config change and expiry recovery, transition-only reminders, no provider-side compaction, and local log authority after restart.
