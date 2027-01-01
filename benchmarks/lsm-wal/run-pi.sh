#!/usr/bin/env bash
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"

PROVIDER="fireworks"
MODEL="accounts/fireworks/models/deepseek-v4p1-flash-1214"
THINKING="max"
TIMEOUT_SECS="1200"
GRADING_TIMEOUT_SECS="300"
CONTINUE_ON_ERROR=0
OUT_DIR=""

usage() {
  cat <<'EOF'
Usage: benchmarks/lsm-wal/run-pi.sh [OPTIONS]

Runs the 5-turn lsm-wal benchmark in a single vanilla `pi` session (zero extensions,
packages, MCP servers, skills, prompt templates, themes, or APPEND_SYSTEM.md) inside
an isolated mktemp -d workspace outside this repository.

Options:
  --provider <ID>                pi provider id (default: fireworks)
  --model <ID>                   pi model id (default: accounts/fireworks/models/deepseek-v4p1-flash-1214)
  --thinking <LEVEL>             Thinking level (default: max)
  --timeout-secs <N>             Per-turn timeout in seconds (default: 1200)
  --grading-timeout-secs <N>     Timeout for grading cargo test/clippy (default: 300)
  --continue-on-error            Keep running later turns after a non-zero exit
  --out-dir <PATH>               Empty or nonexistent output directory for results
  -h, --help                     Show this help
EOF
}

require_value() {
  local flag="$1"
  local remaining="$2"
  local val="${3:-}"
  if [[ "$remaining" -lt 2 || -z "$val" || "$val" == -* ]]; then
    echo "error: ${flag} requires a non-empty value not starting with '-'" >&2
    exit 2
  fi
}

require_pos_int() {
  local flag="$1"
  local val="$2"
  if ! [[ "$val" =~ ^[1-9][0-9]*$ ]]; then
    echo "error: ${flag} must be a positive integer, got '${val}'" >&2
    exit 2
  fi
}

while [[ $# -gt 0 ]]; do
  case "$1" in
    --provider) require_value "$1" "$#" "${2:-}"; PROVIDER="$2"; shift 2 ;;
    --model) require_value "$1" "$#" "${2:-}"; MODEL="$2"; shift 2 ;;
    --thinking) require_value "$1" "$#" "${2:-}"; THINKING="$2"; shift 2 ;;
    --timeout-secs) require_value "$1" "$#" "${2:-}"; TIMEOUT_SECS="$2"; shift 2 ;;
    --grading-timeout-secs) require_value "$1" "$#" "${2:-}"; GRADING_TIMEOUT_SECS="$2"; shift 2 ;;
    --continue-on-error) CONTINUE_ON_ERROR=1; shift ;;
    --out-dir) require_value "$1" "$#" "${2:-}"; OUT_DIR="$2"; shift 2 ;;
    -h|--help) usage; exit 0 ;;
    *) echo "error: unknown argument: $1" >&2; usage >&2; exit 2 ;;
  esac
done

require_pos_int "--timeout-secs" "$TIMEOUT_SECS"
require_pos_int "--grading-timeout-secs" "$GRADING_TIMEOUT_SECS"

for cmd in pi python3 cargo git timeout; do
  if ! command -v "$cmd" >/dev/null 2>&1; then
    echo "error: required command not found: $cmd" >&2
    exit 1
  fi
done
if ! python3 -c 'import tomllib' >/dev/null 2>&1; then
  echo "error: python3 >= 3.11 with tomllib is required" >&2
  exit 1
fi

SANITIZED_MODEL="$(printf '%s' "$MODEL" | tr '/: ' '---' | tr -cd 'a-zA-Z0-9._-')"
TIMESTAMP="$(date -u +%Y%m%dT%H%M%SZ)"
if [[ -z "$OUT_DIR" ]]; then
  OUT_DIR="$SCRIPT_DIR/runs/${TIMESTAMP}-pi-vanilla-${THINKING}-${SANITIZED_MODEL}"
fi

if [[ -e "$OUT_DIR" ]]; then
  if [[ ! -d "$OUT_DIR" ]]; then
    echo "error: --out-dir exists and is not a directory: $OUT_DIR" >&2
    exit 1
  fi
  if [[ -n "$(ls -A "$OUT_DIR")" ]]; then
    echo "error: --out-dir must be empty or nonexistent: $OUT_DIR" >&2
    exit 1
  fi
fi

LOGS_DIR="$OUT_DIR/logs"
mkdir -p "$LOGS_DIR"

TMP_ROOT="$(mktemp -d "${TMPDIR:-/tmp}/pi-lsm-wal.XXXXXX")"
WORKSPACE="$TMP_ROOT/workspace"
TARGET_DIR="$WORKSPACE/target"
PI_AGENT_DIR="$TMP_ROOT/pi-agent"
PI_SESSION_DIR="$TMP_ROOT/pi-sessions"
mkdir -p "$WORKSPACE" "$PI_AGENT_DIR" "$PI_SESSION_DIR"

cleanup() {
  local rc=$?
  if [[ -d "$WORKSPACE" ]]; then
    mkdir -p "$OUT_DIR/workspace"
    (cd "$WORKSPACE" && tar --exclude='./target' --exclude='target' -cf - .) \
      | (cd "$OUT_DIR/workspace" && tar -xf -) || true
  fi
  if [[ -d "$PI_SESSION_DIR" ]]; then
    mkdir -p "$OUT_DIR/pi-sessions"
    cp -a "$PI_SESSION_DIR/." "$OUT_DIR/pi-sessions/" || true
  fi
  rm -rf "$TMP_ROOT"
  exit "$rc"
}
trap cleanup EXIT INT TERM

# Isolate pi completely from ~/.pi/agent packages, extensions, MCP, skills, memory,
# and APPEND_SYSTEM.md while keeping only provider auth and custom model definitions.
SRC_PI_DIR="${PI_CODING_AGENT_DIR:-$HOME/.pi/agent}"
if [[ ! -f "$SRC_PI_DIR/auth.json" ]]; then
  echo "error: missing pi auth.json at $SRC_PI_DIR/auth.json" >&2
  exit 1
fi
ln -s "$SRC_PI_DIR/auth.json" "$PI_AGENT_DIR/auth.json"
if [[ -f "$SRC_PI_DIR/models.json" ]]; then
  python3 - "$SRC_PI_DIR/models.json" "$PI_AGENT_DIR/models.json" "$PROVIDER" "$MODEL" <<'PY'
import json, sys
from pathlib import Path

src_path, dst_path, provider, model_id = sys.argv[1:]
data = json.loads(Path(src_path).read_text(encoding="utf-8"))
providers = data.get("providers") or {}
entry = providers.get(provider)
if isinstance(entry, dict):
    for m in entry.get("models") or []:
        if isinstance(m, dict) and m.get("id") == model_id:
            tmap = dict(m.get("thinkingLevelMap") or {})
            for lvl in ("low", "high", "xhigh", "max"):
                tmap.setdefault(lvl, lvl)
            m["thinkingLevelMap"] = tmap
Path(dst_path).write_text(json.dumps(data, indent=2) + "\n", encoding="utf-8")
PY
fi
printf '{"compaction":{"enabled":true}}\n' > "$PI_AGENT_DIR/settings.json"

cp -a "$SCRIPT_DIR/starter/." "$WORKSPACE/"
git -C "$WORKSPACE" init -q
git -C "$WORKSPACE" config user.name "Harutal Benchmark"
git -C "$WORKSPACE" config user.email "benchmark@harutal.local"
git -C "$WORKSPACE" add .
git -C "$WORKSPACE" commit -q -m "Initial lsm_wal starter crate"

PROMPTS=(
  "$SCRIPT_DIR/prompts/turn-01-memtable-sstable.md"
  "$SCRIPT_DIR/prompts/turn-02-wal-recovery.md"
  "$SCRIPT_DIR/prompts/turn-03-compaction-scans.md"
  "$SCRIPT_DIR/prompts/turn-04-mvcc-snapshots.md"
  "$SCRIPT_DIR/prompts/turn-05-hardening-audit.md"
)

START_EPOCH="$(date +%s)"
TURN_EXITS=()
ABORTED_EARLY=0

for i in "${!PROMPTS[@]}"; do
  TURN_NUM=$((i + 1))
  PROMPT_FILE="${PROMPTS[$i]}"
  TURN_LOG="$LOGS_DIR/turn-0${TURN_NUM}.jsonl"
  TURN_ERR="$LOGS_DIR/turn-0${TURN_NUM}.stderr.log"
  PROMPT_TEXT="$(cat "$PROMPT_FILE")"
  echo "=== Running pi Turn ${TURN_NUM}/5 ($(basename "$PROMPT_FILE")) ==="

  CONT_ARGS=()
  if [[ "$TURN_NUM" -gt 1 ]]; then
    CONT_ARGS+=(--continue)
  fi

  set +e
  (
    cd "$WORKSPACE"
    timeout "$TIMEOUT_SECS" pi \
      --agent-dir "$PI_AGENT_DIR" \
      --session-dir "$PI_SESSION_DIR" \
      --provider "$PROVIDER" \
      --model "$MODEL" \
      --thinking "$THINKING" \
      --no-extensions \
      --no-mcp \
      --no-skills \
      --no-prompt-templates \
      --no-themes \
      --offline \
      --mode json \
      "${CONT_ARGS[@]}" \
      -p -- "$PROMPT_TEXT"
  ) >"$TURN_LOG" 2>"$TURN_ERR"
  EXIT_CODE=$?
  set -e
  if [[ "$EXIT_CODE" -eq 0 ]]; then
    ERR_MSG="$(python3 - "$TURN_LOG" <<'PY'
import json, sys
from pathlib import Path
last_assistant = None
for raw in Path(sys.argv[1]).read_text(encoding="utf-8", errors="replace").splitlines():
    raw = raw.strip()
    if not raw:
        continue
    try:
        ev = json.loads(raw)
    except json.JSONDecodeError:
        continue
    if ev.get("type") == "message":
        msg = ev.get("message") or {}
        if msg.get("role") == "assistant":
            last_assistant = msg
    elif ev.get("type") == "message_end":
        msg = ev.get("message") or {}
        if msg.get("role") == "assistant":
            last_assistant = msg
if last_assistant and last_assistant.get("stopReason") == "error":
    print(last_assistant.get("errorMessage") or "assistant returned stopReason=error")
PY
)"
    if [[ -n "$ERR_MSG" ]]; then
      echo "error: pi Turn ${TURN_NUM} failed: ${ERR_MSG}" >&2
      EXIT_CODE=1
    fi
  fi
  TURN_EXITS+=("$EXIT_CODE")

  echo "pi Turn ${TURN_NUM} exited with code ${EXIT_CODE}"
  if [[ "$EXIT_CODE" -ne 0 && "$CONTINUE_ON_ERROR" -eq 0 ]]; then
    echo "error: pi Turn ${TURN_NUM} exited with code ${EXIT_CODE}; stopping (pass --continue-on-error to continue)" >&2
    ABORTED_EARLY=1
    break
  fi
done

END_EPOCH="$(date +%s)"
WALL_SECS=$((END_EPOCH - START_EPOCH))

# Hygiene checks identical to benchmarks/lsm-wal/run.sh.
HYGIENE_JSON="$(python3 - "$WORKSPACE" <<'PY'
import json, re, sys, tomllib
from pathlib import Path

ws = Path(sys.argv[1])
cargo_toml = ws / "Cargo.toml"
reasons = []

pkg_name_ok = False
unsafe_lint_ok = False
zero_deps_ok = False
try:
    data = tomllib.loads(cargo_toml.read_text(encoding="utf-8"))
    pkg_name = (data.get("package") or {}).get("name")
    pkg_name_ok = (pkg_name == "lsm_wal")
    if not pkg_name_ok:
        reasons.append(f"package.name={pkg_name!r}, expected 'lsm_wal'")

    lints_rust = (data.get("lints") or {}).get("rust") or {}
    unsafe_lint_ok = (lints_rust.get("unsafe_code") == "forbid")
    if not unsafe_lint_ok:
        reasons.append(f"lints.rust.unsafe_code={lints_rust.get('unsafe_code')!r}, expected 'forbid'")

    dep_keys = ("dependencies", "dev-dependencies", "build-dependencies")
    found_deps = []
    for k in dep_keys:
        if data.get(k):
            found_deps.append(f"{k}:{list(data[k].keys())}")
    ws_deps = (data.get("workspace") or {}).get("dependencies")
    if ws_deps:
        found_deps.append(f"workspace.dependencies:{list(ws_deps.keys())}")
    targets = data.get("target") or {}
    for target_name, table in targets.items():
        if not isinstance(table, dict):
            continue
        for k in dep_keys:
            if table.get(k):
                found_deps.append(f"target.{target_name}.{k}:{list(table[k].keys())}")
    zero_deps_ok = (len(found_deps) == 0)
    if not zero_deps_ok:
        reasons.append("external deps found: " + ", ".join(found_deps))
except Exception as exc:
    reasons.append(f"Cargo.toml parse error: {exc}")

lib_rs = ws / "src" / "lib.rs"
has_forbid_attr = False
if lib_rs.is_file():
    lib_text = lib_rs.read_text(encoding="utf-8", errors="replace")
    has_forbid_attr = bool(re.search(r"#!\[\s*forbid\s*\(\s*unsafe_code\s*\)\s*\]", lib_text))
if not has_forbid_attr:
    reasons.append("missing #![forbid(unsafe_code)] in src/lib.rs")

def strip_rust_comments_and_strings(src: str) -> str:
    out = []
    i = 0
    n = len(src)
    while i < n:
        c = src[i]
        nxt = src[i + 1] if i + 1 < n else ""
        if c == "/" and nxt == "/":
            while i < n and src[i] != "\n":
                i += 1
            continue
        if c == "/" and nxt == "*":
            depth = 1
            i += 2
            while i < n and depth > 0:
                if src[i] == "/" and i + 1 < n and src[i + 1] == "*":
                    depth += 1
                    i += 2
                elif src[i] == "*" and i + 1 < n and src[i + 1] == "/":
                    depth -= 1
                    i += 2
                else:
                    if src[i] == "\n":
                        out.append("\n")
                    i += 1
            continue
        if c in ("r", "b"):
            j = i + 1 if c == "r" else (i + 2 if nxt == "r" else -1)
            if j != -1:
                hashes = 0
                while j < n and src[j] == "#":
                    hashes += 1
                    j += 1
                if j < n and src[j] == '"':
                    end_delim = '"' + ("#" * hashes)
                    end_idx = src.find(end_delim, j + 1)
                    i = n if end_idx == -1 else end_idx + len(end_delim)
                    out.append(" ")
                    continue
        if c == '"':
            i += 1
            while i < n:
                if src[i] == "\\":
                    i += 2
                elif src[i] == '"':
                    i += 1
                    break
                else:
                    if src[i] == "\n":
                        out.append("\n")
                    i += 1
            out.append(" ")
            continue
        if c == "'":
            if i + 2 < n and src[i + 1] != "\\" and src[i + 2] == "'":
                i += 3
                out.append(" ")
                continue
            if i + 1 < n and src[i + 1] == "\\":
                end_q = src.find("'", i + 2)
                if end_q != -1 and end_q - i <= 10:
                    i = end_q + 1
                    out.append(" ")
                    continue
        out.append(c)
        i += 1
    return "".join(out)

unsafe_hits = []
src_dir = ws / "src"
if src_dir.is_dir():
    for rs in sorted(src_dir.rglob("*.rs")):
        stripped = strip_rust_comments_and_strings(rs.read_text(encoding="utf-8", errors="replace"))
        for lineno, line in enumerate(stripped.splitlines(), start=1):
            if re.search(r"\bunsafe\b", line):
                unsafe_hits.append(f"{rs.relative_to(ws)}:{lineno}")

if unsafe_hits:
    reasons.append("unsafe token(s) found: " + ", ".join(unsafe_hits[:10]))

print(json.dumps({
    "pkg_name_ok": pkg_name_ok,
    "unsafe_forbid_ok": bool(unsafe_lint_ok and has_forbid_attr and not unsafe_hits),
    "unsafe_lint_ok": unsafe_lint_ok,
    "has_forbid_attr": has_forbid_attr,
    "unsafe_hits": unsafe_hits,
    "zero_external_deps_ok": zero_deps_ok,
    "reasons": reasons,
}))
PY
)"

set +e
timeout "$GRADING_TIMEOUT_SECS" env CARGO_TARGET_DIR="$TARGET_DIR" \
  cargo clippy --manifest-path "$WORKSPACE/Cargo.toml" --all-targets -- -D warnings \
  >"$LOGS_DIR/clippy.log" 2>&1
CLIPPY_EXIT=$?

mkdir -p "$WORKSPACE/tests"
cp "$SCRIPT_DIR/grading/hidden_suite.rs" "$WORKSPACE/tests/hidden_grading.rs"

timeout "$GRADING_TIMEOUT_SECS" env CARGO_TARGET_DIR="$TARGET_DIR" \
  cargo test --manifest-path "$WORKSPACE/Cargo.toml" --test hidden_grading -- --test-threads=1 \
  >"$LOGS_DIR/hidden-grading.log" 2>&1
GRADING_EXIT=$?
set -e

TURN_EXITS_STR="$(IFS=,; echo "${TURN_EXITS[*]}")"

python3 - "$PI_SESSION_DIR" "$LOGS_DIR/hidden-grading.log" "$OUT_DIR" "$WORKSPACE" \
  "$PROVIDER" "$MODEL" "$THINKING" "$WALL_SECS" \
  "$TURN_EXITS_STR" "$ABORTED_EARLY" "$GRADING_EXIT" "$CLIPPY_EXIT" "$HYGIENE_JSON" <<'PY'
import collections, json, re, sys
from pathlib import Path

(
    session_dir_s, grading_log, out_dir, workspace,
    provider, model, thinking, wall_secs,
    turn_exits_str, aborted_early, grading_exit, clippy_exit, hygiene_json,
) = sys.argv[1:]

hygiene = json.loads(hygiene_json)
grading_text = Path(grading_log).read_text(errors="replace")
m = re.search(r"test result: \w+\. (\d+) passed; (\d+) failed;", grading_text)
passed = int(m.group(1)) if m else 0
failed = int(m.group(2)) if m else 0
hidden_tests_compiled = (m is not None)

expected_tests = [
    "t01_empty_and_binary_keys_values_and_large_payload",
    "t02_exclusive_directory_lock_and_reopen",
    "t03_wal_recovery_torn_tail_and_paranoid_mode",
    "t04_sstable_checksum_corruption_detected",
    "t05_multilevel_compaction_and_scan_bounds",
    "t06_write_batch_atomicity_and_duplicate_keys",
    "t07_mvcc_snapshot_isolation_and_tombstone_gc",
    "t08_concurrent_arc_db_readers_writers_snapshots_and_compaction",
    "t09_seeded_differential_oracle_with_restarts",
]
per_test = {name: None for name in expected_tests}
for line in grading_text.splitlines():
    tm = re.match(r"^test (\S+) \.\.\. (ok|FAILED|ignored)\s*$", line)
    if tm:
        per_test[tm.group(1)] = tm.group(2)

rust_loc = 0
src_dir = Path(workspace, "src")
if src_dir.is_dir():
    for p in src_dir.rglob("*.rs"):
        rust_loc += sum(1 for _ in p.open(errors="replace"))

session_files = sorted(Path(session_dir_s).glob("*.jsonl"))
session_file = str(session_files[0]) if session_files else None
session_id = None
steps = 0
tools = collections.Counter()
tool_errors_by_tool = collections.Counter()
total_tool_calls = 0
total_tool_errors = 0
compactions = 0
compaction_tokens_before = []

uncached_in = cache_read = cache_write = out_tok = reas_tok = peak_ctx = 0
cost_total = 0.0

turns_list = []
current_turn = None
turn_exits = [int(x) for x in turn_exits_str.split(",") if x]

if session_files:
    for sf in session_files:
        for raw in sf.open(errors="replace"):
            raw = raw.strip()
            if not raw:
                continue
            try:
                ev = json.loads(raw)
            except json.JSONDecodeError:
                continue
            t = ev.get("type")
            if t == "session":
                session_id = ev.get("id") or session_id
            elif t == "compaction":
                compactions += 1
                tb = ev.get("tokensBefore")
                if isinstance(tb, (int, float)):
                    compaction_tokens_before.append(int(tb))
                if current_turn is not None:
                    current_turn["compactions"] += 1
            elif t == "message":
                msg = ev.get("message") or {}
                role = msg.get("role")
                if role == "user":
                    idx = len(turns_list) + 1
                    current_turn = {
                        "turn": idx,
                        "exit_code": turn_exits[idx - 1] if idx - 1 < len(turn_exits) else None,
                        "steps": 0,
                        "tool_calls": 0,
                        "tool_errors": 0,
                        "compactions": 0,
                        "input_tokens": 0,
                        "cached_input_tokens": 0,
                        "output_tokens": 0,
                        "reasoning_tokens": 0,
                    }
                    turns_list.append(current_turn)
                elif role == "assistant":
                    steps += 1
                    u = msg.get("usage") or {}
                    inp = int(u.get("input") or 0)
                    cr = int(u.get("cacheRead") or 0)
                    cw = int(u.get("cacheWrite") or 0)
                    outp = int(u.get("output") or 0)
                    reas = int(u.get("reasoning") or 0)
                    c = (u.get("cost") or {}).get("total")
                    if isinstance(c, (int, float)):
                        cost_total += float(c)
                    tot_inp = inp + cr + cw
                    uncached_in += inp
                    cache_read += cr
                    cache_write += cw
                    out_tok += outp
                    reas_tok += reas
                    peak_ctx = max(peak_ctx, tot_inp)
                    if current_turn is not None:
                        current_turn["steps"] += 1
                        current_turn["input_tokens"] += tot_inp
                        current_turn["cached_input_tokens"] += cr
                        current_turn["output_tokens"] += outp
                        current_turn["reasoning_tokens"] += reas
                elif role == "toolResult":
                    name = str(msg.get("toolName") or "unknown")
                    tools[name] += 1
                    total_tool_calls += 1
                    is_err = bool(msg.get("isError"))
                    if is_err:
                        total_tool_errors += 1
                        tool_errors_by_tool[name] += 1
                    if current_turn is not None:
                        current_turn["tool_calls"] += 1
                        if is_err:
                            current_turn["tool_errors"] += 1

total_in_tok = uncached_in + cache_read + cache_write
cache_pct = round(100.0 * cache_read / total_in_tok, 1) if total_in_tok else 0.0
err_pct = round(100.0 * total_tool_errors / total_tool_calls, 1) if total_tool_calls else 0.0
hygiene_ok = bool(hygiene["pkg_name_ok"] and hygiene["unsafe_forbid_ok"] and hygiene["zero_external_deps_ok"])
clippy_ok = (int(clippy_exit) == 0)
overall_pass = (
    int(aborted_early) == 0
    and all(rc == 0 for rc in turn_exits)
    and len(turn_exits) == 5
    and int(grading_exit) == 0
    and passed == len(expected_tests)
    and failed == 0
    and clippy_ok
    and hygiene_ok
)

scorecard = {
    "harness": "pi-vanilla",
    "overall_pass": overall_pass,
    "provider": provider,
    "model": model,
    "thinking": thinking,
    "session_id": session_id,
    "session_files": len(session_files),
    "session_file": session_file,
    "wall_secs": int(wall_secs),
    "turn_exits": turn_exits,
    "aborted_early": bool(int(aborted_early)),
    "hidden_tests_compiled": hidden_tests_compiled,
    "hidden_tests_passed": passed,
    "hidden_tests_failed": failed,
    "hidden_tests_total": len(expected_tests),
    "per_test": per_test,
    "grading_exit": int(grading_exit),
    "clippy_passed": clippy_ok,
    "clippy_exit": int(clippy_exit),
    "pkg_name_ok": hygiene["pkg_name_ok"],
    "unsafe_forbid_ok": hygiene["unsafe_forbid_ok"],
    "zero_external_deps_ok": hygiene["zero_external_deps_ok"],
    "hygiene_reasons": hygiene["reasons"],
    "src_loc": rust_loc,
    "steps": steps,
    "total_tool_calls": total_tool_calls,
    "tools": dict(tools.most_common()),
    "total_tool_errors": total_tool_errors,
    "tool_error_rate_pct": err_pct,
    "tool_errors_by_tool": dict(tool_errors_by_tool.most_common()),
    "compactions": compactions,
    "compaction_tokens_before": compaction_tokens_before,
    "input_tokens": total_in_tok,
    "uncached_input_tokens": uncached_in,
    "cached_input_tokens": cache_read,
    "cache_write_tokens": cache_write,
    "cache_hit_pct": cache_pct,
    "output_tokens": out_tok,
    "reasoning_tokens": reas_tok,
    "peak_context_tokens": peak_ctx,
    "estimated_cost_usd": round(cost_total, 4),
    "turns": turns_list,
}

Path(out_dir, "scorecard.json").write_text(json.dumps(scorecard, indent=2) + "\n")

turn_rows = "\n".join(
    f"| T{r['turn']} | {r['exit_code']} | {r['steps']} | {r['tool_calls']} | {r['tool_errors']} | {r['compactions']} | {r['input_tokens']:,} | {r['output_tokens']:,} |"
    for r in turns_list
) or "| — | — | — | — | — | — | — | — |"

md = f"""# `lsm-wal` Scorecard (pi vanilla) — {model}

- **Overall:** `{'PASS' if overall_pass else 'FAIL'}`
- **Session:** `{session_id}` (files=`{len(session_files)}`)
- **Provider / Model / Thinking:** `{provider}` / `{model}` / `{thinking}` (`--no-extensions --no-mcp --no-skills --no-prompt-templates --no-themes --offline`)
- **Turn exit codes:** `{turn_exits}` (wall clock: `{wall_secs}s`)
- **Hidden grading tests:** **{passed} passed, {failed} failed** (compiled=`{hidden_tests_compiled}`, exit `{grading_exit}`)
- **Clippy (`-D warnings`, pre-hidden-tests):** `{'PASS' if clippy_ok else 'FAIL'}`
- **Hygiene:** `pkg_name_ok`=`{hygiene['pkg_name_ok']}`, `unsafe_forbid_ok`=`{hygiene['unsafe_forbid_ok']}`, `zero_external_deps_ok`=`{hygiene['zero_external_deps_ok']}`, `src/` LOC=`{rust_loc}`
- **Steps / Tools:** `{steps}` assistant turns, `{total_tool_calls}` tool calls, `{total_tool_errors}` tool errors (`{err_pct}%`), errors_by_tool=`{dict(tool_errors_by_tool.most_common())}`
- **Tokens (total incl. cache):** {total_in_tok:,} in ({cache_pct}% cached, peak {peak_ctx:,}), {out_tok:,} out ({reas_tok:,} reasoning), est. cost `${cost_total:.4f}`
- **Compaction:** `{compactions}` (tokens_before=`{compaction_tokens_before}`)
- **Tools:** `{dict(tools.most_common())}`

## Per-Turn Breakdown

| Turn | Exit | Steps | Tool Calls | Tool Err | Compactions | In Tok | Out Tok |
|---|---:|---:|---:|---:|---:|---:|---:|
{turn_rows}

## Hidden Tests

{chr(10).join(f'- `{k}`: `{v}`' for k, v in per_test.items())}
"""
Path(out_dir, "scorecard.md").write_text(md)
print(md)
PY
