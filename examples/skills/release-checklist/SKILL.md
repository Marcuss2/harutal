---
name: release-checklist
description: Produce release notes and a verification checklist for a version bump. Use when preparing a release or tagging a version.
license: MITNC-1.0
metadata:
  harutal.origin: example
---

# Release checklist

1. Confirm the target version and the previous tag.
2. Read the changelog and recent commits since the previous tag.
3. Verify the test, lint, and build commands in the repository.
4. Produce:
   - a short release summary,
   - a list of user-visible changes,
   - a checklist of commands run and their results,
   - any breaking changes or migration notes.
5. Do not publish, tag, or push anything unless the user explicitly asks.

Use `tools.shell.exec` for commands and `tools.fs.read` for files. Keep the checklist factual: if a check was not run, say so.
