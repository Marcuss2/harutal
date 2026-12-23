# Security and permissions (v1)

This describes the v1 boundary in [ADR 0017](../adr/0017-v1-bootstrap-scope.md), amended by [ADR 0018](../adr/0018-v1-image-input.md) for image input. The full target (OS sandbox backends, network proxy, audit stream, hooks/plugins, MCP, multi-platform hardening) is in [ADR 0008](../adr/0008-security-and-sandboxing.md) and is post-v1.

## Trust model

- **Host process (trusted):** holds policy, permissions, credentials, session writes, approvals, and GUI state.
- **Model output (untrusted):** model-written Python and tool arguments are untrusted input. They cannot change policy or render approval UI.
- **Monty runtime worker (confined language sandbox):** no ambient host filesystem, process, or network access; only host-mediated bindings reach tools. It runs in a child process for crash isolation and receives no host environment or credentials.
- **Repository/tool output (untrusted data):** file contents, shell output, and project `AGENTS.md` guidance may contain prompt injection. `AGENTS.md` is explicit project guidance; everything else is data. None can modify policy or approvals.
- **Image attachments (untrusted data):** user-selected images are bounded local files validated by the host. They are data for the model, never instructions or code, and cannot alter policy, approvals, or tool results.
- **Shell child processes (approved, otherwise unconfined):** in v1 `shell.exec` runs as the user under the same OS account, with no OS sandbox; the user's explicit approval is the boundary. This is a documented v1 limitation, not a hidden promise.
- **No other untrusted services in v1:** no MCP, plugins/hooks, web tools, audio/video media helpers, skills, memory server, or background agents run.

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
- Writes to `.git` internals are denied by default in all modes. Reads are allowed. Other protected paths are post-v1.
- Outside-workspace reads/writes require an approval in `workspace-write` (Allow once / Allow for session / Deny), are denied in `read-only`, and allowed in `danger-full-access`.
- File writes use temp-file + rename in the same directory where possible so a crash does not leave a partial file; the session log records the tool call and result.

## Image attachments

- **Validation:** the host accepts only PNG, JPEG, and WebP identified by magic bytes and valid dimensions; SVG, GIF, remote URLs, malformed files, images above 40,000,000 pixels, and limit violations are rejected with typed errors. Image files are never executed; metadata is not interpreted.
- **Bounded handling:** byte/count limits (`[limits]`) bound storage and requests; preview decoding is bounded and cancellable; raw image bytes never enter the Monty runtime or shell environment. Missing or corrupt session blobs are typed errors and visible placeholders, never silently skipped.
- **Storage and egress:** raw bytes live only in per-session `blobs/<sha256>` (immutable, unencrypted local files); session events store only metadata references. Images are sent as inline base64 to the configured provider only when the user sends a message, and the GUI warns that they leave the device. No remote image fetch, provider Files upload, or image tool exists in v1.
- **Redaction limits:** secret redaction covers text; it does not inspect image pixels. The composer warns users not to put secrets in screenshots. Stop cancels pending image decode/send/request work.

## Shell execution

- `shell.exec` requires approval in `workspace-write`; denied in `read-only`; allowed without approval in `danger-full-access`. Approval shows the exact command string, cwd, and that it will run with user privileges and no OS sandbox.
- Command runs as `/bin/bash -lc <command>` with cwd = workspace (or an approved inside-workspace directory) and minimal environment: `PATH`, `HOME`, `USER`, `LANG`, `TERM`, `TMPDIR`, `SHELL`. No credential variables or arbitrary host env leak; resolved API keys are never passed.
- Each command has a timeout (default 120 s, max 600 s) and bounded stdout/stderr capture (1 MiB head+tail). The process runs in its own process group; timeout and Stop kill the whole group. Output is logged after redaction; over-cap output is truncated with a marker.
- Session approvals are in memory for that session only and are logged; they are not persisted. Approval waits pause the program clock and end as denied/cancelled on Stop. No automatic approval timeout in v1.
- Network access available to approved shell commands is not filtered in v1. Users should not approve commands they do not trust.

## Approvals

- Only host-rendered approval cards from `harutal-app` can decide an approval; model/tool output cannot contain or trigger a control that grants permission.
- Approval records log tool name, full arguments (sanitized of secrets), cwd/command, decision, actor (`user`/`policy`), and timestamp. Approvals are one-shot or session-scoped; there are no persisted always-allow grants in v1.

## Credentials and redaction

- Persistent credentials live only in the OS keychain via `credential:<name>`; explicit `env:<VAR>` is the only environment mechanism. An unavailable keychain or missing entry is a typed error; never fall back to a plaintext file or automatically to another source.
- The GUI stores credentials write-only and shows a host-generated masked preview; resolved values never reach view models, logs, errors, or session events.
- A single host redaction pass covers provider error bodies, tool results, shell output, diagnostics, and logs. Secrets are never included in prompts or argv to tools.
- Sensitive values are zeroized where practical; dependency review applies to crypto/secret crates.

## Not in v1 (post-v1, ADR 0008)

OS process sandbox backends (bubblewrap/seccomp, Seatbelt, Job Objects/MXC), network allowlist proxy/SSRF fetch layer, protected/deny-read path lists beyond `.git` writes, persistent standing grants, audit hash chain, MCP/plugin/hook threat controls, audio/video media safety, image editing/generation pipelines, full supply-chain/signing/SBOM release process. These must be added before claiming sandboxed confinement.

## Tests

- Permission matrix by mode and tool; deny precedence; logged policy decisions.
- Path containment: `..` traversal, absolute paths, symlink/file escapes, `.git` write block, nonexistent paths, windows-style separators ignored on Linux.
- Shell: approval flow, session grant, minimal env (credential env absent), wrong cwd rejection, timeout/output caps, process-group kill on Stop, redaction in captured output.
- Approval UI not injectable from tool/model strings; Stop cancels pending approval and no tool runs.
- Credential resolution errors, write-only mask, redaction canaries in logs/events/errors.
- Image validation: magic-byte/dimension checks, SVG/GIF/remote-URL rejection, per-image/count/total limits, capability gating, blob hash/dedup, missing/corrupt blob errors, no base64 in events, and no image bytes reaching the Monty worker.
