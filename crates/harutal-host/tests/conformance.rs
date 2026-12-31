//! Reusable `HostClient` conformance test suite (Wave 1: `InProcessHost`; Wave 3 will run the
//! same `run_conformance_suite` against `UnixSocketHostClient`).

#![expect(
    clippy::missing_assert_message,
    reason = "conformance helper asserts are self-describing by line and section"
)]
#![expect(
    clippy::unwrap_used,
    reason = "integration test helpers panic on setup/assertion failure"
)]

use std::collections::VecDeque;
use std::future::Future;
use std::path::Path;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context as TaskContext, Poll};
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use harutal_config::credentials::CredentialStore;
use harutal_config::xdg::XdgRoots;
use harutal_core::ids::{CallId, ModelId, ProviderId, Seq, Sha256Digest};
use harutal_core::llm::{
    DiscoveredModel, EventStream, FinishReason, GenerateRequest, ModelDiscoveryRequest,
    ProviderError, StreamEvent,
};
use harutal_core::policy::ApprovalDecision;
use harutal_core::tools::RunCodeArgs;
use harutal_core::traits::{BlobReader, CancelToken, LlmClient};
use harutal_host::{
    DaemonConfig, HarutaldServer, HostService, HostServiceConfig, InProcessHost,
    UnixSocketHostClient,
};
use harutal_host_proto::{
    BlobGetChunkRequest, BlobPutChunkRequest, BoundedNdjsonCodec, ConfigCommitOutcome,
    ConfigEditOp, ConfigEditRequest, DEFAULT_MAX_FRAME_BYTES, ExportFormat, ExportSessionRequest,
    HandshakeRequest, HostCapabilities, HostClient, HostError, HostEvent, JsonRpcRequest,
    JsonRpcResponse, PROTOCOL_VERSION, SendMessageRequest, SessionExportDocument, SubscribeRequest,
    UploadId, build_version,
};
use image::{ImageFormat, RgbImage};
use tempfile::TempDir;
use tokio::sync::{mpsc, oneshot};

const BASE_CONFIG: &str = r#"# User header comment — must survive config.apply_edit!
version = 1

[agent]
provider = "fake"
model = "fake-model"
system_prompt = "You are a test harness."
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
image_input = true
"#;

enum ScriptedReply {
    Text(String),
    RunCode(String),
    BlockUntilCancelled,
}

struct ScriptedLlm {
    replies: Mutex<VecDeque<ScriptedReply>>,
}

impl ScriptedLlm {
    fn new(replies: Vec<ScriptedReply>) -> Arc<Self> {
        Arc::new(Self {
            replies: Mutex::new(VecDeque::from(replies)),
        })
    }
}

struct VecStream {
    items: VecDeque<StreamEvent>,
    block_on: Option<CancelToken>,
}

impl EventStream for VecStream {
    fn poll_next(mut self: Pin<&mut Self>, cx: &mut TaskContext<'_>) -> Poll<Option<StreamEvent>> {
        if let Some(item) = self.items.pop_front() {
            return Poll::Ready(Some(item));
        }
        if let Some(cancel) = &self.block_on {
            if cancel.is_cancelled() {
                self.block_on = None;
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

impl LlmClient for ScriptedLlm {
    fn stream<'a>(
        &'a self,
        _request: GenerateRequest,
        _blobs: &'a dyn BlobReader,
        cancel: CancelToken,
    ) -> Pin<Box<dyn EventStream + 'a>> {
        let reply = self
            .replies
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or_else(|| ScriptedReply::Text("done".to_owned()));
        match reply {
            ScriptedReply::Text(text) => Box::pin(VecStream {
                items: VecDeque::from([
                    StreamEvent::TextDelta(text),
                    StreamEvent::Completed {
                        finish_reason: FinishReason::Stop,
                        response_id: None,
                    },
                ]),
                block_on: None,
            }),
            ScriptedReply::RunCode(code) => Box::pin(VecStream {
                items: VecDeque::from([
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
                block_on: None,
            }),
            ScriptedReply::BlockUntilCancelled => Box::pin(VecStream {
                items: VecDeque::new(),
                block_on: Some(cancel),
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

fn make_png_bytes() -> Vec<u8> {
    let img = RgbImage::from_fn(2, 2, |x, y| {
        image::Rgb([(x * 80) as u8, (y * 80) as u8, 120])
    });
    let mut out = Vec::new();
    let mut cursor = std::io::Cursor::new(&mut out);
    img.write_to(&mut cursor, ImageFormat::Png).unwrap();
    out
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

fn make_env(
    replies: Vec<ScriptedReply>,
    subscriber_capacity: usize,
) -> (TempDir, XdgRoots, Arc<HostService>, InProcessHost) {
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
    std::fs::create_dir_all(xdg.config_dir()).unwrap();
    std::fs::create_dir_all(xdg.data_dir()).unwrap();
    std::fs::create_dir_all(xdg.state_dir()).unwrap();
    std::fs::create_dir_all(xdg.cache_dir()).unwrap();
    std::fs::write(xdg.config_file(), BASE_CONFIG).unwrap();

    let mut cfg = HostServiceConfig::new(xdg.clone());
    cfg.subscriber_capacity = subscriber_capacity;
    let llm = ScriptedLlm::new(replies);
    let creds = CredentialStore::new(xdg.credentials_file(), Box::new(StaticKeychain));
    let resolver_creds = CredentialStore::new(xdg.credentials_file(), Box::new(StaticKeychain));
    let service = HostService::with_llm(cfg, llm, creds, resolver_creds).unwrap();
    let client = InProcessHost::new(Arc::clone(&service));
    (tmp, xdg, service, client)
}

struct TestDaemon {
    shutdown: Option<oneshot::Sender<()>>,
    task: tokio::task::JoinHandle<Result<(), HostError>>,
}

impl TestDaemon {
    fn start(service: Arc<HostService>, socket_path: &Path) -> Self {
        let server = HarutaldServer::bind(
            service,
            DaemonConfig {
                socket_path: socket_path.to_path_buf(),
                idle_actor_ttl: None,
            },
        )
        .unwrap();
        let (shutdown_tx, shutdown_rx) = oneshot::channel::<()>();
        let task = tokio::spawn(async move {
            server
                .run(async move {
                    let _ignored = shutdown_rx.await;
                })
                .await
        });
        Self {
            shutdown: Some(shutdown_tx),
            task,
        }
    }

    async fn shutdown(mut self) {
        if let Some(tx) = self.shutdown.take() {
            let _ignored = tx.send(());
        }
        let _ignored = self.task.await;
    }
}

async fn wait_for_event(
    rx: &mut mpsc::Receiver<HostEvent>,
    timeout: Duration,
    mut predicate: impl FnMut(&HostEvent) -> bool,
) -> Option<HostEvent> {
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            return None;
        }
        match tokio::time::timeout(remaining, rx.recv()).await {
            Ok(Some(event)) => {
                if predicate(&event) {
                    return Some(event);
                }
            }
            Ok(None) | Err(_) => return None,
        }
    }
}

async fn run_conformance_suite<C: HostClient + ?Sized>(
    client: &C,
    service: &HostService,
    xdg: &XdgRoots,
    workspace: &std::path::Path,
) {
    // 1. Handshake & about_info
    let caps = client
        .handshake(HandshakeRequest {
            protocol_version: PROTOCOL_VERSION,
            harutal_version: build_version().to_owned(),
            xdg_data_dir: xdg.data_dir(),
            xdg_config_dir: xdg.config_dir(),
            max_frame_bytes: DEFAULT_MAX_FRAME_BYTES,
        })
        .await
        .unwrap();
    assert_eq!(caps.protocol_version, PROTOCOL_VERSION);
    assert_eq!(caps.harutal_version, build_version());
    let about = client
        .about_info(Some(workspace.to_path_buf()))
        .await
        .unwrap();
    assert_eq!(about.license, "GPL-3.0-only");

    // 2. Create, list, rename, delete session
    let created = client
        .create_session(workspace.to_path_buf())
        .await
        .unwrap();
    let list = client
        .open_workspace(workspace.to_path_buf())
        .await
        .unwrap();
    assert!(list.iter().any(|s| s.session_id == created.session_id));
    client
        .rename_session(created.session_id, "Conformance title".to_owned())
        .await
        .unwrap();
    let listed = client
        .open_workspace(workspace.to_path_buf())
        .await
        .unwrap();
    assert_eq!(
        listed
            .iter()
            .find(|s| s.session_id == created.session_id)
            .and_then(|s| s.title.as_deref()),
        Some("Conformance title")
    );

    // 3. Subscribe-before-snapshot receives renamed event
    let (ack, mut rx) = client
        .subscribe_session(SubscribeRequest {
            session_id: created.session_id,
            since_seq: None,
            generation: 1,
            subscribe_tree: true,
        })
        .await
        .unwrap();
    assert_eq!(ack.snapshot_last_seq, Some(Seq(0)));
    assert_eq!(ack.chunk_count, 1);
    let snap = rx.recv().await.unwrap();
    assert!(matches!(snap, HostEvent::SnapshotChunk(c) if c.envelopes.len() == 1 && c.done));

    // 4. Stale expected_last_seq CAS rejects with StaleSession
    let stale = client
        .send_message(SendMessageRequest {
            session_id: created.session_id,
            expected_last_seq: None,
            text: "should fail".to_owned(),
            attachments: Vec::new(),
            reattachments: Vec::new(),
        })
        .await;
    assert_eq!(
        stale,
        Err(HostError::StaleSession {
            expected: None,
            actual: Some(Seq(0)),
        })
    );

    // 5. Idempotent Stop when idle
    client.stop_session(created.session_id).await.unwrap();

    // 6. Chunked blob upload / download round-trip + SHA-256 mismatch rejection
    let png = make_png_bytes();
    let digest = Sha256Digest::from_bytes(&png);
    let upload_id = UploadId::new_v7(uuid::Timestamp::now(uuid::NoContext));
    let mid = png.len() / 2;
    let first = client
        .put_blob_chunk(BlobPutChunkRequest {
            session_id: created.session_id,
            upload_id,
            offset: 0,
            total_bytes: png.len() as u64,
            sha256: digest,
            name: Some("test.png".to_owned()),
            data_b64: BASE64.encode(&png[..mid]),
        })
        .await
        .unwrap();
    assert!(first.staged_ref.is_none());
    let second = client
        .put_blob_chunk(BlobPutChunkRequest {
            session_id: created.session_id,
            upload_id,
            offset: mid as u64,
            total_bytes: png.len() as u64,
            sha256: digest,
            name: Some("test.png".to_owned()),
            data_b64: BASE64.encode(&png[mid..]),
        })
        .await
        .unwrap();
    assert_eq!(second.staged_ref.unwrap().sha256, digest);
    let downloaded = client
        .get_blob_chunk(BlobGetChunkRequest {
            session_id: created.session_id,
            sha256: digest,
            offset: 0,
            limit: 65_536,
        })
        .await
        .unwrap();
    assert!(downloaded.eof);
    assert_eq!(BASE64.decode(downloaded.data_b64).unwrap(), png);

    let bad_digest = Sha256Digest::from_bytes(b"wrong");
    let bad_upload = UploadId::new_v7(uuid::Timestamp::now(uuid::NoContext));
    let err = client
        .put_blob_chunk(BlobPutChunkRequest {
            session_id: created.session_id,
            upload_id: bad_upload,
            offset: 0,
            total_bytes: png.len() as u64,
            sha256: bad_digest,
            name: None,
            data_b64: BASE64.encode(&png),
        })
        .await;
    assert!(
        matches!(err, Err(HostError::BlobIntegrity(_))),
        "expected BlobIntegrity, got {err:?}"
    );

    // 7. apply_config_edit preserves TOML comments + enforces ConfigRevision CAS
    let cfg_before = client.get_config().await.unwrap();
    let applied = client
        .apply_config_edit(ConfigEditRequest {
            base_revision: cfg_before.revision,
            ops: vec![ConfigEditOp::SetKey {
                path: vec!["agent".to_owned(), "max_steps_per_turn".to_owned()],
                value: serde_json::json!(25),
            }],
            confirmed: true,
        })
        .await
        .unwrap();
    let ConfigCommitOutcome::Applied(cfg_after) = applied else {
        panic!("expected Applied, got {applied:?}");
    };
    assert!(cfg_after.revision > cfg_before.revision);
    let raw_toml = std::fs::read_to_string(xdg.config_file()).unwrap();
    assert!(
        raw_toml.contains("# User header comment"),
        "toml_edit comment preservation failed"
    );
    let stale_cfg = client
        .apply_config_edit(ConfigEditRequest {
            base_revision: cfg_before.revision,
            ops: vec![ConfigEditOp::SetKey {
                path: vec!["agent".to_owned(), "max_steps_per_turn".to_owned()],
                value: serde_json::json!(30),
            }],
            confirmed: true,
        })
        .await
        .unwrap();
    assert!(matches!(
        stale_cfg,
        ConfigCommitOutcome::StaleRevision { .. }
    ));

    // 8. Slow-subscriber bounded mpsc overflow emits ResyncRequired
    let (_slow_ack, mut slow_rx) = client
        .subscribe_session(SubscribeRequest {
            session_id: created.session_id,
            since_seq: Some(Seq(0)),
            generation: 2,
            subscribe_tree: false,
        })
        .await
        .unwrap();
    for seq in 1..=20 {
        let env = harutal_core::events::EventEnvelope::new(
            Seq(seq),
            jiff::Timestamp::now(),
            harutal_core::events::SessionEvent::SessionRenamed {
                title: format!("t{seq}"),
            },
        );
        service.publish_event_for_session(
            created.session_id,
            &HostEvent::EventAppended {
                session_id: created.session_id,
                envelope: env,
            },
            true,
            Some(Seq(seq)),
        );
    }
    let saw_resync = wait_for_event(&mut slow_rx, Duration::from_secs(5), |event| {
        matches!(event, HostEvent::ResyncRequired { .. })
    })
    .await
    .is_some();
    assert!(
        saw_resync,
        "expected ResyncRequired on slow subscriber overflow"
    );

    // 9. subscribe_tree forwards child session events to subscribed root
    let child_id = harutal_core::ids::SessionId::new_v7(uuid::Timestamp::now(uuid::NoContext));
    let (_tree_ack, mut tree_rx) = client
        .subscribe_session(SubscribeRequest {
            session_id: created.session_id,
            since_seq: Some(Seq(0)),
            generation: 3,
            subscribe_tree: true,
        })
        .await
        .unwrap();
    service.register_child_session(child_id, created.session_id);
    let child_env = harutal_core::events::EventEnvelope::new(
        Seq(0),
        jiff::Timestamp::now(),
        harutal_core::events::SessionEvent::SessionRenamed {
            title: "child-event".to_owned(),
        },
    );
    service.publish_event_for_session(
        child_id,
        &HostEvent::EventAppended {
            session_id: child_id,
            envelope: child_env,
        },
        true,
        Some(Seq(0)),
    );
    let saw_child_event = wait_for_event(&mut tree_rx, Duration::from_secs(5), |event| {
        matches!(event, HostEvent::EventAppended { session_id, .. } if *session_id == child_id)
    })
    .await
    .is_some();
    assert!(
        saw_child_event,
        "expected subscribe_tree root to receive child event"
    );

    // Export session transcript over HostClient (Markdown, JSON, redaction, missing session)
    let md_export = client
        .export_session(ExportSessionRequest {
            session_id: created.session_id,
            format: ExportFormat::Markdown,
            include_children: false,
        })
        .await
        .unwrap();
    assert_eq!(md_export.format, ExportFormat::Markdown);
    assert!(md_export.content.contains("# Harutal session transcript"));
    assert!(md_export.notice.is_none());

    client
        .rename_session(created.session_id, "title with fake-key secret".to_owned())
        .await
        .unwrap();
    let redacted_md = client
        .export_session(ExportSessionRequest {
            session_id: created.session_id,
            format: ExportFormat::Markdown,
            include_children: false,
        })
        .await
        .unwrap();
    assert!(!redacted_md.content.contains("fake-key"));
    assert!(redacted_md.content.contains("[REDACTED]"));

    let json_export = client
        .export_session(ExportSessionRequest {
            session_id: created.session_id,
            format: ExportFormat::Json,
            include_children: false,
        })
        .await
        .unwrap();
    let doc: SessionExportDocument = serde_json::from_str(&json_export.content).unwrap();
    assert_eq!(doc.session_id, created.session_id);
    assert_eq!(doc.sessions.len(), 1);
    assert_eq!(doc.sessions[0].session_id, created.session_id);
    assert!(!json_export.content.contains("fake-key"));

    let missing_id = harutal_core::ids::SessionId::new_v7(uuid::Timestamp::now(uuid::NoContext));
    let missing_export = client
        .export_session(ExportSessionRequest {
            session_id: missing_id,
            format: ExportFormat::Json,
            include_children: true,
        })
        .await;
    assert_eq!(missing_export, Err(HostError::SessionNotFound(missing_id)));

    // Delete session succeeds cleanly
    client.delete_session(created.session_id).await.unwrap();
    assert!(matches!(
        client.delete_session(created.session_id).await,
        Err(HostError::SessionNotFound(_))
    ));
}

#[tokio::test]
async fn in_process_host_passes_core_conformance_suite() {
    let (tmp, xdg, service, client) = make_env(vec![ScriptedReply::Text("ok".to_owned())], 2);
    let workspace = tmp.path().join("ws");
    std::fs::create_dir_all(&workspace).unwrap();
    run_conformance_suite(&client, &service, &xdg, &workspace).await;
}

#[tokio::test]
async fn in_process_host_handles_turn_stop_approval_race_and_provider_sanity() {
    let (tmp, _xdg, _service, client) = make_env(
        vec![
            ScriptedReply::BlockUntilCancelled,
            ScriptedReply::RunCode("await tools.shell.exec(command='echo hi')".to_owned()),
            ScriptedReply::Text("after-approval".to_owned()),
        ],
        64,
    );
    let workspace = tmp.path().join("ws");
    std::fs::create_dir_all(&workspace).unwrap();
    let item = client.create_session(workspace).await.unwrap();
    let (ack, mut rx) = client
        .subscribe_session(SubscribeRequest {
            session_id: item.session_id,
            since_seq: None,
            generation: 1,
            subscribe_tree: true,
        })
        .await
        .unwrap();

    // Out-of-band Stop cancels a blocked turn
    client
        .send_message(SendMessageRequest {
            session_id: item.session_id,
            expected_last_seq: ack.snapshot_last_seq,
            text: "block".to_owned(),
            attachments: Vec::new(),
            reattachments: Vec::new(),
        })
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(120)).await;
    client.stop_session(item.session_id).await.unwrap();

    let mut last_seq = ack.snapshot_last_seq;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    let mut saw_turn_end = false;
    while tokio::time::Instant::now() < deadline {
        match tokio::time::timeout(Duration::from_secs(2), rx.recv()).await {
            Ok(Some(HostEvent::EventAppended { envelope, .. })) => {
                last_seq = Some(envelope.seq);
                if matches!(
                    envelope.event,
                    harutal_core::events::SessionEvent::TurnEnd { .. }
                ) {
                    saw_turn_end = true;
                    break;
                }
            }
            Ok(Some(_)) => {}
            _ => break,
        }
    }
    assert!(saw_turn_end, "expected TurnEnd after out-of-band Stop");

    // Approval first-wins + racing second caller receives ApprovalAlreadyResolved
    client
        .send_message(SendMessageRequest {
            session_id: item.session_id,
            expected_last_seq: last_seq,
            text: "run shell".to_owned(),
            attachments: Vec::new(),
            reattachments: Vec::new(),
        })
        .await
        .unwrap();

    let mut approval_id = None;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while tokio::time::Instant::now() < deadline {
        if let Ok(Some(HostEvent::ApprovalRequired {
            approval_id: id, ..
        })) = tokio::time::timeout(Duration::from_secs(2), rx.recv()).await
        {
            approval_id = Some(id);
            break;
        }
    }
    let approval_id = approval_id.expect("expected ApprovalRequired");
    client
        .decide_approval(item.session_id, approval_id, ApprovalDecision::Deny)
        .await
        .unwrap();
    let second = client
        .decide_approval(item.session_id, approval_id, ApprovalDecision::Once)
        .await;
    assert_eq!(
        second,
        Err(HostError::ApprovalAlreadyResolved { approval_id })
    );

    // Single-call self-driving full_compaction returns cleanly (Ok or noop error, never hangs)
    let compact_res = client.full_compaction(item.session_id).await;
    match compact_res {
        Ok(()) => {}
        Err(HostError::Internal(msg))
            if msg.to_lowercase().contains("nothing")
                || msg.to_lowercase().contains("noop")
                || msg.to_lowercase().contains("no ") => {}
        Err(other) => panic!("unexpected full_compaction error: {other:?}"),
    }

    // Confirm invalid provider/model identifiers are rejected cleanly
    assert!(ProviderId::try_new(String::new()).is_err());
    assert!(ModelId::try_new(String::new()).is_err());
}

#[tokio::test]
async fn unix_socket_host_passes_core_conformance_suite() {
    let (tmp, xdg, service, _inproc) = make_env(vec![ScriptedReply::Text("ok".to_owned())], 2);
    let socket_path = tmp.path().join("run").join("daemon.sock");
    let daemon = TestDaemon::start(Arc::clone(&service), &socket_path);
    let client = UnixSocketHostClient::connect(socket_path).await.unwrap();
    let workspace = tmp.path().join("ws");
    std::fs::create_dir_all(&workspace).unwrap();
    run_conformance_suite(&client, &service, &xdg, &workspace).await;
    daemon.shutdown().await;
}

#[tokio::test]
async fn two_clients_racing_send_message_has_one_winner() {
    let (tmp, _xdg, service, _inproc) = make_env(Vec::new(), 64);
    let socket_path = tmp.path().join("run").join("daemon.sock");
    let daemon = TestDaemon::start(Arc::clone(&service), &socket_path);
    let client_a = UnixSocketHostClient::connect(&socket_path).await.unwrap();
    let client_b = UnixSocketHostClient::connect(&socket_path).await.unwrap();
    let workspace = tmp.path().join("ws");
    std::fs::create_dir_all(&workspace).unwrap();
    let item = client_a.create_session(workspace).await.unwrap();
    let (ack, _rx) = client_a
        .subscribe_session(SubscribeRequest {
            session_id: item.session_id,
            since_seq: None,
            generation: 1,
            subscribe_tree: false,
        })
        .await
        .unwrap();
    let expected = ack.snapshot_last_seq;
    let request = |text: &str| SendMessageRequest {
        session_id: item.session_id,
        expected_last_seq: expected,
        text: text.to_owned(),
        attachments: Vec::new(),
        reattachments: Vec::new(),
    };
    let (result_a, result_b) = tokio::join!(
        client_a.send_message(request("from client a")),
        client_b.send_message(request("from client b")),
    );
    let winners = usize::from(result_a.is_ok()) + usize::from(result_b.is_ok());
    let mut losers: Vec<&HostError> = Vec::new();
    if let Err(error) = &result_a {
        losers.push(error);
    }
    if let Err(error) = &result_b {
        losers.push(error);
    }
    assert_eq!(winners, 1, "exactly one racing send_message must win");
    assert_eq!(losers.len(), 1, "exactly one racing send_message must lose");
    assert!(
        matches!(losers[0], HostError::StaleSession { .. }),
        "loser must receive StaleSession, got {:?}",
        losers[0]
    );
    let _ignored = client_a.stop_session(item.session_id).await;
    daemon.shutdown().await;
}

#[tokio::test]
async fn two_clients_racing_decide_approval_has_one_winner() {
    let (tmp, _xdg, service, _inproc) = make_env(
        vec![
            ScriptedReply::RunCode("await tools.shell.exec(command='echo hi')".to_owned()),
            ScriptedReply::Text("after-approval".to_owned()),
        ],
        64,
    );
    let socket_path = tmp.path().join("run").join("daemon.sock");
    let daemon = TestDaemon::start(Arc::clone(&service), &socket_path);
    let client_a = UnixSocketHostClient::connect(&socket_path).await.unwrap();
    let client_b = UnixSocketHostClient::connect(&socket_path).await.unwrap();
    let workspace = tmp.path().join("ws");
    std::fs::create_dir_all(&workspace).unwrap();
    let item = client_a.create_session(workspace).await.unwrap();
    let (ack, mut rx) = client_a
        .subscribe_session(SubscribeRequest {
            session_id: item.session_id,
            since_seq: None,
            generation: 1,
            subscribe_tree: false,
        })
        .await
        .unwrap();
    client_a
        .send_message(SendMessageRequest {
            session_id: item.session_id,
            expected_last_seq: ack.snapshot_last_seq,
            text: "run shell".to_owned(),
            attachments: Vec::new(),
            reattachments: Vec::new(),
        })
        .await
        .unwrap();
    let approval_event = wait_for_event(&mut rx, Duration::from_secs(10), |event| {
        matches!(event, HostEvent::ApprovalRequired { .. })
    })
    .await
    .expect("expected ApprovalRequired over Unix socket");
    let HostEvent::ApprovalRequired { approval_id, .. } = approval_event else {
        panic!("wait_for_event returned wrong variant");
    };
    let (result_a, result_b) = tokio::join!(
        client_a.decide_approval(item.session_id, approval_id, ApprovalDecision::Deny),
        client_b.decide_approval(item.session_id, approval_id, ApprovalDecision::Once),
    );
    let winners = usize::from(result_a.is_ok()) + usize::from(result_b.is_ok());
    let mut losers: Vec<&HostError> = Vec::new();
    if let Err(error) = &result_a {
        losers.push(error);
    }
    if let Err(error) = &result_b {
        losers.push(error);
    }
    assert_eq!(winners, 1, "exactly one racing approval decision must win");
    assert_eq!(
        losers.len(),
        1,
        "exactly one racing approval decision must lose"
    );
    assert!(
        matches!(
            losers[0],
            HostError::ApprovalAlreadyResolved { approval_id: id } if *id == approval_id
        ),
        "loser must receive ApprovalAlreadyResolved, got {:?}",
        losers[0]
    );
    daemon.shutdown().await;
}

#[tokio::test]
async fn out_of_band_stop_from_second_client_cancels_blocked_turn() {
    let (tmp, _xdg, service, _inproc) = make_env(vec![ScriptedReply::BlockUntilCancelled], 64);
    let socket_path = tmp.path().join("run").join("daemon.sock");
    let daemon = TestDaemon::start(Arc::clone(&service), &socket_path);
    let client_a = UnixSocketHostClient::connect(&socket_path).await.unwrap();
    let client_b = UnixSocketHostClient::connect(&socket_path).await.unwrap();
    let workspace = tmp.path().join("ws");
    std::fs::create_dir_all(&workspace).unwrap();
    let item = client_a.create_session(workspace).await.unwrap();
    let (ack, mut rx) = client_a
        .subscribe_session(SubscribeRequest {
            session_id: item.session_id,
            since_seq: None,
            generation: 1,
            subscribe_tree: false,
        })
        .await
        .unwrap();
    client_a
        .send_message(SendMessageRequest {
            session_id: item.session_id,
            expected_last_seq: ack.snapshot_last_seq,
            text: "block".to_owned(),
            attachments: Vec::new(),
            reattachments: Vec::new(),
        })
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(120)).await;
    let stop_started = tokio::time::Instant::now();
    client_b.stop_session(item.session_id).await.unwrap();
    let saw_turn_end = wait_for_event(&mut rx, Duration::from_secs(5), |event| {
        matches!(
            event,
            HostEvent::EventAppended { envelope, .. }
                if matches!(
                    envelope.event,
                    harutal_core::events::SessionEvent::TurnEnd { .. }
                )
        )
    })
    .await
    .is_some();
    assert!(
        saw_turn_end,
        "expected TurnEnd after out-of-band Stop from client B"
    );
    assert!(
        stop_started.elapsed() < Duration::from_secs(5),
        "Stop should cancel blocked turn promptly"
    );
    daemon.shutdown().await;
}

#[tokio::test]
async fn slow_subscriber_overflow_emits_resync_required_over_unix_socket() {
    let (tmp, _xdg, service, _inproc) = make_env(Vec::new(), 64);
    let socket_path = tmp.path().join("run").join("daemon.sock");
    let daemon = TestDaemon::start(Arc::clone(&service), &socket_path);
    let client = UnixSocketHostClient::connect_with_subscription_capacity(&socket_path, 2)
        .await
        .unwrap();
    let workspace = tmp.path().join("ws");
    std::fs::create_dir_all(&workspace).unwrap();
    let item = client.create_session(workspace).await.unwrap();
    client
        .rename_session(item.session_id, "overflow-title".to_owned())
        .await
        .unwrap();
    let (_ack, mut rx) = client
        .subscribe_session(SubscribeRequest {
            session_id: item.session_id,
            since_seq: Some(Seq(0)),
            generation: 1,
            subscribe_tree: false,
        })
        .await
        .unwrap();
    for seq in 1..=20u64 {
        let envelope = harutal_core::events::EventEnvelope::new(
            Seq(seq),
            jiff::Timestamp::now(),
            harutal_core::events::SessionEvent::SessionRenamed {
                title: format!("t{seq}"),
            },
        );
        service.publish_event_for_session(
            item.session_id,
            &HostEvent::EventAppended {
                session_id: item.session_id,
                envelope,
            },
            true,
            Some(Seq(seq)),
        );
    }
    let saw_resync = wait_for_event(&mut rx, Duration::from_secs(5), |event| {
        matches!(event, HostEvent::ResyncRequired { .. })
    })
    .await
    .is_some();
    assert!(
        saw_resync,
        "expected ResyncRequired over Unix socket on slow subscriber overflow"
    );
    daemon.shutdown().await;
}

#[tokio::test]
async fn sun_path_over_104_bytes_is_rejected_before_bind() {
    let (tmp, _xdg, service, _inproc) = make_env(Vec::new(), 64);
    let long_dir = tmp.path().join("a".repeat(120));
    let long_path = long_dir.join("daemon.sock");
    assert!(long_path.to_string_lossy().len() > 104);
    let result = HarutaldServer::bind(
        Arc::clone(&service),
        DaemonConfig {
            socket_path: long_path,
            idle_actor_ttl: None,
        },
    );
    match result {
        Err(HostError::InvalidRequest(message)) => {
            assert!(
                message.contains("104"),
                "error should mention 104-byte limit: {message}"
            );
        }
        Err(other) => panic!("unexpected error: {other:?}"),
        Ok(_server) => panic!("expected oversized socket path rejection"),
    }
}

#[tokio::test]
async fn exclusive_daemon_lock_rejects_second_server() {
    let (tmp, _xdg, service, _inproc) = make_env(Vec::new(), 64);
    let socket_path = tmp.path().join("run").join("daemon.sock");
    let first = HarutaldServer::bind(
        Arc::clone(&service),
        DaemonConfig {
            socket_path: socket_path.clone(),
            idle_actor_ttl: None,
        },
    )
    .unwrap();
    let second = HarutaldServer::bind(
        Arc::clone(&service),
        DaemonConfig {
            socket_path: socket_path.clone(),
            idle_actor_ttl: None,
        },
    );
    match second {
        Err(HostError::InvalidRequest(message)) => {
            assert!(
                message.contains("daemon.lock"),
                "error should mention daemon.lock: {message}"
            );
        }
        Err(other) => panic!("unexpected error: {other:?}"),
        Ok(_server) => panic!("second server must be rejected while daemon.lock is held"),
    }
    drop(first);
    let third = HarutaldServer::bind(
        Arc::clone(&service),
        DaemonConfig {
            socket_path,
            idle_actor_ttl: None,
        },
    );
    assert!(third.is_ok(), "lock must be released after server drop");
}

#[tokio::test]
async fn handshake_rejects_protocol_and_xdg_mismatches() {
    let (tmp, xdg, service, _inproc) = make_env(Vec::new(), 64);
    let socket_path = tmp.path().join("run").join("daemon.sock");
    let daemon = TestDaemon::start(Arc::clone(&service), &socket_path);
    let client = UnixSocketHostClient::connect(&socket_path).await.unwrap();
    let wrong_protocol = client
        .handshake(HandshakeRequest {
            protocol_version: PROTOCOL_VERSION + 1,
            harutal_version: build_version().to_owned(),
            xdg_data_dir: xdg.data_dir(),
            xdg_config_dir: xdg.config_dir(),
            max_frame_bytes: DEFAULT_MAX_FRAME_BYTES,
        })
        .await;
    assert_eq!(
        wrong_protocol,
        Err(HostError::ProtocolMismatch {
            client: PROTOCOL_VERSION + 1,
            server: PROTOCOL_VERSION,
        })
    );
    let wrong_data = client
        .handshake(HandshakeRequest {
            protocol_version: PROTOCOL_VERSION,
            harutal_version: build_version().to_owned(),
            xdg_data_dir: tmp.path().join("other-data"),
            xdg_config_dir: xdg.config_dir(),
            max_frame_bytes: DEFAULT_MAX_FRAME_BYTES,
        })
        .await;
    assert_eq!(
        wrong_data,
        Err(HostError::XdgMismatch {
            field: "xdg_data_dir".to_owned(),
        })
    );
    let wrong_config = client
        .handshake(HandshakeRequest {
            protocol_version: PROTOCOL_VERSION,
            harutal_version: build_version().to_owned(),
            xdg_data_dir: xdg.data_dir(),
            xdg_config_dir: tmp.path().join("other-config"),
            max_frame_bytes: DEFAULT_MAX_FRAME_BYTES,
        })
        .await;
    assert_eq!(
        wrong_config,
        Err(HostError::XdgMismatch {
            field: "xdg_config_dir".to_owned(),
        })
    );
    daemon.shutdown().await;
}

#[tokio::test]
async fn handshake_rejects_version_mismatch_over_both_clients_and_verifies_server_response() {
    let (tmp, xdg, service, inproc) = make_env(Vec::new(), 64);
    let wrong_version = format!("{}-mismatch", build_version());
    let wrong_request = || HandshakeRequest {
        protocol_version: PROTOCOL_VERSION,
        harutal_version: wrong_version.clone(),
        xdg_data_dir: xdg.data_dir(),
        xdg_config_dir: xdg.config_dir(),
        max_frame_bytes: DEFAULT_MAX_FRAME_BYTES,
    };
    let valid_request = || HandshakeRequest {
        protocol_version: PROTOCOL_VERSION,
        harutal_version: build_version().to_owned(),
        xdg_data_dir: xdg.data_dir(),
        xdg_config_dir: xdg.config_dir(),
        max_frame_bytes: DEFAULT_MAX_FRAME_BYTES,
    };

    // InProcessHost rejects a wrong client version with the typed VersionMismatch error.
    assert_eq!(
        inproc.handshake(wrong_request()).await,
        Err(HostError::VersionMismatch {
            client: wrong_version.clone(),
            server: build_version().to_owned(),
        })
    );
    let inproc_caps = inproc.handshake(valid_request()).await.unwrap();
    assert_eq!(inproc_caps.harutal_version, build_version());

    // UnixSocketHostClient against the real daemon rejects a wrong request version server-side.
    let socket_path = tmp.path().join("run").join("daemon.sock");
    let daemon = TestDaemon::start(Arc::clone(&service), &socket_path);
    let client = UnixSocketHostClient::connect(&socket_path).await.unwrap();
    assert_eq!(
        client.handshake(wrong_request()).await,
        Err(HostError::VersionMismatch {
            client: wrong_version.clone(),
            server: build_version().to_owned(),
        })
    );
    let unix_caps = client.handshake(valid_request()).await.unwrap();
    assert_eq!(unix_caps.harutal_version, build_version());
    daemon.shutdown().await;

    // A tiny fake Unix server returning mismatched caps exercises the client-side verification.
    let fake_socket = tmp.path().join("fake-daemon.sock");
    let listener = tokio::net::UnixListener::bind(&fake_socket).unwrap();
    let fake_server_version = format!("{}-fake-server", build_version());
    let server_caps = HostCapabilities {
        protocol_version: PROTOCOL_VERSION,
        harutal_version: fake_server_version.clone(),
        pid: std::process::id(),
        xdg_data_dir: xdg.data_dir(),
        xdg_config_dir: xdg.config_dir(),
        max_frame_bytes: DEFAULT_MAX_FRAME_BYTES,
        daemon_mode: true,
    };
    let server_task = tokio::spawn(async move {
        let (stream, _addr) = listener.accept().await.unwrap();
        let (read_half, mut write_half) = stream.into_split();
        let codec = BoundedNdjsonCodec::default();
        let mut reader = tokio::io::BufReader::new(read_half);
        let request: Option<JsonRpcRequest> = codec.read_frame(&mut reader).await.unwrap();
        let request = request.expect("fake server expected host.handshake request");
        assert_eq!(request.method, "host.handshake");
        let response = JsonRpcResponse {
            jsonrpc: "2.0".to_owned(),
            id: request.id,
            result: Some(serde_json::to_value(server_caps).unwrap()),
            error: None,
        };
        codec.write_frame(&mut write_half, &response).await.unwrap();
    });
    let fake_client = UnixSocketHostClient::connect(&fake_socket).await.unwrap();
    let client_err = fake_client.handshake(valid_request()).await;
    assert_eq!(
        client_err,
        Err(HostError::VersionMismatch {
            client: build_version().to_owned(),
            server: fake_server_version,
        })
    );
    server_task.await.unwrap();
}

#[tokio::test]
async fn export_session_segmented_tree_and_degraded_history_work_over_both_clients() {
    use std::time::Duration;

    use harutal_core::content::{AssistantPart, UserContentPart};
    use harutal_core::events::{
        CompactionStatus, CompactionTrigger, EventEnvelope, SessionEvent, SessionHeader,
        TurnEndReason,
    };
    use harutal_core::ids::{BlockId, BlockRange, CompactionId, Seq, SessionId};
    use harutal_core::subagent::{
        BoardParticipation, SubagentDepth, SubagentLineage, SubagentName, SubagentWorkspace,
    };
    use harutal_store::fs::SessionDir;
    use harutal_store::jsonl::JsonlLog;

    let (tmp, xdg, service, inproc) = make_env(Vec::new(), 64);
    let sessions_root = xdg.sessions_dir();
    let root_id = SessionId::from_u128(0xabc1);
    let child_id = SessionId::from_u128(0xabc2);
    let created = jiff::Timestamp::from_second(1_800_500_000).unwrap();

    let root_dir = SessionDir::for_session(&sessions_root, &root_id);
    root_dir.ensure_layout().unwrap();
    let root_log = JsonlLog::for_session(&root_dir);
    root_log
        .create(&SessionHeader::new(
            root_id,
            created,
            tmp.path().join("ws"),
            "0.0.1",
        ))
        .unwrap();
    let t1 = harutal_core::ids::TurnId::from_u128(0x1234);
    let t2 = harutal_core::ids::TurnId::from_u128(0x5678);
    let compaction_id = CompactionId::from_u128(0x9999);
    let base_events = vec![
        SessionEvent::TurnStart { turn_id: t1 },
        SessionEvent::UserMessage {
            turn_id: t1,
            content: vec![UserContentPart::Text {
                text: "sealed root prompt".to_owned(),
            }],
        },
        SessionEvent::AssistantMessage {
            turn_id: t1,
            step_id: harutal_core::ids::StepId::from_u128(0x7777),
            content: vec![AssistantPart::Text {
                text: "sealed root answer".to_owned(),
            }],
            provider_items: Vec::new(),
            finish_reason: None,
        },
        SessionEvent::TurnEnd {
            turn_id: t1,
            reason: TurnEndReason::Complete,
        },
        SessionEvent::CompactionStart {
            compaction_id,
            trigger: CompactionTrigger::ManualComplete,
        },
        SessionEvent::CompactionSummary {
            compaction_id,
            block_range: BlockRange {
                from: BlockId::new(0),
                to: BlockId::new(0),
            },
            anchor_seq: Seq(1),
            shadowed_seqs: vec![Seq(0), Seq(1), Seq(2), Seq(3), Seq(4)],
            text: "compacted root summary".to_owned(),
            chars: 22,
            chars_freed: None,
            model: None,
        },
        SessionEvent::CompactionEnd {
            compaction_id,
            status: CompactionStatus::Ok,
        },
    ];
    let envelopes: Vec<_> = base_events
        .into_iter()
        .enumerate()
        .map(|(i, event)| {
            EventEnvelope::new(
                Seq(u64::try_from(i).unwrap()),
                created + Duration::from_millis(u64::try_from(i).unwrap()),
                event,
            )
        })
        .collect();
    root_log.append_batch(&envelopes).unwrap();
    let split = root_log
        .split_after_compaction(1, created)
        .unwrap()
        .expect("split should produce a sealed segment");

    let mut next = split.checkpoint_seq.0 + 1;
    let tail: Vec<_> = vec![
        SessionEvent::TurnStart { turn_id: t2 },
        SessionEvent::UserMessage {
            turn_id: t2,
            content: vec![UserContentPart::Text {
                text: "active root prompt".to_owned(),
            }],
        },
        SessionEvent::TurnEnd {
            turn_id: t2,
            reason: TurnEndReason::Complete,
        },
    ]
    .into_iter()
    .map(|event| {
        let env = EventEnvelope::new(Seq(next), created + Duration::from_secs(10), event);
        next += 1;
        env
    })
    .collect();
    root_log.append_batch(&tail).unwrap();

    let child_dir = SessionDir::for_session(&sessions_root, &child_id);
    child_dir.ensure_layout().unwrap();
    let child_log = JsonlLog::for_session(&child_dir);
    let child_lineage = SubagentLineage {
        root_session_id: root_id,
        parent_session_id: root_id,
        depth: SubagentDepth::new(std::num::NonZeroU32::MIN),
        name: SubagentName::try_new("helper").unwrap(),
        role: None,
        workspace: SubagentWorkspace::Inherit,
        board: BoardParticipation::Isolated,
    };
    child_log
        .create(
            &SessionHeader::new(
                child_id,
                created + Duration::from_secs(20),
                tmp.path().join("ws"),
                "0.0.1",
            )
            .with_lineage(Some(child_lineage)),
        )
        .unwrap();
    child_log
        .append_batch(&[EventEnvelope::new(
            Seq(0),
            created + Duration::from_secs(21),
            SessionEvent::UserMessage {
                turn_id: harutal_core::ids::TurnId::from_u128(0x8888),
                content: vec![UserContentPart::Text {
                    text: "child task prompt".to_owned(),
                }],
            },
        )])
        .unwrap();

    let json = inproc
        .export_session(ExportSessionRequest {
            session_id: root_id,
            format: ExportFormat::Json,
            include_children: true,
        })
        .await
        .unwrap();
    let doc: SessionExportDocument = serde_json::from_str(&json.content).unwrap();
    assert_eq!(doc.sessions.len(), 2);
    assert_eq!(doc.sessions[0].session_id, root_id);
    assert_eq!(doc.sessions[1].session_id, child_id);
    assert_eq!(doc.sessions[1].parent_session_id, Some(root_id));
    assert!(doc.notice.is_none());

    let intact_md = inproc
        .export_session(ExportSessionRequest {
            session_id: root_id,
            format: ExportFormat::Markdown,
            include_children: true,
        })
        .await
        .unwrap();
    assert_eq!(intact_md.content.matches("sealed root prompt").count(), 1);
    assert_eq!(intact_md.content.matches("active root prompt").count(), 1);
    assert!(intact_md.content.contains("child task prompt"));

    std::fs::remove_file(root_dir.root().join(&split.segment_path)).unwrap();

    let md = inproc
        .export_session(ExportSessionRequest {
            session_id: root_id,
            format: ExportFormat::Markdown,
            include_children: true,
        })
        .await
        .unwrap();
    assert!(md.notice.is_some());
    assert!(md.content.contains("> **Warning:**"));
    assert!(md.content.contains("active root prompt"));
    let json = inproc
        .export_session(ExportSessionRequest {
            session_id: root_id,
            format: ExportFormat::Json,
            include_children: true,
        })
        .await
        .unwrap();
    let doc: SessionExportDocument = serde_json::from_str(&json.content).unwrap();
    assert_eq!(doc.sessions.len(), 2);
    assert!(doc.notice.is_some());

    // Exercise UnixSocketHostClient and the JSON-RPC dispatcher over the same degraded tree.
    let socket_path = tmp.path().join("run").join("export-daemon.sock");
    let daemon = TestDaemon::start(Arc::clone(&service), &socket_path);
    let unix_client = UnixSocketHostClient::connect(socket_path).await.unwrap();
    let caps = unix_client
        .handshake(HandshakeRequest {
            protocol_version: PROTOCOL_VERSION,
            harutal_version: build_version().to_owned(),
            xdg_data_dir: xdg.data_dir(),
            xdg_config_dir: xdg.config_dir(),
            max_frame_bytes: DEFAULT_MAX_FRAME_BYTES,
        })
        .await
        .unwrap();
    assert_eq!(caps.protocol_version, PROTOCOL_VERSION);

    let unix_md = unix_client
        .export_session(ExportSessionRequest {
            session_id: root_id,
            format: ExportFormat::Markdown,
            include_children: true,
        })
        .await
        .unwrap();
    assert_eq!(
        unix_md.content, md.content,
        "InProcess and daemon Markdown match"
    );
    assert_eq!(unix_md.notice, md.notice);
    let unix_json = unix_client
        .export_session(ExportSessionRequest {
            session_id: root_id,
            format: ExportFormat::Json,
            include_children: true,
        })
        .await
        .unwrap();
    assert_eq!(unix_json.content, json.content);
    daemon.shutdown().await;
}
