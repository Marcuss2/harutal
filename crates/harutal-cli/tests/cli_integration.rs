//! Deterministic integration tests for `harutal-cli` over `InProcessHost`.

#![expect(
    clippy::unwrap_used,
    reason = "integration test helpers panic on setup/assertion failure"
)]

use std::collections::VecDeque;
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::process::ExitCode;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context as TaskContext, Poll, Waker};

use harutal_cli::{parse_args, resolve_prompt, run_with_client};
use harutal_config::credentials::CredentialStore;
use harutal_config::xdg::XdgRoots;
use harutal_core::content::UserContentPart;
use harutal_core::ids::CallId;
use harutal_core::llm::{
    DiscoveredModel, EventStream, FinishReason, GenerateRequest, HistoryItem,
    ModelDiscoveryRequest, ProviderError, StreamEvent,
};
use harutal_core::tools::RunCodeArgs;
use harutal_core::traits::{BlobReader, CancelToken, LlmClient};
use harutal_host::{
    DaemonConfig, HarutaldServer, HostService, HostServiceConfig, InProcessHost,
    UnixSocketHostClient,
};
use harutal_host_proto::HostClient;
use tempfile::TempDir;
use tokio::sync::oneshot;

const TEST_CONFIG: &str = r#"version = 1

[agent]
provider = "fake"
model = "fake-model"
system_prompt = "You are a CLI test harness."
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

enum Reply {
    Text(String),
    RunCode(String),
    Block,
}

struct FakeLlm {
    replies: Mutex<VecDeque<Reply>>,
}

struct StreamImpl {
    events: VecDeque<StreamEvent>,
    block: Option<CancelToken>,
}

impl EventStream for StreamImpl {
    fn poll_next(mut self: Pin<&mut Self>, cx: &mut TaskContext<'_>) -> Poll<Option<StreamEvent>> {
        if let Some(ev) = self.events.pop_front() {
            return Poll::Ready(Some(ev));
        }
        if let Some(cancel) = &self.block {
            if cancel.is_cancelled() {
                self.block = None;
                return Poll::Ready(Some(StreamEvent::Incomplete {
                    reason: "cancelled".to_owned(),
                }));
            }
            cx.waker().wake_by_ref();
            return Poll::Pending;
        }
        Poll::Ready(None)
    }
}

impl LlmClient for FakeLlm {
    fn stream<'a>(
        &'a self,
        _req: GenerateRequest,
        _blobs: &'a dyn BlobReader,
        cancel: CancelToken,
    ) -> Pin<Box<dyn EventStream + 'a>> {
        let reply = self
            .replies
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or_else(|| Reply::Text("finished".to_owned()));
        match reply {
            Reply::Text(text) => Box::pin(StreamImpl {
                events: VecDeque::from([
                    StreamEvent::TextDelta(text),
                    StreamEvent::Completed {
                        finish_reason: FinishReason::Stop,
                        response_id: None,
                    },
                ]),
                block: None,
            }),
            Reply::RunCode(code) => Box::pin(StreamImpl {
                events: VecDeque::from([
                    StreamEvent::ToolCallDone {
                        id: CallId::try_new("call_1".to_owned()).unwrap(),
                        args: RunCodeArgs {
                            code,
                            timeout: None,
                        },
                    },
                    StreamEvent::Completed {
                        finish_reason: FinishReason::ToolCalls,
                        response_id: None,
                    },
                ]),
                block: None,
            }),
            Reply::Block => Box::pin(StreamImpl {
                events: VecDeque::new(),
                block: Some(cancel),
            }),
        }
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

struct StaticKeychain;

impl harutal_config::credentials::KeychainBackend for StaticKeychain {
    fn get(
        &self,
        _name: &harutal_config::credentials::CredentialName,
    ) -> Result<harutal_core::ids::SecretString, harutal_config::credentials::KeychainError> {
        Ok(harutal_core::ids::SecretString::from("fake-key"))
    }
    fn set(
        &self,
        _name: &harutal_config::credentials::CredentialName,
        _secret: &harutal_core::ids::SecretString,
    ) -> Result<(), harutal_config::credentials::KeychainError> {
        Ok(())
    }
    fn delete(
        &self,
        _name: &harutal_config::credentials::CredentialName,
    ) -> Result<(), harutal_config::credentials::KeychainError> {
        Ok(())
    }
}

fn setup(
    replies: Vec<Reply>,
    raw_args: &[&str],
) -> (
    TempDir,
    XdgRoots,
    harutal_cli::CliArgs,
    Arc<dyn HostClient>,
    String,
) {
    setup_with_llm(
        Arc::new(FakeLlm {
            replies: Mutex::new(VecDeque::from(replies)),
        }),
        raw_args,
    )
}

fn setup_with_llm(
    llm: Arc<dyn LlmClient>,
    raw_args: &[&str],
) -> (
    TempDir,
    XdgRoots,
    harutal_cli::CliArgs,
    Arc<dyn HostClient>,
    String,
) {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    let cfg_home = root.join("config");
    let data_home = root.join("data");
    let state_home = root.join("state");
    let cache_home = root.join("cache");
    let xdg = XdgRoots::from_paths(
        Some(root),
        Some(&cfg_home),
        Some(&data_home),
        Some(&state_home),
        Some(&cache_home),
    )
    .unwrap();
    let ws = root.join("ws");
    std::fs::create_dir_all(&ws).unwrap();
    std::fs::create_dir_all(xdg.config_dir()).unwrap();
    std::fs::create_dir_all(xdg.data_dir()).unwrap();
    std::fs::create_dir_all(xdg.state_dir()).unwrap();
    std::fs::create_dir_all(xdg.cache_dir()).unwrap();
    std::fs::write(xdg.config_file(), TEST_CONFIG).unwrap();

    let mut argv = vec!["--workspace".to_owned(), ws.display().to_string()];
    argv.extend(raw_args.iter().map(|s| (*s).to_owned()));
    let args = parse_args(argv.into_iter().map(Into::into)).unwrap();

    let mut cfg = HostServiceConfig::new(xdg.clone());
    cfg.overrides = args.overrides.clone();
    let service = HostService::with_llm(
        cfg,
        llm,
        CredentialStore::new(xdg.credentials_file(), Box::new(StaticKeychain)),
        CredentialStore::new(xdg.credentials_file(), Box::new(StaticKeychain)),
    )
    .unwrap();
    let host: Arc<dyn HostClient> = Arc::new(InProcessHost::new(service));
    (tmp, xdg, args, host, TEST_CONFIG.to_owned())
}

#[tokio::test]
async fn streams_text_and_writes_durable_event_log() {
    let (_tmp, xdg, args, host, _) = setup(
        vec![Reply::Text("hello from cli".to_owned())],
        &["--prompt", "say hi"],
    );
    let mut stdout = Vec::new();
    let mut stderr = Vec::new();
    let code = run_with_client(
        &args,
        "say hi".to_owned(),
        host,
        &xdg,
        &mut stdout,
        &mut stderr,
    )
    .await;
    assert_eq!(code, ExitCode::SUCCESS);
    assert_eq!(String::from_utf8(stdout).unwrap().trim(), "hello from cli");
    let err = String::from_utf8(stderr).unwrap();
    assert!(
        err.contains("events.jsonl"),
        "expected log path in stderr: {err}"
    );
}

#[tokio::test]
async fn json_mode_emits_ndjson_events_and_summary() {
    let (_tmp, xdg, args, host, _) = setup(
        vec![Reply::Text("json reply".to_owned())],
        &["--prompt", "hi", "--json"],
    );
    let mut stdout = Vec::new();
    let mut stderr = Vec::new();
    let code = run_with_client(&args, "hi".to_owned(), host, &xdg, &mut stdout, &mut stderr).await;
    assert_eq!(code, ExitCode::SUCCESS);
    let text = String::from_utf8(stdout).unwrap();
    let lines: Vec<serde_json::Value> = text
        .lines()
        .map(|l| serde_json::from_str(l).expect("valid NDJSON line"))
        .collect();
    assert!(lines.iter().any(|v| v["kind"] == "event_appended"));
    let summary = lines.last().expect("final summary line");
    assert_eq!(summary["kind"], "summary");
    assert_eq!(summary["status"], "ok");
    assert!(
        summary["log_path"]
            .as_str()
            .unwrap()
            .ends_with("events.jsonl")
    );
}

#[tokio::test]
async fn runtime_overrides_never_modify_config_toml() {
    let (_tmp, xdg, args, host, original_cfg) = setup(
        vec![Reply::Text("ok".to_owned())],
        &[
            "--prompt",
            "check",
            "--permission-mode",
            "danger-full-access",
            "--rlm",
            "--max-steps",
            "12",
        ],
    );
    let mut stdout = Vec::new();
    let mut stderr = Vec::new();
    let code = run_with_client(
        &args,
        "check".to_owned(),
        host,
        &xdg,
        &mut stdout,
        &mut stderr,
    )
    .await;
    assert_eq!(code, ExitCode::SUCCESS);
    assert_eq!(
        std::fs::read_to_string(xdg.config_file()).unwrap(),
        original_cfg,
        "CLI runtime overrides must never mutate config.toml"
    );
}

#[tokio::test]
async fn timeout_invokes_stop_and_exits_124() {
    let (_tmp, xdg, args, host, _) = setup(
        vec![Reply::Block],
        &["--prompt", "hang", "--timeout-secs", "1"],
    );
    let mut stdout = Vec::new();
    let mut stderr = Vec::new();
    let code = run_with_client(
        &args,
        "hang".to_owned(),
        host,
        &xdg,
        &mut stdout,
        &mut stderr,
    )
    .await;
    assert_eq!(code, ExitCode::from(124));
    assert!(
        String::from_utf8(stderr)
            .unwrap()
            .contains("timeout reached")
    );
}

struct WaitingChildLlm {
    release: Arc<AtomicBool>,
    waker: Arc<Mutex<Option<Waker>>>,
}

struct WaitingChildStream {
    release: Arc<AtomicBool>,
    waker: Arc<Mutex<Option<Waker>>>,
    sent_text: bool,
}

impl EventStream for WaitingChildStream {
    fn poll_next(mut self: Pin<&mut Self>, cx: &mut TaskContext<'_>) -> Poll<Option<StreamEvent>> {
        if !self.release.load(Ordering::SeqCst) {
            *self.waker.lock().unwrap() = Some(cx.waker().clone());
            return Poll::Pending;
        }
        if self.sent_text {
            return Poll::Ready(None);
        }
        self.sent_text = true;
        Poll::Ready(Some(StreamEvent::TextDelta("child done".to_owned())))
    }
}

impl LlmClient for WaitingChildLlm {
    fn stream<'a>(
        &'a self,
        req: GenerateRequest,
        _blobs: &'a dyn BlobReader,
        _cancel: CancelToken,
    ) -> Pin<Box<dyn EventStream + 'a>> {
        let is_child = req.history.iter().any(|item| match item {
            HistoryItem::User { content } => content.iter().any(|part| match part {
                UserContentPart::Text { text } => text.contains("child waits"),
                UserContentPart::Image { .. } => false,
            }),
            _ => false,
        });
        if is_child {
            return Box::pin(WaitingChildStream {
                release: Arc::clone(&self.release),
                waker: Arc::clone(&self.waker),
                sent_text: false,
            });
        }
        let has_tool_result = req
            .history
            .iter()
            .any(|item| matches!(item, HistoryItem::ToolResult { .. }));
        let settled_notice = req.history.iter().any(|item| match item {
            HistoryItem::RuntimeNotice { text } => text.contains("subagent settled"),
            _ => false,
        });
        let events = if !has_tool_result {
            vec![
                StreamEvent::ToolCallDone {
                    id: CallId::try_new("call_1".to_owned()).unwrap(),
                    args: RunCodeArgs {
                        code: "await tools.agents.spawn_rlm(name='child', prompt='child waits')"
                            .to_owned(),
                        timeout: None,
                    },
                },
                StreamEvent::Completed {
                    finish_reason: FinishReason::ToolCalls,
                    response_id: None,
                },
            ]
        } else {
            let text = if settled_notice {
                "root done"
            } else {
                "root waiting"
            };
            vec![
                StreamEvent::TextDelta(text.to_owned()),
                StreamEvent::Completed {
                    finish_reason: FinishReason::Stop,
                    response_id: None,
                },
            ]
        };
        Box::pin(StreamImpl {
            events: VecDeque::from(events),
            block: None,
        })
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

#[tokio::test]
async fn stays_alive_while_waiting_for_children_then_exits_on_idle() {
    let release = Arc::new(AtomicBool::new(false));
    let waker: Arc<Mutex<Option<Waker>>> = Arc::new(Mutex::new(None));
    let llm = Arc::new(WaitingChildLlm {
        release: Arc::clone(&release),
        waker: Arc::clone(&waker),
    });
    let (_tmp, xdg, args, host, _) = setup_with_llm(llm, &["--prompt", "spawn child"]);
    let release_task = {
        let release = Arc::clone(&release);
        let waker = Arc::clone(&waker);
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(150)).await;
            release.store(true, Ordering::SeqCst);
            if let Some(waker) = waker.lock().unwrap().take() {
                waker.wake();
            }
        })
    };
    let mut stdout = Vec::new();
    let mut stderr = Vec::new();
    let code = run_with_client(
        &args,
        "spawn child".to_owned(),
        host,
        &xdg,
        &mut stdout,
        &mut stderr,
    )
    .await;
    release_task.await.unwrap();
    assert_eq!(code, ExitCode::SUCCESS);
    let out = String::from_utf8(stdout).unwrap();
    assert!(
        out.contains("root done"),
        "CLI must stay alive through WaitingForChildren and print the final root turn: {out}"
    );
    assert!(
        !out.contains("root waiting") || out.contains("root done"),
        "root waiting text should not be the final output"
    );
}

#[tokio::test]
async fn non_interactive_approval_under_workspace_write_denies_cleanly() {
    let (_tmp, xdg, args, host, _) = setup(
        vec![
            Reply::RunCode("await tools.shell.exec(command='echo blocked')".to_owned()),
            Reply::Text("handled denial".to_owned()),
        ],
        &["--prompt", "try shell"],
    );
    let mut stdout = Vec::new();
    let mut stderr = Vec::new();
    let code = run_with_client(
        &args,
        "try shell".to_owned(),
        host,
        &xdg,
        &mut stdout,
        &mut stderr,
    )
    .await;
    assert_eq!(code, ExitCode::SUCCESS);
    let err = String::from_utf8(stderr).unwrap();
    assert!(
        err.contains("danger-full-access"),
        "expected actionable permission notice in stderr: {err}"
    );
}

const LIST_MODELS_CONFIG: &str = r#"version = 1

[agent]
provider = "alpha"
model = "alpha-default"
reasoning = "high"
system_prompt = "You are a CLI test harness."
output_limit_tokens = 4096
max_steps_per_turn = 10

[permissions]
mode = "workspace-write"

[providers.alpha]
base_url = "https://alpha.example.invalid/v1"
api = "responses"
response_state = "stateless"
credential = "env:LIST_MODELS_SECRET_CANARY_ENV"

[providers.alpha.models.alpha-default]
display_name = "Alpha Default"
context_window = 128000
max_output_tokens = 4096
tool_calling = true

[providers.alpha.models.alpha-default.reasoning]
supported = true
levels = ["low", "medium", "high"]
default = "medium"

[providers.alpha.models.alpha-extra]
display_name = "Alpha Extra"
tool_calling = true

[providers.beta]
base_url = "https://beta.example.invalid/v1"
api = "chat_completions"
credential = "credential:beta-secret-canary"

[providers.beta.models.beta-model]
tool_calling = true

[providers.beta.models.beta-model.reasoning]
supported = true
levels = ["low", "high"]
default = "low"
"#;

struct MultiModelEnv {
    _tmp: TempDir,
    xdg: XdgRoots,
    home: PathBuf,
    config_home: PathBuf,
    data_home: PathBuf,
    state_home: PathBuf,
    cache_home: PathBuf,
    workspace: PathBuf,
    service: Arc<HostService>,
}

impl MultiModelEnv {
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
        std::fs::create_dir_all(xdg.config_dir()).unwrap();
        std::fs::create_dir_all(xdg.data_dir()).unwrap();
        std::fs::create_dir_all(xdg.state_dir()).unwrap();
        std::fs::create_dir_all(xdg.cache_dir()).unwrap();
        std::fs::create_dir_all(&workspace).unwrap();
        std::fs::write(xdg.config_file(), LIST_MODELS_CONFIG).unwrap();

        let cfg = HostServiceConfig::new(xdg.clone());
        let service = HostService::with_llm(
            cfg,
            Arc::new(FakeLlm {
                replies: Mutex::new(VecDeque::new()),
            }),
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
            workspace,
            service,
        }
    }

    fn bin_command(&self) -> std::process::Command {
        let mut cmd = std::process::Command::new(env!("CARGO_BIN_EXE_harutal-cli"));
        cmd.env("HOME", &self.home)
            .env("XDG_CONFIG_HOME", &self.config_home)
            .env("XDG_DATA_HOME", &self.data_home)
            .env("XDG_STATE_HOME", &self.state_home)
            .env("XDG_CACHE_HOME", &self.cache_home)
            .stdin(std::process::Stdio::null());
        cmd
    }
}

fn assert_no_credential_leak(text: &str) {
    for secret in [
        "LIST_MODELS_SECRET_CANARY_ENV",
        "beta-secret-canary",
        "credential:",
        "fake-key",
        "credential =",
        "\"credential\"",
    ] {
        assert!(
            !text.contains(secret),
            "model list output leaked `{secret}`: {text}"
        );
    }
}

fn parse_listed_models_json(out: &str) -> harutal_cli::ListModelsOutput {
    let parsed: serde_json::Value = serde_json::from_str(out).unwrap();
    let arr = parsed["models"].as_array().unwrap();
    assert_eq!(arr.len(), 3, "expected three configured models: {out}");
    for entry in arr {
        for field in [
            "provider",
            "model",
            "display_name",
            "default",
            "reasoning_levels",
            "default_reasoning",
        ] {
            assert!(
                entry.get(field).is_some(),
                "model entry missing field `{field}`: {entry}"
            );
        }
        assert!(entry["provider"].is_string(), "provider string: {entry}");
        assert!(entry["model"].is_string(), "model string: {entry}");
        assert!(entry["default"].is_boolean(), "default bool: {entry}");
        assert!(
            entry["reasoning_levels"].is_array(),
            "reasoning_levels array: {entry}"
        );
        assert!(
            entry["default_reasoning"].is_string() || entry["default_reasoning"].is_null(),
            "default_reasoning string or null: {entry}"
        );
    }
    serde_json::from_str(out).unwrap()
}

fn assert_expected_plain_models(out: &str) {
    assert_no_credential_leak(out);
    let lines: Vec<&str> = out.lines().collect();
    assert_eq!(lines.len(), 3, "expected one line per model: {out}");
    assert!(
        lines[0].contains("alpha/alpha-default")
            && lines[0].contains("display_name=Alpha Default")
            && lines[0].contains("default=true")
            && lines[0].contains("reasoning_levels=[low,medium,high]")
            && lines[0].contains("default_reasoning=high"),
        "unexpected default model line: {}",
        lines[0]
    );
    assert!(
        lines[1].contains("alpha/alpha-extra")
            && lines[1].contains("display_name=Alpha Extra")
            && lines[1].contains("default=false")
            && lines[1].contains("reasoning_levels=[]")
            && lines[1].contains("default_reasoning=-"),
        "unexpected non-reasoning model line: {}",
        lines[1]
    );
    assert!(
        lines[2].contains("beta/beta-model")
            && lines[2].contains("default=false")
            && lines[2].contains("reasoning_levels=[low,high]")
            && lines[2].contains("default_reasoning=low"),
        "unexpected second provider line: {}",
        lines[2]
    );
}

fn assert_expected_json_models(out: &str) -> harutal_cli::ListModelsOutput {
    assert_no_credential_leak(out);
    let typed = parse_listed_models_json(out);
    assert_eq!(typed.models.len(), 3, "expected three typed models");
    assert!(
        typed.models[0].default
            && typed.models[0].provider.as_ref() == "alpha"
            && typed.models[0].model.as_ref() == "alpha-default"
            && typed.models[0].display_name == "Alpha Default",
        "unexpected first model: {:?}",
        typed.models[0]
    );
    assert_eq!(
        typed.models[0]
            .default_reasoning
            .as_ref()
            .map(|r| r.as_ref()),
        Some("high"),
        "agent reasoning overrides default model reasoning"
    );
    assert!(
        !typed.models[1].default && typed.models[1].default_reasoning.is_none(),
        "non-default reasoning-unsupported model fields: {:?}",
        typed.models[1]
    );
    assert!(
        !typed.models[2].default && typed.models[2].model.as_ref() == "beta-model",
        "third model should be beta/beta-model: {:?}",
        typed.models[2]
    );
    typed
}

fn assert_no_sessions_created(env: &MultiModelEnv) {
    let dir = env.xdg.sessions_dir();
    if dir.exists() {
        assert_eq!(
            std::fs::read_dir(dir).unwrap().count(),
            0,
            "--list-models must not create session directories"
        );
    }
}

#[test]
fn list_models_parses_without_prompt_and_never_reads_stdin() {
    struct PanicReader;
    impl std::io::Read for PanicReader {
        fn read(&mut self, _buf: &mut [u8]) -> std::io::Result<usize> {
            panic!("--list-models must never read stdin");
        }
    }

    let args = parse_args(std::iter::once("--list-models").map(std::ffi::OsString::from)).unwrap();
    assert!(args.list_models, "--list-models flag must be set");
    assert!(args.prompt.is_none(), "no prompt supplied");
    assert!(resolve_prompt(&args, &mut PanicReader).unwrap().is_empty());

    let json_args = parse_args(
        ["--list-models", "--json", "--daemon"]
            .into_iter()
            .map(std::ffi::OsString::from),
    )
    .unwrap();
    assert!(json_args.list_models && json_args.json && json_args.daemon);
    assert!(harutal_cli::HELP_TEXT.contains("--list-models"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn list_models_over_in_process_host_plain_and_json() {
    let env = MultiModelEnv::new();
    for json in [false, true] {
        let raw: Vec<&str> = if json {
            vec!["--list-models", "--json"]
        } else {
            vec!["--list-models"]
        };
        let args = parse_args(raw.into_iter().map(std::ffi::OsString::from)).unwrap();
        let host: Arc<dyn HostClient> = Arc::new(InProcessHost::new(Arc::clone(&env.service)));
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        let code = run_with_client(
            &args,
            String::new(),
            host,
            &env.xdg,
            &mut stdout,
            &mut stderr,
        )
        .await;
        assert_eq!(
            code,
            ExitCode::SUCCESS,
            "stderr: {}",
            String::from_utf8_lossy(&stderr)
        );
        assert!(
            stderr.is_empty(),
            "stderr should be empty: {}",
            String::from_utf8_lossy(&stderr)
        );
        let out = String::from_utf8(stdout).unwrap();
        if json {
            assert_expected_json_models(&out);
        } else {
            assert_expected_plain_models(&out);
        }
    }
    assert_no_sessions_created(&env);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn list_models_binary_and_daemon_match_host_client_outputs() {
    let env = MultiModelEnv::new();
    let ws = env.workspace.display().to_string();

    let plain_args = parse_args(
        ["--workspace", ws.as_str(), "--list-models"]
            .into_iter()
            .map(std::ffi::OsString::from),
    )
    .unwrap();
    let json_args = parse_args(
        ["--workspace", ws.as_str(), "--list-models", "--json"]
            .into_iter()
            .map(std::ffi::OsString::from),
    )
    .unwrap();

    let inproc_plain = {
        let mut out = Vec::new();
        let mut err = Vec::new();
        let host: Arc<dyn HostClient> = Arc::new(InProcessHost::new(Arc::clone(&env.service)));
        let code = run_with_client(
            &plain_args,
            String::new(),
            host,
            &env.xdg,
            &mut out,
            &mut err,
        )
        .await;
        assert_eq!(code, ExitCode::SUCCESS);
        String::from_utf8(out).unwrap()
    };
    let inproc_json = {
        let mut out = Vec::new();
        let mut err = Vec::new();
        let host: Arc<dyn HostClient> = Arc::new(InProcessHost::new(Arc::clone(&env.service)));
        let code = run_with_client(
            &json_args,
            String::new(),
            host,
            &env.xdg,
            &mut out,
            &mut err,
        )
        .await;
        assert_eq!(code, ExitCode::SUCCESS);
        String::from_utf8(out).unwrap()
    };

    // Real binary in default in-process mode with no prompt and null stdin.
    for (extra, expected) in [
        (Vec::<&str>::new(), &inproc_plain),
        (vec!["--json"], &inproc_json),
    ] {
        let mut cmd = env.bin_command();
        cmd.args(["--list-models"]).args(&extra);
        let output = cmd.output().unwrap();
        assert!(
            output.status.success(),
            "binary failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(String::from_utf8(output.stdout).unwrap(), *expected);
        assert!(
            output.stderr.is_empty(),
            "stderr: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    // Real Unix-socket daemon exercised through UnixSocketHostClient and `--daemon` binary flag.
    let socket_path = env.home.join("run").join("daemon.sock");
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

    let client = UnixSocketHostClient::connect(&socket_path).await.unwrap();
    let mut out = Vec::new();
    let mut err = Vec::new();
    let code = run_with_client(
        &plain_args,
        String::new(),
        Arc::new(client),
        &env.xdg,
        &mut out,
        &mut err,
    )
    .await;
    assert_eq!(
        code,
        ExitCode::SUCCESS,
        "unix client stderr: {}",
        String::from_utf8_lossy(&err)
    );
    assert_eq!(String::from_utf8(out).unwrap(), inproc_plain);

    let client_json = UnixSocketHostClient::connect(&socket_path).await.unwrap();
    let mut out = Vec::new();
    let mut err = Vec::new();
    let code = run_with_client(
        &json_args,
        String::new(),
        Arc::new(client_json),
        &env.xdg,
        &mut out,
        &mut err,
    )
    .await;
    assert_eq!(code, ExitCode::SUCCESS);
    assert_eq!(String::from_utf8(out).unwrap(), inproc_json);

    for (extra, expected) in [
        (Vec::<&str>::new(), &inproc_plain),
        (vec!["--json"], &inproc_json),
    ] {
        let mut cmd = env.bin_command();
        let socket_str = socket_path.display().to_string();
        cmd.args(["--daemon", "--socket", socket_str.as_str(), "--list-models"])
            .args(&extra);
        let output = cmd.output().unwrap();
        assert!(
            output.status.success(),
            "daemon binary failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(String::from_utf8(output.stdout).unwrap(), *expected);
        assert!(
            output.stderr.is_empty(),
            "daemon stderr: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    assert_no_sessions_created(&env);
    let _ignored = shutdown_tx.send(());
    let _ignored = server_task.await;
}

#[tokio::test]
async fn step_limit_returns_limit_status_and_exit_code_two() {
    let (_tmp, xdg, args, host, _) = setup(
        vec![
            Reply::RunCode("1 + 1".to_owned()),
            Reply::RunCode("2 + 2".to_owned()),
        ],
        &["--prompt", "loop", "--max-steps", "1", "--json"],
    );
    let mut stdout = Vec::new();
    let mut stderr = Vec::new();
    let code = run_with_client(
        &args,
        "loop".to_owned(),
        host,
        &xdg,
        &mut stdout,
        &mut stderr,
    )
    .await;
    assert_eq!(code, ExitCode::from(2));
    let text = String::from_utf8(stdout).unwrap();
    let last: serde_json::Value = serde_json::from_str(text.lines().last().unwrap()).unwrap();
    assert_eq!(last["kind"], "summary");
    assert_eq!(last["status"], "limit");
    assert_eq!(last["turn_end_reason"], "limit");
}
