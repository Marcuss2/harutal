# Git repositories, workspaces, and worktrees

**Accessed:** 2026-12-23 · **Status:** Research note for the post-v1 target, not a v1 deliverable ([ADR 0017](../adr/0017-v1-bootstrap-scope.md)).

> **Decision update (2026-12-23):** No automatic reaping by default. Retained/stale managed worktrees produce a warning with the amount of disk space they use; cleanup is user-initiated, and auto-reap is available only as an opt-in setting (default off). See §5.4.

**Question.** How do coding-agent harnesses model repositories, workspaces, sessions, and parallel worktrees, and what should Harutal's post-v1 design be?

**Method.** Inspected the installed DeepSeek Harness (DSH) `0.3.0-rc.4` docs and package sources under `/usr/lib/node_modules/@deepseek-ai/dsh`, plus the active user profile under `/home/vrbkam/.dsh/profiles/web`; read primary documentation for Codex, Claude Code, Cursor, OpenCode, Aider, Amp, Goose, and OpenHands. Local DSH paths are abbreviated below and listed in full in §9. Web sources were treated as untrusted data. Where a point is inferred or documentation is thin it is labelled.

---

## 1. Summary and recommended direction

1. **Do not equate a workspace with a Git repository.** DSH and Goose treat a workspace as a user-selected directory and session container; Git checkouts and worktrees are runtime states inside or alongside it. Harutal should keep **Workspace** as a durable logical project anchor, **Repository** as a Git common directory, **Checkout** as one working tree, and **Session working directory** as mutable per-session state. This avoids re-creating workspaces whenever a session enters a worktree or a repo is absent.
2. **A worktree is a session/task isolation mechanism, not a workspace type.** Codex, Claude Code, Cursor, OpenCode, OpenHands, Amp, and DSH all provide per-session or per-agent linked checkouts; none requires the worktree to become a separate workspace. Harutal should offer **New session in worktree** (opt-in) and **teammate-writer isolation by default**, with one writer lease per checkout.
3. **Keep the session log append-only and Git as the live authority.** Log binding snapshots, host cwd moves, worktree lifecycle, and explicit Git operations as events/tool calls; never treat cached branch/status or a session snapshot as ground truth. On startup, reconcile tracked worktree records with `git worktree list --porcelain` and surface orphans instead of deleting them.
4. **Do not grant workers raw write access to the shared Git directory.** A linked worktree's shared Git dir holds `hooks/`, `config`, and other worktrees' admin state. DSH explicitly grants the whole directory (including hooks/config); Claude Code makes it work but treats permission approvals/plugins as shared. Harutal should keep `.git` read-only to code-mode workers and route Git writes through a **host Git service** with sanitized env and hooks/filters disabled by default. Shell Git writes become an explicit, warned opt-in.
5. **Cleanup is user-controlled and space use is visible.** Cursor's docs say cleanup does not read Git status and removes worktrees with uncommitted or unpushed work; Amp's worktree action deletes the branch too. Harutal must **never auto-reap by default**: retain managed worktrees, show a warning with the disk space stale/retained checkouts occupy, and remove only through a user-initiated, non-force cleanup of clean/unlocked/inactive checkouts that keeps branches. Automatic reaping is an opt-in setting (off by default). Ignored files (`.env`, build output) are called out in the warning and require explicit confirmation before manual removal; branch deletion is a separate confirmed action.
6. **Trust follows the repository, executable approvals follow content.** Project instructions/skills come from the active checkout, so moving to a worktree reloads them. Workspace trust can inherit across linked worktrees of the same repository; hooks/plugins remain content-hash-approved, so a branch with modified hook/plugin files is not auto-trusted.
7. **Ignored and untracked files do not travel with a worktree.** Harutal's project-cleanliness rule (no `.harutal/` files) rules out a repo-owned include file at first; use a user-configured copy list and optional setup command under workspace settings, with explicit warning about secrets and symlinks.
8. **Phase the work.** First ship workspace/repo awareness, session binding events, read-only Git tools, managed worktree sessions, leases, and safe cleanup. Then add host-mediated staged/commit/branch/merge/rebase/push operations and conflict UI. Parallel teammates, multi-root/references, and durable review snapshots come later.

---

## 2. DeepSeek Harness (DSH) findings

DSH is the closest reference implementation but is more permissive in several places. Its model is split into composable packages/plugins rather than baked into one agent loop.

### 2.1 Workspace, session, and working directory

- **Workspace is a directory record, not a repo.** A DSH workspace has a stable UUID, canonical `realpath`, display title, creation time, and an ordered account of session ids; the directory may be non-Git. Membership validates each session's immutable `SessionHeader.cwd` against the workspace path. Deleting a workspace removes only the record/account, never files, logs, or live sessions; missing directories are reported, not deleted ([DSH-WS], Identity and registry). The default workspace is `default-workspace` under Documents ([DSH-WS], Default Workspace initialization).
- **Workspace bootstrap is header-based.** On first start DSH groups persisted sessions by canonical header `cwd`; later sessions join only through explicit `attachSession`. Session create records the chosen workspace path as the session's initial `cwd` in the immutable header ([DSH-WS], Identity/registry; [DSH-PERSIST], `SessionHeader`).
- **Session cwd can move; the header stays the origin.** A `workingDirectory` projection owns the effective directory; each Host move appends a `workspace-root/change` event with the new `cwd`, validates through the filesystem provider, queues a visible model notice, and leaves existing processes in their old directories. A missing directory recovers to the original project when available ([DSH-WD]).
- **Model sees the current directory through runtime context**, not the system prompt, so a move appends a snapshot rather than rewriting the stable prefix ([DSH-WD]; `dsh-working-directory-context` README).

### 2.2 Worktrees

DSH's experimental worktree service is the most complete open implementation inspected:

- **Pool and lifecycle.** Default checkout pool is `<current checkout root>/.agents/worktrees/<name>` (writes a `.gitignore` containing `*` when it creates the pool). Generated names use `dsh-` plus session-derived hex. `ctx.worktrees.create(agent, { name?, from?, fetch? })` resolves a local commit (HEAD default), creates a new branch and checkout, then moves the session there. `enter` enters a registered worktree in the pool of the checkout the session is in; `exit` returns the session to its source checkout. Branch and directory remain after exit ([DSH-WT]).
- **Isolation is explicit and limited.** Creation does not copy staged, unstaged, untracked, or ignored files; does not initialize submodules; pins a base commit; optional `fetch: true` fetches only one remote-tracking branch. Checkout skips Git filters and can fail on missing partial-clone objects; Git LFS stays as pointer files ([DSH-WT]).
- **Model surface is navigation only.** `enter_worktree` and `exit_worktree` are the model tools; listing, inspection, commits, merges, and branch removal are outside them. Git writes use shell or the Forge panel ([DSH-TOOLWT]).
- **Events and cleanup.** Creation/entry append `plugin:worktree/created` and `plugin:worktree/entered` records. On workspace archive, DSH schedules non-force `git worktree remove` for the first checkout the session created; it retains the checkout if any unarchived session still refers to it, if dirty/untracked, if submodules are initialized, if locked/detached/mismatched, or if `retainOnArchive` is set. The branch always remains. `restore` can re-checkout a removed worktree from recorded path/branch/base commit, but cannot recover uncommitted changes ([DSH-WT]).
- **Forge UI layer.** The experimental Forge panel adds a new-session worktree option (base ref, branch name), holds the first message until creation completes, shows worktree cards/created state, and provides local-change diffs plus stage/unstage/restore/reindex operations; it binds branches to code-host change requests. It is a plugin layer over the worktree service, not part of the core agent loop ([DSH-FORGE]; [DSH-Forge upgrade note]).

### 2.3 Sandbox, Git directory access, and `.git`

- DSH's `workspace-write` boundary follows the session's current directory. The `dsh-sandbox-policy-git` plugin adds a grant so a session at the top level of a linked worktree can write the shared Git directory (usually `<repo>/.git`) for `git add`/`commit`/etc. It validates the `.git` file layout and worktree registry, re-reads on Agent creation, after every Host cwd move, and before each model request, and removes the grant on move ([DSH-GITGRANT]).
- **The grant covers the whole Git directory, including `hooks`, `config`, and other worktrees' admin directories.** DSH's own docs warn this executes hooks/config from the repository and say the grant is for trusted tasks; it registers nothing on Windows. A subdirectory of a worktree or a submodule checkout does not qualify ([DSH-GITGRANT]).
- I found **no documented default `.git` write-protection** in DSH file tools; confinement is by workspace root plus sandbox policy/grant. This contrasts with Harutal v1, which denies file-tool writes to `.git` internals by default ([DSH-SANDBOX]; Harutal [design/security.md](../design/security.md)).

### 2.4 Instructions, skills, plugins, and trust

- **Instructions follow the active checkout.** `dsh-agent-instructions` defaults the project root marker to `.git`, loads `AGENTS.md`/`CLAUDE.md` from project root down to cwd plus local overlays and user-global files, and reloads the project chain when the session changes directory or execution host. It discovers deeper files through successful file operations, not a continuous watcher ([DSH-INSTR]).
- **Skills use nearest `.git` root.** Project root is the nearest ancestor containing `.git`, else cwd; skills can come from `<projectRoot>/.agents/skills` ([DSH-SKILLS]). Moving into a worktree thus changes the skill/instruction root.
- **No project trust ledger found.** In the installed docs/source I found no DSH equivalent of a workspace trust prompt/ledger; plugins are installed per profile, and execution is controlled by sandbox mode plus approvals. This is an absence-of-evidence observation, not proof that no plugin adds one.
- **Installed profile plugins show the ecosystem pattern.** The active web profile enables the Forge bundle plus third-party plugins. `dsh-better-sidebar` adds per-session file/Git views (source control, read-only commit graph, commit-message generation) and follows a linked worktree by deriving its active root from the session's tool-call paths and `git rev-parse --show-toplevel`, checking whether `--absolute-git-dir` differs from `--git-common-dir` so submodules are not adopted ([DSH-BETTER]); `dsh-subagent-workspace-ui` adds subagent views scoped by workspace/session ([DSH-SUBAGENTUI]). Neither replaces core session isolation.

### 2.5 Per-turn changed-files snapshots

`dsh-workspace-changes` takes Git snapshots of the working tree at turn start/end using a temporary index and object directory (the repository's index/worktree/refs are untouched), captures whole files around file-tool edits, lists nested repos/submodules as gitlinks, and appends one log-only `workspace/changes` event per turn. Without Git only file-tool edits are listed. Summaries/diffs live in Host memory and are lost on restart; large untracked trees consume temporary space. This is a useful pattern for review cards, but it is not a durable content store ([DSH-CHANGES]).

---

## 3. Other harnesses

| Harness | Workspace / repo model | Worktree / isolation behavior | Git operations and UI | Instructions, trust, ignored files | Cleanup / cautions |
|---|---|---|---|---|---|
| **Codex (app + CLI)** | Project directory; worktrees require a Git repository. CLI `--cd`, `--add-dir` for extra writable dirs, `--trust` for project/hook trust ([Codex CLI reference](https://learn.chatgpt.com/docs/cli/reference)). | App Worktree chats create a managed worktree under `$CODEX_HOME/worktrees` (configurable); default detached HEAD at selected base commit; CLI has `--worktree` for interactive/fork/exec, local execution only ([Codex Worktrees](https://learn.chatgpt.com/docs/environments/git-worktrees), [Codex CLI](https://learn.chatgpt.com/docs/cli/reference)). Handoff moves a chat between Local and Worktree; uncommitted source changes are applied into a new managed worktree. | Create branch here, commit/push/PR from worktree or handoff to Local; local environments/setup scripts configured in `.codex` project folder ([Codex Local environments](https://learn.chatgpt.com/docs/environments/local-environment)). | `.worktreeinclude` (repo file) copies matching gitignored files (skips symlinks/existing files); `AGENTS.override.md` copied automatically. Ignored files otherwise absent ([Codex Worktrees](https://learn.chatgpt.com/docs/environments/git-worktrees)). | Keeps 15 recent managed worktrees by default; pins/in-progress protected; saves a snapshot before deletion and offers restore; archiving a chat deletes its managed worktree ([Codex Worktrees](https://learn.chatgpt.com/docs/environments/git-worktrees)). |
| **Claude Code** | Project/current checkout; each worktree session is isolated under `.claude/worktrees/<name>` on branch `worktree-<name>`; trust dialog required for interactive `--worktree` ([Claude Worktrees](https://code.claude.com/docs/en/worktrees)). | `EnterWorktree`/`ExitWorktree`; subagents can set `isolation: worktree`; background sessions move to their own worktree before editing. Isolation blocks Edit/Write to the main checkout, Bash whose cwd resolves to main checkout, and recognizable Git redirects; it cannot catch `cp`/scripts/unknown paths ([Claude Worktrees](https://code.claude.com/docs/en/worktrees), [Claude Agents](https://code.claude.com/docs/en/agents)). | Git stays available; hooks run with `${CLAUDE_PROJECT_DIR}` pinned to the main checkout but `cwd` following the worktree; plugin/permission approvals and untracked skills/agents/commands read through from main checkout; WorktreeCreate/Remove hooks allow SVN/Perforce/Mercurial ([Claude Worktrees](https://code.claude.com/docs/en/worktrees)). | `.worktreeinclude` uses `.gitignore` syntax and copies only gitignored matches. Subagent worktrees inherit instructions from the main conversation and skip the worktree root's `CLAUDE.md`/rules ([Claude Worktrees](https://code.claude.com/docs/en/worktrees)). | Exit checks changed/untracked files, submodule work, commits; gitignored files do not count. Clean unnamed worktrees auto-remove; named prompt. Locks protect first run; periodic sweep removes old clean subagent/background worktrees, keeps dirty/unpushed; non-interactive runs leave locks until sweep ([Claude Worktrees](https://code.claude.com/docs/en/worktrees)). |
| **Cursor / Grok Build Agents Window** | Agents Window is multi-workspace across repos; each agent task can get its own isolated Git checkout ([Cursor Agents Window](https://cursor.com/docs/agent/agents-window)). | Worktrees created per agent from the Agents Window; `/worktree` and `/best-of-n` in IDE; setup commands configured in `.cursor/worktrees.json` (`setup-worktree-unix`, `setup-worktree-windows`, fallback) ([Cursor Worktrees](https://cursor.com/docs/configuration/worktrees)). | Review/diff in Agents Window, create commit/PR from worktree, `/worktree` skills. | Docs show copying `.env`/migrations via setup scripts; no include-file semantics documented. | **Danger signal:** cleanup keeps at most `cursor.worktreeMaxCount` (default 25) across workspaces on an interval; it skips only worktrees created in last 10 min, held by another window, or running an agent. It explicitly **does not read Git status**, so dirty/untracked/unpushed worktrees are eligible for deletion. Note: on access this cursor.com page rendered under Grok Build branding/canonical docs.grok.com ([Cursor Worktrees](https://cursor.com/docs/configuration/worktrees)). |
| **OpenCode** | Project config discovered upward; `Location` is active directory; project worktree boundary is enforced by `external_directory` permission (allowed by default; add ask/deny rule) ([OpenCode Permissions](https://opencode.ai/docs/permissions)). | Configurable worktree parent `worktree.directory` (relative to canonical checkout, absolute, or `~`), default under server data `worktree/<project-id prefix>`; Git is default strategy, plugins can register a strategy. Code-mode tools: `worktree_create`, `worktree_list`, `worktree_remove(force)` and `session.move` into a worktree ([OpenCode Config](https://opencode.ai/docs/config/), [OpenCode Tools](https://opencode.ai/docs/tools/)). | Worktree remove uses `edit` permission on directory; Git inspection/push can be allow/ask/deny rules over shell commands; references add external local/Git checkouts as named context without granting permissions ([OpenCode Permissions](https://opencode.ai/docs/permissions), [OpenCode References](https://opencode.ai/docs/references)). | Instructions load global plus `AGENTS.md` from workspace up to project root; `CLAUDE.md` fallback; nested files load on discovery; worktree move carries instruction state and updates. External references share cached checkouts that can reset in background ([OpenCode Instructions](https://opencode.ai/docs/instructions), [OpenCode References](https://opencode.ai/docs/references)). | Worktree removal deletes worktree; `force` discards uncommitted changes. Snapshots are separate internal Git object DB, scope active directory in a worktree, capture tracked + non-ignored untracked ≤2 MiB, exclude ignored/outside dirs/git metadata; `/undo` warns overwrites/not backup; no commits/refs/indices changed ([OpenCode Snapshots](https://opencode.ai/docs/snapshots/)). |
| **Aider** | Works best in a Git repo; asks to create one if absent; one current checkout/working directory. | No worktree-per-session isolation documented; concurrent sessions share the checkout. | Auto-commits each AI edit with descriptive message; pre-commits dirty files before editing; `/undo`, `/diff`, `/commit`, `/git`; optional attribution; `--no-auto-commits`, `--no-dirty-commits`, `--no-git` ([Aider Git](https://aider.chat/docs/git.html)). | No project instruction/trust model discussed on the Git page. | Dirty-file pre-commit separates user changes, but auto-committing everything can clutter history; `--no-git` loses undo safety. No per-agent isolation. |
| **Amp** | Runner serves project directories; Orbs are cloud sandbox environments for multi-repository projects ([Amp Runners](https://ampcode.com/docs/cli/runners), [Amp Orbs](https://ampcode.com/docs/orbs)). | Runner creates worktree as a sibling (`~/code/amp` → `~/code/amp-fix-flaky-login-test`), branch and folder named from input, based on current HEAD; uncommitted changes remain in original checkout; thread starts in it ([Amp Worktrees](https://ampcode.com/news/one-runner-many-worktrees)). | Thread UI includes worktree action; Orbs sync changes back via `amp sync` with detached checkout handling when a branch is already checked out elsewhere ([Amp Orbs](https://ampcode.com/docs/orbs)). | Orbs clone project repos and run setup; secrets/env scoped; sync copies only primary repo, not extra repos in multi-repo projects ([Amp Orbs](https://ampcode.com/docs/orbs)). | Archive and Remove Worktree runs `git worktree remove` and deletes the branch; docs do not mention a dirty/unpushed check before that action ([Amp Worktrees](https://ampcode.com/news/one-runner-many-worktrees)). |
| **Goose** | Single active session working directory; desktop directory switcher; CLI uses launch directory; sessions persisted in local SQLite ([Goose Session Management](https://goose-docs.ai/docs/guides/sessions/session-management/)). | No worktree isolation documented. MCP Roots exposes exactly **one** root per session (the current working directory); docs explicitly state no multi-folder workspace and update roots on directory change ([Goose MCP Roots](https://goose-docs.ai/docs/guides/mcp-roots/)). | No first-party Git UI/worktree tool found in inspected docs; tools/extensions handle repository work. | Working-directory boundary shared with MCP extensions; no project trust ledger described in inspected pages. | Thin evidence: absence of worktree feature in docs is not proof it cannot be added by an extension. |
| **OpenHands** | Agent Canvas conversations run in a runtime: Local, Worktree (when a folder/repo is open), or Docker ([OpenHands Docker runtime](https://docs.openhands.dev/openhands/usage/agent-canvas/backend-setup/docker-execution)). Cloud Clone-and-Attach shallow-clones repo into `/workspace/<repo>`, runs `.openhands/setup.sh`, attaches conversation ([OpenHands Clone and Attach](https://docs.openhands.dev/cookbook/clone-and-attach)). | Worktree runtime creates a worktree for a conversation; Settings → Runtime configures base branch/ref and branch prefix. Child conversations default to isolation `worktree`; if no usable base commit, child falls back to shared workspace and reports which it got ([OpenHands Local Server](https://docs.openhands.dev/sdk/guides/agent-server/local-server)). Docker isolates each conversation in a container with bind-mounted host workspace; conversations sharing a host workspace share files ([OpenHands Docker runtime](https://docs.openhands.dev/openhands/usage/agent-canvas/backend-setup/docker-execution)). | Repository customization via `.openhands/setup.sh` and `.openhands/hooks.json` (including Stop quality gates) ([OpenHands Repository Customization](https://docs.openhands.dev/openhands/usage/customization/repository)). | Workspace isolation example uses Claude-style PreToolUse hooks to block `cd`/writes outside assigned dir for parallel local conversations; described as an example, not universal core behavior ([OpenHands Workspace Isolation](https://docs.openhands.dev/cookbook/workspace-isolation)). | Docker containers stop after idle TTL and restart; workspace persists. Worktree cleanup policy not detailed in the inspected pages. |
| **DeepSeek Harness (DSH)** | Workspace = canonical directory record with UUID/title/session account; session header holds immutable origin cwd; mutable working-directory projection per session ([DSH-WS], [DSH-WD]). | Pool under `<checkout>/.agents/worktrees/<name>`; `enter_worktree` creates/enters, `exit_worktree` returns; pin local base or fetch one remote branch; no copy of dirty/untracked/ignored; no submodule init; Forge panel adds creation UI ([DSH-WT], [DSH-TOOLWT], [DSH-FORGE]). | Model only navigates worktrees; Git inspection/stage/unstage/restore/reindex and change-request binding via Forge plugin; commits/push via shell/forges; linked-worktree grant covers full Git dir ([DSH-GITGRANT], [DSH-FORGE]). | Instructions/skills root follows nearest `.git` and cwd; reload on cwd move; no project trust ledger found; profile plugins explicit; third-party sidebar follows linked worktrees and adds Git/commit graph ([DSH-INSTR], [DSH-SKILLS], [DSH-BETTER]). | Archive cleanup non-force and conservative (clean, in use, locked, detached/mismatch, submodule, retainOnArchive); branch always retained; restore record available; no dirty uncommitted recovery ([DSH-WT]). |

---

## 4. Cross-harness patterns and lessons

1. **Workspace ≠ worktree.** Every harness that has worktrees keeps the project/workspace identity stable and treats the worktree as a secondary checkout attached to a session, thread, or agent. Multi-root is a separate capability (Cursor multi-workspace, Codex `--add-dir`, OpenCode References) rather than a consequence of worktrees.
2. **Per-writer worktrees are now the default answer to parallel agents.** Codex, Claude Code, Cursor, OpenCode, OpenHands, Amp, and DSH all create isolated checkouts for parallel sessions or subagents. Aider and Goose remain single-checkout; that is a real limitation for concurrent writers.
3. **Detached disposable worktrees vs named branches.** Codex's managed worktrees are detached by default and handoff decides branches; DSH, Claude Code, Cursor, Amp, and OpenCode create a named branch. Harutal should create a named branch per managed worktree (easier to review/keep), while recording the pinned base commit.
4. **Dirty/untracked/ignored data is the recurring edge case.** Codex copies matching ignored files via `.worktreeinclude` and carries uncommitted changes into the new managed worktree; Claude copies only gitignored `.worktreeinclude` matches and warns ignored files do not count for cleanup; DSH copies nothing; OpenCode snapshots exclude ignored files. There is no universal correct answer; Harutal must make loss visible and make copying explicit.
5. **The shared Git directory is the security hinge.** A linked worktree's Git writes land in the shared common dir with hooks/config. DSH grants the entire dir and documents the hook/config exposure; Claude Code shares plugin/permission state from the main checkout and has incomplete static Git-redirect checks. A host-mediated Git service with strict `.git` protection is safer than giving workers a blank grant.
6. **Cleanup without checking work is destructive, and silent cleanup hides disk use.** Cursor's machine-wide max-count cleanup does not read Git status; Amp's remove deletes the branch. The safer pattern is DSH/Claude: inspect state, non-force remove, keep branch, prompt or refuse when uncertain, and never delete unpushed/uncommitted work implicitly. Harutal also surfaces retained worktrees' disk footprint with a warning; auto-reap is opt-in, off by default.
7. **Instruction/config roots move with the checkout.** DSH reloads instructions on cwd/host change; OpenCode moves instruction state with the session; Claude subagents deliberately keep the main conversation's instructions and skip worktree root `CLAUDE.md`. Harutal should explicitly pick the active-checkout chain and show the change; stale main-checkout instructions are more surprising than a visible reload.
8. **Session log records what the host did; Git records current refs.** DSH and OpenCode both snapshot/record review state separately from Git state. OpenCode keeps snapshots in a separate internal Git object database; DSH keeps turn diffs in Host memory and loses them on restart. Harutal must decide how much review state is durable without turning the append-only event log into a blob store.
9. **Non-Git directories must degrade cleanly.** DSH workspaces and Goose sessions accept plain directories; Aider pushes repo creation; Claude uses WorktreeCreate/Remove hooks for SVN/Perforce/Mercurial. Harutal v1 explicitly supports opening a directory and only ships `AGENTS.md`; post-v1 Git features should be additive and show `Not a Git repository` rather than failing workspace open.
10. **Remote/cloud isolation changes the unit.** Amp Orbs, OpenHands containers, Claude cloud projects, and Codex remote environments isolate whole machines/containers, not just worktrees. Harutal is desktop-only and no-headless (ADR 0009), so worktrees are the right local isolation primitive; remote execution is out of scope.

---

## 5. Proposed Harutal post-v1 design

The following is a design proposal, not an accepted ADR. It preserves v1 invariants: host owns policy and session writes; append-only log; code mode only; every setting has schema + GUI; secrets only in keychain; Stop always works.

### 5.1 Terminology and workspace model

| Term | Meaning | Owner / identity |
|---|---|---|
| **Workspace** | Durable logical project and session container anchored to one user-selected canonical directory. It may be a Git repo, a subdirectory of one, or a non-Git directory. It is not a branch or worktree. | Harutal Data store; stable UUID; title; canonical anchor path; trust state; session membership. |
| **Repository** | A Git repository identity: canonical Git common directory (plus optional remote identity later). One repository can have many checkouts. | Git (discovered); Harutal caches identity/path. |
| **Checkout** | One working tree: the main checkout, a linked worktree, or a user-created linked worktree. Holds `.git` dir or `.git` pointer file. | Git; Harutal records ownership/lease for managed checkouts. |
| **Session working directory** | The effective cwd used by tools. Starts at the session's initial cwd; may move to another directory or managed worktree through recorded host operations. | Session projection from append-only events. |
| **Managed worktree** | A linked checkout Harutal creates for a session or task, with a pinned base commit, branch, owner, and pool location. | Harutal worktree service + Git. |
| **Additional root / reference** | A separate directory or repository made available by explicit user grant or named context, without merging it into the workspace anchor. | Deferred; policy grants or read-only reference entry. |

**Recommended rules:**

- **A workspace is anchored to a directory, not a repo.** Opening a repo subdirectory keeps that directory as the anchor unless the user chooses the repo root; show the discovered repo root in the picker. Never silently rewrite an existing workspace anchor to the repo root.
- **Discover repo root from the session cwd** with a host-side Git probe (`rev-parse --show-toplevel`, `--absolute-git-dir`, `--git-common-dir`), not by reading `.git` internals in the UI. If no `.git` ancestor exists, the workspace is a plain directory: Git panels/tools report `NOT_A_GIT_REPO`, worktree creation is disabled, and sessions still work.
- **Monorepos.** Workspace anchor may be any directory; repo root is the top-level checkout. Instructions/skills/plugins follow the project root (nearest `.git`, else workspace anchor) down to cwd, matching ADR 0005. Worktree creation is repo-wide, not per package.
- **Nested repos and submodules are separate repositories.** Git operations target the repository containing the path; never recursively aggregate nested repos into one status. Submodules report as gitlinks; worktree creation does not initialize submodules, and cleanup must retain a checkout with initialized submodules. Trust and executable approvals do not inherit from an outer repo into a nested repo.
- **Managed worktree pool lives under Harutal Data, not the repository.** Default `$XDG_DATA_HOME/harutal/worktrees/<repo-key>/<name>`, where `repo-key` is derived from the canonical Git common directory. This respects ADR 0005's no-project-data rule and avoids contaminating `.agents/` (DSH places its pool under `.agents/worktrees`, which overlaps the project skills/plugins namespace). Configure globally and per workspace; reject destinations inside `.git`, inside the source checkout's tracked tree, or outside allowed roots unless explicitly chosen.
- **Existing user-created worktrees are visible but not silently entered.** List them with `git worktree list --porcelain` in the Git panel; entering/adopting one outside the managed pool requires an explicit user choice because it may be another task's live checkout.
- **Multi-root is deferred.** First release: one workspace anchor + optional read-only references later. Model multi-root as an explicit workspace root set with per-root policy only when a user need is demonstrated; do not infer multi-root from loose directories.

### 5.2 Session binding and append-only events

**Session creation binding:**

- Keep the v1 workspace path in the header for compatibility; in the post-v1 session format, add `workspace_id` and `initial_cwd` (and preserve existing header fields). Because Git state is mutable, do not bake branch/HEAD into the header.
- As the session's first event (or an atomic creation batch), append a **`workspace/bound`** record containing: canonical workspace anchor, initial cwd, observed repo root/common dir, HEAD OID, observed branch or detached state, linked-worktree path if any, dirty summary (tracked/untracked counts), probe time, and `source: creation`. Treat it as an observation, not a guarantee.
- A session does **not** create or switch branches just by opening. A normal session works in the current checkout as-is. A **New session in worktree** flow creates/resolves a worktree and base, then moves the session cwd to it before the first model call; the session header still records the original `initial_cwd`.

**Cwd and worktree state:**

- The effective cwd is a projection over append-only **`workspace/cwd-change`** events (from/to, reason, worktree id if any, actor, approval id, observed branch/HEAD if available). Validation happens before append; a failed validation leaves the cwd unchanged. Existing programs/shell commands keep their directories, matching DSH.
- Project instructions, skills, and plugin discovery reload from the **active checkout** when cwd changes; emit a visible notice (and a `system/message` prompt update if the rendered instructions changed). Never silently keep old worktree instructions.
- A failed/missing worktree directory does not silently fall back to the source checkout. The session shows `worktree missing`; Host actions offer restore (recreate at recorded path/branch/base commit) or return to origin checkout; uncommitted work is explicitly not recoverable.
- Workspace membership is by workspace id / recorded session account, not by probing current cwd. If the anchor directory disappears, preserve the workspace and session list, mark missing, and never regroup sessions behind the user's back.

**Candidate post-v1 event types** (names illustrative; subject to schema versioning):

| Event | Kind | Data |
|---|---|---|
| `workspace/bound` | durable/log-only | workspace id, anchor, initial cwd, repo root/common dir, HEAD OID, branch/detached, worktree path, dirty summary, probe time |
| `workspace/cwd-change` | durable/log-only | `from`, `to`, reason (`enter-worktree`, `exit-worktree`, `user-cd`, `restore`), worktree id, actor, approval id |
| `worktree/created` | durable/log-only | workspace id, repo identity, path, branch, base commit OID, source checkout, owner session/task, pool root |
| `worktree/entered` / `worktree/left` | durable/log-only | worktree record id/path, session, source/return path |
| `worktree/cleanup-skipped` | durable/log-only | reason (`dirty`, `untracked`, `ignored-files`, `locked`, `in-use`, `submodule`, `detached`, `missing`) |
| `worktree/removed` | durable/log-only | path, branch kept/deleted flag, cleanup actor/reason, result |
| `workspace/changes` (optional) | log-only | turn number, repo/checkout, base/head OID, changed paths + counts; not raw diffs |

Host Git operations also appear as normal `tool/call` / `tool/result` events for model-initiated calls, and as host-action records/approval decisions for user-initiated calls. Raw Git output is bounded/redacted; large diffs are not stored by default.

### 5.3 Git operations exposed to model and user

**Model surface (through code mode):** add a generated SDK namespace (e.g. `git.*`, `workspace.*`) as host tools, not new top-level model tools. The model keeps `run_code` only. Suggested operations and approval posture:

| Operation | Examples | `read-only` | `workspace-write` | Notes |
|---|---|---|---|---|
| Inspect | `git.repo_info`, `git.status`, `git.diff`, `git.log`, `git.branch_list`, `git.show`, `git.worktree_list` | allow | allow | Host Git CLI with sanitized env, no optional locks/hooks/prompts, bounded output. |
| Worktree navigation | `workspace.enter_worktree`, `workspace.exit_worktree`, `workspace.restore_worktree` | deny | allow entry/exit inside managed pool; ask for restore/fetch | Host validates path belongs to managed pool/repo; cwd change event; no implicit fetch. |
| Worktree create/remove | create new named branch/checkout; remove clean checkout | deny | create: allow with preview; remove: ask | Never force-remove; branch kept; removal only when clean/inactive/unlocked. |
| Stage / unstage / per-file restore | `git.stage`, `git.unstage`, `git.restore` | deny | allow stage/unstage; ask restore (discards) | Existing policy treats fs writes inside workspace as allowed; discarded content is user-visible. |
| Commit | `git.commit({message, paths?})` | deny | allow in session-owned worktree; ask in workspace anchor primary checkout | Host runs Git with hooks disabled by default; author identity from Harutal config; no amend by default. |
| Branch switch/create/delete | branch create, checkout/switch, branch delete | deny | ask for switch on primary/dirty tree; branch delete ask | Never switch a dirty primary checkout; never auto-delete branch. |
| Merge / rebase / cherry-pick | merge branch, rebase onto base, continue/abort | deny | ask; requires clean target | Only on explicit target; conflicts enter visible in-progress state. |
| Fetch | fetch one remote/branch | allow? (network policy) | ask first time | Network access follows future OS sandbox/proxy policy; show remote/ref; no submodule recursion. |
| Push | push branch, tags, force-with-lease/force | deny | ask with exact remote/branch; force-push user-only by default | Never automatic; show remote, branch, force flag, commits to send; credentials resolved only in host and never shown. |
| Destructive | `reset --hard`, `clean -fdx`, `stash drop`, `branch -D`, `filter/replace`, worktree force remove, submodule deinit | deny | explicit high-risk confirm or user-only | Model may propose but cannot execute without the same confirmation UI. |

**Do not rely on shell Git for writes by default.** In post-v1 with an OS sandbox, workers have the active checkout writable but the shared Git dir read-only. A host Git service executes approved operations outside the worker sandbox with policy, workspace/path validation, sanitized env (`GIT_TERMINAL_PROMPT=0`, no inherited selectors/secrets, no lazy fetch), and by default `hooks`/`filters`/`fsmonitor`/`pager`/`ext-diff`/`textconv` disabled. A user may opt into running repository hooks only for a trusted workspace with an explicit setting/approval.

**Shell exception:** if the user wants terminal Git (e.g. arbitrary rebase), an explicit per-session or per-call grant can allow it, but the approval must state that the grant covers the shared Git directory (including `hooks/` and `config`) and that hooks/filters should be treated as executable repository code. Default: do not grant; route supported operations through the typed Git service.

**User-facing Git surfaces:**

- **Open workspace / new session:** show discovered repo root, branch/detached state, dirty warning; offer **Current checkout** vs **New worktree** (name validated against Git branch rules, base branch/commit, optional fetch; preview path and that ignored/untracked files stay behind). Non-Git workspaces disable worktree option with a short explanation.
- **Session header:** workspace anchor, current cwd/checkout, branch or detached HEAD, worktree badge with base/name, dirty indicator, permission mode. Branch label is `last observed at <time>` and refreshes after operations.
- **Git panel:** per-session changes/diff, stage/unstage/per-file discard, commit composer, branch menu, worktree list/cleanup/restore, merge/rebase controls and conflict banner. File diffs are read on demand from Git (no secret leakage; large/binary files marked).
- **Conflicts:** conflict state is host-detected (`git status --porcelain=v2`, unmerged index). Show conflicted paths, allow editing/resolving, `merge/rebase --continue` or `--abort`; block new harness merge/rebase until resolved or aborted; never auto-commit conflict markers.
- **Approval card:** host-rendered, exact operation, repo/checkout path, branch/base/remote, force flags, pathspecs; user sees what will be discarded/pushed. Model/tool output cannot render or trigger a grant.

**User-facing write/confirmations:** user-initiated commits, merge/rebase, push, branch deletion, and cleanup still use host-rendered confirms where destructive; local stage/unstage may be immediate. Every action that changes refs/index or removes files is logged.

### 5.4 Parallel agents, sessions, worktrees, and cleanup

- **Writer lease per checkout.** A host checkout registry grants at most one active writer lease per checkout path. Other sessions may read, but any write tool/worktree action returns a typed `CHECKOUT_BUSY` naming the owner session/task. Leases are in-memory plus logged, released on session disposal/cancel/Stop; visualize in the GUI. This is a product rule, not a Git lock.
- **Session-owned worktree per parallel writer.** Teammates/agents expected to edit get their own managed worktree on a new branch from a pinned base. Read-only RLM children can share the parent's checkout under the parent's lease; a child that may write needs its own worktree or must wait for the lease. This prevents concurrent edits from colliding even when prompts are wrong.
- **Creation defaults.** Pin a local base commit (HEAD by default; no implicit fetch). Create branch from user name or generated `harutal-<task>-<suffix>`; validate uniqueness. Leave dirty/untracked/ignored source files untouched in the source checkout. Do not copy ignored files or run dependency installs automatically in first phase; show a setup checklist and let user configure optional copy paths/setup command.
- **Merge/integration is explicit.** No automatic merge of agent worktrees. Lead/user reviews diff, then merges one branch at a time into an explicit target checkout/branch. Require a clean target checkout; show base/head summary. On conflict, keep conflict state in the target and expose continue/abort; do not silently rebase agent branches. A later improvement can merge in a dedicated integration worktree to avoid dirtying the user's primary checkout.
- **Cleanup policy and stale-space warning.** Default **no auto-reap**: managed worktrees are retained after archive and idling until the user removes them. Harutal measures the disk usage of retained/stale managed worktrees (tracked, untracked, and ignored bytes, including build output) and shows a warning with the total and per-worktree amounts in the worktree manager and a non-modal indicator in the workspace/session UI. If a directory is missing or unreadable, report `unknown` rather than zero; refresh on open, after archive, and after cleanup. The warning is informational, not a deletion trigger.
- **User-initiated cleanup.** Runs only on explicit user action and only if: no unarchived session references the worktree; no active writer lease; Git reports clean tracked/untracked state; not locked; not detached/mismatched; no initialized submodules; target lies in the managed pool. Use non-force `git worktree remove`; keep the branch; record a skipped-cleanup event with the reason. Warn when ignored files exist (Git does not see `.env`/build output in the clean check), show their measured size, and require explicit confirmation before removal. Branch deletion is a separate action, only when merged or explicitly confirmed, never automatic.
- **Opt-in auto-reap.** `worktree.auto_reap` defaults to `false`. When the user enables it, the host may automatically remove managed worktrees that meet the same safe conditions (inactive, unreferenced, clean tracked/untracked state, not locked/detached/mismatched, no initialized submodules, inside the managed pool); removal is non-force and branches are always kept. Worktrees containing ignored files are skipped and reported with their size, because Git's clean check cannot distinguish `.env` or other local files from regenerable build output. Every removal and skip is logged.
- **Restore and crashes.** Record path/branch/base commit on create. Restoring recreates a removed checkout at its recorded path from the branch or base commit; it never recovers uncommitted changes. Worktree creation has a pending intent record; after a crash, reconcile the registry against `git worktree list --porcelain` and present orphans (`created on disk without session event`, or `event without directory`) for user decision; never auto-delete an orphan.
- **Archive/delete session:** never deletes a branch or checkout immediately by default. If user-initiated cleanup or opt-in auto-reap removes a clean checkout, the session log and branch remain; reopening the session shows the worktree missing with a restore option.

### 5.5 Protected paths, instructions, trust, and ignored files

- **`.git` is host-owned.** Worker file tools/SDK never write `.git` directories or `.git` pointer files; shell commands run with the common Git dir read-only under the OS sandbox. The host Git service performs allowed ref/index/object writes. Validate linked-worktree `.git` pointer layout (regular file, resolved `gitdir`, `commondir`, `gitdir` back-pointer, containment) before using a worktree. Protect `.git/hooks`, `.git/config`, `core.hooksPath`, `.git/info`, and worktree admin dirs from worker writes. Disable repo-configured filters, textconv, external diff, fsmonitor, pager, hooks, lazy fetch, and prompts in harness-run Git commands. Limit: Git LFS files will be pointer files in worktrees; partial clones may lack objects; submodules are not initialized unless user runs an explicit command.
- **Instructions/skills/plugins follow the active checkout.** Load user-global instructions first, then `AGENTS.md`/`AGENTS.local.md` from the active project root (nearest `.git`, else workspace anchor) down to the session cwd; load project skills/plugins from that root (`<root>/.agents/skills`, `.agents/plugins`) only when trusted. On cwd/worktree change, recompute the chain and show a non-blocking notice when files added/changed/removed. Worktree checkouts inherit tracked instructions on their branch; gitignored `AGENTS.local.md` is absent unless copied by user settings.
- **Trust boundaries.** Trust is keyed to canonical workspace/repo identity: Git common dir for a repo (so linked worktrees of a trusted repo are trusted for project instructions/skills), canonical directory for non-Git. **Nested repos/submodules are separate** and are not trusted merely because the outer workspace is. Executable components (Agent Plugins hooks, MCP config, scripts) remain separately approved per content hash at the **active checkout**; a branch or worktree with different hook/plugin bytes is not auto-approved even if the repo is trusted. Trust changes are logged and revocable. Prompt injection remains possible in trusted repos; trust is not a safety guarantee.
- **Ignored/untracked/local files.** Managed worktrees do not contain gitignored or untracked files (`.env`, local config, build caches). First release: copy nothing automatically; user can configure a copy list tied to the workspace in Harutal settings (not a project file), restricted to paths inside the source checkout, regular files only, no symlinks, preserve modes, warn about secrets/large dirs; copy happens only when creating a worktree and is logged. Optional per-workspace setup command is user-configured, requires trusted workspace and normal shell approval, and is never auto-discovered from a repository script. Reading a project `.worktreeinclude` can be a later opt-in after explicit design, because ADR 0005 rejects project config layers.
- **Dirty source tree.** Worktree creation is allowed from a dirty source, but the new checkout starts at the pinned commit with none of those changes and the GUI says so. Never auto-commit dirty files (Aider-like) or silently apply them into the worktree (Codex-like) for Harutal.

### 5.6 GUI, settings, and safety

**GUI surfaces:**

1. **Workspace picker:** canonical path, discovered repo root, `Not a Git repository` status; trust prompt/indicator in post-v1; open workspace anchor.
2. **New session:** Current checkout vs New worktree; worktree name, base branch/commit, optional fetch; dirty/ignored-file warning; destination preview. Disabled for non-Git repos.
3. **Session header:** active checkout/worktree, branch/detached, base, dirty badge, permission mode, context meter.
4. **Git/review panel:** changed files/diff, stage/unstage/restore, commit composer, branch list, worktree manager, merge/rebase/conflict controls, push dialog with exact remote/branch/force.
5. **Worktree manager:** owned worktrees by workspace/repo, owner session/task, branch/base, clean/dirty/ignored status, measured disk usage (total and per worktree, tracked/untracked/ignored split, `unknown` when unreadable), active lease, restore, cleanup preview. A persistent non-modal warning names retained/stale checkouts and shows total space used; there is no hidden global pruning. Auto-reap controls are visible here/settings with their skipped reasons.
6. **Settings (all schema-backed with provenance/default):** `worktree.root`, `worktree.name_prefix`, `worktree.auto_reap` (default false; opt-in removal of clean, inactive, unreferenced managed checkouts; branches kept), `worktree.fetch_on_create` (default false), `worktree.copy_paths` (default empty), `worktree.setup_command` (default empty), `git.author_name`, `git.author_email`, `git.hooks_policy` (`skip` default / `run_if_trusted_and_sandboxed` / `ask`), `git.allow_model_commit` (default worktree-only; ask on primary), `git.allow_model_push` (default ask/off), `git.protected_paths` extension, `git.network_fetch` (ask). Each row shows effective value and provenance; GUI writes preserve comments via `toml_edit` where config is TOML.

**Safety invariants:**

- No model-initiated destructive Git action without a host-rendered approval; force-push/replace-history is user-only by default.
- No automatic worktree removal unless the user has enabled `worktree.auto_reap`; even then dirty/untracked/ignored checkouts are skipped and reported, branches are never deleted automatically, and the stale-space warning remains visible.
- Stop cancels in-flight Git subprocesses, approvals, and worktree operations; process groups are killed; a cancelled worktree creation may leave retained artifacts, which are reported and never auto-cleaned outside explicit opt-in auto-reap.
- Git output/errors/URLs are redacted and bounded; remote credentials come from OS keychain/credential helper in host, never worker env/argv/logs.
- Session log records actions and observations; it never stores a credential or assumes a cached branch is truth.
- Every setting has a GUI control and schema default; no repository files are created by Harutal.

---

## 6. Recommended phased scope for post-v1

**Phase 1 — Workspace, repo awareness, worktree isolation.**

- Add workspace entity/registry (UUID, canonical anchor, title, session account) with migration/bootstrap from existing v1 headers; keep v1 logs readable and unchanged until a format bump.
- Repo detection, non-Git handling, session binding/cwd-change events, worktree lifecycle + host navigation tools, read-only Git tools, per-checkout writer leases, managed worktree pool under Data, user-initiated clean-only removal with retained branches, stale-space warning with measured per-worktree disk usage, opt-in `worktree.auto_reap` (default off, clean/inactive only, branches kept), basic GUI header/new-session worktree option/worktree manager, instruction reload and trust inheritance, `.git` protection.
- No automatic merge/push; no automatic multi-worktree cleanup unless opt-in auto-reap is enabled; no ignored-file copy.

**Phase 2 — Host Git service, review, and integration.**

- Add typed local Git writes (stage/unstage/restore/commit/branch/switch/merge/rebase) executed by the host service with approvals and sanitized env; commit/branch UI; conflict detection and continue/abort UI; push/fetch with explicit remote/branch/force dialogs; hooks policy; author identity.
- Add branch cleanup (separate confirm), restore flow, crash reconciliation of pending worktree operations, and polish for the stale-space warning/usage breakdown.
- Optionally add bounded `workspace/changes` turn summaries for review (read diffs on demand).

**Phase 3 — Teams, parallelism, and extended workspace context.**

- Bind teammates/tasks to managed worktrees and leases; lead integration flow with conflict-aware merge; budgets/stop integration.
- Optional copy paths/setup commands; multi-root/references (external read/write roots with explicit policy); user/plugin-defined worktree strategies and non-Git VCS hooks (Claude `WorktreeCreate` analogue) if required.
- Durable review snapshots/undo only if a storage design with privacy, retention, and GC is accepted (not as a side effect of the event log).

**Out of scope / never by implication:** headless/CI runner/server, cloud sandboxes/remote execution (ADR 0009 desktop-only), forged PR/merge bots, automatic force-push, automatic cross-agent merges.

---

## 7. Open questions for the user

1. **Workspace anchor semantics:** Is Workspace the user-selected project directory (recommended, DSH-like), or should all linked worktrees of a repo collapse into a repo-level workspace? What appears in the sidebar when a session is in a worktree?
2. **Multi-root:** Is a true multi-root workspace needed, or are additional read/write roots/references sufficient? If multi-root, should sessions have one cwd or a root set?
3. **Worktree root location:** Is `$XDG_DATA_HOME/harutal/worktrees/...` acceptable, or do users want worktrees visible next to the repo (e.g. sibling directory) despite the no-project-writes rule?
4. **Default new-session behavior:** Always current checkout, opt-in New worktree (recommended), or worktree-by-default for teammates only?
5. **Model write authority in `workspace-write`:** Are commit/stage/branch-create allowed without per-call approval inside a session-owned worktree, or should every Git write ask? Should model-initiated push be ask-only or disabled?
6. **Host Git service vs shell Git:** Confirm that shell Git writes stay blocked by default and supported writes go through host tools (recommended), or should a per-workspace setting grant shell Git write access with the hook/config warning?
7. **Ignored files and setup:** User-configured copy list/setup command only (recommended first), or also honor repo `.worktreeinclude`/`.codex`-style files? Should `.env`-like files require separate confirmation?
8. **Trust scope:** Inherit repo trust across linked worktrees (recommended) while keeping hooks/plugins content-hash-approved; require separate trust for nested repos/submodules?
9. **Cleanup defaults (partly decided 2026-12-23):** No auto-reap by default; the user gets a warning with the disk space retained/stale managed worktrees occupy, and cleanup is user-initiated. Auto-reap is an opt-in setting (default off). Remaining: whether enabled auto-reap may ever delete worktrees with ignored files, and keep branches always vs auto-delete merged branches?
10. **Merge strategy and durability:** Merge commit vs fast-forward/squash; merge into primary checkout vs integration worktree; do we need durable turn diffs/snapshots, or is Git + bounded session summaries enough?
11. **Scope of Git tools:** Which operations must be first-class host tools vs left to approved shell (rebase, cherry-pick, stash, submodule update, LFS)?

---

## 8. Limits and confidence

- **High confidence:** DSH local behavior (source/docs inspected); Codex, Claude Code, OpenCode, Aider, Amp, Goose, OpenHands, Cursor documented behavior as fetched on 2026-12-23.
- **Inferred:** DSH has no default `.git` file-tool write-protection (docs and inspected file-tool sources showed no such rule; not an exhaustive binary/source audit). DSH has no workspace trust ledger (not found in docs/source; a plugin could add one).
- **Thin evidence:** Goose's Git integration beyond session working directory/MCP Roots; Cursor cleanup/worktree features were read as rendered under Grok Build branding; OpenHands worktree cleanup details were not found in inspected pages; Amp's Archive-and-Remove dirty-check behavior is not documented on the accessed page.
- **Not implemented:** Everything in §5–§6 is a post-v1 proposal. No v1 code or docs other than this research note were changed.

---

## 9. Sources and access

All web sources accessed **2026-12-23** unless noted. Local DSH tree is version `0.3.0-rc.4` at `/usr/lib/node_modules/@deepseek-ai/dsh`; local profile is `/home/vrbkam/.dsh/profiles/web` (accessed 2026-12-23).

### Local DeepSeek Harness files

- **[DSH-WS]** `/usr/lib/node_modules/@deepseek-ai/dsh/docs/subsystems/workspace.md` — workspace entity, registry, default workspace, pinning/archive, GUI consumers.
- **[DSH-WD]** `/usr/lib/node_modules/@deepseek-ai/dsh/node_modules/@deepseek-ai/dsh-working-directory/README.md` — effective cwd, `workspace-root/change`, notice, recovery, missing directory.
- **[DSH-WDCTX]** `/usr/lib/node_modules/@deepseek-ai/dsh/node_modules/@deepseek-ai/dsh-working-directory-context/README.md` — runtime context line and worktree move notices.
- **[DSH-PERSIST]** `/usr/lib/node_modules/@deepseek-ai/dsh/docs/subsystems/persistence.md` — immutable `SessionHeader` with `cwd`, single-writer log, crash recovery.
- **[DSH-WT]** `/usr/lib/node_modules/@deepseek-ai/dsh/node_modules/@deepseek-ai/dsh-experimental-worktree/README.md` — worktree create/enter/exit/restore, pool, base commit, archive cleanup, events, limitations.
- **[DSH-TOOLWT]** `/usr/lib/node_modules/@deepseek-ai/dsh/node_modules/@deepseek-ai/dsh-experimental-tool-worktree/README.md` — model tools `enter_worktree`/`exit_worktree` and limitations.
- **[DSH-FORGE]** `/usr/lib/node_modules/@deepseek-ai/dsh/node_modules/@deepseek-ai/dsh-experimental-client-ui-forge/README.md` — new-session worktree option, worktree creation on first message, local diffs, stage/unstage/restore/reindex, forge bindings.
- **[DSH-Forge upgrade note]** `/usr/lib/node_modules/@deepseek-ai/dsh/docs/upgrade-guide/v0.2.2-alpha.2/forge-worktree-entry/guide.md` — Change requests & worktrees bundle replacing standalone card.
- **[DSH-GITGRANT]** `/usr/lib/node_modules/@deepseek-ai/dsh/node_modules/@deepseek-ai/dsh-sandbox-policy-git/README.md` — linked-worktree Git directory grant, hooks/config exposure, validation, Windows limitation.
- **[DSH-CHANGES]** `/usr/lib/node_modules/@deepseek-ai/dsh/node_modules/@deepseek-ai/dsh-workspace-changes/README.md` — turn-start/end Git snapshots, temporary index, gitlinks, in-memory summaries, limitations.
- **[DSH-INSTR]** `/usr/lib/node_modules/@deepseek-ai/dsh/node_modules/@deepseek-ai/dsh-agent-instructions/README.md` — project root marker `.git`, instruction chain, cwd/host reload, no continuous watcher.
- **[DSH-SKILLS]** `/usr/lib/node_modules/@deepseek-ai/dsh/docs/subsystems/skills.md` — project root nearest `.git`, `.agents/skills`, project-scoped reads.
- **[DSH-SANDBOX]** `/usr/lib/node_modules/@deepseek-ai/dsh/docs/subsystems/sandbox.md` — workspace-write boundary, sandbox modes, additional writable roots.
- **[DSH-BETTER]** `/home/vrbkam/.dsh/profiles/web/node_modules/dsh-better-sidebar/README.md` and `src/host/fs/active-worktree.ts` — third-party sidebar plugin: per-session Git/source control/commit graph and linked-worktree following.
- **[DSH-SUBAGENTUI]** `/home/vrbkam/.dsh/profiles/web/node_modules/dsh-subagent-workspace-ui/README.md` — third-party subagent panel scoped by workspace and session.
- **[DSH-PROFILE]** `/home/vrbkam/.dsh/profiles/web/package.json` — active profile bundles/plugins including Forge, better-sidebar, subagent-workspace-ui, workboard.

### Web primary sources

- Codex: [Worktrees](https://learn.chatgpt.com/docs/environments/git-worktrees), [CLI reference](https://learn.chatgpt.com/docs/cli/reference), [CLI intro](https://learn.chatgpt.com/docs/codex/cli), [Local environments](https://learn.chatgpt.com/docs/environments/local-environment).
- Claude Code: [Run parallel sessions with worktrees](https://code.claude.com/docs/en/worktrees), [Run agents in parallel](https://code.claude.com/docs/en/agents).
- Cursor (page rendered under Grok Build branding on access): [Agents Window worktrees](https://cursor.com/docs/configuration/worktrees), [Agents Window](https://cursor.com/docs/agent/agents-window).
- OpenCode: [Config](https://opencode.ai/docs/config/), [Tools](https://opencode.ai/docs/tools/), [Snapshots](https://opencode.ai/docs/snapshots/), [Permissions](https://opencode.ai/docs/permissions/), [Instructions](https://opencode.ai/docs/instructions/), [References](https://opencode.ai/docs/references/), [CLI](https://opencode.ai/docs/cli/).
- Aider: [Git integration](https://aider.chat/docs/git.html).
- Amp: [One Runner, Many Worktrees](https://ampcode.com/news/one-runner-many-worktrees), [Orbs overview](https://ampcode.com/docs/orbs), [Runners](https://ampcode.com/docs/cli/runners).
- Goose: [Session Management](https://goose-docs.ai/docs/guides/sessions/session-management/), [MCP Roots](https://goose-docs.ai/docs/guides/mcp-roots/).
- OpenHands: [Repository customization](https://docs.openhands.dev/openhands/usage/customization/repository), [Clone and Attach](https://docs.openhands.dev/cookbook/clone-and-attach), [Per-conversation Docker runtime](https://docs.openhands.dev/openhands/usage/agent-canvas/backend-setup/docker-execution), [Local Agent Server / child conversation workspaces](https://docs.openhands.dev/sdk/guides/agent-server/local-server), [Workspace Isolation cookbook](https://docs.openhands.dev/cookbook/workspace-isolation).

### Harutal documents referenced

- [ADR 0005](../adr/0005-config-and-home-layout.md) — XDG layout, trust ledger, instruction chain, no project Harutal files.
- [ADR 0008](../adr/0008-security-and-sandboxing.md) — permissions, OS sandbox and protected-path direction.
- [ADR 0009](../adr/0009-no-headless-mode.md) — desktop-only, no headless runner.
- [ADR 0014](../adr/0014-agent-plugins-and-hooks.md) — plugin/hook approval and trust direction.
- [ADR 0017](../adr/0017-v1-bootstrap-scope.md) — v1 scope and deferred post-v1 items.
- [docs/architecture.md](../architecture.md), [design/security.md](../design/security.md), [design/skills-and-config.md](../design/skills-and-config.md), [design/plugins.md](../design/plugins.md), [design/sessions.md](../design/sessions.md), [design/gui.md](../design/gui.md).
