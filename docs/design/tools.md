# Tools and code mode

Code mode is Harutal's only tool-execution mode. The model does not receive a list of native tool schemas for host tools. It receives one function tool, `run_code`, plus a generated SDK describing the functions available inside the program.

## Tool descriptor

Every host tool and every MCP tool is normalized into one descriptor in `harutal-core`:

```rust
pub struct ToolDescriptor {
    pub name: String,              // canonical, e.g. "fs.read", "mcp__github__create_issue"
    pub display_name: String,
    pub description: String,
    pub input_schema: JsonSchema,
    pub output_schema: JsonSchema,
    pub annotations: ToolAnnotations,
    pub source: ToolSource,        // Builtin | Mcp { server, tool }
    pub version: String,
}

pub struct ToolAnnotations {
    pub read_only: bool,
    pub destructive: bool,
    pub idempotent: bool,
    pub open_world: bool,
    pub parallel_safe: bool,
}
```

Descriptions are untrusted text. They may be shown to the model as documentation, never as system instructions. A descriptor cannot grant permission; annotations only inform policy.

## The model-visible tool

The only function tool advertised to the LLM is `run_code`:

```json
{
  "name": "run_code",
  "description": "Execute Python that calls the generated tools SDK. Return a JSON value as the program result.",
  "parameters": {
    "type": "object",
    "properties": {
      "code": { "type": "string" },
      "timeout_ms": { "type": "integer", "minimum": 1 }
    },
    "required": ["code"]
  }
}
```

The description identifies Python, the SDK location/summary, and the runtime's usage notes. The full generated SDK is provided as a prompt section (see below), not embedded in the tool schema. The tool schema may be omitted entirely if the model is answering without tools; when tools are available, `run_code` is always present.

No provider-hosted tool is ever advertised. In particular, provider-hosted/server-side web search is not supported; `web.fetch` (required) and `web.search` (host-side provider adapter, Exa first) are host-side code-mode bindings with Harutal policy, approval, network rules, SSRF checks, and audit (ADR 0016).

## Generated SDK

The host generates Python declarations from the active tool descriptors.

### Python

```python
from typing import TypedDict, Literal, NotRequired

class FsReadArgs(TypedDict):
    path: str
    offset: int | None
    limit: int | None

class FsReadResult(TypedDict):
    content: str
    bytes: int

async def fs_read(args: FsReadArgs) -> FsReadResult: ...
```

The runtime exposes a `tools` namespace:

```python
result = await tools.fs.read({"path": "src/lib.rs", "limit": 200})
```

### Naming rules

- Canonical tool names are stable identifiers used in the session log: built-ins use `namespace.name` (`fs.read`, `shell.exec`); MCP tools use `mcp__<server>__<tool>`.
- The code binding is a sanitized path: `tools.fs.read`, `tools.mcp.github.create_issue`. If a segment is not a valid Python identifier or is a Python reserved word, the SDK emits the subscript form `tools["mcp"]["github"]["create-issue"]` and documents the exact mapping.
- Every descriptor carries the canonical name, so the host logs the real tool regardless of the code spelling.
- The SDK is deterministic for a given tool set. Its digest is logged in `request/header` so replay can show exactly what the model saw.

### MCP projection

MCP is projected in two layers:

1. **Authority (always present):** generic broker bindings `tools.mcp.servers()`, `tools.mcp.search(query)`, `tools.mcp.describe(server, tool)`, and `tools.mcp.call({ server, tool, args })`. Every call is validated against the live `inputSchema` and authorized in the host. This path always works, even if no typed stubs were generated.
2. **Ergonomics (advisory):** deterministic typed stubs and an index generated from the current catalog for enabled servers/tools. Stubs describe names, arguments, and result types; they are regenerated when the catalog changes. The host never trusts a stub: it re-validates against the live descriptor and applies policy per call.

Large catalogs are disclosed lazily: `mcp.servers` lists server names/counts, `mcp.search` finds tools by name/description, `mcp.describe` returns one schema, and `mcp.call` executes. The SDK includes stubs only for tools that are allowlisted or recently used. Server `instructions` are exposed as data through `mcp.describe`/`mcp.servers`; they are never injected into the system prompt. MCP resources are read through `tools.mcp.resources.list/read` with an allowlisted URI scheme; prompts are surfaced as GUI actions, not autonomous model tools.

### Result and error shapes

- A successful call resolves to a lossless JSON value that conforms to the output schema. A tool may also return attachments (images, files); those are not part of the JSON value and are surfaced by the host according to the model's capabilities.
- A failed call throws a typed `ToolError(code, message, details)`. The model can catch and handle normal tool errors.
- A policy denial is also a `ToolError` with code `PERMISSION_DENIED` or `APPROVAL_DENIED`; the tool body never ran. A program may catch it, but the denial is logged and cannot be retried as if it succeeded.
- Exceeding the program's tool-call budget terminates the whole program with `TOOL_CALL_LIMIT`; catching errors cannot extend it.

## Code runtime contract

```rust
#[async_trait]
pub trait CodeRuntime: Send + Sync {
    async fn run(&self, spec: RunSpec, bindings: BindingHost) -> RunOutcome;
}

pub struct RunSpec {
    pub program: String,
    pub cwd: PathBuf,
    pub timeout_ms: u64,
    pub limits: RunLimits,          // output bytes, memory, calls, parallel calls
    pub sandbox: SandboxPolicy,
    pub state_owner: AgentId,       // owner of the persistent Monty worker
}

pub enum RunOutcome {
    Success { value: JsonValue, logs: String },
    Failure { kind: RunFailureKind, message: String, logs: String },
}
```

`CodeRuntime` is a host/test seam with one production implementation, the persistent Monty runtime; there is no language or backend selector. `RunFailureKind` is `exception`, `timeout`, `abort`, `worker_exit`, `invalid_output`, `output_limit`, `protocol`, or `sandbox_unavailable`. A failure is a program outcome, not a host panic. Runtime setup failures are typed errors returned to the loop.

The runtime also exposes a streaming event sink for `stdout`/`stderr`/print output, tool-call start/settle, approval waits, and suspension points. These events are appended to the session log and streamed to the GUI while the program runs; the final `RunOutcome` remains the bounded completion value.

### Worker lifecycle

Python/Monty is the only code-mode language and runtime (ADR 0003); there is no backend or language selector.

1. The host resolves the tool set, limits, and sandbox policy for the agent.
2. The host reuses the agent's persistent Monty worker, launching one under the OS sandbox if none is live (see [security.md](security.md)). The working directory is the session workspace unless policy allows another. Monty has no ambient authority; the worker still runs in the OS-sandboxed child process for crash isolation and defense in depth.
3. The worker exposes the `tools` namespace through Monty's async host functions and `TurnEvent` suspend/resume protocol. User stdout/stderr are captured as log output, never as protocol.
4. Binding requests and responses use Monty's typed host-call protocol. The host validates every request and response and enforces size limits in both directions.
5. When the program finishes, the worker returns the result or a typed error and remains alive for the agent's next step. On cancel, failure, policy change, tool-set change, or session end, the host reaps the worker and its process group.
6. On timeout, cancellation, output limit, or tool-call limit, the host rejects new calls, requests cooperative stop, waits a short grace, then kills the process tree and settles pending calls as cancelled. Output emitted after stop is discarded.

The GUI **Stop** command is always available while work is active and cancels at any moment: retry/backoff sleeps and protocol fallback, the in-flight model stream, the running program and nested tool/MCP calls, approval waits, compaction, skill authoring, and model discovery/fetch. Cancellation is prompt even when cooperative stop is ignored; completed effects remain logged and cancelled work is never auto-retried.

Monty's binding transport is separate from the program's stdout/stderr so that a program printing arbitrary bytes cannot corrupt protocol traffic.

### Persistent state

Per [ADR 0003](../adr/0003-code-mode-runtime.md), a **persistent worker per agent** is the only state model: variables and RLM context survive across steps. It is owned by exactly one agent, never shared, idle-evicted, and discarded on cancellation, sandbox change, tool-set change, worker failure, or session end. There is no fresh-per-call mode. Persistent state is untrusted and never restored from a session log.

## Limits

Defaults are configurable per user, per agent, and per program run (within a maximum):

| Limit | Default | Notes |
|---|---|---|
| Program timeout | 120 s | Includes nested tool calls; approval waits pause the execution clock and have a separate timeout |
| Maximum timeout | 600 s | Hard ceiling for model-requested overrides |
| Output bytes | 64 MiB | Combined logs + result; exceeding aborts |
| Memory | 512 MiB | Runtime heap/allocator limit plus a process RSS backstop |
| Tool calls per program | 2048 | Total attempts, including failures and denied calls |
| Parallel tool calls | 10 | Per program |
| Control message size | 128 MiB | Per request/response |

The host also enforces per-tool timeouts and session-level token/cost budgets.

## Policy and approvals

Policy runs in the host before a tool executes. It sees the tool descriptor, canonical name, arguments, source, current permission mode, workspace, and any standing grants.

### Permission modes

| Mode | Read inside workspace | Write inside workspace | Shell / execute | Network | Outside workspace |
|---|---|---|---|---|---|
| `read-only` | allow | deny | deny | deny | ask/deny |
| `workspace-write` | allow | allow | ask (allowlist can pre-approve) | ask | ask |
| `danger-full-access` | allow | allow | allow | allow | allow |

- Default mode is `workspace-write` with network `ask`.
- Per-tool and per-path rules can narrow or widen a mode. A wider rule is shown in the approval UI with its scope.
- A standing grant is either for the session or global; global grants are visible in Settings and can be revoked.
- Denied calls are logged with the rule that denied them. The approval UI shows the exact command, path, URL, or MCP tool and a preview of the effect where possible.

### Tool-specific defaults

- `fs.read`, `fs.list`, `fs.glob`, `fs.grep`: read-only; allowed in all modes inside the workspace.
- `fs.write`, `fs.edit`: write; allowed in `workspace-write` inside the workspace; outside requires approval.
- `shell.exec`: execute; requires approval by default; commands matching a user allowlist may be pre-approved. The sandbox limits the process even after approval.
- `web.fetch`: required host-side network tool, always registered; approval by default, subject to host allowlist, domain policy, SSRF checks, timeouts, and response caps. It does not depend on any search provider.
- `web.search`: host-side network tool registered only when the configured `SearchProvider` (first adapter: Exa; `web.search_provider = "exa"`) is available and its credential resolves. Same policy/approval/SSRF/audit path; provider-hosted search is never used. Filters the adapter does not support are rejected, not faked; no silent cross-provider failover.
- Plugin hooks are host lifecycle extensions (ADR 0014), never SDK tools: programs cannot invoke hook handlers directly. A hook `PreToolUse` deny blocks a pending binding call; `additional_context` is injected as untrusted user-role context, not as a tool result.
- MCP tools: annotations are untrusted hints. Default to approval-required. Only a server the user has marked trusted, or a specific tool grant, can lower the default; `readOnlyHint` alone never auto-approves. `destructiveHint` and unknown annotations require approval; `openWorldHint` counts as network. A changed tool definition (hash mismatch) requires re-approval.
- `skills.suggest`, `agents.*`, `tasks.*`: metadata/proposal operations; allowed inside the current session subject to the agent's tool allowlist and suggestion caps. `skills.suggest({ name, description })` records a pending suggestion under Data-root `pending/skills/`; it writes no skill content, spawns no subagent, and touches no live skill root. Only after the user clicks Add as project or Add as global does the host spawn the internal authoring subagent.
- **Skill roots follow normal permissions.** There is no skill-specific hard ban on direct writes. When the user explicitly asks the agent to create or edit a skill, `fs.*`, `shell.exec`, or MCP tools may write a live skill root if the normal permission, approval, and sandbox rules for that path allow it; skill writes are never auto-approved. The internal authoring subagent uses a separate strict policy: read-only session prefix and workspace, and write access only to its staging bundle; no shell, network, MCP, or live roots. Ordinary files under `pending/` are host-owned and not writable by ordinary workers.

### Web search provider trait (ADR 0016)

`harutal-web` owns the canonical web types and the provider boundary; `harutal-agent` registers the bindings and applies policy; `harutal-app` renders settings. Exa implements `SearchProvider` first; additional providers add adapters without changing the code-mode surface.

```rust
pub trait SearchProvider: Send + Sync {
    fn id(&self) -> &'static str;
    fn capabilities(&self) -> SearchCapabilities;
    async fn search(&self, request: SearchRequest, cancel: &CancellationToken)
        -> Result<SearchResponse, SearchError>;
}
```

- `SearchRequest`: `query` (1–500 chars), `count` (1–20; host caps model-visible count at 10), optional `recency`, `after`/`before`, `domains`/`exclude_domains` (≤20 each), `safe`, `locale`, deadline/cancellation.
- `SearchCapabilities`: supported filters, max results, snippet support, and provider-answer rejection (Harutal accepts ranked results only, never generated answers). Unsupported filters return a typed `unsupported_filter` error.
- `SearchResponse`: ordered, URL-deduplicated `{rank, title, url, snippet, published_at?, source?, provider}`; plain-text snippets capped per result (default 1,200 chars) and overall (default 64 KiB).
- `SearchError`: typed `credential_missing`, `credential_store_unavailable`, `invalid_request`, `unsupported_filter`, `rate_limited`, `timeout`, `provider_error`, `cancelled`, `response_too_large`, `protocol_error`.
- Credentials resolve host-side only from the OS keychain (or an explicit `env:<VAR>` reference); keychain absence/missing entry is an error, never fallback. Every provider call is cancellable, rate-limited, logged, and redacted.
- `harutal-web` also owns the required local `web.fetch` service (SSRF-safe DNS pinning, redirect validation, response caps, Markdown/text extraction); vendor extract services are not part of the initial trait.

## Built-in tools (initial set)

The exact names may be refined in the tool spec, but the initial surface is:

| Namespace | Functions |
|---|---|
| `fs` | `read`, `write`, `edit`, `list`, `glob`, `grep`, `stat` |
| `shell` | `exec`; background jobs via `jobs.list/get/kill` |
| `web` | `search`, `fetch` (host-side only; `fetch` required and always available; `search` registered only when the configured provider (Exa first) is available with a resolved credential; no provider-hosted search) |
| `skills` | `list`, `load`, `validate`, `suggest` |
| `agents` | `spawn`, `list`, `message`, `wait`, `interrupt`, `rlm` |
| `tasks` | `create`, `list`, `get`, `claim`, `complete`, `release`, `reopen`, `reassign` |
| `context` | `stats`, `compact` (per-block actions; complete compaction is host/user-triggered) |
| `ui` | `ask_user`, `present` |
| `mcp` | dynamic server/tool namespace |

Tools are added only when their permission class, result shape, and cancellation behavior are specified. A tool without a policy classification cannot be registered.

## Rendering and attachments

- The UI renders tool results by tool: file edits as diffs, shell as terminal output, web as a link card, images as thumbnails, MCP as a generic JSON/result card.
- Attachments are stored as blobs and referenced by id. A tool result may include `attachments: [{id, kind, name}]`.
- The host decides whether an attachment is shown to the model: only if the model's capability record accepts that modality and the attachment policy allows it. Otherwise the model sees a text description and a path/id it can pass to another tool.
- Large outputs are truncated only in the model projection (with a marker); the full original stays in the log.
