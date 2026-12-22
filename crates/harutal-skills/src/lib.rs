//! Discovery, validation, rendering, and suggestion staging for .agents-style skills and AGENTS.md instruction chains.
//!
//! Agent-originated suggestions carry only a name and description under the XDG data
//! root (`pending/skills`); the user edits/accepts them in the GUI, and only then does an
//! internal authoring subagent write a staging bundle for host promotion (ADR 0013).
//! Explicit user-requested direct skill writes follow the normal permission/sandbox rules.
//!
//! Scaffolding only: implementation begins after the ADRs in `docs/adr` are accepted.
