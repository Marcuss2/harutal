//! End-to-end M3 integration tests driving the real owned `harutal-monty-worker`
//! through `MontyRuntime` and `ToolPipeline` in deterministic offline temp workspaces.

#![expect(
    clippy::unwrap_used,
    reason = "integration test helpers treat panics as assertion failures"
)]

use std::collections::VecDeque;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use harutal_agent::{
    ApprovalChannel, ApprovalOutcome, ContextBudget, EventSink, FsExecutor, FsToolHandler,
    PolicyEngine, ProgramClockPause, SecretRedactor, StepContext, ToolPipeline, ToolPipelineConfig,
};
use harutal_core::content::ProgramValue;
use harutal_core::error::{NotTextReason, ToolError};
use harutal_core::events::{
    ApprovalActor, EventEnvelope, LogRecord, ResetReason, SessionEvent, ToolCallPayload,
    ToolOutcome, ToolResultPayload,
};
use harutal_core::ids::{CallId, Seq, SessionId, StepId, TurnId};
use harutal_core::policy::{ApprovalDecision, ApprovalPrompt, PermissionMode, SessionGrantKey};
use harutal_core::tools::{
    HostToolCall, HostToolOutput, RunFailureKind, RunLimits, RunOutcome, RunSpec,
};
use harutal_core::traits::{BindingHost, CancelToken, CodeRuntime as _};
use harutal_runtime::{MontyRuntime, MontyRuntimeConfig, ResetSink};
use harutal_store::{JsonlLog, JsonlWriter, SessionDir, SessionLock};
use nix::sys::signal::killpg;
use nix::unistd::Pid;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};

const EVENTS_TS: &str = "2026-01-02T03:04:05.006Z";
const LIB_RS_INITIAL: &str = "pub fn answer() -> i32 {\n    41\n}\n";
const LIB_RS_EDITED: &str = "pub fn answer() -> i32 {\n    42\n}\n";
const MAIN_RS: &str = "fn main() {\n    println!(\"hi\");\n}\n";
const HIDDEN_RS: &str = "// hidden helper\n";
const GLOB_PATTERN: &str = "**/*.rs";
const SHELL_COMMAND: &str = "echo lines=$(grep -c 42 src/lib.rs)";

fn worker_binary() -> PathBuf {
    if let Ok(path) = std::env::var("HARUTAL_MONTY_WORKER") {
        return PathBuf::from(path);
    }
    let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    let candidate = manifest_dir.join("../../target/debug/harutal-monty-worker");
    assert!(
        candidate.is_file(),
        "owned worker binary missing at {}; run cargo build -p harutal-runtime --bin harutal-monty-worker",
        candidate.display()
    );
    std::fs::canonicalize(&candidate).unwrap_or(candidate)
}

fn create_fixture(workspace: &Path) {
    std::fs::create_dir_all(workspace.join(".git")).unwrap();
    std::fs::create_dir_all(workspace.join(".hidden")).unwrap();
    std::fs::create_dir_all(workspace.join("src")).unwrap();
    std::fs::create_dir_all(workspace.join("target")).unwrap();
    std::fs::write(
        workspace.join(".git/config"),
        "[core]\n\trepositoryformatversion = 0\n",
    )
    .unwrap();
    std::fs::write(workspace.join(".gitignore"), "target/\nignored.rs\n").unwrap();
    std::fs::write(workspace.join("src/lib.rs"), LIB_RS_INITIAL).unwrap();
    std::fs::write(workspace.join("src/main.rs"), MAIN_RS).unwrap();
    std::fs::write(workspace.join(".hidden/extra.rs"), HIDDEN_RS).unwrap();
    std::fs::write(
        workspace.join("target/generated.rs"),
        "// ignored build output\n",
    )
    .unwrap();
    std::fs::write(workspace.join("ignored.rs"), "// ignored by gitignore\n").unwrap();
    std::fs::write(workspace.join("binary.dat"), b"\x00binary\xff").unwrap();
}

fn fixed_uuid<T: DeserializeOwned>(suffix: u128) -> T {
    let text = format!("0190a5c0-0000-7000-8000-{suffix:012x}");
    serde_json::from_value(Value::String(text)).unwrap()
}

fn event_envelope(seq: u64, event: &SessionEvent) -> EventEnvelope {
    let mut value = serde_json::to_value(event).unwrap();
    let map = value.as_object_mut().unwrap();
    map.insert("seq".to_owned(), json!(seq));
    map.insert("ts".to_owned(), json!(EVENTS_TS));
    serde_json::from_value(value).unwrap()
}

struct FileSink {
    writer: Mutex<JsonlWriter>,
    errors: Mutex<Vec<String>>,
}

impl FileSink {
    fn new(writer: JsonlWriter) -> Self {
        Self {
            writer: Mutex::new(writer),
            errors: Mutex::new(Vec::new()),
        }
    }

    fn assert_clean(&self) {
        let errors = self.errors.lock().unwrap();
        assert!(errors.is_empty(), "event sink recorded errors: {errors:?}");
    }
}

impl EventSink for FileSink {
    fn append_batch(&self, events: &[SessionEvent]) -> Result<Vec<Seq>, ToolError> {
        let mut writer = self
            .writer
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let start = writer.next_seq().0;
        let envelopes: Vec<EventEnvelope> = events
            .iter()
            .enumerate()
            .map(|(index, event)| {
                let offset = u64::try_from(index).unwrap();
                event_envelope(start + offset, event)
            })
            .collect();
        writer
            .append_batch(&envelopes)
            .map_err(|error| ToolError::Io {
                message: error.to_string(),
            })
    }
}

struct SessionResetSink {
    sink: Arc<FileSink>,
}

impl ResetSink for SessionResetSink {
    fn worker_reset(&self, _session_id: SessionId, reason: ResetReason) {
        if let Err(error) = self
            .sink
            .append_batch(&[SessionEvent::RuntimeReset { reason }])
        {
            self.sink.errors.lock().unwrap().push(error.to_string());
        }
    }
}

struct ScriptedApprovals {
    decisions: Mutex<VecDeque<ApprovalOutcome>>,
    prompts: Mutex<Vec<ApprovalPrompt>>,
    block: bool,
}

impl ScriptedApprovals {
    fn new(decisions: Vec<ApprovalOutcome>) -> Self {
        Self {
            decisions: Mutex::new(decisions.into()),
            prompts: Mutex::new(Vec::new()),
            block: false,
        }
    }

    fn blocking() -> Self {
        Self {
            decisions: Mutex::new(VecDeque::new()),
            prompts: Mutex::new(Vec::new()),
            block: true,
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
        if self.block {
            return Box::pin(async { std::future::pending::<ApprovalOutcome>().await });
        }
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
    in_flight: AtomicUsize,
    max_in_flight: AtomicUsize,
    calls: Mutex<Vec<HostToolCall>>,
}

impl HostObserver {
    fn calls(&self) -> Vec<HostToolCall> {
        self.calls.lock().unwrap().clone()
    }

    fn max_in_flight(&self) -> usize {
        self.max_in_flight.load(Ordering::SeqCst)
    }
}

struct InFlightGuard {
    observer: Arc<HostObserver>,
}

impl Drop for InFlightGuard {
    fn drop(&mut self) {
        self.observer.in_flight.fetch_sub(1, Ordering::SeqCst);
    }
}

#[derive(Clone)]
struct ObservedPipeline {
    pipeline: Arc<ToolPipeline>,
    observer: Arc<HostObserver>,
}

impl BindingHost for ObservedPipeline {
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
            let active = observer.in_flight.fetch_add(1, Ordering::SeqCst) + 1;
            observer.max_in_flight.fetch_max(active, Ordering::SeqCst);
            let _guard = InFlightGuard {
                observer: Arc::clone(&observer),
            };
            pipeline.invoke(call_id, call, cancel).await
        })
    }
}

struct Harness {
    runtime: Arc<MontyRuntime>,
    pipeline: Arc<ToolPipeline>,
    host: ObservedPipeline,
    observer: Arc<HostObserver>,
    approvals: Arc<ScriptedApprovals>,
    sink: Arc<FileSink>,
    _lock: SessionLock,
    _temp: tempfile::TempDir,
    workspace: PathBuf,
    session_id: SessionId,
    turn_id: TurnId,
    step_id: StepId,
    parent_call_id: CallId,
    events_path: PathBuf,
}

impl Harness {
    fn new(
        mode: PermissionMode,
        decisions: Vec<ApprovalOutcome>,
    ) -> Pin<Box<dyn Future<Output = Self>>> {
        Self::build(mode, ScriptedApprovals::new(decisions))
    }

    fn new_blocking_approvals(mode: PermissionMode) -> Pin<Box<dyn Future<Output = Self>>> {
        Self::build(mode, ScriptedApprovals::blocking())
    }

    fn build(
        mode: PermissionMode,
        approvals: ScriptedApprovals,
    ) -> Pin<Box<dyn Future<Output = Self>>> {
        Box::pin(async move {
            let temp = tempfile::tempdir().unwrap();
            let workspace = temp.path().join("workspace");
            let sessions_root = temp.path().join("sessions");
            std::fs::create_dir_all(&workspace).unwrap();
            std::fs::create_dir_all(&sessions_root).unwrap();
            create_fixture(&workspace);
            let workspace = std::fs::canonicalize(&workspace).unwrap();
            let sessions_root = std::fs::canonicalize(&sessions_root).unwrap();

            let session_id: SessionId = fixed_uuid(0x30);
            let turn_id: TurnId = fixed_uuid(0x31);
            let step_id: StepId = fixed_uuid(0x32);
            let parent_call_id = CallId::try_new("call_outer_1".to_owned()).unwrap();

            let dir = SessionDir::for_session(&sessions_root, &session_id);
            dir.ensure_layout().unwrap();
            let lock = SessionLock::acquire_writer(&dir).unwrap();
            let log = JsonlLog::for_session(&dir);
            let header_record: LogRecord = serde_json::from_value(json!({
                "kind": "header",
                "format": 1,
                "session_id": session_id,
                "created_at": EVENTS_TS,
                "workspace": workspace.to_string_lossy().into_owned(),
                "app_version": "0.0.0",
            }))
            .unwrap();
            let LogRecord::Header(header) = header_record else {
                panic!("test header must deserialize as a session header");
            };
            log.create(&header).unwrap();
            let writer = JsonlWriter::open(log).unwrap();
            let sink = Arc::new(FileSink::new(writer));

            let policy =
                PolicyEngine::with_protected_paths(&workspace, Vec::<PathBuf>::new()).unwrap();
            let fs: Arc<dyn FsToolHandler> = Arc::new(FsExecutor::new(policy.clone()));
            let approvals = Arc::new(approvals);
            let approval_ref: Arc<ScriptedApprovals> = Arc::clone(&approvals);
            let approval_channel: Arc<dyn ApprovalChannel> = approval_ref;
            let sink_ref: Arc<FileSink> = Arc::clone(&sink);
            let event_sink: Arc<dyn EventSink> = sink_ref;
            let pipeline = ToolPipeline::new(ToolPipelineConfig {
                session_id,
                policy,
                redactor: SecretRedactor::empty(),
                sessions_root: sessions_root.clone(),
                budget: ContextBudget::default(),
                fs,
                sink: event_sink,
                approvals: approval_channel,
                permission_mode: mode,
            });
            let descriptors = pipeline.descriptors().to_vec();
            let reset_sink: Arc<dyn ResetSink> = Arc::new(SessionResetSink {
                sink: Arc::clone(&sink),
            });
            let runtime = Arc::new(
                MontyRuntime::new(
                    MontyRuntimeConfig::new(worker_binary())
                        .with_tools(descriptors)
                        .with_max_workers(2)
                        .with_stop_grace(Duration::from_millis(500))
                        .with_reset_sink(reset_sink),
                )
                .await
                .unwrap(),
            );
            let runtime_ref: Arc<MontyRuntime> = Arc::clone(&runtime);
            let clock: Arc<dyn ProgramClockPause> = runtime_ref;
            let pipeline = Arc::new(pipeline.with_clock(clock));
            pipeline.set_step_context(StepContext {
                turn_id,
                step_id,
                parent_call_id: parent_call_id.clone(),
            });
            let observer = Arc::new(HostObserver::default());
            let host = ObservedPipeline {
                pipeline: Arc::clone(&pipeline),
                observer: Arc::clone(&observer),
            };
            let events_path = dir.events_path();
            Self {
                runtime,
                pipeline,
                host,
                observer,
                approvals,
                sink,
                _lock: lock,
                _temp: temp,
                workspace,
                session_id,
                turn_id,
                step_id,
                parent_call_id,
                events_path,
            }
        })
    }

    async fn run_program(&self, program: &str, limits: RunLimits) -> RunOutcome {
        let spec = RunSpec {
            program: program.to_owned(),
            cwd: self.workspace.clone(),
            timeout: Duration::from_secs(20),
            limits,
            state_owner: self.session_id,
        };
        self.runtime.run(spec, &self.host, CancelToken::new()).await
    }

    async fn shutdown(self) {
        self.runtime.close().await;
    }
}

fn parse_records(events_path: &Path) -> Vec<LogRecord> {
    let text = std::fs::read_to_string(events_path).unwrap();
    assert!(text.ends_with('\n'), "events.jsonl must end with a newline");
    let mut records = Vec::new();
    for (index, line) in text.lines().enumerate() {
        let record: LogRecord = serde_json::from_str(line).unwrap_or_else(|error| {
            panic!(
                "events.jsonl line {} is not a valid record: {error}",
                index + 1
            )
        });
        records.push(record);
    }
    records
}

fn assert_header_and_sequences(records: &[LogRecord], session_id: SessionId, workspace: &Path) {
    let Some(LogRecord::Header(header)) = records.first() else {
        panic!("events.jsonl must start with a session header");
    };
    assert_eq!(header.session_id, session_id, "header session id");
    assert_eq!(header.workspace.as_path(), workspace, "header workspace");
    assert_eq!(header.format.get(), 1, "header format");
    assert_eq!(header.app_version, "0.0.0", "header app version");
    for (index, record) in records.iter().enumerate().skip(1) {
        let LogRecord::Event(envelope) = record else {
            panic!("line {} must be an event envelope", index + 1);
        };
        assert_eq!(
            envelope.seq.0,
            u64::try_from(index - 1).unwrap(),
            "events must be 0-based and gap-free"
        );
    }
}

fn event_refs(records: &[LogRecord]) -> Vec<&SessionEvent> {
    records
        .iter()
        .filter_map(|record| match record {
            LogRecord::Event(envelope) => Some(&envelope.event),
            LogRecord::Header(_) => None,
        })
        .collect()
}

fn event_types(events: &[&SessionEvent]) -> String {
    events
        .iter()
        .map(|event| event.event_type())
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

fn host_tool_call(event: &SessionEvent) -> Option<&HostToolCall> {
    match event {
        SessionEvent::ToolCall {
            payload: ToolCallPayload::HostTool { call, .. },
            ..
        } => Some(call),
        _ => None,
    }
}

fn assert_balanced_host_calls(events: &[&SessionEvent]) {
    let calls: Vec<CallId> = events
        .iter()
        .filter_map(|event| match event {
            SessionEvent::ToolCall { call_id, .. } => Some(call_id.clone()),
            _ => None,
        })
        .collect();
    let results: Vec<CallId> = events
        .iter()
        .filter_map(|event| match event {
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

fn parse_tool_error(message: &str) -> Value {
    let json = message
        .strip_prefix("TOOL_ERROR ")
        .unwrap_or_else(|| panic!("structured tool error must start with TOOL_ERROR: {message}"));
    serde_json::from_str(json)
        .unwrap_or_else(|error| panic!("tool error envelope is not valid JSON: {error}: {json}"))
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

async fn wait_for_prompt(approvals: &ScriptedApprovals, timeout: Duration) -> ApprovalPrompt {
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        if let Some(prompt) = approvals.prompts().into_iter().next() {
            return prompt;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for an approval prompt"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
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

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn scripted_program_globs_reads_edits_and_runs_approved_shell() {
    let harness = Harness::new(
        PermissionMode::WorkspaceWrite,
        vec![ApprovalOutcome::Decided(ApprovalDecision::Once)],
    )
    .await;
    let program = r#"import asyncio
found = await tools.fs.glob(pattern="**/*.rs")
read = await tools.fs.read(path="src/lib.rs")
edited = await tools.fs.edit(
    path="src/lib.rs",
    old_string="    41\n",
    new_string="    42\n",
)
shell = await tools.shell.exec(command="echo lines=$(grep -c 42 src/lib.rs)")
[
    found["paths"],
    read["content"],
    read["total_lines"],
    edited["replacements"],
    edited["diff"],
    shell["stdout"],
    shell["exit_code"],
    shell["stderr"],
]
"#;
    let outcome = harness.run_program(program, RunLimits::default()).await;
    let RunOutcome::Success {
        value: Some(ProgramValue::List(items)),
        logs,
    } = outcome
    else {
        panic!("scripted program must succeed: {outcome:?}");
    };
    assert_eq!(logs, "", "program logs are empty");
    assert_eq!(items.len(), 8, "scripted program returns eight values");
    assert_eq!(
        items[0],
        ProgramValue::List(vec![
            ProgramValue::Str(".hidden/extra.rs".to_owned()),
            ProgramValue::Str("src/lib.rs".to_owned()),
            ProgramValue::Str("src/main.rs".to_owned()),
        ]),
        "fs.glob returns deterministic non-ignored paths including dotfiles"
    );
    assert_eq!(
        items[1],
        ProgramValue::Str(LIB_RS_INITIAL.to_owned()),
        "fs.read returns raw file content"
    );
    assert_eq!(
        items[2],
        ProgramValue::Int(3),
        "fs.read reports total lines"
    );
    assert_eq!(
        items[3],
        ProgramValue::Int(1),
        "fs.edit reports one replacement"
    );
    let ProgramValue::Str(diff) = &items[4] else {
        panic!("fs.edit diff must be a string");
    };
    assert!(diff.contains("-    41"), "diff shows removed line: {diff}");
    assert!(diff.contains("+    42"), "diff shows added line: {diff}");
    assert_eq!(
        items[5],
        ProgramValue::Str("lines=1\n".to_owned()),
        "shell stdout"
    );
    assert_eq!(items[6], ProgramValue::Int(0), "shell exit code");
    assert_eq!(
        items[7],
        ProgramValue::Str(String::new()),
        "shell stderr is empty"
    );
    assert_eq!(
        std::fs::read_to_string(harness.workspace.join("src/lib.rs")).unwrap(),
        LIB_RS_EDITED,
        "fs.edit writes the edited Rust file atomically"
    );

    let prompts = harness.approvals.prompts();
    assert_eq!(prompts.len(), 1, "exactly one shell approval prompt");
    assert_eq!(
        prompts[0].tool.to_string(),
        "shell.exec",
        "approval prompt names shell.exec"
    );
    assert_eq!(
        prompts[0].reason, "run a shell command in the workspace",
        "approval reason"
    );
    let HostToolCall::ShellExec(args) = &prompts[0].call else {
        panic!("approval prompt must carry the shell call");
    };
    assert_eq!(args.command, SHELL_COMMAND, "approval shows exact command");
    assert_eq!(args.cwd, None, "default cwd is omitted on the call");
    assert_eq!(
        args.timeout_ms, None,
        "default timeout is omitted on the call"
    );

    let calls = harness.observer.calls();
    let names: Vec<String> = calls
        .iter()
        .map(|call| call.tool_name().to_string())
        .collect();
    assert_eq!(
        names,
        vec!["fs.glob", "fs.read", "fs.edit", "shell.exec"],
        "host calls run in program order"
    );
    assert_eq!(
        harness.observer.max_in_flight(),
        1,
        "host calls are serialized"
    );

    let records = parse_records(&harness.events_path);
    assert_header_and_sequences(&records, harness.session_id, &harness.workspace);
    let events = event_refs(&records);
    assert_eq!(
        event_types(&events),
        "tool/call,tool/result,tool/call,tool/result,tool/call,tool/result,approval/requested,approval/decided,tool/call,tool/result",
        "events.jsonl records every host call and approval in order"
    );

    let SessionEvent::ToolCall {
        payload:
            ToolCallPayload::HostTool {
                call: HostToolCall::FsGlob(args),
                parent_call_id,
            },
        turn_id,
        step_id,
        ..
    } = events[0]
    else {
        panic!("first event must be the fs.glob host call");
    };
    assert_eq!(args.pattern, GLOB_PATTERN, "fs.glob pattern");
    assert_eq!(args.path, None, "fs.glob default path");
    assert_eq!(
        args.include_ignored, None,
        "fs.glob default ignore behavior"
    );
    assert_eq!(
        parent_call_id, &harness.parent_call_id,
        "nested call parent id"
    );
    assert_eq!(turn_id, &harness.turn_id, "nested call turn id");
    assert_eq!(step_id, &harness.step_id, "nested call step id");

    let SessionEvent::ToolResult {
        call_id,
        outcome: ToolOutcome::Ok(ToolResultPayload::HostTool(HostToolOutput::FsGlob(output))),
        ..
    } = events[1]
    else {
        panic!("second event must be the fs.glob result");
    };
    assert_eq!(call_id, call_id_of(events[0]), "fs.glob result call id");
    assert_eq!(
        output.paths,
        vec![
            ".hidden/extra.rs".to_owned(),
            "src/lib.rs".to_owned(),
            "src/main.rs".to_owned(),
        ],
        "fs.glob excludes ignored and .git paths"
    );
    assert!(!output.truncated, "fs.glob result is not truncated");

    let SessionEvent::ToolCall {
        payload:
            ToolCallPayload::HostTool {
                call: HostToolCall::FsRead(args),
                ..
            },
        ..
    } = events[2]
    else {
        panic!("third event must be the fs.read host call");
    };
    assert_eq!(args.path, "src/lib.rs", "fs.read path");
    assert_eq!(args.offset, None, "fs.read default offset");
    assert_eq!(args.limit, None, "fs.read default limit");

    let SessionEvent::ToolResult {
        call_id,
        outcome: ToolOutcome::Ok(ToolResultPayload::HostTool(HostToolOutput::FsRead(output))),
        ..
    } = events[3]
    else {
        panic!("fourth event must be the fs.read result");
    };
    assert_eq!(call_id, call_id_of(events[2]), "fs.read result call id");
    assert_eq!(output.content, LIB_RS_INITIAL, "fs.read content");
    assert_eq!(output.start_line, 1, "fs.read start line");
    assert_eq!(output.end_line, 3, "fs.read end line");
    assert_eq!(output.total_lines, 3, "fs.read total lines");
    assert!(!output.truncated, "fs.read result is not truncated");

    let SessionEvent::ToolCall {
        payload:
            ToolCallPayload::HostTool {
                call: HostToolCall::FsEdit(args),
                ..
            },
        ..
    } = events[4]
    else {
        panic!("fifth event must be the fs.edit host call");
    };
    assert_eq!(args.path, "src/lib.rs", "fs.edit path");
    assert_eq!(
        args.old_string.as_deref(),
        Some("    41\n"),
        "fs.edit old_string"
    );
    assert_eq!(
        args.new_string.as_deref(),
        Some("    42\n"),
        "fs.edit new_string"
    );
    assert_eq!(args.edits, None, "fs.edit single hunk mode");
    assert_eq!(args.expected_sha256, None, "fs.edit no optimistic lock");

    let SessionEvent::ToolResult {
        call_id,
        outcome: ToolOutcome::Ok(ToolResultPayload::HostTool(HostToolOutput::FsEdit(output))),
        ..
    } = events[5]
    else {
        panic!("sixth event must be the fs.edit result");
    };
    assert_eq!(call_id, call_id_of(events[4]), "fs.edit result call id");
    assert_eq!(output.replacements, 1, "fs.edit replacements");
    assert_eq!(output.first_changed_line, Some(2), "fs.edit changed line");
    assert!(
        output.diff.contains("+    42"),
        "fs.edit result diff shows the new line"
    );

    let SessionEvent::ApprovalRequested {
        call, grant_key, ..
    } = events[6]
    else {
        panic!("seventh event must be the shell approval request");
    };
    assert_eq!(
        call.tool_name().to_string(),
        "shell.exec",
        "approval request names shell.exec"
    );
    let SessionGrantKey::ShellExec {
        command,
        resolved_cwd,
    } = grant_key
    else {
        panic!("shell approval must use an exact shell grant key");
    };
    assert_eq!(command, SHELL_COMMAND, "approval grant command");
    assert_eq!(
        resolved_cwd, &harness.workspace,
        "approval grant resolved cwd"
    );

    let SessionEvent::ApprovalDecided {
        decision,
        decided_by,
        ..
    } = events[7]
    else {
        panic!("eighth event must be the shell approval decision");
    };
    assert_eq!(*decision, ApprovalDecision::Once, "approval decision");
    assert_eq!(*decided_by, ApprovalActor::User, "approval actor");

    let SessionEvent::ToolCall {
        payload:
            ToolCallPayload::HostTool {
                call: HostToolCall::ShellExec(args),
                ..
            },
        ..
    } = events[8]
    else {
        panic!("ninth event must be the shell.exec host call");
    };
    assert_eq!(args.command, SHELL_COMMAND, "shell.exec command");
    assert_eq!(args.cwd, None, "shell.exec default cwd");
    assert_eq!(args.timeout_ms, None, "shell.exec default timeout");

    let SessionEvent::ToolResult {
        call_id,
        outcome: ToolOutcome::Ok(ToolResultPayload::HostTool(HostToolOutput::ShellExec(output))),
        ..
    } = events[9]
    else {
        panic!("tenth event must be the shell.exec result");
    };
    assert_eq!(call_id, call_id_of(events[8]), "shell.exec result call id");
    assert_eq!(output.exit_code, Some(0), "shell exit code");
    assert_eq!(output.stdout, "lines=1\n", "shell stdout");
    assert_eq!(output.stderr, "", "shell stderr");
    assert!(!output.timed_out, "shell did not time out");
    assert_eq!(
        harness.pipeline.grant_count(),
        0,
        "Allow once creates no session grant"
    );
    assert_balanced_host_calls(&events);

    let before = std::fs::read(&harness.events_path).unwrap();
    let pid_before = harness.runtime.worker_pid(harness.session_id);
    assert!(
        pid_before.is_some(),
        "worker should be alive after the first program"
    );
    let second = harness
        .run_program(
            r#"r = await tools.fs.read(path="src/lib.rs")
r["content"]
"#,
            RunLimits::default(),
        )
        .await;
    assert_eq!(
        second,
        RunOutcome::Success {
            value: Some(ProgramValue::Str(LIB_RS_EDITED.to_owned())),
            logs: String::new(),
        },
        "persistent worker serves a second program"
    );
    assert_eq!(
        harness.runtime.worker_pid(harness.session_id),
        pid_before,
        "the persistent worker is reused across runs"
    );
    let after = std::fs::read(&harness.events_path).unwrap();
    assert!(after.starts_with(&before), "events.jsonl is append-only");
    assert!(after.len() > before.len(), "second run appends events");
    let records = parse_records(&harness.events_path);
    assert_header_and_sequences(&records, harness.session_id, &harness.workspace);
    let events = event_refs(&records);
    assert_eq!(events.len(), 12, "second run appends one host call pair");
    assert_eq!(events[10].event_type(), "tool/call", "second run call");
    assert_eq!(events[11].event_type(), "tool/result", "second run result");
    let SessionEvent::ToolCall {
        payload:
            ToolCallPayload::HostTool {
                call: HostToolCall::FsRead(args),
                ..
            },
        ..
    } = events[10]
    else {
        panic!("eleventh event must be the second fs.read call");
    };
    assert_eq!(args.path, "src/lib.rs", "second fs.read path");
    let SessionEvent::ToolResult {
        outcome: ToolOutcome::Ok(ToolResultPayload::HostTool(HostToolOutput::FsRead(output))),
        ..
    } = events[11]
    else {
        panic!("twelfth event must be the second fs.read result");
    };
    assert_eq!(
        output.content, LIB_RS_EDITED,
        "second fs.read sees the edit"
    );
    assert_balanced_host_calls(&events[10..]);
    harness.sink.assert_clean();
    harness.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn asyncio_gather_and_create_task_serialize_host_calls() {
    let harness = Harness::new(PermissionMode::WorkspaceWrite, Vec::new()).await;
    let program = r#"import asyncio
async def read_one(path):
    r = await tools.fs.read(path=path)
    return r["content"]
gathered = await asyncio.gather(
    tools.fs.read(path="src/main.rs"),
    tools.fs.read(path="src/lib.rs"),
    tools.fs.read(path=".hidden/extra.rs"),
)
t1 = asyncio.create_task(read_one("src/lib.rs"))
t2 = asyncio.create_task(read_one("src/main.rs"))
r1 = await t1
r2 = await t2
[gathered[0]["content"], gathered[1]["content"], gathered[2]["content"], r1, r2]
"#;
    let outcome = harness.run_program(program, RunLimits::default()).await;
    let RunOutcome::Success {
        value: Some(ProgramValue::List(items)),
        logs,
    } = outcome
    else {
        panic!("asyncio program must succeed: {outcome:?}");
    };
    assert_eq!(logs, "", "program logs are empty");
    assert_eq!(
        items,
        vec![
            ProgramValue::Str(MAIN_RS.to_owned()),
            ProgramValue::Str(LIB_RS_INITIAL.to_owned()),
            ProgramValue::Str(HIDDEN_RS.to_owned()),
            ProgramValue::Str(LIB_RS_INITIAL.to_owned()),
            ProgramValue::Str(MAIN_RS.to_owned()),
        ],
        "gather and create_task preserve input and initiation order"
    );
    let calls = harness.observer.calls();
    let paths: Vec<String> = calls
        .iter()
        .map(|call| match call {
            HostToolCall::FsRead(args) => args.path.clone(),
            other => panic!("unexpected host call {}", other.tool_name()),
        })
        .collect();
    assert_eq!(
        paths,
        vec![
            "src/main.rs".to_owned(),
            "src/lib.rs".to_owned(),
            ".hidden/extra.rs".to_owned(),
            "src/lib.rs".to_owned(),
            "src/main.rs".to_owned(),
        ],
        "host calls are serialized in initiation order"
    );
    assert_eq!(
        harness.observer.max_in_flight(),
        1,
        "only one host call is in flight at a time"
    );
    let records = parse_records(&harness.events_path);
    assert_header_and_sequences(&records, harness.session_id, &harness.workspace);
    let events = event_refs(&records);
    assert_eq!(
        event_types(&events),
        "tool/call,tool/result,tool/call,tool/result,tool/call,tool/result,tool/call,tool/result,tool/call,tool/result",
        "serialized host calls log call/result pairs in order"
    );
    for (index, pair) in events.as_chunks::<2>().0.iter().enumerate() {
        assert_eq!(
            pair[0].event_type(),
            "tool/call",
            "pair {index} starts with a call"
        );
        assert_eq!(
            pair[1].event_type(),
            "tool/result",
            "pair {index} ends with a result"
        );
        assert_eq!(
            call_id_of(pair[0]),
            call_id_of(pair[1]),
            "pair {index} shares a call id"
        );
    }
    let event_paths: Vec<String> = events
        .iter()
        .filter_map(|event| match event {
            SessionEvent::ToolCall {
                payload:
                    ToolCallPayload::HostTool {
                        call: HostToolCall::FsRead(args),
                        ..
                    },
                ..
            } => Some(args.path.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(event_paths, paths, "events.jsonl preserves host call order");
    assert_balanced_host_calls(&events);
    harness.sink.assert_clean();
    harness.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn approval_denied_shell_never_executes_and_returns_structured_error() {
    let harness = Harness::new(
        PermissionMode::WorkspaceWrite,
        vec![ApprovalOutcome::Decided(ApprovalDecision::Deny)],
    )
    .await;
    let program = r#"caught = ""
try:
    await tools.shell.exec(command="echo denied > shell_ran.txt")
except Exception as err:
    caught = str(err)
caught
"#;
    let outcome = harness.run_program(program, RunLimits::default()).await;
    let RunOutcome::Success {
        value: Some(ProgramValue::Str(message)),
        ..
    } = outcome
    else {
        panic!("approval denial must be catchable: {outcome:?}");
    };
    let record = parse_tool_error(&message);
    assert_eq!(record["code"], json!("APPROVAL_DENIED"), "wire error code");
    assert_eq!(
        record["details"]["kind"],
        json!("approval_denied"),
        "wire error details kind"
    );
    assert_eq!(
        record["details"]["tool"],
        json!("shell.exec"),
        "wire error tool"
    );
    assert!(
        !harness.workspace.join("shell_ran.txt").exists(),
        "denied shell command must never execute"
    );
    let prompts = harness.approvals.prompts();
    assert_eq!(prompts.len(), 1, "one approval prompt was shown");
    assert_eq!(
        prompts[0].tool.to_string(),
        "shell.exec",
        "prompt names shell.exec"
    );
    let records = parse_records(&harness.events_path);
    assert_header_and_sequences(&records, harness.session_id, &harness.workspace);
    let events = event_refs(&records);
    assert_eq!(
        event_types(&events),
        "approval/requested,approval/decided,tool/call,tool/result",
        "approval denial is logged"
    );
    let SessionEvent::ApprovalDecided {
        decision,
        decided_by,
        ..
    } = events[1]
    else {
        panic!("second event must be the approval decision");
    };
    assert_eq!(
        *decision,
        ApprovalDecision::Deny,
        "approval decision is deny"
    );
    assert_eq!(*decided_by, ApprovalActor::User, "approval decided by user");
    let SessionEvent::ToolResult {
        outcome: ToolOutcome::Err(ToolError::ApprovalDenied { tool }),
        ..
    } = events[3]
    else {
        panic!("tool result must record approval denial");
    };
    assert_eq!(tool.to_string(), "shell.exec", "denied tool recorded");
    assert_eq!(
        harness.pipeline.grant_count(),
        0,
        "denied calls create no grant"
    );
    assert_balanced_host_calls(&events);
    harness.sink.assert_clean();
    harness.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hard_policy_denials_never_execute_in_read_only_and_git() {
    let read_only = Harness::new(PermissionMode::ReadOnly, Vec::new()).await;
    let program = r#"caught_write = ""
caught_shell = ""
try:
    await tools.fs.write(path="ro.txt", content="nope")
except Exception as err:
    caught_write = str(err)
try:
    await tools.shell.exec(command="echo hi > ro_shell.txt")
except Exception as err:
    caught_shell = str(err)
[caught_write, caught_shell]
"#;
    let outcome = read_only.run_program(program, RunLimits::default()).await;
    let RunOutcome::Success {
        value: Some(ProgramValue::List(items)),
        ..
    } = outcome
    else {
        panic!("read-only denials must be catchable: {outcome:?}");
    };
    let ProgramValue::Str(write_message) = &items[0] else {
        panic!("write error must be a string");
    };
    let write_record = parse_tool_error(write_message);
    assert_eq!(
        write_record["code"],
        json!("PERMISSION_DENIED"),
        "read-only write code"
    );
    assert_eq!(
        write_record["details"]["kind"],
        json!("permission_denied"),
        "read-only write details"
    );
    assert_eq!(
        write_record["details"]["tool"],
        json!("fs.write"),
        "read-only write tool"
    );
    assert!(
        write_record["details"]["reason"]
            .as_str()
            .unwrap()
            .contains("read-only"),
        "read-only write reason"
    );
    let ProgramValue::Str(shell_message) = &items[1] else {
        panic!("shell error must be a string");
    };
    let shell_record = parse_tool_error(shell_message);
    assert_eq!(
        shell_record["code"],
        json!("PERMISSION_DENIED"),
        "read-only shell code"
    );
    assert_eq!(
        shell_record["details"]["tool"],
        json!("shell.exec"),
        "read-only shell tool"
    );
    assert!(
        !read_only.workspace.join("ro.txt").exists(),
        "denied write must not create a file"
    );
    assert!(
        !read_only.workspace.join("ro_shell.txt").exists(),
        "denied shell must not execute"
    );
    assert!(
        read_only.approvals.prompts().is_empty(),
        "read-only denials never prompt for approval"
    );
    let records = parse_records(&read_only.events_path);
    assert_header_and_sequences(&records, read_only.session_id, &read_only.workspace);
    let events = event_refs(&records);
    assert_eq!(
        event_types(&events),
        "tool/call,tool/result,tool/call,tool/result",
        "read-only denials are logged without approvals"
    );
    let SessionEvent::ToolResult {
        outcome: ToolOutcome::Err(ToolError::PermissionDenied { tool, .. }),
        ..
    } = events[1]
    else {
        panic!("first result must record the write denial");
    };
    assert_eq!(tool.to_string(), "fs.write", "write denial tool");
    let SessionEvent::ToolResult {
        outcome: ToolOutcome::Err(ToolError::PermissionDenied { tool, .. }),
        ..
    } = events[3]
    else {
        panic!("second result must record the shell denial");
    };
    assert_eq!(tool.to_string(), "shell.exec", "shell denial tool");
    assert_balanced_host_calls(&events);
    read_only.sink.assert_clean();
    read_only.shutdown().await;

    let workspace_write = Harness::new(PermissionMode::WorkspaceWrite, Vec::new()).await;
    let git_program = r#"caught = ""
try:
    await tools.fs.write(path=".git/evil.txt", content="nope")
except Exception as err:
    caught = str(err)
caught
"#;
    let outcome = workspace_write
        .run_program(git_program, RunLimits::default())
        .await;
    let RunOutcome::Success {
        value: Some(ProgramValue::Str(message)),
        ..
    } = outcome
    else {
        panic!("git write denial must be catchable: {outcome:?}");
    };
    let record = parse_tool_error(&message);
    assert_eq!(
        record["code"],
        json!("PERMISSION_DENIED"),
        "git write denial code"
    );
    assert_eq!(
        record["details"]["tool"],
        json!("fs.write"),
        "git write denial tool"
    );
    assert!(
        record["details"]["reason"]
            .as_str()
            .unwrap()
            .contains(".git"),
        "git write denial reason"
    );
    assert!(
        !workspace_write.workspace.join(".git/evil.txt").exists(),
        "git write must never create a file"
    );
    assert_eq!(
        std::fs::read_to_string(workspace_write.workspace.join(".git/config")).unwrap(),
        "[core]\n\trepositoryformatversion = 0\n",
        "existing .git file is untouched"
    );
    assert!(
        workspace_write.approvals.prompts().is_empty(),
        "hard .git denial never prompts"
    );
    let records = parse_records(&workspace_write.events_path);
    assert_header_and_sequences(
        &records,
        workspace_write.session_id,
        &workspace_write.workspace,
    );
    let events = event_refs(&records);
    assert_eq!(
        event_types(&events),
        "tool/call,tool/result",
        "git denial is logged without approvals"
    );
    let SessionEvent::ToolResult {
        outcome: ToolOutcome::Err(ToolError::PermissionDenied { tool, .. }),
        ..
    } = events[1]
    else {
        panic!("git write denial result");
    };
    assert_eq!(tool.to_string(), "fs.write", "git write denial tool");
    assert_balanced_host_calls(&events);
    workspace_write.sink.assert_clean();
    workspace_write.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn binary_read_raises_catchable_structured_tool_error() {
    let harness = Harness::new(PermissionMode::WorkspaceWrite, Vec::new()).await;
    let program = r#"caught = ""
try:
    await tools.fs.read(path="binary.dat")
except Exception as err:
    caught = str(err)
ok = await tools.fs.read(path="src/lib.rs")
[caught, ok["content"]]
"#;
    let outcome = harness.run_program(program, RunLimits::default()).await;
    let RunOutcome::Success {
        value: Some(ProgramValue::List(items)),
        ..
    } = outcome
    else {
        panic!("binary read error must be catchable: {outcome:?}");
    };
    let ProgramValue::Str(message) = &items[0] else {
        panic!("caught error must be a string");
    };
    let record = parse_tool_error(message);
    assert_eq!(record["code"], json!("NOT_TEXT"), "NOT_TEXT wire code");
    assert_eq!(
        record["details"]["kind"],
        json!("not_text"),
        "NOT_TEXT details kind"
    );
    assert_eq!(
        record["details"]["reason"],
        json!("binary"),
        "NOT_TEXT binary reason"
    );
    assert!(
        record["details"]["path"]
            .as_str()
            .unwrap()
            .ends_with("binary.dat"),
        "NOT_TEXT path"
    );
    assert_eq!(
        items[1],
        ProgramValue::Str(LIB_RS_INITIAL.to_owned()),
        "program continues after catching the error"
    );
    let records = parse_records(&harness.events_path);
    assert_header_and_sequences(&records, harness.session_id, &harness.workspace);
    let events = event_refs(&records);
    assert_eq!(
        event_types(&events),
        "tool/call,tool/result,tool/call,tool/result",
        "failed and recovered reads are logged"
    );
    let SessionEvent::ToolResult {
        outcome: ToolOutcome::Err(ToolError::NotText { path, reason }),
        ..
    } = events[1]
    else {
        panic!("binary read must log NOT_TEXT");
    };
    assert_eq!(*reason, NotTextReason::Binary, "binary reason recorded");
    assert!(path.ends_with("binary.dat"), "binary path recorded");
    assert_balanced_host_calls(&events);
    harness.sink.assert_clean();
    harness.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn tool_call_limit_is_uncatchable_and_resets_worker() {
    let harness = Harness::new(PermissionMode::WorkspaceWrite, Vec::new()).await;
    let program = r#"caught = False
for i in range(3):
    try:
        await tools.fs.read(path="src/lib.rs")
    except Exception:
        caught = True
caught
"#;
    let limits = RunLimits {
        max_tool_calls: 2,
        ..RunLimits::default()
    };
    let outcome = harness.run_program(program, limits).await;
    let RunOutcome::Failure {
        kind,
        message,
        logs,
    } = outcome
    else {
        panic!("tool call limit must fail the program: {outcome:?}");
    };
    assert_eq!(kind, RunFailureKind::Exception, "failure kind");
    assert!(
        message.starts_with("TOOL_CALL_LIMIT"),
        "tool call limit is uncatchable: {message}"
    );
    assert!(
        message.contains('2'),
        "tool call limit names the limit: {message}"
    );
    assert_eq!(logs, "", "no program logs before the limit");
    assert_eq!(
        harness.observer.calls().len(),
        2,
        "the third call never reaches the host"
    );
    assert_eq!(
        harness.runtime.worker_pid(harness.session_id),
        None,
        "worker is discarded after tool call limit"
    );
    let records = parse_records(&harness.events_path);
    assert_header_and_sequences(&records, harness.session_id, &harness.workspace);
    let events = event_refs(&records);
    assert_eq!(
        event_types(&events),
        "tool/call,tool/result,tool/call,tool/result,runtime/reset",
        "only two calls execute and the reset is logged"
    );
    let SessionEvent::RuntimeReset { reason } = events[4] else {
        panic!("last event must be runtime/reset");
    };
    assert_eq!(
        *reason,
        ResetReason::ToolCallLimit,
        "reset reason is tool_call_limit"
    );
    let host_calls = events
        .iter()
        .filter(|event| host_tool_call(event).is_some())
        .count();
    assert_eq!(host_calls, 2, "exactly two host tool calls are logged");
    assert_balanced_host_calls(&events);
    harness.sink.assert_clean();
    harness.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stop_kills_worker_and_shell_child_process_tree() {
    let harness = Harness::new(
        PermissionMode::WorkspaceWrite,
        vec![ApprovalOutcome::Decided(ApprovalDecision::Once)],
    )
    .await;
    let program = r#"await tools.shell.exec(command="echo $$ > shell.pid; sleep 60 & echo $! > grandchild.pid; wait")
"#;
    let cancel = CancelToken::new();
    let cancel_for_task = cancel.clone();
    let runtime = Arc::clone(&harness.runtime);
    let host = harness.host.clone();
    let spec = RunSpec {
        program: program.to_owned(),
        cwd: harness.workspace.clone(),
        timeout: Duration::from_secs(30),
        limits: RunLimits::default(),
        state_owner: harness.session_id,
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
    let worker_pid = wait_for_worker_pid(&harness.runtime, harness.session_id).await;
    assert!(
        process_exists(shell_pid),
        "shell process {shell_pid} should be running before Stop"
    );
    assert!(
        process_exists(grandchild_pid),
        "grandchild process {grandchild_pid} should be running before Stop"
    );
    assert!(
        process_exists(worker_pid),
        "worker process {worker_pid} should be running before Stop"
    );
    cancel.cancel();
    let outcome = tokio::time::timeout(Duration::from_secs(15), task)
        .await
        .expect("Stop must settle promptly")
        .unwrap();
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
        wait_process_gone(worker_pid, Duration::from_secs(10)).await,
        "worker process {worker_pid} must not survive Stop"
    );
    assert!(
        wait_process_gone(shell_pid, Duration::from_secs(10)).await,
        "shell child process {shell_pid} must not survive Stop"
    );
    assert!(
        wait_process_gone(grandchild_pid, Duration::from_secs(10)).await,
        "shell grandchild process {grandchild_pid} must not survive Stop"
    );
    assert!(
        wait_process_group_gone(shell_pid, Duration::from_secs(10)).await,
        "shell process group {shell_pid} must be empty after Stop"
    );
    assert_eq!(
        harness.runtime.worker_pid(harness.session_id),
        None,
        "worker pid is cleared after Stop"
    );
    let records = parse_records(&harness.events_path);
    assert_header_and_sequences(&records, harness.session_id, &harness.workspace);
    let events = event_refs(&records);
    assert_eq!(
        event_types(&events),
        "approval/requested,approval/decided,tool/call,tool/result,runtime/reset",
        "Stop settles the in-flight shell call and logs approval, cancelled result, and reset"
    );
    let SessionEvent::ApprovalDecided { decision, .. } = events[1] else {
        panic!("second event must be the approval decision");
    };
    assert_eq!(
        *decision,
        ApprovalDecision::Once,
        "shell was approved before Stop"
    );
    let SessionEvent::ToolCall {
        payload:
            ToolCallPayload::HostTool {
                call: HostToolCall::ShellExec(args),
                ..
            },
        ..
    } = events[2]
    else {
        panic!("third event must be the cancelled shell tool call");
    };
    assert_eq!(
        args.command, "echo $$ > shell.pid; sleep 60 & echo $! > grandchild.pid; wait",
        "cancelled tool call preserves the exact shell command"
    );
    let SessionEvent::ToolResult {
        call_id, outcome, ..
    } = events[3]
    else {
        panic!("fourth event must be the cancelled shell tool result");
    };
    assert_eq!(
        call_id,
        call_id_of(events[2]),
        "shell result matches its call id"
    );
    assert!(
        matches!(outcome, ToolOutcome::Err(ToolError::Cancelled)),
        "stopped shell call settles as CANCELLED: {outcome:?}"
    );
    let SessionEvent::RuntimeReset { reason } = events[4] else {
        panic!("fifth event must be runtime/reset");
    };
    assert_eq!(*reason, ResetReason::Stop, "Stop reset reason");
    assert_eq!(
        events
            .iter()
            .filter(|event| event.event_type() == "approval/requested")
            .count(),
        1,
        "exactly one approval request"
    );
    assert_eq!(
        events
            .iter()
            .filter(|event| event.event_type() == "approval/decided")
            .count(),
        1,
        "exactly one approval decision"
    );
    assert_eq!(
        events
            .iter()
            .filter(|event| event.event_type() == "tool/call")
            .count(),
        1,
        "exactly one cancelled tool call"
    );
    assert_eq!(
        events
            .iter()
            .filter(|event| event.event_type() == "tool/result")
            .count(),
        1,
        "exactly one cancelled tool result"
    );
    assert_balanced_host_calls(&events);
    let calls = harness.observer.calls();
    assert_eq!(
        calls.len(),
        1,
        "the stopped shell call reached the pipeline once"
    );
    assert_eq!(
        harness.observer.max_in_flight(),
        1,
        "host calls are serialized"
    );
    harness.sink.assert_clean();
    harness.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stop_during_approval_wait_settles_cancelled_without_execution() {
    let harness = Harness::new_blocking_approvals(PermissionMode::WorkspaceWrite).await;
    let command = "echo should-not-run > shell_ran.txt";
    let program = format!("await tools.shell.exec(command={command:?})\n");
    let cancel = CancelToken::new();
    let cancel_for_task = cancel.clone();
    let runtime = Arc::clone(&harness.runtime);
    let host = harness.host.clone();
    let spec = RunSpec {
        program,
        cwd: harness.workspace.clone(),
        timeout: Duration::from_secs(30),
        limits: RunLimits::default(),
        state_owner: harness.session_id,
    };
    let task = tokio::spawn(async move { runtime.run(spec, &host, cancel_for_task).await });
    let prompt = wait_for_prompt(&harness.approvals, Duration::from_secs(20)).await;
    assert_eq!(
        prompt.tool.to_string(),
        "shell.exec",
        "approval prompt names shell.exec"
    );
    assert!(
        !harness.workspace.join("shell_ran.txt").exists(),
        "shell must not run before the approval decision"
    );
    cancel.cancel();
    let outcome = tokio::time::timeout(Duration::from_secs(15), task)
        .await
        .expect("Stop must settle promptly")
        .unwrap();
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
        !harness.workspace.join("shell_ran.txt").exists(),
        "a cancelled approval must never execute the shell command"
    );
    assert_eq!(
        harness.runtime.worker_pid(harness.session_id),
        None,
        "worker pid is cleared after Stop during approval"
    );
    let records = parse_records(&harness.events_path);
    assert_header_and_sequences(&records, harness.session_id, &harness.workspace);
    let events = event_refs(&records);
    assert_eq!(
        event_types(&events),
        "approval/requested,approval/decided,tool/call,tool/result,runtime/reset",
        "Stop during approval settles one decision and one cancelled call pair"
    );
    let SessionEvent::ApprovalDecided {
        decision,
        decided_by,
        ..
    } = events[1]
    else {
        panic!("second event must be the approval decision");
    };
    assert_eq!(
        *decision,
        ApprovalDecision::Deny,
        "cancelled approval records a deny decision"
    );
    assert_eq!(
        *decided_by,
        ApprovalActor::Cancelled,
        "cancelled approval is attributed to Stop"
    );
    let SessionEvent::ToolCall {
        payload:
            ToolCallPayload::HostTool {
                call: HostToolCall::ShellExec(args),
                ..
            },
        ..
    } = events[2]
    else {
        panic!("third event must be the cancelled shell tool call");
    };
    assert_eq!(
        args.command, command,
        "cancelled tool call preserves command"
    );
    let SessionEvent::ToolResult {
        call_id, outcome, ..
    } = events[3]
    else {
        panic!("fourth event must be the cancelled shell tool result");
    };
    assert_eq!(
        call_id,
        call_id_of(events[2]),
        "shell result matches its call id"
    );
    assert!(
        matches!(outcome, ToolOutcome::Err(ToolError::Cancelled)),
        "cancelled approval settles the call as CANCELLED: {outcome:?}"
    );
    let SessionEvent::RuntimeReset { reason } = events[4] else {
        panic!("fifth event must be runtime/reset");
    };
    assert_eq!(*reason, ResetReason::Stop, "Stop reset reason");
    assert_eq!(
        events
            .iter()
            .filter(|event| event.event_type() == "approval/requested")
            .count(),
        1,
        "exactly one approval request"
    );
    assert_eq!(
        events
            .iter()
            .filter(|event| event.event_type() == "approval/decided")
            .count(),
        1,
        "exactly one approval decision"
    );
    assert_eq!(
        events
            .iter()
            .filter(|event| event.event_type() == "tool/call")
            .count(),
        1,
        "exactly one cancelled tool call"
    );
    assert_eq!(
        events
            .iter()
            .filter(|event| event.event_type() == "tool/result")
            .count(),
        1,
        "exactly one cancelled tool result"
    );
    assert_balanced_host_calls(&events);
    let calls = harness.observer.calls();
    assert_eq!(
        calls.len(),
        1,
        "the blocked shell call reached the pipeline once"
    );
    assert_eq!(
        harness.observer.max_in_flight(),
        1,
        "host calls are serialized"
    );
    harness.sink.assert_clean();
    harness.shutdown().await;
}
