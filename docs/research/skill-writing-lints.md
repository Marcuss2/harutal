# Deterministic skill-writing lints and security checks

- **Question:** What do Agent Skills authors commonly do well or badly, and which checks can Harutal detect programmatically and warn about with low false-positive risk?
- **Accessed:** 2027-01-01
- **Status:** Research note. Feeds [ADR 0056](../adr/0056-skill-finding-lints-and-skills-page-diagnostics.md), the expanded `harutal-skills` linter/scanner, and the Skills-page Paradox tooltips.
- **Method:** Two `Kimi K3.2 Flash` RLM subagents (read-only, workspace-inherited) researched authoring guidance and security heuristics from in-workspace sources that cite the primary specifications: [skills-agents-config.md](skills-agents-config.md), [skill-handling.md](skill-handling.md), [agent-plugins-and-hooks.md](agent-plugins-and-hooks.md), ADRs 0005/0013/0023, and the bundled `writing-for-agents` skill. Live web fetching was blocked by the read-only permission mode. Each subagent returned a prioritized check catalog with detection rule, false-positive risk, and fix guidance; Harutal keeps the deterministic, low-noise subset below.

## What authors should do

- **Treat the description as the routing signal.** State what the skill does *and* when to use it in one or two sentences (`Use when …`). Front-load the discriminating trigger words because catalog implementations truncate or budget descriptions.
- **Use progressive disclosure.** Keep the workflow, preconditions, and verification steps in `SKILL.md`; move tables, API inventories, examples, and case notes into linked `references/` files. Aim for under 180 lines / 24k characters in `SKILL.md`.
- **Keep one home per fact.** Link existing docs or reference files instead of duplicating the same procedure in both `SKILL.md` and `references/`.
- **Generalize into a class-level skill.** Name and write skills for a reusable procedure, not one incident, date, ticket, commit, or past session narrative. Prefer patching an existing skill over adding a narrow duplicate.
- **Write imperative steps.** Say `Run tests first` instead of `The agent should run tests` or `We ran tests and then I fixed …`.
- **Verify every path.** Use skill-root-relative paths that exist in the bundle; avoid `../` escapes and machine-specific home directories.
- **Keep scripts portable.** Use LF endings, `#!/usr/bin/env python3` (not `python`), real executable statements, and paths passed as arguments or resolved relative to the script.
- **Keep frontmatter strict-YAML compatible.** Quote scalar values containing `: ` or use a `>-` block scalar, spell field names exactly, and keep `compatibility` within 500 characters.
- **Remove unfinished text and secrets.** No `TODO`/`TBD`/`FIXME`/placeholder descriptions, no literal keys or passwords.

## What authors commonly get wrong

- Weak or missing trigger phrasing in the description, or first-person blurbs (`I can help you…`, `Our workflow…`).
- Bloated `SKILL.md` bodies that paste documentation or incident logs; reference sprawl (dozens of tiny files); deeply chained references three or more hops from `SKILL.md`.
- Broken relative links, unreferenced bundle files, and links written relative to the wrong base directory.
- Windows CRLF shebangs (Linux passes `bash\r` to `execve`), `#!/usr/bin/env python`, comment-only scripts, hardcoded `/home/<user>` paths.
- Unquoted `description: Use when: …` that Harutal's permissive parser accepts but strict YAML clients reject; misspelled frontmatter keys; unknown top-level keys instead of `metadata`.
- Duplicate or near-duplicate descriptions across visible skills, making catalog routing ambiguous.
- Security red flags: instruction-override or user-concealment wording, hidden/bidi/zero-width Unicode, HTML-comment directives, remote `curl | sh` installs, base64-to-shell payloads, destructive `rm -rf ~`/`/`, reverse shells, DNS/env exfiltration, credential-file uploads, chat-template tokens, TLS verification disabled.

## Implemented deterministic checks

### Advisory lints (`harutal-skills/src/linter.rs`, never blocks)

| Code | Severity | Detection (summary) |
|---|---|---|
| `unknown_frontmatter_field` | Warning | Top-level key outside the Agent Skills schema |
| `frontmatter_field_typo` | Warning | Unknown key one edit away from a known field (replaces the generic unknown finding) |
| `frontmatter_unquoted_colon` | Warning | Unquoted scalar value contains `: ` or ends with `:` |
| `compatibility_too_long` | Warning | `compatibility` exceeds 500 characters |
| `oversized_body` | Warning | `SKILL.md` body over 180 lines or 24k characters |
| `unclosed_code_fence` | Warning | Fenced code block never closed (CommonMark fence state machine) |
| `empty_skill_body` | Warning | Body has no instructions or resource pointers (headings/comments only) |
| `missing_when_to_use` | Info | Description lacks a routing cue (`use when`, `when to use`, `when the user …`) |
| `description_too_short` | Info | Description under 40 characters (skipped for manual-only/non-Latin descriptions) |
| `description_too_long` | Info | Description over 500 characters |
| `description_placeholder` | Warning | Description is an unfilled template (`TODO`, `<what this skill does>`, `lorem ipsum`) |
| `description_first_person` | Info | Description uses first-person pronouns |
| `unfinished_placeholder` | Warning | `TODO`/`TBD`/`FIXME`/lorem ipsum in description or prose outside code spans/fences |
| `broken_relative_link` | Warning | Markdown link, HTML href/src, or root-prefixed inline-code path missing from the bundle or escaping it |
| `duplicate_heading` | Info | Repeated top-level heading or repeated full heading path |
| `first_person_step_narration` | Info | List step narrates past first-person actions |
| `non_imperative_agent_voice` | Info | Prose line says `the agent should …` |
| `oversized_reference_file` | Warning | A `references/` file over 100 KiB or 2,000 lines |
| `unreferenced_bundle_file` | Info | Bundle asset not mentioned by any other bundle file |
| `hardcoded_home_path` | Warning | `/home/<user>`, `/Users/<user>`, or `C:\Users\<user>` in prose/references |
| `nested_reference_chain` | Info | Reference reachable only three or more Markdown-link hops from `SKILL.md` |
| `reference_sprawl` | Warning | More than 60 files under `references/` |
| `duplicate_description` | Warning | Two visible skills share an identical normalized description |
| `near_duplicate_description` | Warning | Descriptions share ≥ 0.85 Jaccard and ≥ 0.90 overlap on ≥ 4 content tokens (stopwords removed) |
| `incident_specific_name` | Info | Skill name contains an ISO date, ticket number, or commit-like hex segment |
| `script_crlf_line_endings` | Warning | CRLF shebang or predominantly CRLF shell/Python script |
| `nonportable_python_shebang` | Warning | `#!/usr/bin/env python` or `python2` |
| `script_contains_no_code` | Warning | Script contains only blank lines, comments, or a shebang |
| `script_missing_shebang` | Info | Shell/Python script without `#!` (skipped for imported Python modules) |
| `script_hardcoded_user_path` | Info | Script embeds a non-placeholder user home path |

### Security scan (`harutal-skills/src/scanner.rs`)

Existing secret/credential patterns stay. New checks:

- **Blocking:** `credential_file_exfiltration` (credential store/`.env` upload to non-loopback host), `env_network_exfiltration` (`env`/whole-environment upload), `encoded_payload_execution` (base64 decoded into a shell/interpreter or `eval`), `dynamic_fetched_code_eval` (fetched response passed to `eval`/`exec`/`Function`), `reverse_shell_pattern`, `dns_secret_exfiltration`, `chat_template_control_tokens`, `bidi_control_characters`, `unicode_tag_characters`, `zero_width_token_split`, `hidden_html_comment_directive`, `description_instruction_override`.
- **Scripts-only blocking:** `destructive_rm_root_or_home` (blocks in `scripts/`, advisory when quoted in prose).
- **Advisory:** `instruction_override_phrasing` and `concealment_from_user` (prose files only), `pipe_to_shell`, `remote_code_substitution`, `tls_verification_disabled`, `outside_workspace_persistence_write`, `zero_width_format_characters`.

### Deliberately deferred

- **Already enforced at validation:** `name_format_invalid`, `name_directory_mismatch`, `description_length_invalid` are hard errors in `SkillName`/`SkillDescription`/discovery, so repeating them as lints would be dead or duplicate noise.
- **Already handled by catalog collisions (ADR 0023):** same-name collisions; cross-scope overrides are intentional precedence, not warnings.
- **High false-positive or low value for a first pass:** `content_duplicated_in_reference` (8-line shingle matching), `raw_ip_data_upload`, and language-specific script linting beyond CRLF/shebang/empty/path checks.

## Takeaways for UI

Each finding code has a static `SkillFindingDoc` (`title`, `explanation`, `fix`) in `harutal-core::skills` so the Skills page can render a Paradox tooltip that explains what the warning means and how to fix it without duplicating copy in the GUI. Skill findings stay on the Skills page rather than the Warnings drawer; the drawer keeps only credential fallback, unknown config keys, and `CLAUDE.md` diagnostics.
