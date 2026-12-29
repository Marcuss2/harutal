# Changelog

All notable changes to the Harutal harness are documented in this file.

The format is based on [Keep a Changelog 1.1.0](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

Only changes that shipped in the Harutal harness are listed: the desktop app and
the workspace crates that implement it. Documentation, design specifications,
research notes, plans, findings, and decisions/ADRs are exempt and are not listed.

## [Unreleased]

## [0.0.1] - 2026-12-28

### Added

- Native Linux desktop GUI (egui/eframe): workspace and session sidebar, streaming transcript with image previews, composer with Send/Stop and image attachments, approvals, errors, and schema-driven Settings with provenance.
- OpenAI-compatible LLM layer supporting Chat Completions and Responses through Harutal's own wire crate, with explicit protocol choice, streaming, block-scoped reasoning replay, model discovery and capability overrides, and per-provider `response_state` (`autodetect`, `stateless`, or `stateful`).
- User-attached PNG/JPEG/WebP image input stored as content-addressed per-session blobs, gated by model capability, and sent as inline image parts in both protocols.
- Code-mode runtime (Python via Monty) with a generated keyword-argument host-tool SDK and built-in `fs.read`/`fs.list`/`fs.glob`/`fs.grep`/`fs.write`/`fs.edit`, `shell.exec`, and `context.stats`/`context.compact`/`context.recall` tools.
- Agent loop with an append-only, segmented session log; block-aware SelfCompact with reminders, enforcement, complete-compaction fallback, summary tags, and `context.recall`; and Stop at any time.
- XDG configuration and `AGENTS.md` instructions, with OS-keychain credentials, a user-only 0600 fallback credentials file, or explicit `env:` references.
- Permission modes (`read-only`, `workspace-write`, `danger-full-access`) with workspace-confined file tools and approval-gated shell execution.

[Unreleased]: https://github.com/Marcuss2/harutal/compare/v0.0.1...HEAD
[0.0.1]: https://github.com/Marcuss2/harutal/releases/tag/v0.0.1
