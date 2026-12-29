//! Behavioral suite E: filesystem tool safety and shell execution security over the real
//! persistent Monty runtime, `ToolPipeline`, and durable session log.

#![expect(
    clippy::unwrap_used,
    reason = "integration test helpers treat panics as assertion failures"
)]

#[expect(
    dead_code,
    reason = "shared Wave 0 harness exposes helpers used by later behavioral suites"
)]
mod common;

use std::collections::{BTreeMap, VecDeque};
use std::ffi::OsString;
use std::future::Future;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use common::{HarnessEnvironment, HarnessOptions};
use harutal_agent::tools::shell::SHELL_OUTPUT_CAP_BYTES;
use harutal_agent::{
    ApprovalChannel, ApprovalOutcome, ContextBudget, EventSink, FsExecutor, FsToolHandler,
    PolicyEngine, ProgramClockPause, SecretRedactor, ShellEnvironment, ShellExecutor, StepContext,
    ToolPipeline, ToolPipelineConfig,
};
use harutal_config::schema::ShellPriority;
use harutal_core::content::ProgramValue;
use harutal_core::error::{NotTextReason, ToolError};
use harutal_core::events::{
    ApprovalActor, EventEnvelope, ResetReason, SessionEvent, SessionHeader, ToolCallPayload,
    ToolOutcome, ToolResultPayload,
};
use harutal_core::ids::{CallId, SessionId, Sha256Digest};
use harutal_core::policy::{
    ApprovalDecision, ApprovalPrompt, PermissionMode, SessionGrantKey, ToolContext,
};
use harutal_core::tools::{
    HostToolCall, HostToolOutput, RunFailureKind, RunLimits, RunOutcome, RunSpec, ShellExecArgs,
};
use harutal_core::traits::{BindingHost, CancelToken, CodeRuntime as _};
use harutal_runtime::MontyRuntime;
use harutal_store::jsonl::JsonlLog;
use nix::sys::signal::killpg;
use nix::unistd::Pid;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};

const HEADER_TS: &str = "2026-01-02T03:04:05.006Z";
const ZERO_DIGEST: &str = "0000000000000000000000000000000000000000000000000000000000000000";

fn fixed_uuid<T: DeserializeOwned>(suffix: u128) -> T {
    let text = format!("0190a5c0-0000-7000-8000-{suffix:012x}");
    serde_json::from_value(Value::String(text)).unwrap()
}

fn text(value: &ProgramValue) -> &str {
    match value {
        ProgramValue::Str(value) => value,
        other => panic!("expected a string value, got {other:?}"),
    }
}

fn integer(value: &ProgramValue) -> i64 {
    match value {
        ProgramValue::Int(value) => *value,
        other => panic!("expected an integer value, got {other:?}"),
    }
}

fn boolean(value: &ProgramValue) -> bool {
    match value {
        ProgramValue::Bool(value) => *value,
        other => panic!("expected a boolean value, got {other:?}"),
    }
}

fn str_list(value: &ProgramValue) -> Vec<String> {
    match value {
        ProgramValue::List(items) => items.iter().map(|item| text(item).to_owned()).collect(),
        other => panic!("expected a list of strings, got {other:?}"),
    }
}

fn grep_matches(value: &ProgramValue) -> Vec<(String, u64, String)> {
    match value {
        ProgramValue::List(items) => items
            .iter()
            .map(|item| match item {
                ProgramValue::Map(map) => {
                    let path = text(map.get("path").unwrap()).to_owned();
                    let line = match map.get("line").unwrap() {
                        ProgramValue::Int(line) => u64::try_from(*line).unwrap(),
                        other => panic!("grep line must be an integer, got {other:?}"),
                    };
                    let matched = text(map.get("text").unwrap()).to_owned();
                    (path, line, matched)
                }
                other => panic!("grep match must be a map, got {other:?}"),
            })
            .collect(),
        other => panic!("expected a list of grep matches, got {other:?}"),
    }
}

fn parse_tool_error(message: &str) -> Value {
    let json = message
        .strip_prefix("TOOL_ERROR ")
        .unwrap_or_else(|| panic!("structured tool error must start with TOOL_ERROR: {message}"));
    serde_json::from_str(json)
        .unwrap_or_else(|error| panic!("tool error envelope is not valid JSON: {error}: {json}"))
}

fn event_types(events: &[EventEnvelope]) -> String {
    events
        .iter()
        .map(|event| event.event.event_type())
        .collect::<Vec<_>>()
        .join(",")
}

fn call_id_of(event: &SessionEvent) -> &CallId {
    match event {
        SessionEvent::ToolCall { call_id, .. } | SessionEvent::ToolResult { call_id, .. } => {
            call_id
        }
        other => panic!("event {} is not a tool call or result", other.event_type()),
    }
}

fn assert_balanced_host_calls(events: &[EventEnvelope]) {
    let calls: Vec<CallId> = events
        .iter()
        .filter_map(|event| match &event.event {
            SessionEvent::ToolCall { call_id, .. } => Some(call_id.clone()),
            _ => None,
        })
        .collect();
    let results: Vec<CallId> = events
        .iter()
        .filter_map(|event| match &event.event {
            SessionEvent::ToolResult { call_id, .. } => Some(call_id.clone()),
            _ => None,
        })
        .collect();
    for call in &calls {
        let count = results.iter().filter(|result| *result == call).count();
        assert_eq!(
            count, 1,
            "every tool/call must have exactly one tool/result"
        );
    }
}

fn host_call(event: &SessionEvent) -> &HostToolCall {
    match event {
        SessionEvent::ToolCall {
            payload: ToolCallPayload::HostTool { call, .. },
            ..
        } => call,
        other => panic!("expected a host tool call, got {}", other.event_type()),
    }
}

fn host_output(event: &SessionEvent) -> &HostToolOutput {
    match event {
        SessionEvent::ToolResult {
            outcome: ToolOutcome::Ok(ToolResultPayload::HostTool(output)),
            ..
        } => output,
        other => panic!(
            "expected a successful host tool result, got {}",
            other.event_type()
        ),
    }
}

fn host_error(event: &SessionEvent) -> &ToolError {
    match event {
        SessionEvent::ToolResult {
            outcome: ToolOutcome::Err(error),
            ..
        } => error,
        other => panic!(
            "expected a failed host tool result, got {}",
            other.event_type()
        ),
    }
}

fn approval_grant_key(event: &SessionEvent) -> &SessionGrantKey {
    match event {
        SessionEvent::ApprovalRequested { grant_key, .. } => grant_key,
        other => panic!("expected an approval request, got {}", other.event_type()),
    }
}

fn approval_decision(event: &SessionEvent) -> (ApprovalDecision, ApprovalActor) {
    match event {
        SessionEvent::ApprovalDecided {
            decision,
            decided_by,
            ..
        } => (*decision, *decided_by),
        other => panic!("expected an approval decision, got {}", other.event_type()),
    }
}

fn validation_message(error: &ToolError) -> &str {
    match error {
        ToolError::Validation { message } => message,
        other => panic!("expected a validation error, got {other:?}"),
    }
}

fn write_text(root: &Path, relative: &str, content: &str) {
    let path = root.join(relative);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).unwrap();
    }
    std::fs::write(path, content).unwrap();
}

fn write_bytes(root: &Path, relative: &str, bytes: &[u8]) {
    let path = root.join(relative);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).unwrap();
    }
    std::fs::write(path, bytes).unwrap();
}

fn read_text(root: &Path, relative: &str) -> String {
    std::fs::read_to_string(root.join(relative)).unwrap()
}

fn assert_no_temp_files(dir: &Path) {
    for entry in std::fs::read_dir(dir).unwrap() {
        let name = entry.unwrap().file_name().to_string_lossy().into_owned();
        assert!(
            !name.starts_with(".harutal-tmp-"),
            "unexpected temporary file {name}"
        );
    }
}

fn parse_marker(output: &str) -> (usize, usize, &str, &str) {
    let marker_start = output.find("[truncated: ").unwrap();
    let marker_end = marker_start + output[marker_start..].find(']').unwrap() + 1;
    let marker = &output[marker_start..marker_end];
    let inner = &marker["[truncated: ".len()..marker.len() - 1];
    let (lines_part, bytes_part) = inner.split_once(" lines / ").unwrap();
    let bytes_part = bytes_part.strip_suffix(" bytes omitted").unwrap();
    let omitted_lines = lines_part.parse::<usize>().unwrap();
    let omitted_bytes = bytes_part.parse::<usize>().unwrap();
    let head = &output[..marker_start];
    let tail = output[marker_end..]
        .strip_prefix('\n')
        .unwrap_or_else(|| &output[marker_end..]);
    (omitted_lines, omitted_bytes, head, tail)
}

fn process_exists(pid: u32) -> bool {
    Path::new(&format!("/proc/{pid}")).exists()
}

async fn wait_for_pid_file(path: &Path, timeout: Duration) -> u32 {
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        if let Ok(text) = std::fs::read_to_string(path)
            && let Ok(pid) = text.trim().parse::<u32>()
        {
            return pid;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for pid file {}",
            path.display()
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

async fn wait_for_worker_pid(runtime: &MontyRuntime, session_id: SessionId) -> u32 {
    for _ in 0..1_000 {
        if let Some(pid) = runtime.worker_pid(session_id) {
            return pid;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("worker pid never became visible");
}

async fn wait_process_gone(pid: u32, timeout: Duration) -> bool {
    let deadline = tokio::time::Instant::now() + timeout;
    while tokio::time::Instant::now() < deadline {
        if !process_exists(pid) {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    !process_exists(pid)
}

async fn wait_process_group_gone(pgid: u32, timeout: Duration) -> bool {
    let group = Pid::from_raw(i32::try_from(pgid).unwrap());
    let deadline = tokio::time::Instant::now() + timeout;
    while tokio::time::Instant::now() < deadline {
        if matches!(killpg(group, None), Err(nix::errno::Errno::ESRCH)) {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    matches!(killpg(group, None), Err(nix::errno::Errno::ESRCH))
}

struct ScriptedApprovals {
    decisions: Mutex<VecDeque<ApprovalOutcome>>,
    prompts: Mutex<Vec<ApprovalPrompt>>,
}

impl ScriptedApprovals {
    fn new(decisions: Vec<ApprovalOutcome>) -> Self {
        Self {
            decisions: Mutex::new(decisions.into()),
            prompts: Mutex::new(Vec::new()),
        }
    }

    fn prompts(&self) -> Vec<ApprovalPrompt> {
        self.prompts.lock().unwrap().clone()
    }
}

impl ApprovalChannel for ScriptedApprovals {
    fn request<'a>(
        &'a self,
        prompt: ApprovalPrompt,
        _cancel: CancelToken,
    ) -> Pin<Box<dyn Future<Output = ApprovalOutcome> + Send + 'a>> {
        self.prompts.lock().unwrap().push(prompt);
        let decision = self
            .decisions
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or(ApprovalOutcome::Decided(ApprovalDecision::Deny));
        Box::pin(async move { decision })
    }
}

#[derive(Default)]
struct HostObserver {
    calls: Mutex<Vec<HostToolCall>>,
}

impl HostObserver {
    fn calls(&self) -> Vec<HostToolCall> {
        self.calls.lock().unwrap().clone()
    }
}

#[derive(Clone)]
struct PipelineHost {
    pipeline: Arc<ToolPipeline>,
    observer: Arc<HostObserver>,
}

impl BindingHost for PipelineHost {
    fn invoke(
        &self,
        call_id: CallId,
        call: HostToolCall,
        cancel: CancelToken,
    ) -> Pin<Box<dyn Future<Output = Result<HostToolOutput, ToolError>> + Send + '_>> {
        let pipeline = Arc::clone(&self.pipeline);
        let observer = Arc::clone(&self.observer);
        Box::pin(async move {
            observer.calls.lock().unwrap().push(call.clone());
            pipeline.invoke(call_id, call, cancel).await
        })
    }
}

struct ToolHarness {
    env: HarnessEnvironment,
    pipeline: Arc<ToolPipeline>,
    approvals: Arc<ScriptedApprovals>,
    observer: Arc<HostObserver>,
    host: PipelineHost,
    workspace: PathBuf,
    canonical_workspace: PathBuf,
}

impl ToolHarness {
    async fn new(mode: PermissionMode, decisions: Vec<ApprovalOutcome>) -> Self {
        let env = HarnessEnvironment::new(HarnessOptions::default())
            .await
            .unwrap();
        let timestamp = HEADER_TS.parse().unwrap();
        let log = JsonlLog::for_session(&env.session_dir);
        log.create(&SessionHeader::new(
            env.session_id,
            timestamp,
            env.workspace.clone(),
            "0.0.0",
        ))
        .unwrap();
        let canonical_workspace = std::fs::canonicalize(&env.workspace).unwrap();
        let policy =
            PolicyEngine::with_protected_paths(&canonical_workspace, Vec::<PathBuf>::new())
                .unwrap();
        let fs: Arc<dyn FsToolHandler> = Arc::new(FsExecutor::new(policy.clone()));
        let approvals = Arc::new(ScriptedApprovals::new(decisions));
        let approvals_ref: Arc<ScriptedApprovals> = Arc::clone(&approvals);
        let approvals_channel: Arc<dyn ApprovalChannel> = approvals_ref;
        let sink_ref: Arc<common::CrashEventSink> = Arc::clone(&env.sink);
        let sink: Arc<dyn EventSink> = sink_ref;
        let clock_ref: Arc<MontyRuntime> = Arc::clone(&env.runtime);
        let clock: Arc<dyn ProgramClockPause> = clock_ref;
        let pipeline = ToolPipeline::new(ToolPipelineConfig {
            session_id: env.session_id,
            policy,
            redactor: SecretRedactor::empty(),
            sessions_root: env.xdg.sessions_dir(),
            budget: ContextBudget::default(),
            fs,
            sink,
            approvals: approvals_channel,
            permission_mode: mode,
            shell_priority: ShellPriority::Low,
        })
        .with_clock(clock);
        pipeline.set_step_context(StepContext {
            turn_id: fixed_uuid(0xE1),
            step_id: fixed_uuid(0xE2),
            parent_call_id: CallId::try_new("call_behavioral_e".to_owned()).unwrap(),
        });
        let pipeline = Arc::new(pipeline);
        let observer = Arc::new(HostObserver::default());
        let host = PipelineHost {
            pipeline: Arc::clone(&pipeline),
            observer: Arc::clone(&observer),
        };
        let workspace = env.workspace.clone();
        Self {
            env,
            pipeline,
            approvals,
            observer,
            host,
            workspace,
            canonical_workspace,
        }
    }

    async fn run_program(&self, program: &str) -> RunOutcome {
        self.run_program_with_cancel(program, CancelToken::new())
            .await
    }

    async fn run_program_with_cancel(&self, program: &str, cancel: CancelToken) -> RunOutcome {
        let spec = RunSpec {
            program: program.to_owned(),
            cwd: self.workspace.clone(),
            timeout: Duration::from_secs(30),
            limits: RunLimits::default(),
            state_owner: self.env.session_id,
            memory: Default::default(),
        };
        self.env.runtime.run(spec, &self.host, cancel).await
    }

    async fn run_list(&self, program: &str) -> Vec<ProgramValue> {
        match self.run_program(program).await {
            RunOutcome::Success {
                value: Some(ProgramValue::List(items)),
                logs,
            } => {
                assert_eq!(logs, "", "program logs are empty");
                items
            }
            other => panic!("program must succeed with a list value: {other:?}"),
        }
    }

    async fn run_string(&self, program: &str) -> String {
        match self.run_program(program).await {
            RunOutcome::Success {
                value: Some(ProgramValue::Str(value)),
                logs,
            } => {
                assert_eq!(logs, "", "program logs are empty");
                value
            }
            other => panic!("program must succeed with a string value: {other:?}"),
        }
    }

    fn events(&self) -> Vec<EventEnvelope> {
        let prefix = JsonlLog::for_session(&self.env.session_dir)
            .read_valid_prefix()
            .unwrap();
        assert!(
            prefix.is_intact(),
            "events.jsonl must be an intact gap-free prefix"
        );
        assert_eq!(
            prefix.header.session_id, self.env.session_id,
            "header session id"
        );
        assert_eq!(prefix.header.workspace, self.workspace, "header workspace");
        assert_eq!(prefix.header.format.get(), 1, "header format");
        assert_eq!(prefix.header.app_version, "0.0.0", "header app version");
        for (index, event) in prefix.events.iter().enumerate() {
            assert_eq!(
                event.seq.0,
                u64::try_from(index).unwrap(),
                "events must be 0-based and gap-free"
            );
        }
        prefix.events
    }

    async fn shutdown(self) {
        self.env.runtime.close().await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn e1_fs_read_returns_raw_text_metadata_and_typed_not_text() {
    let harness = ToolHarness::new(PermissionMode::WorkspaceWrite, Vec::new()).await;
    write_text(&harness.workspace, "src/sample.txt", "alpha\nbeta\ngamma\n");
    write_bytes(&harness.workspace, "binary.dat", b"\x00binary\xff");
    write_bytes(&harness.workspace, "invalid-utf8.txt", b"needle \xff\xfe\n");
    let program = r##"full = await tools.fs.read(path="src/sample.txt")
partial = await tools.fs.read(path="src/sample.txt", offset=2, limit=1)
binary_err = ""
try:
    await tools.fs.read(path="binary.dat")
except Exception as err:
    binary_err = str(err)
invalid_err = ""
try:
    await tools.fs.read(path="invalid-utf8.txt")
except Exception as err:
    invalid_err = str(err)
after = await tools.fs.read(path="src/sample.txt", offset=1, limit=1)
[
    full["content"], full["start_line"], full["end_line"], full["total_lines"], full["truncated"], full["sha256"],
    partial["content"], partial["start_line"], partial["end_line"], partial["total_lines"], partial["truncated"],
    binary_err, invalid_err, after["content"],
]
"##;
    let items = harness.run_list(program).await;
    assert_eq!(items.len(), 14, "fs.read program returns fourteen values");
    let expected_sha = Sha256Digest::from_bytes(b"alpha\nbeta\ngamma\n").to_hex();
    assert_eq!(
        text(&items[0]),
        "alpha\nbeta\ngamma\n",
        "fs.read returns raw text without line prefixes"
    );
    assert_eq!(integer(&items[1]), 1, "fs.read start_line");
    assert_eq!(integer(&items[2]), 3, "fs.read end_line");
    assert_eq!(integer(&items[3]), 3, "fs.read total_lines");
    assert!(!boolean(&items[4]), "full read is not truncated");
    assert_eq!(text(&items[5]), expected_sha.as_str(), "fs.read sha256");
    assert_eq!(text(&items[6]), "beta\n", "fs.read offset/limit window");
    assert_eq!(integer(&items[7]), 2, "fs.read window start_line");
    assert_eq!(integer(&items[8]), 2, "fs.read window end_line");
    assert_eq!(integer(&items[9]), 3, "fs.read window total_lines");
    assert!(!boolean(&items[10]), "windowed read is not truncated");

    let binary_record = parse_tool_error(text(&items[11]));
    assert_eq!(
        binary_record["code"],
        json!("NOT_TEXT"),
        "binary read wire code"
    );
    assert_eq!(
        binary_record["details"]["kind"],
        json!("not_text"),
        "binary read details kind"
    );
    assert_eq!(
        binary_record["details"]["reason"],
        json!("binary"),
        "binary read reason"
    );
    assert!(
        binary_record["details"]["path"]
            .as_str()
            .unwrap()
            .ends_with("binary.dat"),
        "binary read path"
    );
    assert!(
        binary_record.get("content").is_none(),
        "NOT_TEXT error carries no content"
    );

    let invalid_record = parse_tool_error(text(&items[12]));
    assert_eq!(
        invalid_record["code"],
        json!("NOT_TEXT"),
        "invalid UTF-8 wire code"
    );
    assert_eq!(
        invalid_record["details"]["reason"],
        json!("invalid_utf8"),
        "invalid UTF-8 reason"
    );
    assert!(
        invalid_record["details"]["path"]
            .as_str()
            .unwrap()
            .ends_with("invalid-utf8.txt"),
        "invalid UTF-8 path"
    );
    assert!(
        invalid_record.get("content").is_none(),
        "invalid UTF-8 error carries no content"
    );
    assert_eq!(
        text(&items[13]),
        "alpha\n",
        "program continues after NOT_TEXT errors"
    );

    let events = harness.events();
    assert_eq!(
        event_types(&events),
        "tool/call,tool/result,tool/call,tool/result,tool/call,tool/result,tool/call,tool/result,tool/call,tool/result",
        "events.jsonl records five fs.read call/result pairs"
    );
    let HostToolCall::FsRead(args) = host_call(&events[0].event) else {
        panic!("first event must be an fs.read host call");
    };
    assert_eq!(args.path, "src/sample.txt", "first fs.read path");
    assert_eq!(args.offset, None, "first fs.read default offset");
    assert_eq!(args.limit, None, "first fs.read default limit");
    let HostToolOutput::FsRead(output) = host_output(&events[1].event) else {
        panic!("second event must be an fs.read result");
    };
    assert_eq!(
        output.content, "alpha\nbeta\ngamma\n",
        "logged fs.read content is raw"
    );
    assert_eq!(output.start_line, 1, "logged fs.read start_line");
    assert_eq!(output.end_line, 3, "logged fs.read end_line");
    assert_eq!(output.total_lines, 3, "logged fs.read total_lines");
    assert!(!output.truncated, "logged fs.read not truncated");
    assert_eq!(
        output.sha256.to_hex(),
        expected_sha,
        "logged fs.read sha256"
    );
    assert_eq!(
        call_id_of(&events[1].event),
        call_id_of(&events[0].event),
        "fs.read result matches its call id"
    );
    let HostToolCall::FsRead(partial_args) = host_call(&events[2].event) else {
        panic!("third event must be the windowed fs.read call");
    };
    assert_eq!(partial_args.path, "src/sample.txt", "windowed fs.read path");
    assert_eq!(partial_args.offset, Some(2), "windowed fs.read offset");
    assert_eq!(partial_args.limit, Some(1), "windowed fs.read limit");
    let HostToolOutput::FsRead(partial_output) = host_output(&events[3].event) else {
        panic!("fourth event must be the windowed fs.read result");
    };
    assert_eq!(
        partial_output.content, "beta\n",
        "logged windowed fs.read content"
    );
    assert_eq!(partial_output.start_line, 2, "logged windowed start_line");
    assert_eq!(partial_output.end_line, 2, "logged windowed end_line");
    let HostToolCall::FsRead(binary_args) = host_call(&events[4].event) else {
        panic!("fifth event must be the binary fs.read call");
    };
    assert_eq!(binary_args.path, "binary.dat", "binary fs.read path");
    match host_error(&events[5].event) {
        ToolError::NotText { path, reason } => {
            assert_eq!(
                *reason,
                NotTextReason::Binary,
                "logged binary NOT_TEXT reason"
            );
            assert!(path.ends_with("binary.dat"), "logged binary NOT_TEXT path");
        }
        other => panic!("binary read must log NOT_TEXT, got {other:?}"),
    }
    let HostToolCall::FsRead(invalid_args) = host_call(&events[6].event) else {
        panic!("seventh event must be the invalid UTF-8 fs.read call");
    };
    assert_eq!(
        invalid_args.path, "invalid-utf8.txt",
        "invalid UTF-8 fs.read path"
    );
    match host_error(&events[7].event) {
        ToolError::NotText { path, reason } => {
            assert_eq!(
                *reason,
                NotTextReason::InvalidUtf8,
                "logged invalid UTF-8 NOT_TEXT reason"
            );
            assert!(
                path.ends_with("invalid-utf8.txt"),
                "logged invalid UTF-8 NOT_TEXT path"
            );
        }
        other => panic!("invalid UTF-8 read must log NOT_TEXT, got {other:?}"),
    }
    let HostToolOutput::FsRead(after_output) = host_output(&events[9].event) else {
        panic!("tenth event must be the final fs.read result");
    };
    assert_eq!(after_output.content, "alpha\n", "logged read after errors");
    assert_balanced_host_calls(&events);
    harness.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn e2_fs_write_and_edit_preserve_mode_and_guard_expected_sha256() {
    let harness = ToolHarness::new(PermissionMode::WorkspaceWrite, Vec::new()).await;
    write_text(&harness.workspace, "run.sh", "#!/bin/sh\necho old\n");
    let script = harness.workspace.join("run.sh");
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    write_text(&harness.workspace, "locked.txt", "v1\n");
    let program = r##"write = await tools.fs.write(path="run.sh", content="#!/bin/sh\necho new\n")
edit = await tools.fs.edit(path="run.sh", old_string="echo new", new_string="echo edited")
bad_write = ""
try:
    await tools.fs.write(path="locked.txt", content="v3\n", expected_sha256="ZERO_DIGEST")
except Exception as err:
    bad_write = str(err)
after_bad_write = await tools.fs.read(path="locked.txt")
good_sha = after_bad_write["sha256"]
good_write = await tools.fs.write(path="locked.txt", content="v2\n", expected_sha256=good_sha)
bad_edit = ""
try:
    await tools.fs.edit(path="locked.txt", old_string="v2", new_string="v3", expected_sha256=good_sha)
except Exception as err:
    bad_edit = str(err)
after_bad_edit = await tools.fs.read(path="locked.txt")
good_edit = await tools.fs.edit(path="locked.txt", old_string="v2", new_string="v3", expected_sha256=good_write["sha256"])
missing_err = ""
try:
    await tools.fs.write(path="created-later.txt", content="x", expected_sha256="ZERO_DIGEST")
except Exception as err:
    missing_err = str(err)
[
    write["created"], write["bytes"], write["lines"], write["sha256"], write["diff"],
    edit["replacements"], edit["first_changed_line"], edit["diff"], edit["sha256"],
    bad_write, after_bad_write["content"], good_write["sha256"], bad_edit, after_bad_edit["content"], good_edit["replacements"], good_edit["sha256"], missing_err,
]
"##.replace("ZERO_DIGEST", ZERO_DIGEST);
    let items = harness.run_list(&program).await;
    assert_eq!(
        items.len(),
        17,
        "fs.write/fs.edit program returns seventeen values"
    );
    assert!(
        !boolean(&items[0]),
        "fs.write reports an existing file update"
    );
    assert_eq!(integer(&items[1]), 19, "fs.write byte count");
    assert_eq!(integer(&items[2]), 2, "fs.write line count");
    let write_sha = Sha256Digest::from_bytes(b"#!/bin/sh\necho new\n").to_hex();
    assert_eq!(text(&items[3]), write_sha.as_str(), "fs.write sha256");
    let write_diff = text(&items[4]);
    assert!(
        write_diff.contains("--- a/run.sh"),
        "write diff header: {write_diff}"
    );
    assert!(
        write_diff.contains("+++ b/run.sh"),
        "write diff target: {write_diff}"
    );
    assert!(
        write_diff.contains("-echo old"),
        "write diff removes the old line: {write_diff}"
    );
    assert!(
        write_diff.contains("+echo new"),
        "write diff adds the new line: {write_diff}"
    );
    assert_eq!(integer(&items[5]), 1, "fs.edit replacement count");
    assert_eq!(integer(&items[6]), 2, "fs.edit first_changed_line");
    let edit_diff = text(&items[7]);
    assert!(
        edit_diff.contains("-echo new"),
        "edit diff removes the old line: {edit_diff}"
    );
    assert!(
        edit_diff.contains("+echo edited"),
        "edit diff adds the new line: {edit_diff}"
    );
    let edited_sha = Sha256Digest::from_bytes(b"#!/bin/sh\necho edited\n").to_hex();
    assert_eq!(text(&items[8]), edited_sha.as_str(), "fs.edit sha256");
    let mode = std::fs::metadata(&script).unwrap().permissions().mode() & 0o777;
    assert_eq!(
        mode, 0o755,
        "fs.write and fs.edit preserve existing mode 0755"
    );
    assert_eq!(
        read_text(&harness.workspace, "run.sh"),
        "#!/bin/sh\necho edited\n",
        "run.sh content after write and edit"
    );

    let bad_write = parse_tool_error(text(&items[9]));
    assert_eq!(
        bad_write["code"],
        json!("VALIDATION"),
        "expected_sha256 mismatch wire code"
    );
    let bad_write_message = bad_write["message"].as_str().unwrap();
    assert!(
        bad_write_message.contains("expected_sha256 mismatch"),
        "mismatch message: {bad_write_message}"
    );
    assert!(
        bad_write_message.contains("locked.txt"),
        "mismatch names the path: {bad_write_message}"
    );
    assert!(
        bad_write_message.contains(ZERO_DIGEST),
        "mismatch names the expected digest: {bad_write_message}"
    );
    assert_eq!(
        text(&items[10]),
        "v1\n",
        "rejected write leaves the file unchanged"
    );
    let v1_sha = Sha256Digest::from_bytes(b"v1\n").to_hex();
    let v2_sha = Sha256Digest::from_bytes(b"v2\n").to_hex();
    let v3_sha = Sha256Digest::from_bytes(b"v3\n").to_hex();
    assert_eq!(text(&items[11]), v2_sha.as_str(), "guarded write digest");
    let bad_edit = parse_tool_error(text(&items[12]));
    assert_eq!(
        bad_edit["code"],
        json!("VALIDATION"),
        "guarded edit mismatch wire code"
    );
    assert!(
        bad_edit["message"]
            .as_str()
            .unwrap()
            .contains("expected_sha256 mismatch"),
        "guarded edit reports the mismatch"
    );
    assert_eq!(
        text(&items[13]),
        "v2\n",
        "rejected edit leaves the file unchanged"
    );
    assert_eq!(integer(&items[14]), 1, "guarded edit replacement count");
    assert_eq!(text(&items[15]), v3_sha.as_str(), "guarded edit digest");
    assert_eq!(
        read_text(&harness.workspace, "locked.txt"),
        "v3\n",
        "guarded edit updates the file"
    );
    let missing_err = parse_tool_error(text(&items[16]));
    assert_eq!(
        missing_err["code"],
        json!("VALIDATION"),
        "missing-file guard wire code"
    );
    assert!(
        missing_err["message"]
            .as_str()
            .unwrap()
            .contains("does not exist"),
        "missing-file guard names the absence"
    );
    assert!(
        !harness.workspace.join("created-later.txt").exists(),
        "guarded write never creates a missing file"
    );
    assert_no_temp_files(&harness.workspace);

    let events = harness.events();
    assert_eq!(
        event_types(&events),
        "tool/call,tool/result,tool/call,tool/result,tool/call,tool/result,tool/call,tool/result,tool/call,tool/result,tool/call,tool/result,tool/call,tool/result,tool/call,tool/result,tool/call,tool/result",
        "events.jsonl records nine fs call/result pairs"
    );
    let HostToolCall::FsWrite(write_args) = host_call(&events[0].event) else {
        panic!("first event must be the fs.write call");
    };
    assert_eq!(write_args.path, "run.sh", "fs.write path");
    assert_eq!(
        write_args.content, "#!/bin/sh\necho new\n",
        "fs.write content"
    );
    assert_eq!(write_args.expected_sha256, None, "fs.write has no guard");
    let HostToolOutput::FsWrite(write_output) = host_output(&events[1].event) else {
        panic!("second event must be the fs.write result");
    };
    assert!(
        !write_output.created,
        "logged fs.write created flag is false for an existing file"
    );
    assert_eq!(write_output.bytes, 19, "logged fs.write bytes");
    assert_eq!(write_output.lines, 2, "logged fs.write lines");
    assert_eq!(
        write_output.sha256.to_hex(),
        write_sha,
        "logged fs.write digest"
    );
    let logged_diff = write_output.diff.as_ref().unwrap();
    assert!(
        logged_diff.contains("+echo new"),
        "logged fs.write diff: {logged_diff}"
    );
    let HostToolCall::FsEdit(edit_args) = host_call(&events[2].event) else {
        panic!("third event must be the fs.edit call");
    };
    assert_eq!(edit_args.path, "run.sh", "fs.edit path");
    assert_eq!(
        edit_args.old_string.as_deref(),
        Some("echo new"),
        "fs.edit old_string"
    );
    assert_eq!(
        edit_args.new_string.as_deref(),
        Some("echo edited"),
        "fs.edit new_string"
    );
    assert_eq!(edit_args.edits, None, "fs.edit single-hunk mode");
    let HostToolOutput::FsEdit(edit_output) = host_output(&events[3].event) else {
        panic!("fourth event must be the fs.edit result");
    };
    assert_eq!(edit_output.replacements, 1, "logged fs.edit replacements");
    assert_eq!(
        edit_output.first_changed_line,
        Some(2),
        "logged fs.edit first_changed_line"
    );
    let HostToolCall::FsWrite(guarded_write) = host_call(&events[4].event) else {
        panic!("fifth event must be the guarded fs.write call");
    };
    assert_eq!(guarded_write.path, "locked.txt", "guarded fs.write path");
    assert_eq!(
        guarded_write.expected_sha256.map(|digest| digest.to_hex()),
        Some(ZERO_DIGEST.to_owned()),
        "rejected guarded write carries the expected digest"
    );
    let message = validation_message(host_error(&events[5].event));
    assert!(
        message.contains("expected_sha256 mismatch"),
        "logged guarded write mismatch: {message}"
    );
    let HostToolCall::FsRead(read_args) = host_call(&events[6].event) else {
        panic!("seventh event must be the fs.read call");
    };
    assert_eq!(read_args.path, "locked.txt", "guarded fs.read path");
    let HostToolOutput::FsRead(read_output) = host_output(&events[7].event) else {
        panic!("eighth event must be the fs.read result");
    };
    assert_eq!(read_output.content, "v1\n", "logged fs.read content");
    assert_eq!(read_output.sha256.to_hex(), v1_sha, "logged fs.read digest");
    let HostToolCall::FsWrite(good_write) = host_call(&events[8].event) else {
        panic!("ninth event must be the guarded fs.write call");
    };
    assert_eq!(
        good_write.expected_sha256.map(|digest| digest.to_hex()),
        Some(v1_sha.clone()),
        "guarded write carries the current digest"
    );
    let HostToolOutput::FsWrite(good_write_output) = host_output(&events[9].event) else {
        panic!("tenth event must be the guarded fs.write result");
    };
    assert_eq!(
        good_write_output.sha256.to_hex(),
        v2_sha,
        "logged guarded write digest"
    );
    let HostToolCall::FsEdit(bad_edit_args) = host_call(&events[10].event) else {
        panic!("eleventh event must be the guarded fs.edit call");
    };
    assert_eq!(
        bad_edit_args.expected_sha256.map(|digest| digest.to_hex()),
        Some(v1_sha.clone()),
        "guarded edit carries the stale digest"
    );
    let message = validation_message(host_error(&events[11].event));
    assert!(
        message.contains("expected_sha256 mismatch"),
        "logged guarded edit mismatch: {message}"
    );
    let HostToolCall::FsRead(after_bad_edit_args) = host_call(&events[12].event) else {
        panic!("thirteenth event must be the fs.read after the rejected edit");
    };
    assert_eq!(
        after_bad_edit_args.path, "locked.txt",
        "fs.read after rejected edit path"
    );
    let HostToolOutput::FsRead(after_bad_edit_output) = host_output(&events[13].event) else {
        panic!("fourteenth event must be the fs.read result after the rejected edit");
    };
    assert_eq!(
        after_bad_edit_output.content, "v2\n",
        "logged file content is unchanged after the rejected edit"
    );
    let HostToolCall::FsEdit(good_edit_args) = host_call(&events[14].event) else {
        panic!("fifteenth event must be the guarded fs.edit call");
    };
    assert_eq!(
        good_edit_args.expected_sha256.map(|digest| digest.to_hex()),
        Some(v2_sha.clone()),
        "guarded edit carries the current digest"
    );
    let HostToolOutput::FsEdit(good_edit_output) = host_output(&events[15].event) else {
        panic!("sixteenth event must be the guarded fs.edit result");
    };
    assert_eq!(
        good_edit_output.replacements, 1,
        "logged guarded edit replacements"
    );
    assert_eq!(
        good_edit_output.sha256.to_hex(),
        v3_sha,
        "logged guarded edit digest"
    );
    let HostToolCall::FsWrite(missing_write) = host_call(&events[16].event) else {
        panic!("seventeenth event must be the missing-file fs.write call");
    };
    assert_eq!(
        missing_write.expected_sha256.map(|digest| digest.to_hex()),
        Some(ZERO_DIGEST.to_owned()),
        "missing-file write carries the expected digest"
    );
    let message = validation_message(host_error(&events[17].event));
    assert!(
        message.contains("does not exist"),
        "logged missing-file mismatch: {message}"
    );
    assert_balanced_host_calls(&events);
    harness.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn e2_fs_edit_multi_hunk_batch_is_atomic_and_reports_diff() {
    let harness = ToolHarness::new(PermissionMode::WorkspaceWrite, Vec::new()).await;
    write_text(&harness.workspace, "multi.txt", "one\ntwo\nthree\nfour\n");
    write_text(&harness.workspace, "rollback.txt", "one\ntwo\n");
    let program = r##"rollback_err = ""
try:
    await tools.fs.edit(path="rollback.txt", edits=[
        {"old_string": "one", "new_string": "ONE"},
        {"old_string": "absent", "new_string": "X"},
    ])
except Exception as err:
    rollback_err = str(err)
batch = await tools.fs.edit(path="multi.txt", edits=[
    {"old_string": "one", "new_string": "ONE"},
    {"old_string": "three", "new_string": "THREE"},
    {"old_string": "two", "new_string": "TWO"},
])
[rollback_err, batch["replacements"], batch["first_changed_line"], batch["diff"], batch["sha256"]]
"##;
    let items = harness.run_list(program).await;
    assert_eq!(items.len(), 5, "multi-hunk program returns five values");
    let rollback_record = parse_tool_error(text(&items[0]));
    assert_eq!(
        rollback_record["code"],
        json!("VALIDATION"),
        "failed multi-hunk wire code"
    );
    let rollback_message = rollback_record["message"].as_str().unwrap();
    assert!(
        rollback_message.contains("edits[1]"),
        "multi-hunk error names the failing hunk: {rollback_message}"
    );
    assert!(
        rollback_message.contains("not found"),
        "multi-hunk error reports the zero match: {rollback_message}"
    );
    assert_eq!(
        read_text(&harness.workspace, "rollback.txt"),
        "one\ntwo\n",
        "failed multi-hunk batch leaves the file untouched"
    );
    assert_no_temp_files(&harness.workspace);
    assert_eq!(integer(&items[1]), 3, "multi-hunk replacement count");
    assert_eq!(integer(&items[2]), 1, "multi-hunk first_changed_line");
    let diff = text(&items[3]);
    for expected in ["-one", "+ONE", "-three", "+THREE", "-two", "+TWO"] {
        assert!(
            diff.contains(expected),
            "multi-hunk diff missing {expected}: {diff}"
        );
    }
    let expected_sha = Sha256Digest::from_bytes(b"ONE\nTWO\nTHREE\nfour\n").to_hex();
    assert_eq!(text(&items[4]), expected_sha.as_str(), "multi-hunk digest");
    assert_eq!(
        read_text(&harness.workspace, "multi.txt"),
        "ONE\nTWO\nTHREE\nfour\n",
        "successful multi-hunk batch applies every hunk"
    );
    assert_no_temp_files(&harness.workspace);

    let events = harness.events();
    assert_eq!(
        event_types(&events),
        "tool/call,tool/result,tool/call,tool/result",
        "events.jsonl records both multi-hunk edit calls"
    );
    let message = validation_message(host_error(&events[1].event));
    assert!(
        message.contains("edits[1]"),
        "logged multi-hunk error names the hunk: {message}"
    );
    let HostToolOutput::FsEdit(batch_output) = host_output(&events[3].event) else {
        panic!("fourth event must be the multi-hunk fs.edit result");
    };
    assert_eq!(
        batch_output.replacements, 3,
        "logged multi-hunk replacements"
    );
    assert_eq!(
        batch_output.first_changed_line,
        Some(1),
        "logged multi-hunk first_changed_line"
    );
    assert!(
        batch_output.diff.contains("+THREE"),
        "logged multi-hunk diff: {}",
        batch_output.diff
    );
    assert_balanced_host_calls(&events);
    harness.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn e2_fs_edit_reports_multi_match_near_miss_noop_and_unified_diff() {
    let harness = ToolHarness::new(PermissionMode::WorkspaceWrite, Vec::new()).await;
    write_text(&harness.workspace, "dups.txt", "a\nx\nb\nx\nc\nx\n");
    write_text(&harness.workspace, "crlf.txt", "alpha\r\nbeta\r\ngamma\r\n");
    write_text(
        &harness.workspace,
        "ws.txt",
        "fn main() {\n    let x = 1;\n}\n",
    );
    write_text(&harness.workspace, "lines.txt", "line1\nline2\nline3\n");
    let program = r##"multi_err = ""
try:
    await tools.fs.edit(path="dups.txt", old_string="x", new_string="y")
except Exception as err:
    multi_err = str(err)
after_failed = await tools.fs.read(path="dups.txt")
replaced = await tools.fs.edit(path="dups.txt", old_string="x", new_string="y", replace_all=True)
crlf_err = ""
try:
    await tools.fs.edit(path="crlf.txt", old_string="beta\ngamma", new_string="X")
except Exception as err:
    crlf_err = str(err)
ws_err = ""
try:
    await tools.fs.edit(path="ws.txt", old_string="fn main() {\n  let x = 1;\n}", new_string="X")
except Exception as err:
    ws_err = str(err)
noop_err = ""
try:
    await tools.fs.edit(path="lines.txt", old_string="line2", new_string="line2")
except Exception as err:
    noop_err = str(err)
empty_err = ""
try:
    await tools.fs.edit(path="lines.txt", old_string="", new_string="X")
except Exception as err:
    empty_err = str(err)
both_err = ""
try:
    await tools.fs.edit(path="lines.txt", old_string="line2", new_string="LINE2", edits=[{"old_string": "line1", "new_string": "LINE1"}])
except Exception as err:
    both_err = str(err)
single = await tools.fs.edit(path="lines.txt", old_string="line2", new_string="LINE2")
[multi_err, after_failed["content"], replaced["replacements"], crlf_err, ws_err, noop_err, empty_err, both_err, single["replacements"], single["first_changed_line"], single["diff"], single["sha256"]]
"##;
    let items = harness.run_list(program).await;
    assert_eq!(
        items.len(),
        12,
        "edit diagnostics program returns twelve values"
    );
    let multi_record = parse_tool_error(text(&items[0]));
    assert_eq!(
        multi_record["code"],
        json!("VALIDATION"),
        "multi-match wire code"
    );
    let multi_message = multi_record["message"].as_str().unwrap();
    assert!(
        multi_message.contains("3 times at lines 2, 4, 6"),
        "multi-match names exact line numbers: {multi_message}"
    );
    assert!(
        multi_message.contains("replace_all=true"),
        "multi-match suggests replace_all: {multi_message}"
    );
    assert_eq!(
        text(&items[1]),
        "a\nx\nb\nx\nc\nx\n",
        "multi-match failure leaves the file unchanged"
    );
    assert_eq!(integer(&items[2]), 3, "replace_all replacement count");
    assert_eq!(
        read_text(&harness.workspace, "dups.txt"),
        "a\ny\nb\ny\nc\ny\n",
        "replace_all updates every match"
    );
    let crlf_record = parse_tool_error(text(&items[3]));
    let crlf_message = crlf_record["message"].as_str().unwrap();
    assert!(
        crlf_message.contains("CRLF line endings"),
        "CRLF near-miss is named: {crlf_message}"
    );
    assert!(
        crlf_message.contains("line 2"),
        "CRLF near-miss reports the line: {crlf_message}"
    );
    assert!(
        crlf_message.contains("2: beta") && crlf_message.contains("3: gamma"),
        "CRLF near-miss shows actual context: {crlf_message}"
    );
    assert_eq!(
        read_text(&harness.workspace, "crlf.txt"),
        "alpha\r\nbeta\r\ngamma\r\n",
        "CRLF near-miss never mutates the file"
    );
    let ws_record = parse_tool_error(text(&items[4]));
    let ws_message = ws_record["message"].as_str().unwrap();
    assert!(
        ws_message.contains("whitespace"),
        "whitespace near-miss is named: {ws_message}"
    );
    assert!(
        ws_message.contains("line 1"),
        "whitespace near-miss reports the line: {ws_message}"
    );
    assert!(
        ws_message.contains("2:     let x = 1;"),
        "whitespace near-miss shows actual context: {ws_message}"
    );
    assert_eq!(
        read_text(&harness.workspace, "ws.txt"),
        "fn main() {\n    let x = 1;\n}\n",
        "whitespace near-miss never mutates the file"
    );
    let noop_message = parse_tool_error(text(&items[5]))["message"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(
        noop_message.contains("no-op"),
        "no-op rejection: {noop_message}"
    );
    let empty_message = parse_tool_error(text(&items[6]))["message"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(
        empty_message.contains("must not be empty"),
        "empty old_string rejection: {empty_message}"
    );
    let both_message = parse_tool_error(text(&items[7]))["message"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(
        both_message.contains("not both"),
        "mixed single/batch rejection: {both_message}"
    );
    assert_eq!(
        read_text(&harness.workspace, "lines.txt"),
        "line1\nLINE2\nline3\n",
        "only the final valid edit changes lines.txt"
    );
    assert_eq!(integer(&items[8]), 1, "single edit replacement count");
    assert_eq!(integer(&items[9]), 2, "single edit first_changed_line");
    let diff = text(&items[10]);
    assert!(diff.contains("--- a/lines.txt"), "edit diff header: {diff}");
    assert!(diff.contains("+++ b/lines.txt"), "edit diff target: {diff}");
    assert!(
        diff.contains("-line2"),
        "edit diff removes the old line: {diff}"
    );
    assert!(
        diff.contains("+LINE2"),
        "edit diff adds the new line: {diff}"
    );
    let expected_sha = Sha256Digest::from_bytes(b"line1\nLINE2\nline3\n").to_hex();
    assert_eq!(
        text(&items[11]),
        expected_sha.as_str(),
        "single edit digest"
    );
    assert_no_temp_files(&harness.workspace);

    let events = harness.events();
    assert_eq!(
        event_types(&events),
        "tool/call,tool/result,tool/call,tool/result,tool/call,tool/result,tool/call,tool/result,tool/call,tool/result,tool/call,tool/result,tool/call,tool/result,tool/call,tool/result,tool/call,tool/result",
        "events.jsonl records nine fs.edit/fs.read call/result pairs"
    );
    let multi_message = validation_message(host_error(&events[1].event));
    assert!(
        multi_message.contains("lines 2, 4, 6"),
        "logged multi-match line numbers: {multi_message}"
    );
    let HostToolCall::FsRead(read_args) = host_call(&events[2].event) else {
        panic!("third event must be the fs.read call after the failed multi-match edit");
    };
    assert_eq!(
        read_args.path, "dups.txt",
        "fs.read path after failed multi-match edit"
    );
    let HostToolOutput::FsRead(read_output) = host_output(&events[3].event) else {
        panic!("fourth event must be the fs.read result after the failed multi-match edit");
    };
    assert_eq!(
        read_output.content, "a\nx\nb\nx\nc\nx\n",
        "logged file content is unchanged after the failed multi-match edit"
    );
    let HostToolOutput::FsEdit(replaced_output) = host_output(&events[5].event) else {
        panic!("sixth event must be the replace_all fs.edit result");
    };
    assert_eq!(
        replaced_output.replacements, 3,
        "logged replace_all replacements"
    );
    let crlf_message = validation_message(host_error(&events[7].event));
    assert!(
        crlf_message.contains("CRLF line endings"),
        "logged CRLF near-miss: {crlf_message}"
    );
    let ws_message = validation_message(host_error(&events[9].event));
    assert!(
        ws_message.contains("whitespace"),
        "logged whitespace near-miss: {ws_message}"
    );
    let noop_message = validation_message(host_error(&events[11].event));
    assert!(
        noop_message.contains("no-op"),
        "logged no-op rejection: {noop_message}"
    );
    let empty_message = validation_message(host_error(&events[13].event));
    assert!(
        empty_message.contains("must not be empty"),
        "logged empty old_string rejection: {empty_message}"
    );
    let both_message = validation_message(host_error(&events[15].event));
    assert!(
        both_message.contains("not both"),
        "logged mixed single/batch rejection: {both_message}"
    );
    let HostToolOutput::FsEdit(single_output) = host_output(&events[17].event) else {
        panic!("eighteenth event must be the single fs.edit result");
    };
    assert_eq!(
        single_output.replacements, 1,
        "logged single edit replacements"
    );
    assert_eq!(
        single_output.first_changed_line,
        Some(2),
        "logged single edit first_changed_line"
    );
    assert!(
        single_output.diff.contains("+LINE2"),
        "logged single edit diff: {}",
        single_output.diff
    );
    assert_balanced_host_calls(&events);
    harness.shutdown().await;
}

fn setup_ignore_fixture(root: &Path) {
    write_text(root, ".git/config", "git config\n");
    write_text(root, ".git/ignored-in-git.txt", "needle in git\n");
    write_text(root, ".github/workflows/ci.yml", "name: ci\nneedle\n");
    write_text(root, ".gitignore", "target/\n*.log\n!important.log\n");
    write_text(root, "target/debug/app.txt", "needle in target\n");
    write_text(root, "nested/.gitignore", "generated/\n");
    write_text(root, "nested/generated/x.rs", "needle generated\n");
    write_text(root, "nested/keep.rs", "needle nested\n");
    write_text(root, "src/main.rs", "fn main() {\n    // needle\n}\n");
    write_text(root, "root.rs", "needle root\n");
    write_text(root, "logs/app.log", "needle log\n");
    write_text(root, "logs/important.log", "needle important\n");
    write_text(root, ".hidden", "needle hidden\n");
    write_bytes(root, "binary.bin", b"needle\0binary");
    write_bytes(root, "invalid-utf8.txt", b"needle \xff\xfe");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn e3_fs_glob_and_grep_honor_dotfiles_gitignore_negation_and_git_prune() {
    let harness = ToolHarness::new(PermissionMode::WorkspaceWrite, Vec::new()).await;
    setup_ignore_fixture(&harness.workspace);
    let program = r##"glob_default = await tools.fs.glob(pattern="**/*")
glob_ignored = await tools.fs.glob(pattern="**/*", include_ignored=True)
grep_default = await tools.fs.grep(pattern="needle")
grep_ignored = await tools.fs.grep(pattern="needle", include_ignored=True)
[
    glob_default["paths"], glob_default["truncated"],
    glob_ignored["paths"], glob_ignored["truncated"],
    grep_default["matches"], grep_default["truncated"],
    grep_ignored["matches"], grep_ignored["truncated"],
]
"##;
    let items = harness.run_list(program).await;
    assert_eq!(items.len(), 8, "glob/grep program returns eight values");
    let expected_default: Vec<String> = [
        ".github/workflows/ci.yml",
        ".gitignore",
        ".hidden",
        "binary.bin",
        "invalid-utf8.txt",
        "logs/important.log",
        "nested/.gitignore",
        "nested/keep.rs",
        "root.rs",
        "src/main.rs",
    ]
    .into_iter()
    .map(str::to_owned)
    .collect();
    let expected_ignored: Vec<String> = [
        ".github/workflows/ci.yml",
        ".gitignore",
        ".hidden",
        "binary.bin",
        "invalid-utf8.txt",
        "logs/app.log",
        "logs/important.log",
        "nested/.gitignore",
        "nested/generated/x.rs",
        "nested/keep.rs",
        "root.rs",
        "src/main.rs",
        "target/debug/app.txt",
    ]
    .into_iter()
    .map(str::to_owned)
    .collect();
    assert_eq!(
        str_list(&items[0]),
        expected_default,
        "fs.glob default includes non-ignored dotfiles and prunes .git and ignored paths"
    );
    assert!(!boolean(&items[1]), "default glob is not truncated");
    assert_eq!(
        str_list(&items[2]),
        expected_ignored,
        "include_ignored adds ignored files while still pruning .git"
    );
    assert!(!boolean(&items[3]), "include_ignored glob is not truncated");
    let expected_matches: Vec<(String, u64, String)> = vec![
        (
            ".github/workflows/ci.yml".to_owned(),
            2,
            "needle".to_owned(),
        ),
        (".hidden".to_owned(), 1, "needle hidden".to_owned()),
        (
            "logs/important.log".to_owned(),
            1,
            "needle important".to_owned(),
        ),
        ("nested/keep.rs".to_owned(), 1, "needle nested".to_owned()),
        ("root.rs".to_owned(), 1, "needle root".to_owned()),
        ("src/main.rs".to_owned(), 2, "    // needle".to_owned()),
    ];
    assert_eq!(
        grep_matches(&items[4]),
        expected_matches,
        "fs.grep default matches non-ignored dotfiles, honors negation, and skips binary files"
    );
    assert!(!boolean(&items[5]), "default grep is not truncated");
    let ignored_matches = grep_matches(&items[6]);
    let ignored_paths: Vec<String> = ignored_matches
        .iter()
        .map(|(path, _, _)| path.clone())
        .collect();
    for expected in [
        "logs/app.log",
        "nested/generated/x.rs",
        "target/debug/app.txt",
    ] {
        assert!(
            ignored_paths.iter().any(|path| path == expected),
            "include_ignored grep must include {expected}"
        );
    }
    assert!(
        !ignored_paths.iter().any(|path| path.starts_with(".git/")),
        "include_ignored grep still prunes .git"
    );
    assert!(
        !ignored_paths
            .iter()
            .any(|path| path == "binary.bin" || path == "invalid-utf8.txt"),
        "grep skips binary and invalid UTF-8 files instead of failing"
    );
    assert!(!boolean(&items[7]), "include_ignored grep is not truncated");

    let events = harness.events();
    assert_eq!(
        event_types(&events),
        "tool/call,tool/result,tool/call,tool/result,tool/call,tool/result,tool/call,tool/result",
        "events.jsonl records glob and grep call/result pairs"
    );
    let HostToolCall::FsGlob(glob_args) = host_call(&events[0].event) else {
        panic!("first event must be the fs.glob call");
    };
    assert_eq!(glob_args.pattern, "**/*", "fs.glob pattern");
    assert_eq!(glob_args.path, None, "fs.glob default path");
    assert_eq!(
        glob_args.include_ignored, None,
        "fs.glob default ignore mode"
    );
    let HostToolOutput::FsGlob(glob_output) = host_output(&events[1].event) else {
        panic!("second event must be the fs.glob result");
    };
    assert_eq!(
        glob_output.paths, expected_default,
        "logged default glob paths"
    );
    assert!(!glob_output.truncated, "logged default glob not truncated");
    let HostToolCall::FsGlob(ignored_glob_args) = host_call(&events[2].event) else {
        panic!("third event must be the include_ignored fs.glob call");
    };
    assert_eq!(
        ignored_glob_args.include_ignored,
        Some(true),
        "fs.glob include_ignored argument"
    );
    let HostToolOutput::FsGlob(ignored_glob_output) = host_output(&events[3].event) else {
        panic!("fourth event must be the include_ignored fs.glob result");
    };
    assert_eq!(
        ignored_glob_output.paths, expected_ignored,
        "logged include_ignored glob paths"
    );
    let HostToolCall::FsGrep(grep_args) = host_call(&events[4].event) else {
        panic!("fifth event must be the fs.grep call");
    };
    assert_eq!(grep_args.pattern, "needle", "fs.grep pattern");
    assert_eq!(
        grep_args.include_ignored, None,
        "fs.grep default ignore mode"
    );
    let HostToolOutput::FsGrep(grep_output) = host_output(&events[5].event) else {
        panic!("sixth event must be the fs.grep result");
    };
    let logged_matches: Vec<(String, u64, String)> = grep_output
        .matches
        .iter()
        .map(|entry| (entry.path.clone(), entry.line, entry.text.clone()))
        .collect();
    assert_eq!(
        logged_matches, expected_matches,
        "logged default grep matches"
    );
    assert!(!grep_output.truncated, "logged default grep not truncated");
    let HostToolOutput::FsGrep(ignored_grep_output) = host_output(&events[7].event) else {
        panic!("eighth event must be the include_ignored fs.grep result");
    };
    let logged_ignored_paths: Vec<String> = ignored_grep_output
        .matches
        .iter()
        .map(|entry| entry.path.clone())
        .collect();
    assert_eq!(
        logged_ignored_paths, ignored_paths,
        "logged include_ignored grep paths match the program view"
    );
    assert!(
        !ignored_grep_output.truncated,
        "logged include_ignored grep not truncated"
    );
    assert_balanced_host_calls(&events);
    harness.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn e3_fs_glob_and_grep_caps_count_only_non_ignored_results() {
    let harness = ToolHarness::new(PermissionMode::WorkspaceWrite, Vec::new()).await;
    write_text(&harness.workspace, ".git/config", "git config\n");
    write_text(&harness.workspace, ".git/needle.txt", "needle in git\n");
    write_text(&harness.workspace, ".gitignore", "ignored/\n");
    for index in 0..50 {
        write_text(
            &harness.workspace,
            &format!("ignored/i{index:02}.txt"),
            "needle\n",
        );
    }
    for index in 0..1_005 {
        write_text(
            &harness.workspace,
            &format!("many/f{index:04}.txt"),
            "needle\n",
        );
    }
    let program = r##"g = await tools.fs.glob(pattern="**/*.txt")
gi = await tools.fs.glob(pattern="**/*.txt", include_ignored=True)
r = await tools.fs.grep(pattern="needle")
ri = await tools.fs.grep(pattern="needle", include_ignored=True)
rl = await tools.fs.grep(pattern="needle", limit=5)
[
    len(g["paths"]), g["truncated"], g["paths"][0], g["paths"][len(g["paths"]) - 1],
    len(gi["paths"]), gi["truncated"], gi["paths"][0],
    len(r["matches"]), r["truncated"], r["matches"][0]["path"], r["matches"][len(r["matches"]) - 1]["path"],
    len(ri["matches"]), ri["truncated"], ri["matches"][0]["path"],
    len(rl["matches"]), rl["truncated"],
]
"##;
    let items = harness.run_list(program).await;
    assert_eq!(
        items.len(),
        16,
        "cap accounting program returns sixteen values"
    );
    assert_eq!(
        integer(&items[0]),
        1_000,
        "default glob fills the 1000-path cap"
    );
    assert!(boolean(&items[1]), "default glob reports truncation");
    assert_eq!(text(&items[2]), "many/f0000.txt", "default glob first path");
    assert_eq!(
        text(&items[3]),
        "many/f0999.txt",
        "default glob last capped path"
    );
    assert_eq!(
        integer(&items[4]),
        1_000,
        "include_ignored glob fills the cap"
    );
    assert!(
        boolean(&items[5]),
        "include_ignored glob reports truncation"
    );
    assert_eq!(
        text(&items[6]),
        "ignored/i00.txt",
        "include_ignored glob first path"
    );
    assert_eq!(
        integer(&items[7]),
        200,
        "default grep fills the 200-match cap"
    );
    assert!(boolean(&items[8]), "default grep reports truncation");
    assert_eq!(text(&items[9]), "many/f0000.txt", "default grep first path");
    assert_eq!(
        text(&items[10]),
        "many/f0199.txt",
        "default grep last capped path"
    );
    assert_eq!(
        integer(&items[11]),
        200,
        "include_ignored grep fills the cap"
    );
    assert!(
        boolean(&items[12]),
        "include_ignored grep reports truncation"
    );
    assert_eq!(
        text(&items[13]),
        "ignored/i00.txt",
        "include_ignored grep first path"
    );
    assert_eq!(integer(&items[14]), 5, "grep respects the explicit limit");
    assert!(boolean(&items[15]), "limited grep reports truncation");

    let events = harness.events();
    assert_eq!(
        event_types(&events),
        "tool/call,tool/result,tool/call,tool/result,tool/call,tool/result,tool/call,tool/result,tool/call,tool/result",
        "events.jsonl records all five cap calls"
    );
    let HostToolOutput::FsGlob(glob_output) = host_output(&events[1].event) else {
        panic!("second event must be the default fs.glob result");
    };
    assert_eq!(
        glob_output.paths.len(),
        1_000,
        "logged default glob path count"
    );
    assert!(glob_output.truncated, "logged default glob truncation");
    assert_eq!(
        glob_output.paths.first().map(String::as_str),
        Some("many/f0000.txt"),
        "logged default glob first path"
    );
    assert_eq!(
        glob_output.paths.last().map(String::as_str),
        Some("many/f0999.txt"),
        "logged default glob last path"
    );
    assert!(
        glob_output
            .paths
            .iter()
            .all(|path| path.starts_with("many/")),
        "ignored files never consume the default glob cap"
    );
    let HostToolOutput::FsGlob(ignored_glob_output) = host_output(&events[3].event) else {
        panic!("fourth event must be the include_ignored fs.glob result");
    };
    assert_eq!(
        ignored_glob_output.paths.len(),
        1_000,
        "logged include_ignored glob path count"
    );
    assert!(
        ignored_glob_output.truncated,
        "logged include_ignored glob truncation"
    );
    assert_eq!(
        ignored_glob_output.paths.first().map(String::as_str),
        Some("ignored/i00.txt"),
        "logged include_ignored glob first path"
    );
    assert!(
        ignored_glob_output
            .paths
            .iter()
            .any(|path| path == "many/f0000.txt"),
        "logged include_ignored glob keeps non-ignored paths"
    );
    assert!(
        !ignored_glob_output
            .paths
            .iter()
            .any(|path| path.starts_with(".git/")),
        "include_ignored glob still prunes .git"
    );
    let HostToolOutput::FsGrep(grep_output) = host_output(&events[5].event) else {
        panic!("sixth event must be the default fs.grep result");
    };
    assert_eq!(
        grep_output.matches.len(),
        200,
        "logged default grep match count"
    );
    assert!(grep_output.truncated, "logged default grep truncation");
    assert_eq!(
        grep_output.matches.first().map(|entry| entry.path.as_str()),
        Some("many/f0000.txt"),
        "logged default grep first path"
    );
    assert_eq!(
        grep_output.matches.last().map(|entry| entry.path.as_str()),
        Some("many/f0199.txt"),
        "logged default grep last path"
    );
    assert!(
        grep_output
            .matches
            .iter()
            .all(|entry| entry.path.starts_with("many/")),
        "ignored files never consume the default grep cap"
    );
    let HostToolOutput::FsGrep(ignored_grep_output) = host_output(&events[7].event) else {
        panic!("eighth event must be the include_ignored fs.grep result");
    };
    assert_eq!(
        ignored_grep_output.matches.len(),
        200,
        "logged include_ignored grep match count"
    );
    assert!(
        ignored_grep_output.truncated,
        "logged include_ignored grep truncation"
    );
    assert_eq!(
        ignored_grep_output
            .matches
            .first()
            .map(|entry| entry.path.as_str()),
        Some("ignored/i00.txt"),
        "logged include_ignored grep first path"
    );
    assert!(
        ignored_grep_output
            .matches
            .iter()
            .any(|entry| entry.path == "many/f0000.txt"),
        "logged include_ignored grep keeps non-ignored matches"
    );
    assert!(
        !ignored_grep_output
            .matches
            .iter()
            .any(|entry| entry.path.starts_with(".git/")),
        "include_ignored grep still prunes .git"
    );
    let HostToolCall::FsGrep(limit_args) = host_call(&events[8].event) else {
        panic!("ninth event must be the limited fs.grep call");
    };
    assert_eq!(limit_args.limit, Some(5), "fs.grep explicit limit argument");
    let HostToolOutput::FsGrep(limited_output) = host_output(&events[9].event) else {
        panic!("tenth event must be the limited fs.grep result");
    };
    let limited_paths: Vec<String> = limited_output
        .matches
        .iter()
        .map(|entry| entry.path.clone())
        .collect();
    assert_eq!(
        limited_paths,
        vec![
            "many/f0000.txt".to_owned(),
            "many/f0001.txt".to_owned(),
            "many/f0002.txt".to_owned(),
            "many/f0003.txt".to_owned(),
            "many/f0004.txt".to_owned(),
        ],
        "logged limited grep paths"
    );
    assert!(limited_output.truncated, "logged limited grep truncation");
    assert_balanced_host_calls(&events);
    harness.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn e4_shell_minimal_environment_has_no_host_secrets_and_stdin_is_dev_null() {
    let harness = ToolHarness::new(PermissionMode::DangerFullAccess, Vec::new()).await;
    let started = Instant::now();
    let program = r##"env_out = await tools.shell.exec(command="env")
stdin_out = await tools.shell.exec(command="read -r answer; echo rc=$?; cat; echo done")
profile_out = await tools.shell.exec(command="shopt -q login_shell; echo $?; case $- in *i*) echo interactive;; *) echo noninteractive;; esac")
[env_out["stdout"], stdin_out["stdout"], profile_out["stdout"]]
"##;
    let items = harness.run_list(program).await;
    assert!(
        started.elapsed() < Duration::from_secs(10),
        "shell environment probes complete promptly"
    );
    assert_eq!(
        items.len(),
        3,
        "shell environment program returns three values"
    );
    let env_stdout = text(&items[0]);
    let mut shell_env = BTreeMap::new();
    for line in env_stdout.lines() {
        if let Some((name, value)) = line.split_once('=') {
            shell_env.insert(name.to_owned(), value.to_owned());
        }
    }
    assert!(!shell_env.is_empty(), "shell environment is not empty");
    let allowed = [
        "PATH",
        "HOME",
        "USER",
        "LANG",
        "TMPDIR",
        "SHELL",
        "TERM",
        "NO_COLOR",
        "PAGER",
        "GIT_PAGER",
        "GIT_EDITOR",
        "GIT_TERMINAL_PROMPT",
        "PWD",
        "SHLVL",
        "_",
    ];
    for name in shell_env.keys() {
        assert!(
            allowed.contains(&name.as_str()),
            "unexpected environment variable {name}"
        );
    }
    assert_eq!(
        shell_env.get("SHELL").map(String::as_str),
        Some("/bin/bash"),
        "SHELL is /bin/bash"
    );
    assert_eq!(
        shell_env.get("TERM").map(String::as_str),
        Some("dumb"),
        "TERM is dumb"
    );
    assert_eq!(
        shell_env.get("NO_COLOR").map(String::as_str),
        Some("1"),
        "NO_COLOR is 1"
    );
    assert_eq!(
        shell_env.get("PAGER").map(String::as_str),
        Some("cat"),
        "PAGER is cat"
    );
    assert_eq!(
        shell_env.get("GIT_PAGER").map(String::as_str),
        Some("cat"),
        "GIT_PAGER is cat"
    );
    assert_eq!(
        shell_env.get("GIT_EDITOR").map(String::as_str),
        Some("true"),
        "GIT_EDITOR is true"
    );
    assert_eq!(
        shell_env.get("GIT_TERMINAL_PROMPT").map(String::as_str),
        Some("0"),
        "GIT_TERMINAL_PROMPT is 0"
    );
    let expected_path = std::env::var("PATH").unwrap_or_else(|_| {
        "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin".to_owned()
    });
    let expected_home = std::env::var("HOME").unwrap_or_else(|_| "/".to_owned());
    let expected_user = std::env::var("USER").unwrap_or_else(|_| "user".to_owned());
    let expected_lang = std::env::var("LANG").unwrap_or_else(|_| "C.UTF-8".to_owned());
    let expected_tmpdir = std::env::var("TMPDIR").unwrap_or_else(|_| "/tmp".to_owned());
    assert_eq!(
        shell_env.get("PATH"),
        Some(&expected_path),
        "PATH comes from the host allowlist"
    );
    assert_eq!(
        shell_env.get("HOME"),
        Some(&expected_home),
        "HOME comes from the host allowlist"
    );
    assert_eq!(
        shell_env.get("USER"),
        Some(&expected_user),
        "USER comes from the host allowlist"
    );
    assert_eq!(
        shell_env.get("LANG"),
        Some(&expected_lang),
        "LANG comes from the host allowlist"
    );
    assert_eq!(
        shell_env.get("TMPDIR"),
        Some(&expected_tmpdir),
        "TMPDIR comes from the host allowlist"
    );
    for name in std::env::vars_os().map(|(name, _)| name.to_string_lossy().into_owned()) {
        assert!(
            allowed.contains(&name.as_str()) || !shell_env.contains_key(&name),
            "host environment variable {name} leaked into the shell"
        );
    }
    assert_eq!(
        text(&items[1]),
        "rc=1\ndone\n",
        "stdin is /dev/null so read fails fast and cat sees EOF"
    );
    assert_eq!(
        text(&items[2]),
        "1\nnoninteractive\n",
        "shell is non-login and non-interactive"
    );

    let events = harness.events();
    assert_eq!(
        event_types(&events),
        "tool/call,tool/result,tool/call,tool/result,tool/call,tool/result",
        "events.jsonl records three shell calls with no approvals"
    );
    let HostToolCall::ShellExec(env_args) = host_call(&events[0].event) else {
        panic!("first event must be the env shell call");
    };
    assert_eq!(env_args.command, "env", "env shell command");
    let HostToolOutput::ShellExec(env_output) = host_output(&events[1].event) else {
        panic!("second event must be the env shell result");
    };
    assert_eq!(env_output.stdout, env_stdout, "logged env stdout");
    assert_eq!(env_output.exit_code, Some(0), "logged env exit code");
    assert!(!env_output.timed_out, "logged env did not time out");
    let HostToolCall::ShellExec(stdin_args) = host_call(&events[2].event) else {
        panic!("third event must be the stdin shell call");
    };
    assert_eq!(
        stdin_args.command, "read -r answer; echo rc=$?; cat; echo done",
        "stdin shell command"
    );
    let HostToolOutput::ShellExec(stdin_output) = host_output(&events[3].event) else {
        panic!("fourth event must be the stdin shell result");
    };
    assert_eq!(
        stdin_output.stdout, "rc=1\ndone\n",
        "logged stdin shell stdout"
    );
    let HostToolOutput::ShellExec(profile_output) = host_output(&events[5].event) else {
        panic!("sixth event must be the profile shell result");
    };
    assert_eq!(
        profile_output.stdout, "1\nnoninteractive\n",
        "logged profile shell stdout"
    );
    assert_balanced_host_calls(&events);
    harness.shutdown().await;
}

#[tokio::test]
async fn e4_shell_executor_is_profile_less_and_ignores_lookup_secrets() {
    let home = tempfile::tempdir().unwrap();
    std::fs::write(
        home.path().join(".bashrc"),
        "export HARUTAL_PROFILE_MARKER=sourced\nexport HARUTAL_SECRET=sourced\n",
    )
    .unwrap();
    std::fs::write(
        home.path().join(".profile"),
        "export HARUTAL_PROFILE_MARKER=sourced\n",
    )
    .unwrap();
    let workspace = tempfile::tempdir().unwrap();
    let host_path = std::env::var("PATH").unwrap_or_else(|_| {
        "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin".to_owned()
    });
    let home_path = home.path().to_path_buf();
    let environment = ShellEnvironment::from_lookup(move |name| match name {
        "PATH" => Some(OsString::from(host_path.as_str())),
        "HOME" => Some(home_path.clone().into_os_string()),
        "USER" => Some(OsString::from("harutal-test")),
        "LANG" => Some(OsString::from("C.UTF-8")),
        "TMPDIR" => Some(OsString::from("/tmp")),
        "HARUTAL_SECRET" => Some(OsString::from("super-secret-canary")),
        _ => None,
    });
    let executor = ShellExecutor::with_environment(SecretRedactor::empty(), environment);
    let ctx = ToolContext {
        session_id: fixed_uuid(0xE9),
        workspace_root: workspace.path().to_path_buf(),
        permission_mode: PermissionMode::DangerFullAccess,
    };
    let login = executor
        .execute(
            &ctx,
            ShellExecArgs {
                command: "shopt -q login_shell; echo $?".to_owned(),
                cwd: None,
                timeout_ms: Some(10_000),
            },
            &CancelToken::new(),
        )
        .await
        .unwrap();
    assert_eq!(login.exit_code, Some(0), "login probe exits zero");
    assert_eq!(login.stdout, "1\n", "shell is not a login shell");
    let env_output = executor
        .execute(
            &ctx,
            ShellExecArgs {
                command: "env".to_owned(),
                cwd: None,
                timeout_ms: Some(10_000),
            },
            &CancelToken::new(),
        )
        .await
        .unwrap();
    assert_eq!(env_output.exit_code, Some(0), "env exits zero");
    assert!(
        !env_output.stdout.contains("super-secret-canary"),
        "lookup secret is never exported"
    );
    assert!(
        !env_output.stdout.contains("HARUTAL_SECRET"),
        "lookup secret name is never exported"
    );
    assert!(
        !env_output.stdout.contains("HARUTAL_PROFILE_MARKER"),
        "profile files are never sourced"
    );
    let expected_home = format!("HOME={}", home.path().display());
    assert!(
        env_output
            .stdout
            .lines()
            .any(|line| line == expected_home.as_str()),
        "the fake HOME is used so a sourced profile would have been observable"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn e4_shell_drains_concurrent_streams_and_cleans_progress_and_ansi() {
    let harness = ToolHarness::new(PermissionMode::DangerFullAccess, Vec::new()).await;
    let program = r##"heavy = await tools.shell.exec(command="i=0; while [ $i -lt 20000 ]; do echo out-$i; echo err-$i >&2; i=$((i+1)); done", timeout_ms=10000)
progress = await tools.shell.exec(command="printf \"10%%\\r20%%\\r100%%\\n\"")
colored = await tools.shell.exec(command="printf \"\\033[31mred\\033[0m plain\\n\"")
osc = await tools.shell.exec(command="printf \"\\033]0;window title\\007body\\n\"")
crlf = await tools.shell.exec(command="printf \"a\\r\\nb\\r\\n\"")
[
    heavy["exit_code"], heavy["timed_out"], len(heavy["stdout"]), len(heavy["stderr"]),
    heavy["stdout"][0:6], heavy["stdout"][len(heavy["stdout"]) - 10:len(heavy["stdout"])],
    heavy["stderr"][0:6], heavy["stderr"][len(heavy["stderr"]) - 10:len(heavy["stderr"])],
    progress["stdout"], colored["stdout"], osc["stdout"], crlf["stdout"],
]
"##;
    let items = harness.run_list(program).await;
    assert_eq!(
        items.len(),
        12,
        "shell cleaning program returns twelve values"
    );
    let expected_out: String = (0..20_000).map(|value| format!("out-{value}\n")).collect();
    let expected_err: String = (0..20_000).map(|value| format!("err-{value}\n")).collect();
    assert_eq!(integer(&items[0]), 0, "heavy stream exit code");
    assert!(!boolean(&items[1]), "heavy stream did not time out");
    assert_eq!(
        integer(&items[2]),
        i64::try_from(expected_out.len()).unwrap(),
        "heavy stdout length"
    );
    assert_eq!(
        integer(&items[3]),
        i64::try_from(expected_err.len()).unwrap(),
        "heavy stderr length"
    );
    assert_eq!(text(&items[4]), "out-0\n", "heavy stdout prefix");
    assert_eq!(text(&items[5]), "out-19999\n", "heavy stdout suffix");
    assert_eq!(text(&items[6]), "err-0\n", "heavy stderr prefix");
    assert_eq!(text(&items[7]), "err-19999\n", "heavy stderr suffix");
    assert_eq!(
        text(&items[8]),
        "100%\n",
        "carriage-return progress collapses to the last frame"
    );
    assert_eq!(
        text(&items[9]),
        "red plain\n",
        "ANSI SGR sequences are stripped"
    );
    assert_eq!(
        text(&items[10]),
        "body\n",
        "ANSI OSC sequences are stripped"
    );
    assert_eq!(text(&items[11]), "a\nb\n", "CRLF becomes LF");

    let events = harness.events();
    assert_eq!(
        event_types(&events),
        "tool/call,tool/result,tool/call,tool/result,tool/call,tool/result,tool/call,tool/result,tool/call,tool/result",
        "events.jsonl records five shell cleaning calls"
    );
    let HostToolCall::ShellExec(heavy_args) = host_call(&events[0].event) else {
        panic!("first event must be the heavy shell call");
    };
    assert_eq!(
        heavy_args.command,
        "i=0; while [ $i -lt 20000 ]; do echo out-$i; echo err-$i >&2; i=$((i+1)); done",
        "heavy shell command"
    );
    assert_eq!(heavy_args.timeout_ms, Some(10_000), "heavy shell timeout");
    let HostToolOutput::ShellExec(heavy_output) = host_output(&events[1].event) else {
        panic!("second event must be the heavy shell result");
    };
    assert_eq!(heavy_output.exit_code, Some(0), "logged heavy exit code");
    assert!(!heavy_output.timed_out, "logged heavy did not time out");
    assert_eq!(
        heavy_output.stdout, expected_out,
        "logged heavy stdout is complete"
    );
    assert_eq!(
        heavy_output.stderr, expected_err,
        "logged heavy stderr is complete"
    );
    let HostToolOutput::ShellExec(progress_output) = host_output(&events[3].event) else {
        panic!("fourth event must be the progress shell result");
    };
    assert_eq!(progress_output.stdout, "100%\n", "logged progress stdout");
    let HostToolOutput::ShellExec(colored_output) = host_output(&events[5].event) else {
        panic!("sixth event must be the colored shell result");
    };
    assert_eq!(
        colored_output.stdout, "red plain\n",
        "logged colored stdout"
    );
    let HostToolOutput::ShellExec(osc_output) = host_output(&events[7].event) else {
        panic!("eighth event must be the OSC shell result");
    };
    assert_eq!(osc_output.stdout, "body\n", "logged OSC stdout");
    let HostToolOutput::ShellExec(crlf_output) = host_output(&events[9].event) else {
        panic!("tenth event must be the CRLF shell result");
    };
    assert_eq!(crlf_output.stdout, "a\nb\n", "logged CRLF stdout");
    assert_balanced_host_calls(&events);
    harness.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn e4_shell_truncates_one_mib_output_one_third_head_two_thirds_tail() {
    let harness = ToolHarness::new(PermissionMode::DangerFullAccess, Vec::new()).await;
    let program = r##"out = await tools.shell.exec(command="seq 1 250000", timeout_ms=20000)
[
    out["exit_code"], out["timed_out"], len(out["stdout"]),
    out["stdout"][0:8], out["stdout"][len(out["stdout"]) - 8:len(out["stdout"])],
]
"##;
    let items = harness.run_list(program).await;
    assert_eq!(items.len(), 5, "truncation program returns five values");
    let events = harness.events();
    assert_eq!(
        event_types(&events),
        "tool/call,tool/result",
        "events.jsonl records the truncation shell call"
    );
    let HostToolCall::ShellExec(args) = host_call(&events[0].event) else {
        panic!("first event must be the seq shell call");
    };
    assert_eq!(args.command, "seq 1 250000", "seq shell command");
    assert_eq!(args.timeout_ms, Some(20_000), "seq shell timeout");
    let HostToolOutput::ShellExec(output) = host_output(&events[1].event) else {
        panic!("second event must be the seq shell result");
    };
    assert_eq!(output.exit_code, Some(0), "logged seq exit code");
    assert!(!output.timed_out, "logged seq did not time out");
    assert_eq!(output.stderr, "", "logged seq stderr is empty");
    let original: String = (1..=250_000u64).map(|value| format!("{value}\n")).collect();
    assert!(
        original.len() > SHELL_OUTPUT_CAP_BYTES,
        "seq output exceeds the 1 MiB shell cap"
    );
    assert!(
        output.stdout.len() <= SHELL_OUTPUT_CAP_BYTES,
        "shell stdout fits the 1 MiB cap"
    );
    let (omitted_lines, omitted_bytes, head, tail) = parse_marker(&output.stdout);
    assert!(head.ends_with('\n'), "head ends on a line boundary");
    assert!(original.starts_with(head), "head is the exact prefix");
    assert!(original.ends_with(tail), "tail is the exact suffix");
    assert_eq!(
        omitted_bytes,
        original.len() - head.len() - tail.len(),
        "exact omitted byte count"
    );
    assert_eq!(
        omitted_lines,
        250_000 - head.lines().count() - tail.lines().count(),
        "exact omitted line count"
    );
    assert!(tail.len() > head.len(), "2/3 tail is larger than 1/3 head");
    let marker_start = output.stdout.find("[truncated: ").unwrap();
    assert!(
        output.stdout[..marker_start].ends_with('\n'),
        "marker follows a complete line"
    );
    let marker_end = marker_start + output.stdout[marker_start..].find(']').unwrap() + 1;
    assert!(
        output.stdout[marker_end..].starts_with('\n'),
        "marker ends on its own line before the tail"
    );
    assert_eq!(integer(&items[0]), 0, "program seq exit code");
    assert!(!boolean(&items[1]), "program seq did not time out");
    assert_eq!(
        integer(&items[2]),
        i64::try_from(output.stdout.len()).unwrap(),
        "program sees the truncated length"
    );
    assert_eq!(
        text(&items[3]),
        &output.stdout[..8],
        "program sees the head prefix"
    );
    assert_eq!(
        text(&items[4]),
        &output.stdout[output.stdout.len() - 8..],
        "program sees the tail suffix"
    );
    assert_balanced_host_calls(&events);
    harness.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn e4_shell_timeout_returns_partial_output_and_kills_grandchildren() {
    let harness = ToolHarness::new(
        PermissionMode::WorkspaceWrite,
        vec![ApprovalOutcome::Decided(ApprovalDecision::Once)],
    )
    .await;
    let program = r##"out = await tools.shell.exec(command="echo before; echo $$ > shell.pid; sleep 60 & echo $! > grandchild.pid; sleep 60; echo after", timeout_ms=300)
[str(out["exit_code"]), out["timed_out"], out["stdout"], out["stderr"]]
"##;
    let started = Instant::now();
    let items = harness.run_list(program).await;
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "timeout returns promptly: {:?}",
        started.elapsed()
    );
    assert_eq!(text(&items[0]), "None", "timed-out exit_code is None");
    assert!(boolean(&items[1]), "timed_out is set");
    assert_eq!(text(&items[2]), "before\n", "partial stdout is preserved");
    assert_eq!(text(&items[3]), "", "stderr is empty");
    let shell_pid = std::fs::read_to_string(harness.workspace.join("shell.pid"))
        .unwrap()
        .trim()
        .parse::<u32>()
        .unwrap();
    let grandchild_pid = std::fs::read_to_string(harness.workspace.join("grandchild.pid"))
        .unwrap()
        .trim()
        .parse::<u32>()
        .unwrap();
    assert!(
        wait_process_gone(shell_pid, Duration::from_secs(10)).await,
        "shell process {shell_pid} must not survive the timeout"
    );
    assert!(
        wait_process_gone(grandchild_pid, Duration::from_secs(10)).await,
        "grandchild process {grandchild_pid} must not survive the timeout"
    );
    assert!(
        wait_process_group_gone(shell_pid, Duration::from_secs(10)).await,
        "shell process group {shell_pid} must be empty after the timeout"
    );
    let events = harness.events();
    assert_eq!(
        event_types(&events),
        "approval/requested,approval/decided,tool/call,tool/result",
        "events.jsonl records approval and the timed-out shell result"
    );
    let SessionGrantKey::ShellExec {
        command,
        resolved_cwd,
    } = approval_grant_key(&events[0].event)
    else {
        panic!("first event must be the shell approval request");
    };
    assert_eq!(
        command,
        "echo before; echo $$ > shell.pid; sleep 60 & echo $! > grandchild.pid; sleep 60; echo after",
        "approval grant command"
    );
    assert_eq!(
        resolved_cwd, &harness.canonical_workspace,
        "approval grant resolved cwd"
    );
    assert_eq!(
        approval_decision(&events[1].event),
        (ApprovalDecision::Once, ApprovalActor::User),
        "approval decision"
    );
    let HostToolCall::ShellExec(args) = host_call(&events[2].event) else {
        panic!("third event must be the shell tool call");
    };
    assert_eq!(args.timeout_ms, Some(300), "timed-out shell timeout");
    let HostToolOutput::ShellExec(output) = host_output(&events[3].event) else {
        panic!("fourth event must be the timed-out shell result");
    };
    assert_eq!(output.exit_code, None, "logged timed-out exit_code");
    assert!(output.timed_out, "logged timed_out flag");
    assert_eq!(output.stdout, "before\n", "logged partial stdout");
    assert_eq!(output.stderr, "", "logged stderr");
    assert_balanced_host_calls(&events);
    harness.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn e5_exact_call_approval_reprompts_on_changed_arguments() {
    let harness = ToolHarness::new(
        PermissionMode::WorkspaceWrite,
        vec![
            ApprovalOutcome::Decided(ApprovalDecision::Session),
            ApprovalOutcome::Decided(ApprovalDecision::Once),
            ApprovalOutcome::Decided(ApprovalDecision::Once),
            ApprovalOutcome::Decided(ApprovalDecision::Once),
        ],
    )
    .await;
    write_text(&harness.workspace, "sub/placeholder.txt", "x\n");
    let program = r##"one = await tools.shell.exec(command="printf one")
two = await tools.shell.exec(command="printf two")
again = await tools.shell.exec(command="printf one")
sub = await tools.shell.exec(command="printf one", cwd="sub")
[one["stdout"], two["stdout"], again["stdout"], sub["stdout"]]
"##;
    let items = harness.run_list(program).await;
    assert_eq!(items.len(), 4, "grant program returns four values");
    assert_eq!(text(&items[0]), "one", "first approved shell stdout");
    assert_eq!(text(&items[1]), "two", "changed-args shell stdout");
    assert_eq!(text(&items[2]), "one", "session-grant shell stdout");
    assert_eq!(text(&items[3]), "one", "changed-cwd shell stdout");
    let prompts = harness.approvals.prompts();
    assert_eq!(prompts.len(), 3, "changed command and cwd each re-prompt");
    let HostToolCall::ShellExec(first_prompt) = &prompts[0].call else {
        panic!("first prompt must carry the shell call");
    };
    assert_eq!(first_prompt.command, "printf one", "first prompt command");
    assert_eq!(first_prompt.cwd, None, "first prompt cwd");
    let HostToolCall::ShellExec(second_prompt) = &prompts[1].call else {
        panic!("second prompt must carry the shell call");
    };
    assert_eq!(second_prompt.command, "printf two", "second prompt command");
    assert_eq!(second_prompt.cwd, None, "second prompt cwd");
    let HostToolCall::ShellExec(third_prompt) = &prompts[2].call else {
        panic!("third prompt must carry the shell call");
    };
    assert_eq!(third_prompt.command, "printf one", "third prompt command");
    assert_eq!(third_prompt.cwd.as_deref(), Some("sub"), "third prompt cwd");
    assert_eq!(
        harness.pipeline.grant_count(),
        1,
        "only the session grant is stored"
    );
    let events = harness.events();
    assert_eq!(
        event_types(&events),
        "approval/requested,approval/decided,tool/call,tool/result,approval/requested,approval/decided,tool/call,tool/result,tool/call,tool/result,approval/requested,approval/decided,tool/call,tool/result",
        "grant hit skips approval while changed arguments re-prompt"
    );
    let SessionGrantKey::ShellExec {
        command,
        resolved_cwd,
    } = approval_grant_key(&events[0].event)
    else {
        panic!("first event must be the shell approval request");
    };
    assert_eq!(command, "printf one", "first approval grant command");
    assert_eq!(
        resolved_cwd, &harness.canonical_workspace,
        "first approval grant cwd"
    );
    assert_eq!(
        approval_decision(&events[1].event),
        (ApprovalDecision::Session, ApprovalActor::User),
        "first approval decision"
    );
    let HostToolCall::ShellExec(first_call) = host_call(&events[2].event) else {
        panic!("third event must be the first shell call");
    };
    assert_eq!(first_call.command, "printf one", "first shell call command");
    let SessionGrantKey::ShellExec { command, .. } = approval_grant_key(&events[4].event) else {
        panic!("fifth event must be the second shell approval request");
    };
    assert_eq!(command, "printf two", "second approval grant command");
    assert_eq!(
        approval_decision(&events[5].event),
        (ApprovalDecision::Once, ApprovalActor::User),
        "second approval decision"
    );
    let HostToolOutput::ShellExec(second_output) = host_output(&events[7].event) else {
        panic!("eighth event must be the second shell result");
    };
    assert_eq!(second_output.stdout, "two", "second shell stdout");
    let HostToolCall::ShellExec(grant_call) = host_call(&events[8].event) else {
        panic!("ninth event must be the grant-hit shell call");
    };
    assert_eq!(grant_call.command, "printf one", "grant-hit shell command");
    let HostToolOutput::ShellExec(grant_output) = host_output(&events[9].event) else {
        panic!("tenth event must be the grant-hit shell result");
    };
    assert_eq!(grant_output.stdout, "one", "grant-hit shell stdout");
    let SessionGrantKey::ShellExec {
        command,
        resolved_cwd,
    } = approval_grant_key(&events[10].event)
    else {
        panic!("eleventh event must be the changed-cwd approval request");
    };
    assert_eq!(command, "printf one", "changed-cwd approval command");
    let sub_cwd = harness.canonical_workspace.join("sub");
    assert_eq!(
        resolved_cwd, &sub_cwd,
        "changed-cwd approval key uses the resolved subdirectory"
    );
    assert_eq!(
        approval_decision(&events[11].event),
        (ApprovalDecision::Once, ApprovalActor::User),
        "changed-cwd approval decision"
    );
    let HostToolCall::ShellExec(sub_call) = host_call(&events[12].event) else {
        panic!("thirteenth event must be the changed-cwd shell call");
    };
    assert_eq!(sub_call.command, "printf one", "changed-cwd shell command");
    assert_eq!(
        sub_call.cwd.as_deref(),
        Some("sub"),
        "changed-cwd shell cwd"
    );
    assert_eq!(
        harness.observer.calls().len(),
        4,
        "four host calls reached the pipeline"
    );
    harness
        .pipeline
        .set_permission_mode(PermissionMode::ReadOnly);
    harness
        .pipeline
        .set_permission_mode(PermissionMode::WorkspaceWrite);
    assert_eq!(
        harness.pipeline.grant_count(),
        0,
        "mode change clears exact session grants"
    );
    let stdout = harness
        .run_string(
            r##"out = await tools.shell.exec(command="printf one")
out["stdout"]
"##,
        )
        .await;
    assert_eq!(stdout, "one", "shell still runs after grants are cleared");
    let prompts = harness.approvals.prompts();
    assert_eq!(
        prompts.len(),
        4,
        "cleared grant forces the same call to re-prompt"
    );
    let HostToolCall::ShellExec(re_prompt) = &prompts[3].call else {
        panic!("fourth prompt must carry the shell call");
    };
    assert_eq!(re_prompt.command, "printf one", "re-prompt command");
    assert_eq!(re_prompt.cwd, None, "re-prompt cwd");
    let events = harness.events();
    assert_eq!(
        event_types(&events),
        "approval/requested,approval/decided,tool/call,tool/result,approval/requested,approval/decided,tool/call,tool/result,tool/call,tool/result,approval/requested,approval/decided,tool/call,tool/result,approval/requested,approval/decided,tool/call,tool/result",
        "mode change adds a fresh approval before the final shell call"
    );
    assert_eq!(
        approval_decision(&events[15].event),
        (ApprovalDecision::Once, ApprovalActor::User),
        "re-prompt approval decision"
    );
    let HostToolOutput::ShellExec(final_output) = host_output(&events[17].event) else {
        panic!("eighteenth event must be the final shell result");
    };
    assert_eq!(final_output.stdout, "one", "final shell stdout");
    // Nested host call ids are per-program Monty indices, so balance is checked per program.
    assert_balanced_host_calls(&events[..14]);
    assert_balanced_host_calls(&events[14..]);
    harness.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn e5_stop_sigterm_to_sigkill_kills_sleep60_grandchild() {
    let harness = ToolHarness::new(
        PermissionMode::WorkspaceWrite,
        vec![ApprovalOutcome::Decided(ApprovalDecision::Once)],
    )
    .await;
    let program = r##"await tools.shell.exec(command="trap \"\" TERM; echo $$ > shell.pid; sleep 60 & echo $! > grandchild.pid; wait")
"##;
    let cancel = CancelToken::new();
    let cancel_for_task = cancel.clone();
    let runtime = Arc::clone(&harness.env.runtime);
    let host = harness.host.clone();
    let spec = RunSpec {
        program: program.to_owned(),
        cwd: harness.workspace.clone(),
        timeout: Duration::from_secs(30),
        limits: RunLimits::default(),
        state_owner: harness.env.session_id,
        memory: Default::default(),
    };
    let task = tokio::spawn(async move { runtime.run(spec, &host, cancel_for_task).await });
    let shell_pid = wait_for_pid_file(
        &harness.workspace.join("shell.pid"),
        Duration::from_secs(20),
    )
    .await;
    let grandchild_pid = wait_for_pid_file(
        &harness.workspace.join("grandchild.pid"),
        Duration::from_secs(20),
    )
    .await;
    let worker_pid = wait_for_worker_pid(&harness.env.runtime, harness.env.session_id).await;
    assert!(
        process_exists(shell_pid),
        "shell process {shell_pid} is running before Stop"
    );
    assert!(
        process_exists(grandchild_pid),
        "grandchild process {grandchild_pid} is running before Stop"
    );
    assert!(
        process_exists(worker_pid),
        "worker process {worker_pid} is running before Stop"
    );
    let stop_started = Instant::now();
    cancel.cancel();
    let outcome = tokio::time::timeout(Duration::from_secs(15), task)
        .await
        .expect("Stop must settle promptly")
        .unwrap();
    let elapsed = stop_started.elapsed();
    assert!(
        matches!(
            outcome,
            RunOutcome::Failure {
                kind: RunFailureKind::Abort,
                ..
            }
        ),
        "Stop must abort the program: {outcome:?}"
    );
    assert!(
        elapsed >= Duration::from_millis(200),
        "SIGTERM grace must elapse before SIGKILL: {elapsed:?}"
    );
    assert!(
        elapsed < Duration::from_secs(10),
        "Stop must settle promptly: {elapsed:?}"
    );
    assert!(
        wait_process_gone(worker_pid, Duration::from_secs(10)).await,
        "worker process {worker_pid} must not survive Stop"
    );
    assert!(
        wait_process_gone(shell_pid, Duration::from_secs(10)).await,
        "shell process {shell_pid} must not survive Stop"
    );
    assert!(
        wait_process_gone(grandchild_pid, Duration::from_secs(10)).await,
        "grandchild process {grandchild_pid} must not survive Stop"
    );
    assert!(
        wait_process_group_gone(shell_pid, Duration::from_secs(10)).await,
        "shell process group {shell_pid} must be empty after Stop"
    );
    assert_eq!(
        harness.env.runtime.worker_pid(harness.env.session_id),
        None,
        "worker pid is cleared after Stop"
    );
    let events = harness.events();
    assert_eq!(
        event_types(&events),
        "approval/requested,approval/decided,tool/call,tool/result,runtime/reset",
        "Stop settles the in-flight shell call and logs approval, cancelled result, and reset"
    );
    assert_eq!(
        approval_decision(&events[1].event),
        (ApprovalDecision::Once, ApprovalActor::User),
        "shell was approved before Stop"
    );
    let HostToolCall::ShellExec(args) = host_call(&events[2].event) else {
        panic!("third event must be the cancelled shell tool call");
    };
    assert_eq!(
        args.command,
        "trap \"\" TERM; echo $$ > shell.pid; sleep 60 & echo $! > grandchild.pid; wait",
        "cancelled tool call preserves the exact shell command"
    );
    match host_error(&events[3].event) {
        ToolError::Cancelled => {}
        other => panic!("stopped shell call settles as CANCELLED, got {other:?}"),
    }
    match &events[4].event {
        SessionEvent::RuntimeReset { reason } => {
            assert_eq!(*reason, ResetReason::Stop, "Stop reset reason");
        }
        other => panic!(
            "fifth event must be runtime/reset, got {}",
            other.event_type()
        ),
    }
    assert_eq!(
        harness.approvals.prompts().len(),
        1,
        "exactly one approval request"
    );
    assert_eq!(
        harness.observer.calls().len(),
        1,
        "the stopped shell call reached the pipeline once"
    );
    assert_balanced_host_calls(&events);
    harness.shutdown().await;
}
