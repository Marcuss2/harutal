# ADR-0047: Tagged releases and harness-only changelog

- **Status:** Accepted
- **Date:** 2026-12-29
- **Deciders:** Harutal maintainers
- **Related:** [release.md](../release.md), [CHANGELOG.md](../../CHANGELOG.md), [AGENTS.md](../../AGENTS.md), [ADR 0017](0017-v1-bootstrap-scope.md), [ADR 0008](0008-security-and-sandboxing.md)

## Context

Harutal is a source-available desktop harness distributed from this repository.
Its workspace version lives in the root `Cargo.toml` (`[workspace.package].version`
and the internal `harutal-*` entries in `[workspace.dependencies]`), and v0.0.1
was prepared by a version-bump commit (`3fba2c3`) without a tag or release notes.
Releases need a repeatable process that names the tagged version, keeps the
workspace version and lockfile in sync, and gives users a human-readable record
of what changed in the harness.

Most repository changes are not user-visible harness changes: the repository is
also where design specs, research notes, plans, findings, and ADRs/decisions
live. A release summary that lists those changes would be noise for users and
would make the changelog look like a commit log instead of a product history.

## Decision

Cut releases as annotated git tags named `v<major>.<minor>.<patch>` following
[Semantic Versioning](https://semver.org/spec/v2.0.0.html). A release tag points
at a release commit on `main` that bumps the workspace version in the root
`Cargo.toml` (including the internal `harutal-*` workspace dependencies) and
refreshes `Cargo.lock`.

Maintain `CHANGELOG.md` at the repository root according to
[Keep a Changelog 1.1.0](https://keepachangelog.com/en/1.1.0/): an `[Unreleased]`
section at the top, one dated `## [X.Y.Z] - YYYY-MM-DD` section per released
version, entries grouped under the standard `Added`/`Changed`/`Deprecated`/
`Removed`/`Fixed`/`Security` categories, and comparison links at the bottom.
Released sections are not rewritten; corrections are a new patch release.

On every release, the AI agent writes the release summary in `CHANGELOG.md`
covering all added features and fixes. The summary is scoped to changes that
made it into the Harutal harness: the desktop app and the workspace crates that
implement it (`harutal-core`, `harutal-config`, `harutal-store`, `harutal-llm`,
`harutal-runtime`, `harutal-agent`, `harutal-app`). Documentation, design
specifications, research notes, plans, findings, and decisions/ADRs are exempt
and are never listed. CI, repository tooling, and test-only or refactor-only
changes with no harness behavior change are also omitted. The agent inspects
the git range since the previous tag (the full harness history for the first
release) and rewrites raw commit subjects into user-facing entries.

The step-by-step procedure lives in [docs/release.md](../release.md), which
`AGENTS.md` points to. The first release tag is `v0.0.1`. Pushed tags are
immutable; a wrong release is fixed by a new patch release.

## Consequences

- Every release has one version, one release commit, and one tag, so the source
  tree and the changelog agree.
- Users get release notes that describe harness behavior, not documentation or
  decision-record churn.
- Agents must inspect the diff since the previous tag at release time; there is
  no automatic changelog generator to configure or keep green.
- Version bumps touch the root `Cargo.toml` and `Cargo.lock`; any user-visible
  version string tied to the release (such as the README status line) is updated
  in the same commit.
- Releasing remains a repository tag (source build); packaging, installers, and
  signing stay deferred under ADR 0008 and ADR 0017.

## Alternatives considered

| Alternative | Why not chosen |
|---|---|
| Generate the changelog from commit subjects automatically | Commit subjects include docs, research, CI, and internal refactors; the scope rule needs judgment about what actually reached the harness. |
| Put release notes only in GitHub releases | The repository should carry its own release history, and the release of record is the git tag; GitHub releases are optional copies. |
| Treat every merged change (including docs and ADRs) as a changelog entry | Users care about harness features and fixes; decision records and research notes are already indexed in the repository. |
| Rewrite released changelog sections when a release is wrong | Published tags and sections are immutable for readers; a patch release preserves the history. |

## References

- [Keep a Changelog 1.1.0](https://keepachangelog.com/en/1.1.0/) — accessed 2026-12-29
- [Semantic Versioning 2.0.0](https://semver.org/spec/v2.0.0.html) — accessed 2026-12-29
