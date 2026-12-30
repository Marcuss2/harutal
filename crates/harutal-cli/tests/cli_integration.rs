//! Deterministic integration tests for `harutal-cli` over `InProcessHost`.

#![expect(
    clippy::unwrap_used,
    reason = "integration test helpers panic on setup/assertion failure"
)]

use std::collections::VecDeque;
use std::future::Future;
use std::pin::Pin;
use std::process::ExitCode;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context as TaskContext, Poll, Waker};

use harutal_cli::{parse_args, run_with_client};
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
use harutal_host::{HostService, HostServiceConfig, InProcessHost};
use harutal_host_proto::HostClient;
use tempfile::TempDir;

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
