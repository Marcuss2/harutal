//! Unit tests for `pipeline`.

use std::collections::VecDeque;
use std::num::NonZeroU64;
use std::path::Path;
use std::sync::atomic::AtomicUsize;
use std::time::{Duration, Instant};

use harutal_config::schema::ShellPriority;
use harutal_core::compaction::{BlockStatsRow, RangeStats};
use harutal_core::content::{AssistantPart, ProgramValue};
use harutal_core::error::ToolErrorCode;
use harutal_core::events::{EventEnvelope, SessionHeader};
use harutal_core::ids::{BlockId, Sha256Digest, ToolName};
use harutal_core::tools::{
    ContextRecallArgs, ContextStatsArgs, FsReadOutput, ParamSpec, RunFailureKind, RunLimits,
    RunOutcome, RunSpec, ToolAnnotations, ValueType,
};
use harutal_core::traits::CodeRuntime as _;
use harutal_runtime::{MontyRuntime, MontyRuntimeConfig};
use harutal_store::fs::SessionDir;
use harutal_store::jsonl::JsonlLog;
use tempfile::TempDir;

use super::*;
use crate::tools::fs::{FsExecutor, test_hooks};

#[path = "../../../tests/common/worker.rs"]
mod worker;

fn session_id() -> SessionId {
    "00000000-0000-7000-8000-0000000000aa".parse().unwrap()
}

fn turn_id() -> TurnId {
    "00000000-0000-7000-8000-000000000010".parse().unwrap()
}

fn step_id() -> StepId {
    "00000000-0000-7000-8000-000000000020".parse().unwrap()
}

fn call_id() -> CallId {
    CallId::try_new("call_1".to_owned()).unwrap()
}

fn parent_call_id() -> CallId {
    CallId::try_new("call_outer".to_owned()).unwrap()
}

fn step_context() -> StepContext {
    StepContext {
        turn_id: turn_id(),
        step_id: step_id(),
        parent_call_id: parent_call_id(),
    }
}

fn tool_name(name: &str) -> ToolName {
    ToolName::try_new(name.to_owned()).unwrap()
}

fn fake_fs_descriptors() -> Vec<ToolDescriptor> {
    vec![
        ToolDescriptor {
            name: tool_name("fs.read"),
            display_name: "fs.read".to_owned(),
            description: "Read a file.".to_owned(),
            params: vec![ParamSpec {
                name: "path".to_owned(),
                ty: ValueType::Str,
                required: true,
                description: "Path.".to_owned(),
            }],
            returns: ValueType::Str,
            annotations: ToolAnnotations::default(),
            version: "1".to_owned(),
        },
        ToolDescriptor {
            name: tool_name("fs.write"),
            display_name: "fs.write".to_owned(),
            description: "Write a file.".to_owned(),
            params: vec![
                ParamSpec {
                    name: "path".to_owned(),
                    ty: ValueType::Str,
                    required: true,
                    description: "Path.".to_owned(),
                },
                ParamSpec {
                    name: "content".to_owned(),
                    ty: ValueType::Str,
                    required: true,
                    description: "Content.".to_owned(),
                },
            ],
            returns: ValueType::Str,
            annotations: ToolAnnotations::default(),
            version: "1".to_owned(),
        },
    ]
}

struct FakeFs {
    descriptors: Vec<ToolDescriptor>,
    calls: Mutex<Vec<HostToolCall>>,
    failure: Option<String>,
}

impl FakeFs {
    fn new() -> Self {
        Self {
            descriptors: fake_fs_descriptors(),
            calls: Mutex::new(Vec::new()),
            failure: None,
        }
    }

    fn failing(message: &str) -> Self {
        Self {
            descriptors: fake_fs_descriptors(),
            calls: Mutex::new(Vec::new()),
            failure: Some(message.to_owned()),
        }
    }

    fn call_count(&self) -> usize {
        self.calls.lock().unwrap().len()
    }
}

impl FsToolHandler for FakeFs {
    fn descriptors(&self) -> &[ToolDescriptor] {
        &self.descriptors
    }

    fn execute(
        &self,
        _ctx: &ToolContext,
        call: HostToolCall,
        _cancel: &CancelToken,
    ) -> Result<HostToolOutput, ToolError> {
        self.calls.lock().unwrap().push(call);
        if let Some(message) = &self.failure {
            return Err(ToolError::Io {
                message: message.clone(),
            });
        }
        Ok(HostToolOutput::FsRead(FsReadOutput {
            content: "ok".to_owned(),
            start_line: 1,
            end_line: 1,
            total_lines: 1,
            truncated: false,
            sha256: Sha256Digest::from_bytes(b"ok"),
        }))
    }
}

#[derive(Default)]
struct RecordingSink {
    batches: Mutex<Vec<Vec<SessionEvent>>>,
}

impl RecordingSink {
    fn batches(&self) -> Vec<Vec<SessionEvent>> {
        self.batches.lock().unwrap().clone()
    }

    fn events(&self) -> Vec<SessionEvent> {
        self.batches
            .lock()
            .unwrap()
            .iter()
            .flatten()
            .cloned()
            .collect()
    }
}

impl EventSink for RecordingSink {
    fn append_batch(&self, events: &[SessionEvent]) -> Result<Vec<Seq>, ToolError> {
        self.batches.lock().unwrap().push(events.to_vec());
        Ok((0..events.len()).map(|index| Seq(index as u64)).collect())
    }
}

struct FileSink {
    log: JsonlLog,
    next_seq: Mutex<u64>,
}

impl FileSink {
    fn open(log: JsonlLog) -> Self {
        let prefix = log.read_valid_prefix().unwrap();
        let next = prefix.next_seq().0;
        Self {
            log,
            next_seq: Mutex::new(next),
        }
    }
}

impl EventSink for FileSink {
    fn append_batch(&self, events: &[SessionEvent]) -> Result<Vec<Seq>, ToolError> {
        let mut next = self.next_seq.lock().unwrap();
        let envelopes: Vec<EventEnvelope> = events
            .iter()
            .enumerate()
            .map(|(index, event)| {
                let seq = *next + index as u64;
                let mut value = serde_json::to_value(event).unwrap();
                let map = value.as_object_mut().unwrap();
                map.insert("seq".to_owned(), serde_json::json!(seq));
                map.insert(
                    "ts".to_owned(),
                    serde_json::json!("2026-01-02T03:04:05.006Z"),
                );
                serde_json::from_value(value).unwrap()
            })
            .collect();
        let seqs = self
            .log
            .append_batch(&envelopes)
            .map_err(|error| ToolError::Io {
                message: error.to_string(),
            })?;
        *next += events.len() as u64;
        Ok(seqs)
    }
}

struct MockApprovals {
    decisions: Mutex<VecDeque<ApprovalOutcome>>,
    prompts: Mutex<Vec<ApprovalPrompt>>,
    block: bool,
}

impl MockApprovals {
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

impl ApprovalChannel for MockApprovals {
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
struct MockClock {
    pauses: AtomicUsize,
}

impl MockClock {
    fn pauses(&self) -> usize {
        self.pauses.load(Ordering::SeqCst)
    }
}

impl ProgramClockPause for MockClock {
    fn pause_program_clock(&self, _session_id: SessionId) -> Option<PauseGuard> {
        self.pauses.fetch_add(1, Ordering::SeqCst);
        None
    }
}

fn shared_fs(fs: &Arc<FakeFs>) -> Arc<dyn FsToolHandler> {
    Arc::clone(fs) as _
}

fn shared_sink(sink: &Arc<RecordingSink>) -> Arc<dyn EventSink> {
    Arc::clone(sink) as _
}

fn shared_approvals(approvals: &Arc<MockApprovals>) -> Arc<dyn ApprovalChannel> {
    Arc::clone(approvals) as _
}

fn shared_clock(clock: &Arc<MockClock>) -> Arc<dyn ProgramClockPause> {
    Arc::clone(clock) as _
}

struct Harness {
    workspace: TempDir,
    _root: TempDir,
    fs: Arc<FakeFs>,
    sink: Arc<RecordingSink>,
    approvals: Arc<MockApprovals>,
    clock: Arc<MockClock>,
    pipeline: ToolPipeline,
}

fn harness(
    mode: PermissionMode,
    decisions: Vec<ApprovalOutcome>,
    redactor: SecretRedactor,
) -> Harness {
    let workspace = tempfile::tempdir().unwrap();
    let root = tempfile::tempdir().unwrap();
    let fs = Arc::new(FakeFs::new());
    let sink = Arc::new(RecordingSink::default());
    let approvals = Arc::new(MockApprovals::new(decisions));
    let clock = Arc::new(MockClock::default());
    let policy =
        PolicyEngine::with_protected_paths(workspace.path(), Vec::<PathBuf>::new()).unwrap();
    let pipeline = ToolPipeline::new(ToolPipelineConfig {
        session_id: session_id(),
        policy,
        redactor,
        sessions_root: root.path().to_path_buf(),
        budget: ContextBudget::default(),
        fs: shared_fs(&fs),
        sink: shared_sink(&sink),
        approvals: shared_approvals(&approvals),
        permission_mode: mode,
        shell_priority: ShellPriority::Low,
    })
    .with_clock(shared_clock(&clock));
    pipeline.set_step_context(step_context());
    Harness {
        workspace,
        _root: root,
        fs,
        sink,
        approvals,
        clock,
        pipeline,
    }
}

fn shell_call(command: &str) -> HostToolCall {
    HostToolCall::ShellExec(ShellExecArgs {
        command: command.to_owned(),
        cwd: None,
        timeout_ms: Some(10_000),
    })
}

#[test]
fn decode_call_validates_sdk_kwargs_and_descriptors_cover_all_tools() {
    let h = harness(
        PermissionMode::DangerFullAccess,
        vec![],
        SecretRedactor::empty(),
    );
    let names: Vec<String> = h
        .pipeline
        .descriptors()
        .iter()
        .map(|descriptor| descriptor.name.to_string())
        .collect();
    for expected in [
        "fs.read",
        "fs.write",
        "shell.exec",
        "context.stats",
        "context.compact",
        "context.recall",
        "context.source",
    ] {
        assert!(
            names.iter().any(|name| name == expected),
            "descriptor {expected} is present"
        );
    }
    let read = h
        .pipeline
        .decode_call(
            "fs.read",
            &[],
            &BTreeMap::from([("path".to_owned(), serde_json::json!("a.txt"))]),
        )
        .unwrap();
    assert!(matches!(read, HostToolCall::FsRead(_)));
    let shell = h
        .pipeline
        .decode_call(
            "shell.exec",
            &[],
            &BTreeMap::from([("command".to_owned(), serde_json::json!("echo hi"))]),
        )
        .unwrap();
    assert!(matches!(shell, HostToolCall::ShellExec(_)));
    let positional = h
        .pipeline
        .decode_call(
            "fs.read",
            &[serde_json::json!({"path": "a.txt"})],
            &BTreeMap::new(),
        )
        .unwrap_err();
    assert!(
        positional.to_string().contains("keyword arguments only"),
        "single dict argument is rejected: {positional}"
    );
    let unknown = h
        .pipeline
        .decode_call(
            "fs.read",
            &[],
            &BTreeMap::from([("bogus".to_owned(), serde_json::json!(1))]),
        )
        .unwrap_err();
    assert!(unknown.to_string().contains("unexpected keyword argument"));
    let missing = h
        .pipeline
        .decode_call("fs.read", &[], &BTreeMap::new())
        .unwrap_err();
    assert!(
        missing
            .to_string()
            .contains("missing required keyword argument")
    );
    let unknown_tool = h
        .pipeline
        .decode_call("bogus.tool", &[], &BTreeMap::new())
        .unwrap_err();
    assert!(unknown_tool.to_string().contains("unknown tool"));
}

#[tokio::test]
async fn denied_call_never_executes_and_is_logged_atomically() {
    let h = harness(PermissionMode::ReadOnly, vec![], SecretRedactor::empty());
    let call = HostToolCall::FsWrite(FsWriteArgs {
        path: "blocked.txt".to_owned(),
        content: "nope".to_owned(),
        expected_sha256: None,
    });
    let result = h.pipeline.invoke(call_id(), call, CancelToken::new()).await;
    let error = result.unwrap_err();
    assert!(matches!(error, ToolError::PermissionDenied { .. }));
    assert_eq!(error.to_wire_record().code, ToolErrorCode::PermissionDenied);
    assert_eq!(h.fs.call_count(), 0, "denied call never reaches handler");
    assert!(
        !h.workspace.path().join("blocked.txt").exists(),
        "denied call has no side effects"
    );
    let batches = h.sink.batches();
    assert_eq!(batches.len(), 1, "one atomic batch is logged");
    assert_eq!(batches[0].len(), 2, "tool/call and tool/result together");
    assert!(matches!(batches[0][0], SessionEvent::ToolCall { .. }));
    match &batches[0][0] {
        SessionEvent::ToolCall {
            call_id: logged_call_id,
            turn_id: logged_turn_id,
            step_id: logged_step_id,
            payload:
                ToolCallPayload::HostTool {
                    parent_call_id: logged_parent,
                    ..
                },
        } => {
            assert_eq!(logged_call_id, &call_id());
            assert_eq!(*logged_turn_id, turn_id());
            assert_eq!(*logged_step_id, step_id());
            assert_eq!(logged_parent, &parent_call_id());
        }
        other => panic!("unexpected event: {other:?}"),
    }
    match &batches[0][1] {
        SessionEvent::ToolResult { outcome, .. } => {
            assert!(matches!(
                outcome,
                ToolOutcome::Err(ToolError::PermissionDenied { .. })
            ));
        }
        other => panic!("unexpected event: {other:?}"),
    }
}

#[tokio::test]
async fn approval_once_session_grant_exact_match_and_mode_clear() {
    let h = harness(
        PermissionMode::WorkspaceWrite,
        vec![
            ApprovalOutcome::Decided(ApprovalDecision::Once),
            ApprovalOutcome::Decided(ApprovalDecision::Session),
        ],
        SecretRedactor::empty(),
    );
    let first = h
        .pipeline
        .invoke(call_id(), shell_call("printf hi"), CancelToken::new())
        .await
        .unwrap();
    match first {
        HostToolOutput::ShellExec(output) => {
            assert_eq!(output.stdout, "hi");
            assert_eq!(output.exit_code, Some(0));
        }
        other => panic!("unexpected output: {other:?}"),
    }
    assert_eq!(h.clock.pauses(), 1, "approval pauses the program clock");
    assert_eq!(h.approvals.prompts().len(), 1);
    assert_eq!(h.pipeline.grant_count(), 0, "allow once stores no grant");
    let batches = h.sink.batches();
    assert_eq!(batches.len(), 3);
    assert!(matches!(
        batches[0][0],
        SessionEvent::ApprovalRequested { .. }
    ));
    match &batches[1][0] {
        SessionEvent::ApprovalDecided {
            decision,
            decided_by,
            ..
        } => {
            assert_eq!(*decision, ApprovalDecision::Once);
            assert_eq!(*decided_by, ApprovalActor::User);
        }
        other => panic!("unexpected event: {other:?}"),
    }
    assert_eq!(batches[2].len(), 2);
    assert!(matches!(batches[2][0], SessionEvent::ToolCall { .. }));
    assert!(matches!(batches[2][1], SessionEvent::ToolResult { .. }));

    let second = h
        .pipeline
        .invoke(call_id(), shell_call("printf hi"), CancelToken::new())
        .await
        .unwrap();
    assert!(matches!(second, HostToolOutput::ShellExec(_)));
    assert_eq!(h.clock.pauses(), 2, "second call re-prompts");
    assert_eq!(h.approvals.prompts().len(), 2);
    assert_eq!(
        h.pipeline.grant_count(),
        1,
        "allow for session stores a grant"
    );
    match &h.sink.batches()[4][0] {
        SessionEvent::ApprovalDecided { decision, .. } => {
            assert_eq!(*decision, ApprovalDecision::Session);
        }
        other => panic!("unexpected event: {other:?}"),
    }

    let third = h
        .pipeline
        .invoke(call_id(), shell_call("printf hi"), CancelToken::new())
        .await
        .unwrap();
    assert!(matches!(third, HostToolOutput::ShellExec(_)));
    assert_eq!(h.clock.pauses(), 2, "grant skips approval and pause");
    assert_eq!(h.approvals.prompts().len(), 2, "grant matches exact call");
    assert_eq!(h.sink.batches().len(), 7, "no approval events on grant hit");

    let denied = h
        .pipeline
        .invoke(
            call_id(),
            shell_call("touch denied-marker"),
            CancelToken::new(),
        )
        .await
        .unwrap_err();
    assert!(matches!(denied, ToolError::ApprovalDenied { .. }));
    assert_eq!(h.clock.pauses(), 3, "different command re-prompts");
    assert_eq!(h.approvals.prompts().len(), 3);
    assert!(
        !h.workspace.path().join("denied-marker").exists(),
        "approval denial never executes the command"
    );
    let last = h.sink.batches();
    let denied_batch = last.last().unwrap();
    assert_eq!(denied_batch.len(), 2);
    assert!(matches!(
        denied_batch[1],
        SessionEvent::ToolResult {
            outcome: ToolOutcome::Err(ToolError::ApprovalDenied { .. }),
            ..
        }
    ));

    h.pipeline.set_permission_mode(PermissionMode::ReadOnly);
    assert_eq!(h.pipeline.grant_count(), 0, "mode change clears grants");
    let after_mode_change = h
        .pipeline
        .invoke(call_id(), shell_call("printf hi"), CancelToken::new())
        .await
        .unwrap_err();
    assert!(matches!(
        after_mode_change,
        ToolError::PermissionDenied { .. }
    ));
    assert_eq!(h.clock.pauses(), 3, "denied call does not ask");
}

#[tokio::test]
async fn configured_shell_priority_reaches_the_shell_executor() {
    let workspace = tempfile::tempdir().unwrap();
    let root = tempfile::tempdir().unwrap();
    let policy =
        PolicyEngine::with_protected_paths(workspace.path(), Vec::<PathBuf>::new()).unwrap();
    let low = ToolPipeline::new(ToolPipelineConfig {
        session_id: session_id(),
        policy,
        redactor: SecretRedactor::empty(),
        sessions_root: root.path().to_path_buf(),
        budget: ContextBudget::default(),
        fs: Arc::new(FakeFs::new()),
        sink: Arc::new(RecordingSink::default()),
        approvals: Arc::new(MockApprovals::new(vec![])),
        permission_mode: PermissionMode::WorkspaceWrite,
        shell_priority: ShellPriority::Low,
    });
    assert_eq!(low.shell_priority(), ShellPriority::Low);
    let policy =
        PolicyEngine::with_protected_paths(workspace.path(), Vec::<PathBuf>::new()).unwrap();
    let normal = ToolPipeline::new(ToolPipelineConfig {
        session_id: session_id(),
        policy,
        redactor: SecretRedactor::empty(),
        sessions_root: root.path().to_path_buf(),
        budget: ContextBudget::default(),
        fs: Arc::new(FakeFs::new()),
        sink: Arc::new(RecordingSink::default()),
        approvals: Arc::new(MockApprovals::new(vec![])),
        permission_mode: PermissionMode::WorkspaceWrite,
        shell_priority: ShellPriority::Normal,
    });
    assert_eq!(
        normal.shell_priority(),
        ShellPriority::Normal,
        "the pipeline threads the configured priority into the shell executor"
    );
}

#[tokio::test]
async fn approval_cancel_settles_cancelled_without_execution() {
    let workspace = tempfile::tempdir().unwrap();
    let root = tempfile::tempdir().unwrap();
    let fs = Arc::new(FakeFs::new());
    let sink = Arc::new(RecordingSink::default());
    let approvals = Arc::new(MockApprovals::blocking());
    let clock = Arc::new(MockClock::default());
    let policy =
        PolicyEngine::with_protected_paths(workspace.path(), Vec::<PathBuf>::new()).unwrap();
    let pipeline = ToolPipeline::new(ToolPipelineConfig {
        session_id: session_id(),
        policy,
        redactor: SecretRedactor::empty(),
        sessions_root: root.path().to_path_buf(),
        budget: ContextBudget::default(),
        fs,
        sink: shared_sink(&sink),
        approvals,
        permission_mode: PermissionMode::WorkspaceWrite,
        shell_priority: ShellPriority::Low,
    })
    .with_clock(shared_clock(&clock));
    pipeline.set_step_context(step_context());
    let cancel = CancelToken::new();
    let cancel_task = cancel.clone();
    let canceller = tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        cancel_task.cancel();
    });
    let result = pipeline
        .invoke(call_id(), shell_call("touch cancelled-marker"), cancel)
        .await;
    canceller.await.unwrap();
    assert!(matches!(result, Err(ToolError::Cancelled)));
    assert!(
        !workspace.path().join("cancelled-marker").exists(),
        "cancelled approval never executes"
    );
    assert_eq!(clock.pauses(), 1);
    let batches = sink.batches();
    assert_eq!(batches.len(), 3);
    assert!(matches!(
        batches[0][0],
        SessionEvent::ApprovalRequested { .. }
    ));
    match &batches[1][0] {
        SessionEvent::ApprovalDecided {
            decision,
            decided_by,
            ..
        } => {
            assert_eq!(*decision, ApprovalDecision::Deny);
            assert_eq!(*decided_by, ApprovalActor::Cancelled);
        }
        other => panic!("unexpected event: {other:?}"),
    }
    assert!(matches!(
        batches[2][1],
        SessionEvent::ToolResult {
            outcome: ToolOutcome::Err(ToolError::Cancelled),
            ..
        }
    ));
}

#[tokio::test]
async fn forced_drop_during_approval_appends_cancelled_decision_and_pair_once() {
    let workspace = tempfile::tempdir().unwrap();
    let root = tempfile::tempdir().unwrap();
    let fs = Arc::new(FakeFs::new());
    let sink = Arc::new(RecordingSink::default());
    let approvals = Arc::new(MockApprovals::blocking());
    let clock = Arc::new(MockClock::default());
    let policy =
        PolicyEngine::with_protected_paths(workspace.path(), Vec::<PathBuf>::new()).unwrap();
    let pipeline = ToolPipeline::new(ToolPipelineConfig {
        session_id: session_id(),
        policy,
        redactor: SecretRedactor::empty(),
        sessions_root: root.path().to_path_buf(),
        budget: ContextBudget::default(),
        fs,
        sink: shared_sink(&sink),
        approvals,
        permission_mode: PermissionMode::WorkspaceWrite,
        shell_priority: ShellPriority::Low,
    })
    .with_clock(shared_clock(&clock));
    pipeline.set_step_context(step_context());
    let timed = tokio::time::timeout(
        std::time::Duration::from_millis(50),
        pipeline.invoke(
            call_id(),
            shell_call("touch dropped-marker"),
            CancelToken::new(),
        ),
    )
    .await;
    assert!(
        timed.is_err(),
        "blocking approval must time out and drop the binding future"
    );
    assert!(
        !workspace.path().join("dropped-marker").exists(),
        "forced drop never executes the shell handler"
    );
    assert_eq!(clock.pauses(), 1, "approval wait paused the clock once");
    let batches = sink.batches();
    assert_eq!(
        batches.len(),
        3,
        "forced drop appends request, decision, and one call/result pair"
    );
    assert!(matches!(
        batches[0][0],
        SessionEvent::ApprovalRequested { .. }
    ));
    match &batches[1][0] {
        SessionEvent::ApprovalDecided {
            decision,
            decided_by,
            ..
        } => {
            assert_eq!(*decision, ApprovalDecision::Deny);
            assert_eq!(*decided_by, ApprovalActor::Cancelled);
        }
        other => panic!("unexpected event: {other:?}"),
    }
    assert_eq!(
        batches[2].len(),
        2,
        "tool/call and tool/result stay one atomic batch"
    );
    assert!(matches!(batches[2][0], SessionEvent::ToolCall { .. }));
    assert!(matches!(
        batches[2][1],
        SessionEvent::ToolResult {
            outcome: ToolOutcome::Err(ToolError::Cancelled),
            ..
        }
    ));
}

#[tokio::test]
async fn dropped_unpolled_binding_future_still_settles_cancelled_pair_once() {
    let h = harness(
        PermissionMode::DangerFullAccess,
        vec![],
        SecretRedactor::empty(),
    );
    let future = h.pipeline.invoke(
        call_id(),
        shell_call("touch dropped-marker"),
        CancelToken::new(),
    );
    drop(future);
    assert_eq!(
        h.fs.call_count(),
        0,
        "never-polled call never reaches the handler"
    );
    assert!(
        !h.workspace.path().join("dropped-marker").exists(),
        "never-polled call has no side effects"
    );
    let batches = h.sink.batches();
    assert_eq!(batches.len(), 1, "exactly one call/result batch");
    assert_eq!(batches[0].len(), 2, "pair is atomic");
    assert!(matches!(batches[0][0], SessionEvent::ToolCall { .. }));
    assert!(matches!(
        batches[0][1],
        SessionEvent::ToolResult {
            outcome: ToolOutcome::Err(ToolError::Cancelled),
            ..
        }
    ));
}

#[tokio::test]
async fn typed_validation_errors_are_logged_before_execution() {
    let h = harness(
        PermissionMode::DangerFullAccess,
        vec![],
        SecretRedactor::empty(),
    );
    let invalid_timeout = HostToolCall::ShellExec(ShellExecArgs {
        command: "touch invalid-marker".to_owned(),
        cwd: None,
        timeout_ms: Some(600_001),
    });
    let result = h
        .pipeline
        .invoke(call_id(), invalid_timeout, CancelToken::new())
        .await;
    assert!(matches!(result, Err(ToolError::Validation { .. })));
    assert!(
        !h.workspace.path().join("invalid-marker").exists(),
        "validation failure never executes"
    );
    let batches = h.sink.batches();
    assert_eq!(batches.len(), 1);
    assert!(matches!(
        batches[0][1],
        SessionEvent::ToolResult {
            outcome: ToolOutcome::Err(ToolError::Validation { .. }),
            ..
        }
    ));
    let invalid_recall = HostToolCall::ContextRecall(ContextRecallArgs {
        block_id: BlockId::new(0),
        offset: None,
        limit: Some(99_999),
    });
    let recall_result = h
        .pipeline
        .invoke(call_id(), invalid_recall, CancelToken::new())
        .await;
    assert!(matches!(recall_result, Err(ToolError::Validation { .. })));
    let unavailable_compact = h
        .pipeline
        .invoke(
            call_id(),
            HostToolCall::ContextCompact(ContextCompactArgs {
                ranges: None,
                drop_images_before: None,
            }),
            CancelToken::new(),
        )
        .await;
    assert!(matches!(
        unavailable_compact,
        Err(ToolError::Validation { .. })
    ));
}

#[tokio::test]
async fn one_redaction_pass_scrubs_results_errors_and_logged_events() {
    let redactor = SecretRedactor::new(["pipeline-canary"]).unwrap();
    let h = harness(PermissionMode::DangerFullAccess, vec![], redactor);
    let result = h
        .pipeline
        .invoke(
            call_id(),
            shell_call("printf pipeline-canary"),
            CancelToken::new(),
        )
        .await
        .unwrap();
    match &result {
        HostToolOutput::ShellExec(output) => {
            assert_eq!(output.stdout, "[REDACTED]");
            assert!(!output.stdout.contains("pipeline-canary"));
        }
        other => panic!("unexpected output: {other:?}"),
    }
    let logged = serde_json::to_string(&h.sink.events()).unwrap();
    assert!(
        !logged.contains("pipeline-canary"),
        "logged call arguments and results are redacted"
    );
    assert!(logged.contains("[REDACTED]"), "redaction marker is logged");

    let failing_redactor = SecretRedactor::new(["error-canary"]).unwrap();
    let failing_fs = Arc::new(FakeFs::failing("boom error-canary"));
    let root = tempfile::tempdir().unwrap();
    let workspace = tempfile::tempdir().unwrap();
    let sink = Arc::new(RecordingSink::default());
    let policy =
        PolicyEngine::with_protected_paths(workspace.path(), Vec::<PathBuf>::new()).unwrap();
    let pipeline = ToolPipeline::new(ToolPipelineConfig {
        session_id: session_id(),
        policy,
        redactor: failing_redactor,
        sessions_root: root.path().to_path_buf(),
        budget: ContextBudget::default(),
        fs: failing_fs,
        sink: shared_sink(&sink),
        approvals: Arc::new(MockApprovals::new(vec![])),
        permission_mode: PermissionMode::DangerFullAccess,
        shell_priority: ShellPriority::Low,
    });
    pipeline.set_step_context(step_context());
    let error = pipeline
        .invoke(
            call_id(),
            HostToolCall::FsRead(FsReadArgs {
                end_line: None,
                force: None,
                path: "x".to_owned(),
                offset: None,
                limit: None,
            }),
            CancelToken::new(),
        )
        .await
        .unwrap_err();
    assert_eq!(error.to_string(), "boom [REDACTED]");
    let logged_errors = serde_json::to_string(&sink.events()).unwrap();
    assert!(!logged_errors.contains("error-canary"));
}

#[tokio::test]
async fn approval_prompt_and_log_redact_secrets() {
    let redactor = SecretRedactor::new(["prompt-canary"]).unwrap();
    let h = harness(
        PermissionMode::WorkspaceWrite,
        vec![ApprovalOutcome::Decided(ApprovalDecision::Once)],
        redactor,
    );
    let result = h
        .pipeline
        .invoke(
            call_id(),
            shell_call("printf prompt-canary"),
            CancelToken::new(),
        )
        .await
        .unwrap();
    match &result {
        HostToolOutput::ShellExec(output) => {
            assert_eq!(output.stdout, "[REDACTED]");
        }
        other => panic!("unexpected output: {other:?}"),
    }
    let prompts = h.approvals.prompts();
    assert_eq!(prompts.len(), 1);
    match &prompts[0].call {
        HostToolCall::ShellExec(args) => {
            assert_eq!(
                args.command, "printf [REDACTED]",
                "approval card is sanitized of secrets"
            );
        }
        other => panic!("unexpected prompt call: {other:?}"),
    }
    let logged = serde_json::to_string(&h.sink.events()).unwrap();
    assert!(
        !logged.contains("prompt-canary"),
        "log is sanitized of secrets"
    );
}

#[tokio::test]
async fn context_tools_run_through_pipeline_with_real_session_log() {
    let workspace = tempfile::tempdir().unwrap();
    let root = tempfile::tempdir().unwrap();
    let dir = SessionDir::for_session(root.path(), &session_id());
    dir.ensure_layout().unwrap();
    let log = JsonlLog::for_session(&dir);
    let header: SessionHeader = serde_json::from_value(serde_json::json!({
        "kind": "header",
        "format": 1,
        "session_id": session_id().to_string(),
        "created_at": "2026-01-02T03:04:05.006Z",
        "workspace": workspace.path().to_string_lossy(),
        "app_version": "0.0.0",
    }))
    .unwrap();
    log.create(&header).unwrap();
    let initial = vec![
        SessionEvent::AssistantMessage {
            turn_id: turn_id(),
            step_id: step_id(),
            content: vec![AssistantPart::Text {
                text: "hello from log".to_owned(),
            }],
            provider_items: vec![],
            finish_reason: None,
        },
        SessionEvent::BlockCompleted {
            block_id: BlockId::new(0),
            first_seq: Seq(0),
            last_seq: Seq(0),
            chars: 14,
            tool_results: 0,
            tools: BTreeMap::new(),
            preview: "hello from log".to_owned(),
        },
    ];
    let envelopes: Vec<EventEnvelope> = initial
        .into_iter()
        .enumerate()
        .map(|(index, event)| {
            let mut value = serde_json::to_value(&event).unwrap();
            let map = value.as_object_mut().unwrap();
            map.insert("seq".to_owned(), serde_json::json!(index as u64));
            map.insert(
                "ts".to_owned(),
                serde_json::json!("2026-01-02T03:04:05.006Z"),
            );
            serde_json::from_value(value).unwrap()
        })
        .collect();
    log.append_batch(&envelopes).unwrap();
    let sink = Arc::new(FileSink::open(JsonlLog::for_session(&dir)));
    let policy =
        PolicyEngine::with_protected_paths(workspace.path(), Vec::<PathBuf>::new()).unwrap();
    let pipeline = ToolPipeline::new(ToolPipelineConfig {
        session_id: session_id(),
        policy,
        redactor: SecretRedactor::empty(),
        sessions_root: root.path().to_path_buf(),
        budget: ContextBudget::default(),
        fs: Arc::new(FakeFs::new()),
        sink,
        approvals: Arc::new(MockApprovals::new(vec![])),
        permission_mode: PermissionMode::ReadOnly,
        shell_priority: ShellPriority::Low,
    });
    pipeline.set_step_context(step_context());
    let recall = pipeline
        .invoke(
            CallId::try_new("call_recall".to_owned()).unwrap(),
            HostToolCall::ContextRecall(ContextRecallArgs {
                block_id: BlockId::new(0),
                offset: None,
                limit: None,
            }),
            CancelToken::new(),
        )
        .await
        .unwrap();
    match recall {
        HostToolOutput::ContextRecall(output) => {
            assert_eq!(output.text, "hello from log");
            assert_eq!(output.total_chars, 14);
        }
        other => panic!("unexpected output: {other:?}"),
    }
    let stats = pipeline
        .invoke(
            CallId::try_new("call_stats".to_owned()).unwrap(),
            HostToolCall::ContextStats(ContextStatsArgs::default()),
            CancelToken::new(),
        )
        .await
        .unwrap();
    match stats {
        HostToolOutput::ContextStats(stats) => {
            assert_eq!(stats.effective_input_tokens, 869_952);
            assert_eq!(stats.compactable.count, 1);
            assert_eq!(stats.compactable.from(), Some(BlockId::new(0)));
        }
        other => panic!("unexpected output: {other:?}"),
    }
    let prefix = log.read_valid_prefix().unwrap();
    assert_eq!(prefix.events.len(), 6, "two calls logged atomically");
    assert!(matches!(
        prefix.events[2].event,
        SessionEvent::ToolCall { .. }
    ));
    assert!(matches!(
        prefix.events[3].event,
        SessionEvent::ToolResult { .. }
    ));
    assert!(matches!(
        prefix.events[4].event,
        SessionEvent::ToolCall { .. }
    ));
    assert!(matches!(
        prefix.events[5].event,
        SessionEvent::ToolResult { .. }
    ));
}

#[tokio::test]
async fn tool_executor_runs_policy_without_event_logging() {
    let h = harness(PermissionMode::ReadOnly, vec![], SecretRedactor::empty());
    let ctx = h.pipeline.tool_context();
    let allowed = ToolExecutor::execute(
        &h.pipeline,
        &ctx,
        HostToolCall::FsRead(FsReadArgs {
            end_line: None,
            force: None,
            path: "file.txt".to_owned(),
            offset: None,
            limit: None,
        }),
        CancelToken::new(),
    )
    .await
    .unwrap();
    assert!(matches!(allowed, HostToolOutput::FsRead(_)));
    assert_eq!(h.fs.call_count(), 1);
    assert!(h.sink.batches().is_empty(), "ToolExecutor emits no events");
    let denied = ToolExecutor::execute(
        &h.pipeline,
        &ctx,
        HostToolCall::FsWrite(FsWriteArgs {
            path: "blocked.txt".to_owned(),
            content: "nope".to_owned(),
            expected_sha256: None,
        }),
        CancelToken::new(),
    )
    .await;
    assert!(matches!(denied, Err(ToolError::PermissionDenied { .. })));
    assert_eq!(h.fs.call_count(), 1, "denied ToolExecutor call never runs");
}

#[tokio::test]
async fn binding_host_requires_an_active_step_context() {
    let h = harness(
        PermissionMode::DangerFullAccess,
        vec![],
        SecretRedactor::empty(),
    );
    h.pipeline.clear_step_context();
    let result = h
        .pipeline
        .invoke(
            call_id(),
            HostToolCall::FsRead(FsReadArgs {
                end_line: None,
                force: None,
                path: "file.txt".to_owned(),
                offset: None,
                limit: None,
            }),
            CancelToken::new(),
        )
        .await;
    assert!(matches!(result, Err(ToolError::Io { .. })));
    assert_eq!(
        h.fs.call_count(),
        0,
        "no handler ran without a step context"
    );
    assert!(h.sink.batches().is_empty(), "no events were emitted");
}

#[tokio::test]
async fn context_compact_delegates_to_the_injected_handler() {
    struct StubCompactor;
    impl CompactionHandler for StubCompactor {
        fn compact(
            &self,
            _ctx: &ToolContext,
            _args: ContextCompactArgs,
        ) -> Result<ContextStats, ToolError> {
            Ok(ContextStats {
                last_input_tokens: None,
                last_cached_input_tokens: None,
                session_cache: harutal_core::compaction::CacheUsage::default(),
                since_compaction_cache: harutal_core::compaction::CacheUsage::default(),
                protected_user_seq: None,
                context_window: NonZeroU64::new(1_000_000).unwrap(),
                output_limit_tokens: NonZeroU64::new(128_000).unwrap(),
                effective_input_tokens: 869_952,
                reminder_ratio: harutal_core::compaction::Ratio::try_new(0.4).unwrap(),
                hard_push_ratio: harutal_core::compaction::Ratio::try_new(0.5).unwrap(),
                enforce_ratio: harutal_core::compaction::Ratio::try_new(0.6).unwrap(),
                complete_ratio: harutal_core::compaction::Ratio::try_new(0.8).unwrap(),
                tier_thresholds: None,
                images: harutal_core::compaction::ImageAggregate::default(),
                compactable: harutal_core::compaction::CompactableAggregate::default(),
                summaries: harutal_core::compaction::SummaryAggregate::default(),
                memory: None,
                user_sources: None,
                range: Some(RangeStats {
                    from: BlockId::new(0),
                    to: BlockId::new(0),
                    chars: 0,
                    tool_results: 0,
                    blocks_total: 0,
                    blocks_offset: 0,
                    truncated: false,
                    blocks: Vec::<BlockStatsRow>::new(),
                    summaries: Vec::new(),
                }),
                chars_freed: None,
            })
        }
    }
    let workspace = tempfile::tempdir().unwrap();
    let root = tempfile::tempdir().unwrap();
    let policy =
        PolicyEngine::with_protected_paths(workspace.path(), Vec::<PathBuf>::new()).unwrap();
    let pipeline = ToolPipeline::new(ToolPipelineConfig {
        session_id: session_id(),
        policy,
        redactor: SecretRedactor::empty(),
        sessions_root: root.path().to_path_buf(),
        budget: ContextBudget::default(),
        fs: Arc::new(FakeFs::new()),
        sink: Arc::new(RecordingSink::default()),
        approvals: Arc::new(MockApprovals::new(vec![])),
        permission_mode: PermissionMode::ReadOnly,
        shell_priority: ShellPriority::Low,
    })
    .with_compactor(Arc::new(StubCompactor));
    pipeline.set_step_context(step_context());
    let result = pipeline
        .invoke(
            call_id(),
            HostToolCall::ContextCompact(ContextCompactArgs {
                ranges: None,
                drop_images_before: None,
            }),
            CancelToken::new(),
        )
        .await
        .unwrap();
    match result {
        HostToolOutput::ContextCompact(stats) => {
            assert_eq!(stats.effective_input_tokens, 869_952);
            assert!(stats.range.is_some());
        }
        other => panic!("unexpected output: {other:?}"),
    }
}

#[test]
fn approval_ids_are_unique_uuidv7_values() {
    let first = next_approval_id();
    let second = next_approval_id();
    assert_ne!(first, second, "approval ids are unique");
    assert_eq!(first.get_version_num(), 7, "approval ids are UUIDv7");
}

fn session_id_b() -> SessionId {
    "00000000-0000-7000-8000-0000000000bb".parse().unwrap()
}

fn worker_binary() -> PathBuf {
    worker::resolve_worker_binary().unwrap_or_else(|error| panic!("{error}"))
}

fn real_pipeline(
    workspace: &TempDir,
    root: &TempDir,
    session: SessionId,
) -> (Arc<ToolPipeline>, Arc<RecordingSink>) {
    let policy =
        PolicyEngine::with_protected_paths(workspace.path(), Vec::<PathBuf>::new()).unwrap();
    let fs: Arc<dyn FsToolHandler> = Arc::new(FsExecutor::new(policy.clone()));
    let sink = Arc::new(RecordingSink::default());
    let approvals = Arc::new(MockApprovals::new(vec![]));
    let pipeline = Arc::new(ToolPipeline::new(ToolPipelineConfig {
        session_id: session,
        policy,
        redactor: SecretRedactor::empty(),
        sessions_root: root.path().to_path_buf(),
        budget: ContextBudget::default(),
        fs,
        sink: shared_sink(&sink),
        approvals: shared_approvals(&approvals),
        permission_mode: PermissionMode::DangerFullAccess,
        shell_priority: ShellPriority::Low,
    }));
    pipeline.set_step_context(step_context());
    (pipeline, sink)
}

async fn real_runtime(pipeline: &ToolPipeline) -> Arc<MontyRuntime> {
    Arc::new(
        MontyRuntime::new(
            MontyRuntimeConfig::new(worker_binary())
                .with_tools(pipeline.descriptors().to_vec())
                .with_max_workers(4)
                .with_stop_grace(Duration::from_millis(500)),
        )
        .await
        .unwrap(),
    )
}

async fn run_real_program(
    runtime: &MontyRuntime,
    cwd: &Path,
    session: SessionId,
    pipeline: &ToolPipeline,
    program: &str,
    cancel: CancelToken,
) -> RunOutcome {
    runtime
        .run(
            RunSpec {
                program: program.to_owned(),
                cwd: cwd.to_path_buf(),
                timeout: Duration::from_millis(10_000),
                limits: RunLimits::default(),
                state_owner: session,
                memory: Default::default(),
            },
            pipeline,
            cancel,
        )
        .await
}

const TEST_CHUNK_BYTES: usize = 64 * 1024;

fn write_scan_fixture(workspace: &Path, name: &str) {
    let fixture = workspace.join(name);
    std::fs::create_dir_all(&fixture).unwrap();
    std::fs::write(
        fixture.join("a-big.txt"),
        "a\n".repeat(TEST_CHUNK_BYTES * 8),
    )
    .unwrap();
    for index in 0..64 {
        let content = if index == 63 {
            "needle\n"
        } else {
            "plain text\n"
        };
        std::fs::write(fixture.join(format!("b-{index:03}.txt")), content).unwrap();
    }
    std::fs::write(workspace.join("control.txt"), "control").unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn code_mode_grep_cancellation_stops_mid_scan_and_settles_once() {
    let workspace = tempfile::tempdir().unwrap();
    let root = tempfile::tempdir().unwrap();
    write_scan_fixture(workspace.path(), "codemode-stop-fixture");
    let session_a = session_id();
    let session_b = session_id_b();
    let (pipeline_a, sink_a) = real_pipeline(&workspace, &root, session_a);
    let (pipeline_b, sink_b) = real_pipeline(&workspace, &root, session_b);
    let runtime = real_runtime(&pipeline_a).await;

    let b_first = run_real_program(
        &runtime,
        workspace.path(),
        session_b,
        &pipeline_b,
        "1 + 1",
        CancelToken::new(),
    )
    .await;
    assert_eq!(
        b_first,
        RunOutcome::Success {
            value: Some(ProgramValue::Int(2)),
            logs: String::new(),
        }
    );
    let b_pid = runtime.worker_pid(session_b).unwrap();

    let probe = test_hooks::install("codemode-stop-fixture", 1);
    let cancel_a = CancelToken::new();
    let cancel_a_task = cancel_a.clone();
    let runtime_a = Arc::clone(&runtime);
    let pipeline_a_task = Arc::clone(&pipeline_a);
    let cwd = workspace.path().to_path_buf();
    let handle = tokio::spawn(async move {
        run_real_program(
            &runtime_a,
            &cwd,
            session_a,
            &pipeline_a_task,
            "import asyncio\nresult = await tools.fs.grep(pattern='needle', path='codemode-stop-fixture')\nlen(result['matches'])",
            cancel_a_task,
        )
        .await
    });
    assert!(
        probe.wait_reached_for(Duration::from_secs(5)),
        "grep never reached the first chunk checkpoint"
    );
    assert_eq!(probe.chunks(), 1);
    assert_eq!(probe.files(), 1);
    assert_eq!(probe.active(), 1);

    let b_second = tokio::time::timeout(
        Duration::from_secs(5),
        run_real_program(
            &runtime,
            workspace.path(),
            session_b,
            &pipeline_b,
            "len((await tools.fs.read(path='control.txt'))['content'])",
            CancelToken::new(),
        ),
    )
    .await
    .expect("session B stalled behind session A's scan");
    assert_eq!(
        b_second,
        RunOutcome::Success {
            value: Some(ProgramValue::Int(7)),
            logs: String::new(),
        },
        "session B must keep working while session A scans"
    );

    let cancelled_at = Instant::now();
    cancel_a.cancel();
    probe.release();
    let outcome = tokio::time::timeout(Duration::from_secs(5), handle)
        .await
        .expect("stop did not settle")
        .unwrap();
    let cancel_latency = cancelled_at.elapsed();
    assert!(
        matches!(
            outcome,
            RunOutcome::Failure {
                kind: RunFailureKind::Abort,
                ..
            }
        ),
        "expected abort, got {outcome:?}"
    );
    assert_eq!(
        probe.chunks(),
        1,
        "scan must stop after the checkpoint chunk instead of reading the fixture"
    );
    assert_eq!(probe.files(), 1, "no other fixture file is entered");
    assert!(
        cancel_latency < Duration::from_secs(1),
        "stop took {cancel_latency:?} after cancel"
    );

    let batches = sink_a.batches();
    assert_eq!(
        batches.len(),
        1,
        "one started host call settles exactly once: {batches:?}"
    );
    assert_eq!(batches[0].len(), 2, "tool/call and tool/result are atomic");
    assert!(matches!(batches[0][0], SessionEvent::ToolCall { .. }));
    match &batches[0][1] {
        SessionEvent::ToolResult {
            outcome: ToolOutcome::Err(ToolError::Cancelled),
            ..
        } => {}
        other => panic!("expected one cancelled result, got {other:?}"),
    }

    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(
        sink_a.batches().len(),
        1,
        "no result arrives after settlement"
    );
    let deadline = Instant::now() + Duration::from_secs(1);
    while probe.active() != 0 && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(probe.active(), 0, "blocking scan task leaked after stop");

    let next_a = run_real_program(
        &runtime,
        workspace.path(),
        session_a,
        &pipeline_a,
        "result = await tools.fs.read(path='control.txt')\nresult['content']",
        CancelToken::new(),
    )
    .await;
    assert_eq!(
        next_a,
        RunOutcome::Success {
            value: Some(ProgramValue::Str("control".to_owned())),
            logs: String::new(),
        },
        "session A must be usable on the next turn after stop"
    );

    let b_third = run_real_program(
        &runtime,
        workspace.path(),
        session_b,
        &pipeline_b,
        "2 + 3",
        CancelToken::new(),
    )
    .await;
    assert_eq!(
        b_third,
        RunOutcome::Success {
            value: Some(ProgramValue::Int(5)),
            logs: String::new(),
        }
    );
    assert_eq!(
        runtime.worker_pid(session_b),
        Some(b_pid),
        "session B worker survives session A's stop"
    );
    assert_eq!(sink_b.batches().len(), 1, "session B settled its one read");
    runtime.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn code_mode_grep_completes_normally_without_cancel() {
    let workspace = tempfile::tempdir().unwrap();
    let root = tempfile::tempdir().unwrap();
    write_scan_fixture(workspace.path(), "codemode-stop-fixture-normal");
    let session = session_id();
    let (pipeline, sink) = real_pipeline(&workspace, &root, session);
    let runtime = real_runtime(&pipeline).await;
    let probe = test_hooks::install("codemode-stop-fixture-normal", usize::MAX);

    let outcome = run_real_program(
        &runtime,
        workspace.path(),
        session,
        &pipeline,
        "import asyncio\nresult = await tools.fs.grep(pattern='needle', path='codemode-stop-fixture-normal')\nlen(result['matches'])",
        CancelToken::new(),
    )
    .await;
    assert_eq!(
        outcome,
        RunOutcome::Success {
            value: Some(ProgramValue::Int(1)),
            logs: String::new(),
        }
    );
    assert_eq!(probe.files(), 65, "grep traversed every fixture file");
    assert!(
        probe.chunks() >= 65,
        "grep read chunks across the whole fixture, got {}",
        probe.chunks()
    );
    assert_eq!(probe.active(), 0);

    let batches = sink.batches();
    assert_eq!(batches.len(), 1);
    match &batches[0][1] {
        SessionEvent::ToolResult {
            outcome: ToolOutcome::Ok(ToolResultPayload::HostTool(HostToolOutput::FsGrep(output))),
            ..
        } => assert_eq!(output.matches.len(), 1),
        other => panic!("expected successful grep result, got {other:?}"),
    }
    runtime.close().await;
}

#[test]
fn pipeline_descriptors_match_active_descriptors_and_keep_fake_fs() {
    let root = tempfile::tempdir().unwrap();
    let sessions_root = tempfile::tempdir().unwrap();
    let outer = root.path().join("outer");
    let subdir = outer.join("sub");
    let worktree = root.path().join("worktree");
    let plain = root.path().join("plain");
    std::fs::create_dir_all(outer.join(".git")).unwrap();
    std::fs::create_dir_all(&subdir).unwrap();
    std::fs::create_dir_all(&worktree).unwrap();
    std::fs::write(worktree.join(".git"), "gitdir: elsewhere\n").unwrap();
    std::fs::create_dir_all(&plain).unwrap();

    for workspace in [&outer, &worktree, &plain, &subdir] {
        for subagents_enabled in [false, true] {
            for ast_tools_enabled in [false, true] {
                let policy =
                    PolicyEngine::with_protected_paths(workspace, Vec::<PathBuf>::new()).unwrap();
                let fs: Arc<dyn FsToolHandler> = Arc::new(FsExecutor::new(policy.clone()));
                let pipeline = ToolPipeline::new(ToolPipelineConfig {
                    session_id: session_id(),
                    policy,
                    redactor: SecretRedactor::empty(),
                    sessions_root: sessions_root.path().to_path_buf(),
                    budget: ContextBudget::default(),
                    fs,
                    sink: Arc::new(RecordingSink::default()),
                    approvals: Arc::new(MockApprovals::new(vec![])),
                    permission_mode: PermissionMode::WorkspaceWrite,
                    shell_priority: ShellPriority::Low,
                })
                .with_ast_tools_enabled(ast_tools_enabled)
                .with_subagents_enabled(subagents_enabled);
                assert_eq!(
                    pipeline.descriptors(),
                    crate::tools::active_descriptors(
                        workspace,
                        subagents_enabled,
                        ast_tools_enabled
                    )
                    .as_slice(),
                    "pipeline descriptors must match active_descriptors for {} (subagents={subagents_enabled}, ast={ast_tools_enabled})",
                    workspace.display()
                );
            }
        }
    }

    let policy = PolicyEngine::with_protected_paths(&plain, Vec::<PathBuf>::new()).unwrap();
    let fake_fs = Arc::new(FakeFs::new());
    let pipeline = ToolPipeline::new(ToolPipelineConfig {
        session_id: session_id(),
        policy,
        redactor: SecretRedactor::empty(),
        sessions_root: sessions_root.path().to_path_buf(),
        budget: ContextBudget::default(),
        fs: shared_fs(&fake_fs),
        sink: Arc::new(RecordingSink::default()),
        approvals: Arc::new(MockApprovals::new(vec![])),
        permission_mode: PermissionMode::WorkspaceWrite,
        shell_priority: ShellPriority::Low,
    });
    assert_eq!(
        &pipeline.descriptors()[..2],
        fake_fs_descriptors().as_slice(),
        "pipeline must keep config.fs.descriptors() from injected fakes"
    );
    assert!(
        pipeline
            .descriptors()
            .iter()
            .all(|d| !d.name.as_ref().starts_with("git.")),
        "non-git workspace must not advertise git.* in ToolPipeline"
    );
}
