# Releasing Harutal

Harutal releases are annotated git tags on `main` in this repository. The
desktop app is built from source; v1 ships no installers, packages, or headless
artifacts ([ADR 0017](adr/0017-v1-bootstrap-scope.md), [ADR 0009](adr/0009-no-headless-mode.md)).
The release policy is recorded in [ADR 0047](adr/0047-tagged-releases-and-changelog.md).

## Versioning and tags

- Versions follow [Semantic Versioning](https://semver.org/spec/v2.0.0.html).
- Tags are annotated and named `v<major>.<minor>.<patch>` (for example `v0.0.1`).
- Every workspace crate inherits its version from `[workspace.package].version`
  in the root [Cargo.toml](../Cargo.toml). The internal `harutal-*` entries in
  `[workspace.dependencies]` use the same version. Bump both together and
  refresh `Cargo.lock`.
- A release tag points at the release commit: the commit that bumps the
  workspace version and updates `CHANGELOG.md`.

## Changelog

[CHANGELOG.md](../CHANGELOG.md) follows
[Keep a Changelog 1.1.0](https://keepachangelog.com/en/1.1.0/):

- One section per released version, newest first, headed
  `## [X.Y.Z] - YYYY-MM-DD` (ISO 8601 date).
- `## [Unreleased]` stays at the top for changes not yet released.
- Group entries under the standard categories in this order: `Added`,
  `Changed`, `Deprecated`, `Removed`, `Fixed`, `Security`. Use only the
  categories that have entries.
- Link version headings to comparison or tag URLs at the bottom of the file
  (for example `[X.Y.Z]: https://github.com/Marcuss2/harutal/compare/vPREV...vX.Y.Z`).
- Write entries for humans: describe the user-visible behavior or capability,
  not raw commit subjects; link issues, PRs, or commits when useful.
- A released section is never edited afterward; corrections become a new patch
  release.

### What goes in the changelog

The changelog records **only changes that made it into the Harutal harness**:
the desktop app and the workspace crates that implement it (`harutal-core`,
`harutal-config`, `harutal-store`, `harutal-llm`, `harutal-runtime`,
`harutal-agent`, `harutal-app`).

Documentation, design specifications, research notes, plans, findings, and
decisions/ADRs are **exempt** and are never listed, even when they ship in the
same release. CI, repository tooling, and test-only or refactor-only changes
with no harness behavior change are also omitted. If a commit mixes harness and
documentation changes, summarize only the harness part.

### Who writes the summary

On every release, the AI agent writes the summary of all added features and
fixes for that release:

1. Find the previous tag (`git describe --tags --abbrev=0`; for the first
   release there is no previous tag) and inspect the range:
   `git log --no-merges --oneline <previous>..HEAD` plus the `crates/` diff.
2. Read the harness changes and write concise, user-facing entries under the
   Keep a Changelog categories. Exclude docs, decisions/ADRs, and the other
   exempt changes listed above.
3. Move any existing `[Unreleased]` entries into the new
   `## [X.Y.Z] - YYYY-MM-DD` section (or create that section from the history
   summary), leave a fresh `## [Unreleased]` section, and update the comparison
   links.

The summary is required for every tagged release, including patch releases.
For the first tagged release (`v0.0.1`), there is no previous tag; summarize the
complete harness history up to that commit.

## Release checklist

Run from a clean `main` that is up to date with `origin`.

1. **Preflight.** `git status` is clean, `git pull --ff-only`, and the full gate
   passes: `mise run check` (plus `mise run build` and a `mise run app` check
   when the release changes the desktop app). CI on `main` must be green.
2. **Choose the version and date.** Pick the next Semantic Version and the UTC
   date (`YYYY-MM-DD`) of the release commit.
3. **Update `CHANGELOG.md`.** Write the harness-only summary as described above.
4. **Bump the version.** Update `[workspace.package].version` and the internal
   `harutal-*` entries in `[workspace.dependencies]` in the root
   [Cargo.toml](../Cargo.toml), then refresh `Cargo.lock` (for example with
   `cargo check --workspace` and commit the updated lockfile). Update any
   user-visible version string intentionally tied to the release (for example
   the `Status: vX.Y.Z` line in [README.md](../README.md)). Re-run
   `mise run check`.
5. **Commit.** Use `chore: release vX.Y.Z` as the subject, with a body stating
   the version bump and changelog summary (matching existing release commits).
   Keep hooks active.
6. **Tag the release commit.** Use an annotated tag:
   `git tag -a vX.Y.Z -m "Harutal vX.Y.Z"`. Confirm the tag points at the
   release commit with `git show --stat vX.Y.Z`.
7. **Push.** Push `main` and the tag: `git push origin main`, then
   `git push origin vX.Y.Z` (or `git push --follow-tags`). Confirm the tag on
   the remote with `git ls-remote --tags origin vX.Y.Z`.
8. **Verify.** The tagged commit must pass CI. Optionally create a GitHub
   release from the tag and paste the matching changelog section; the git tag
   is the release of record.

## Corrections after tagging

Never move or delete a tag that has been pushed. If a release is wrong, cut a
new patch release with the fix and a new changelog section. Delete a local tag
only if it has not been pushed yet.
