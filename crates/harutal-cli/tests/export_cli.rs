//! End-to-end tests for `harutal-cli export` (argument parsing, `HostClient`, binary, and daemon).

#![expect(
    clippy::unwrap_used,
    reason = "integration test helpers panic on setup/assertion failure"
)]

use std::ffi::OsString;
use std::future::Future;
use std::num::NonZeroU32;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::process::{Command, ExitCode};
use std::sync::Arc;
use std::task::{Context as TaskContext, Poll};

use harutal_cli::{ExportArgs, HELP_TEXT, parse_args, resolve_prompt, run_with_client};
use harutal_config::credentials::{
    CredentialName, CredentialStore, KeychainBackend, KeychainError,
};
use harutal_config::xdg::XdgRoots;
use harutal_core::content::{AssistantPart, UserContentPart};
use harutal_core::events::{
    EventEnvelope, LogRecord, SessionEvent, SessionHeader, ToolCallPayload,
};
use harutal_core::ids::{CallId, SecretString, Seq, SessionId};
use harutal_core::llm::{
    DiscoveredModel, EventStream, FinishReason, GenerateRequest, ModelDiscoveryRequest,
    ProviderError, StreamEvent,
};
use harutal_core::subagent::{
    BoardParticipation, SubagentDepth, SubagentLineage, SubagentName, SubagentWorkspace,
};
use harutal_core::tools::{FsListOutput, HostToolCall, HostToolOutput};
use harutal_core::traits::{BlobReader, CancelToken, LlmClient};
use harutal_host::{DaemonConfig, HarutaldServer, HostService, HostServiceConfig, InProcessHost};
use harutal_host_proto::{ExportFormat, HostClient, SessionExportDocument};
use jiff::Timestamp;
use tempfile::TempDir;
use tokio::sync::oneshot;

const TEST_CONFIG: &str = r#"version = 1

[agent]
provider = "fake"
model = "fake-model"
system_prompt = "You are a CLI export test harness."
output_limit_tokens = 4096
max_steps_per_turn = 10

[permissions]
mode = "workspace-write"

[providers.fake]
base_url = "https://example.invalid/v1"
api = "responses"
response_state = "stateless"
credential = "credential:fake"

[providers.fake.models.fake-model]
context_window = 128000
max_output_tokens = 4096
tool_calling = true
"#;

const KEYCHAIN_CANARY: &str = "unused-test-key";

struct StaticKeychain;

impl KeychainBackend for StaticKeychain {
    fn get(&self, _name: &CredentialName) -> Result<SecretString, KeychainError> {
        Ok(SecretString::from(KEYCHAIN_CANARY))
    }

    fn set(&self, _name: &CredentialName, _secret: &SecretString) -> Result<(), KeychainError> {
        Ok(())
    }

    fn delete(&self, _name: &CredentialName) -> Result<(), KeychainError> {
        Ok(())
    }
}

struct EmptyStream;

impl EventStream for EmptyStream {
    fn poll_next(self: Pin<&mut Self>, _cx: &mut TaskContext<'_>) -> Poll<Option<StreamEvent>> {
        Poll::Ready(None)
    }
}

struct NeverCalledLlm;

impl LlmClient for NeverCalledLlm {
    fn stream<'a>(
        &'a self,
        _req: GenerateRequest,
        _blobs: &'a dyn BlobReader,
        _cancel: CancelToken,
    ) -> Pin<Box<dyn EventStream + 'a>> {
        Box::pin(EmptyStream)
    }

    fn discover_models<'a>(
        &'a self,
        _request: &ModelDiscoveryRequest,
        _cancel: CancelToken,
    ) -> Pin<Box<dyn Future<Output = Result<Vec<DiscoveredModel>, ProviderError>> + Send + 'a>>
    {
        Box::pin(async { Ok(Vec::new()) })
    }
}

struct TestEnv {
    _tmp: TempDir,
    xdg: XdgRoots,
    home: PathBuf,
    config_home: PathBuf,
    data_home: PathBuf,
    state_home: PathBuf,
    cache_home: PathBuf,
    service: Arc<HostService>,
}

impl TestEnv {
    fn new() -> Self {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let home = root.join("home");
        let config_home = root.join("config");
        let data_home = root.join("data");
        let state_home = root.join("state");
        let cache_home = root.join("cache");
        let workspace = root.join("ws");
        let xdg = XdgRoots::from_paths(
            Some(&home),
            Some(&config_home),
            Some(&data_home),
            Some(&state_home),
            Some(&cache_home),
        )
        .unwrap();
        for dir in [
            xdg.config_dir(),
            xdg.data_dir(),
            xdg.state_dir(),
            xdg.cache_dir(),
            workspace.clone(),
        ] {
            std::fs::create_dir_all(dir).unwrap();
        }
        std::fs::write(xdg.config_file(), TEST_CONFIG).unwrap();
        write_fallback_credentials(&xdg.credentials_file());

        let cfg = HostServiceConfig::new(xdg.clone());
        let service = HostService::with_llm(
            cfg,
            Arc::new(NeverCalledLlm),
            CredentialStore::new(xdg.credentials_file(), Box::new(StaticKeychain)),
            CredentialStore::new(xdg.credentials_file(), Box::new(StaticKeychain)),
        )
        .unwrap();
        Self {
            _tmp: tmp,
            xdg,
            home,
            config_home,
            data_home,
            state_home,
            cache_home,
            service,
        }
    }

    fn bin_command(&self) -> Command {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_harutal-cli"));
        cmd.env("HOME", &self.home)
            .env("XDG_CONFIG_HOME", &self.config_home)
            .env("XDG_DATA_HOME", &self.data_home)
            .env("XDG_STATE_HOME", &self.state_home)
            .env("XDG_CACHE_HOME", &self.cache_home)
            .stdin(std::process::Stdio::null());
        cmd
    }
}

fn write_fallback_credentials(path: &Path) {
    use std::io::Write as _;
    use std::os::unix::fs::{OpenOptionsExt as _, PermissionsExt as _};

    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).unwrap();
        std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700)).unwrap();
    }
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(path)
        .unwrap();
    file.set_permissions(std::fs::Permissions::from_mode(0o600))
        .unwrap();
    writeln!(
        file,
        "version = 1\n\n[credentials]\nfake = \"{KEYCHAIN_CANARY}\""
    )
    .unwrap();
    file.sync_all().unwrap();
}

fn sid(n: u64) -> SessionId {
    format!("00000000-0000-7000-8000-{n:012x}").parse().unwrap()
}

fn lineage(root: SessionId, parent: SessionId, depth: u32, name: &str) -> SubagentLineage {
    SubagentLineage {
        root_session_id: root,
        parent_session_id: parent,
        depth: SubagentDepth::new(NonZeroU32::new(depth).unwrap()),
        name: SubagentName::try_new(name).unwrap(),
        role: None,
        workspace: SubagentWorkspace::Inherit,
        board: BoardParticipation::Isolated,
    }
}

fn write_session(
    sessions_root: &Path,
    session_id: SessionId,
    created_at: Timestamp,
    lineage: Option<SubagentLineage>,
    events: Vec<SessionEvent>,
) {
    let dir = sessions_root.join(session_id.to_string());
    std::fs::create_dir_all(&dir).unwrap();
    let header = SessionHeader::new(session_id, created_at, PathBuf::from("/workspace"), "0.0.1")
        .with_lineage(lineage);
    let mut text = serde_json::to_string(&LogRecord::Header(header)).unwrap();
    text.push('\n');
    for (index, event) in events.into_iter().enumerate() {
        let seq = Seq(u64::try_from(index).unwrap());
        let envelope = EventEnvelope::new(seq, created_at, event);
        text.push_str(&serde_json::to_string(&LogRecord::Event(envelope)).unwrap());
        text.push('\n');
    }
    std::fs::write(dir.join("events.jsonl"), text).unwrap();
}

fn write_root_and_children(sessions_root: &Path) -> (SessionId, SessionId, SessionId) {
    let root = sid(501);
    let beta = sid(502);
    let alpha = sid(503);
    let t1 = harutal_core::ids::TurnId::from_u128(0x9001);
    let t2 = harutal_core::ids::TurnId::from_u128(0x9002);
    let step = harutal_core::ids::StepId::from_u128(0x9003);
    let created = "2026-03-01T12:00:00.000Z".parse::<Timestamp>().unwrap();

    let root_events = vec![
        SessionEvent::TurnStart { turn_id: t1 },
        SessionEvent::UserMessage {
            turn_id: t1,
            content: vec![UserContentPart::Text {
                text: format!("Root question with secret {KEYCHAIN_CANARY} inside"),
            }],
        },
        SessionEvent::AssistantMessage {
            turn_id: t1,
            step_id: step,
            content: vec![
                AssistantPart::Reasoning {
                    text: "Root reasoning about files".to_owned(),
                },
                AssistantPart::Text {
                    text: "Root final answer".to_owned(),
                },
            ],
            provider_items: Vec::new(),
            finish_reason: Some(FinishReason::ToolCalls),
        },
        SessionEvent::ToolCall {
            call_id: CallId::try_new("call_root_list").unwrap(),
            turn_id: t1,
            step_id: step,
            payload: ToolCallPayload::HostTool {
                parent_call_id: CallId::try_new("call_outer_root").unwrap(),
                call: HostToolCall::FsList(harutal_core::tools::FsListArgs {
                    path: Some("src".to_owned()),
                }),
            },
        },
        SessionEvent::ToolResult {
            call_id: CallId::try_new("call_root_list").unwrap(),
            outcome: harutal_core::events::ToolOutcome::Ok(
                harutal_core::events::ToolResultPayload::HostTool(HostToolOutput::FsList(
                    FsListOutput {
                        entries: Vec::new(),
                    },
                )),
            ),
            duration: std::time::Duration::from_millis(12),
        },
        SessionEvent::Usage {
            request_id: harutal_core::ids::RequestId::from_u128(0x9010),
            attempt: NonZeroU32::MIN,
            input_tokens: 321,
            output_tokens: 45,
            reasoning_tokens: Some(7),
            cached_input_tokens: Some(100),
        },
        SessionEvent::TurnEnd {
            turn_id: t1,
            reason: harutal_core::events::TurnEndReason::Complete,
        },
    ];
    write_session(sessions_root, root, created, None, root_events);

    for (id, name, text, turn_id) in [
        (beta, "beta", "beta child task", t2),
        (
            alpha,
            "alpha",
            "alpha child task",
            harutal_core::ids::TurnId::from_u128(0x9004),
        ),
    ] {
        write_session(
            sessions_root,
            id,
            created + jiff::Span::new().seconds(10),
            Some(lineage(root, root, 1, name)),
            vec![
                SessionEvent::TurnStart { turn_id },
                SessionEvent::UserMessage {
                    turn_id,
                    content: vec![UserContentPart::Text {
                        text: text.to_owned(),
                    }],
                },
                SessionEvent::TurnEnd {
                    turn_id,
                    reason: harutal_core::events::TurnEndReason::Complete,
                },
            ],
        );
    }
    (root, alpha, beta)
}

fn parse(strs: &[&str]) -> Result<harutal_cli::CliArgs, harutal_cli::ArgError> {
    parse_args(strs.iter().map(|s| OsString::from(*s)))
}

#[test]
fn export_args_parse_help_and_validation_errors() {
    let id = sid(42).to_string();

    let simple = parse(&["export", &id, "--format", "markdown"]).unwrap();
    assert_eq!(
        simple.export,
        Some(ExportArgs {
            session_id: sid(42),
            format: ExportFormat::Markdown,
            include_children: false,
            output: None,
        })
    );
    assert!(!simple.daemon);

    let full = parse(&[
        "export",
        &id,
        "--format",
        "json",
        "--include-children",
        "--output",
        "/tmp/transcript.json",
        "--daemon",
        "--socket",
        "/tmp/harutald.sock",
    ])
    .unwrap();
    assert_eq!(
        full.export.as_ref().map(|e| e.format),
        Some(ExportFormat::Json)
    );
    assert!(full.daemon);
    assert_eq!(full.socket, Some(PathBuf::from("/tmp/harutald.sock")));
    assert_eq!(
        full.export.as_ref().and_then(|e| e.output.as_deref()),
        Some(Path::new("/tmp/transcript.json"))
    );
    assert!(full.export.as_ref().is_some_and(|e| e.include_children));

    // Global --daemon / --socket before the subcommand also work.
    let global_flags = parse(&[
        "--daemon",
        "--socket",
        "/tmp/other.sock",
        "export",
        &id,
        "--format",
        "markdown",
    ])
    .unwrap();
    assert!(global_flags.daemon);
    assert_eq!(global_flags.socket, Some(PathBuf::from("/tmp/other.sock")));
    assert!(global_flags.export.is_some());

    // Help inside `export` works without session id or format.
    let help = parse(&["export", "--help"]).unwrap();
    assert!(help.help);

    // `resolve_prompt` never reads stdin for export.
    struct PanicReader;
    impl std::io::Read for PanicReader {
        fn read(&mut self, _buf: &mut [u8]) -> std::io::Result<usize> {
            panic!("export must not read stdin")
        }
    }
    assert!(
        resolve_prompt(&simple, &mut PanicReader)
            .unwrap()
            .is_empty()
    );
    assert!(HELP_TEXT.contains("harutal-cli export <SESSION_ID>"));
    assert!(HELP_TEXT.contains("--include-children"));
    assert!(HELP_TEXT.contains("--output <PATH>"));

    // Validation failures.
    for bad in [
        vec!["export"],
        vec!["export", "--format", "json"],
        vec!["export", &id],
        vec!["export", "not-a-session-uuid", "--format", "json"],
        vec!["export", &id, "--format", "yaml"],
        vec!["export", &id, "--format", "json", "--output"],
        vec!["export", &id, "--format"],
        vec!["export", &id, "extra-positional", "--format", "json"],
        vec!["--output", "x.json"],
        vec!["--include-children"],
        vec!["--format", "json"],
        vec!["export", &id, "--format", "json", "--json"],
        vec!["export", &id, "--format", "json", "--list-models"],
        vec!["--prompt", "hi", "export", &id, "--format", "json"],
        vec!["--session", &id, "export", &id, "--format", "json"],
        vec!["export", &id, "export", "--format", "json"],
        vec!["--workspace", "/tmp/ws", "export", &id, "--format", "json"],
        vec!["export", &id, "--format", "json", "--bogus-flag"],
    ] {
        let err = parse(&bad).expect_err("expected parse error");
        let msg = err.to_string();
        assert!(
            !msg.is_empty(),
            "error message must be non-empty for {bad:?}"
        );
    }

    assert!(matches!(
        parse(&["export", &id, "--format"]).unwrap_err(),
        harutal_cli::ArgError::MissingValue("--format")
    ));
    assert!(matches!(
        parse(&["export", &id, "--format", "json", "--output"]).unwrap_err(),
        harutal_cli::ArgError::MissingValue("--output")
    ));
    assert!(matches!(
        parse(&["export", &id, "--format", "yaml"]).unwrap_err(),
        harutal_cli::ArgError::InvalidValue {
            flag: "--format",
            ..
        }
    ));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn export_over_in_process_host_client_stdout_output_and_include_children() {
    let env = TestEnv::new();
    let (root, alpha, beta) = write_root_and_children(&env.xdg.sessions_dir());
    let root_str = root.to_string();
    let host: Arc<dyn HostClient> = Arc::new(InProcessHost::new(Arc::clone(&env.service)));

    // Markdown to stdout (children excluded by default, host secret redacted).
    let md_args = parse(&["export", &root_str, "--format", "markdown"]).unwrap();
    let mut out = Vec::new();
    let mut err = Vec::new();
    let code = run_with_client(
        &md_args,
        String::new(),
        Arc::clone(&host),
        &env.xdg,
        &mut out,
        &mut err,
    )
    .await;
    assert_eq!(code, ExitCode::SUCCESS);
    assert!(err.is_empty(), "stderr: {}", String::from_utf8_lossy(&err));
    let md = String::from_utf8(out).unwrap();
    assert!(md.contains("# Harutal session transcript"));
    assert!(md.contains("Root final answer"));
    assert!(md.contains("Root reasoning about files"));
    assert!(md.contains("fs.list"));
    assert!(md.contains("input=321 tokens, output=45 tokens"));
    assert!(md.contains("[REDACTED]"));
    assert!(!md.contains(KEYCHAIN_CANARY));
    assert!(!md.contains("alpha child task"));
    assert!(!md.contains("beta child task"));

    // JSON with --include-children to stdout.
    let json_args = parse(&[
        "export",
        &root_str,
        "--format",
        "json",
        "--include-children",
    ])
    .unwrap();
    let mut out = Vec::new();
    let mut err = Vec::new();
    let code = run_with_client(
        &json_args,
        String::new(),
        Arc::clone(&host),
        &env.xdg,
        &mut out,
        &mut err,
    )
    .await;
    assert_eq!(code, ExitCode::SUCCESS);
    let doc: SessionExportDocument =
        serde_json::from_str(&String::from_utf8(out).unwrap()).unwrap();
    let ids: Vec<SessionId> = doc.sessions.iter().map(|s| s.session_id).collect();
    assert_eq!(ids, vec![root, alpha, beta]);

    // JSON to --output replaces an existing file atomically without touching stdout.
    let output_path = env.home.join("exports/nested/transcript.json");
    std::fs::create_dir_all(output_path.parent().unwrap()).unwrap();
    std::fs::write(&output_path, b"old garbage content that must be replaced").unwrap();
    let out_str = output_path.display().to_string();
    let file_args = parse(&[
        "export",
        &root_str,
        "--format",
        "json",
        "--include-children",
        "--output",
        &out_str,
    ])
    .unwrap();
    let mut out = Vec::new();
    let mut err = Vec::new();
    let code = run_with_client(
        &file_args,
        String::new(),
        Arc::clone(&host),
        &env.xdg,
        &mut out,
        &mut err,
    )
    .await;
    assert_eq!(code, ExitCode::SUCCESS);
    assert!(out.is_empty());
    assert!(err.is_empty(), "stderr: {}", String::from_utf8_lossy(&err));
    let file_bytes = std::fs::read_to_string(&output_path).unwrap();
    let file_doc: SessionExportDocument = serde_json::from_str(&file_bytes).unwrap();
    assert_eq!(file_doc.sessions.len(), 3);
    assert_eq!(file_doc.session_id, root);
    let entries: Vec<_> = std::fs::read_dir(output_path.parent().unwrap())
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .collect();
    assert_eq!(entries.len(), 1, "no leftover temp files: {entries:?}");

    // Nonexistent session fails cleanly on stderr and non-zero exit.
    let missing_str = sid(777).to_string();
    let missing_args = parse(&["export", &missing_str, "--format", "markdown"]).unwrap();
    let mut out = Vec::new();
    let mut err = Vec::new();
    let code = run_with_client(
        &missing_args,
        String::new(),
        host,
        &env.xdg,
        &mut out,
        &mut err,
    )
    .await;
    assert_eq!(code, ExitCode::FAILURE);
    assert!(out.is_empty());
    assert!(String::from_utf8_lossy(&err).contains("session not found"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn export_real_binary_in_process_and_over_daemon() {
    let env = TestEnv::new();
    let (root, _alpha, _beta) = write_root_and_children(&env.xdg.sessions_dir());
    let root_str = root.to_string();

    // 1. Default InProcessHost binary: JSON to stdout and Markdown to --output.
    let inproc_json = env
        .bin_command()
        .args([
            "export",
            &root_str,
            "--format",
            "json",
            "--include-children",
        ])
        .output()
        .unwrap();
    assert!(
        inproc_json.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&inproc_json.stderr)
    );
    assert!(inproc_json.stderr.is_empty());
    let inproc_json_str = String::from_utf8(inproc_json.stdout).unwrap();
    let doc: SessionExportDocument = serde_json::from_str(&inproc_json_str).unwrap();
    assert_eq!(doc.sessions.len(), 3);
    assert!(!inproc_json_str.contains(KEYCHAIN_CANARY));

    let inproc_md = env
        .bin_command()
        .args(["export", &root_str, "--format", "markdown"])
        .output()
        .unwrap();
    assert!(inproc_md.status.success());
    assert!(!String::from_utf8_lossy(&inproc_md.stdout).is_empty());

    let md_out_path = env.home.join("binary-export.md");
    let md_out_str = md_out_path.display().to_string();
    let inproc_file = env
        .bin_command()
        .args([
            "export",
            &root_str,
            "--format",
            "markdown",
            "--output",
            &md_out_str,
        ])
        .output()
        .unwrap();
    assert!(inproc_file.status.success());
    assert!(inproc_file.stdout.is_empty());
    assert_eq!(
        std::fs::read_to_string(&md_out_path).unwrap(),
        String::from_utf8(inproc_md.stdout.clone()).unwrap()
    );

    // 2. Real harutald daemon over Unix domain socket with --daemon and --socket.
    let socket_path = env.home.join("run").join("daemon.sock");
    std::fs::create_dir_all(socket_path.parent().unwrap()).unwrap();
    let server = HarutaldServer::bind(
        Arc::clone(&env.service),
        DaemonConfig {
            socket_path: socket_path.clone(),
            idle_actor_ttl: None,
        },
    )
    .unwrap();
    let (shutdown_tx, shutdown_rx) = oneshot::channel::<()>();
    let server_task = tokio::spawn(async move {
        server
            .run(async move {
                let _ignored = shutdown_rx.await;
            })
            .await
    });
    let socket_str = socket_path.display().to_string();

    // Flags after subcommand.
    let daemon_json = env
        .bin_command()
        .args([
            "export",
            &root_str,
            "--format",
            "json",
            "--include-children",
            "--daemon",
            "--socket",
            &socket_str,
        ])
        .output()
        .unwrap();
    assert!(
        daemon_json.status.success(),
        "daemon stderr: {}",
        String::from_utf8_lossy(&daemon_json.stderr)
    );
    assert_eq!(
        String::from_utf8(daemon_json.stdout).unwrap(),
        inproc_json_str
    );

    // Flags before subcommand.
    let daemon_md = env
        .bin_command()
        .args([
            "--daemon",
            "--socket",
            &socket_str,
            "export",
            &root_str,
            "--format",
            "markdown",
        ])
        .output()
        .unwrap();
    assert!(
        daemon_md.status.success(),
        "daemon stderr: {}",
        String::from_utf8_lossy(&daemon_md.stderr)
    );
    assert_eq!(daemon_md.stdout, inproc_md.stdout);

    // --output over daemon.
    let daemon_out_path = env.home.join("daemon-export.json");
    let daemon_out_str = daemon_out_path.display().to_string();
    let daemon_file = env
        .bin_command()
        .args([
            "export",
            &root_str,
            "--format",
            "json",
            "--include-children",
            "--output",
            &daemon_out_str,
            "--daemon",
            "--socket",
            &socket_str,
        ])
        .output()
        .unwrap();
    assert!(daemon_file.status.success());
    assert!(daemon_file.stdout.is_empty());
    assert_eq!(
        std::fs::read_to_string(&daemon_out_path).unwrap(),
        inproc_json_str
    );

    // 3. CLI argument validation exit codes and help output on the real binary.
    for bad in [
        vec!["export"],
        vec!["export", root_str.as_str(), "--format", "yaml"],
        vec!["export", root_str.as_str(), "--format", "json", "--json"],
        vec!["export", root_str.as_str(), "--version"],
    ] {
        let out = env.bin_command().args(&bad).output().unwrap();
        assert_eq!(out.status.code(), Some(2), "args {bad:?}");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains("Usage:"),
            "stderr should include usage: {stderr}"
        );
    }

    let help = env.bin_command().args(["--help"]).output().unwrap();
    assert!(help.status.success());
    assert!(String::from_utf8_lossy(&help.stdout).contains("harutal-cli export <SESSION_ID>"));

    // 4. Degraded sealed history emits warning on stderr and exits 0.
    let degraded = sid(555);
    let degraded_dir = env.xdg.sessions_dir().join(degraded.to_string());
    let degraded_seg_dir = degraded_dir.join("segments");
    std::fs::create_dir_all(&degraded_seg_dir).unwrap();
    let created = "2026-03-01T12:00:00.000Z".parse::<Timestamp>().unwrap();
    let missing_digest = harutal_core::ids::Sha256Digest::from_bytes(b"missing-segment");
    let header = SessionHeader::with_format(
        SessionHeader::SEGMENTED_FORMAT,
        degraded,
        created,
        PathBuf::from("/workspace"),
        "0.0.1",
    )
    .with_segment(Some(harutal_core::events::SegmentInfo {
        index: 1,
        first_seq: Seq(1),
        previous: Some(harutal_core::events::SegmentReference {
            path: "segments/000000-000000-missing.jsonl.zst".to_owned(),
            first_seq: Seq(0),
            last_seq: Seq(0),
            event_count: 1,
            sha256: missing_digest,
            uncompressed_sha256: missing_digest,
        }),
    }));
    let checkpoint = SessionEvent::ContextCheckpoint {
        source_seq: Seq(0),
        events: Vec::new(),
        memory: None,
    };
    let mut degraded_log = serde_json::to_string(&LogRecord::Header(header)).unwrap();
    degraded_log.push('\n');
    degraded_log.push_str(
        &serde_json::to_string(&LogRecord::Event(EventEnvelope::new(
            Seq(1),
            created,
            checkpoint,
        )))
        .unwrap(),
    );
    degraded_log.push('\n');
    std::fs::write(degraded_dir.join("events.jsonl"), degraded_log).unwrap();
    let degraded_out = env
        .bin_command()
        .args(["export", &degraded.to_string(), "--format", "markdown"])
        .output()
        .unwrap();
    assert!(
        degraded_out.status.success(),
        "degraded stderr: {}",
        String::from_utf8_lossy(&degraded_out.stderr)
    );
    let degraded_stderr = String::from_utf8_lossy(&degraded_out.stderr);
    assert!(
        degraded_stderr.contains("warning:"),
        "expected warning on stderr, got: {degraded_stderr}"
    );
    assert!(
        String::from_utf8_lossy(&degraded_out.stdout)
            .contains("Sealed session history is missing or corrupt")
    );

    let _ignored = shutdown_tx.send(());
    let _ignored = server_task.await;
}
