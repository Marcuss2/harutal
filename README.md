# Harutal

Harutal is a local-first desktop AI-agent harness written in Rust. Models work in **code mode**: they write Python (via Pydantic Monty) against a generated host-tool SDK instead of emitting native JSON tool calls.

> **Status: v0.0.1.** Harutal is a runnable single-agent Linux desktop coding harness; all six v1 milestones are complete (see the [roadmap](docs/roadmap.md) and [milestone 6 gate](docs/plans/milestone-6-dogfood-and-hardening.md)). Work continues on the post-v1 backlog under the [ADR index](docs/adr/README.md): recent work is GUI (workspace layout, context tape, review, mission control) and the session memory dict decision ([ADR 0042](docs/adr/0042-session-memory-dict.md), not yet implemented).

## V1 scope

V1 is a **single-agent, Linux desktop, code-mode coding harness with text and user-attached image input**. It is done when a user can use it to read, modify, build, and test the Harutal repository itself.

- **Native desktop GUI (egui/eframe):** workspace/session list, streaming transcript with image previews, composer with Send/Stop and image attachments (picker, drag/drop, paste), approvals, errors, and Settings for every v1 field.
- **OpenAI-compatible LLM layer:** Chat Completions and Responses through Harutal's own wire crate (`reqwest` + `serde_json`; no catalog, no third-party provider wire code, no Anthropic code); explicit protocol choice; per-provider `response_state` (`autodetect` default: starts stateful with a one-token preflight probe, falls back to stateless when the provider rejects or ignores stateful continuation, and caches the resolved mode per provider; explicit `stateless` sends `store: false` and full history with no probe or `previous_response_id`; explicit `stateful` Responses sends `store: true` + `previous_response_id` with a retention caveat, encouraged for media-heavy sessions; chain tip advances only on completed accepted responses and reminders are transition-only); block-scoped reasoning replay; streaming, model capability overrides with a 1,000,000 context baseline, and no provider-hosted tools.
- **Image input (ADR 0018):** user-attached PNG/JPEG/WebP screenshots/images in user messages, stored as per-session content-addressed blobs, gated by the model's `image_input` capability, and sent as inline base64 image parts in both protocols. No image tools, output/generation, remote URLs, audio, or video.
- **Code mode:** Python/Monty persistent worker per session, generated SDK, and built-in tools `fs.read/list/glob/grep/write/edit`, `shell.exec`, and `context.stats/compact/recall`.
- **Agent loop and compaction:** one default agent, append-only sessions, block-aware SelfCompact (frozen block footers, summary tags and re-compaction, coding rubric, three tiers: soft/hard reminder, enforcement without withholding completed output, complete fallback; stateless tail reminders / stateful transition-only reminders; 1M-baseline ratios; `context.recall`; `drop_images_before` `"bN"` or `"active"`), Stop at any time.
- **Configuration and instructions:** XDG roots, TOML config edited through the GUI with provenance, OS-keychain credentials with an unencrypted user-only 0600 fallback file (`$XDG_DATA_HOME/harutal/credentials.toml`), or explicit `env:` credentials, and an `AGENTS.md` chain.
- **Permissions:** `read-only`, `workspace-write` (default), and `danger-full-access`; workspace-confined file tools and approval-gated shell execution.

## Post-v1 backlog

- MCP servers (stdio, remote HTTPS, OAuth) and Agent MCP support
- Skills (`.agents` format), skill suggestions/authoring, bundled skills
- Agent Plugins 1.1 and hooks
- Session memory dict (`memory.session`, [ADR 0042](docs/adr/0042-session-memory-dict.md)): a log-backed JSON dict the model uses from code mode. Decided, not yet implemented; the earlier memory tool surface, scopes, and Turso store ([ADRs 0011/0012/0022](docs/adr/README.md)) are reopened
- Audio, video, other non-image attachments, image output/generation, and image/tool-produced images
- Web search and host-side web fetch
- Named agents (GUI-configured, selectable), resumable RLM recursive calls, teammates, and task board
- OS sandboxing/network proxy/security hardening, macOS/Windows targets, installers, theming/accessibility polish, analytics/cost, provider-specific discovery adapters

## Explicitly out of scope

- Headless/CI mode — [`pi`](https://github.com/badlogic/pi-mono) covers that use case (ADR 0009).
- Browser/WebView-based GUI.
- Anthropic APIs.
- Native JSON tool-calling mode.

## Design principles

1. **The session log is the source of truth.** Turns, messages, tool calls, programs, compactions, and errors are append-only events; the UI and model history are projections.
2. **One execution surface.** Every host tool call is made from model-written Python and passes through the same host policy, approval, logging, and error pipeline.
3. **The user owns the configuration.** Discovery only prefills fields; every v1 value can be overridden in the GUI with provenance.
4. **Stop always works.** Stop cancels streams, retry waits, programs, shell processes, approvals, compaction, and discovery immediately.
5. **Context is a budget.** The model is reminded to compact blocks with frozen ids/footers and can recall dropped content; enforcement and a host-owned complete-summary fallback prevent silent overflow.
6. **Post-v1 work is governed.** New surfaces land only through their owning ADR/design spec; v1 remains the baseline.

## Repository layout

```text
.
├── Cargo.toml                 Rust workspace (edition 2024)
├── crates/
│   ├── harutal-core/          Domain vocabulary, events, errors, capability types
│   ├── harutal-config/        XDG config schema, validation, GUI-safe writes, credential refs, AGENTS.md chain
│   ├── harutal-store/         Append-only session log and projections
│   ├── harutal-llm/           Own OpenAI Chat Completions/Responses wire crate (reqwest + serde_json), model discovery
│   ├── harutal-runtime/       Python/Monty code-mode runtime and generated SDK
│   ├── harutal-agent/         Agent loop, tools, policy, approvals, compaction
│   ├── harutal-app/           egui/eframe desktop GUI
│   └── harutal-{skills,mcp,memory,web}/  Post-v1 scaffolds (excluded from the workspace)
├── docs/
│   ├── adr/                   Architecture Decision Records (0017 controls v1 scope)
│   ├── design/                v1 specs; post-v1 specs are marked
│   ├── research/              Source-cited research notes
│   ├── vision.md              Product vision and vocabulary
│   ├── architecture.md        v1 system architecture
│   ├── roadmap.md             v1 milestones
│   ├── agent-handbook.md      Engineering rules for agents
│   └── open-questions.md      V1 decisions to confirm
├── examples/                  Example v1 config and AGENTS.md
└── AGENTS.md                  Repository agent instructions
```

## Documentation map

- [V1 scope ADR](docs/adr/0017-v1-bootstrap-scope.md) and [image-input amendment](docs/adr/0018-v1-image-input.md)
- [Vision and vocabulary](docs/vision.md)
- [Architecture](docs/architecture.md)
- [Roadmap](docs/roadmap.md)
- [Agent handbook](docs/agent-handbook.md)
- [Design specifications](docs/design/README.md)
- [ADRs](docs/adr/README.md)
- [Research index](docs/research/README.md)
- [Open questions](docs/open-questions.md)
- [Release process](docs/release.md) and [Changelog](CHANGELOG.md)
- [Contributing](CONTRIBUTING.md) and [Security](SECURITY.md)

## Development

Tooling and tasks are managed with [`mise`](https://mise.jdx.dev) (`mise.toml`) using the latest stable Rust toolchain (workspace MSRV `1.100.1`; pinned eframe 0.38.1 and Monty 1.7.0 need at most 1.98). Workspace crate versions, shared dependency versions, and lints are centralized in the root [Cargo.toml](Cargo.toml).

```sh
mise install
mise run hooks    # install pre-commit and pre-push git hooks (prek.toml)
mise run check    # mise-fmt, fmt, typos, clippy, test, doc, deny, machete
mise run build    # build the desktop app and its Monty worker
mise run app      # build and launch the Harutal desktop GUI
```

See [AGENTS.md](AGENTS.md) for the rules that apply to coding agents and contributors.

## License

Harutal is licensed under **MITNC-1.1** (`LicenseRef-MITNC-1.1`), the MIT + No Capture License. See [LICENSE](LICENSE). It is a source-available license based on MIT with an exclusion for specified AI model providers and capture uses; it is not an OSI-approved license.
