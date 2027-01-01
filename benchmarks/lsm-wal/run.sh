#!/usr/bin/env bash
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "$SCRIPT_DIR/../.." && pwd)"

PROVIDER=""
MODEL=""
REASONING="high"
PERMISSION_MODE="danger-full-access"
HARUTAL_CLI=""
WORKER_BIN=""
TIMEOUT_SECS="1200"
MAX_STEPS="120"
GRADING_TIMEOUT_SECS="300"
CONTINUE_ON_ERROR=0
AST_FLAG=""
OUT_DIR=""

usage() {
  cat <<'EOF'
Usage: benchmarks/lsm-wal/run.sh --provider <ID> --model <ID> [OPTIONS]

Runs the 5-turn lsm-wal benchmark in a single --no-rlm Harutal session inside an
isolated mktemp -d workspace outside this repository.

Options:
  --provider <ID>                Harutal provider id (required)
  --model <ID>                   Harutal model id (required)
  --reasoning <LEVEL>            Reasoning effort level (default: high)
  --permission-mode <MODE>       Permission mode (default: danger-full-access)
  --harutal-cli <PATH>           Path to harutal-cli binary (auto-detected if omitted)
  --worker-bin <PATH>            Path to harutal-monty-worker binary (optional)
  --timeout-secs <N>             Per-turn timeout in seconds (default: 1200)
  --max-steps <N>                Per-turn max steps (default: 120)
  --grading-timeout-secs <N>     Timeout for grading cargo test/clippy (default: 300)
  --continue-on-error            Keep running later turns after a non-zero exit
  --ast                          Force-enable tools.ast.* for this run
  --no-ast                       Disable tools.ast.* for this run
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
    --reasoning) require_value "$1" "$#" "${2:-}"; REASONING="$2"; shift 2 ;;
    --permission-mode) require_value "$1" "$#" "${2:-}"; PERMISSION_MODE="$2"; shift 2 ;;
    --harutal-cli) require_value "$1" "$#" "${2:-}"; HARUTAL_CLI="$2"; shift 2 ;;
    --worker-bin) require_value "$1" "$#" "${2:-}"; WORKER_BIN="$2"; shift 2 ;;
    --timeout-secs) require_value "$1" "$#" "${2:-}"; TIMEOUT_SECS="$2"; shift 2 ;;
    --max-steps) require_value "$1" "$#" "${2:-}"; MAX_STEPS="$2"; shift 2 ;;
    --grading-timeout-secs) require_value "$1" "$#" "${2:-}"; GRADING_TIMEOUT_SECS="$2"; shift 2 ;;
    --continue-on-error) CONTINUE_ON_ERROR=1; shift ;;
    --ast) AST_FLAG="--ast"; shift ;;
    --no-ast) AST_FLAG="--no-ast"; shift ;;
    --out-dir) require_value "$1" "$#" "${2:-}"; OUT_DIR="$2"; shift 2 ;;
    -h|--help) usage; exit 0 ;;
    *) echo "error: unknown argument: $1" >&2; usage >&2; exit 2 ;;
  esac
done

if [[ -z "$PROVIDER" || -z "$MODEL" ]]; then
  echo "error: --provider and --model are required" >&2
  usage >&2
  exit 2
fi

require_pos_int "--timeout-secs" "$TIMEOUT_SECS"
require_pos_int "--max-steps" "$MAX_STEPS"
require_pos_int "--grading-timeout-secs" "$GRADING_TIMEOUT_SECS"

# Preflight dependencies.
for cmd in python3 cargo git timeout; do
  if ! command -v "$cmd" >/dev/null 2>&1; then
    echo "error: required command not found: $cmd" >&2
    exit 1
  fi
done
if ! python3 -c 'import tomllib' >/dev/null 2>&1; then
  echo "error: python3 >= 3.11 with tomllib is required" >&2
  exit 1
fi
if ! command -v zstd >/dev/null 2>&1; then
  echo "warning: zstd not found; sealed *.jsonl.zst segments cannot be decompressed" >&2
fi

if [[ -z "$HARUTAL_CLI" ]]; then
  if [[ -x "$REPO_ROOT/target/debug/harutal-cli" ]]; then
    HARUTAL_CLI="$REPO_ROOT/target/debug/harutal-cli"
  elif [[ -x "$REPO_ROOT/target/release/harutal-cli" ]]; then
    HARUTAL_CLI="$REPO_ROOT/target/release/harutal-cli"
  elif command -v harutal-cli >/dev/null 2>&1; then
    HARUTAL_CLI="$(command -v harutal-cli)"
  else
    echo "error: could not find harutal-cli; pass --harutal-cli <PATH>" >&2
    exit 1
  fi
fi

if [[ ! -x "$HARUTAL_CLI" ]]; then
  echo "error: harutal-cli is not executable: $HARUTAL_CLI" >&2
  exit 1
fi

SANITIZED_MODEL="$(printf '%s' "$MODEL" | tr '/: ' '---' | tr -cd 'a-zA-Z0-9._-')"
TIMESTAMP="$(date -u +%Y%m%dT%H%M%SZ)"
if [[ -z "$OUT_DIR" ]]; then
  OUT_DIR="$SCRIPT_DIR/runs/${TIMESTAMP}-${SANITIZED_MODEL}"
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

# Run the agent in an isolated temp workspace outside the Harutal repo so
# shell.exec under danger-full-access cannot read grading/hidden_suite.rs.
TMP_ROOT="$(mktemp -d "${TMPDIR:-/tmp}/harutal-lsm-wal.XXXXXX")"
WORKSPACE="$TMP_ROOT/workspace"
TARGET_DIR="$WORKSPACE/target"
mkdir -p "$WORKSPACE"

cleanup() {
  local rc=$?
  if [[ -d "$WORKSPACE" ]]; then
    mkdir -p "$OUT_DIR/workspace"
    # Copy workspace back without build artifacts (target/).
    (cd "$WORKSPACE" && tar --exclude='./target' --exclude='target' -cf - .) \
      | (cd "$OUT_DIR/workspace" && tar -xf -) || true
  fi
  rm -rf "$TMP_ROOT"
  exit "$rc"
}
trap cleanup EXIT INT TERM

cp -a "$SCRIPT_DIR/starter/." "$WORKSPACE/"
git -C "$WORKSPACE" init -q
git -C "$WORKSPACE" config user.name "Harutal Benchmark"
git -C "$WORKSPACE" config user.email "benchmark@harutal.local"
git -C "$WORKSPACE" add .
git -C "$WORKSPACE" commit -q -m "Initial lsm_wal starter crate"

WORKER_ARGS=()
if [[ -n "$WORKER_BIN" ]]; then
  WORKER_ARGS+=(--worker-bin "$WORKER_BIN")
elif [[ -x "$(dirname "$HARUTAL_CLI")/harutal-monty-worker" ]]; then
  WORKER_ARGS+=(--worker-bin "$(dirname "$HARUTAL_CLI")/harutal-monty-worker")
fi

PROMPTS=(
  "$SCRIPT_DIR/prompts/turn-01-memtable-sstable.md"
  "$SCRIPT_DIR/prompts/turn-02-wal-recovery.md"
  "$SCRIPT_DIR/prompts/turn-03-compaction-scans.md"
  "$SCRIPT_DIR/prompts/turn-04-mvcc-snapshots.md"
  "$SCRIPT_DIR/prompts/turn-05-hardening-audit.md"
)

SESSION_ID=""
SESSION_LOG_PATH=""
START_EPOCH="$(date +%s)"
TURN_EXITS=()
ABORTED_EARLY=0

for i in "${!PROMPTS[@]}"; do
  TURN_NUM=$((i + 1))
  PROMPT_FILE="${PROMPTS[$i]}"
  TURN_LOG="$LOGS_DIR/turn-0${TURN_NUM}.log"
  echo "=== Running Turn ${TURN_NUM}/5 ($(basename "$PROMPT_FILE")) ==="

  SESSION_ARGS=()
  if [[ -n "$SESSION_ID" ]]; then
    SESSION_ARGS+=(--session "$SESSION_ID")
  fi
  if [[ -n "$AST_FLAG" ]]; then
    SESSION_ARGS+=("$AST_FLAG")
  fi

  set +e
  "$HARUTAL_CLI" \
    "${WORKER_ARGS[@]}" \
    --workspace "$WORKSPACE" \
    "${SESSION_ARGS[@]}" \
    --provider "$PROVIDER" \
    --model "$MODEL" \
    --reasoning "$REASONING" \
    --permission-mode "$PERMISSION_MODE" \
    --no-rlm \
    --max-steps "$MAX_STEPS" \
    --timeout-secs "$TIMEOUT_SECS" \
    --prompt-file "$PROMPT_FILE" \
    >"$TURN_LOG" 2>&1
  EXIT_CODE=$?
  set -e
  TURN_EXITS+=("$EXIT_CODE")

  if [[ -z "$SESSION_ID" ]]; then
    SESSION_ID="$(grep -m1 '^session: ' "$TURN_LOG" | sed 's/^session: //' | tr -d '\r' || true)"
  fi
  if [[ -z "$SESSION_LOG_PATH" ]]; then
    SESSION_LOG_PATH="$(grep -m1 '^log: ' "$TURN_LOG" | sed 's/^log: //' | tr -d '\r' || true)"
  fi

  echo "Turn ${TURN_NUM} exited with code ${EXIT_CODE} (session=${SESSION_ID:-unknown})"
  if [[ -z "$SESSION_ID" ]]; then
    echo "error: failed to capture session id from $TURN_LOG" >&2
    exit 1
  fi
  if [[ "$EXIT_CODE" -ne 0 && "$CONTINUE_ON_ERROR" -eq 0 ]]; then
    echo "error: Turn ${TURN_NUM} exited with code ${EXIT_CODE}; stopping (pass --continue-on-error to continue)" >&2
    ABORTED_EARLY=1
    break
  fi
done

END_EPOCH="$(date +%s)"
WALL_SECS=$((END_EPOCH - START_EPOCH))

# Hygiene checks via Python (Cargo.toml deps across all tables, crate name,
# lints.rust.unsafe_code, #![forbid(unsafe_code)], and non-comment unsafe tokens).
HYGIENE_JSON="$(python3 - "$WORKSPACE" <<'PY'
import json, re, sys, tomllib
from pathlib import Path

ws = Path(sys.argv[1])
cargo_toml = ws / "Cargo.toml"
reasons = []

# 1. Cargo.toml checks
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

# 2. #![forbid(unsafe_code)] in src/lib.rs and strip comments/strings to scan for unsafe tokens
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
        # Line comment
        if c == "/" and nxt == "/":
            while i < n and src[i] != "\n":
                i += 1
            continue
        # Block comment (nested)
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
        # Raw string r#"..."# or br#"..."#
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
        # Normal string "..."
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
        # Char literal (avoid lifetimes like 'a)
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

# Run clippy on the agent's crate BEFORE copying hidden grading tests.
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

if [[ -z "$SESSION_LOG_PATH" ]]; then
  SESSION_LOG_PATH="${XDG_DATA_HOME:-$HOME/.local/share}/harutal/sessions/${SESSION_ID}/events.jsonl"
fi
TURN_EXITS_STR="$(IFS=,; echo "${TURN_EXITS[*]}")"

python3 - "$SESSION_LOG_PATH" "$LOGS_DIR/hidden-grading.log" "$OUT_DIR" "$WORKSPACE" \
  "$PROVIDER" "$MODEL" "$REASONING" "$SESSION_ID" "$WALL_SECS" \
  "$TURN_EXITS_STR" "$ABORTED_EARLY" "$GRADING_EXIT" "$CLIPPY_EXIT" "$HYGIENE_JSON" <<'PY'
import collections, json, re, shutil, subprocess, sys
from pathlib import Path

(
    session_log_path, grading_log, out_dir, workspace,
    provider, model, reasoning, session_id, wall_secs,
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
        tname, status = tm.group(1), tm.group(2)
        per_test[tname] = status

rust_loc = 0
src_dir = Path(workspace, "src")
if src_dir.is_dir():
    for p in src_dir.rglob("*.rs"):
        rust_loc += sum(1 for _ in p.open(errors="replace"))

# Load sealed segments/*.jsonl.zst + active events.jsonl, deduplicated by seq.
active_path = Path(session_log_path)
session_dir = active_path.parent
segments_dir = session_dir / "segments"
session_log_found = active_path.is_file()
events_by_seq = {}
events_no_seq = []
malformed_lines = 0
segments_read = 0
zstd_missing = False

def ingest_lines(lines):
    global malformed_lines
    for raw in lines:
        if not raw.strip():
            continue
        try:
            ev = json.loads(raw)
        except json.JSONDecodeError:
            malformed_lines += 1
            continue
        if not isinstance(ev, dict):
            malformed_lines += 1
            continue
        if ev.get("kind") != "event":
            continue
        if ev.get("type") == "context/checkpoint":
            # Skip checkpoint wrapper and its embedded duplicate events.
            continue
        seq = ev.get("seq")
        if isinstance(seq, int):
            events_by_seq.setdefault(seq, ev)
        else:
            events_no_seq.append(ev)

if segments_dir.is_dir():
    seg_files = sorted(segments_dir.glob("*.jsonl.zst"))
    if seg_files:
        if shutil.which("zstd"):
            for seg in seg_files:
                res = subprocess.run(
                    ["zstd", "-dc", str(seg)],
                    capture_output=True,
                    text=True,
                    errors="replace",
                    check=False,
                )
                if res.returncode == 0:
                    ingest_lines(res.stdout.splitlines())
                    segments_read += 1
                else:
                    malformed_lines += 1
        else:
            zstd_missing = True

if session_log_found:
    ingest_lines(active_path.read_text(errors="replace").splitlines())

events = [events_by_seq[k] for k in sorted(events_by_seq)] + events_no_seq

tools = collections.Counter()
errors_by_code = collections.Counter()
errors_by_tool = collections.Counter()
after_context_errors = 0
program_outcomes = collections.Counter()
compaction_triggers = {}
self_compactions_ok = 0
auto_compactions_ok = 0
compactions_failed = 0
compactions_cancelled = 0
compaction_reminders = collections.Counter()
compaction_violations = collections.Counter()
recall_calls = 0
recall_chars = 0
recall_total_chars = 0
source_calls = 0
context_stats_calls = 0
context_compact_calls = 0
memory_commits = 0
memory_rejections = 0
memory_reminders = 0
outer_run_code_calls = 0
programs = 0
steps = 0
resets = 0
in_tok = cached_tok = out_tok = reas_tok = peak_ctx = 0
sum_in_tok = sum_cached_tok = sum_out_tok = sum_reas_tok = 0

call_id_to_tool = {}
call_id_to_parent = {}
programs_with_host_error = set()
host_tool_errors = 0
run_code_only_errors = 0
run_code_wrapped_errors = 0
host_calls_by_program = collections.Counter()
program_call_ids = set()

# Per-turn tracking
turn_order = []
turn_stats = {}
current_turn_id = None

def ensure_turn(tid):
    if tid not in turn_stats:
        turn_order.append(tid)
        turn_stats[tid] = {
            "turn_id": tid,
            "steps": 0,
            "programs": 0,
            "host_calls": 0,
            "errors": 0,
            "distinct_errors": 0,
            "compactions_ok": 0,
            "input_tokens": 0,
            "cached_input_tokens": 0,
            "output_tokens": 0,
            "reasoning_tokens": 0,
        }
    return turn_stats[tid]

turn_exits = [int(x) for x in turn_exits_str.split(",") if x]

for ev in events:
    t = ev.get("type")
    d = ev.get("data") or {}
    if not isinstance(d, dict):
        continue

    if t == "turn/start":
        current_turn_id = d.get("turn_id")
        if current_turn_id:
            ensure_turn(current_turn_id)
    elif t == "turn/end":
        tid = d.get("turn_id")
        if tid:
            ensure_turn(tid)
        current_turn_id = None
    elif t == "usage":
        inp = int(d.get("input_tokens") or 0)
        cached = int(d.get("cached_input_tokens") or 0)
        outp = int(d.get("output_tokens") or 0)
        reas = int(d.get("reasoning_tokens") or 0)
        in_tok += inp
        cached_tok += cached
        out_tok += outp
        reas_tok += reas
        peak_ctx = max(peak_ctx, inp)
        if current_turn_id:
            ts = ensure_turn(current_turn_id)
            ts["input_tokens"] += inp
            ts["cached_input_tokens"] += cached
            ts["output_tokens"] += outp
            ts["reasoning_tokens"] += reas
    elif t == "block/completed":
        steps += 1
        if current_turn_id:
            ensure_turn(current_turn_id)["steps"] += 1
    elif t == "program/start":
        programs += 1
        cid = d.get("call_id")
        if cid:
            program_call_ids.add(cid)
        if current_turn_id:
            ensure_turn(current_turn_id)["programs"] += 1
    elif t == "program/end":
        outcome = d.get("outcome") or {}
        kind = outcome.get("kind", "unknown") if isinstance(outcome, dict) else "unknown"
        program_outcomes[kind] += 1
    elif t == "compaction/start":
        cid = d.get("compaction_id")
        trig = d.get("trigger", "unknown")
        if cid:
            compaction_triggers[cid] = trig
    elif t == "compaction/end":
        cid = d.get("compaction_id")
        status = d.get("status", "unknown")
        trig = compaction_triggers.get(cid, "unknown")
        if status == "ok":
            if trig == "model_blocks":
                self_compactions_ok += 1
            else:
                auto_compactions_ok += 1
            if current_turn_id:
                ensure_turn(current_turn_id)["compactions_ok"] += 1
        elif status == "failed":
            compactions_failed += 1
        elif status == "cancelled":
            compactions_cancelled += 1
    elif t == "compaction/reminder":
        compaction_reminders[str(d.get("tier", "unknown"))] += 1
    elif t == "compaction/violation":
        compaction_violations[str(d.get("reason", "unknown"))] += 1
    elif t == "compaction/summarizer":
        u = d.get("usage")
        if isinstance(u, dict):
            sum_in_tok += int(u.get("input_tokens") or 0)
            sum_cached_tok += int(u.get("cached_input_tokens") or 0)
            sum_out_tok += int(u.get("output_tokens") or 0)
            sum_reas_tok += int(u.get("reasoning_tokens") or 0)
    elif t == "memory/session.commit":
        memory_commits += 1
    elif t == "memory/session.rejected":
        memory_rejections += 1
    elif t == "memory/reminder":
        memory_reminders += 1
    elif t == "runtime/reset":
        resets += 1
    elif t == "tool/call":
        call_id = d.get("call_id")
        payload = d.get("payload") or {}
        if not isinstance(payload, dict):
            continue
        if "run_code" in payload:
            outer_run_code_calls += 1
            if call_id:
                call_id_to_tool[call_id] = "run_code"
                program_call_ids.add(call_id)
        elif "host_tool" in payload and isinstance(payload["host_tool"], dict):
            ht_wrap = payload["host_tool"]
            parent_cid = ht_wrap.get("parent_call_id")
            call = ht_wrap.get("call") or {}
            name = call.get("tool") or call.get("name")
            if name:
                tools[name] += 1
                if call_id:
                    call_id_to_tool[call_id] = name
                    if parent_cid:
                        call_id_to_parent[call_id] = parent_cid
                if parent_cid:
                    host_calls_by_program[parent_cid] += 1
                if current_turn_id:
                    ensure_turn(current_turn_id)["host_calls"] += 1
                if name == "context.recall":
                    recall_calls += 1
                elif name == "context.source":
                    source_calls += 1
                elif name == "context.stats":
                    context_stats_calls += 1
                elif name == "context.compact":
                    context_compact_calls += 1
    elif t == "tool/result":
        call_id = d.get("call_id")
        tname = call_id_to_tool.get(call_id, "unknown")
        out = d.get("outcome") or {}
        if not isinstance(out, dict):
            continue
        if "err" in out:
            err = out["err"]
            code = err.get("code", "err") if isinstance(err, dict) else "err"
            msg = err.get("message", "") if isinstance(err, dict) else ""
            errors_by_code[code] += 1
            errors_by_tool[tname] += 1
            is_wrapped = False
            if tname == "run_code":
                if call_id in programs_with_host_error or "Exception: TOOL_ERROR" in str(msg):
                    run_code_wrapped_errors += 1
                    is_wrapped = True
                else:
                    run_code_only_errors += 1
            else:
                host_tool_errors += 1
                parent_cid = call_id_to_parent.get(call_id)
                if parent_cid:
                    programs_with_host_error.add(parent_cid)
            if "after_context" in str(msg):
                after_context_errors += 1
            if current_turn_id:
                ts = ensure_turn(current_turn_id)
                ts["errors"] += 1
                if not is_wrapped:
                    ts["distinct_errors"] += 1
        elif "ok" in out and isinstance(out["ok"], dict):
            ht = out["ok"].get("host_tool")
            if isinstance(ht, dict) and ht.get("tool") == "context.recall":
                res = ht.get("result") or {}
                if isinstance(res, dict):
                    recall_chars += len(res.get("text") or "")
                    recall_total_chars += int(res.get("total_chars") or 0)

total_host_calls = sum(tools.values())
shell_exec_calls = tools.get("shell.exec", 0)
native_tool_calls = total_host_calls - shell_exec_calls
total_tool_errors = sum(errors_by_code.values())
tool_error_rate_pct = round(100.0 * total_tool_errors / max(1, total_host_calls + outer_run_code_calls), 2)
distinct_tool_errors = host_tool_errors + run_code_only_errors
distinct_error_rate_pct = round(100.0 * distinct_tool_errors / max(1, total_host_calls + outer_run_code_calls), 2)

prog_count_for_avg = len(program_call_ids)
batch_sizes = [host_calls_by_program.get(cid, 0) for cid in program_call_ids]
avg_host_calls_per_program = round(sum(batch_sizes) / prog_count_for_avg, 2) if prog_count_for_avg else 0.0
multi_call_programs = sum(1 for n in batch_sizes if n >= 2)
multi_call_program_pct = round(100.0 * multi_call_programs / prog_count_for_avg, 1) if prog_count_for_avg else 0.0
max_batch_size = max(batch_sizes) if batch_sizes else 0

cache_pct = round(100.0 * cached_tok / in_tok, 1) if in_tok else 0.0
sum_cache_pct = round(100.0 * sum_cached_tok / sum_in_tok, 1) if sum_in_tok else 0.0

turns_list = []
for idx, tid in enumerate(turn_order):
    row = dict(turn_stats[tid])
    row["turn"] = idx + 1
    row["exit_code"] = turn_exits[idx] if idx < len(turn_exits) else None
    turns_list.append(row)

overall_pass = bool(
    aborted_early == "0"
    and len(turn_exits) == 5
    and all(c == 0 for c in turn_exits)
    and int(grading_exit) == 0
    and hidden_tests_compiled
    and failed == 0
    and passed == len(expected_tests)
    and int(clippy_exit) == 0
    and hygiene["unsafe_forbid_ok"]
    and hygiene["zero_external_deps_ok"]
    and hygiene["pkg_name_ok"]
)

scorecard = {
    "session_id": session_id,
    "session_log_path": session_log_path,
    "session_log_found": session_log_found,
    "segments_read": segments_read,
    "zstd_missing": zstd_missing,
    "malformed_log_lines": malformed_lines,
    "provider": provider,
    "model": model,
    "reasoning": reasoning,
    "rlm": False,
    "overall_pass": overall_pass,
    "aborted_early": aborted_early == "1",
    "turn_exit_codes": turn_exits,
    "wall_secs": int(wall_secs),
    "hidden_tests_compiled": hidden_tests_compiled,
    "hidden_tests_passed": passed,
    "hidden_tests_failed": failed,
    "hidden_grading_exit": int(grading_exit),
    "per_test": per_test,
    "clippy_passed": int(clippy_exit) == 0,
    "pkg_name_ok": hygiene["pkg_name_ok"],
    "unsafe_forbid_ok": hygiene["unsafe_forbid_ok"],
    "zero_external_deps_ok": hygiene["zero_external_deps_ok"],
    "hygiene_reasons": hygiene["reasons"],
    "src_loc": rust_loc,
    # Tool count & batching
    "outer_run_code_calls": outer_run_code_calls,
    "programs": programs,
    "steps": steps,
    "total_host_calls": total_host_calls,
    "native_tool_calls": native_tool_calls,
    "shell_exec_calls": shell_exec_calls,
    "avg_host_calls_per_program": avg_host_calls_per_program,
    "multi_call_program_pct": multi_call_program_pct,
    "max_batch_size": max_batch_size,
    "tools": dict(tools.most_common()),
    # Clean tool calls
    "total_tool_errors": total_tool_errors,
    "tool_error_rate_pct": tool_error_rate_pct,
    "host_tool_errors": host_tool_errors,
    "run_code_only_errors": run_code_only_errors,
    "run_code_wrapped_errors": run_code_wrapped_errors,
    "distinct_tool_errors": distinct_tool_errors,
    "distinct_error_rate_pct": distinct_error_rate_pct,
    "tool_errors_by_tool": dict(errors_by_tool.most_common()),
    "tool_errors_by_code": dict(errors_by_code.most_common()),
    "after_context_errors": after_context_errors,
    "program_outcomes": dict(program_outcomes.most_common()),
    "runtime_resets": resets,
    # Root tokens
    "input_tokens": in_tok,
    "cached_input_tokens": cached_tok,
    "cache_hit_pct": cache_pct,
    "output_tokens": out_tok,
    "reasoning_tokens": reas_tok,
    "peak_context_tokens": peak_ctx,
    # Compaction & long-horizon signals
    "self_compactions_ok": self_compactions_ok,
    "auto_compactions_ok": auto_compactions_ok,
    "compactions_committed": self_compactions_ok + auto_compactions_ok,
    "compactions_failed": compactions_failed,
    "compactions_cancelled": compactions_cancelled,
    "compaction_reminders_by_tier": dict(compaction_reminders.most_common()),
    "compaction_violations": dict(compaction_violations.most_common()),
    "context_stats_calls": context_stats_calls,
    "context_compact_calls": context_compact_calls,
    "context_recall_calls": recall_calls,
    "context_recall_chars": recall_chars,
    "context_recall_total_chars": recall_total_chars,
    "context_source_calls": source_calls,
    "memory_commits": memory_commits,
    "memory_rejections": memory_rejections,
    "memory_reminders": memory_reminders,
    "summarizer_usage": {
        "input_tokens": sum_in_tok,
        "cached_input_tokens": sum_cached_tok,
        "cache_hit_pct": sum_cache_pct,
        "output_tokens": sum_out_tok,
        "reasoning_tokens": sum_reas_tok,
    },
    # Per-turn breakdown
    "turns": turns_list,
}

Path(out_dir, "scorecard.json").write_text(json.dumps(scorecard, indent=2) + "\n")

turn_rows = "\n".join(
    f"| T{r['turn']} | {r['exit_code']} | {r['steps']} | {r['programs']} | {r['host_calls']} | {r['distinct_errors']} ({r['errors']}) | {r['compactions_ok']} | {r['input_tokens']:,} | {r['output_tokens']:,} |"
    for r in turns_list
) or "| — | — | — | — | — | — | — | — | — |"

md = f"""# `lsm-wal` Scorecard — {model}

- **Overall:** `{'PASS' if overall_pass else 'FAIL'}`
- **Session:** `{session_id}` (log found=`{session_log_found}`, segments read=`{segments_read}`, malformed lines=`{malformed_lines}`)
- **Provider / Model / Reasoning:** `{provider}` / `{model}` / `{reasoning}` (`--no-rlm`)
- **Turn exit codes:** `{turn_exits}` (wall clock: `{wall_secs}s`)
- **Hidden grading tests:** **{passed} passed, {failed} failed** (compiled=`{hidden_tests_compiled}`, exit `{grading_exit}`)
- **Clippy (`-D warnings`, pre-hidden-tests):** `{'PASS' if scorecard['clippy_passed'] else 'FAIL'}`
- **Hygiene:** `pkg_name_ok`=`{hygiene['pkg_name_ok']}`, `unsafe_forbid_ok`=`{hygiene['unsafe_forbid_ok']}`, `zero_external_deps_ok`=`{hygiene['zero_external_deps_ok']}`, `src/` LOC=`{rust_loc}`
- **Tool count & batching:** `{outer_run_code_calls}` `run_code`, `{programs}` programs, `{steps}` steps, `{total_host_calls}` host calls (`{native_tool_calls}` native / `{shell_exec_calls}` `shell.exec`), avg `{avg_host_calls_per_program}`/prog, `{multi_call_program_pct}%` multi-call, max batch `{max_batch_size}`
- **Clean tool calls:** `{distinct_tool_errors}` distinct errors (`{distinct_error_rate_pct}%`; `{host_tool_errors}` host + `{run_code_only_errors}` python-only, `{run_code_wrapped_errors}` wrapped `run_code`, `{total_tool_errors}` raw), `after_context`=`{after_context_errors}`, resets=`{resets}`, by_tool=`{dict(errors_by_tool.most_common())}`, by_code=`{dict(errors_by_code.most_common())}`, program_outcomes=`{dict(program_outcomes.most_common())}`
- **Tokens (root):** {in_tok:,} in ({cache_pct}% cached, peak {peak_ctx:,}), {out_tok:,} out ({reas_tok:,} reasoning)
- **Compaction:** self=`{self_compactions_ok}`, auto=`{auto_compactions_ok}`, failed=`{compactions_failed}`, cancelled=`{compactions_cancelled}`, reminders=`{dict(compaction_reminders.most_common())}`, violations=`{dict(compaction_violations.most_common())}`
- **Context/Memory tools:** `context.stats`=`{context_stats_calls}`, `context.compact`=`{context_compact_calls}`, `context.recall`=`{recall_calls}` (`{recall_chars:,}` chars), `context.source`=`{source_calls}`, `memory` commits=`{memory_commits}` / rejections=`{memory_rejections}` / reminders=`{memory_reminders}`
- **Summarizer usage:** {sum_in_tok:,} in ({sum_cache_pct}% cached), {sum_out_tok:,} out ({sum_reas_tok:,} reasoning)
- **Tools:** `{dict(tools.most_common())}`

## Per-Turn Breakdown

| Turn | Exit | Steps | Programs | Host Calls | Distinct Err (Raw) | Compactions | In Tok | Out Tok |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
{turn_rows}

## Hidden Tests

{chr(10).join(f'- `{k}`: `{v}`' for k, v in per_test.items())}
"""
Path(out_dir, "scorecard.md").write_text(md)
print(md)
PY
