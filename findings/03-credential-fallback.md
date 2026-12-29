# 03 · Explain and control unencrypted credential fallback

**P0 · Confirmed documentation mismatch.** File permissions restrict access; they do not encrypt a stored credential.

## Evidence

[SECURITY.md](../SECURITY.md#L22-L26) says an unavailable keychain is an error with no plaintext fallback. [ADR 0021](../docs/adr/0021-credential-fallback.md) and the [save path](../crates/harutal-config/src/credentials.rs#L889-L929) describe a different contract. A failed keychain save can result in a user-only file and a warning. The [settings UI](../crates/harutal-app/src/settings/ui.rs#L1086-L1096) reports the destination after saving. The [security design](../docs/design/security.md#L63-L64) also specifies how stale entries are handled.

## Work and acceptance

1. With an isolated temporary XDG root and fake keychain, trace save, resolve, replace and delete. Cover a missing entry, unavailable keychain, recovery of the keychain and failure to clean a stale alternate copy. Use a disposable sentinel, never a real credential.
2. Align public documentation with the actual location, mode, preferred store, resolution order, cleanup warnings and explicit environment references. Explain how to tell where a particular save went. Do not imply that changing a preference removes an older copy.
3. Verify the destination warning and masked preview; extend [credential hardening tests](../crates/harutal-config/tests/credential_hardening.rs) if a branch is untested. Check that logs, errors and UI snapshots contain no sentinel value.

**Decision boundary:** propose keychain-only operation or confirmation before first fallback separately. If approved, refusal must leave the previous working credential intact and create no new file. Do not alter precedence, silently delete user data or weaken file checks in this task.

**Parallel Harutal sessions:** [coordinate first](README.md#parallel-harutal-sessions). Own the credential section and credential tests. Coordinate the shared security design with 02/19 and any settings widgets with 08/09.
