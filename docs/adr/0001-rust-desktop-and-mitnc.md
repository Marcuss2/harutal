# ADR-0001: Rust desktop harness under MITNC

- **Status:** Accepted (license decision amended by [ADR 0053](0053-gpl-3-0-license-and-ai-contribution-disclosure.md))
- **Date:** 2026-12-21
- **Deciders:** Harutal maintainers
- **Supersedes:** none

## Context

Harutal is a local-first AI agent harness that must be resource-efficient and ship as a native desktop application. The user requires a non-web GUI, code mode only, OpenAI-compatible Chat Completions and Responses APIs, and a license with a no-capture exclusion (originally MITNC-1.0, now MITNC-1.1). The repository starts empty.

## Decision

- Implement Harutal in **Rust (edition 2024)** as a native desktop application.
- Use a **non-web GUI**: no Electron, WebView, Tauri, or embedded browser. The framework is chosen in [ADR-0002](0002-gui-framework.md).
- Support only **OpenAI-compatible Chat Completions and Responses** wire protocols. Do not implement or depend on the Anthropic API or SDK.
- License the project under **MITNC-1.1** (`LicenseRef-MITNC-1.1`), the MIT + No Capture License (upgraded from MITNC-1.0). Include the full text in [LICENSE](../../LICENSE).
- Drop headless/CI mode entirely; `pi` covers that use case ([ADR-0009](0009-no-headless-mode.md)).

## Consequences

- The workspace uses a single Rust workspace with small, dependency-light crates.
- Any dependency must be license-compatible with MITNC-1.1. Copyleft or source-available UI toolkits need explicit review.
- The product is a desktop process; there is no server mode, JSON-RPC endpoint, or automation API.
- Research notes and ADRs are source-cited; implementation begins only after the relevant ADR is accepted.

## Alternatives considered

| Alternative | Why not chosen |
|---|---|
| TypeScript/Node or Python | Higher runtime footprint and weaker single-binary distribution; the user chose Rust for resource efficiency. |
| Electron/Tauri/WebView GUI | Violates the non-web GUI requirement and adds a browser engine. |
| Support Anthropic API as well | Conflicts with the project license and the user's explicit scope. |
| Keep a headless CLI | Duplicates `pi`; explicitly dropped. |

## References

- [MITNC-1.1 license](https://github.com/the-shop/mitnc/blob/v1.1/LICENSE) — accessed 2026-12-27
- [Vision and vocabulary](../vision.md)
- [Architecture](../architecture.md)
