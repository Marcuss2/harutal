# ADR-0016: Host-side search provider trait with Exa first

- **Status:** Accepted

> **Post-v1 (ADR 0017):** host-side search/`web.fetch` and the Exa adapter are not implemented in v1.
- **Date:** 2026-12-22
- **Deciders:** Harutal maintainers
- **Supersedes:** none; amends the tools/web-search portion of [ADR 0004](0004-openai-wire-protocol.md)
- **Research:** [web-search-providers.md](../research/web-search-providers.md), [agent-plugins-and-hooks.md](../research/agent-plugins-and-hooks.md)

## Context

ADR 0004 kept `tools.web.search` optional and configured no provider by default. The user decided on 2026-12-22: `tools.web.fetch` is required, Exa is the first search engine Harutal supports, and more providers must be easy to add behind a trait. Provider-hosted/server-side search tools remain disallowed. Research also found no unified provider-independent search API: each model vendor exposes a different hosted tool, and gateways such as OpenRouter offer an aggregator schema but execute it server-side inside a model call, bypassing Harutal's approval, SSRF, and audit controls.

## Decision

- **`tools.web.fetch` is required.** Always registered, host-side, and usable without any search configuration. It uses the host HTTP client and passes every call through policy, approval, SSRF checks, response caps, logging, and redaction.
- **Host-side search only.** Never advertise or execute provider-hosted web search tools. `tools.web.search` is a generated code-mode binding backed by a Harutal-owned adapter; no hosted tool, gateway-side search, or silent provider fallback.
- **`SearchProvider` trait is the extension point.** A new `harutal-web` crate owns canonical web types, the host fetch service, and the `SearchProvider` trait. `harutal-agent` registers bindings and applies policy; `harutal-app` exposes settings. The trait is an internal Rust interface, not a public plugin API in v1.
- **Trait sketch (exact names finalized when implemented):**
  - `SearchProvider` is `Send + Sync` and exposes a stable `id`, a `SearchCapabilities` descriptor, and an async/cancellable `search(SearchRequest) -> Result<SearchResponse, SearchError>`.
  - `SearchCapabilities` declares supported filters (`safe`, `domains`, `recency`, dates, locale), maximum results, snippet/highlight support, and whether the provider returns generated answers (Harutal rejects providers that only return answers; only ranked web results are allowed).
  - `SearchRequest` contains: `query` (1–500 chars), `count` (1–20, host caps model-visible count at 10), optional `recency` (`day|week|month|year`), `after`/`before` (ISO dates), `domains`/`exclude_domains` (max 20 each), `safe` (`off|moderate|strict`), locale, and cancellation/deadline.
  - `SearchResponse` is an ordered, URL-deduplicated list of `SearchResult { rank, title, url, snippet, published_at?, source?, provider }` with plain-text snippets capped per result (default 1,200 chars) and whole response capped (default 64 KiB). Provider answers are never returned.
  - `SearchError` is typed (`credential_missing`, `credential_store_unavailable`, `invalid_request`, `unsupported_filter`, `rate_limited`, `timeout`, `provider_error`, `cancelled`, `response_too_large`, `protocol_error`).
  - Filters not supported by a provider are rejected with `unsupported_filter` (except `safe=off` can be ignored when the provider has no safe setting). No faked filtering.
- **Exa is the first adapter.** Create an `ExaSearchProvider` implementing the trait (map `query`, `numResults`, `includeDomains`, `excludeDomains`, `startPublishedDate`, `endPublishedDate`, optional snippet/highlights where supported; bearer auth from a credential reference). Pin the Exa API shape with recorded fixtures; do not expose Exa-only knobs as top-level tool arguments. Exa pricing/retention/privacy metadata is shown in Settings; no silent failover.
- **Configuration and enabling.** Under `[web]`:
  - `search_provider = "exa"` (default; `none` disables search; only the built-in `exa` adapter is accepted in v1; adding an adapter extends the enum/registry).
  - `search_credential = "credential:exa"` (a credential reference or explicit `env:VAR`, resolved host-side only).
  - No `searxng_base_url` in v1; a future provider adds its own schema fields. Unknown/unimplemented providers are config-validation errors.
  - `tools.web.search` is registered only when the selected provider is built in, enabled, and its credential resolves at request time. With no Exa credential, search is unavailable and Settings shows why; `tools.web.fetch` remains available. Credential-store failure is an error, never a silent fallback (ADR 0005).
- **Host controls.** Every search call is policy/approval-gated and cancellable, logs provider/query/filter/result count in the session/audit path, redacts credentials, and treats snippets/pages as untrusted data. Per-provider rate limits, `Retry-After`, and a bounded retry policy match the host HTTP policy; budget caps and estimated cost are shown in usage.
- **GUI.** Settings → Web search shows the provider selector (`Exa`; `None`), credential status/test-connection button, result/cap settings, retention/privacy notice, and links to the provider's terms. It never calls a provider on startup; tests only on explicit user action.

## Consequences

- The model-facing search API does not change when adapters are added; adding a provider means implementing `SearchProvider` and its config fields, with recorded tests.
- Default configuration names Exa, but search remains inert until a credential is stored in the OS keychain or fallback credential file, or explicitly referenced from the environment. `web.fetch` stays obligatory and available on first run.
- Server-side/hosted search remains off by design; provider features that bypass policy are not adopted even when they look uniform across vendors.
- `harutal-web` is added to the workspace so fetch/search policy and provider adapters do not leak into `harutal-llm` or the GUI.

## Alternatives considered

| Alternative | Why not chosen |
|---|---|
| Provider-hosted search tools | Bypass approval, audit, SSRF, and logging; not uniform across vendors; server-side execution. |
| OpenRouter `web_search` server tool | Aggregator model call, not host-side search; beta, gateway dependency, policy bypass. |
| One-off Exa call in `harutal-agent` | Makes a second provider another invasive change; a trait keeps adapters replaceable and testable. |
| Keep no provider by default | User chose Exa as the first supported engine; credential gating still avoids sending queries without a configured key. |
| Search+fetch combined tool | Would obscure per-call approval/SSRF boundaries; the model calls search then fetch separately. |
| Allow silent provider failover | Changes which third party receives queries; failover must be explicit/user-configured and logged if ever added. |

## References

- [web-search-providers.md](../research/web-search-providers.md) — accessed 2026-12-22
- [agent-plugins-and-hooks.md](../research/agent-plugins-and-hooks.md) — accessed 2026-12-22
- [OpenAI web search guide](https://developers.openai.com/api/docs/guides/tools-web-search) — accessed 2026-12-22
- [Anthropic web search tool](https://docs.anthropic.com/en/docs/agents-and-tools/tool-use/web-search-tool) — accessed 2026-12-22
- [xAI web search](https://docs.x.ai/developers/tools/web-search) — accessed 2026-12-22
- [OpenRouter server tools announcement](https://openrouter.ai/blog/announcements/agentic-web-tools) — accessed 2026-12-22
- [ADR 0004](0004-openai-wire-protocol.md), [ADR 0005](0005-config-and-home-layout.md), [design/tools.md](../design/tools.md)
