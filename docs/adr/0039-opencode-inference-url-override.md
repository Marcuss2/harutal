# ADR-0039: OpenCode inference base-URL override for session header and user agent

- **Status:** Accepted
- **Date:** 2026-12-28
- **Deciders:** Harutal maintainers
- **Amends:** [ADR 0004](0004-openai-wire-protocol.md)
- **Related:** [design/llm.md](../design/llm.md), [agent-handbook.md](../agent-handbook.md), [research/openai-api.md](../research/openai-api.md)

## Context

OpenCode Console inference (`https://opencode.ai/inference` for pay-as-you-go and `https://opencode.ai/inference/go` for Go) serves OpenAI Chat Completions and Responses at `/openai/v1/chat/completions` and `/openai/v1/responses`, but it gates text generation on a client-supplied routing id and a product user agent ([OpenCode Go](https://opencode.ai/docs/console/go/), [Harnesses](https://opencode.ai/docs/console/harnesses)):

- Every text request must carry a stable per-conversation session id in `x-opencode-session` (documented shape `ses_...`). Live check on 2026-12-28: `POST /inference/go/openai/v1/responses` and `/chat/completions` without the header return HTTP 400 `{"type":"error","error":{"type":"MissingSessionID","message":"Request is missing x-opencode-session and cannot be routed efficiently."}}`; with the header the request passes the gate and reaches credential checks.
- The client should identify itself with its own user agent, such as `my-coding-agent/1.0`, rather than a generic SDK or HTTP-library name.
- Go requires the session header; Console uses it for consistent routing and prompt-cache reuse, so both inference base URLs should send it.

`harutal-llm` sent neither header: the request failed as `invalid_request` and the generic protocol-rejection guidance told the user to switch `api`, which was misleading because the endpoint and parameters were fine.

## Decision

- **Detect by base URL only.** A request gets the override when its normalized provider base URL is HTTPS on host `opencode.ai` and its path is `/inference` or starts with `/inference/` (covering `/inference`, `/inference/go`, and any API-family suffix such as `/openai/v1`). No provider name, model name, credential, or config setting participates; look-alike hosts and plain-HTTP URLs are never overridden. The check lives in `harutal-llm` next to the HTTP code that owns base URLs.
- **Session header.** Every generation request to an overridden base URL — Chat Completions, stateless and stateful Responses, the stateful preflight probe, and the complete-compaction summarizer — sends `x-opencode-session: ses_<session id>` derived from the host session id carried on `GenerateRequest.session_id`. All requests of one conversation share it and separate sessions never collide. The header is omitted when no session id is supplied (unit tests and any future non-session caller) and is never sent to other base URLs.
- **User agent.** The same requests, plus model discovery to an overridden base URL, send `User-Agent: harutal/<crate version>` so the gateway sees Harutal as the client. Other providers keep the current request headers.
- **No URL rewriting.** Harutal still appends `/chat/completions`, `/responses`, and `/models` to the configured base URL, so an OpenCode provider is configured with the API-family base URL the model list advertises (for example `https://opencode.ai/inference/go/openai/v1`). A base URL missing `/openai/v1` fails with the provider's normal 404 rather than a hidden rewrite.
- **No behavior change beyond headers.** Protocol selection, `response_state` autodetect/probe/fallback, retries, and errors are unchanged. OpenCode's own protocol translation is used through the existing explicit `api` setting.

## Consequences

- OpenCode Go and pay-as-you-go providers work once configured with their inference base URL and protocol; gateway routing and prompt caching see one stable session id per conversation.
- `GenerateRequest` gains an optional `session_id` (omitted from serialized forms when absent). The session actor, the stateful probe, and complete compaction populate it from the session id; tests and non-session callers leave it `None`.
- The override is narrow by design: only the documented OpenCode inference URLs receive the extra headers, so strict gateways on other hosts never see them.
- A future endpoint quirk gets its own small URL-scoped override and ADR; this is not a general provider-quirk framework or a config surface.

## Alternatives considered

| Alternative | Why not chosen |
|---|---|
| Per-provider setting or toggle | Every OpenCode user would have to find and enable it; the gateway requirement is a property of the URL, not a user preference. |
| Detect by provider id or display name | Provider ids are user-chosen and can be anything; only the base URL identifies the gateway. |
| Reuse `prompt_cache_key` for the header | That field is sent only when the provider opts in (ADR 0033), while OpenCode requires the header unconditionally. |
| Synthesize a random session id per request | Breaks gateway routing and prompt-cache reuse, which need a stable id across the conversation. |
| Send the headers to every provider | Adds a non-standard header to unrelated endpoints and risks rejection by strict gateways. |
| Rewrite a base URL missing `/openai/v1` | Hides a configuration error; the documented base URL is explicit, and a 404 is easier to diagnose than silent path rewriting. |

## References

- [OpenCode Go](https://opencode.ai/docs/console/go/) — session header, user-agent, and base URL requirements; accessed 2026-12-28
- [OpenCode Harnesses](https://opencode.ai/docs/console/harnesses) — base URLs, OpenAI API paths, and session guidance; accessed 2026-12-28
- [OpenCode Inference API](https://opencode.ai/docs/console/api/inference) — endpoint table; accessed 2026-12-28
- [ADR 0004](0004-openai-wire-protocol.md), [ADR 0033](0033-prompt-cache-key.md)
