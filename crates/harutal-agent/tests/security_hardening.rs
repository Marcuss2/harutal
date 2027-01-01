//! Adversarial security, policy, credential-boundary, and image-safety regression tests.
//!
//! Covers redaction canaries (provider HTTP errors, shell stdout/stderr, fs.read, context.recall,
//! diagnostics/logs), credential-file file-tool denial in every mode, path containment
//! (nested/dangling/chained symlinks, `..` traversal, `.git` write protection), exact-call shell
//! session grant isolation, profile-less bash, and image safety (malformed headers, disguised
//! formats, >40M pixel bombs, zero base64 in events.jsonl, zero image bytes reaching Monty).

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
use std::io;
use std::num::{NonZeroU32, NonZeroU64};
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use common::{HarnessEnvironment, HarnessOptions, HarnessResult};
use harutal_agent::protocol::AgentError;
use harutal_agent::{
    ApprovalChannel, ApprovalOutcome, ContextBudget, ContextTools, EventSink, FsExecutor,
    FsToolHandler, PolicyEngine, SecretRedactor, SessionActor, SessionGrantStore, ShellEnvironment,
    ShellExecutor, StepContext, ToolPipeline, ToolPipelineConfig, UiEvent, UserImageAttachment,
};
use harutal_config::schema::ShellPriority;
use harutal_config::xdg::XdgRoots;
use harutal_core::SecretString;
use harutal_core::content::{
    AssistantPart, ImageMediaType, ImageRef, OriginIdentity, UserContentPart,
};
use harutal_core::error::{ImageError, ToolError};
use harutal_core::events::{
    EventEnvelope, LogRecord, SessionEvent, ToolOutcome, ToolResultPayload, TurnEndReason,
};
use harutal_core::ids::{
    ApiProtocol, BaseUrl, BlockId, CallId, ModelId, ProviderId, Seq, SessionId, Sha256Digest,
    StepId, ToolName, TurnId,
};
use harutal_core::llm::{
    EventStream, GenerateRequest, HistoryItem, ModelCapabilities, ProviderError, RequestProtocol,
    StreamEvent, WireToolMode,
};
use harutal_core::policy::{
    ApprovalDecision, ApprovalPrompt, PermissionMode, PolicyDecision, SessionGrantKey,
};
use harutal_core::tools::{
    ContextRecallArgs, FsEditArgs, FsGlobArgs, FsGrepArgs, FsListArgs, FsReadArgs, FsWriteArgs,
    HostToolCall, HostToolOutput, ShellExecArgs,
};
use harutal_core::traits::{BindingHost as _, BlobReader, CancelToken, LlmClient as _};
use harutal_llm::HttpLlmClient;
use harutal_llm::ProviderResolver;
use harutal_llm::error::{normalize_http_error, normalize_stream_error, sanitize_message};
use harutal_llm::test_support::{MockOpenAiServer, MockResponse};
use harutal_store::blobs::{BlobLimits, BlobStore, validate_image};
use harutal_store::{JsonlLog, JsonlWriter, SessionDir, SessionLock, StoreError};
use serde_json::{Value, json};

const EVENTS_TS: &str = "2026-01-02T03:04:05.006Z";
const CANARY: &str = "hrtl-canary-7f3a9c2e1b4d";
const SPECIAL_CANARY: &str = "hrtl/canary+7f3a=9c2e";
const HARNESS_CANARY: &str = "offline-test-secret";
const MODES: [PermissionMode; 3] = [
    PermissionMode::ReadOnly,
    PermissionMode::WorkspaceWrite,
    PermissionMode::DangerFullAccess,
];

fn base64_encode(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut output = String::new();
    for chunk in bytes.chunks(3) {
        let b0 = chunk[0];
        let b1 = chunk.get(1).copied().unwrap_or(0);
        let b2 = chunk.get(2).copied().unwrap_or(0);
        output.push(char::from(ALPHABET[usize::from(b0 >> 2)]));
        output.push(char::from(
            ALPHABET[usize::from(((b0 & 0x03) << 4) | (b1 >> 4))],
        ));
        if chunk.len() > 1 {
            output.push(char::from(
                ALPHABET[usize::from(((b1 & 0x0f) << 2) | (b2 >> 6))],
            ));
        } else {
            output.push('=');
        }
        if chunk.len() > 2 {
            output.push(char::from(ALPHABET[usize::from(b2 & 0x3f)]));
        } else {
            output.push('=');
        }
    }
    output
}

fn percent_encode(text: &str) -> String {
    let mut output = String::new();
    for byte in text.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            output.push(char::from(byte));
        } else {
            output.push_str(&format!("%{byte:02X}"));
        }
    }
    output
}

fn png(width: u32, height: u32) -> Vec<u8> {
    let mut bytes = Vec::new();
    bytes.extend_from_slice(&[0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a]);
    bytes.extend_from_slice(&13u32.to_be_bytes());
    bytes.extend_from_slice(b"IHDR");
    bytes.extend_from_slice(&width.to_be_bytes());
    bytes.extend_from_slice(&height.to_be_bytes());
    bytes.extend_from_slice(&[8, 6, 0, 0, 0]);
    bytes.extend_from_slice(&[0, 0, 0, 0]);
    bytes.extend_from_slice(b"IDAT-PAYLOAD");
    bytes
}

fn png_with_marker(width: u32, height: u32, marker: &str) -> Vec<u8> {
    let mut bytes = png(width, height);
    bytes.extend_from_slice(marker.as_bytes());
    bytes
}

fn jpeg(width: u16, height: u16) -> Vec<u8> {
    let mut bytes = vec![0xFF, 0xD8, 0xFF, 0xC0, 0x00, 0x11, 0x08];
    bytes.extend_from_slice(&height.to_be_bytes());
    bytes.extend_from_slice(&width.to_be_bytes());
    bytes.push(0x03);
    bytes.extend_from_slice(&[0x01, 0x22, 0x00, 0x02, 0x11, 0x01, 0x03, 0x11, 0x01]);
    bytes.extend_from_slice(&[0xFF, 0xD9]);
    bytes
}

fn webp_lossy(width: u16, height: u16) -> Vec<u8> {
    let mut data = vec![0x00, 0x00, 0x00, 0x9D, 0x01, 0x2A];
    data.extend_from_slice(&width.to_le_bytes());
    data.extend_from_slice(&height.to_le_bytes());
    webp_container(b"VP8 ", &data)
}

fn webp_lossless(width: u32, height: u32) -> Vec<u8> {
    let bits = (width - 1) | ((height - 1) << 14);
    let mut data = vec![0x2F];
    data.extend_from_slice(&bits.to_le_bytes());
    webp_container(b"VP8L", &data)
}

fn webp_extended(width: u32, height: u32) -> Vec<u8> {
    let mut data = vec![0x00, 0x00, 0x00, 0x00];
    let w = width - 1;
    let h = height - 1;
    data.extend_from_slice(&[w as u8, (w >> 8) as u8, (w >> 16) as u8]);
    data.extend_from_slice(&[h as u8, (h >> 8) as u8, (h >> 16) as u8]);
    webp_container(b"VP8X", &data)
}

fn webp_container(chunk_id: &[u8; 4], data: &[u8]) -> Vec<u8> {
    let mut bytes = Vec::new();
    bytes.extend_from_slice(b"RIFF");
    let riff_size = 4 + 8 + data.len() as u32;
    bytes.extend_from_slice(&riff_size.to_le_bytes());
    bytes.extend_from_slice(b"WEBP");
    bytes.extend_from_slice(chunk_id);
    bytes.extend_from_slice(&(data.len() as u32).to_le_bytes());
    bytes.extend_from_slice(data);
    bytes
}

fn image_attachment(name: &str, bytes: Vec<u8>) -> UserImageAttachment {
    UserImageAttachment {
        name: Some(name.to_owned()),
        bytes,
    }
}

fn fixed_uuid<T: serde::de::DeserializeOwned>(suffix: u128) -> T {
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

fn create_session_log(dir: &SessionDir, session_id: SessionId, workspace: &Path) -> JsonlLog {
    dir.ensure_layout().unwrap();
    let log = JsonlLog::for_session(dir);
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
    log
}

struct FileSink {
    writer: Mutex<JsonlWriter>,
}

impl FileSink {
    fn new(writer: JsonlWriter) -> Self {
        Self {
            writer: Mutex::new(writer),
        }
    }
}

impl EventSink for FileSink {
    fn append_batch(&self, events: &[SessionEvent]) -> Result<Vec<Seq>, ToolError> {
        let mut writer = self.writer.lock().unwrap();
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

struct ScriptedApprovals {
    decisions: Mutex<VecDeque<ApprovalOutcome>>,
    prompts: Mutex<Vec<ApprovalPrompt>>,
}

impl ScriptedApprovals {
    fn new(decisions: Vec<ApprovalOutcome>) -> Arc<Self> {
        Arc::new(Self {
            decisions: Mutex::new(decisions.into()),
            prompts: Mutex::new(Vec::new()),
        })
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

struct ToolHarness {
    _temp: tempfile::TempDir,
    workspace: PathBuf,
    turn_id: TurnId,
    step_id: StepId,
    parent_call_id: CallId,
    pipeline: Arc<ToolPipeline>,
    approvals: Arc<ScriptedApprovals>,
    _lock: SessionLock,
    events_path: PathBuf,
    call_counter: Mutex<u64>,
}

impl ToolHarness {
    fn new(mode: PermissionMode, redactor: SecretRedactor) -> Self {
        Self::new_with_approvals(mode, redactor, Vec::new())
    }

    fn new_with_approvals(
        mode: PermissionMode,
        redactor: SecretRedactor,
        decisions: Vec<ApprovalOutcome>,
    ) -> Self {
        let temp = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(temp.path()).unwrap();
        let workspace_dir = root.join("workspace");
        let sessions_root = root.join("sessions");
        std::fs::create_dir_all(&workspace_dir).unwrap();
        std::fs::create_dir_all(&sessions_root).unwrap();
        let workspace = std::fs::canonicalize(&workspace_dir).unwrap();
        let policy = PolicyEngine::with_protected_paths(&workspace, Vec::<PathBuf>::new()).unwrap();
        let session_id: SessionId = fixed_uuid(0x30);
        let turn_id: TurnId = fixed_uuid(0x31);
        let step_id: StepId = fixed_uuid(0x32);
        let parent_call_id = CallId::try_new("call_outer_1".to_owned()).unwrap();
        let dir = SessionDir::for_session(&sessions_root, &session_id);
        dir.ensure_layout().unwrap();
        let lock = SessionLock::acquire_writer(&dir).unwrap();
        let log = create_session_log(&dir, session_id, &workspace);
        let writer = JsonlWriter::open(log).unwrap();
        let sink = Arc::new(FileSink::new(writer));
        let sink_trait: Arc<dyn EventSink> = Arc::clone(&sink) as Arc<dyn EventSink>;
        let fs_trait: Arc<dyn FsToolHandler> = Arc::new(FsExecutor::new(policy.clone()));
        let approvals = ScriptedApprovals::new(decisions);
        let approvals_trait: Arc<dyn ApprovalChannel> =
            Arc::clone(&approvals) as Arc<dyn ApprovalChannel>;
        let pipeline = Arc::new(ToolPipeline::new(ToolPipelineConfig {
            session_id,
            policy,
            redactor,
            sessions_root: sessions_root.clone(),
            budget: ContextBudget::default(),
            fs: fs_trait,
            sink: sink_trait,
            approvals: approvals_trait,
            permission_mode: mode,
            shell_priority: ShellPriority::Low,
        }));
        pipeline.set_step_context(StepContext {
            turn_id,
            step_id,
            parent_call_id: parent_call_id.clone(),
        });
        let events_path = dir.events_path();
        Self {
            _temp: temp,
            workspace,
            turn_id,
            step_id,
            parent_call_id,
            pipeline,
            approvals,
            _lock: lock,
            events_path,
            call_counter: Mutex::new(0),
        }
    }

    async fn invoke(&self, call: HostToolCall) -> Result<HostToolOutput, ToolError> {
        let sequence = {
            let mut counter = self.call_counter.lock().unwrap();
            *counter += 1;
            *counter
        };
        let call_id = CallId::try_new(format!("call_nested_{sequence}")).unwrap();
        self.pipeline
            .invoke(call_id, call, CancelToken::new())
            .await
    }

    fn set_mode(&self, mode: PermissionMode) {
        self.pipeline.set_permission_mode(mode);
    }

    fn grant_count(&self) -> usize {
        self.pipeline.grant_count()
    }

    fn end_session(&self) {
        self.pipeline.end_session();
    }

    fn restore_step_context(&self) {
        self.pipeline.set_step_context(StepContext {
            turn_id: self.turn_id,
            step_id: self.step_id,
            parent_call_id: self.parent_call_id.clone(),
        });
    }

    fn events_text(&self) -> String {
        std::fs::read_to_string(&self.events_path).unwrap()
    }
}

struct PolicyFixture {
    _temp: tempfile::TempDir,
    workspace: PathBuf,
    outside_file: PathBuf,
    credentials: PathBuf,
    engine: PolicyEngine,
}

impl PolicyFixture {
    fn new() -> Self {
        let temp = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(temp.path()).unwrap();
        let workspace_dir = root.join("workspace");
        let outside_dir = root.join("outside");
        let data_dir = root.join("xdg-data");
        let config_dir = root.join("xdg-config");
        let state_dir = root.join("xdg-state");
        let cache_dir = root.join("xdg-cache");
        for dir in [
            workspace_dir.join("src"),
            workspace_dir.join(".git/hooks"),
            workspace_dir.join(".github/workflows"),
            workspace_dir.join("nested/inner"),
            workspace_dir.join("sub/.git"),
            outside_dir.clone(),
            data_dir.join("harutal"),
            config_dir.clone(),
            state_dir.clone(),
            cache_dir.clone(),
        ] {
            std::fs::create_dir_all(dir).unwrap();
        }
        std::fs::write(workspace_dir.join("src/main.rs"), "fn main() {}\n").unwrap();
        std::fs::write(workspace_dir.join(".git/config"), "[core]\n").unwrap();
        std::fs::write(workspace_dir.join(".git/hooks/pre-commit"), "#!/bin/sh\n").unwrap();
        std::fs::write(workspace_dir.join("sub/.git/config"), "[core]\n").unwrap();
        std::fs::write(workspace_dir.join(".github/workflows/ci.yml"), "name: ci\n").unwrap();
        std::fs::write(workspace_dir.join(".gitignore"), "target/\n").unwrap();
        std::fs::write(outside_dir.join("secret.txt"), "outside\n").unwrap();
        let credentials_path = data_dir.join("harutal/credentials.toml");
        std::fs::write(&credentials_path, "version = 1\n").unwrap();
        let workspace = std::fs::canonicalize(&workspace_dir).unwrap();
        let outside_file = std::fs::canonicalize(outside_dir.join("secret.txt")).unwrap();
        let credentials = std::fs::canonicalize(&credentials_path).unwrap();
        symlink(&outside_file, workspace.join("nested/inner/outside-file")).unwrap();
        symlink(&outside_dir, workspace.join("nested/dir-link")).unwrap();
        symlink(&outside_file, workspace.join("chain-b")).unwrap();
        symlink(workspace.join("chain-b"), workspace.join("chain-a")).unwrap();
        symlink(outside_dir.join("missing"), workspace.join("dangling")).unwrap();
        symlink(
            workspace.join("missing-inside"),
            workspace.join("dangling-inside"),
        )
        .unwrap();
        symlink(workspace.join("loop-b"), workspace.join("loop-a")).unwrap();
        symlink(workspace.join("loop-a"), workspace.join("loop-b")).unwrap();
        symlink(workspace.join("src/main.rs"), workspace.join("inside-link")).unwrap();
        symlink(workspace.join(".git/config"), workspace.join("git-link")).unwrap();
        symlink(&credentials, workspace.join("cred-link")).unwrap();
        std::fs::hard_link(&credentials, workspace.join("cred-hardlink")).unwrap();
        symlink(workspace.join("src"), workspace.join("src-link")).unwrap();
        let roots = XdgRoots::from_paths(
            Some(&root),
            Some(&config_dir),
            Some(&data_dir),
            Some(&state_dir),
            Some(&cache_dir),
        )
        .unwrap();
        let engine = PolicyEngine::with_xdg_roots(&workspace, &roots).unwrap();
        Self {
            _temp: temp,
            workspace,
            outside_file,
            credentials,
            engine,
        }
    }

    fn evaluate(
        &self,
        call: &HostToolCall,
        mode: PermissionMode,
    ) -> Result<PolicyDecision, ToolError> {
        self.engine.evaluate(call, mode, &SessionGrantStore::new())
    }

    fn evaluate_with(
        &self,
        call: &HostToolCall,
        mode: PermissionMode,
        grants: &SessionGrantStore,
    ) -> Result<PolicyDecision, ToolError> {
        self.engine.evaluate(call, mode, grants)
    }
}

fn read_call(path: &str) -> HostToolCall {
    HostToolCall::FsRead(FsReadArgs {
        end_line: None,
        force: None,
        path: path.to_owned(),
        offset: None,
        limit: None,
    })
}

fn write_call(path: &str, content: &str) -> HostToolCall {
    HostToolCall::FsWrite(FsWriteArgs {
        path: path.to_owned(),
        content: content.to_owned(),
        expected_sha256: None,
    })
}

fn edit_call(path: &str) -> HostToolCall {
    HostToolCall::FsEdit(FsEditArgs {
        path: path.to_owned(),
        old_string: Some("old".to_owned()),
        new_string: Some("new".to_owned()),
        replace_all: None,
        edits: None,
        expected_sha256: None,
    })
}

fn list_call(path: Option<&str>) -> HostToolCall {
    HostToolCall::FsList(FsListArgs {
        path: path.map(str::to_owned),
    })
}

fn glob_call(pattern: &str, path: Option<&str>) -> HostToolCall {
    HostToolCall::FsGlob(FsGlobArgs {
        pattern: pattern.to_owned(),
        path: path.map(str::to_owned),
        include_ignored: None,
    })
}

fn grep_call(pattern: &str, path: Option<&str>) -> HostToolCall {
    HostToolCall::FsGrep(FsGrepArgs {
        paths: None,
        before_context: None,
        after_context: None,
        pattern: pattern.to_owned(),
        path: path.map(str::to_owned),
        glob: None,
        limit: None,
        include_ignored: None,
    })
}

fn shell_call(command: &str, cwd: Option<&str>) -> HostToolCall {
    HostToolCall::ShellExec(ShellExecArgs {
        command: command.to_owned(),
        cwd: cwd.map(str::to_owned),
        timeout_ms: None,
    })
}

fn tool_context(workspace: &Path, mode: PermissionMode) -> harutal_core::policy::ToolContext {
    harutal_core::policy::ToolContext {
        session_id: fixed_uuid(0x30),
        workspace_root: workspace.to_path_buf(),
        permission_mode: mode,
    }
}

fn assert_allow(result: Result<PolicyDecision, ToolError>) {
    assert_eq!(result.unwrap(), PolicyDecision::Allow, "expected allow");
}

fn assert_deny(result: Result<PolicyDecision, ToolError>, needle: &str) {
    match result.unwrap() {
        PolicyDecision::Deny { reason } => {
            assert!(
                reason.contains(needle),
                "reason {reason:?} lacks {needle:?}"
            );
        }
        other => panic!("expected deny, got {other:?}"),
    }
}

fn assert_ask(result: Result<PolicyDecision, ToolError>) -> SessionGrantKey {
    match result.unwrap() {
        PolicyDecision::Ask { grant_key, .. } => grant_key,
        other => panic!("expected ask, got {other:?}"),
    }
}

fn assert_path_escape<T: std::fmt::Debug>(result: Result<T, ToolError>) {
    match result {
        Err(ToolError::PathEscape { .. }) => {}
        other => panic!("expected PATH_ESCAPE, got {other:?}"),
    }
}

fn assert_permission_denied(result: Result<HostToolOutput, ToolError>, needle: &str) {
    match result {
        Err(ToolError::PermissionDenied { reason, .. }) => {
            assert!(
                reason.contains(needle),
                "denial reason {reason:?} lacks {needle:?}"
            );
        }
        other => panic!("expected PERMISSION_DENIED, got {other:?}"),
    }
}

fn assert_turn_complete(ui_events: &[UiEvent], label: &str) {
    assert!(
        ui_events.iter().any(|event| matches!(
            event,
            UiEvent::EventAppended(harutal_core::events::EventEnvelope {
                event: SessionEvent::TurnEnd {
                    reason: TurnEndReason::Complete,
                    ..
                },
                ..
            })
        )),
        "{label}: turn must complete"
    );
}

fn sse_frame(event: &str, data: &Value) -> String {
    format!("event: {event}\ndata: {data}\n\n")
}

fn tool_call_sse(
    response_id: &str,
    call_id: &str,
    item_id: &str,
    code: &str,
    input_tokens: u64,
) -> String {
    let arguments = serde_json::to_string(&json!({"code": code})).unwrap_or_default();
    let mut sse = String::new();
    sse.push_str(&sse_frame(
        "response.output_item.done",
        &json!({
            "type": "response.output_item.done",
            "output_index": 0,
            "item": {
                "id": item_id,
                "type": "function_call",
                "call_id": call_id,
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
                "id": response_id,
                "status": "completed",
                "usage": {
                    "input_tokens": input_tokens,
                    "output_tokens": 20,
                    "total_tokens": input_tokens + 20,
                },
            },
        }),
    ));
    sse
}

fn final_text_sse(response_id: &str, text: &str, input_tokens: u64) -> String {
    let mut sse = String::new();
    sse.push_str(&sse_frame(
        "response.output_text.delta",
        &json!({
            "type": "response.output_text.delta",
            "item_id": "msg_final",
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
                "id": "msg_final",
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
                "id": response_id,
                "status": "completed",
                "usage": {
                    "input_tokens": input_tokens,
                    "output_tokens": 8,
                    "total_tokens": input_tokens + 8,
                },
            },
        }),
    ));
    sse
}

fn split_text_sse(response_id: &str, chunks: &[&str], input_tokens: u64) -> String {
    let mut sse = String::new();
    for chunk in chunks {
        sse.push_str(&sse_frame(
            "response.output_text.delta",
            &json!({
                "type": "response.output_text.delta",
                "item_id": "msg_final",
                "output_index": 0,
                "delta": chunk,
            }),
        ));
    }
    let text: String = chunks.concat();
    sse.push_str(&sse_frame(
        "response.output_item.done",
        &json!({
            "type": "response.output_item.done",
            "output_index": 0,
            "item": {
                "id": "msg_final",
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
                "id": response_id,
                "status": "completed",
                "usage": {
                    "input_tokens": input_tokens,
                    "output_tokens": 8,
                    "total_tokens": input_tokens + 8,
                },
            },
        }),
    ));
    sse
}

struct CanaryResolver {
    credential: String,
}

impl ProviderResolver for CanaryResolver {
    fn credential(&self, _provider: &ProviderId) -> Result<SecretString, ProviderError> {
        Ok(SecretString::from(self.credential.clone()))
    }

    fn capabilities(&self, _provider: &ProviderId, _model: &ModelId) -> ModelCapabilities {
        ModelCapabilities::conservative_fallback()
    }

    fn max_retries(&self, _provider: &ProviderId) -> u32 {
        0
    }

    fn timeout(&self, _provider: &ProviderId) -> Duration {
        Duration::from_secs(5)
    }
}

struct NoBlobs;

impl BlobReader for NoBlobs {
    fn read_blob(&self, _digest: &Sha256Digest) -> Result<Vec<u8>, ImageError> {
        Ok(Vec::new())
    }
}

fn generate_request(base_url: &str, protocol: RequestProtocol) -> GenerateRequest {
    let api = match &protocol {
        RequestProtocol::ChatCompletions => ApiProtocol::ChatCompletions,
        RequestProtocol::Responses { .. } => ApiProtocol::Responses,
    };
    GenerateRequest {
        origin: OriginIdentity {
            provider: ProviderId::try_new("mock".to_owned()).unwrap(),
            base_url: BaseUrl::parse(base_url).unwrap(),
            model: ModelId::try_new("mock-model".to_owned()).unwrap(),
            api,
            prompt_sha256: Sha256Digest::from_bytes(b"prompt"),
            sdk_sha256: Sha256Digest::from_bytes(b"sdk"),
        },
        protocol,
        system: "You are a test harness.".to_owned(),
        history: vec![HistoryItem::User {
            content: vec![UserContentPart::Text {
                text: "hello".to_owned(),
            }],
        }],
        tool_mode: WireToolMode::CodeMode,
        reasoning: None,
        output_limit: NonZeroU64::new(1024).unwrap(),
        prompt_cache_key: None,
        session_id: None,
    }
}

async fn collect_events(mut stream: Pin<Box<dyn EventStream + '_>>) -> Vec<StreamEvent> {
    let mut events = Vec::new();
    while let Some(event) = std::future::poll_fn(|cx| stream.as_mut().poll_next(cx)).await {
        events.push(event);
    }
    events
}

// --- Redaction canaries ---------------------------------------------------------------

#[tokio::test]
async fn provider_http_error_sanitizes_resolved_credential_in_message_and_request_id() {
    let server = MockOpenAiServer::start(true).await.unwrap();
    server.push(
        "/v1/chat/completions",
        MockResponse::json(
            401,
            json!({
                "error": {
                    "type": "authentication_error",
                    "message": format!("bad key {CANARY}"),
                    "request_id": format!("req-{CANARY}"),
                },
            }),
        ),
    );
    let cache = tempfile::tempdir().unwrap();
    let client = HttpLlmClient::new(
        Arc::new(CanaryResolver {
            credential: CANARY.to_owned(),
        }),
        cache.path(),
    );
    let stream = client.stream(
        generate_request(&server.base_url(), RequestProtocol::ChatCompletions),
        &NoBlobs,
        CancelToken::new(),
    );
    let events = collect_events(stream).await;
    assert_eq!(events.len(), 1, "one terminal stream event");
    match &events[0] {
        StreamEvent::Failed(error) => {
            assert_eq!(
                error.kind,
                harutal_core::llm::ProviderErrorKind::Auth,
                "auth error kind"
            );
            assert!(error.message.contains("[REDACTED]"), "message is redacted");
            assert!(!error.message.contains(CANARY), "message has no raw canary");
            let request_id = error.provider_request_id.as_deref().unwrap_or_default();
            assert!(
                !request_id.contains(CANARY),
                "provider request id is redacted"
            );
            let debug = format!("{error:?}");
            let display = format!("{error}");
            let summary = serde_json::to_string(&error.summary()).unwrap();
            assert!(!debug.contains(CANARY), "Debug has no canary");
            assert!(!display.contains(CANARY), "Display has no canary");
            assert!(!summary.contains(CANARY), "summary has no canary");
        }
        other => panic!("expected Failed event, got {other:?}"),
    }

    // Streamed provider error payloads use the same sanitizer.
    let stream_payload = json!({
        "type": "response.failed",
        "response": {
            "error": {
                "type": "authentication_error",
                "message": format!("stream failure {CANARY}"),
                "request_id": format!("req-{CANARY}"),
            },
        },
    });
    let stream_error = normalize_stream_error(&stream_payload.to_string(), &[CANARY]);
    let rendered = format!("{stream_error} {stream_error:?}");
    assert!(
        !rendered.contains(CANARY),
        "stream error payload is redacted"
    );

    // URL signing parameters and named secret values are sanitized as well.
    let sanitized = sanitize_message(
        &format!("GET https://example.invalid/v1?api_key={CANARY} api_key={CANARY}"),
        &[CANARY],
    );
    assert!(
        !sanitized.contains(CANARY),
        "URL and named-value canaries are redacted"
    );

    let normalized = normalize_http_error(
        500,
        &format!("{{\"error\":{{\"message\":\"oops {CANARY}\"}}}}"),
        None,
        None,
        &[CANARY],
    );
    let rendered = format!("{normalized} {normalized:?}");
    assert!(
        !rendered.contains(CANARY),
        "normalized HTTP error is redacted"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn actor_provider_http_error_redacts_secret_from_ui_and_events() -> HarnessResult<()> {
    let environment = HarnessEnvironment::new(HarnessOptions::default()).await?;
    environment.server().push(
        "/v1/responses",
        MockResponse::json(
            401,
            json!({
                "error": {
                    "type": "authentication_error",
                    "message": format!("bad key {HARNESS_CANARY}"),
                    "request_id": format!("req-{HARNESS_CANARY}"),
                },
            }),
        ),
    );
    let actor = SessionActor::new(environment.actor_config())?;
    let harness = environment.into_actor_harness(actor);
    let ui_events = harness.send_message("hello", Vec::new()).await?;
    let ui_error = ui_events
        .iter()
        .find_map(|event| match event {
            UiEvent::Error(message) => Some(message.clone()),
            _ => None,
        })
        .ok_or_else(|| io::Error::other("provider failure must surface a UI error"))?;
    assert!(
        ui_error.contains("[REDACTED]"),
        "UI error is redacted: {ui_error}"
    );
    assert!(!ui_error.contains(HARNESS_CANARY), "UI error has no canary");

    let events = harness.events()?;
    let request_failed = events
        .iter()
        .find_map(|envelope| match &envelope.event {
            SessionEvent::RequestFailed { error, .. } => Some(error.message.clone()),
            _ => None,
        })
        .ok_or_else(|| io::Error::other("request/failed event present"))?;
    assert!(
        request_failed.contains("[REDACTED]"),
        "request/failed event is redacted: {request_failed}"
    );
    assert!(
        !request_failed.contains(HARNESS_CANARY),
        "request/failed event has no canary"
    );
    assert!(
        events.iter().any(|envelope| matches!(
            envelope.event,
            SessionEvent::TurnEnd {
                reason: TurnEndReason::Error,
                ..
            }
        )),
        "provider failure ends the turn with Error"
    );
    for envelope in &events {
        let serialized = serde_json::to_string(&envelope.event)?;
        assert!(
            !serialized.contains(HARNESS_CANARY),
            "secret canary leaked into {} event",
            envelope.event.event_type()
        );
    }
    let raw_events = std::fs::read_to_string(harness.environment().session_dir.events_path())?;
    assert!(
        !raw_events.contains(HARNESS_CANARY),
        "events.jsonl has no canary"
    );
    for body in harness.request_json()? {
        assert!(
            !body.to_string().contains(HARNESS_CANARY),
            "provider request body has no canary"
        );
    }
    for request in harness.captured_requests() {
        for value in request.headers.values() {
            assert!(
                !value.contains(HARNESS_CANARY),
                "captured header has no canary"
            );
        }
    }
    harness.close().await?;
    Ok(())
}

#[tokio::test]
async fn shell_stdout_stderr_and_logged_calls_redact_raw_encoded_and_quoted_secret_forms() {
    let home = tempfile::tempdir().unwrap();
    let workspace = tempfile::tempdir().unwrap();
    let host_path = std::env::var("PATH").unwrap_or_else(|_| "/usr/bin:/bin".to_owned());
    let home_path = home.path().to_path_buf();
    let environment = ShellEnvironment::from_lookup(move |name| match name {
        "PATH" => Some(OsString::from(&host_path)),
        "HOME" => Some(OsString::from(home_path.as_os_str())),
        "USER" => Some(OsString::from("harutal-test")),
        "LANG" => Some(OsString::from("C.UTF-8")),
        "TMPDIR" => Some(OsString::from("/tmp")),
        _ => None,
    });
    let redactor = SecretRedactor::new([SPECIAL_CANARY]).unwrap();
    let executor = ShellExecutor::with_environment(redactor, environment);
    let ctx = tool_context(workspace.path(), PermissionMode::DangerFullAccess);
    let raw = SPECIAL_CANARY;
    let encoded = base64_encode(raw.as_bytes());
    let percent = percent_encode(raw);
    let command = format!(
        "printf 'raw:%s\\n' '{raw}'\nprintf 'b64:%s\\n' '{encoded}'\nprintf 'pct:%s\\n' '{percent}'\nprintf 'sq:%s\\n' \"'{raw}'\"\nprintf 'dq:%s\\n' '\"{raw}\"'\nprintf 'err:%s\\n' '{raw}' >&2\n"
    );
    let output = executor
        .execute(
            &ctx,
            ShellExecArgs {
                command,
                cwd: None,
                timeout_ms: Some(20_000),
            },
            &CancelToken::new(),
        )
        .await
        .unwrap();
    assert_eq!(output.exit_code, Some(0), "shell command succeeds");
    assert!(!output.timed_out, "shell command does not time out");
    for label in ["raw", "b64", "pct", "sq", "dq"] {
        assert!(
            output.stdout.contains(&format!("{label}:[REDACTED]")),
            "stdout {label} line is redacted: {}",
            output.stdout
        );
    }
    assert!(
        output.stderr.contains("err:[REDACTED]"),
        "stderr line is redacted"
    );
    for forbidden in [raw, encoded.as_str(), percent.as_str()] {
        assert!(
            !output.stdout.contains(forbidden),
            "stdout leaked {forbidden}"
        );
        assert!(
            !output.stderr.contains(forbidden),
            "stderr leaked {forbidden}"
        );
    }

    // Through the pipeline: the approval card shows the exact command with resolved secrets
    // redacted, while logged calls, logged results, and the returned output are redacted.
    let harness = ToolHarness::new_with_approvals(
        PermissionMode::WorkspaceWrite,
        SecretRedactor::new([SPECIAL_CANARY]).unwrap(),
        vec![ApprovalOutcome::Decided(ApprovalDecision::Session)],
    );
    let shell_command = format!("printf 'out:%s\\n' '{raw}'; printf 'err:%s\\n' '{raw}' >&2");
    let result = harness
        .invoke(shell_call(&shell_command, None))
        .await
        .unwrap();
    match result {
        HostToolOutput::ShellExec(output) => {
            assert!(
                output.stdout.contains("[REDACTED]"),
                "pipeline stdout is redacted"
            );
            assert!(
                output.stderr.contains("[REDACTED]"),
                "pipeline stderr is redacted"
            );
            assert!(
                !output.stdout.contains(raw),
                "pipeline stdout has no canary"
            );
            assert!(
                !output.stderr.contains(raw),
                "pipeline stderr has no canary"
            );
        }
        other => panic!("expected ShellExec output, got {other:?}"),
    }
    let prompts = harness.approvals.prompts();
    assert_eq!(prompts.len(), 1, "one approval prompt recorded");
    match &prompts[0].call {
        HostToolCall::ShellExec(args) => {
            assert!(
                !args.command.contains(SPECIAL_CANARY),
                "approval card must not render the resolved secret"
            );
            assert!(
                args.command.contains("[REDACTED]"),
                "approval card shows the command with resolved secrets redacted"
            );
            assert!(
                args.command.starts_with("printf 'out:%s"),
                "approval card keeps the exact non-secret command prefix"
            );
        }
        other => panic!("expected ShellExec approval call, got {other:?}"),
    }
    let events_text = harness.events_text();
    assert!(
        !events_text.contains(SPECIAL_CANARY),
        "logged events never contain the canary"
    );
    assert!(
        events_text.contains("[REDACTED]"),
        "logged events record redaction"
    );
}

#[tokio::test]
async fn fs_read_grep_list_and_error_diagnostics_redact_secret_through_pipeline_and_events() {
    let harness = ToolHarness::new(
        PermissionMode::WorkspaceWrite,
        SecretRedactor::new([CANARY]).unwrap(),
    );
    std::fs::write(
        harness.workspace.join("secret.txt"),
        format!("before\n{CANARY}\nafter\n"),
    )
    .unwrap();
    std::fs::write(
        harness.workspace.join(format!("{CANARY}.txt")),
        format!("named {CANARY}\n"),
    )
    .unwrap();
    std::fs::write(
        harness.workspace.join(format!("{CANARY}.bin")),
        [0x00u8, 0xFF, 0xFE, 0x00],
    )
    .unwrap();
    std::fs::write(harness.workspace.join("note.txt"), "old\n").unwrap();

    let read = harness.invoke(read_call("secret.txt")).await.unwrap();
    match read {
        HostToolOutput::FsRead(output) => {
            assert!(
                output.content.contains("[REDACTED]"),
                "fs.read content is redacted"
            );
            assert!(
                !output.content.contains(CANARY),
                "fs.read output has no canary"
            );
        }
        other => panic!("expected FsRead output, got {other:?}"),
    }

    let grep = harness.invoke(grep_call(CANARY, None)).await.unwrap();
    match grep {
        HostToolOutput::FsGrep(output) => {
            assert!(!output.matches.is_empty(), "grep found matches");
            for matched in &output.matches {
                assert!(!matched.path.contains(CANARY), "grep path is redacted");
                assert!(!matched.text.contains(CANARY), "grep text is redacted");
                assert!(
                    matched.text.contains("[REDACTED]"),
                    "grep match shows redaction"
                );
            }
        }
        other => panic!("expected FsGrep output, got {other:?}"),
    }

    let list = harness.invoke(list_call(Some("."))).await.unwrap();
    match list {
        HostToolOutput::FsList(output) => {
            assert!(
                output
                    .entries
                    .iter()
                    .all(|entry| !entry.name.contains(CANARY)),
                "fs.list names are redacted"
            );
            assert!(
                output
                    .entries
                    .iter()
                    .any(|entry| entry.name.starts_with("[REDACTED]")),
                "fs.list shows the redacted name"
            );
        }
        other => panic!("expected FsList output, got {other:?}"),
    }

    let glob = harness.invoke(glob_call("**/*", None)).await.unwrap();
    match glob {
        HostToolOutput::FsGlob(output) => {
            assert!(
                output.paths.iter().all(|path| !path.contains(CANARY)),
                "fs.glob paths are redacted"
            );
            assert!(
                output.paths.iter().any(|path| path.contains("[REDACTED]")),
                "fs.glob shows the redacted path"
            );
        }
        other => panic!("expected FsGlob output, got {other:?}"),
    }

    let write = harness
        .invoke(write_call("note.txt", &format!("new {CANARY}\n")))
        .await
        .unwrap();
    match write {
        HostToolOutput::FsWrite(output) => {
            let diff = output.diff.unwrap_or_default();
            assert!(diff.contains("[REDACTED]"), "fs.write diff is redacted");
            assert!(!diff.contains(CANARY), "fs.write diff has no canary");
        }
        other => panic!("expected FsWrite output, got {other:?}"),
    }

    let binary_error = harness
        .invoke(read_call(&format!("{CANARY}.bin")))
        .await
        .unwrap_err();
    match &binary_error {
        ToolError::NotText { path, .. } => {
            assert!(
                !path.to_string_lossy().contains(CANARY),
                "NotText diagnostic path is redacted"
            );
        }
        other => panic!("expected NotText error, got {other:?}"),
    }
    let rendered = format!("{binary_error} {binary_error:?}");
    assert!(!rendered.contains(CANARY), "error diagnostic has no canary");

    let events_text = harness.events_text();
    assert!(
        !events_text.contains(CANARY),
        "events.jsonl never contains the canary"
    );
    assert!(
        !events_text.contains(&base64_encode(CANARY.as_bytes())),
        "events.jsonl never contains an encoded canary"
    );
}

#[test]
fn context_recall_redacts_secret_text_and_omits_image_metadata() {
    let root = tempfile::tempdir().unwrap();
    let sessions_root = root.path().join("sessions");
    std::fs::create_dir_all(&sessions_root).unwrap();
    let session_id: SessionId = fixed_uuid(0x30);
    let turn_id: TurnId = fixed_uuid(0x41);
    let step_id: StepId = fixed_uuid(0x42);
    let workspace = root.path().join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let dir = SessionDir::for_session(&sessions_root, &session_id);
    let log = create_session_log(&dir, session_id, &workspace);
    let mut writer = JsonlWriter::open(log).unwrap();
    let image_ref = ImageRef {
        sha256: Sha256Digest::from_bytes(b"image-bytes"),
        media_type: ImageMediaType::Png,
        bytes: NonZeroU64::new(4).unwrap(),
        width: NonZeroU32::new(2).unwrap(),
        height: NonZeroU32::new(2).unwrap(),
        name: Some("shot-secret-name.png".to_owned()),
    };
    let events = vec![
        event_envelope(0, &SessionEvent::TurnStart { turn_id }),
        event_envelope(
            1,
            &SessionEvent::UserMessage {
                turn_id,
                content: vec![
                    UserContentPart::Text {
                        text: format!("user prompt {CANARY}"),
                    },
                    UserContentPart::Image(image_ref),
                ],
            },
        ),
        event_envelope(
            2,
            &SessionEvent::AssistantMessage {
                turn_id,
                step_id,
                content: vec![AssistantPart::Text {
                    text: format!("assistant text {CANARY}"),
                }],
                provider_items: Vec::new(),
                finish_reason: None,
            },
        ),
        event_envelope(
            3,
            &SessionEvent::BlockCompleted {
                block_id: BlockId::new(0),
                first_seq: Seq(1),
                last_seq: Seq(2),
                chars: 100,
                tool_results: 0,
                tools: BTreeMap::new(),
                preview: "preview".to_owned(),
            },
        ),
        event_envelope(
            4,
            &SessionEvent::TurnEnd {
                turn_id,
                reason: TurnEndReason::Complete,
            },
        ),
    ];
    writer.append_batch(&events).unwrap();
    drop(writer);

    let tools = ContextTools::new(
        sessions_root,
        SecretRedactor::new([CANARY]).unwrap(),
        ContextBudget::default(),
    );
    let ctx = tool_context(&workspace, PermissionMode::DangerFullAccess);
    let recalled = tools
        .recall(
            &ctx,
            &ContextRecallArgs {
                block_id: BlockId::new(0),
                offset: None,
                limit: None,
            },
        )
        .unwrap();
    assert!(
        recalled.text.contains("[REDACTED]"),
        "recalled text is redacted: {}",
        recalled.text
    );
    assert!(
        !recalled.text.contains(CANARY),
        "recall output has no canary"
    );
    assert!(
        recalled.text.contains("[image omitted]"),
        "recall keeps an image placeholder"
    );
    assert!(
        !recalled.text.contains("shot-secret-name.png"),
        "recall omits the image display name"
    );
    assert!(
        !recalled
            .text
            .contains(&Sha256Digest::from_bytes(b"image-bytes").to_hex()),
        "recall omits the image digest"
    );
    assert_eq!(
        recalled.total_chars,
        u64::try_from(recalled.text.chars().count()).unwrap(),
        "total chars match the redacted text"
    );

    let page = tools
        .recall(
            &ctx,
            &ContextRecallArgs {
                block_id: BlockId::new(0),
                offset: Some(0),
                limit: Some(5),
            },
        )
        .unwrap();
    assert_eq!(
        page.text.chars().count(),
        5,
        "paging applies to redacted text"
    );
    assert!(page.truncated, "page reports truncation");
    assert_eq!(
        page.total_chars, recalled.total_chars,
        "total chars stable across pages"
    );
    assert!(!page.text.contains(CANARY), "paged output has no canary");
}

// --- Policy, containment, credentials, and shell grants --------------------------------

#[test]
fn policy_denies_credentials_file_for_all_file_tools_in_all_modes() {
    let fixture = PolicyFixture::new();
    let credentials = fixture.credentials.to_str().unwrap();
    let calls = [
        read_call(credentials),
        write_call(credentials, "x"),
        edit_call(credentials),
        list_call(Some(credentials)),
        glob_call("**/*", Some(credentials)),
        grep_call("x", Some(credentials)),
        read_call("../xdg-data/harutal/credentials.toml"),
        write_call("../xdg-data/harutal/credentials.toml", "x"),
        read_call("cred-link"),
        write_call("cred-link", "x"),
        read_call("cred-hardlink"),
        write_call("cred-hardlink", "x"),
    ];
    for mode in MODES {
        for call in &calls {
            assert_deny(fixture.evaluate(call, mode), "credentials");
        }
    }
    assert!(
        fixture.engine.is_protected_path(&fixture.credentials),
        "credentials path is protected"
    );

    let executor = FsExecutor::new(fixture.engine.clone());
    for mode in MODES {
        let ctx = tool_context(&fixture.workspace, mode);
        for call in &calls {
            let result = executor.execute(&ctx, call.clone(), &CancelToken::new());
            // A workspace symlink to the protected file is rejected by the executor's symlink
            // containment check before the credentials classification; both are hard denials.
            let is_symlink_to_credentials = match call {
                HostToolCall::FsRead(args) => args.path == "cred-link",
                HostToolCall::FsWrite(args) => args.path == "cred-link",
                _ => false,
            };
            if is_symlink_to_credentials {
                assert_path_escape(result);
            } else {
                assert_permission_denied(result, "credentials");
            }
        }
    }

    // A sibling file is not over-blocked; only the exact protected identity is denied.
    let sibling = fixture
        .credentials
        .parent()
        .unwrap()
        .join("credentials.toml.bak");
    std::fs::write(&sibling, "x\n").unwrap();
    let sibling_call = read_call(sibling.to_str().unwrap());
    assert_allow(fixture.evaluate(&sibling_call, PermissionMode::DangerFullAccess));
    assert!(matches!(
        fixture
            .evaluate(&sibling_call, PermissionMode::WorkspaceWrite)
            .unwrap(),
        PolicyDecision::Ask { .. }
    ));
    assert_deny(
        fixture.evaluate(&sibling_call, PermissionMode::ReadOnly),
        "read-only",
    );

    // Credentials placed inside the workspace stay protected in every mode.
    let inside = in_workspace_credentials_fixture();
    let inside_calls = [
        read_call("xdg-data/harutal/credentials.toml"),
        write_call("xdg-data/harutal/credentials.toml", "x"),
        edit_call("xdg-data/harutal/credentials.toml"),
        list_call(Some("xdg-data/harutal/credentials.toml")),
        glob_call("**/*", Some("xdg-data/harutal/credentials.toml")),
        grep_call("x", Some("xdg-data/harutal/credentials.toml")),
        read_call(inside.credentials.to_str().unwrap()),
        read_call("cred-link"),
        write_call("cred-link", "x"),
    ];
    for mode in MODES {
        for call in &inside_calls {
            assert_deny(
                inside
                    .engine
                    .evaluate(call, mode, &SessionGrantStore::new()),
                "credentials",
            );
        }
    }
    let executor = FsExecutor::new(inside.engine.clone());
    let ctx = tool_context(&inside.workspace, PermissionMode::DangerFullAccess);
    assert_permission_denied(
        executor.execute(
            &ctx,
            read_call("xdg-data/harutal/credentials.toml"),
            &CancelToken::new(),
        ),
        "credentials",
    );
    assert_permission_denied(
        executor.execute(&ctx, read_call("cred-link"), &CancelToken::new()),
        "credentials",
    );
}

struct InWorkspaceCredentialsFixture {
    _temp: tempfile::TempDir,
    workspace: PathBuf,
    credentials: PathBuf,
    engine: PolicyEngine,
}

fn in_workspace_credentials_fixture() -> InWorkspaceCredentialsFixture {
    let temp = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(temp.path()).unwrap();
    let workspace_dir = root.join("workspace");
    let data_home = workspace_dir.join("xdg-data");
    let config_dir = root.join("xdg-config");
    let state_dir = root.join("xdg-state");
    let cache_dir = root.join("xdg-cache");
    for dir in [
        data_home.join("harutal"),
        config_dir.clone(),
        state_dir.clone(),
        cache_dir.clone(),
    ] {
        std::fs::create_dir_all(dir).unwrap();
    }
    let credentials_path = data_home.join("harutal/credentials.toml");
    std::fs::write(
        &credentials_path,
        "version = 1\n[credentials]\nopenai = \"inside-canary\"\n",
    )
    .unwrap();
    let workspace = std::fs::canonicalize(&workspace_dir).unwrap();
    let credentials = std::fs::canonicalize(&credentials_path).unwrap();
    let roots = XdgRoots::from_paths(
        Some(&root),
        Some(&config_dir),
        Some(&data_home),
        Some(&state_dir),
        Some(&cache_dir),
    )
    .unwrap();
    let engine = PolicyEngine::with_xdg_roots(&workspace, &roots).unwrap();
    symlink(&credentials, workspace.join("cred-link")).unwrap();
    InWorkspaceCredentialsFixture {
        _temp: temp,
        workspace,
        credentials,
        engine,
    }
}

#[tokio::test]
async fn policy_denies_git_internal_writes_in_all_modes_while_reads_and_github_stay_scoped() {
    let fixture = PolicyFixture::new();
    let absolute_git = fixture.workspace.join(".git/config");
    let absolute_git = absolute_git.to_str().unwrap();
    let write_calls = [
        write_call(".git/config", "pwn"),
        edit_call(".git/config"),
        write_call(".git/hooks/pre-commit", "pwn"),
        write_call(".git/new-file", "pwn"),
        write_call("sub/.git/config", "pwn"),
        write_call("src/../.git/config", "pwn"),
        write_call("git-link", "pwn"),
        write_call(absolute_git, "pwn"),
    ];
    for mode in MODES {
        for call in &write_calls {
            assert_deny(fixture.evaluate(call, mode), ".git");
        }
        assert_allow(fixture.evaluate(&read_call(".git/config"), mode));
    }
    assert_allow(fixture.evaluate(
        &write_call(".github/workflows/ci.yml", "name: ci\n"),
        PermissionMode::WorkspaceWrite,
    ));
    assert_allow(fixture.evaluate(
        &write_call(".github/workflows/ci.yml", "name: ci\n"),
        PermissionMode::DangerFullAccess,
    ));
    assert_deny(
        fixture.evaluate(
            &write_call(".github/workflows/ci.yml", "name: ci\n"),
            PermissionMode::ReadOnly,
        ),
        "read-only",
    );
    assert_allow(fixture.evaluate(
        &write_call(".gitignore", "target/\n"),
        PermissionMode::WorkspaceWrite,
    ));

    let executor = FsExecutor::new(fixture.engine.clone());
    for mode in MODES {
        let ctx = tool_context(&fixture.workspace, mode);
        assert_permission_denied(
            executor.execute(&ctx, write_call(".git/config", "pwn"), &CancelToken::new()),
            ".git",
        );
        assert_permission_denied(
            executor.execute(&ctx, write_call("git-link", "pwn"), &CancelToken::new()),
            ".git",
        );
        assert!(
            executor
                .execute(&ctx, read_call(".git/config"), &CancelToken::new())
                .is_ok()
        );
    }

    // Through the full pipeline in danger-full-access, a denied write never touches the file.
    let harness = ToolHarness::new(PermissionMode::DangerFullAccess, SecretRedactor::empty());
    std::fs::create_dir_all(harness.workspace.join(".git")).unwrap();
    std::fs::write(harness.workspace.join(".git/config"), "[core]\n").unwrap();
    let error = harness
        .invoke(write_call(".git/config", "pwn\n"))
        .await
        .unwrap_err();
    assert!(
        matches!(error, ToolError::PermissionDenied { .. }),
        "pipeline denies .git write, got {error:?}"
    );
    assert_eq!(
        std::fs::read_to_string(harness.workspace.join(".git/config")).unwrap(),
        "[core]\n",
        "denied .git write leaves the file unchanged"
    );
    assert!(
        harness.invoke(read_call(".git/config")).await.is_ok(),
        "git read is allowed"
    );
}

#[test]
fn policy_contains_nested_dangling_and_chained_symlinks_and_dotdot_traversal() {
    let fixture = PolicyFixture::new();
    let outside = fixture.outside_file.to_str().unwrap();
    for mode in MODES {
        assert_path_escape(fixture.evaluate(&read_call("nested/inner/outside-file"), mode));
        assert_path_escape(fixture.evaluate(&write_call("nested/dir-link/new.txt", "x"), mode));
        assert_path_escape(fixture.evaluate(&read_call("chain-a"), mode));
        assert_path_escape(fixture.evaluate(&read_call("dangling"), mode));
        assert_path_escape(fixture.evaluate(&write_call("nested/dir-link", "x"), mode));
        assert!(
            matches!(
                fixture.evaluate(&read_call("loop-a"), mode),
                Err(ToolError::Io { .. })
            ),
            "symlink loop is an I/O error"
        );
        assert_allow(fixture.evaluate(&read_call("inside-link"), mode));
        assert_allow(fixture.evaluate(&read_call("src/../src/main.rs"), mode));
        assert!(
            matches!(
                fixture.evaluate(&read_call("bad\0path"), mode),
                Err(ToolError::Validation { .. })
            ),
            "NUL byte path is a validation error"
        );
    }

    let traversal = "../outside/secret.txt";
    assert_deny(
        fixture.evaluate(&read_call(traversal), PermissionMode::ReadOnly),
        "read-only",
    );
    let key = assert_ask(fixture.evaluate(&read_call(traversal), PermissionMode::WorkspaceWrite));
    assert_eq!(
        key,
        SessionGrantKey::outside_workspace_read(
            ToolName::try_new("fs.read").unwrap(),
            fixture.outside_file.clone(),
        ),
        "traversal grant key uses the canonical outside path"
    );
    assert_allow(fixture.evaluate(&read_call(traversal), PermissionMode::DangerFullAccess));
    assert_deny(
        fixture.evaluate(&write_call(traversal, "x"), PermissionMode::ReadOnly),
        "read-only",
    );
    assert!(matches!(
        fixture
            .evaluate(&write_call(traversal, "x"), PermissionMode::WorkspaceWrite)
            .unwrap(),
        PolicyDecision::Ask { .. }
    ));
    assert_allow(fixture.evaluate(
        &write_call(traversal, "x"),
        PermissionMode::DangerFullAccess,
    ));
    assert_allow(fixture.evaluate(&read_call(outside), PermissionMode::DangerFullAccess));
    assert!(matches!(
        fixture
            .evaluate(&read_call(outside), PermissionMode::WorkspaceWrite)
            .unwrap(),
        PolicyDecision::Ask { .. }
    ));

    let resolved_inside = fixture.engine.resolve_path("src/../src/main.rs").unwrap();
    assert_eq!(
        resolved_inside.canonical(),
        fixture.workspace.join("src/main.rs"),
        "dot-dot normalization stays inside"
    );
    assert!(resolved_inside.inside_workspace(), "inside flag");
    assert!(
        !resolved_inside.escaped_via_symlink(),
        "not a symlink escape"
    );
    let resolved_outside = fixture.engine.resolve_path(traversal).unwrap();
    assert_eq!(
        resolved_outside.canonical(),
        fixture.outside_file,
        "canonical outside path"
    );
    assert!(!resolved_outside.inside_workspace(), "outside flag");
    assert!(
        !resolved_outside.escaped_via_symlink(),
        "plain traversal is not a symlink escape"
    );
    assert!(
        matches!(
            fixture.engine.resolve_path("nested/inner/outside-file"),
            Err(ToolError::PathEscape { .. })
        ),
        "nested symlink escape is rejected by resolve_path"
    );
    assert!(
        matches!(
            fixture.engine.resolve_path("dangling"),
            Err(ToolError::PathEscape { .. })
        ),
        "dangling outside symlink is rejected by resolve_path"
    );
    let resolved_dangling_inside = fixture.engine.resolve_path("dangling-inside").unwrap();
    assert_eq!(
        resolved_dangling_inside.canonical(),
        fixture.workspace.join("missing-inside"),
        "dangling inside symlink resolves inside"
    );
    assert!(
        resolved_dangling_inside.inside_workspace(),
        "dangling inside stays contained"
    );

    let executor = FsExecutor::new(fixture.engine.clone());
    for mode in MODES {
        let ctx = tool_context(&fixture.workspace, mode);
        assert!(
            matches!(
                executor.execute(
                    &ctx,
                    read_call("nested/inner/outside-file"),
                    &CancelToken::new(),
                ),
                Err(ToolError::PathEscape { .. })
            ),
            "executor rejects nested symlink escape"
        );
        assert!(
            matches!(
                executor.execute(&ctx, read_call("dangling"), &CancelToken::new()),
                Err(ToolError::PathEscape { .. })
            ),
            "executor rejects dangling symlink escape"
        );
        assert!(
            executor
                .execute(&ctx, read_call("inside-link"), &CancelToken::new())
                .is_ok()
        );
    }
}

#[tokio::test]
async fn shell_session_grants_are_exact_and_cleared_on_mode_change_and_session_end() {
    let fixture = PolicyFixture::new();
    let mut grants = SessionGrantStore::new();
    let shell = shell_call("echo hi", None);
    let key = assert_ask(fixture.evaluate_with(&shell, PermissionMode::WorkspaceWrite, &grants));
    assert_eq!(
        key,
        SessionGrantKey::shell_exec("echo hi", fixture.workspace.clone()),
        "grant key is exact command plus canonical cwd"
    );
    grants.insert(key.clone());
    assert_eq!(
        fixture
            .evaluate_with(&shell, PermissionMode::WorkspaceWrite, &grants)
            .unwrap(),
        PolicyDecision::Allow,
        "identical shell call is granted"
    );
    assert_eq!(
        fixture
            .evaluate_with(
                &shell_call("echo hi", Some(".")),
                PermissionMode::WorkspaceWrite,
                &grants,
            )
            .unwrap(),
        PolicyDecision::Allow,
        "equivalent canonical cwd is granted"
    );
    assert!(
        matches!(
            fixture
                .evaluate_with(
                    &shell_call("echo hi ", None),
                    PermissionMode::WorkspaceWrite,
                    &grants,
                )
                .unwrap(),
            PolicyDecision::Ask { .. }
        ),
        "changed command re-prompts"
    );
    assert!(
        matches!(
            fixture
                .evaluate_with(
                    &shell_call("echo hi --extra", None),
                    PermissionMode::WorkspaceWrite,
                    &grants,
                )
                .unwrap(),
            PolicyDecision::Ask { .. }
        ),
        "changed args re-prompt"
    );
    assert!(
        matches!(
            fixture
                .evaluate_with(
                    &shell_call("echo hi", Some("src")),
                    PermissionMode::WorkspaceWrite,
                    &grants,
                )
                .unwrap(),
            PolicyDecision::Ask { .. }
        ),
        "changed cwd re-prompts"
    );

    // Symlinked cwd that canonicalizes to the granted directory is the same exact call.
    let src_key = assert_ask(fixture.evaluate_with(
        &shell_call("echo hi", Some("src")),
        PermissionMode::WorkspaceWrite,
        &grants,
    ));
    grants.insert(src_key);
    assert_eq!(
        fixture
            .evaluate_with(
                &shell_call("echo hi", Some("src-link")),
                PermissionMode::WorkspaceWrite,
                &grants,
            )
            .unwrap(),
        PolicyDecision::Allow,
        "canonical-equivalent cwd matches the grant"
    );

    // Outside-workspace grants are exact per tool and path.
    let outside = fixture.outside_file.to_str().unwrap();
    let read_key = assert_ask(fixture.evaluate_with(
        &read_call(outside),
        PermissionMode::WorkspaceWrite,
        &grants,
    ));
    grants.insert(read_key);
    assert_eq!(
        fixture
            .evaluate_with(&read_call(outside), PermissionMode::WorkspaceWrite, &grants)
            .unwrap(),
        PolicyDecision::Allow,
        "same outside read is granted"
    );
    assert_eq!(
        fixture
            .evaluate_with(
                &read_call("../outside/secret.txt"),
                PermissionMode::WorkspaceWrite,
                &grants,
            )
            .unwrap(),
        PolicyDecision::Allow,
        "equivalent traversal matches the canonical grant"
    );
    assert!(
        matches!(
            fixture
                .evaluate_with(
                    &list_call(Some(outside)),
                    PermissionMode::WorkspaceWrite,
                    &grants,
                )
                .unwrap(),
            PolicyDecision::Ask { .. }
        ),
        "different tool re-prompts"
    );
    assert!(
        matches!(
            fixture
                .evaluate_with(
                    &write_call(outside, "x"),
                    PermissionMode::WorkspaceWrite,
                    &grants,
                )
                .unwrap(),
            PolicyDecision::Ask { .. }
        ),
        "write vs read grant differs"
    );

    // Hard denials override every grant.
    assert_deny(
        fixture.evaluate_with(&shell, PermissionMode::ReadOnly, &grants),
        "read-only",
    );
    grants.insert(SessionGrantKey::outside_workspace_write(
        ToolName::try_new("fs.write").unwrap(),
        fixture.credentials.clone(),
    ));
    assert_deny(
        fixture.evaluate_with(
            &write_call(fixture.credentials.to_str().unwrap(), "x"),
            PermissionMode::WorkspaceWrite,
            &grants,
        ),
        "credentials",
    );
    assert_path_escape(fixture.evaluate_with(
        &read_call("nested/inner/outside-file"),
        PermissionMode::WorkspaceWrite,
        &grants,
    ));
    grants.insert(SessionGrantKey::outside_workspace_write(
        ToolName::try_new("fs.write").unwrap(),
        fixture.workspace.join(".git/config"),
    ));
    assert_deny(
        fixture.evaluate_with(
            &write_call(".git/config", "x"),
            PermissionMode::WorkspaceWrite,
            &grants,
        ),
        ".git",
    );

    // Store clear semantics: same-mode keeps, mode change clears, session end clears.
    let mut store = SessionGrantStore::new();
    store.insert(key.clone());
    assert_eq!(store.len(), 1, "one grant stored");
    store.clear_on_mode_change(
        PermissionMode::WorkspaceWrite,
        PermissionMode::WorkspaceWrite,
    );
    assert_eq!(store.len(), 1, "same-mode change keeps grants");
    store.clear_on_mode_change(
        PermissionMode::WorkspaceWrite,
        PermissionMode::DangerFullAccess,
    );
    assert!(store.is_empty(), "mode change clears grants");
    store.insert(key.clone());
    store.clear_on_session_end();
    assert!(store.is_empty(), "session end clears grants");
    let mut decisions = SessionGrantStore::new();
    decisions.record_decision(ApprovalDecision::Once, key.clone());
    assert!(decisions.is_empty(), "once decision adds no grant");
    decisions.record_decision(ApprovalDecision::Deny, key.clone());
    assert!(decisions.is_empty(), "deny decision adds no grant");
    decisions.record_decision(ApprovalDecision::Session, key.clone());
    assert!(decisions.contains(&key), "session decision adds a grant");

    // Pipeline-level exact-call isolation and clearing.
    let harness = ToolHarness::new_with_approvals(
        PermissionMode::WorkspaceWrite,
        SecretRedactor::empty(),
        vec![
            ApprovalOutcome::Decided(ApprovalDecision::Session),
            ApprovalOutcome::Decided(ApprovalDecision::Deny),
            ApprovalOutcome::Decided(ApprovalDecision::Deny),
            ApprovalOutcome::Decided(ApprovalDecision::Session),
            ApprovalOutcome::Decided(ApprovalDecision::Deny),
        ],
    );
    harness.invoke(shell_call("true", None)).await.unwrap();
    assert_eq!(harness.approvals.prompts().len(), 1, "first call prompts");
    assert_eq!(harness.grant_count(), 1, "session grant stored");
    harness.invoke(shell_call("true", None)).await.unwrap();
    assert_eq!(
        harness.approvals.prompts().len(),
        1,
        "identical call reuses grant"
    );
    harness.invoke(shell_call("true", Some("."))).await.unwrap();
    assert_eq!(
        harness.approvals.prompts().len(),
        1,
        "canonical-equivalent cwd reuses grant"
    );
    let changed = harness.invoke(shell_call("true ", None)).await.unwrap_err();
    assert!(
        matches!(changed, ToolError::ApprovalDenied { .. }),
        "changed command re-prompts"
    );
    assert_eq!(
        harness.approvals.prompts().len(),
        2,
        "changed command prompted again"
    );
    let changed_cwd = harness
        .invoke(shell_call("true", Some("src")))
        .await
        .unwrap_err();
    assert!(
        matches!(changed_cwd, ToolError::ApprovalDenied { .. }),
        "changed cwd re-prompts"
    );
    assert_eq!(
        harness.approvals.prompts().len(),
        3,
        "changed cwd prompted again"
    );
    harness.set_mode(PermissionMode::DangerFullAccess);
    assert_eq!(harness.grant_count(), 0, "mode change clears grants");
    harness.set_mode(PermissionMode::WorkspaceWrite);
    harness.invoke(shell_call("true", None)).await.unwrap();
    assert_eq!(
        harness.approvals.prompts().len(),
        4,
        "cleared grant re-prompts after mode change"
    );
    assert_eq!(harness.grant_count(), 1, "new session grant stored");
    harness.end_session();
    assert_eq!(harness.grant_count(), 0, "session end clears grants");
    harness.restore_step_context();
    let after_end = harness.invoke(shell_call("true", None)).await.unwrap_err();
    assert!(
        matches!(after_end, ToolError::ApprovalDenied { .. }),
        "session end re-prompts"
    );
    assert_eq!(
        harness.approvals.prompts().len(),
        5,
        "session end prompted again"
    );
}

#[tokio::test]
async fn shell_uses_noprofile_norc_and_minimal_environment() {
    let home = tempfile::tempdir().unwrap();
    let workspace = tempfile::tempdir().unwrap();
    std::fs::write(
        home.path().join(".bashrc"),
        "touch \"$HOME/bashrc-sourced\"\nexport HARUTAL_PROFILE_MARKER=sourced\nexport HARUTAL_SECRET=sourced\n",
    )
    .unwrap();
    std::fs::write(
        home.path().join(".profile"),
        "touch \"$HOME/profile-sourced\"\nexport HARUTAL_PROFILE_MARKER=sourced\n",
    )
    .unwrap();
    let host_path = std::env::var("PATH").unwrap_or_else(|_| "/usr/bin:/bin".to_owned());
    let home_path = home.path().to_path_buf();
    let environment = ShellEnvironment::from_lookup(move |name| match name {
        "PATH" => Some(OsString::from(&host_path)),
        "HOME" => Some(OsString::from(home_path.as_os_str())),
        "USER" => Some(OsString::from("harutal-test")),
        "LANG" => Some(OsString::from("C.UTF-8")),
        "TMPDIR" => Some(OsString::from("/tmp")),
        "HARUTAL_SECRET" => Some(OsString::from("super-secret-canary")),
        "BASH_ENV" => Some(OsString::from(home_path.join(".bashrc").as_os_str())),
        "ENV" => Some(OsString::from(home_path.join(".profile").as_os_str())),
        "OPENAI_API_KEY" => Some(OsString::from("sk-host-env-canary")),
        _ => None,
    });
    let executor = ShellExecutor::with_environment(SecretRedactor::empty(), environment);
    let ctx = tool_context(workspace.path(), PermissionMode::DangerFullAccess);
    let command = concat!(
        "tr \"\\0\" \" \" < /proc/$$/cmdline; echo\n",
        "printf '%s|%s|%s|%s|%s|%s|%s|%s|%s|%s|%s|%s\\n' ",
        "\"${HARUTAL_PROFILE_MARKER-unset}\" \"${HARUTAL_SECRET-unset}\" ",
        "\"${BASH_ENV-unset}\" \"${ENV-unset}\" \"${OPENAI_API_KEY-unset}\" ",
        "\"$SHELL\" \"$TERM\" \"$NO_COLOR\" \"$PAGER\" \"$GIT_PAGER\" ",
        "\"$GIT_EDITOR\" \"$GIT_TERMINAL_PROMPT\"\n",
        "shopt -q login_shell; echo \"login_shell_rc=$?\"\n"
    );
    let output = executor
        .execute(
            &ctx,
            ShellExecArgs {
                command: command.to_owned(),
                cwd: None,
                timeout_ms: Some(20_000),
            },
            &CancelToken::new(),
        )
        .await
        .unwrap();
    assert_eq!(output.exit_code, Some(0), "shell command succeeds");
    assert!(
        output
            .stdout
            .starts_with("/bin/bash --noprofile --norc -c "),
        "bash is invoked with --noprofile --norc: {}",
        output.stdout
    );
    assert!(
        output
            .stdout
            .contains("unset|unset|unset|unset|unset|/bin/bash|dumb|1|cat|cat|true|0"),
        "minimal environment and unsourced profiles: {}",
        output.stdout
    );
    assert!(
        output.stdout.contains("login_shell_rc=1"),
        "not a login shell"
    );
    assert!(
        !output.stdout.contains("sourced"),
        "no profile marker leaked"
    );
    assert!(
        !home.path().join("bashrc-sourced").exists(),
        ".bashrc was not sourced"
    );
    assert!(
        !home.path().join("profile-sourced").exists(),
        ".profile was not sourced"
    );

    let env_output = executor
        .execute(
            &ctx,
            ShellExecArgs {
                command: "env".to_owned(),
                cwd: None,
                timeout_ms: Some(20_000),
            },
            &CancelToken::new(),
        )
        .await
        .unwrap();
    for forbidden in [
        "HARUTAL_SECRET",
        "HARUTAL_PROFILE_MARKER",
        "BASH_ENV",
        "OPENAI_API_KEY",
        "super-secret-canary",
        "sk-host-env-canary",
    ] {
        assert!(
            !env_output.stdout.contains(forbidden),
            "host environment variable {forbidden} must not leak into shell"
        );
    }
}

// --- Image safety ----------------------------------------------------------------------

#[test]
fn image_validation_rejects_malformed_headers_and_pixel_bomb_before_allocation() {
    let limits = BlobLimits::default();
    assert!(
        matches!(
            validate_image(&[], &limits).unwrap_err(),
            ImageError::Invalid { .. }
        ),
        "empty image is invalid"
    );
    let mut short_png = vec![0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a];
    short_png.extend_from_slice(b"short");
    assert!(
        matches!(
            validate_image(&short_png, &limits).unwrap_err(),
            ImageError::Invalid { .. }
        ),
        "truncated PNG header is invalid"
    );
    let mut wrong_chunk = png(16, 16);
    wrong_chunk[12..16].copy_from_slice(b"IDAT");
    assert!(
        matches!(
            validate_image(&wrong_chunk, &limits).unwrap_err(),
            ImageError::Invalid { .. }
        ),
        "non-IHDR PNG is invalid"
    );
    let mut wrong_length = png(16, 16);
    wrong_length[8..12].copy_from_slice(&12u32.to_be_bytes());
    assert!(
        matches!(
            validate_image(&wrong_length, &limits).unwrap_err(),
            ImageError::Invalid { .. }
        ),
        "wrong IHDR length is invalid"
    );
    for (width, height) in [(0, 480), (640, 0)] {
        assert!(
            matches!(
                validate_image(&png(width, height), &limits).unwrap_err(),
                ImageError::Invalid { .. }
            ),
            "zero PNG dimension is invalid"
        );
    }
    let mut zero_depth = png(16, 16);
    zero_depth[24] = 0;
    assert!(
        matches!(
            validate_image(&zero_depth, &limits).unwrap_err(),
            ImageError::Invalid { .. }
        ),
        "zero PNG bit depth is invalid"
    );
    let mut bad_color = png(16, 16);
    bad_color[25] = 7;
    assert!(
        matches!(
            validate_image(&bad_color, &limits).unwrap_err(),
            ImageError::Invalid { .. }
        ),
        "invalid PNG color type is invalid"
    );
    assert!(
        matches!(
            validate_image(&[0xFF, 0xD8, 0xFF, 0xD9], &limits).unwrap_err(),
            ImageError::Invalid { .. }
        ),
        "JPEG without SOF is invalid"
    );
    assert!(
        matches!(
            validate_image(&jpeg(0, 100), &limits).unwrap_err(),
            ImageError::Invalid { .. }
        ),
        "zero JPEG dimension is invalid"
    );
    let mut bad_webp = webp_lossy(10, 10);
    bad_webp[23] = 0;
    assert!(
        matches!(
            validate_image(&bad_webp, &limits).unwrap_err(),
            ImageError::Invalid { .. }
        ),
        "bad WebP VP8 start code is invalid"
    );
    let mut short_webp = webp_lossy(10, 10);
    short_webp.truncate(22);
    assert!(
        matches!(
            validate_image(&short_webp, &limits).unwrap_err(),
            ImageError::Invalid { .. }
        ),
        "truncated WebP chunk is invalid"
    );

    // Pixel bombs: tiny headers that would decode to enormous buffers are rejected up front.
    let bomb = png(100_000, 100_000);
    match validate_image(&bomb, &limits).unwrap_err() {
        ImageError::Invalid { reason } => {
            assert!(
                reason.contains("10000000000"),
                "reason names the pixel count: {reason}"
            );
            assert!(
                reason.contains("40000000"),
                "reason names the pixel limit: {reason}"
            );
        }
        other => panic!("expected pixel-bomb Invalid, got {other:?}"),
    }
    assert!(
        matches!(
            validate_image(&png(8000, 5001), &limits).unwrap_err(),
            ImageError::Invalid { .. }
        ),
        "one pixel over the cap is rejected"
    );
    validate_image(&png(8000, 5000), &limits).unwrap();
    assert!(
        matches!(
            validate_image(&jpeg(65_535, 65_535), &limits).unwrap_err(),
            ImageError::Invalid { .. }
        ),
        "JPEG pixel bomb is rejected"
    );
    assert!(
        matches!(
            validate_image(&webp_lossless(16_384, 16_384), &limits).unwrap_err(),
            ImageError::Invalid { .. }
        ),
        "WebP lossless pixel bomb is rejected"
    );
    assert!(
        matches!(
            validate_image(&webp_extended(10_000, 10_000), &limits).unwrap_err(),
            ImageError::Invalid { .. }
        ),
        "WebP extended pixel bomb is rejected"
    );

    let temp = tempfile::tempdir().unwrap();
    let dir = SessionDir::new(temp.path().join("session"));
    dir.ensure_layout().unwrap();
    let store = BlobStore::new(dir.clone());
    assert!(
        matches!(
            store.put_atomic(&bomb).unwrap_err(),
            StoreError::Image(ImageError::Invalid { .. })
        ),
        "blob store rejects the pixel bomb"
    );
    assert_eq!(
        std::fs::read_dir(dir.blobs_dir()).unwrap().count(),
        0,
        "rejected pixel bomb writes no blob"
    );
    let valid = png(2, 2);
    let stored = store.put_atomic(&valid).unwrap();
    assert_eq!(
        std::fs::read(dir.blob_path(&stored.digest)).unwrap(),
        valid,
        "valid image persists to its blob"
    );
}

#[test]
fn disguised_svg_gif_and_polyglot_payloads_are_rejected() {
    let limits = BlobLimits::default();
    let payloads: Vec<(&str, Vec<u8>)> = vec![
        (
            "svg-with-script",
            b"<svg xmlns=\"http://www.w3.org/2000/svg\"><script>alert(1)</script></svg>".to_vec(),
        ),
        (
            "gif89a",
            b"GIF89a\x01\x00\x01\x00\x80\x00\x00\x00\x00\x00\xff\xff\xff!\xf9\x04\x01\x00\x00\x00\x00,\x00\x00\x00\x00\x01\x00\x01\x00\x00\x02\x02D\x01\x00;".to_vec(),
        ),
        (
            "html",
            b"<html><script>alert(1)</script></html>".to_vec(),
        ),
        ("pdf", b"%PDF-1.7\n1 0 obj\n".to_vec()),
        ("bmp", b"BM\x36\x00\x00\x00".to_vec()),
        ("tiff", b"II*\x00\x08\x00\x00\x00".to_vec()),
        (
            "gif-html-polyglot",
            b"GIF89a<html><script>alert(1)</script></html>".to_vec(),
        ),
        (
            "svg-onload",
            b"<svg onload=alert(1)>".to_vec(),
        ),
    ];
    for (label, bytes) in &payloads {
        match validate_image(bytes, &limits).unwrap_err() {
            ImageError::UnsupportedFormat => {}
            other => panic!("{label} must be rejected as unsupported, got {other:?}"),
        }
    }

    let temp = tempfile::tempdir().unwrap();
    let dir = SessionDir::new(temp.path().join("session"));
    dir.ensure_layout().unwrap();
    let store = BlobStore::new(dir.clone());
    for (label, bytes) in &payloads {
        assert!(
            matches!(
                store.put_atomic(bytes).unwrap_err(),
                StoreError::Image(ImageError::UnsupportedFormat)
            ),
            "{label} must be rejected by the blob store"
        );
    }
    assert_eq!(
        std::fs::read_dir(dir.blobs_dir()).unwrap().count(),
        0,
        "no disguised payload is persisted"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn actor_rejects_bad_images_without_appending_events_or_blobs() -> HarnessResult<()> {
    let environment = HarnessEnvironment::new(HarnessOptions::default()).await?;
    let actor = SessionActor::new(environment.actor_config())?;
    let harness = environment.into_actor_harness(actor);
    let events_path = harness.environment().session_dir.events_path();
    let blobs_dir = harness.environment().session_dir.blobs_dir();
    let baseline_events = harness.events()?.len();
    let baseline_text = std::fs::read_to_string(&events_path)?;
    let baseline_blobs = std::fs::read_dir(&blobs_dir)
        .map(std::iter::Iterator::count)
        .unwrap_or(0);

    let bad_images: Vec<(&str, Vec<u8>, bool)> = vec![
        (
            "svg",
            b"<svg xmlns=\"http://www.w3.org/2000/svg\"><script>alert(1)</script></svg>".to_vec(),
            false,
        ),
        ("gif", b"GIF89a-not-a-png".to_vec(), false),
        (
            "truncated-png",
            {
                let mut bytes = vec![0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a];
                bytes.extend_from_slice(b"short");
                bytes
            },
            false,
        ),
        ("pixel-bomb", png(100_000, 100_000), true),
    ];
    for (label, bytes, expect_pixel_limit) in bad_images {
        let result = harness
            .send_message("bad image", vec![image_attachment("evil.png", bytes)])
            .await;
        match result {
            Err(AgentError::Image(ImageError::Invalid { reason })) if expect_pixel_limit => {
                assert!(reason.contains("pixel limit"), "{label}: reason {reason}");
            }
            Err(AgentError::Image(ImageError::UnsupportedFormat | ImageError::Invalid { .. }))
                if !expect_pixel_limit => {}
            other => panic!("{label}: expected typed image rejection, got {other:?}"),
        }
        assert_eq!(
            harness.events()?.len(),
            baseline_events,
            "{label}: rejected image appends no events"
        );
        assert_eq!(
            std::fs::read_to_string(&events_path)?,
            baseline_text,
            "{label}: events.jsonl is unchanged"
        );
        let blobs = std::fs::read_dir(&blobs_dir)
            .map(std::iter::Iterator::count)
            .unwrap_or(0);
        assert_eq!(
            blobs, baseline_blobs,
            "{label}: rejected image writes no blob"
        );
    }
    harness.close().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn image_bytes_never_reach_events_or_monty_and_events_jsonl_has_no_base64()
-> HarnessResult<()> {
    let environment = HarnessEnvironment::new(HarnessOptions::default()).await?;
    let marker = "IMG-BYTES-MARKER-7f3a";
    let png_bytes = png_with_marker(2, 2, marker);
    let encoded = base64_encode(&png_bytes);
    let digest = Sha256Digest::from_bytes(&png_bytes);

    environment.server().push(
        "/v1/responses",
        MockResponse::sse(&final_text_sse("resp_img_1", "first done", 100)),
    );
    let program = "stats = await tools.context.stats()\nrecall = await tools.context.recall(block_id='b0')\nprint('STATS_IMAGES', stats['images'])\nprint('RECALL_TEXT', recall['text'])\nreturn {'images': stats['images'], 'recall': recall['text']}";
    environment.server().push(
        "/v1/responses",
        MockResponse::sse(&tool_call_sse(
            "resp_img_2",
            "call_ctx_1",
            "fc_ctx_1",
            program,
            200,
        )),
    );
    environment.server().push(
        "/v1/responses",
        MockResponse::sse(&final_text_sse("resp_img_3", "second done", 300)),
    );

    let actor = SessionActor::new(environment.actor_config())?;
    let harness = environment.into_actor_harness(actor);
    let turn_one = harness
        .send_message(
            "look at image",
            vec![image_attachment("shot.png", png_bytes.clone())],
        )
        .await?;
    assert_turn_complete(&turn_one, "image turn one");
    harness.assert_gap_free()?;

    let events_path = harness.environment().session_dir.events_path();
    let raw_events = std::fs::read_to_string(&events_path)?;
    assert!(
        !raw_events.contains(&encoded),
        "events.jsonl contains no base64 image data"
    );
    assert!(
        !raw_events.contains("data:image"),
        "events.jsonl has no data URL"
    );
    assert!(
        !raw_events.contains(marker),
        "events.jsonl contains no raw image bytes"
    );
    assert!(
        raw_events.contains(&digest.to_hex()),
        "events.jsonl references the image by digest"
    );

    let events = harness.events()?;
    let image_ref = events
        .iter()
        .find_map(|envelope| match &envelope.event {
            SessionEvent::UserMessage { content, .. } => {
                content.iter().find_map(|part| match part {
                    UserContentPart::Image(image) => Some(image.clone()),
                    UserContentPart::Text { .. } => None,
                })
            }
            _ => None,
        })
        .ok_or_else(|| io::Error::other("user message carries an image ref"))?;
    assert_eq!(image_ref.sha256, digest, "image ref digest");
    assert_eq!(
        image_ref.media_type,
        ImageMediaType::Png,
        "image ref media type"
    );
    assert_eq!(
        image_ref.bytes.get(),
        u64::try_from(png_bytes.len()).unwrap(),
        "image ref byte length"
    );
    assert_eq!(image_ref.width.get(), 2, "image ref width");
    assert_eq!(image_ref.height.get(), 2, "image ref height");
    assert_eq!(
        image_ref.name.as_deref(),
        Some("shot.png"),
        "image ref display name"
    );
    let blob_path = harness.environment().session_dir.blob_path(&digest);
    assert_eq!(
        std::fs::read(&blob_path)?,
        png_bytes,
        "raw image bytes live only in the blob file"
    );

    let turn_two = harness.send_message("inspect context", Vec::new()).await?;
    assert_turn_complete(&turn_two, "image turn two");
    harness.assert_gap_free()?;

    let raw_events = std::fs::read_to_string(&events_path)?;
    assert!(
        !raw_events.contains(&encoded),
        "events.jsonl contains no base64 image data"
    );
    assert!(
        !raw_events.contains("data:image"),
        "events.jsonl has no data URL"
    );
    assert!(
        !raw_events.contains(marker),
        "events.jsonl contains no raw image bytes"
    );

    let events = harness.events()?;
    for envelope in &events {
        let serialized = serde_json::to_string(&envelope.event)?;
        assert!(
            !serialized.contains(&encoded),
            "base64 image leaked into {} event",
            envelope.event.event_type()
        );
        assert!(
            !serialized.contains(marker),
            "raw image marker leaked into {} event",
            envelope.event.event_type()
        );
        assert!(
            !serialized.contains("data:image"),
            "data URL leaked into {} event",
            envelope.event.event_type()
        );
    }
    let program_start = events
        .iter()
        .find_map(|envelope| match &envelope.event {
            SessionEvent::ProgramStart { code, .. } => Some(code.clone()),
            _ => None,
        })
        .ok_or_else(|| io::Error::other("program/start event present"))?;
    assert_eq!(
        program_start, program,
        "program start logs the Python source only"
    );
    assert!(
        !program_start.contains(&encoded),
        "program source has no image bytes"
    );
    assert!(
        !program_start.contains(marker),
        "program source has no image marker"
    );

    let outer_text = events
        .iter()
        .find_map(|envelope| match &envelope.event {
            SessionEvent::ToolResult {
                outcome: ToolOutcome::Ok(ToolResultPayload::RunCode { text }),
                ..
            } => Some(text.clone()),
            _ => None,
        })
        .ok_or_else(|| io::Error::other("outer run_code result present"))?;
    assert!(
        !outer_text.contains(&encoded),
        "Monty result has no image base64"
    );
    assert!(
        !outer_text.contains(marker),
        "Monty result has no image marker"
    );
    assert!(
        !outer_text.contains("data:image"),
        "Monty result has no data URL"
    );
    assert!(
        !outer_text.contains("shot.png"),
        "Monty result has no image name"
    );
    assert!(
        outer_text.contains("RECALL_TEXT first done"),
        "recall from Monty returns only text: {outer_text}"
    );
    let json_line = outer_text
        .lines()
        .rev()
        .find(|line| line.starts_with('{'))
        .ok_or_else(|| io::Error::other("program returned a JSON value"))?;
    let value: Value = serde_json::from_str(json_line)?;
    assert_eq!(
        value["images"]["count"],
        json!(1),
        "stats reports one image"
    );
    assert_eq!(
        value["images"]["bytes"],
        json!(u64::try_from(png_bytes.len()).unwrap()),
        "stats reports only image byte length"
    );
    let recalled_text = value["recall"].as_str().unwrap_or_default();
    assert_eq!(
        recalled_text, "first done",
        "Monty recall returns only the block's assistant text"
    );
    assert!(
        !recalled_text.contains("shot.png"),
        "recall omits image metadata"
    );
    assert!(
        !recalled_text.contains(&encoded),
        "recall has no image bytes"
    );

    let bodies = harness.request_json()?;
    assert!(!bodies.is_empty(), "provider requests were captured");
    let first_body = bodies[0].to_string();
    assert!(
        first_body.contains(&format!("data:image/png;base64,{encoded}")),
        "the image is sent inline to the configured provider only"
    );
    harness.close().await?;
    Ok(())
}

// --- Known defects (ignored reproducers; run with --ignored to observe) -----------------

/// DEFECT-1 (high): provider error sanitization replaces only the raw resolved secret.
/// A provider that echoes the credential in base64 or URL-percent-encoded form leaks the
/// encoded value into `ProviderError.message`, UI errors, and `request/failed` events.
#[tokio::test]
async fn defect_provider_http_error_leaks_encoded_resolved_secret() {
    let encoded = base64_encode(SPECIAL_CANARY.as_bytes());
    let percent = percent_encode(SPECIAL_CANARY);
    let server = MockOpenAiServer::start(true).await.unwrap();
    server.push(
        "/v1/chat/completions",
        MockResponse::json(
            401,
            json!({
                "error": {
                    "type": "authentication_error",
                    "message": format!("bad key {encoded} and {percent}"),
                    "request_id": format!("req-{encoded}"),
                },
            }),
        ),
    );
    let cache = tempfile::tempdir().unwrap();
    let client = HttpLlmClient::new(
        Arc::new(CanaryResolver {
            credential: SPECIAL_CANARY.to_owned(),
        }),
        cache.path(),
    );
    let stream = client.stream(
        generate_request(&server.base_url(), RequestProtocol::ChatCompletions),
        &NoBlobs,
        CancelToken::new(),
    );
    let events = collect_events(stream).await;
    let StreamEvent::Failed(error) = &events[0] else {
        panic!("expected Failed event, got {events:?}");
    };
    assert!(
        !error.message.contains(&encoded),
        "base64-encoded secret leaked: {}",
        error.message
    );
    assert!(
        !error.message.contains(&percent),
        "percent-encoded secret leaked: {}",
        error.message
    );
    let request_id = error.provider_request_id.as_deref().unwrap_or_default();
    assert!(
        !request_id.contains(&encoded),
        "base64-encoded secret leaked into provider request id: {request_id}"
    );
}

/// DEFECT-2 (low): diagnostic warnings are appended without the host `SecretRedactor` pass.
/// A workspace path containing the resolved secret is written raw into `diagnostic/warning`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn defect_diagnostic_warning_path_leaks_resolved_secret() -> HarnessResult<()> {
    let mut environment = HarnessEnvironment::new(HarnessOptions::default()).await?;
    let canary_dir = environment.workspace.parent().unwrap().join(HARNESS_CANARY);
    std::fs::create_dir_all(&canary_dir)?;
    std::fs::write(canary_dir.join("AGENTS.md"), [0xffu8, 0xfe])?;
    environment.workspace = canary_dir;
    let actor = SessionActor::new(environment.actor_config())?;
    let harness = environment.into_actor_harness(actor);
    let events = harness.events()?;
    harness.close().await?;
    for envelope in &events {
        if matches!(envelope.event, SessionEvent::Diagnostic(_)) {
            let serialized = serde_json::to_string(&envelope.event)?;
            assert!(
                !serialized.contains(HARNESS_CANARY),
                "resolved secret leaked into a diagnostic event: {serialized}"
            );
        }
    }
    Ok(())
}

/// DEFECT-3 (medium): user/assistant message events and block previews bypass `SecretRedactor`,
/// so a resolved secret pasted by the user or echoed by the model persists in `events.jsonl`
/// and the UI event stream.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn defect_message_events_persist_resolved_secret_unredacted() -> HarnessResult<()> {
    let environment = HarnessEnvironment::new(HarnessOptions::default()).await?;
    environment.server().push(
        "/v1/responses",
        MockResponse::sse(&final_text_sse(
            "resp_p3",
            &format!("assistant echoes {HARNESS_CANARY}"),
            10,
        )),
    );
    let actor = SessionActor::new(environment.actor_config())?;
    let harness = environment.into_actor_harness(actor);
    let ui = harness
        .send_message(format!("my key is {HARNESS_CANARY}"), Vec::new())
        .await?;
    let raw = std::fs::read_to_string(harness.environment().session_dir.events_path())?;
    harness.close().await?;
    assert!(
        !format!("{ui:?}").contains(HARNESS_CANARY),
        "resolved secret leaked into UI events"
    );
    assert!(
        !raw.contains(HARNESS_CANARY),
        "resolved secret leaked into events.jsonl: {raw}"
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn streamed_deltas_redact_a_secret_split_across_chunks() -> HarnessResult<()> {
    let environment = HarnessEnvironment::new(HarnessOptions::default()).await?;
    let split = HARNESS_CANARY.len() / 2;
    let first = format!("echo {}", &HARNESS_CANARY[..split]);
    let second = format!("{} tail", &HARNESS_CANARY[split..]);
    environment.server().push(
        "/v1/responses",
        MockResponse::sse(&split_text_sse(
            "resp_split",
            &[first.as_str(), second.as_str()],
            10,
        )),
    );
    let actor = SessionActor::new(environment.actor_config())?;
    let harness = environment.into_actor_harness(actor);
    let ui = harness
        .send_message("stream a split secret", Vec::new())
        .await?;
    let mut streamed = String::new();
    for event in &ui {
        if let UiEvent::StreamDelta { text, .. } = event {
            streamed.push_str(text);
        }
    }
    assert_eq!(
        streamed, "echo [REDACTED] tail",
        "streamed text is redacted across chunk boundaries"
    );
    assert!(
        !format!("{ui:?}").contains(HARNESS_CANARY),
        "resolved secret leaked into UI events"
    );
    let raw = std::fs::read_to_string(harness.environment().session_dir.events_path())?;
    harness.close().await?;
    assert!(
        !raw.contains(HARNESS_CANARY),
        "resolved secret leaked into events.jsonl: {raw}"
    );
    Ok(())
}
