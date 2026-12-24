# Harutal v1 — Multi-Agent Implementation Plans (Milestones 1–6)

Orchestrator-ready implementation plans for building Harutal v1 from the empty crate scaffolds to v1 exit criteria. Every milestone is structured into **serial contract waves**, **parallel subagent implementation waves with disjoint file ownership**, and an **integration + adversarial review wave**.

## Milestone index

| Milestone | Crates touched | Plan | Prerequisite |
|---|---|---|---|
| **M1 — Core, store, config, instructions** | `harutal-core`, `harutal-store`, `harutal-config` | [milestone-1-core-store-config.md](milestone-1-core-store-config.md) | None |
| **M2 — LLM wire layer** | `harutal-llm` (+ shared strict mock server test crate/helper) | [milestone-2-llm-layer.md](milestone-2-llm-layer.md) | M1 merged & green |
| **M3 — Runtime, tools, permissions** | `harutal-runtime`, `harutal-agent` (tools/policy/redactor) | [milestone-3-runtime-tools-permissions.md](milestone-3-runtime-tools-permissions.md) | M1 merged & green *(can overlap M2 once M1 lands!)* |
| **M4 — Agent loop & compaction** | `harutal-agent` (actor/loop/compaction), `harutal-store` (any projection hooks) | [milestone-4-agent-loop-and-compaction.md](milestone-4-agent-loop-and-compaction.md) | M2 + M3 merged & green |
| **M5 — Minimal desktop GUI** | `harutal-app`, `.github/workflows/ci.yml` | [milestone-5-minimal-gui.md](milestone-5-minimal-gui.md) | M4 merged & green *(thin shell can start after M1 if desired)* |
| **M6 — Dogfood & v1 hardening** | All 7 v1 crates | [milestone-6-dogfood-and-hardening.md](milestone-6-dogfood-and-hardening.md) | M5 merged & green |

> **Parallelism across milestones:** **M2 (`harutal-llm`)** and **M3 (`harutal-runtime` + `harutal-agent` tools/policy)** depend only on **M1** and touch completely disjoint crates. An orchestrator with enough parallel subagents can run M2 and M3 concurrently right after M1 passes its gate.

---

## Orchestrator playbook

### 1. Non-negotiable rules for every subagent
Include these verbatim in every subagent brief:
- **V1 scope only ([ADR 0017](../adr/0017-v1-bootstrap-scope.md)):** Never add or depend on `harutal-skills`, `harutal-mcp`, `harutal-memory`, or `harutal-web`. No MCP, skills, plugins/hooks, memory tools, web search/fetch, audio/video, image tools/output, named agents, RLM, teammates, OS sandboxing, or cost analytics.
- **Dependency direction ([architecture.md](../architecture.md)):** Strictly acyclic:
  `harutal-core ← {harutal-config, harutal-store, harutal-llm, harutal-runtime} ← harutal-agent ← harutal-app`.
- **Single-writer file ownership:** Never edit files outside your assigned paths. **Only the orchestrator (Wave 0 / Integration Wave)** edits workspace `Cargo.toml`, crate `Cargo.toml`, `deny.toml`, or top-level `src/lib.rs` module lists — preventing Cargo lockfile and merge collisions across parallel workers.
- **No silent spec deviations:** If a crate API (e.g., `monty-pool`, `keyring`, `eframe`) conflicts with a spec detail, stop and report the exact conflict to the orchestrator before inventing a workaround.
- **No live network or API keys in tests:** All tests run deterministically offline against loopback mock HTTP servers, recorded SSE fixtures, temp XDG roots, and temp workspaces.
- **Canonical vocabulary:** Use the exact names from [docs/glossary.md](../glossary.md) and the diagrams in [docs/design/diagrams/README.md](../design/diagrams/README.md).

### 2. Standard wave structure per milestone
1. **Wave 0 — Spike & Contract Freeze (Orchestrator or 1 Subagent, serial):**
   - Resolve external crate APIs/features/licenses (`cargo deny check --all-features`).
   - Add dependencies to workspace/crate `Cargo.toml`, scaffold module files (`mod foo;`), and lock public types/traits so downstream parallel subagents compile against stable signatures.
2. **Wave 1..K — Parallel Implementation (2–5 Subagents simultaneously):**
   - Each subagent owns a disjoint set of `.rs` files and its module unit/integration tests.
   - If using isolated git worktrees/branches per subagent, merge back cleanly between waves and run `cargo test --workspace` before launching the next dependent wave.
3. **Final Wave — Integration, Behavioral Suite & Adversarial Review (2 Subagents + Orchestrator):**
   - **Integrator Subagent:** Wires modules together, adds cross-module integration/behavioral tests, fixes any compiler/clippy/fmt issues.
   - **Adversarial Spec & Security Reviewer Subagent (read-only):** Audits the milestone diff line-by-line against the owning ADRs, design specs, [compaction-behavioral-tests.md](../design/compaction-behavioral-tests.md), and [security.md](../design/security.md); reports any missed edge case, silent fallback, secret-leak path, or untested requirement before merge.
4. **Milestone Exit Gate (must all pass before committing & advancing):**
   ```bash
   cargo fmt --all --check
   cargo clippy --workspace --all-targets -- -D warnings
   cargo test --workspace
   cargo deny check --all-features
   ```
   Then commit to `main` and push to `origin` per [AGENTS.md](../../AGENTS.md).

### 3. Subagent brief template
When spawning any subagent, pass:
1. **Role & Milestone/Wave** (e.g., `M1-W1B: JSONL Log & Recovery Engineer`).
2. **Required reading:** exact file paths (owning ADR, design spec, relevant `.puml` diagram, `docs/glossary.md`).
3. **Write scope (exclusive):** exact files/directories this subagent may create or modify.
4. **Read-only contracts:** crate APIs landed in Wave 0.
5. **Requirements & edge cases:** copied directly from the milestone plan below.
6. **Required tests & verification command:** e.g., `cargo test -p harutal-store` + `cargo clippy -p harutal-store --all-targets -- -D warnings`.
7. **Return format:** summary of implemented types/files, test names + pass counts, and any spec ambiguity or blocker discovered.
