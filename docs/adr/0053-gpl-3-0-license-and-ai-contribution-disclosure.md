# ADR-0053: GNU GPL v3 license and AI-authorship contribution disclosure

- **Status:** Accepted
- **Date:** 2026-12-30
- **Deciders:** Harutal maintainers
- **Amends:** [ADR 0001](0001-rust-desktop-and-mitnc.md) (license decision only)

## Context

Harutal initially used MITNC-1.1 (`LicenseRef-MITNC-1.1`), a custom source-available license with a no-capture exclusion. Maintaining a non-OSI custom license adds friction for contributors, packagers, and dependency review compared with a well-understood copyleft open-source license.

At the same time, Harutal welcomes contributions written by AI models as well as humans. Under U.S. copyright law, copyright protection requires human authorship, so knowing whether all code in a contribution was written by an AI model simplifies licensing and copyright provenance without discouraging AI-assisted or AI-authored PRs.

## Decision

- Relicense Harutal from MITNC-1.1 to the **GNU General Public License v3.0 (`GPL-3.0-only`)**.
- Store the verbatim FSF GPL-3.0 text in [LICENSE](../../LICENSE) and declare `license = "GPL-3.0-only"` in the root `Cargo.toml` (`[workspace.package]`), inherited by all workspace and scaffold crates.
- Keep `deny.toml`'s permissive and weak-copyleft dependency allow-list unchanged; all allowed licenses are compatible with `GPL-3.0-only`.
- Add a pull request template in [`.github/PULL_REQUEST_TEMPLATE.md`](../../.github/PULL_REQUEST_TEMPLATE.md) and [CONTRIBUTING.md](../../CONTRIBUTING.md) asking contributors to disclose whether all code in the PR was written by an AI model. Explicitly state that AI-written code is welcome and **not a disqualifier** — disclosure exists to clarify copyrightability and simplify licensing.

## Consequences

- **Easier:** Harutal uses a standard, OSI-approved copyleft license (`GPL-3.0-only`) understood by contributors, distributions, and tooling; AI-authored contributions have clear provenance without adding heavyweight CLA processes.
- **Harder:** Downstream redistributors that link or combine modified versions of Harutal must comply with GPLv3 copyleft source-sharing obligations.
- **Unchanged:** Harutal remains code mode only, OpenAI-compatible Chat Completions and Responses APIs only, with no Anthropic API or SDK.

## Alternatives considered

| Alternative | Why not chosen |
|---|---|
| Keep MITNC-1.1 | Custom source-available license adds contributor and packaging friction compared with a standard OSI-approved copyleft license. |
| Permissive license (MIT / Apache-2.0) | Maintainer prefers copyleft protection for distributed modifications under GNU GPL v3. |
| Disallow AI-generated PRs | Unnecessary and counter-productive; disclosure simplifies provenance while keeping AI-authored contributions welcome. |

## References

- [GNU General Public License v3.0](https://www.gnu.org/licenses/gpl-3.0.html)
- [U.S. Copyright Office — Copyright and Artificial Intelligence](https://www.copyright.gov/ai/)
- [ADR 0001: Rust desktop harness under MITNC](0001-rust-desktop-and-mitnc.md)
- [CONTRIBUTING.md](../../CONTRIBUTING.md)
