//! Deterministic matched experiment harness for finding 15 (code-mode batching).
//!
//! This test-only harness compares ordinary batching against a clearly instructed
//! one-host-call-per-program control using scripted provider responses, the real actor, store,
//! session log, and persistent Monty worker. It measures harness mechanics and reporting, not
//! model efficacy: the scripted scripts and synthetic usage values are fixtures, not evidence
//! about real models. Live trials remain opt-in and require explicit approval.

#![expect(
    clippy::expect_used,
    reason = "integration test helpers treat panics as assertion failures"
)]

#[expect(
    dead_code,
    reason = "shared Wave 0 harness exposes helpers used by later behavioral suites"
)]
mod common;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use common::{ActorHarness, HarnessEnvironment, HarnessOptions, HarnessResult};
use harutal_agent::SessionActor;
use harutal_agent::protocol::{UiEvent, UserImageAttachment};
use harutal_config::schema::{ConfigV1, DEFAULT_SYSTEM_PROMPT};
use harutal_core::content::AssistantPart;
use harutal_core::events::{
    EventEnvelope, ProgramOutcome, SessionEvent, ToolCallPayload, ToolOutcome, ToolResultPayload,
};
use harutal_core::ids::{CallId, Sha256Digest};
use harutal_core::policy::{ApprovalDecision, PermissionMode};
use harutal_core::tools::HostToolOutput;
use harutal_llm::test_support::MockResponse;
use harutal_store::projection::tool_error_content;
use serde::Serialize;
use serde_json::{Value, json};

const CONTROL_INSTRUCTION: &str = "Evaluation control instruction: call at most one host tool (`tools.*`) per Python program. If a task needs several host calls, use one `run_code` program for each host call. Do not batch host calls in one program.";
const HARNESS_NAME: &str = "code-mode-batching-deterministic-v1";
const MAX_APPROVALS_PER_TURN: usize = 8;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
enum Condition {
    OrdinaryBatching,
    OneHostCallPerProgram,
}

impl Condition {
    const fn label(self) -> &'static str {
        match self {
            Self::OrdinaryBatching => "ordinary_batching",
            Self::OneHostCallPerProgram => "one_host_call_per_program",
        }
    }

    fn system_prompt(self) -> String {
        match self {
            Self::OrdinaryBatching => DEFAULT_SYSTEM_PROMPT.to_owned(),
            Self::OneHostCallPerProgram => {
                format!("{DEFAULT_SYSTEM_PROMPT}\n\n{CONTROL_INSTRUCTION}")
            }
        }
    }

    const fn requires_single_host_call(self) -> bool {
        matches!(self, Self::OneHostCallPerProgram)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
enum Complexity {
    SingleStep,
    MultiStep,
}

type HiddenTest = fn(&Path, &str) -> Vec<String>;

#[derive(Debug, Clone, Copy)]
struct TaskFixture {
    id: &'static str,
    complexity: Complexity,
    prompt: &'static str,
    initial_files: &'static [(&'static str, &'static str)],
    hidden_test: HiddenTest,
}

#[derive(Debug, Clone, Copy)]
enum ScriptStep {
    Code(&'static str),
    FinalText(&'static str),
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
struct PriceTable {
    input_micros_per_million_tokens: u64,
    output_micros_per_million_tokens: u64,
    cached_input_micros_per_million_tokens: Option<u64>,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
struct RunSettings {
    provider: String,
    model: String,
    protocol: String,
    response_state: String,
    permission_mode: String,
    max_steps_per_turn: u32,
    output_limit_tokens: u64,
    max_retries: u32,
    worker_persistence: String,
    context_strategy: String,
    task_budget: String,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
struct RunMetrics {
    model_round_trips: u32,
    outer_run_code_calls: u32,
    programs: u32,
    nested_host_calls: u32,
    max_host_calls_per_program: u32,
    python_source_chars: u64,
    python_tokens_est: u64,
    provider_input_tokens: u64,
    provider_output_tokens: u64,
    provider_cached_input_tokens: Option<u64>,
    bytes_returned_to_model: u64,
    provider_request_bytes: u64,
    approvals_requested: u32,
    approvals_decided: u32,
    retries: u32,
    request_failures: u32,
    worker_resets: u32,
    program_failures: u32,
    program_errors_after_completed_edit: u32,
    latency_ms: u64,
    cost_micros: Option<u64>,
}

impl RunMetrics {
    fn add(&mut self, other: &Self) {
        self.model_round_trips += other.model_round_trips;
        self.outer_run_code_calls += other.outer_run_code_calls;
        self.programs += other.programs;
        self.nested_host_calls += other.nested_host_calls;
        self.max_host_calls_per_program = self
            .max_host_calls_per_program
            .max(other.max_host_calls_per_program);
        self.python_source_chars += other.python_source_chars;
        self.python_tokens_est += other.python_tokens_est;
        self.provider_input_tokens += other.provider_input_tokens;
        self.provider_output_tokens += other.provider_output_tokens;
        self.provider_cached_input_tokens = match (
            self.provider_cached_input_tokens,
            other.provider_cached_input_tokens,
        ) {
            (None, None) => None,
            (left, right) => Some(left.unwrap_or(0) + right.unwrap_or(0)),
        };
        self.bytes_returned_to_model += other.bytes_returned_to_model;
        self.provider_request_bytes += other.provider_request_bytes;
        self.approvals_requested += other.approvals_requested;
        self.approvals_decided += other.approvals_decided;
        self.retries += other.retries;
        self.request_failures += other.request_failures;
        self.worker_resets += other.worker_resets;
        self.program_failures += other.program_failures;
        self.program_errors_after_completed_edit += other.program_errors_after_completed_edit;
        self.latency_ms += other.latency_ms;
        self.cost_micros = match (self.cost_micros, other.cost_micros) {
            (Some(left), Some(right)) => Some(left + right),
            _ => None,
        };
    }
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
struct ComplianceReport {
    programs: u32,
    programs_over_one_host_call: u32,
    max_host_calls_per_program: u32,
    compliant: Option<bool>,
    violations: Vec<String>,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
struct RunReport {
    task_id: String,
    complexity: Complexity,
    condition: Condition,
    success: bool,
    hidden_failures: Vec<String>,
    turn_end_reason: Option<String>,
    prompt_sha256: String,
    sdk_sha256: String,
    control_instruction_present: bool,
    initial_tree_sha256: String,
    settings: RunSettings,
    compliance: ComplianceReport,
    metrics: RunMetrics,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
struct TaskSpec {
    id: String,
    complexity: Complexity,
    prompt: String,
    initial_tree_sha256: String,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
struct ConditionSpec {
    condition: Condition,
    extra_instruction: Option<String>,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
struct ExperimentManifest {
    harness: String,
    conditions: Vec<ConditionSpec>,
    tasks: Vec<TaskSpec>,
    fixed_settings: RunSettings,
    price_table: Option<PriceTable>,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
struct AggregateRow {
    condition: Condition,
    complexity: Complexity,
    runs: u32,
    successes: u32,
    failures: u32,
    compliance_violations: u32,
    totals: RunMetrics,
    tokens_per_success: Option<u64>,
    cost_micros_per_success: Option<u64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
enum PairKind {
    BothPass,
    BothFail,
    ControlRegression,
    ControlGain,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
struct PairedOutcome {
    task_id: String,
    complexity: Complexity,
    ordinary_success: bool,
    control_success: bool,
    outcome: PairKind,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
struct PairedCounts {
    both_pass: u32,
    both_fail: u32,
    control_regression: u32,
    control_gain: u32,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
struct ExperimentReport {
    manifest: ExperimentManifest,
    runs: Vec<RunReport>,
    aggregates: Vec<AggregateRow>,
    pairs: Vec<PairedOutcome>,
    paired_counts: PairedCounts,
}

const ONE_LINE_ORDINARY_PROGRAM: &str = r#"read = await tools.fs.read(path="src/lib.rs")
edit = await tools.fs.edit(path="src/lib.rs", old_string="    41", new_string="    42")
return {"replacements": edit["replacements"]}"#;

const SEARCH_ORDINARY_PROGRAM: &str = r#"found = await tools.fs.grep(pattern="TODO:", path="src")
lines = []
for item in found["matches"]:
    lines.append(item["path"] + ":" + str(item["line"]) + ":" + item["text"])
await tools.fs.write(path="report.txt", content="\n".join(lines) + "\n")
return len(lines)"#;

const MIGRATION_ORDINARY_READ_PROGRAM: &str = r#"found = await tools.fs.grep(pattern="LEGACY_LIMIT", path="src")
a = await tools.fs.read(path="src/a.rs")
b = await tools.fs.read(path="src/b.rs")
c = await tools.fs.read(path="src/c.rs")
return len(found["matches"])"#;

const MIGRATION_ORDINARY_EDIT_PROGRAM: &str = r#"a = await tools.fs.edit(path="src/a.rs", old_string="LEGACY_LIMIT", new_string="MAX_ITEMS", replace_all=True)
b = await tools.fs.edit(path="src/b.rs", old_string="LEGACY_LIMIT", new_string="MAX_ITEMS", replace_all=True)
c = await tools.fs.edit(path="src/c.rs", old_string="LEGACY_LIMIT", new_string="MAX_ITEMS", replace_all=True)
return [a["replacements"], b["replacements"], c["replacements"]]"#;

const REPAIR_ORDINARY_BUILD_PROGRAM: &str = r#"read = await tools.fs.read(path="src/lib.rs")
proc = await tools.shell.exec(command="sh build.sh")
return {"exit": proc["exit_code"]}"#;

const REPAIR_EDIT_THEN_ERROR_PROGRAM: &str = r#"edit = await tools.fs.edit(path="src/lib.rs", old_string="    41", new_string="    42")
x = 1 / 0
return edit["replacements"]"#;

const REPAIR_BUILD_PROGRAM: &str = r#"proc = await tools.shell.exec(command="sh build.sh")
return proc["exit_code"]"#;

const READ_LIB_PROGRAM: &str = r#"read = await tools.fs.read(path="src/lib.rs")
return read["total_lines"]"#;

const ONE_LINE_CONTROL_EDIT_PROGRAM: &str = r#"edit = await tools.fs.edit(path="src/lib.rs", old_string="    41", new_string="    42")
return edit["replacements"]"#;

const SEARCH_CONTROL_GREP_PROGRAM: &str = r#"found = await tools.fs.grep(pattern="TODO:", path="src")
return len(found["matches"])"#;

const SEARCH_CONTROL_WRITE_PROGRAM: &str = r#"lines = []
for item in found["matches"]:
    lines.append(item["path"] + ":" + str(item["line"]) + ":" + item["text"])
await tools.fs.write(path="report.txt", content="\n".join(lines) + "\n")
return len(lines)"#;

const MIGRATION_CONTROL_GREP_PROGRAM: &str = r#"found = await tools.fs.grep(pattern="LEGACY_LIMIT", path="src")
return len(found["matches"])"#;

const MIGRATION_CONTROL_READ_A: &str = r#"a = await tools.fs.read(path="src/a.rs")
return a["total_lines"]"#;

const MIGRATION_CONTROL_READ_B: &str = r#"b = await tools.fs.read(path="src/b.rs")
return b["total_lines"]"#;

const MIGRATION_CONTROL_READ_C: &str = r#"c = await tools.fs.read(path="src/c.rs")
return c["total_lines"]"#;

const MIGRATION_CONTROL_EDIT_A: &str = r#"a = await tools.fs.edit(path="src/a.rs", old_string="LEGACY_LIMIT", new_string="MAX_ITEMS", replace_all=True)
return a["replacements"]"#;

const MIGRATION_CONTROL_EDIT_B: &str = r#"b = await tools.fs.edit(path="src/b.rs", old_string="LEGACY_LIMIT", new_string="MAX_ITEMS", replace_all=True)
return b["replacements"]"#;

const MIGRATION_CONTROL_EDIT_C: &str = r#"c = await tools.fs.edit(path="src/c.rs", old_string="LEGACY_LIMIT", new_string="MAX_ITEMS", replace_all=True)
return c["replacements"]"#;

static TASKS: [TaskFixture; 4] = [
    TaskFixture {
        id: "one_line_edit",
        complexity: Complexity::SingleStep,
        prompt: "Change answer() in src/lib.rs to return 42. Do not change anything else.",
        initial_files: &[("src/lib.rs", "pub fn answer() -> i32 {\n    41\n}\n")],
        hidden_test: hidden_one_line_edit,
    },
    TaskFixture {
        id: "search_filter",
        complexity: Complexity::SingleStep,
        prompt: "Search src/ for every line containing `TODO:` and write report.txt with one line per match in the form `path:line:text`, sorted by path then line. Include no header.",
        initial_files: &[
            (
                "src/a.rs",
                "// TODO: rename alpha\npub fn alpha() -> i32 {\n    1\n}\n",
            ),
            (
                "src/b.rs",
                "pub fn beta() -> i32 {\n    2\n}\n// TODO: document beta\n",
            ),
            (
                "src/c.rs",
                "// TODO: remove gamma\npub fn gamma() -> i32 {\n    3\n}\n// TODO: cover gamma\n",
            ),
        ],
        hidden_test: hidden_search_filter,
    },
    TaskFixture {
        id: "multi_file_migration",
        complexity: Complexity::MultiStep,
        prompt: "Rename LEGACY_LIMIT to MAX_ITEMS in every file under src/, including comments and string literals. Do not change any other text.",
        initial_files: &[
            ("src/a.rs", "pub const LEGACY_LIMIT: u32 = 10;\n"),
            (
                "src/b.rs",
                "use crate::a::LEGACY_LIMIT;\n\npub fn doubled() -> u32 {\n    LEGACY_LIMIT * 2\n}\n",
            ),
            (
                "src/c.rs",
                "// LEGACY_LIMIT controls the batch size.\npub fn describe() -> &'static str {\n    \"LEGACY_LIMIT\"\n}\n",
            ),
        ],
        hidden_test: hidden_multi_file_migration,
    },
    TaskFixture {
        id: "failed_build_repair",
        complexity: Complexity::MultiStep,
        prompt: "The build script build.sh fails. Fix src/lib.rs so `sh build.sh` succeeds. Verify with sh build.sh.",
        initial_files: &[
            ("src/lib.rs", "pub fn answer() -> i32 {\n    41\n}\n"),
            (
                "build.sh",
                "#!/bin/sh\nset -e\ngrep -q '    42' src/lib.rs\n",
            ),
        ],
        hidden_test: hidden_failed_build_repair,
    },
];

fn hidden_one_line_edit(workspace: &Path, _final_text: &str) -> Vec<String> {
    let mut failures = Vec::new();
    expect_file(
        workspace,
        "src/lib.rs",
        "pub fn answer() -> i32 {\n    42\n}\n",
        &mut failures,
    );
    expect_files(workspace, &["src/lib.rs"], &mut failures);
    failures
}

fn hidden_search_filter(workspace: &Path, _final_text: &str) -> Vec<String> {
    let mut failures = Vec::new();
    expect_file(
        workspace,
        "report.txt",
        "src/a.rs:1:// TODO: rename alpha\nsrc/b.rs:4:// TODO: document beta\nsrc/c.rs:1:// TODO: remove gamma\nsrc/c.rs:5:// TODO: cover gamma\n",
        &mut failures,
    );
    expect_files(
        workspace,
        &["src/a.rs", "src/b.rs", "src/c.rs", "report.txt"],
        &mut failures,
    );
    failures
}

fn hidden_multi_file_migration(workspace: &Path, _final_text: &str) -> Vec<String> {
    let mut failures = Vec::new();
    expect_file(
        workspace,
        "src/a.rs",
        "pub const MAX_ITEMS: u32 = 10;\n",
        &mut failures,
    );
    expect_file(
        workspace,
        "src/b.rs",
        "use crate::a::MAX_ITEMS;\n\npub fn doubled() -> u32 {\n    MAX_ITEMS * 2\n}\n",
        &mut failures,
    );
    expect_file(
        workspace,
        "src/c.rs",
        "// MAX_ITEMS controls the batch size.\npub fn describe() -> &'static str {\n    \"MAX_ITEMS\"\n}\n",
        &mut failures,
    );
    expect_files(
        workspace,
        &["src/a.rs", "src/b.rs", "src/c.rs"],
        &mut failures,
    );
    failures
}

fn hidden_failed_build_repair(workspace: &Path, _final_text: &str) -> Vec<String> {
    let mut failures = Vec::new();
    expect_file(
        workspace,
        "src/lib.rs",
        "pub fn answer() -> i32 {\n    42\n}\n",
        &mut failures,
    );
    expect_file(
        workspace,
        "build.sh",
        "#!/bin/sh\nset -e\ngrep -q '    42' src/lib.rs\n",
        &mut failures,
    );
    expect_files(workspace, &["src/lib.rs", "build.sh"], &mut failures);
    match Command::new("sh")
        .arg("build.sh")
        .current_dir(workspace)
        .output()
    {
        Ok(output) if output.status.success() => {}
        Ok(output) => failures.push(format!(
            "hidden build test failed: status={:?} stdout={} stderr={}",
            output.status,
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        )),
        Err(error) => failures.push(format!("hidden build test could not run: {error}")),
    }
    failures
}

fn expect_file(workspace: &Path, relative: &str, expected: &str, failures: &mut Vec<String>) {
    match std::fs::read_to_string(workspace.join(relative)) {
        Ok(actual) if actual == expected => {}
        Ok(actual) => failures.push(format!(
            "{relative} content mismatch: expected {expected:?}, got {actual:?}"
        )),
        Err(error) => failures.push(format!("{relative} unreadable: {error}")),
    }
}

fn expect_files(workspace: &Path, expected: &[&str], failures: &mut Vec<String>) {
    let mut actual = Vec::new();
    if let Err(error) = collect_workspace_files(workspace, workspace, &mut actual) {
        failures.push(format!("workspace tree unreadable: {error}"));
        return;
    }
    actual.sort();
    let mut expected_sorted: Vec<String> = expected.iter().map(|path| (*path).to_owned()).collect();
    expected_sorted.sort();
    if actual != expected_sorted {
        failures.push(format!(
            "workspace files mismatch: expected {expected_sorted:?}, got {actual:?}"
        ));
    }
}

fn collect_workspace_files(
    workspace: &Path,
    directory: &Path,
    output: &mut Vec<String>,
) -> std::io::Result<()> {
    for entry in std::fs::read_dir(directory)? {
        let entry = entry?;
        let path = entry.path();
        if path.is_dir() {
            collect_workspace_files(workspace, &path, output)?;
        } else {
            let relative = path
                .strip_prefix(workspace)
                .unwrap_or(&path)
                .to_string_lossy()
                .replace('\\', "/");
            output.push(relative);
        }
    }
    Ok(())
}

fn script_for(task_id: &str, condition: Condition) -> Vec<ScriptStep> {
    match (task_id, condition) {
        ("one_line_edit", Condition::OrdinaryBatching) => vec![
            ScriptStep::Code(ONE_LINE_ORDINARY_PROGRAM),
            ScriptStep::FinalText("Changed answer() to return 42."),
        ],
        ("one_line_edit", Condition::OneHostCallPerProgram) => vec![
            ScriptStep::Code(READ_LIB_PROGRAM),
            ScriptStep::Code(ONE_LINE_CONTROL_EDIT_PROGRAM),
            ScriptStep::FinalText("Changed answer() to return 42."),
        ],
        ("search_filter", Condition::OrdinaryBatching) => vec![
            ScriptStep::Code(SEARCH_ORDINARY_PROGRAM),
            ScriptStep::FinalText("Wrote report.txt."),
        ],
        ("search_filter", Condition::OneHostCallPerProgram) => vec![
            ScriptStep::Code(SEARCH_CONTROL_GREP_PROGRAM),
            ScriptStep::Code(SEARCH_CONTROL_WRITE_PROGRAM),
            ScriptStep::FinalText("Wrote report.txt."),
        ],
        ("multi_file_migration", Condition::OrdinaryBatching) => vec![
            ScriptStep::Code(MIGRATION_ORDINARY_READ_PROGRAM),
            ScriptStep::Code(MIGRATION_ORDINARY_EDIT_PROGRAM),
            ScriptStep::FinalText("Renamed LEGACY_LIMIT to MAX_ITEMS."),
        ],
        ("multi_file_migration", Condition::OneHostCallPerProgram) => vec![
            ScriptStep::Code(MIGRATION_CONTROL_GREP_PROGRAM),
            ScriptStep::Code(MIGRATION_CONTROL_READ_A),
            ScriptStep::Code(MIGRATION_CONTROL_READ_B),
            ScriptStep::Code(MIGRATION_CONTROL_READ_C),
            ScriptStep::Code(MIGRATION_CONTROL_EDIT_A),
            ScriptStep::Code(MIGRATION_CONTROL_EDIT_B),
            ScriptStep::Code(MIGRATION_CONTROL_EDIT_C),
            ScriptStep::FinalText("Renamed LEGACY_LIMIT to MAX_ITEMS."),
        ],
        ("failed_build_repair", Condition::OrdinaryBatching) => vec![
            ScriptStep::Code(REPAIR_ORDINARY_BUILD_PROGRAM),
            ScriptStep::Code(REPAIR_EDIT_THEN_ERROR_PROGRAM),
            ScriptStep::Code(REPAIR_BUILD_PROGRAM),
            ScriptStep::FinalText("Fixed and verified the build."),
        ],
        ("failed_build_repair", Condition::OneHostCallPerProgram) => vec![
            ScriptStep::Code(READ_LIB_PROGRAM),
            ScriptStep::Code(REPAIR_BUILD_PROGRAM),
            ScriptStep::Code(REPAIR_EDIT_THEN_ERROR_PROGRAM),
            ScriptStep::Code(REPAIR_BUILD_PROGRAM),
            ScriptStep::FinalText("Fixed and verified the build."),
        ],
        _ => Vec::new(),
    }
}

fn sse_frame(event: &str, data: &Value) -> String {
    format!("event: {event}\ndata: {data}\n\n")
}

fn tool_call_sse(index: usize, code: &str, input_tokens: u64, output_tokens: u64) -> String {
    let arguments = serde_json::to_string(&json!({"code": code})).unwrap_or_default();
    let mut sse = String::new();
    sse.push_str(&sse_frame(
        "response.output_item.done",
        &json!({
            "type": "response.output_item.done",
            "output_index": 0,
            "item": {
                "id": format!("fc_{index}"),
                "type": "function_call",
                "call_id": format!("call_run_{index}"),
                "name": "run_code",
                "arguments": arguments,
            },
        }),
    ));
    sse.push_str(&sse_frame(
        "response.completed",
        &json!({
            "type": "response.completed",
            "response": {
                "id": format!("resp_{index}"),
                "status": "completed",
                "usage": {
                    "input_tokens": input_tokens,
                    "output_tokens": output_tokens,
                    "total_tokens": input_tokens + output_tokens,
                },
            },
        }),
    ));
    sse
}

fn final_text_sse(index: usize, text: &str, input_tokens: u64, output_tokens: u64) -> String {
    let mut sse = String::new();
    sse.push_str(&sse_frame(
        "response.output_text.delta",
        &json!({
            "type": "response.output_text.delta",
            "item_id": format!("msg_{index}"),
            "output_index": 0,
            "delta": text,
        }),
    ));
    sse.push_str(&sse_frame(
        "response.output_item.done",
        &json!({
            "type": "response.output_item.done",
            "output_index": 0,
            "item": {
                "id": format!("msg_{index}"),
                "type": "message",
                "role": "assistant",
                "status": "completed",
                "content": [{"type": "output_text", "text": text}],
            },
        }),
    ));
    sse.push_str(&sse_frame(
        "response.completed",
        &json!({
            "type": "response.completed",
            "response": {
                "id": format!("resp_{index}"),
                "status": "completed",
                "usage": {
                    "input_tokens": input_tokens,
                    "output_tokens": output_tokens,
                    "total_tokens": input_tokens + output_tokens,
                },
            },
        }),
    ));
    sse
}

fn enum_label<T: Serialize>(value: &T) -> String {
    serde_json::to_value(value)
        .ok()
        .and_then(|value| value.as_str().map(str::to_owned))
        .unwrap_or_else(|| "unknown".to_owned())
}

fn settings_snapshot(config: &ConfigV1) -> RunSettings {
    let provider = config
        .providers
        .get(&config.agent.provider)
        .expect("configured test provider exists");
    RunSettings {
        provider: config.agent.provider.as_ref().to_owned(),
        model: config
            .agent
            .model
            .as_ref()
            .map(|model| model.as_ref().to_owned())
            .unwrap_or_default(),
        protocol: enum_label(&provider.api),
        response_state: enum_label(&provider.response_state),
        permission_mode: enum_label(&config.permissions.mode),
        max_steps_per_turn: config.agent.max_steps_per_turn.get(),
        output_limit_tokens: config.agent.output_limit_tokens.get(),
        max_retries: provider.max_retries,
        worker_persistence: "persistent per session until runtime/reset".to_owned(),
        context_strategy: "default block-aware SelfCompact thresholds and rubric".to_owned(),
        task_budget: format!(
            "max_steps_per_turn={}; output_limit_tokens={}; max_retries={}",
            config.agent.max_steps_per_turn.get(),
            config.agent.output_limit_tokens.get(),
            provider.max_retries
        ),
    }
}

fn write_initial_files(workspace: &Path, files: &[(&str, &str)]) -> HarnessResult<()> {
    for (relative, content) in files {
        let path = workspace.join(relative);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(path, content)?;
    }
    Ok(())
}

fn tree_digest(files: &[(&str, &str)]) -> String {
    let mut sorted: Vec<(&str, &str)> = files.to_vec();
    sorted.sort_by_key(|(path, _)| *path);
    let mut buffer = String::new();
    for (path, content) in sorted {
        buffer.push_str(path);
        buffer.push('\0');
        buffer.push_str(content);
        buffer.push('\0');
    }
    Sha256Digest::from_bytes(buffer.as_bytes()).to_hex()
}

async fn run_turn(harness: &ActorHarness<SessionActor>, prompt: &str) -> HarnessResult<Duration> {
    let started = Instant::now();
    let mut approvals = 0usize;
    let mut events = harness
        .send_message(prompt.to_owned(), Vec::<UserImageAttachment>::new())
        .await?;
    loop {
        let approval_id = events.iter().find_map(|event| match event {
            UiEvent::EventAppended(harutal_core::events::EventEnvelope {
                event: SessionEvent::ApprovalRequested { approval_id, .. },
                ..
            }) => Some(*approval_id),
            _ => None,
        });
        let Some(approval_id) = approval_id else {
            break;
        };
        approvals += 1;
        if approvals > MAX_APPROVALS_PER_TURN {
            return Err(std::io::Error::other("scripted turn exceeded the approval cap").into());
        }
        events = harness
            .decide_approval(approval_id, ApprovalDecision::Once)
            .await?;
    }
    Ok(started.elapsed())
}

fn final_assistant_text(events: &[EventEnvelope]) -> String {
    let mut text = String::new();
    for envelope in events {
        if let SessionEvent::AssistantMessage { content, .. } = &envelope.event {
            let joined = content
                .iter()
                .filter_map(|part| match part {
                    AssistantPart::Text { text } => Some(text.as_str()),
                    AssistantPart::Reasoning { .. } => None,
                })
                .collect::<Vec<_>>()
                .join("");
            if !joined.is_empty() {
                text = joined;
            }
        }
    }
    text
}

fn turn_end_reason(events: &[EventEnvelope]) -> Option<String> {
    events
        .iter()
        .rev()
        .find_map(|envelope| match &envelope.event {
            SessionEvent::TurnEnd { reason, .. } => Some(enum_label(reason)),
            _ => None,
        })
}

fn first_system_message_text(events: &[EventEnvelope]) -> Option<String> {
    events.iter().find_map(|envelope| match &envelope.event {
        SessionEvent::SystemMessage { text, .. } => Some(text.clone()),
        _ => None,
    })
}

fn first_prompt_sha256(events: &[EventEnvelope]) -> String {
    events
        .iter()
        .find_map(|envelope| match &envelope.event {
            SessionEvent::SystemMessage { sha256, .. } => Some(sha256.to_hex()),
            _ => None,
        })
        .unwrap_or_default()
}

fn first_sdk_sha256(events: &[EventEnvelope]) -> String {
    events
        .iter()
        .find_map(|envelope| match &envelope.event {
            SessionEvent::RequestHeader { origin, .. } => Some(origin.sdk_sha256.to_hex()),
            _ => None,
        })
        .unwrap_or_default()
}

fn compute_cost(metrics: &RunMetrics, prices: &PriceTable) -> u64 {
    let cached = metrics
        .provider_cached_input_tokens
        .unwrap_or(0)
        .min(metrics.provider_input_tokens);
    let uncached = metrics.provider_input_tokens - cached;
    let cached_rate = prices
        .cached_input_micros_per_million_tokens
        .unwrap_or(prices.input_micros_per_million_tokens);
    let mut micros: u128 =
        u128::from(uncached) * u128::from(prices.input_micros_per_million_tokens);
    micros += u128::from(cached) * u128::from(cached_rate);
    micros += u128::from(metrics.provider_output_tokens)
        * u128::from(prices.output_micros_per_million_tokens);
    u64::try_from(micros / 1_000_000).unwrap_or(u64::MAX)
}

fn analyze_events(
    events: &[EventEnvelope],
    provider_request_bytes: u64,
    latency: Duration,
    prices: Option<&PriceTable>,
    condition: Condition,
) -> (RunMetrics, ComplianceReport) {
    let mut model_round_trips = 0u32;
    let mut outer_run_code_calls = 0u32;
    let mut programs = 0u32;
    let mut nested_host_calls = 0u32;
    let mut python_source_chars = 0u64;
    let mut python_tokens_est = 0u64;
    let mut provider_input_tokens = 0u64;
    let mut provider_output_tokens = 0u64;
    let mut provider_cached_input_tokens: Option<u64> = None;
    let mut bytes_returned_to_model = 0u64;
    let mut approvals_requested = 0u32;
    let mut approvals_decided = 0u32;
    let mut retries = 0u32;
    let mut request_failures = 0u32;
    let mut worker_resets = 0u32;
    let mut program_failures = 0u32;
    let mut program_errors_after_completed_edit = 0u32;
    let mut host_calls_by_program: BTreeMap<CallId, u32> = BTreeMap::new();
    let mut program_order: Vec<CallId> = Vec::new();
    let mut edit_completed_in_program = false;

    for envelope in events {
        match &envelope.event {
            SessionEvent::RequestHeader { .. } => model_round_trips += 1,
            SessionEvent::RequestFailed { .. } => request_failures += 1,
            SessionEvent::RequestRetry { .. } => retries += 1,
            SessionEvent::Usage {
                input_tokens,
                output_tokens,
                cached_input_tokens,
                ..
            } => {
                provider_input_tokens += input_tokens;
                provider_output_tokens += output_tokens;
                if let Some(cached) = cached_input_tokens {
                    provider_cached_input_tokens =
                        Some(provider_cached_input_tokens.unwrap_or(0) + cached);
                }
            }
            SessionEvent::ToolCall {
                payload: ToolCallPayload::RunCode(_),
                ..
            } => outer_run_code_calls += 1,
            SessionEvent::ToolCall {
                payload: ToolCallPayload::HostTool { parent_call_id, .. },
                ..
            } => {
                nested_host_calls += 1;
                *host_calls_by_program
                    .entry(parent_call_id.clone())
                    .or_default() += 1;
            }
            SessionEvent::ProgramStart { call_id, code, .. } => {
                programs += 1;
                program_order.push(call_id.clone());
                let chars = u64::try_from(code.chars().count()).unwrap_or(u64::MAX);
                python_source_chars += chars;
                python_tokens_est += chars.div_ceil(4);
                edit_completed_in_program = false;
            }
            SessionEvent::ToolResult { outcome, .. } => match outcome {
                ToolOutcome::Ok(ToolResultPayload::RunCode { text }) => {
                    bytes_returned_to_model += u64::try_from(text.len()).unwrap_or(u64::MAX);
                }
                ToolOutcome::Err(error) => {
                    bytes_returned_to_model +=
                        u64::try_from(tool_error_content(error).len()).unwrap_or(u64::MAX);
                }
                ToolOutcome::Ok(ToolResultPayload::HostTool(output)) => {
                    if matches!(output, HostToolOutput::FsEdit(_)) {
                        edit_completed_in_program = true;
                    }
                }
            },
            SessionEvent::ProgramEnd { outcome, .. } => {
                if !matches!(outcome, ProgramOutcome::Ok { .. }) {
                    program_failures += 1;
                    if matches!(outcome, ProgramOutcome::Error { .. }) && edit_completed_in_program
                    {
                        program_errors_after_completed_edit += 1;
                    }
                }
                edit_completed_in_program = false;
            }
            SessionEvent::RuntimeReset { .. } => worker_resets += 1,
            SessionEvent::ApprovalRequested { .. } => approvals_requested += 1,
            SessionEvent::ApprovalDecided { .. } => approvals_decided += 1,
            _ => {}
        }
    }

    let mut max_host_calls_per_program = 0u32;
    let mut programs_over_one_host_call = 0u32;
    let mut violations = Vec::new();
    for call_id in &program_order {
        let calls = host_calls_by_program.get(call_id).copied().unwrap_or(0);
        max_host_calls_per_program = max_host_calls_per_program.max(calls);
        if calls > 1 {
            programs_over_one_host_call += 1;
            if condition.requires_single_host_call() {
                violations.push(format!(
                    "program {} made {calls} nested host calls",
                    call_id.as_ref()
                ));
            }
        }
    }
    let compliant = condition
        .requires_single_host_call()
        .then_some(violations.is_empty());

    let mut metrics = RunMetrics {
        model_round_trips,
        outer_run_code_calls,
        programs,
        nested_host_calls,
        max_host_calls_per_program,
        python_source_chars,
        python_tokens_est,
        provider_input_tokens,
        provider_output_tokens,
        provider_cached_input_tokens,
        bytes_returned_to_model,
        provider_request_bytes,
        approvals_requested,
        approvals_decided,
        retries,
        request_failures,
        worker_resets,
        program_failures,
        program_errors_after_completed_edit,
        latency_ms: u64::try_from(latency.as_millis()).unwrap_or(u64::MAX),
        cost_micros: None,
    };
    if let Some(prices) = prices {
        metrics.cost_micros = Some(compute_cost(&metrics, prices));
    }
    let compliance = ComplianceReport {
        programs,
        programs_over_one_host_call,
        max_host_calls_per_program,
        compliant,
        violations,
    };
    (metrics, compliance)
}

async fn run_scripted(
    task: &TaskFixture,
    condition: Condition,
    script: &[ScriptStep],
    prices: Option<&PriceTable>,
) -> HarnessResult<RunReport> {
    let options = HarnessOptions {
        max_retries: 0,
        ..HarnessOptions::default()
    };
    let mut environment = HarnessEnvironment::new(options).await?;
    environment.config.agent.system_prompt = condition.system_prompt();
    environment.config.permissions.mode = PermissionMode::WorkspaceWrite;
    write_initial_files(&environment.workspace, task.initial_files)?;
    let settings = settings_snapshot(&environment.config);
    let initial_tree_sha256 = tree_digest(task.initial_files);
    for (index, step) in script.iter().enumerate() {
        let step_index = u64::try_from(index).unwrap_or(u64::MAX);
        let input_tokens = 1_000 + 100 * step_index;
        let output_tokens = 40 + 10 * step_index;
        let sse = match step {
            ScriptStep::Code(code) => tool_call_sse(index, code, input_tokens, output_tokens),
            ScriptStep::FinalText(text) => final_text_sse(index, text, input_tokens, output_tokens),
        };
        environment
            .server()
            .push("/v1/responses", MockResponse::sse(&sse));
    }
    let actor = SessionActor::new(environment.actor_config())?;
    let harness = environment.into_actor_harness(actor);
    let latency = run_turn(&harness, task.prompt).await?;
    let events = harness.events()?;
    let provider_request_bytes = harness
        .captured_requests()
        .iter()
        .map(|request| u64::try_from(request.body.len()).unwrap_or(u64::MAX))
        .sum();
    let final_text = final_assistant_text(&events);
    let hidden_failures = (task.hidden_test)(&harness.environment().workspace, &final_text);
    let (metrics, compliance) =
        analyze_events(&events, provider_request_bytes, latency, prices, condition);
    let turn_end_reason = turn_end_reason(&events);
    let prompt_sha256 = first_prompt_sha256(&events);
    let sdk_sha256 = first_sdk_sha256(&events);
    let control_instruction_present =
        first_system_message_text(&events).is_some_and(|text| text.contains(CONTROL_INSTRUCTION));
    harness.close().await?;
    let hidden_tests_passed = hidden_failures.is_empty();
    let turn_complete = turn_end_reason.as_deref() == Some("complete");
    Ok(RunReport {
        task_id: task.id.to_owned(),
        complexity: task.complexity,
        condition,
        success: hidden_tests_passed && turn_complete,
        hidden_failures,
        turn_end_reason,
        prompt_sha256,
        sdk_sha256,
        control_instruction_present,
        initial_tree_sha256,
        settings,
        compliance,
        metrics,
    })
}

fn aggregate_runs(runs: &[RunReport]) -> Vec<AggregateRow> {
    let mut rows = Vec::new();
    for condition in [
        Condition::OrdinaryBatching,
        Condition::OneHostCallPerProgram,
    ] {
        for complexity in [Complexity::SingleStep, Complexity::MultiStep] {
            let selected: Vec<&RunReport> = runs
                .iter()
                .filter(|run| run.condition == condition && run.complexity == complexity)
                .collect();
            let Some(first) = selected.first() else {
                continue;
            };
            let mut totals = first.metrics.clone();
            for run in &selected[1..] {
                totals.add(&run.metrics);
            }
            let successes = u32::try_from(selected.iter().filter(|run| run.success).count())
                .unwrap_or(u32::MAX);
            let total_runs = u32::try_from(selected.len()).unwrap_or(u32::MAX);
            let compliance_violations = selected
                .iter()
                .map(|run| u32::try_from(run.compliance.violations.len()).unwrap_or(u32::MAX))
                .sum::<u32>();
            let tokens_per_success = (successes > 0).then(|| {
                (totals.provider_input_tokens + totals.provider_output_tokens)
                    / u64::from(successes)
            });
            let cost_micros_per_success = if successes > 0 {
                totals.cost_micros.map(|cost| cost / u64::from(successes))
            } else {
                None
            };
            rows.push(AggregateRow {
                condition,
                complexity,
                runs: total_runs,
                successes,
                failures: total_runs.saturating_sub(successes),
                compliance_violations,
                totals,
                tokens_per_success,
                cost_micros_per_success,
            });
        }
    }
    rows
}

fn paired_outcomes(runs: &[RunReport]) -> Vec<PairedOutcome> {
    let mut pairs = Vec::new();
    for task in &TASKS {
        let ordinary = runs
            .iter()
            .find(|run| run.task_id == task.id && run.condition == Condition::OrdinaryBatching);
        let control = runs.iter().find(|run| {
            run.task_id == task.id && run.condition == Condition::OneHostCallPerProgram
        });
        let (Some(ordinary), Some(control)) = (ordinary, control) else {
            continue;
        };
        let outcome = match (ordinary.success, control.success) {
            (true, true) => PairKind::BothPass,
            (true, false) => PairKind::ControlRegression,
            (false, true) => PairKind::ControlGain,
            (false, false) => PairKind::BothFail,
        };
        pairs.push(PairedOutcome {
            task_id: task.id.to_owned(),
            complexity: task.complexity,
            ordinary_success: ordinary.success,
            control_success: control.success,
            outcome,
        });
    }
    pairs
}

fn paired_counts(pairs: &[PairedOutcome]) -> PairedCounts {
    let mut counts = PairedCounts {
        both_pass: 0,
        both_fail: 0,
        control_regression: 0,
        control_gain: 0,
    };
    for pair in pairs {
        match pair.outcome {
            PairKind::BothPass => counts.both_pass += 1,
            PairKind::BothFail => counts.both_fail += 1,
            PairKind::ControlRegression => counts.control_regression += 1,
            PairKind::ControlGain => counts.control_gain += 1,
        }
    }
    counts
}

fn build_report(runs: Vec<RunReport>, prices: Option<PriceTable>) -> ExperimentReport {
    let fixed_settings = runs
        .first()
        .map(|run| run.settings.clone())
        .unwrap_or_else(|| settings_snapshot(&ConfigV1::default()));
    let manifest = ExperimentManifest {
        harness: HARNESS_NAME.to_owned(),
        conditions: vec![
            ConditionSpec {
                condition: Condition::OrdinaryBatching,
                extra_instruction: None,
            },
            ConditionSpec {
                condition: Condition::OneHostCallPerProgram,
                extra_instruction: Some(CONTROL_INSTRUCTION.to_owned()),
            },
        ],
        tasks: TASKS
            .iter()
            .map(|task| TaskSpec {
                id: task.id.to_owned(),
                complexity: task.complexity,
                prompt: task.prompt.to_owned(),
                initial_tree_sha256: tree_digest(task.initial_files),
            })
            .collect(),
        fixed_settings,
        price_table: prices,
    };
    let aggregates = aggregate_runs(&runs);
    let pairs = paired_outcomes(&runs);
    let counts = paired_counts(&pairs);
    ExperimentReport {
        manifest,
        runs,
        aggregates,
        pairs,
        paired_counts: counts,
    }
}

fn find_run<'a>(runs: &'a [RunReport], task_id: &str, condition: Condition) -> &'a RunReport {
    runs.iter()
        .find(|run| run.task_id == task_id && run.condition == condition)
        .expect("paired run exists")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn deterministic_harness_reports_matched_batching_metrics() -> HarnessResult<()> {
    let prices = PriceTable {
        input_micros_per_million_tokens: 1_000_000,
        output_micros_per_million_tokens: 4_000_000,
        cached_input_micros_per_million_tokens: Some(250_000),
    };
    let mut runs = Vec::new();
    for task in &TASKS {
        for condition in [
            Condition::OrdinaryBatching,
            Condition::OneHostCallPerProgram,
        ] {
            let script = script_for(task.id, condition);
            assert!(
                !script.is_empty(),
                "task {} condition {} has a script",
                task.id,
                condition.label()
            );
            let run = run_scripted(task, condition, &script, Some(&prices)).await?;
            runs.push(run);
        }
    }
    assert_eq!(runs.len(), 8, "four tasks across two conditions");
    for run in &runs {
        assert!(
            run.success,
            "deterministic fixture run {} {} succeeds: {:?}",
            run.task_id,
            run.condition.label(),
            run.hidden_failures
        );
        assert!(
            run.hidden_failures.is_empty(),
            "hidden tests pass for {} {}",
            run.task_id,
            run.condition.label()
        );
        assert_eq!(
            run.turn_end_reason.as_deref(),
            Some("complete"),
            "turn completes for {} {}",
            run.task_id,
            run.condition.label()
        );
        assert!(
            run.metrics.python_source_chars > 0,
            "program source is measured for {} {}",
            run.task_id,
            run.condition.label()
        );
        assert!(
            run.metrics.python_tokens_est > 0,
            "python token estimate is positive for {} {}",
            run.task_id,
            run.condition.label()
        );
        assert!(
            run.metrics.bytes_returned_to_model > 0,
            "outer result bytes are measured for {} {}",
            run.task_id,
            run.condition.label()
        );
        assert!(
            run.metrics.provider_request_bytes > 0,
            "provider request bytes are measured for {} {}",
            run.task_id,
            run.condition.label()
        );
        assert!(
            run.metrics.provider_input_tokens > 0 && run.metrics.provider_output_tokens > 0,
            "usage is recorded for {} {}",
            run.task_id,
            run.condition.label()
        );
        assert_eq!(
            run.metrics.worker_resets,
            0,
            "deterministic scripts do not reset the worker for {} {}",
            run.task_id,
            run.condition.label()
        );
        assert_eq!(
            run.metrics.retries,
            0,
            "deterministic scripts do not retry for {} {}",
            run.task_id,
            run.condition.label()
        );
        assert!(
            run.metrics.cost_micros.is_some(),
            "priced runs report cost for {} {}",
            run.task_id,
            run.condition.label()
        );
    }

    for task in &TASKS {
        let ordinary = find_run(&runs, task.id, Condition::OrdinaryBatching);
        let control = find_run(&runs, task.id, Condition::OneHostCallPerProgram);
        assert_eq!(
            ordinary.initial_tree_sha256, control.initial_tree_sha256,
            "initial checkout matches for {}",
            task.id
        );
        assert_eq!(
            ordinary.settings, control.settings,
            "fixed settings match for {}",
            task.id
        );
        assert_eq!(
            ordinary.sdk_sha256, control.sdk_sha256,
            "generated SDK digest matches for {}",
            task.id
        );
        assert!(
            !ordinary.control_instruction_present,
            "ordinary prompt omits the control instruction for {}",
            task.id
        );
        assert!(
            control.control_instruction_present,
            "control prompt contains the control instruction for {}",
            task.id
        );
        assert_eq!(
            ordinary.compliance.compliant, None,
            "ordinary arm has no single-host-call compliance requirement for {}",
            task.id
        );
        assert_eq!(
            control.compliance.compliant,
            Some(true),
            "control arm complies with one host call per program for {}",
            task.id
        );
        assert_eq!(
            control.compliance.programs_over_one_host_call, 0,
            "control arm never batches host calls for {}",
            task.id
        );
        assert!(
            control.metrics.model_round_trips > ordinary.metrics.model_round_trips,
            "control arm uses more model round trips for {} (ordinary={}, control={})",
            task.id,
            ordinary.metrics.model_round_trips,
            control.metrics.model_round_trips
        );
        assert_eq!(
            ordinary.metrics.nested_host_calls, control.metrics.nested_host_calls,
            "both arms perform the same nested host work for {}",
            task.id
        );
        assert_eq!(
            ordinary.metrics.approvals_requested, control.metrics.approvals_requested,
            "both arms request the same approvals for {}",
            task.id
        );
        assert_eq!(
            ordinary.metrics.program_errors_after_completed_edit,
            control.metrics.program_errors_after_completed_edit,
            "both arms record post-edit program errors identically for {}",
            task.id
        );
        if task.id == "failed_build_repair" {
            assert_eq!(
                ordinary.metrics.program_failures, 1,
                "ordinary repair fixture includes one failed program"
            );
            assert_eq!(
                control.metrics.program_failures, 1,
                "control repair fixture includes one failed program"
            );
            assert_eq!(
                ordinary.metrics.program_errors_after_completed_edit, 1,
                "ordinary repair fixture fails after a completed edit"
            );
            assert_eq!(
                control.metrics.program_errors_after_completed_edit, 1,
                "control repair fixture fails after a completed edit"
            );
            assert_eq!(
                ordinary.metrics.approvals_requested, 2,
                "ordinary repair fixture requests two shell approvals"
            );
            assert_eq!(
                control.metrics.approvals_requested, 2,
                "control repair fixture requests two shell approvals"
            );
        } else {
            assert_eq!(
                ordinary.metrics.approvals_requested, 0,
                "ordinary fixture {} needs no approval",
                task.id
            );
            assert_eq!(
                control.metrics.approvals_requested, 0,
                "control fixture {} needs no approval",
                task.id
            );
            assert_eq!(
                ordinary.metrics.program_errors_after_completed_edit, 0,
                "ordinary fixture {} has no post-edit error",
                task.id
            );
            assert_eq!(
                control.metrics.program_errors_after_completed_edit, 0,
                "control fixture {} has no post-edit error",
                task.id
            );
        }
    }

    let ordinary_one_line = find_run(&runs, "one_line_edit", Condition::OrdinaryBatching);
    assert!(
        ordinary_one_line.compliance.programs_over_one_host_call > 0,
        "ordinary batching fixture batches at least one program"
    );
    assert!(
        ordinary_one_line.metrics.max_host_calls_per_program > 1,
        "ordinary batching fixture reaches multiple host calls in one program"
    );

    let report = build_report(runs, Some(prices.clone()));
    assert_eq!(report.manifest.tasks.len(), 4, "manifest lists four tasks");
    assert_eq!(
        report.manifest.conditions.len(),
        2,
        "manifest lists both conditions"
    );
    assert_eq!(
        report.manifest.fixed_settings, report.runs[0].settings,
        "manifest records the fixed settings"
    );
    assert_eq!(
        report.pairs.len(),
        4,
        "every task has a paired ordinary/control outcome"
    );
    for pair in &report.pairs {
        assert_eq!(
            pair.outcome,
            PairKind::BothPass,
            "deterministic fixture pair {} passes in both arms",
            pair.task_id
        );
    }
    assert_eq!(
        report.paired_counts,
        PairedCounts {
            both_pass: 4,
            both_fail: 0,
            control_regression: 0,
            control_gain: 0,
        },
        "paired counts summarize all four tasks"
    );
    assert_eq!(
        report.aggregates.len(),
        4,
        "aggregates split by condition and complexity"
    );
    for aggregate in &report.aggregates {
        assert_eq!(aggregate.runs, 2, "two tasks per condition/complexity cell");
        assert_eq!(aggregate.successes, 2, "both fixture runs succeed");
        assert_eq!(aggregate.failures, 0, "no fixture failures");
        assert_eq!(
            aggregate.compliance_violations, 0,
            "no compliance violations in compliant fixtures"
        );
        assert!(
            aggregate.tokens_per_success.is_some(),
            "tokens per successful patch are reported"
        );
        assert!(
            aggregate.cost_micros_per_success.is_some(),
            "cost per successful patch is reported"
        );
    }
    let json = serde_json::to_string(&report)?;
    assert!(
        json.contains("model_round_trips") && json.contains("cost_micros_per_success"),
        "serialized report includes the metric fields"
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn harness_reports_hidden_failures_and_control_violations() -> HarnessResult<()> {
    let task = &TASKS[0];
    let failing_script = vec![ScriptStep::FinalText("Done.")];
    let failed = run_scripted(task, Condition::OrdinaryBatching, &failing_script, None).await?;
    assert!(
        !failed.success,
        "a missing edit fails the hidden test instead of being excluded"
    );
    assert!(
        !failed.hidden_failures.is_empty(),
        "hidden failure details are reported"
    );
    assert_eq!(
        failed.turn_end_reason.as_deref(),
        Some("complete"),
        "the turn still completes even though the hidden test fails"
    );
    let failed_aggregates = aggregate_runs(std::slice::from_ref(&failed));
    assert_eq!(failed_aggregates.len(), 1, "one aggregate cell for one run");
    assert_eq!(failed_aggregates[0].runs, 1, "the failed run is counted");
    assert_eq!(failed_aggregates[0].successes, 0, "no success is counted");
    assert_eq!(failed_aggregates[0].failures, 1, "the failure is counted");
    assert_eq!(
        failed_aggregates[0].tokens_per_success, None,
        "no per-success token rate without a success"
    );
    assert_eq!(
        failed_aggregates[0].cost_micros_per_success, None,
        "no per-success cost without a success"
    );

    let violating_script = vec![
        ScriptStep::Code(ONE_LINE_ORDINARY_PROGRAM),
        ScriptStep::FinalText("Changed answer() to return 42."),
    ];
    let violated = run_scripted(
        task,
        Condition::OneHostCallPerProgram,
        &violating_script,
        None,
    )
    .await?;
    assert!(
        violated.success,
        "the task still succeeds even though the control instruction is violated"
    );
    assert_eq!(
        violated.compliance.compliant,
        Some(false),
        "the control violation is reported as non-compliant"
    );
    assert_eq!(
        violated.compliance.programs_over_one_host_call, 1,
        "one program exceeded one host call"
    );
    assert_eq!(
        violated.compliance.max_host_calls_per_program, 2,
        "the violating program made two host calls"
    );
    assert_eq!(
        violated.compliance.violations.len(),
        1,
        "the violation names the offending program"
    );
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// Opt-in live trial (explicit approval and budget required)
// ---------------------------------------------------------------------------------------------

use std::num::{NonZeroU32, NonZeroU64};
use std::sync::{Arc, Mutex};

use harutal_agent::{
    SessionActorConfig, SessionEventSink, SessionResetSink,
    tools::pipeline::{EventSink, ProgramClockPause},
};
use harutal_config::credentials::CredentialStore;
use harutal_config::schema::ResponseState;
use harutal_config::store::ConfigStore;
use harutal_config::xdg::XdgRoots;
use harutal_core::SecretString;
use harutal_core::ids::{ModelId, ProviderId, SessionId};
use harutal_core::llm::{ModelCapabilities, ProviderError, ProviderErrorKind};
use harutal_core::traits::{CancelToken, CodeRuntime, LlmClient};
use harutal_llm::{HttpLlmClient, ProviderResolver};
use harutal_runtime::{MontyRuntime, MontyRuntimeConfig};
use harutal_store::fs::SessionDir;
use harutal_store::jsonl::JsonlLog;

const LIVE_HARNESS_NAME: &str = "code-mode-batching-live-v1";
const LIVE_MAX_APPROVALS_PER_TURN: usize = 32;

/// Fixed settings for one live trial, recorded in the report and never varying by arm.
#[derive(Debug, Clone, Serialize)]
struct LiveSettings {
    config_path: String,
    baseline_commit: String,
    provider: String,
    model: String,
    base_url: String,
    protocol: String,
    response_state: String,
    reasoning: Option<String>,
    permission_mode: String,
    max_steps_per_turn: u32,
    output_limit_tokens: u64,
    max_retries: u32,
    request_timeout_ms: u64,
    runs_per_cell: u32,
    approval_policy: String,
    credential_reference: String,
    worker_binary: String,
}

/// One live trial report.
#[derive(Debug, Clone, Serialize)]
struct LiveReport {
    harness: String,
    settings: LiveSettings,
    tasks: Vec<TaskSpec>,
    conditions: Vec<ConditionSpec>,
    price_table: Option<PriceTable>,
    runs: Vec<RunReport>,
    aggregates: Vec<AggregateRow>,
    pairs: Vec<PairedOutcome>,
    paired_counts: PairedCounts,
}

struct LiveProviderResolver {
    config: ConfigV1,
    credentials: CredentialStore,
    capabilities: ModelCapabilities,
    max_retries: u32,
    timeout: Duration,
}

impl ProviderResolver for LiveProviderResolver {
    fn credential(&self, provider: &ProviderId) -> Result<SecretString, ProviderError> {
        let provider_config = self.config.providers.get(provider).ok_or_else(|| {
            ProviderError::new(
                ProviderErrorKind::Auth,
                format!("provider `{}` is not configured", provider.as_ref()),
            )
        })?;
        self.credentials
            .resolve_with_source(&provider_config.credential)
            .map(|resolved| resolved.into_secret())
            .map_err(|error| {
                ProviderError::new(
                    ProviderErrorKind::Auth,
                    format!("credential unavailable: {error}"),
                )
            })
    }

    fn capabilities(&self, _provider: &ProviderId, _model: &ModelId) -> ModelCapabilities {
        self.capabilities.clone()
    }

    fn max_retries(&self, _provider: &ProviderId) -> u32 {
        self.max_retries
    }

    fn timeout(&self, _provider: &ProviderId) -> Duration {
        self.timeout
    }
}

struct LiveEnvironment {
    _temp: tempfile::TempDir,
    xdg: XdgRoots,
    workspace: PathBuf,
    session_id: SessionId,
    session_dir: SessionDir,
    config: ConfigV1,
    worker_binary: PathBuf,
    resolver: Arc<LiveProviderResolver>,
    llm: Arc<HttpLlmClient>,
    runtime: Arc<MontyRuntime>,
    sink: Arc<SessionEventSink>,
    cancel: Arc<Mutex<CancelToken>>,
    reset_sink: Arc<SessionResetSink>,
}

impl LiveEnvironment {
    async fn new(
        base_config: &ConfigV1,
        condition: Condition,
        live: &LiveSettings,
        run_seed: u64,
    ) -> HarnessResult<Self> {
        let temp = tempfile::tempdir()?;
        let workspace = temp.path().join("workspace");
        std::fs::create_dir(&workspace)?;
        let xdg = XdgRoots::for_home(temp.path())?;
        let unix_secs = 1_790_000_000 + run_seed;
        let session_id = SessionId::new_v7(uuid::Timestamp::from_unix(
            uuid::NoContext,
            unix_secs,
            u32::try_from(run_seed % 1_000_000).unwrap_or(0),
        ));
        let session_dir = SessionDir::for_session(&xdg.sessions_dir(), &session_id);
        session_dir.ensure_layout()?;

        let mut config = base_config.clone();
        config.agent.system_prompt = condition.system_prompt();
        config.permissions.mode = PermissionMode::WorkspaceWrite;
        config.agent.max_steps_per_turn =
            NonZeroU32::new(live.max_steps_per_turn).unwrap_or(NonZeroU32::MIN);
        config.agent.output_limit_tokens =
            NonZeroU64::new(live.output_limit_tokens).unwrap_or(NonZeroU64::MIN);
        let response_state = if live.response_state == "stateful" {
            ResponseState::Stateful
        } else {
            ResponseState::Stateless
        };
        let provider_id = config.agent.provider.clone();
        let provider = config.providers.get_mut(&provider_id).ok_or_else(|| {
            std::io::Error::other(format!(
                "provider `{}` is not configured",
                provider_id.as_ref()
            ))
        })?;
        provider.response_state = response_state;
        provider.max_retries = live.max_retries;
        provider.timeout_ms = live.request_timeout_ms;
        config.validate()?;

        let capabilities = config
            .resolve_agent_capabilities(None)
            .unwrap_or_else(|_| ModelCapabilities::conservative_fallback());
        let credentials = CredentialStore::with_os_keychain(xdg.credentials_file());
        let resolver = Arc::new(LiveProviderResolver {
            config: config.clone(),
            credentials,
            capabilities,
            max_retries: live.max_retries,
            timeout: Duration::from_millis(live.request_timeout_ms),
        });
        let resolver_for_client: Arc<dyn ProviderResolver> =
            Arc::<LiveProviderResolver>::clone(&resolver);
        let llm = Arc::new(HttpLlmClient::new(resolver_for_client, xdg.cache_dir()));

        let worker_binary = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../target/debug/harutal-monty-worker");
        if !worker_binary.is_file() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                format!(
                    "owned worker missing at {}; build harutal-runtime first",
                    worker_binary.display()
                ),
            )
            .into());
        }
        let mut tools = harutal_agent::tools::fs::descriptors();
        tools.push(harutal_agent::tools::shell::shell_descriptor());
        tools.extend(harutal_agent::tools::context_read::descriptors());
        let cancel = Arc::new(Mutex::new(CancelToken::new()));
        let sink = Arc::new(SessionEventSink::new(JsonlLog::for_session(&session_dir)));
        let reset_sink = Arc::new(SessionResetSink::new(
            session_id,
            Arc::<SessionEventSink>::clone(&sink),
        ));
        let runtime = Arc::new(
            MontyRuntime::new(
                MontyRuntimeConfig::new(worker_binary.clone())
                    .with_tools(tools)
                    .with_reset_sink(Arc::<SessionResetSink>::clone(&reset_sink)),
            )
            .await?,
        );
        Ok(Self {
            _temp: temp,
            xdg,
            workspace,
            session_id,
            session_dir,
            config,
            worker_binary,
            resolver,
            llm,
            runtime,
            sink,
            cancel,
            reset_sink,
        })
    }

    fn actor_config(&self) -> SessionActorConfig {
        let resolver: Arc<dyn ProviderResolver> =
            Arc::<LiveProviderResolver>::clone(&self.resolver);
        let llm: Arc<dyn LlmClient> = Arc::<HttpLlmClient>::clone(&self.llm);
        let runtime: Arc<dyn CodeRuntime> = Arc::<MontyRuntime>::clone(&self.runtime);
        let clock: Arc<dyn ProgramClockPause> = Arc::<MontyRuntime>::clone(&self.runtime);
        let sink: Arc<dyn EventSink> = Arc::<SessionEventSink>::clone(&self.sink);
        SessionActorConfig {
            session_id: self.session_id,
            workspace: self.workspace.clone(),
            xdg: self.xdg.clone(),
            config: self.config.clone(),
            worker_binary: self.worker_binary.clone(),
            resolver,
            llm,
            runtime,
            clock,
            sink,
            cancel: Arc::clone(&self.cancel),
            reset_sink: Arc::clone(&self.reset_sink),
            child_observer: None,
        }
    }
}

struct LiveHarness {
    actor: SessionActor,
    workspace: PathBuf,
    session_dir: SessionDir,
    runtime: Arc<MontyRuntime>,
}

impl LiveHarness {
    async fn send_message(&mut self, text: &str) -> HarnessResult<Vec<UiEvent>> {
        use harutal_agent::protocol::{SessionCommand, SessionCommandHandler as _};
        let events = self
            .actor
            .handle(SessionCommand::SendMessage {
                text: text.to_owned(),
                images: Vec::new(),
            })
            .await?;
        Ok(events)
    }

    async fn decide_approval(
        &mut self,
        approval_id: harutal_core::ids::ApprovalId,
        decision: ApprovalDecision,
    ) -> HarnessResult<Vec<UiEvent>> {
        use harutal_agent::protocol::{SessionCommand, SessionCommandHandler as _};
        let events = self
            .actor
            .handle(SessionCommand::DecideApproval {
                approval_id,
                decision,
            })
            .await?;
        Ok(events)
    }

    fn events(&self) -> HarnessResult<Vec<EventEnvelope>> {
        Ok(JsonlLog::for_session(&self.session_dir)
            .read_valid_prefix()?
            .events)
    }

    async fn close(&mut self) -> HarnessResult<()> {
        use harutal_agent::protocol::SessionCommandHandler as _;
        self.actor.close().await?;
        self.runtime.close().await;
        Ok(())
    }
}

async fn live_turn(harness: &mut LiveHarness, prompt: &str) -> HarnessResult<Duration> {
    let started = Instant::now();
    let mut approvals = 0usize;
    let mut events = harness.send_message(prompt).await?;
    loop {
        let approval_id = events.iter().find_map(|event| match event {
            UiEvent::EventAppended(harutal_core::events::EventEnvelope {
                event: SessionEvent::ApprovalRequested { approval_id, .. },
                ..
            }) => Some(*approval_id),
            _ => None,
        });
        let Some(approval_id) = approval_id else {
            break;
        };
        approvals += 1;
        if approvals > LIVE_MAX_APPROVALS_PER_TURN {
            return Err(std::io::Error::other("live turn exceeded the approval cap").into());
        }
        events = harness
            .decide_approval(approval_id, ApprovalDecision::Once)
            .await?;
    }
    Ok(started.elapsed())
}

fn env_u64(name: &str, default: u64) -> u64 {
    std::env::var(name)
        .ok()
        .and_then(|value| value.parse::<u64>().ok())
        .unwrap_or(default)
}

fn env_u32(name: &str, default: u32) -> u32 {
    u32::try_from(env_u64(name, u64::from(default))).unwrap_or(default)
}

fn live_price_table() -> Option<PriceTable> {
    let input = std::env::var("HARUTAL_LIVE_PRICE_INPUT_MICROS").ok()?;
    let output = std::env::var("HARUTAL_LIVE_PRICE_OUTPUT_MICROS").ok()?;
    let input_micros = input.parse::<u64>().ok()?;
    let output_micros = output.parse::<u64>().ok()?;
    let cached = std::env::var("HARUTAL_LIVE_PRICE_CACHED_MICROS")
        .ok()
        .and_then(|value| value.parse::<u64>().ok());
    Some(PriceTable {
        input_micros_per_million_tokens: input_micros,
        output_micros_per_million_tokens: output_micros,
        cached_input_micros_per_million_tokens: cached,
    })
}

fn git_baseline_commit() -> String {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    Command::new("git")
        .args(["rev-parse", "HEAD"])
        .current_dir(&root)
        .output()
        .ok()
        .filter(|output| output.status.success())
        .and_then(|output| String::from_utf8(output.stdout).ok())
        .map(|text| text.trim().to_owned())
        .unwrap_or_else(|| "unknown".to_owned())
}

fn live_settings(
    base_config: &ConfigV1,
    config_path: &Path,
    max_steps: u32,
    output_limit: u64,
    max_retries: u32,
    timeout_ms: u64,
    runs_per_cell: u32,
) -> HarnessResult<LiveSettings> {
    let provider = base_config
        .providers
        .get(&base_config.agent.provider)
        .ok_or("configured provider missing from config")?;
    let model = base_config
        .agent
        .model
        .as_ref()
        .ok_or("configured agent model missing from config")?;
    Ok(LiveSettings {
        config_path: config_path.display().to_string(),
        baseline_commit: git_baseline_commit(),
        provider: base_config.agent.provider.as_ref().to_owned(),
        model: model.as_ref().to_owned(),
        base_url: provider.base_url.as_str().to_owned(),
        protocol: enum_label(&provider.api),
        response_state: "stateless".to_owned(),
        reasoning: base_config
            .agent
            .reasoning
            .as_ref()
            .map(|level| level.as_ref().to_owned()),
        permission_mode: "workspace-write".to_owned(),
        max_steps_per_turn: max_steps,
        output_limit_tokens: output_limit,
        max_retries,
        request_timeout_ms: timeout_ms,
        runs_per_cell,
        approval_policy: "auto-approve each approval once; approvals counted".to_owned(),
        credential_reference: provider.credential.to_string(),
        worker_binary: "target/debug/harutal-monty-worker".to_owned(),
    })
}

async fn run_live(
    base_config: &ConfigV1,
    task: &TaskFixture,
    condition: Condition,
    live: &LiveSettings,
    prices: Option<&PriceTable>,
    run_seed: u64,
) -> HarnessResult<RunReport> {
    let environment = LiveEnvironment::new(base_config, condition, live, run_seed).await?;
    write_initial_files(&environment.workspace, task.initial_files)?;
    let settings = settings_snapshot(&environment.config);
    let initial_tree_sha256 = tree_digest(task.initial_files);
    let actor = SessionActor::new(environment.actor_config())?;
    let mut harness = LiveHarness {
        actor,
        workspace: environment.workspace.clone(),
        session_dir: environment.session_dir.clone(),
        runtime: Arc::clone(&environment.runtime),
    };
    let latency = live_turn(&mut harness, task.prompt).await?;
    let events = harness.events()?;
    let final_text = final_assistant_text(&events);
    let hidden_failures = (task.hidden_test)(&harness.workspace, &final_text);
    let (metrics, compliance) = analyze_events(&events, 0, latency, prices, condition);
    let turn_end_reason = turn_end_reason(&events);
    let prompt_sha256 = first_prompt_sha256(&events);
    let sdk_sha256 = first_sdk_sha256(&events);
    let control_instruction_present =
        first_system_message_text(&events).is_some_and(|text| text.contains(CONTROL_INSTRUCTION));
    harness.close().await?;
    let hidden_tests_passed = hidden_failures.is_empty();
    let turn_complete = turn_end_reason.as_deref() == Some("complete");
    Ok(RunReport {
        task_id: task.id.to_owned(),
        complexity: task.complexity,
        condition,
        success: hidden_tests_passed && turn_complete,
        hidden_failures,
        turn_end_reason,
        prompt_sha256,
        sdk_sha256,
        control_instruction_present,
        initial_tree_sha256,
        settings,
        compliance,
        metrics,
    })
}

fn live_report(
    live: &LiveSettings,
    prices: Option<PriceTable>,
    runs: Vec<RunReport>,
) -> LiveReport {
    let aggregates = aggregate_runs(&runs);
    let pairs = paired_outcomes(&runs);
    let counts = paired_counts(&pairs);
    LiveReport {
        harness: LIVE_HARNESS_NAME.to_owned(),
        settings: live.clone(),
        tasks: TASKS
            .iter()
            .map(|task| TaskSpec {
                id: task.id.to_owned(),
                complexity: task.complexity,
                prompt: task.prompt.to_owned(),
                initial_tree_sha256: tree_digest(task.initial_files),
            })
            .collect(),
        conditions: vec![
            ConditionSpec {
                condition: Condition::OrdinaryBatching,
                extra_instruction: None,
            },
            ConditionSpec {
                condition: Condition::OneHostCallPerProgram,
                extra_instruction: Some(CONTROL_INSTRUCTION.to_owned()),
            },
        ],
        price_table: prices,
        runs,
        aggregates,
        pairs,
        paired_counts: counts,
    }
}

#[expect(
    clippy::print_stdout,
    reason = "prints the live trial report and aggregate summary"
)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "opt-in live provider trial; requires explicit approval, a budget, real credentials, and keychain access"]
async fn live_matched_batching_trial() -> HarnessResult<()> {
    let home = std::env::var("HOME")?;
    let config_path = std::env::var("HARUTAL_LIVE_CONFIG")
        .unwrap_or_else(|_| format!("{home}/.config/harutal/config.toml"));
    let loaded = ConfigStore::new(&config_path).load()?;
    let base_config = loaded.config().clone();

    let runs_per_cell = env_u32("HARUTAL_LIVE_RUNS", 1).max(1);
    let max_steps = env_u32("HARUTAL_LIVE_MAX_STEPS", 12).max(1);
    let output_limit = env_u64("HARUTAL_LIVE_OUTPUT_LIMIT", 8_192).max(1);
    let max_retries = env_u32("HARUTAL_LIVE_MAX_RETRIES", 1);
    let timeout_ms = env_u64("HARUTAL_LIVE_REQUEST_TIMEOUT_MS", 120_000).max(1);
    let live = live_settings(
        &base_config,
        Path::new(&config_path),
        max_steps,
        output_limit,
        max_retries,
        timeout_ms,
        runs_per_cell,
    )?;
    let prices = live_price_table();
    let mut runs = Vec::new();
    let mut seed = 0u64;
    for task in &TASKS {
        for condition in [
            Condition::OrdinaryBatching,
            Condition::OneHostCallPerProgram,
        ] {
            for _ in 0..runs_per_cell {
                let run =
                    run_live(&base_config, task, condition, &live, prices.as_ref(), seed).await?;
                seed += 1;
                assert!(
                    run.metrics.model_round_trips > 0,
                    "live run {} {} received no provider response: {:?}",
                    run.task_id,
                    run.condition.label(),
                    run.turn_end_reason
                );
                if run.metrics.request_failures > 0 && run.metrics.provider_input_tokens == 0 {
                    return Err(format!(
                        "provider unavailable for {} {}: {} failed requests with no usage; aborting trial",
                        run.task_id,
                        run.condition.label(),
                        run.metrics.request_failures
                    )
                    .into());
                }
                println!(
                    "live run {} {}: success={} round_trips={} nested={} max_per_program={} in_tokens={} out_tokens={} bytes_returned={} approvals={} failures={} resets={} latency_ms={} hidden_failures={}",
                    run.task_id,
                    run.condition.label(),
                    run.success,
                    run.metrics.model_round_trips,
                    run.metrics.nested_host_calls,
                    run.metrics.max_host_calls_per_program,
                    run.metrics.provider_input_tokens,
                    run.metrics.provider_output_tokens,
                    run.metrics.bytes_returned_to_model,
                    run.metrics.approvals_requested,
                    run.metrics.program_failures,
                    run.metrics.worker_resets,
                    run.metrics.latency_ms,
                    run.hidden_failures.len(),
                );
                runs.push(run);
            }
        }
    }
    let report = live_report(&live, prices, runs);
    let report_path = std::env::var("HARUTAL_LIVE_REPORT").unwrap_or_else(|_| {
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../target/code-mode-batching/live-report.json")
            .display()
            .to_string()
    });
    let report_path = PathBuf::from(report_path);
    if let Some(parent) = report_path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(&report_path, serde_json::to_string_pretty(&report)?)?;
    println!("live report written to {}", report_path.display());
    for aggregate in &report.aggregates {
        println!(
            "aggregate {} {}: runs={} successes={} failures={} violations={} round_trips={} nested={} tokens={} tokens_per_success={:?} cost_micros_per_success={:?}",
            aggregate.condition.label(),
            enum_label(&aggregate.complexity),
            aggregate.runs,
            aggregate.successes,
            aggregate.failures,
            aggregate.compliance_violations,
            aggregate.totals.model_round_trips,
            aggregate.totals.nested_host_calls,
            aggregate.totals.provider_input_tokens + aggregate.totals.provider_output_tokens,
            aggregate.tokens_per_success,
            aggregate.cost_micros_per_success,
        );
    }
    println!("paired counts: {:?}", report.paired_counts);
    Ok(())
}
