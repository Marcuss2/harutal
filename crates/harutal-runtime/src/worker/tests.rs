//! Unit tests for `worker`.

use harutal_core::content::ProgramValue;
use harutal_core::ids::Sha256Digest;
use harutal_core::tools::{
    FsReadArgs, FsReadOutput, HostToolCall, ParamSpec, RunLimits, ToolAnnotations, ToolDescriptor,
    ValueType,
};
use tokio::sync::Notify;

use super::*;

fn worker_binary() -> PathBuf {
    if let Ok(path) = std::env::var("HARUTAL_MONTY_WORKER_BIN") {
        return PathBuf::from(path);
    }
    if let Ok(path) = std::env::var("CARGO_BIN_EXE_harutal-monty-worker") {
        return PathBuf::from(path);
    }
    let executable = std::env::current_exe().unwrap();
    let mut directory = executable.parent();
    while let Some(path) = directory {
        let is_profile_dir = matches!(
            path.file_name().and_then(|name| name.to_str()),
            Some("debug" | "release")
        );
        if is_profile_dir {
            let candidate = path.join("harutal-monty-worker");
            if candidate.is_file() {
                return candidate;
            }
        }
        directory = path.parent();
    }
    panic!("worker binary not built near {}", executable.display());
}

fn session(number: u128) -> SessionId {
    let text = format!("0190a5c0-0000-7000-8000-{number:012x}");
    serde_json::from_value(serde_json::Value::String(text)).unwrap()
}

fn fs_read_descriptor() -> ToolDescriptor {
    ToolDescriptor {
        name: harutal_core::ids::ToolName::try_new("fs.read".to_owned()).unwrap(),
        display_name: "Read file".to_owned(),
        description: "Read a file".to_owned(),
        params: vec![
            ParamSpec {
                name: "path".to_owned(),
                ty: ValueType::Str,
                required: true,
                description: "Path".to_owned(),
            },
            ParamSpec {
                name: "offset".to_owned(),
                ty: ValueType::Int,
                required: false,
                description: "Offset".to_owned(),
            },
            ParamSpec {
                name: "limit".to_owned(),
                ty: ValueType::Int,
                required: false,
                description: "Limit".to_owned(),
            },
        ],
        returns: ValueType::Any,
        annotations: ToolAnnotations::default(),
        version: "1".to_owned(),
    }
}

fn test_tools() -> Vec<ToolDescriptor> {
    vec![fs_read_descriptor()]
}

fn spec(session_id: SessionId, program: &str, timeout_ms: u64, limits: RunLimits) -> RunSpec {
    RunSpec {
        program: program.to_owned(),
        cwd: PathBuf::from("/workspace"),
        timeout: Duration::from_millis(timeout_ms),
        limits,
        state_owner: session_id,
        memory: Default::default(),
    }
}

#[derive(Default)]
struct ResetRecorder {
    events: Mutex<Vec<(SessionId, ResetReason)>>,
}

impl ResetRecorder {
    fn events(&self) -> Vec<(SessionId, ResetReason)> {
        self.events
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }
}

impl ResetSink for ResetRecorder {
    fn worker_reset(&self, session_id: SessionId, reason: ResetReason) {
        self.events
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .push((session_id, reason));
    }
}

struct TestHost {
    calls: Arc<Mutex<Vec<HostToolCall>>>,
    started: Arc<Notify>,
    delay: Duration,
    fail_path: Option<String>,
    runtime: Option<Arc<MontyRuntime>>,
    session: SessionId,
    pause_clock: bool,
}

impl TestHost {
    fn new(session_id: SessionId) -> Self {
        Self {
            calls: Arc::new(Mutex::new(Vec::new())),
            started: Arc::new(Notify::new()),
            delay: Duration::ZERO,
            fail_path: None,
            runtime: None,
            session: session_id,
            pause_clock: false,
        }
    }

    fn with_delay(mut self, delay: Duration) -> Self {
        self.delay = delay;
        self
    }

    fn with_failure(mut self, path: &str) -> Self {
        self.fail_path = Some(path.to_owned());
        self
    }

    fn with_clock_pause(mut self, runtime: Arc<MontyRuntime>, session_id: SessionId) -> Self {
        self.runtime = Some(runtime);
        self.session = session_id;
        self.pause_clock = true;
        self
    }

    fn calls(&self) -> Vec<HostToolCall> {
        self.calls
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }
}

impl BindingHost for TestHost {
    fn invoke(
        &self,
        _call_id: CallId,
        call: HostToolCall,
        cancel: CancelToken,
    ) -> Pin<Box<dyn Future<Output = Result<HostToolOutput, ToolError>> + Send + '_>> {
        let calls = Arc::clone(&self.calls);
        let started = Arc::clone(&self.started);
        let delay = self.delay;
        let fail_path = self.fail_path.clone();
        let runtime = self.runtime.clone();
        let session_id = self.session;
        let pause_clock = self.pause_clock;
        Box::pin(async move {
            calls
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .push(call.clone());
            started.notify_one();
            let _pause_guard = if pause_clock {
                runtime
                    .as_ref()
                    .and_then(|runtime| runtime.pause_program_clock(session_id))
            } else {
                None
            };
            if !delay.is_zero() {
                tokio::select! {
                    () = tokio::time::sleep(delay) => {}
                    () = cancel.cancelled() => return Err(ToolError::Cancelled),
                }
            }
            match call {
                HostToolCall::FsRead(FsReadArgs { path, .. }) => {
                    if fail_path.as_deref() == Some(path.as_str()) {
                        return Err(ToolError::Validation {
                            message: format!("failed to read {path}"),
                        });
                    }
                    let content = format!("content:{path}");
                    Ok(HostToolOutput::FsRead(FsReadOutput {
                        content: content.clone(),
                        start_line: 1,
                        end_line: 1,
                        total_lines: 1,
                        truncated: false,
                        sha256: Sha256Digest::from_bytes(content.as_bytes()),
                    }))
                }
                _ => Err(ToolError::Validation {
                    message: "unsupported test call".to_owned(),
                }),
            }
        })
    }
}

async fn wait_process_gone(pid: u32) -> bool {
    let path = format!("/proc/{pid}");
    for _ in 0..100 {
        if !std::path::Path::new(&path).exists() {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    false
}

async fn wait_pid(runtime: &MontyRuntime, session_id: SessionId) -> u32 {
    for _ in 0..200 {
        if let Some(pid) = runtime.worker_pid(session_id) {
            return pid;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("worker pid never became visible");
}

async fn new_runtime(
    tools: Vec<ToolDescriptor>,
    reset_sink: Option<Arc<ResetRecorder>>,
) -> Arc<MontyRuntime> {
    let mut config = MontyRuntimeConfig::new(worker_binary())
        .with_tools(tools)
        .with_max_workers(8)
        .with_stop_grace(Duration::from_millis(500));
    if let Some(sink) = reset_sink {
        config = config.with_reset_sink(sink);
    }
    Arc::new(MontyRuntime::new(config).await.unwrap())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn persistent_state_and_tool_binding_protocol() {
    let runtime = new_runtime(test_tools(), None).await;
    let session_id = session(1);
    let host = TestHost::new(session_id);

    let first = runtime
        .run(
            spec(
                session_id,
                "x = 41\nprint('hello')\nx",
                5_000,
                RunLimits::default(),
            ),
            &host,
            CancelToken::new(),
        )
        .await;
    let RunOutcome::Success { value, logs } = first else {
        panic!("first program failed: {first:?}");
    };
    assert_eq!(value, Some(ProgramValue::Int(41)));
    assert_eq!(logs, "hello\n");
    let pid = runtime.worker_pid(session_id).unwrap();

    let second = runtime
        .run(
            spec(session_id, "x + 1", 5_000, RunLimits::default()),
            &host,
            CancelToken::new(),
        )
        .await;
    assert_eq!(
        second,
        RunOutcome::Success {
            value: Some(ProgramValue::Int(42)),
            logs: String::new(),
        }
    );
    assert_eq!(runtime.worker_pid(session_id), Some(pid));

    let third = runtime
        .run(
            spec(
                session_id,
                "import asyncio\nr = await tools.fs.read(path='a.txt')\nr['content']",
                5_000,
                RunLimits::default(),
            ),
            &host,
            CancelToken::new(),
        )
        .await;
    assert_eq!(
        third,
        RunOutcome::Success {
            value: Some(ProgramValue::Str("content:a.txt".to_owned())),
            logs: String::new(),
        }
    );
    assert_eq!(
        host.calls(),
        vec![HostToolCall::FsRead(FsReadArgs {
            end_line: None,
            path: "a.txt".to_owned(),
            offset: None,
            limit: None,
        })]
    );
    assert_eq!(runtime.worker_pid(session_id), Some(pid));
    runtime.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn parse_tool_error_returns_the_wire_record_for_a_caught_host_error() {
    let runtime = new_runtime(test_tools(), None).await;
    let session_id = session(6);
    let host = TestHost::new(session_id).with_failure("bad");
    let program = "record = None\ntry:\n    await tools.fs.read(path='bad')\nexcept Exception as err:\n    record = tools.parse_tool_error(str(err))\nplain = tools.parse_tool_error('not an envelope')\n[record['code'], record['message'], str(plain)]";
    let outcome = runtime
        .run(
            spec(session_id, program, 5_000, RunLimits::default()),
            &host,
            CancelToken::new(),
        )
        .await;
    match outcome {
        RunOutcome::Success {
            value: Some(ProgramValue::List(items)),
            ..
        } => {
            assert_eq!(
                items[0],
                ProgramValue::Str("VALIDATION".to_owned()),
                "{items:?}"
            );
            let ProgramValue::Str(message) = &items[1] else {
                panic!("expected message string: {items:?}");
            };
            assert!(message.contains("failed to read bad"), "{message}");
            assert_eq!(
                items[2],
                ProgramValue::Str("None".to_owned()),
                "a non-envelope message parses to None: {items:?}"
            );
        }
        other => panic!("unexpected outcome: {other:?}"),
    }
    runtime.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn dunder_import_raises_module_not_found_without_reaching_the_host() {
    let runtime = new_runtime(test_tools(), None).await;
    let session_id = session(7);
    let host = TestHost::new(session_id);
    let program = "caught = ''\ntry:\n    __import__('enum')\nexcept ModuleNotFoundError as err:\n    caught = str(err)\ncaught";
    let outcome = runtime
        .run(
            spec(session_id, program, 5_000, RunLimits::default()),
            &host,
            CancelToken::new(),
        )
        .await;
    match outcome {
        RunOutcome::Success {
            value: Some(ProgramValue::Str(text)),
            ..
        } => {
            assert!(text.contains("No module named 'enum'"), "{text}");
        }
        other => panic!("unexpected outcome: {other:?}"),
    }
    assert!(
        host.calls().is_empty(),
        "__import__ must not reach the host tool dispatcher"
    );
    runtime.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unknown_builtin_dir_raises_sync_name_error_without_reaching_the_host() {
    let runtime = new_runtime(test_tools(), None).await;
    let session_id = session(71);
    let host = TestHost::new(session_id);
    let program = "caught = ''\ntry:\n    dir(memory)\nexcept NameError as err:\n    caught = str(err)\ncaught";
    let outcome = runtime
        .run(
            spec(session_id, program, 5_000, RunLimits::default()),
            &host,
            CancelToken::new(),
        )
        .await;
    match outcome {
        RunOutcome::Success {
            value: Some(ProgramValue::Str(text)),
            ..
        } => {
            assert!(text.contains("name 'dir' is not defined"), "{text}");
            assert!(text.contains("does not provide builtin `dir()`"), "{text}");
        }
        other => panic!("unexpected outcome: {other:?}"),
    }
    assert!(
        host.calls().is_empty(),
        "dir() must not reach the host tool dispatcher"
    );
    runtime.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn import_missing_stdlib_module_appends_allowlist_hint() {
    let runtime = new_runtime(test_tools(), None).await;
    let session_id = session(72);
    let host = TestHost::new(session_id);
    let outcome = runtime
        .run(
            spec(session_id, "import types", 5_000, RunLimits::default()),
            &host,
            CancelToken::new(),
        )
        .await;
    match outcome {
        RunOutcome::Failure {
            kind: RunFailureKind::Exception,
            message,
            ..
        } => {
            assert!(message.contains("No module named 'types'"), "{message}");
            assert!(
                message.contains("Available Monty stdlib imports:"),
                "{message}"
            );
            assert!(message.contains("collections"), "{message}");
        }
        other => panic!("unexpected outcome: {other:?}"),
    }
    runtime.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn gather_serializes_calls_in_initiation_order_and_propagates_tool_errors() {
    let runtime = new_runtime(test_tools(), None).await;
    let session_id = session(2);
    let host = TestHost::new(session_id)
        .with_delay(Duration::from_millis(10))
        .with_failure("bad");

    let program = "import asyncio\nresults = await asyncio.gather(\n    tools.fs.read(path='a'),\n    tools.fs.read(path='b'),\n    tools.fs.read(path='c'),\n)\n[results[0]['content'], results[1]['content'], results[2]['content']]";
    let outcome = runtime
        .run(
            spec(session_id, program, 5_000, RunLimits::default()),
            &host,
            CancelToken::new(),
        )
        .await;
    assert_eq!(
        outcome,
        RunOutcome::Success {
            value: Some(ProgramValue::List(vec![
                ProgramValue::Str("content:a".to_owned()),
                ProgramValue::Str("content:b".to_owned()),
                ProgramValue::Str("content:c".to_owned()),
            ])),
            logs: String::new(),
        }
    );
    let paths: Vec<String> = host
        .calls()
        .into_iter()
        .map(|call| match call {
            HostToolCall::FsRead(args) => args.path,
            _ => panic!("unexpected call"),
        })
        .collect();
    assert_eq!(paths, vec!["a", "b", "c"]);

    let program = "import asyncio\ncaught = ''\ntry:\n    await asyncio.gather(tools.fs.read(path='ok'), tools.fs.read(path='bad'))\nexcept Exception as err:\n    caught = str(err)\ncaught";
    let outcome = runtime
        .run(
            spec(session_id, program, 5_000, RunLimits::default()),
            &host,
            CancelToken::new(),
        )
        .await;
    let RunOutcome::Success { value, .. } = outcome else {
        panic!("caught gather error failed: {outcome:?}");
    };
    let Some(ProgramValue::Str(message)) = value else {
        panic!("expected caught error string");
    };
    assert!(message.starts_with("TOOL_ERROR "));
    assert!(message.contains("\"code\":\"VALIDATION\""));
    assert!(message.contains("failed to read bad"));
    let paths: Vec<String> = host
        .calls()
        .into_iter()
        .map(|call| match call {
            HostToolCall::FsRead(args) => args.path,
            _ => panic!("unexpected call"),
        })
        .collect();
    assert_eq!(paths, vec!["a", "b", "c", "ok", "bad"]);

    let program = "import asyncio\nasync def read(p):\n    r = await tools.fs.read(path=p)\n    return r['content']\nt1 = asyncio.create_task(read('t1'))\nt2 = asyncio.create_task(read('t2'))\nr1 = await t1\nr2 = await t2\n[r1, r2]";
    let outcome = runtime
        .run(
            spec(session_id, program, 5_000, RunLimits::default()),
            &host,
            CancelToken::new(),
        )
        .await;
    assert_eq!(
        outcome,
        RunOutcome::Success {
            value: Some(ProgramValue::List(vec![
                ProgramValue::Str("content:t1".to_owned()),
                ProgramValue::Str("content:t2".to_owned()),
            ])),
            logs: String::new(),
        }
    );
    runtime.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn tool_validation_errors_are_catchable_and_counted() {
    let runtime = new_runtime(test_tools(), None).await;
    let session_id = session(3);
    let host = TestHost::new(session_id);
    let program = "caught = ''\ntry:\n    await tools.fs.read('positional')\nexcept Exception as err:\n    caught = str(err)\ncaught";
    let outcome = runtime
        .run(
            spec(session_id, program, 5_000, RunLimits::default()),
            &host,
            CancelToken::new(),
        )
        .await;
    let RunOutcome::Success { value, .. } = outcome else {
        panic!("positional validation failed: {outcome:?}");
    };
    let Some(ProgramValue::Str(message)) = value else {
        panic!("expected validation error string");
    };
    assert!(message.starts_with("TOOL_ERROR "));
    assert!(message.contains("\"code\":\"VALIDATION\""));
    assert!(host.calls().is_empty());
    runtime.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn approval_clock_pause_extends_timeout() {
    let runtime = new_runtime(test_tools(), None).await;
    let session_id = session(4);
    let host = TestHost::new(session_id)
        .with_delay(Duration::from_millis(900))
        .with_clock_pause(Arc::clone(&runtime), session_id);
    let started = std::time::Instant::now();
    let outcome = runtime
        .run(
            spec(
                session_id,
                "await tools.fs.read(path='slow')",
                500,
                RunLimits::default(),
            ),
            &host,
            CancelToken::new(),
        )
        .await;
    assert!(
        matches!(outcome, RunOutcome::Success { .. }),
        "approval wait should pause the timeout: {outcome:?}"
    );
    assert!(started.elapsed() >= Duration::from_millis(800));

    let other_session = session(5);
    let slow_host = TestHost::new(other_session).with_delay(Duration::from_millis(900));
    let outcome = runtime
        .run(
            spec(
                other_session,
                "await tools.fs.read(path='slow')",
                200,
                RunLimits::default(),
            ),
            &slow_host,
            CancelToken::new(),
        )
        .await;
    assert!(
        matches!(
            outcome,
            RunOutcome::Failure {
                kind: RunFailureKind::Timeout,
                ..
            }
        ),
        "unpaused wait should time out: {outcome:?}"
    );
    runtime.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn tool_call_limit_rejects_new_calls_and_resets_once() {
    let recorder = Arc::new(ResetRecorder::default());
    let runtime = new_runtime(test_tools(), Some(Arc::clone(&recorder))).await;
    let session_id = session(6);
    let host = TestHost::new(session_id);
    let limits = RunLimits {
        max_tool_calls: 2,
        ..RunLimits::default()
    };
    let program = "caught = False\nfor i in range(3):\n    try:\n        await tools.fs.read(path='a')\n    except Exception:\n        caught = True\ncaught";
    let outcome = runtime
        .run(
            spec(session_id, program, 5_000, limits),
            &host,
            CancelToken::new(),
        )
        .await;
    let RunOutcome::Failure { kind, message, .. } = outcome else {
        panic!("tool call limit should fail: {outcome:?}");
    };
    assert_eq!(kind, RunFailureKind::Exception);
    assert!(
        message.starts_with("TOOL_CALL_LIMIT"),
        "message was {message}"
    );
    assert_eq!(host.calls().len(), 2);
    assert_eq!(
        recorder.events(),
        vec![(session_id, ResetReason::ToolCallLimit)]
    );

    runtime.reset(session_id, ResetReason::ToolCallLimit);
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(
        recorder.events(),
        vec![(session_id, ResetReason::ToolCallLimit)]
    );

    let fresh = runtime
        .run(
            spec(session_id, "1 + 1", 5_000, RunLimits::default()),
            &host,
            CancelToken::new(),
        )
        .await;
    assert_eq!(
        fresh,
        RunOutcome::Success {
            value: Some(ProgramValue::Int(2)),
            logs: String::new(),
        }
    );
    assert_eq!(recorder.events().len(), 1);
    let pid = runtime.worker_pid(session_id).unwrap();

    runtime.reset(session_id, ResetReason::Stop);
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(
        recorder.events(),
        vec![
            (session_id, ResetReason::ToolCallLimit),
            (session_id, ResetReason::Stop)
        ]
    );
    assert!(
        wait_process_gone(pid).await,
        "worker pid {pid} survived reset"
    );
    runtime.reset(session_id, ResetReason::Stop);
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(recorder.events().len(), 2);
    runtime.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn timeout_kills_worker_and_no_process_survives() {
    let recorder = Arc::new(ResetRecorder::default());
    let runtime = new_runtime(Vec::new(), Some(Arc::clone(&recorder))).await;
    let session_id = session(7);
    let host = TestHost::new(session_id);
    let runtime_clone = Arc::clone(&runtime);
    let handle = tokio::spawn(async move {
        runtime_clone
            .run(
                spec(
                    session_id,
                    "while True:\n    pass",
                    150,
                    RunLimits::default(),
                ),
                &host,
                CancelToken::new(),
            )
            .await
    });
    let pid = wait_pid(&runtime, session_id).await;
    let outcome = handle.await.unwrap();
    assert!(
        matches!(
            outcome,
            RunOutcome::Failure {
                kind: RunFailureKind::Timeout,
                ..
            }
        ),
        "expected timeout, got {outcome:?}"
    );
    assert!(
        wait_process_gone(pid).await,
        "worker pid {pid} survived timeout"
    );
    assert_eq!(recorder.events(), vec![(session_id, ResetReason::Timeout)]);
    runtime.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stop_cancels_pending_call_and_kills_worker() {
    let recorder = Arc::new(ResetRecorder::default());
    let runtime = new_runtime(test_tools(), Some(Arc::clone(&recorder))).await;
    let session_id = session(8);
    let host = TestHost::new(session_id).with_delay(Duration::from_secs(5));
    let started = Arc::clone(&host.started);
    let cancel = CancelToken::new();
    let cancel_clone = cancel.clone();
    let runtime_clone = Arc::clone(&runtime);
    let handle = tokio::spawn(async move {
        runtime_clone
            .run(
                spec(
                    session_id,
                    "await tools.fs.read(path='slow')",
                    10_000,
                    RunLimits::default(),
                ),
                &host,
                cancel_clone,
            )
            .await
    });
    tokio::time::timeout(Duration::from_secs(2), started.notified())
        .await
        .expect("host call never started");
    let pid = runtime.worker_pid(session_id).unwrap();
    cancel.cancel();
    let outcome = tokio::time::timeout(Duration::from_secs(2), handle)
        .await
        .expect("stop did not complete")
        .unwrap();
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
    assert!(
        wait_process_gone(pid).await,
        "worker pid {pid} survived stop"
    );
    assert_eq!(recorder.events(), vec![(session_id, ResetReason::Stop)]);
    runtime.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn close_cancels_active_run_and_discards_worker() {
    let recorder = Arc::new(ResetRecorder::default());
    let runtime = new_runtime(test_tools(), Some(Arc::clone(&recorder))).await;
    let session_id = session(21);
    let host = TestHost::new(session_id).with_delay(Duration::from_secs(5));
    let started = Arc::clone(&host.started);
    let runtime_clone = Arc::clone(&runtime);
    let handle = tokio::spawn(async move {
        runtime_clone
            .run(
                spec(
                    session_id,
                    "await tools.fs.read(path='slow')",
                    10_000,
                    RunLimits::default(),
                ),
                &host,
                CancelToken::new(),
            )
            .await
    });
    tokio::time::timeout(Duration::from_secs(2), started.notified())
        .await
        .expect("host call never started");
    let pid = runtime.worker_pid(session_id).unwrap();
    tokio::time::timeout(Duration::from_secs(3), runtime.close())
        .await
        .expect("close must cancel the active run promptly");
    let outcome = tokio::time::timeout(Duration::from_secs(2), handle)
        .await
        .expect("active run did not settle after close")
        .unwrap();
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
    assert!(
        wait_process_gone(pid).await,
        "worker pid {pid} survived close"
    );
    assert_eq!(runtime.worker_pid(session_id), None);
    assert!(!runtime.has_prior_program_state(session_id));
    assert_eq!(recorder.events(), vec![(session_id, ResetReason::Stop)]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn close_discards_idle_worker_without_reset_event() {
    let recorder = Arc::new(ResetRecorder::default());
    let runtime = new_runtime(Vec::new(), Some(Arc::clone(&recorder))).await;
    let session_id = session(22);
    let host = TestHost::new(session_id);
    let outcome = runtime
        .run(
            spec(session_id, "1 + 1", 5_000, RunLimits::default()),
            &host,
            CancelToken::new(),
        )
        .await;
    assert!(
        matches!(outcome, RunOutcome::Success { .. }),
        "expected success, got {outcome:?}"
    );
    let pid = runtime.worker_pid(session_id).unwrap();
    assert!(runtime.has_prior_program_state(session_id));
    runtime.close().await;
    assert!(
        wait_process_gone(pid).await,
        "worker pid {pid} survived close"
    );
    assert_eq!(runtime.worker_pid(session_id), None);
    assert!(!runtime.has_prior_program_state(session_id));
    assert!(
        recorder.events().is_empty(),
        "close must not emit runtime/reset events"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn output_limit_stops_runaway_logging() {
    let recorder = Arc::new(ResetRecorder::default());
    let runtime = new_runtime(Vec::new(), Some(Arc::clone(&recorder))).await;
    let session_id = session(9);
    let host = TestHost::new(session_id);
    let limits = RunLimits {
        max_output_bytes: 128,
        ..RunLimits::default()
    };
    let program = "for i in range(10000):\n    print('x' * 20)";
    let outcome = runtime
        .run(
            spec(session_id, program, 5_000, limits),
            &host,
            CancelToken::new(),
        )
        .await;
    let RunOutcome::Failure { kind, logs, .. } = outcome else {
        panic!("output limit should fail: {outcome:?}");
    };
    assert_eq!(kind, RunFailureKind::OutputLimit);
    assert!(logs.len() <= 128);
    assert_eq!(
        recorder.events(),
        vec![(session_id, ResetReason::OutputLimit)]
    );
    runtime.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn worker_crash_reports_worker_exit_and_resets() {
    let recorder = Arc::new(ResetRecorder::default());
    let runtime = new_runtime(Vec::new(), Some(Arc::clone(&recorder))).await;
    let session_id = session(10);
    let host = TestHost::new(session_id);
    let runtime_clone = Arc::clone(&runtime);
    let handle = tokio::spawn(async move {
        runtime_clone
            .run(
                spec(
                    session_id,
                    "while True:\n    pass",
                    5_000,
                    RunLimits::default(),
                ),
                &host,
                CancelToken::new(),
            )
            .await
    });
    let pid = wait_pid(&runtime, session_id).await;
    let kill_result = nix::sys::signal::kill(
        nix::unistd::Pid::from_raw(i32::try_from(pid).unwrap()),
        nix::sys::signal::Signal::SIGKILL,
    );
    assert!(kill_result.is_ok());
    let outcome = tokio::time::timeout(Duration::from_secs(3), handle)
        .await
        .expect("crash did not surface")
        .unwrap();
    assert!(
        matches!(
            outcome,
            RunOutcome::Failure {
                kind: RunFailureKind::WorkerExit,
                ..
            }
        ),
        "expected worker exit, got {outcome:?}"
    );
    assert!(
        wait_process_gone(pid).await,
        "worker pid {pid} survived crash"
    );
    assert_eq!(
        recorder.events(),
        vec![(session_id, ResetReason::WorkerExit)]
    );
    runtime.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn invalid_output_keeps_worker_and_does_not_reset() {
    let recorder = Arc::new(ResetRecorder::default());
    let runtime = new_runtime(Vec::new(), Some(Arc::clone(&recorder))).await;
    let session_id = session(11);
    let host = TestHost::new(session_id);
    let outcome = runtime
        .run(
            spec(session_id, "b'bytes'", 5_000, RunLimits::default()),
            &host,
            CancelToken::new(),
        )
        .await;
    assert!(
        matches!(
            outcome,
            RunOutcome::Failure {
                kind: RunFailureKind::InvalidOutput,
                ..
            }
        ),
        "expected invalid output, got {outcome:?}"
    );
    let pid = runtime.worker_pid(session_id).unwrap();
    assert!(recorder.events().is_empty());
    let next = runtime
        .run(
            spec(session_id, "1 + 2", 5_000, RunLimits::default()),
            &host,
            CancelToken::new(),
        )
        .await;
    assert_eq!(
        next,
        RunOutcome::Success {
            value: Some(ProgramValue::Int(3)),
            logs: String::new(),
        }
    );
    assert_eq!(runtime.worker_pid(session_id), Some(pid));
    runtime.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn memory_limit_is_enforced() {
    let recorder = Arc::new(ResetRecorder::default());
    let runtime = new_runtime(Vec::new(), Some(Arc::clone(&recorder))).await;
    let session_id = session(12);
    let host = TestHost::new(session_id);
    let limits = RunLimits {
        max_memory_mb: 16,
        ..RunLimits::default()
    };
    let program = "x = 'a' * (64 * 1024 * 1024)\nlen(x)";
    let outcome = runtime
        .run(
            spec(session_id, program, 5_000, limits),
            &host,
            CancelToken::new(),
        )
        .await;
    let RunOutcome::Failure { kind, message, .. } = outcome else {
        panic!("memory limit should fail: {outcome:?}");
    };
    assert_eq!(kind, RunFailureKind::Exception);
    assert!(
        message.to_lowercase().contains("memory"),
        "unexpected memory failure message: {message}"
    );
    assert_eq!(
        recorder.events(),
        vec![(session_id, ResetReason::WorkerExit)]
    );
    runtime.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn idle_eviction_and_tool_set_change_reset_exactly_once() {
    let recorder = Arc::new(ResetRecorder::default());
    let runtime = new_runtime(test_tools(), Some(Arc::clone(&recorder))).await;
    let session_id = session(13);
    let host = TestHost::new(session_id);

    let outcome = runtime
        .run(
            spec(session_id, "x = 1", 5_000, RunLimits::default()),
            &host,
            CancelToken::new(),
        )
        .await;
    assert!(matches!(outcome, RunOutcome::Success { .. }));
    let pid = runtime.worker_pid(session_id).unwrap();
    runtime.reset(session_id, ResetReason::IdleEviction);
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(
        recorder.events(),
        vec![(session_id, ResetReason::IdleEviction)]
    );
    assert!(
        wait_process_gone(pid).await,
        "worker pid {pid} survived eviction"
    );
    runtime.reset(session_id, ResetReason::IdleEviction);
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(recorder.events().len(), 1);

    let outcome = runtime
        .run(
            spec(session_id, "x = 2", 5_000, RunLimits::default()),
            &host,
            CancelToken::new(),
        )
        .await;
    assert!(matches!(outcome, RunOutcome::Success { .. }));
    let pid = runtime.worker_pid(session_id).unwrap();
    runtime.set_tools(test_tools());
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(recorder.events().len(), 1);
    assert_eq!(runtime.worker_pid(session_id), Some(pid));

    let mut changed = test_tools();
    changed.push(ToolDescriptor {
        name: harutal_core::ids::ToolName::try_new("fs.list".to_owned()).unwrap(),
        display_name: "List directory".to_owned(),
        description: "List a directory".to_owned(),
        params: Vec::new(),
        returns: ValueType::Any,
        annotations: ToolAnnotations::default(),
        version: "1".to_owned(),
    });
    runtime.set_tools(changed.clone());
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(
        recorder.events(),
        vec![
            (session_id, ResetReason::IdleEviction),
            (session_id, ResetReason::ToolSetChange)
        ]
    );
    assert!(
        wait_process_gone(pid).await,
        "worker pid {pid} survived tool change"
    );
    runtime.set_tools(changed);
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(recorder.events().len(), 2);
    runtime.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn evict_session_requires_idle_and_discards_worker_once() {
    let recorder = Arc::new(ResetRecorder::default());
    let runtime = Arc::new(new_runtime(test_tools(), Some(Arc::clone(&recorder))).await);
    let session_id = session(15);
    let host = TestHost::new(session_id);

    assert!(
        !runtime.evict_session(session_id),
        "a session without a checked-out worker has nothing to evict"
    );

    let outcome = runtime
        .run(
            spec(session_id, "x = 1", 5_000, RunLimits::default()),
            &host,
            CancelToken::new(),
        )
        .await;
    assert!(matches!(outcome, RunOutcome::Success { .. }));
    let pid = runtime.worker_pid(session_id).unwrap();
    assert!(runtime.evict_session(session_id));
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(
        recorder.events(),
        vec![(session_id, ResetReason::IdleEviction)]
    );
    assert!(
        wait_process_gone(pid).await,
        "worker pid {pid} survived idle eviction"
    );
    assert!(
        !runtime.evict_session(session_id),
        "an already-evicted session must not report a second eviction"
    );
    assert_eq!(recorder.events().len(), 1);

    let run_runtime = Arc::clone(&runtime);
    let run_host = TestHost::new(session_id);
    let run = tokio::spawn(async move {
        run_runtime
            .run(
                spec(
                    session_id,
                    "import asyncio\nawait asyncio.sleep(0.3)\n'ok'",
                    5_000,
                    RunLimits::default(),
                ),
                &run_host,
                CancelToken::new(),
            )
            .await
    });
    let mut active_pid = None;
    for _ in 0..100 {
        active_pid = runtime.worker_pid(session_id);
        if active_pid.is_some() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let active_pid = active_pid.expect("running program checks out a worker");
    assert!(
        !runtime.evict_session(session_id),
        "a running program must block eviction"
    );
    assert_eq!(runtime.worker_pid(session_id), Some(active_pid));
    let outcome = run.await.unwrap();
    assert!(matches!(outcome, RunOutcome::Success { .. }));
    assert_eq!(recorder.events().len(), 1);
    runtime.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn taskgroup_reports_explicit_unsupported_feature_error() {
    let recorder = Arc::new(ResetRecorder::default());
    let runtime = new_runtime(Vec::new(), Some(Arc::clone(&recorder))).await;
    let session_id = session(14);
    let host = TestHost::new(session_id);
    let program = "import asyncio\nasyncio.TaskGroup";
    let outcome = runtime
        .run(
            spec(session_id, program, 5_000, RunLimits::default()),
            &host,
            CancelToken::new(),
        )
        .await;
    let RunOutcome::Failure { kind, message, .. } = outcome else {
        panic!("TaskGroup must fail as unsupported: {outcome:?}");
    };
    assert_eq!(kind, RunFailureKind::Exception);
    assert!(
        message.contains("TaskGroup"),
        "TaskGroup failure must name the missing capability: {message}"
    );
    assert!(
        message.contains("AttributeError")
            || message.contains("no attribute")
            || message.to_lowercase().contains("unsupported"),
        "TaskGroup failure must be explicit: {message}"
    );
    assert!(recorder.events().is_empty());
    let pid = runtime.worker_pid(session_id).unwrap();
    let next = runtime
        .run(
            spec(session_id, "1 + 1", 5_000, RunLimits::default()),
            &host,
            CancelToken::new(),
        )
        .await;
    assert_eq!(
        next,
        RunOutcome::Success {
            value: Some(ProgramValue::Int(2)),
            logs: String::new(),
        }
    );
    assert_eq!(runtime.worker_pid(session_id), Some(pid));
    runtime.close().await;
}

fn memory_entry(key: &str, value: serde_json::Value) -> harutal_core::memory::MemoryEntry {
    harutal_core::memory::MemoryEntry {
        key: harutal_core::memory::MemoryKey::try_new(key.to_owned()).unwrap(),
        value,
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn memory_session_is_injected_synced_in_place_and_captured() {
    let runtime = new_runtime(test_tools(), None).await;
    let session_id = session(71);
    let host = TestHost::new(session_id);
    let mut input = harutal_core::memory::MemoryRunInput {
        entries: vec![
            memory_entry("a", serde_json::json!(1)),
            memory_entry("b", serde_json::json!({"nested": [true]})),
        ],
        max_depth: 8,
        subagent_context: None,
    };
    let mut first = spec(
        session_id,
        "alias = memory.session\nmemory.session['a'] = 3\nmemory.session['c'] = 2\nmemory.session['b']['nested'][0] = False\nlen(memory.session)",
        5_000,
        RunLimits::default(),
    );
    first.memory = input.clone();
    let (outcome, capture) = runtime
        .run_with_memory(first, &host, CancelToken::new())
        .await;
    assert_eq!(
        outcome,
        RunOutcome::Success {
            value: Some(ProgramValue::Int(3)),
            logs: String::new(),
        }
    );
    let Some(harutal_core::memory::MemoryCapture::Entries(entries)) = capture else {
        panic!("expected captured entries, got {capture:?}");
    };
    let keys: Vec<&str> = entries.iter().map(|entry| entry.key.as_str()).collect();
    assert_eq!(keys, vec!["a", "b", "c"]);
    assert_eq!(entries[0].value, serde_json::json!(3));
    assert_eq!(entries[1].value, serde_json::json!({"nested": [false]}));

    input.entries = entries;
    let mut second = spec(
        session_id,
        "alias is memory.session and alias['a'] == 3 and memory.session['c'] == 2",
        5_000,
        RunLimits::default(),
    );
    second.memory = input.clone();
    let (outcome, _) = runtime
        .run_with_memory(second, &host, CancelToken::new())
        .await;
    assert_eq!(
        outcome,
        RunOutcome::Success {
            value: Some(ProgramValue::Bool(true)),
            logs: String::new(),
        }
    );

    // Rebinding the module global is captured as NotADict, and the next sync restores the
    // module binding and authoritative dict.
    let mut rebound = spec(session_id, "memory = 42", 5_000, RunLimits::default());
    rebound.memory = input.clone();
    let (outcome, capture) = runtime
        .run_with_memory(rebound, &host, CancelToken::new())
        .await;
    assert!(matches!(outcome, RunOutcome::Success { .. }));
    assert_eq!(capture, Some(harutal_core::memory::MemoryCapture::NotADict));
    let mut restored = spec(
        session_id,
        "isinstance(memory.session, dict) and memory.session['a'] == 3",
        5_000,
        RunLimits::default(),
    );
    restored.memory = input;
    let (outcome, _) = runtime
        .run_with_memory(restored, &host, CancelToken::new())
        .await;
    assert_eq!(
        outcome,
        RunOutcome::Success {
            value: Some(ProgramValue::Bool(true)),
            logs: String::new(),
        }
    );
    runtime.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn memory_capture_rejects_tuples_cycles_nonfinite_and_non_string_keys() {
    let runtime = new_runtime(test_tools(), None).await;
    let session_id = session(72);
    let host = TestHost::new(session_id);
    for (program, expected) in [
        (
            "memory.session['t'] = (1, 2)",
            harutal_core::memory::MemoryValueError::UnsupportedType,
        ),
        (
            "memory.session['n'] = float('nan')",
            harutal_core::memory::MemoryValueError::NonFiniteNumber,
        ),
        (
            "memory.session['d'] = {1: 'x'}",
            harutal_core::memory::MemoryValueError::NonStringKey,
        ),
    ] {
        let mut run = spec(session_id, program, 5_000, RunLimits::default());
        run.memory = harutal_core::memory::MemoryRunInput::default();
        let (outcome, capture) = runtime
            .run_with_memory(run, &host, CancelToken::new())
            .await;
        assert!(matches!(outcome, RunOutcome::Success { .. }), "{outcome:?}");
        assert!(
            matches!(
                capture,
                Some(harutal_core::memory::MemoryCapture::InvalidValue { error, .. })
                    if error == expected
            ),
            "program {program}: {capture:?}"
        );
    }
    let mut cyclic = spec(
        session_id,
        "d = []\nd.append(d)\nmemory.session['cycle'] = d",
        5_000,
        RunLimits::default(),
    );
    cyclic.memory = harutal_core::memory::MemoryRunInput::default();
    let (outcome, capture) = runtime
        .run_with_memory(cyclic, &host, CancelToken::new())
        .await;
    assert!(matches!(outcome, RunOutcome::Success { .. }));
    assert!(
        matches!(
            capture,
            Some(harutal_core::memory::MemoryCapture::InvalidValue {
                error: harutal_core::memory::MemoryValueError::Cycle,
                ..
            })
        ),
        "{capture:?}"
    );
    runtime.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn large_triple_quoted_rust_banner_parses_in_monty() {
    let runtime = new_runtime(test_tools(), None).await;
    let session_id = session(72);
    let host = TestHost::new(session_id);
    let banner = "-".repeat(75);
    let padding = "fn helper() { let _ = 1; }\n".repeat(170);
    let program = format!(
        "part = '''\n// {banner}\n// Seeded differential oracle\n// {banner}\nlet a = b\"\\x00\";\nlet b = b'X';\n{padding}'''\nlen(part) > 4096"
    );
    let outcome = runtime
        .run(
            spec(session_id, &program, 5_000, RunLimits::default()),
            &host,
            CancelToken::new(),
        )
        .await;
    assert_eq!(
        outcome,
        RunOutcome::Success {
            value: Some(ProgramValue::Bool(true)),
            logs: String::new(),
        },
        "triple-quoted Rust banner >4 KiB must not trip debug MAX_NESTING_DEPTH"
    );
    runtime.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn subagent_context_binds_none_preserves_live_mutations_and_rehydrates_on_eviction() {
    let runtime = new_runtime(test_tools(), None).await;
    let ok_true = || RunOutcome::Success {
        value: Some(ProgramValue::Bool(true)),
        logs: String::new(),
    };
    let mut input = harutal_core::memory::MemoryRunInput {
        entries: Vec::new(),
        max_depth: 8,
        subagent_context: None,
    };

    // Without context, `context` is always defined as None rather than raising NameError.
    let without_session = session(81);
    let without_host = TestHost::new(without_session);
    let mut s1 = spec(
        without_session,
        "context is None",
        5_000,
        RunLimits::default(),
    );
    s1.memory = input.clone();
    let (outcome, _) = runtime
        .run_with_memory(s1, &without_host, CancelToken::new())
        .await;
    assert_eq!(outcome, ok_true());

    // Even in a contextless session, a user-assigned `context` survives later programs.
    let mut s2 = spec(
        without_session,
        "context = [1, 2]; True",
        5_000,
        RunLimits::default(),
    );
    s2.memory = input.clone();
    let (outcome, _) = runtime
        .run_with_memory(s2, &without_host, CancelToken::new())
        .await;
    assert_eq!(outcome, ok_true());
    let mut s3 = spec(
        without_session,
        "context == [1, 2]",
        5_000,
        RunLimits::default(),
    );
    s3.memory = input.clone();
    let (outcome, _) = runtime
        .run_with_memory(s3, &without_host, CancelToken::new())
        .await;
    assert_eq!(outcome, ok_true());

    // With context supplied on every RunSpec (as turn_loop does), later programs in the
    // same live worker must NOT clobber context mutations back to the initial payload.
    let session_id = session(82);
    let host = TestHost::new(session_id);
    input.subagent_context = Some(serde_json::json!({"n": 1}));
    let mut m1 = spec(
        session_id,
        "context[\"n\"] = 7; context[\"extra\"] = [2, 3]; context[\"n\"]",
        5_000,
        RunLimits::default(),
    );
    m1.memory = input.clone();
    let (outcome, _) = runtime.run_with_memory(m1, &host, CancelToken::new()).await;
    assert_eq!(
        outcome,
        RunOutcome::Success {
            value: Some(ProgramValue::Int(7)),
            logs: String::new(),
        }
    );

    let mut m2 = spec(
        session_id,
        "context[\"n\"] == 7 and context[\"extra\"] == [2, 3]",
        5_000,
        RunLimits::default(),
    );
    m2.memory = input.clone();
    let (outcome, _) = runtime.run_with_memory(m2, &host, CancelToken::new()).await;
    assert_eq!(outcome, ok_true());

    // After worker eviction a fresh worker re-hydrates `context` from `subagent_context`.
    assert!(runtime.evict_session(session_id));
    let mut m3 = spec(
        session_id,
        "context[\"n\"] == 1 and \"extra\" not in context",
        5_000,
        RunLimits::default(),
    );
    m3.memory = input.clone();
    let (outcome, _) = runtime.run_with_memory(m3, &host, CancelToken::new()).await;
    assert_eq!(outcome, ok_true());

    runtime.close().await;
}
