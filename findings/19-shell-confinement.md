# 19 · Separate permission to run a command from OS enforcement

**P0 · Explicitly deferred post-v1 capability.** A user approving a build is deciding whether it may run. The operating system determines which resources that process and its descendants can actually use. The Monty language boundary does not extend to an approved host shell.

## Evidence

The [current security design](../docs/design/security.md#L9-L13) explains the v1 shell boundary. The [approval card](../crates/harutal-app/src/approval_card.rs#L253-L268) warns about user privileges and unfiltered networking. [ADR 0008](../docs/adr/0008-security-and-sandboxing.md#L15-L24) separates permission and sandbox policy. Consult the [sandbox research](../docs/research/security-sandboxing.md) and [deferred questions](../docs/open-questions.md#L19) before selecting any new platform requirements.

## First deliverable and acceptance

1. Produce a Linux-only enforcement matrix for each permission mode, shell approval outcome, network level and unavailable backend. Specify what a user sees before launch and what the session records. Identify decisions still needed from the maintainer, including backend availability and supported versions.
2. Scope the first implementation to one host-owned launch boundary for shell children. Preserve exact-call approval identity, minimal environment, credential separation, working-directory semantics, output limits, process-tree cancellation and audit ordering. Approval cannot grant a broader sandbox. Never silently downgrade a promised boundary.
3. Define deterministic acceptance fixtures using disposable workspaces, synthetic files and controlled local test services. Cover normal builds, unavailable enforcement, denied effects, Stop and descendant cleanup. Verify the displayed authority matches what ran. Require a reviewed plan before implementation or dependency changes.

This brief does not authorize enabling plugins, hooks, MCP, remote access or unattended execution. Track sensitive security reports privately under the [reporting policy](../SECURITY.md#L5-L14).

**Parallel Harutal sessions:** [coordinate first](README.md#parallel-harutal-sessions). Own the post-v1 enforcement plan, not 01’s UI fix. Coordinate public security wording with 02/03 and pipeline edits with 07. Block untrusted extensions on verified isolation.
