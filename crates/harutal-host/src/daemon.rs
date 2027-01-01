//! Opt-in local `harutald` server over a bounded NDJSON JSON-RPC 2.0 Unix domain socket.
//!
//! Security invariants (ADR 0051, `docs/design/host.md` §7):
//! - socket path is resolved from `$XDG_RUNTIME_DIR` or `$XDG_STATE_HOME`, never `/tmp`;
//! - `sun_path` length is validated (`<= 104` bytes) before binding;
//! - the socket directory is opened with `0700`, `O_NOFOLLOW`, and verified to be owned by the
//!   current UID;
//! - an exclusive non-blocking `flock` on `daemon.lock` is acquired before any stale UID-owned
//!   socket is removed;
//! - `daemon.sock` is bound with mode `0600`;
//! - connecting peers are authenticated via `SO_PEERCRED` before any frame is read;
//! - `session.stop` and `models.cancel_refresh` run out-of-band on the connection reader task;
//! - credential RPC frames are never logged or traced.

use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::future::Future;
use std::os::fd::{AsFd as _, OwnedFd};
use std::os::unix::ffi::OsStrExt as _;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use harutal_core::ids::{
    ApprovalId, BlockId, ProviderId, SessionId, SkillSuggestionId, SkillTrashId,
};
use harutal_core::policy::ApprovalDecision;
use harutal_core::skills::{SkillName, SkillPreviewTarget, SkillScope, SkillStatus};
use harutal_host_proto::{
    BlobGetChunkRequest, BlobPutChunkRequest, BoundedNdjsonCodec, ConfigEditRequest,
    ExportSessionRequest, HandshakeRequest, HostCapabilities, HostError, HostEvent,
    JsonRpcErrorObject, JsonRpcMessage, JsonRpcNotification, JsonRpcResponse, SendMessageRequest,
    SourcePageRequest, SubscribeRequest,
};
use rustix::fs::{AtFlags, FileType, FlockOperation, Mode, OFlags};
use rustix::io::Errno;
use rustix::net::sockopt::socket_peercred;
use rustix::net::{AddressFamily, SocketAddrUnix, SocketFlags, SocketType};
use secrecy::SecretString;
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::Value;
use tokio::io::{AsyncWriteExt as _, BufReader};
use tokio::net::UnixStream;
use tokio::net::unix::OwnedWriteHalf;
use tokio::sync::mpsc;

use crate::service::HostService;

/// Maximum `sun_path` byte length enforced before binding (Linux `sockaddr_un.sun_path` is 108
/// bytes including NUL; Harutal requires a conservative `<= 104` byte path).
const MAX_SUN_PATH_BYTES: usize = 104;
const DEFAULT_IDLE_ACTOR_TTL: Duration = Duration::from_secs(30 * 60);
const ACCEPT_BACKLOG: i32 = 128;
const OUTBOUND_QUEUE_CAPACITY: usize = 64;

/// Configuration for [`HarutaldServer`].
#[derive(Debug, Clone)]
pub struct DaemonConfig {
    /// Explicit Unix domain socket path to bind.
    pub socket_path: PathBuf,
    /// Optional idle-unsubscribed session actor eviction TTL.
    pub idle_actor_ttl: Option<Duration>,
}

impl DaemonConfig {
    /// Creates a daemon configuration binding `socket_path` with the default idle eviction TTL.
    #[must_use]
    pub fn with_socket_path(socket_path: impl Into<PathBuf>) -> Self {
        Self {
            socket_path: socket_path.into(),
            idle_actor_ttl: Some(DEFAULT_IDLE_ACTOR_TTL),
        }
    }

    /// Resolves the default socket path from the ambient environment.
    ///
    /// # Errors
    ///
    /// Returns [`HostError::Internal`] when XDG roots cannot be resolved.
    pub fn from_env() -> Result<Self, HostError> {
        Ok(Self::with_socket_path(resolve_socket_path()?))
    }
}

/// Resolves the default `harutald` socket path:
/// `$XDG_RUNTIME_DIR/harutal/daemon.sock` when `$XDG_RUNTIME_DIR` is set, otherwise
/// `$XDG_STATE_HOME/harutal/run/daemon.sock` (never shared `/tmp`).
///
/// # Errors
///
/// Returns [`HostError::Internal`] when the home/state fallback cannot be resolved.
pub fn resolve_socket_path() -> Result<PathBuf, HostError> {
    let runtime_dir = std::env::var_os("XDG_RUNTIME_DIR")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .filter(|path| path.is_absolute());
    if let Some(runtime_dir) = runtime_dir {
        return Ok(runtime_dir.join("harutal").join("daemon.sock"));
    }
    let xdg = harutal_config::xdg::XdgRoots::from_env()
        .map_err(|error| HostError::Internal(format!("failed to resolve XDG roots: {error}")))?;
    Ok(xdg.state_dir().join("run").join("daemon.sock"))
}

struct SocketGuard {
    dir_fd: OwnedFd,
    socket_name: OsString,
    _lock_fd: OwnedFd,
}

impl Drop for SocketGuard {
    fn drop(&mut self) {
        let _ignored = rustix::fs::unlinkat(
            self.dir_fd.as_fd(),
            self.socket_name.as_os_str(),
            AtFlags::empty(),
        );
        // Dropping `_lock_fd` releases the `flock` after the socket has been unlinked.
    }
}

/// Live `harutald` Unix socket server owning its listener, lock, and cleanup guard.
pub struct HarutaldServer {
    service: Arc<HostService>,
    listener: tokio::net::UnixListener,
    socket_path: PathBuf,
    idle_actor_ttl: Option<Duration>,
    _guard: SocketGuard,
}

impl HarutaldServer {
    /// Validates the socket path, creates the `0700` directory, acquires `daemon.lock`, removes
    /// any UID-owned stale socket, binds `daemon.sock` with mode `0600`, and returns a ready
    /// server.
    ///
    /// # Errors
    ///
    /// Returns [`HostError::InvalidRequest`] for invalid/oversized socket paths, unsafe existing
    /// paths, or a held `daemon.lock`; [`HostError::Internal`] on filesystem or listener failures.
    pub fn bind(service: Arc<HostService>, config: DaemonConfig) -> Result<Self, HostError> {
        let socket_path = config.socket_path;
        validate_sun_path(&socket_path)?;
        let socket_name = socket_path
            .file_name()
            .ok_or_else(|| HostError::InvalidRequest("socket path must name a file".to_owned()))?
            .to_os_string();
        let dir_fd = open_socket_dir(&socket_path)?;
        let lock_fd = acquire_daemon_lock(&dir_fd)?;
        remove_stale_socket(&dir_fd, &socket_name)?;
        let guard = SocketGuard {
            dir_fd,
            socket_name,
            _lock_fd: lock_fd,
        };
        let listener = bind_socket(&guard.dir_fd, &socket_path, &guard.socket_name)?;
        Ok(Self {
            service,
            listener,
            socket_path,
            idle_actor_ttl: config.idle_actor_ttl,
            _guard: guard,
        })
    }

    /// Returns the bound socket path.
    #[must_use]
    pub fn socket_path(&self) -> &Path {
        &self.socket_path
    }

    /// Accepts client connections until `shutdown` resolves, then unlinks the socket and
    /// releases `daemon.lock` on drop.
    ///
    /// # Errors
    ///
    /// Returns [`HostError`] only for unrecoverable server-loop failures.
    pub async fn run(self, shutdown: impl Future<Output = ()> + Send) -> Result<(), HostError> {
        let Self {
            service,
            listener,
            idle_actor_ttl,
            _guard,
            socket_path: _socket_path,
        } = self;
        tokio::pin!(shutdown);
        let mut eviction_interval = idle_actor_ttl.map(|ttl| {
            let period = ttl.max(Duration::from_millis(100));
            let mut interval = tokio::time::interval(period);
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            interval
        });
        loop {
            let eviction_tick = async {
                match &mut eviction_interval {
                    Some(interval) => {
                        interval.tick().await;
                    }
                    None => std::future::pending::<()>().await,
                }
            };
            tokio::select! {
                () = &mut shutdown => break,
                accepted = listener.accept() => {
                    match accepted {
                        Ok((stream, _addr)) => {
                            if verify_peer(&stream).is_err() {
                                continue;
                            }
                            let service = Arc::clone(&service);
                            tokio::spawn(async move {
                                handle_connection(service, stream).await;
                            });
                        }
                        Err(_error) => {}
                    }
                }
                () = eviction_tick => {
                    if let Some(ttl) = idle_actor_ttl {
                        let _evicted = service.evict_idle_actors(ttl).await;
                    }
                }
            }
        }
        Ok(())
    }
}

fn validate_sun_path(path: &Path) -> Result<(), HostError> {
    let bytes = path.as_os_str().as_bytes();
    if bytes.contains(&0) {
        return Err(HostError::InvalidRequest(
            "socket path must not contain NUL bytes".to_owned(),
        ));
    }
    if bytes.len() > MAX_SUN_PATH_BYTES {
        return Err(HostError::InvalidRequest(format!(
            "socket path is {} bytes; Unix domain socket paths must be at most {MAX_SUN_PATH_BYTES} bytes",
            bytes.len()
        )));
    }
    Ok(())
}

fn create_private_dir_all(path: &Path) -> Result<(), HostError> {
    let mut missing = Vec::new();
    let mut current = Some(path);
    while let Some(dir) = current {
        if dir.as_os_str().is_empty() || dir.exists() {
            break;
        }
        missing.push(dir.to_path_buf());
        current = dir.parent();
    }
    for dir in missing.into_iter().rev() {
        match rustix::fs::mkdir(&dir, Mode::from_bits_truncate(0o700)) {
            Ok(()) | Err(Errno::EXIST) => {}
            Err(error) => {
                return Err(HostError::Internal(format!(
                    "failed to create socket directory {}: {error}",
                    dir.display()
                )));
            }
        }
    }
    Ok(())
}

fn open_socket_dir(socket_path: &Path) -> Result<OwnedFd, HostError> {
    let dir = socket_path.parent().ok_or_else(|| {
        HostError::InvalidRequest("socket path must include a parent directory".to_owned())
    })?;
    if dir.as_os_str().is_empty() {
        return Err(HostError::InvalidRequest(
            "socket path must be absolute or include a directory".to_owned(),
        ));
    }
    create_private_dir_all(dir)?;
    let dir_fd = rustix::fs::open(
        dir,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .map_err(|error| {
        HostError::Internal(format!(
            "failed to open socket directory {}: {error}",
            dir.display()
        ))
    })?;
    let stat = rustix::fs::fstat(&dir_fd).map_err(|error| {
        HostError::Internal(format!("failed to stat socket directory: {error}"))
    })?;
    let current_uid = rustix::process::getuid();
    if stat.st_uid != current_uid.as_raw() {
        return Err(HostError::InvalidRequest(format!(
            "socket directory {} is not owned by the current user",
            dir.display()
        )));
    }
    rustix::fs::fchmod(&dir_fd, Mode::from_bits_truncate(0o700)).map_err(|error| {
        HostError::Internal(format!("failed to chmod socket directory: {error}"))
    })?;
    Ok(dir_fd)
}

fn acquire_daemon_lock(dir_fd: &OwnedFd) -> Result<OwnedFd, HostError> {
    let lock_fd = rustix::fs::openat(
        dir_fd.as_fd(),
        "daemon.lock",
        OFlags::CREATE | OFlags::RDWR | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::from_bits_truncate(0o600),
    )
    .map_err(|error| HostError::Internal(format!("failed to open daemon.lock: {error}")))?;
    rustix::fs::flock(lock_fd.as_fd(), FlockOperation::NonBlockingLockExclusive).map_err(
        |error| {
            HostError::InvalidRequest(format!(
                "another harutald instance already holds daemon.lock: {error}"
            ))
        },
    )?;
    Ok(lock_fd)
}

fn remove_stale_socket(dir_fd: &OwnedFd, socket_name: &OsStr) -> Result<(), HostError> {
    let current_uid = rustix::process::getuid().as_raw();
    match rustix::fs::statat(dir_fd.as_fd(), socket_name, AtFlags::SYMLINK_NOFOLLOW) {
        Ok(stat) => {
            let file_type = FileType::from_raw_mode(stat.st_mode);
            if stat.st_uid != current_uid {
                return Err(HostError::InvalidRequest(
                    "existing daemon.sock is not owned by the current user".to_owned(),
                ));
            }
            if !file_type.is_socket() {
                return Err(HostError::InvalidRequest(
                    "existing daemon.sock is not a Unix domain socket".to_owned(),
                ));
            }
            rustix::fs::unlinkat(dir_fd.as_fd(), socket_name, AtFlags::empty()).map_err(
                |error| HostError::Internal(format!("failed to remove stale daemon.sock: {error}")),
            )?;
        }
        Err(Errno::NOENT) => {}
        Err(error) => {
            return Err(HostError::Internal(format!(
                "failed to inspect daemon.sock: {error}"
            )));
        }
    }
    Ok(())
}

fn bind_socket(
    dir_fd: &OwnedFd,
    socket_path: &Path,
    socket_name: &OsStr,
) -> Result<tokio::net::UnixListener, HostError> {
    let addr = SocketAddrUnix::new(socket_path)
        .map_err(|error| HostError::InvalidRequest(format!("invalid socket path: {error}")))?;
    let sock_fd = rustix::net::socket_with(
        AddressFamily::UNIX,
        SocketType::STREAM,
        SocketFlags::CLOEXEC | SocketFlags::NONBLOCK,
        None,
    )
    .map_err(|error| HostError::Internal(format!("failed to create Unix socket: {error}")))?;
    rustix::net::bind(&sock_fd, &addr)
        .map_err(|error| HostError::Internal(format!("failed to bind daemon.sock: {error}")))?;
    rustix::fs::chmodat(
        dir_fd.as_fd(),
        socket_name,
        Mode::from_bits_truncate(0o600),
        AtFlags::empty(),
    )
    .map_err(|error| HostError::Internal(format!("failed to chmod daemon.sock: {error}")))?;
    rustix::net::listen(&sock_fd, ACCEPT_BACKLOG).map_err(|error| {
        HostError::Internal(format!("failed to listen on daemon.sock: {error}"))
    })?;
    let std_listener: std::os::unix::net::UnixListener = sock_fd.into();
    std_listener
        .set_nonblocking(true)
        .map_err(|error| HostError::Internal(format!("failed to set nonblocking mode: {error}")))?;
    tokio::net::UnixListener::from_std(std_listener)
        .map_err(|error| HostError::Internal(format!("failed to register Unix listener: {error}")))
}

fn verify_peer(stream: &UnixStream) -> Result<(), HostError> {
    let credentials = socket_peercred(stream.as_fd()).map_err(|error| {
        HostError::Internal(format!("failed to read peer credentials: {error}"))
    })?;
    let current_uid = rustix::process::getuid();
    if credentials.uid != current_uid {
        return Err(HostError::InvalidRequest(
            "rejected Unix socket peer with mismatched UID".to_owned(),
        ));
    }
    Ok(())
}

enum Outbound {
    Response(JsonRpcResponse),
    Notification(JsonRpcNotification),
}

struct CommandWork {
    id: u64,
    method: String,
    params: Option<Value>,
}

struct SubscriptionHandle {
    session_id: SessionId,
    subscriber_id: u64,
    task: tokio::task::JoinHandle<()>,
}

async fn handle_connection(service: Arc<HostService>, stream: UnixStream) {
    let codec = Arc::new(BoundedNdjsonCodec::default());
    let (read_half, write_half) = stream.into_split();
    let (out_tx, out_rx) = mpsc::channel::<Outbound>(OUTBOUND_QUEUE_CAPACITY);
    let mut writer = tokio::spawn(writer_loop(write_half, out_rx, Arc::clone(&codec)));
    let (cmd_tx, cmd_rx) = mpsc::unbounded_channel::<CommandWork>();
    let subscriptions: Arc<Mutex<BTreeMap<u64, SubscriptionHandle>>> =
        Arc::new(Mutex::new(BTreeMap::new()));
    let mut worker = tokio::spawn(command_worker(
        Arc::clone(&service),
        cmd_rx,
        out_tx.clone(),
        Arc::clone(&codec),
        Arc::clone(&subscriptions),
    ));
    let mut reader = BufReader::new(read_half);
    loop {
        match codec.read_frame::<_, JsonRpcMessage>(&mut reader).await {
            Ok(Some(JsonRpcMessage::Request(req))) => {
                let priority = matches!(
                    req.method.as_str(),
                    "session.stop" | "models.cancel_refresh"
                );
                if priority {
                    let result = handle_priority(&service, &req.method, req.params).await;
                    if out_tx
                        .send(Outbound::Response(response_for(req.id, result)))
                        .await
                        .is_err()
                    {
                        break;
                    }
                } else if cmd_tx
                    .send(CommandWork {
                        id: req.id,
                        method: req.method,
                        params: req.params,
                    })
                    .is_err()
                {
                    break;
                }
            }
            Ok(Some(_)) => {}
            Ok(None) => break,
            Err(error) => {
                let _ignored = out_tx
                    .send(Outbound::Response(error_response(0, error)))
                    .await;
                break;
            }
        }
    }
    drop(cmd_tx);
    abort_subscriptions(&service, &subscriptions);
    if tokio::time::timeout(Duration::from_millis(500), &mut worker)
        .await
        .is_err()
    {
        worker.abort();
    }
    abort_subscriptions(&service, &subscriptions);
    drop(out_tx);
    if tokio::time::timeout(Duration::from_millis(500), &mut writer)
        .await
        .is_err()
    {
        writer.abort();
    }
}

fn abort_subscriptions(
    service: &HostService,
    subscriptions: &Arc<Mutex<BTreeMap<u64, SubscriptionHandle>>>,
) {
    let mut map = lock_unpoison(subscriptions);
    for (_id, handle) in std::mem::take(&mut *map) {
        service.unsubscribe_subscription(handle.session_id, handle.subscriber_id);
        handle.task.abort();
    }
}

async fn writer_loop(
    mut write_half: OwnedWriteHalf,
    mut out_rx: mpsc::Receiver<Outbound>,
    codec: Arc<BoundedNdjsonCodec>,
) {
    while let Some(outbound) = out_rx.recv().await {
        let result = match &outbound {
            Outbound::Response(response) => codec.write_frame(&mut write_half, response).await,
            Outbound::Notification(notification) => {
                codec.write_frame(&mut write_half, notification).await
            }
        };
        if result.is_err() {
            break;
        }
    }
    let _ignored = write_half.shutdown().await;
}

async fn command_worker(
    service: Arc<HostService>,
    mut cmd_rx: mpsc::UnboundedReceiver<CommandWork>,
    out_tx: mpsc::Sender<Outbound>,
    codec: Arc<BoundedNdjsonCodec>,
    subscriptions: Arc<Mutex<BTreeMap<u64, SubscriptionHandle>>>,
) {
    while let Some(work) = cmd_rx.recv().await {
        match work.method.as_str() {
            "session.subscribe" => {
                handle_subscribe(&service, work, &out_tx, &subscriptions).await;
            }
            "session.unsubscribe" => {
                let result = match parse_params::<SessionIdParams>(work.params) {
                    Ok(params) => {
                        remove_session_subscriptions(&service, &subscriptions, params.session_id);
                        Ok(Value::Null)
                    }
                    Err(error) => Err(error),
                };
                if out_tx
                    .send(Outbound::Response(response_for(work.id, result)))
                    .await
                    .is_err()
                {
                    break;
                }
            }
            _ => {
                let result = dispatch_request(&service, &work.method, work.params).await;
                if work.method == "host.handshake"
                    && let Ok(value) = &result
                    && let Ok(caps) = serde_json::from_value::<HostCapabilities>(value.clone())
                {
                    let _effective = codec.set_max_frame_bytes(caps.max_frame_bytes);
                }
                if out_tx
                    .send(Outbound::Response(response_for(work.id, result)))
                    .await
                    .is_err()
                {
                    break;
                }
            }
        }
    }
    abort_subscriptions(&service, &subscriptions);
}

fn remove_session_subscriptions(
    service: &HostService,
    subscriptions: &Arc<Mutex<BTreeMap<u64, SubscriptionHandle>>>,
    session_id: SessionId,
) {
    let mut map = lock_unpoison(subscriptions);
    let ids: Vec<u64> = map
        .iter()
        .filter(|(_id, handle)| handle.session_id == session_id)
        .map(|(id, _handle)| *id)
        .collect();
    for id in ids {
        if let Some(handle) = map.remove(&id) {
            service.unsubscribe_subscription(handle.session_id, handle.subscriber_id);
            handle.task.abort();
        }
    }
}

async fn handle_subscribe(
    service: &Arc<HostService>,
    work: CommandWork,
    out_tx: &mpsc::Sender<Outbound>,
    subscriptions: &Arc<Mutex<BTreeMap<u64, SubscriptionHandle>>>,
) {
    let parsed = parse_params::<SubscribeWireRequest>(work.params);
    let wire = match parsed {
        Ok(wire) => wire,
        Err(error) => {
            let _ignored = out_tx
                .send(Outbound::Response(error_response(work.id, error)))
                .await;
            return;
        }
    };
    let session_id = wire.request.session_id;
    match service.subscribe_session_managed(wire.request).await {
        Ok((ack, rx, subscriber_id)) => match to_value(ack) {
            Ok(value) => {
                if out_tx
                    .send(Outbound::Response(ok_response(work.id, value)))
                    .await
                    .is_err()
                {
                    return;
                }
                let task = tokio::spawn(forward_subscription(
                    out_tx.clone(),
                    wire.subscription_id,
                    rx,
                ));
                lock_unpoison(subscriptions).insert(
                    wire.subscription_id,
                    SubscriptionHandle {
                        session_id,
                        subscriber_id,
                        task,
                    },
                );
            }
            Err(error) => {
                let _ignored = out_tx
                    .send(Outbound::Response(error_response(work.id, error)))
                    .await;
            }
        },
        Err(error) => {
            let _ignored = out_tx
                .send(Outbound::Response(error_response(work.id, error)))
                .await;
        }
    }
}

async fn forward_subscription(
    out_tx: mpsc::Sender<Outbound>,
    subscription_id: u64,
    mut rx: mpsc::Receiver<HostEvent>,
) {
    while let Some(event) = rx.recv().await {
        let params = serde_json::json!({
            "subscription_id": subscription_id,
            "event": event,
        });
        let notification = JsonRpcNotification {
            jsonrpc: "2.0".to_owned(),
            method: "host.event".to_owned(),
            params: Some(params),
        };
        if out_tx
            .send(Outbound::Notification(notification))
            .await
            .is_err()
        {
            break;
        }
    }
}

async fn handle_priority(
    service: &Arc<HostService>,
    method: &str,
    params: Option<Value>,
) -> Result<Value, HostError> {
    match method {
        "session.stop" => {
            let params: SessionIdParams = parse_params(params)?;
            service.stop_session(params.session_id).await?;
            Ok(Value::Null)
        }
        "models.cancel_refresh" => {
            let params: ProviderGenerationParams = parse_params(params)?;
            service.cancel_model_refresh(params.provider_id, params.generation);
            Ok(Value::Null)
        }
        other => Err(HostError::InvalidRequest(format!(
            "unknown priority RPC method `{other}`"
        ))),
    }
}

async fn dispatch_request(
    service: &Arc<HostService>,
    method: &str,
    params: Option<Value>,
) -> Result<Value, HostError> {
    match method {
        "host.handshake" => {
            let req: HandshakeRequest = parse_params(params)?;
            let caps = service.handshake(&req)?;
            to_value(caps)
        }
        "workspace.open" => {
            let params: PathParams = parse_params(params)?;
            let items = service.open_workspace(params.path).await?;
            to_value(items)
        }
        "session.create" => {
            let params: WorkspaceParams = parse_params(params)?;
            let item = service.create_session(params.workspace)?;
            to_value(item)
        }
        "session.delete" => {
            let params: SessionIdParams = parse_params(params)?;
            service.delete_session(params.session_id).await?;
            Ok(Value::Null)
        }
        "session.rename" => {
            let params: RenameParams = parse_params(params)?;
            service
                .rename_session(params.session_id, params.title)
                .await?;
            Ok(Value::Null)
        }
        "session.repair" => {
            let params: SessionIdParams = parse_params(params)?;
            let report = service.repair_session(params.session_id).await?;
            to_value(report)
        }
        "session.send_message" => {
            let req: SendMessageRequest = parse_params(params)?;
            let ack = service.send_message(req).await?;
            to_value(ack)
        }
        "session.decide_approval" => {
            let params: DecideApprovalParams = parse_params(params)?;
            service
                .decide_approval(params.session_id, params.approval_id, params.decision)
                .await?;
            Ok(Value::Null)
        }
        "session.full_compaction" => {
            let params: SessionIdParams = parse_params(params)?;
            service.full_compaction(params.session_id).await?;
            Ok(Value::Null)
        }
        "session.export" => {
            let req: ExportSessionRequest = parse_params(params)?;
            let response = service.export_session(&req).await?;
            to_value(response)
        }
        "blob.put_chunk" => {
            let req: BlobPutChunkRequest = parse_params(params)?;
            let ack = service.put_blob_chunk(&req)?;
            to_value(ack)
        }
        "blob.get_chunk" => {
            let req: BlobGetChunkRequest = parse_params(params)?;
            let chunk = service.get_blob_chunk(req).await?;
            to_value(chunk)
        }
        "source.fetch_page" => {
            let req: SourcePageRequest = parse_params(params)?;
            let page = service.fetch_source_page(&req)?;
            to_value(page)
        }
        "config.get" => {
            let view = service.get_config()?;
            to_value(view)
        }
        "config.apply_edit" => {
            let req: ConfigEditRequest = parse_params(params)?;
            let outcome = service.apply_config_edit(&req)?;
            to_value(outcome)
        }
        "config.save_credential" => {
            let params: SaveCredentialParams = parse_params(params)?;
            let secret = SecretString::from(params.secret);
            let status = service.save_credential(&params.provider_id, &secret)?;
            to_value(status)
        }
        "config.delete_credential" => {
            let params: ProviderIdParams = parse_params(params)?;
            let status = service.delete_credential(&params.provider_id)?;
            to_value(status)
        }
        "models.refresh" => {
            let params: ProviderGenerationParams = parse_params(params)?;
            service.refresh_models(params.provider_id, params.generation)?;
            Ok(Value::Null)
        }
        "host.about_info" => {
            let params: AboutInfoParams = parse_params(params)?;
            let info = service.about_info(params.workspace).await?;
            to_value(info)
        }
        "workspace.trust_status" => {
            let params: WorkspaceParams = parse_params(params)?;
            let status = service.workspace_trust_status(params.workspace)?;
            to_value(status)
        }
        "workspace.set_trust" => {
            let params: WorkspaceTrustParams = parse_params(params)?;
            let status = service.workspace_set_trust(params.workspace, params.trusted)?;
            to_value(status)
        }
        "skills.list" => {
            let params: OptionalWorkspaceParams = parse_params(params)?;
            let view = service.skills_list(params.workspace)?;
            to_value(view)
        }
        "skills.reload" => {
            let params: OptionalWorkspaceParams = parse_params(params)?;
            let view = service.skills_reload(params.workspace)?;
            to_value(view)
        }
        "skills.set_status" => {
            let params: SkillStatusParams = parse_params(params)?;
            let view = service.skills_set_status(params.name, params.scope, params.status)?;
            to_value(view)
        }
        "skills.move_to_trash" => {
            let params: SkillScopeWorkspaceParams = parse_params(params)?;
            let entry =
                service.skills_move_to_trash(params.name, params.scope, params.workspace)?;
            to_value(entry)
        }
        "skills.trash_list" => {
            let entries = service.skills_trash_list()?;
            to_value(entries)
        }
        "skills.trash_restore" => {
            let params: TrashRestoreParams = parse_params(params)?;
            let view = service.skills_trash_restore(params.trash_id, params.workspace)?;
            to_value(view)
        }
        "skills.trash_delete" => {
            let params: TrashIdParams = parse_params(params)?;
            service.skills_trash_delete(params.trash_id)?;
            Ok(Value::Null)
        }
        "skills.suggestions_list" => {
            let params: OptionalSessionParams = parse_params(params)?;
            let items = service.skills_suggestions_list(params.session_id)?;
            to_value(items)
        }
        "skills.suggestion_update" => {
            let params: SuggestionUpdateParams = parse_params(params)?;
            let item =
                service.skills_suggestion_update(params.id, params.name, params.description)?;
            to_value(item)
        }
        "skills.suggestion_reject" => {
            let params: SuggestionIdParams = parse_params(params)?;
            service.skills_suggestion_reject(params.id)?;
            Ok(Value::Null)
        }
        "skills.suggestion_preview_block" => {
            let params: SuggestionBlockParams = parse_params(params)?;
            let excerpt = service.skills_suggestion_preview_block(params.id, params.block_id)?;
            to_value(excerpt)
        }
        "skills.suggestion_launch_handoff" => {
            let params: SuggestionHandoffParams = parse_params(params)?;
            let item = service
                .skills_suggestion_launch_handoff(params.id, params.scope, params.workspace)
                .await?;
            to_value(item)
        }
        "skills.repos_list" => {
            let repos = service.skills_repos_list()?;
            to_value(repos)
        }
        "skills.repo_add" => {
            let params: RepoAddParams = parse_params(params)?;
            let repo = service.skills_repo_add(params.url, params.label)?;
            to_value(repo)
        }
        "skills.repo_remove" => {
            let params: RepoIdParams = parse_params(params)?;
            service.skills_repo_remove(params.repo_id)?;
            Ok(Value::Null)
        }
        "skills.repos_check_updates" => {
            let params: OptionalRepoIdParams = parse_params(params)?;
            let repos = service.skills_repos_check_updates(params.repo_id)?;
            to_value(repos)
        }
        "skills.repo_install" => {
            let params: RepoInstallParams = parse_params(params)?;
            let summary = service.skills_repo_install(
                params.repo_id,
                params.skill_name,
                params.scope,
                params.workspace,
            )?;
            to_value(summary)
        }
        "skills.preview" => {
            let params: SkillsPreviewParams = parse_params(params)?;
            let preview = service.skills_preview(params.target)?;
            to_value(preview)
        }
        "warnings.app_diagnostics" => {
            let params: OptionalWorkspaceParams = parse_params(params)?;
            let warnings = service.warnings_app_diagnostics(params.workspace)?;
            to_value(warnings)
        }
        other => Err(HostError::InvalidRequest(format!(
            "unknown RPC method `{other}`"
        ))),
    }
}

fn parse_params<T: DeserializeOwned>(params: Option<Value>) -> Result<T, HostError> {
    let value = params.unwrap_or_else(|| Value::Object(serde_json::Map::new()));
    serde_json::from_value(value)
        .map_err(|error| HostError::InvalidRequest(format!("invalid RPC params: {error}")))
}

fn to_value<T: Serialize>(value: T) -> Result<Value, HostError> {
    serde_json::to_value(value)
        .map_err(|error| HostError::Internal(format!("RPC result serialization failed: {error}")))
}

fn ok_response(id: u64, result: Value) -> JsonRpcResponse {
    JsonRpcResponse {
        jsonrpc: "2.0".to_owned(),
        id,
        result: Some(result),
        error: None,
    }
}

fn error_response(id: u64, error: HostError) -> JsonRpcResponse {
    let code = error.json_rpc_code();
    let message = error.to_string();
    JsonRpcResponse {
        jsonrpc: "2.0".to_owned(),
        id,
        result: None,
        error: Some(JsonRpcErrorObject {
            code,
            message,
            data: Some(error),
        }),
    }
}

fn response_for(id: u64, result: Result<Value, HostError>) -> JsonRpcResponse {
    match result {
        Ok(value) => ok_response(id, value),
        Err(error) => error_response(id, error),
    }
}

fn lock_unpoison<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

#[derive(Debug, serde::Deserialize)]
struct PathParams {
    path: PathBuf,
}

#[derive(Debug, serde::Deserialize)]
struct WorkspaceParams {
    workspace: PathBuf,
}

#[derive(Debug, serde::Deserialize)]
struct SessionIdParams {
    session_id: SessionId,
}

#[derive(Debug, serde::Deserialize)]
struct RenameParams {
    session_id: SessionId,
    title: String,
}

#[derive(Debug, serde::Deserialize)]
struct DecideApprovalParams {
    session_id: SessionId,
    approval_id: ApprovalId,
    decision: ApprovalDecision,
}

#[derive(Debug, serde::Deserialize)]
struct ProviderIdParams {
    provider_id: ProviderId,
}

#[derive(Debug, serde::Deserialize)]
struct ProviderGenerationParams {
    provider_id: ProviderId,
    generation: u64,
}

#[derive(Debug, serde::Deserialize)]
struct AboutInfoParams {
    #[serde(default)]
    workspace: Option<PathBuf>,
}

#[derive(Debug, serde::Deserialize)]
struct SaveCredentialParams {
    provider_id: ProviderId,
    secret: String,
}

#[derive(Debug, serde::Deserialize)]
struct WorkspaceTrustParams {
    workspace: PathBuf,
    trusted: bool,
}

#[derive(Debug, serde::Deserialize)]
struct OptionalWorkspaceParams {
    #[serde(default)]
    workspace: Option<PathBuf>,
}

#[derive(Debug, serde::Deserialize)]
struct SkillStatusParams {
    name: SkillName,
    scope: SkillScope,
    status: SkillStatus,
}

#[derive(Debug, serde::Deserialize)]
struct SkillScopeWorkspaceParams {
    name: SkillName,
    scope: SkillScope,
    #[serde(default)]
    workspace: Option<PathBuf>,
}

#[derive(Debug, serde::Deserialize)]
struct TrashRestoreParams {
    trash_id: SkillTrashId,
    #[serde(default)]
    workspace: Option<PathBuf>,
}

#[derive(Debug, serde::Deserialize)]
struct TrashIdParams {
    trash_id: SkillTrashId,
}

#[derive(Debug, serde::Deserialize)]
struct OptionalSessionParams {
    #[serde(default)]
    session_id: Option<SessionId>,
}

#[derive(Debug, serde::Deserialize)]
struct SuggestionUpdateParams {
    id: SkillSuggestionId,
    name: SkillName,
    description: String,
}

#[derive(Debug, serde::Deserialize)]
struct SuggestionIdParams {
    id: SkillSuggestionId,
}

#[derive(Debug, serde::Deserialize)]
struct SuggestionBlockParams {
    id: SkillSuggestionId,
    block_id: BlockId,
}

#[derive(Debug, serde::Deserialize)]
struct SuggestionHandoffParams {
    id: SkillSuggestionId,
    scope: SkillScope,
    #[serde(default)]
    workspace: Option<PathBuf>,
}

#[derive(Debug, serde::Deserialize)]
struct RepoAddParams {
    url: String,
    #[serde(default)]
    label: Option<String>,
}

#[derive(Debug, serde::Deserialize)]
struct RepoIdParams {
    repo_id: String,
}

#[derive(Debug, serde::Deserialize)]
struct OptionalRepoIdParams {
    #[serde(default)]
    repo_id: Option<String>,
}

#[derive(Debug, serde::Deserialize)]
struct RepoInstallParams {
    repo_id: String,
    skill_name: SkillName,
    scope: SkillScope,
    #[serde(default)]
    workspace: Option<PathBuf>,
}

#[derive(Debug, serde::Deserialize)]
struct SkillsPreviewParams {
    target: SkillPreviewTarget,
}

#[derive(Debug, serde::Deserialize)]
struct SubscribeWireRequest {
    subscription_id: u64,
    #[serde(flatten)]
    request: SubscribeRequest,
}
