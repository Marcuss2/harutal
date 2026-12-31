//! Focused unit tests for ADR 0049 Phase 2b board filters, peer roster, tree usage, and budgets.

use std::collections::VecDeque;
use std::task::{Context, Poll};

use harutal_config::credentials::CredentialRef;
use harutal_config::schema::{ModelConfig, ProviderConfig, ResponseState};
use harutal_core::SecretString;
use harutal_core::events::ResetReason;
use harutal_core::ids::{ApiProtocol, BaseUrl, ModelId, ProviderId, RequestId};
use harutal_core::llm::{
    DiscoveredModel, EventStream, GenerateRequest, ModelCapabilities, ModelDiscoveryRequest,
    ProviderError, StreamEvent,
};
use harutal_core::redactor::SecretRedactor;
use harutal_core::subagent::{BoardParticipation, SubagentRole};
use harutal_core::tools::{RunOutcome, RunSpec};
use harutal_core::traits::{BindingHost, BlobReader, CodeRuntime};
use harutal_runtime::worker::PauseGuard;

use super::*;
use crate::protocol::{SessionCommand, SessionCommandHandler as _, SessionStatus, UiEvent};
use crate::redact::shared_redactor;
use crate::tools::child_driver::{ChildDriverSetup, spawn_child_driver};

fn test_config(cap: Option<NonZeroU64>) -> ConfigV1 {
    let provider_id = ProviderId::try_new("mock").unwrap();
    let model_id = ModelId::try_new("mock-model").unwrap();
    let provider = ProviderConfig {
        display_name: "Mock".to_owned(),
        base_url: BaseUrl::parse("http://127.0.0.1:9/v1/").unwrap(),
        api: ApiProtocol::Responses,
        response_state: ResponseState::Stateless,
        credential: CredentialRef::parse("credential:mock").unwrap(),
        timeout_ms: 5_000,
        max_retries: 0,
        prompt_cache_key: false,
        models: BTreeMap::from([(model_id.clone(), ModelConfig::default())]),
    };
    let mut config = ConfigV1::default();
    config.agent.provider = provider_id.clone();
    config.agent.model = Some(model_id);
    config.providers.insert(provider_id, provider);
    config.limits.subagent_tree_max_tokens = cap;
    config
}

struct EmptyStream;

impl EventStream for EmptyStream {
    fn poll_next(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Option<StreamEvent>> {
        Poll::Ready(None)
    }
}

struct CountingLlm {
    calls: Arc<std::sync::atomic::AtomicUsize>,
}

impl LlmClient for CountingLlm {
    fn stream(
        &self,
        _request: GenerateRequest,
        _blobs: &dyn BlobReader,
        _cancel: CancelToken,
    ) -> Pin<Box<dyn EventStream>> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Box::pin(EmptyStream)
    }

    fn discover_models(
        &self,
        _request: &ModelDiscoveryRequest,
        _cancel: CancelToken,
    ) -> Pin<Box<dyn Future<Output = Result<Vec<DiscoveredModel>, ProviderError>> + Send>> {
        Box::pin(async { Ok(Vec::new()) })
    }
}

struct NullRuntime;

impl CodeRuntime for NullRuntime {
    fn run<'a>(
        &'a self,
        _spec: RunSpec,
        _bindings: &'a dyn BindingHost,
        _cancel: CancelToken,
    ) -> Pin<Box<dyn Future<Output = RunOutcome> + Send + 'a>> {
        Box::pin(async {
            panic!("NullRuntime::run must not be called in budget/filter unit tests")
        })
    }

    fn reset(&self, _session_id: SessionId, _reason: ResetReason) {}
}

struct StaticResolver;

impl ProviderResolver for StaticResolver {
    fn credential(&self, _provider: &ProviderId) -> Result<SecretString, ProviderError> {
        Ok(SecretString::from("test-secret"))
    }

    fn capabilities(&self, _provider: &ProviderId, _model: &ModelId) -> ModelCapabilities {
        ModelCapabilities::conservative_fallback()
    }

    fn max_retries(&self, _provider: &ProviderId) -> u32 {
        0
    }
}

struct NoopClock;

impl ProgramClockPause for NoopClock {
    fn pause_program_clock(&self, _session_id: SessionId) -> Option<PauseGuard> {
        None
    }
}

fn lineage(
    name: &str,
    root_id: SessionId,
    parent_id: SessionId,
    board: BoardParticipation,
    role: Option<&str>,
) -> SubagentLineage {
    SubagentLineage {
        root_session_id: root_id,
        parent_session_id: parent_id,
        depth: SubagentDepth::new(NonZeroU32::MIN),
        name: SubagentName::try_new(name).unwrap(),
        role: role.map(|raw| SubagentRole::try_new(raw).unwrap()),
        workspace: SubagentWorkspace::Inherit,
        board,
    }
}

fn append_usage(log: &JsonlLog, input: u64, output: u64, salt: u128) -> UsageStats {
    let usage = UsageStats {
        input_tokens: input,
        output_tokens: output,
        reasoning_tokens: Some(3),
        cached_input_tokens: Some(4),
    };
    let sink = SessionEventSink::new(log.clone());
    sink.append_batch(&[SessionEvent::Usage {
        request_id: RequestId::from_u128(salt),
        attempt: NonZeroU32::MIN,
        input_tokens: usage.input_tokens,
        output_tokens: usage.output_tokens,
        reasoning_tokens: usage.reasoning_tokens,
        cached_input_tokens: usage.cached_input_tokens,
    }])
    .unwrap();
    usage
}

struct BoardFixture {
    _temp: tempfile::TempDir,
    xdg: XdgRoots,
    workspace: PathBuf,
    root_id: SessionId,
    root_log: JsonlLog,
    root_sink: Arc<dyn EventSink>,
    tree: Arc<SubagentTreeState>,
    config: ConfigV1,
    llm_calls: Arc<std::sync::atomic::AtomicUsize>,
    parent_approvals: Arc<ActorApprovals>,
}

impl BoardFixture {
    fn new(cap: Option<NonZeroU64>) -> Self {
        let temp = tempfile::tempdir().unwrap();
        let xdg = XdgRoots::for_home(temp.path()).unwrap();
        let workspace = temp.path().join("workspace");
        std::fs::create_dir_all(&workspace).unwrap();
        let root_id = SessionId::from_u128(1);
        let root_dir = SessionDir::for_session(&xdg.sessions_dir(), &root_id);
        root_dir.ensure_layout().unwrap();
        let root_log = JsonlLog::for_session(&root_dir);
        root_log
            .create(&SessionHeader::new(
                root_id,
                Timestamp::now(),
                workspace.clone(),
                env!("CARGO_PKG_VERSION"),
            ))
            .unwrap();
        let root_sink: Arc<dyn EventSink> = Arc::new(SessionEventSink::new(root_log.clone()));
        let tree = Arc::new(SubagentTreeState::new(
            root_id,
            workspace.clone(),
            xdg.sessions_dir(),
        ));
        tree.set_root_sink(Arc::clone(&root_sink));
        tree.set_tree_max_tokens(cap);
        let config = test_config(cap);
        let parent_approvals = Arc::new(ActorApprovals::new(
            Arc::new(Mutex::new(VecDeque::new())),
            None,
        ));
        Self {
            _temp: temp,
            xdg,
            workspace,
            root_id,
            root_log,
            root_sink,
            tree,
            config,
            llm_calls: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            parent_approvals,
        }
    }

    fn orchestrator(
        &self,
        session_id: SessionId,
        lineage: Option<SubagentLineage>,
    ) -> SubagentOrchestrator {
        let blobs_dir = SessionDir::for_session(&self.xdg.sessions_dir(), &session_id);
        let blobs = Arc::new(BlobStore::with_limits(
            blobs_dir,
            BlobLimits {
                max_image_bytes: self.config.limits.max_image_bytes,
                max_pixels: BlobLimits::default().max_pixels,
            },
        ));
        SubagentOrchestrator::new(SubagentOrchestratorConfig {
            session_id,
            lineage,
            workspace: self.workspace.clone(),
            cargo_target_dir: None,
            rustc_wrapper: None,
            xdg: self.xdg.clone(),
            config: self.config.clone(),
            worker_binary: PathBuf::from("unused-worker"),
            resolver: Arc::new(StaticResolver),
            llm: Arc::new(CountingLlm {
                calls: Arc::clone(&self.llm_calls),
            }),
            runtime: Arc::new(NullRuntime),
            clock: Arc::new(NoopClock),
            sink: Arc::clone(&self.root_sink),
            log: self.root_log.clone(),
            blobs,
            redactor: shared_redactor(SecretRedactor::empty()),
            tree: Arc::clone(&self.tree),
            parent_approvals: Arc::clone(&self.parent_approvals),
            result_slot: Arc::new(Mutex::new(None)),
            child_observer: None,
        })
    }

    fn add_live_child(&self, child_lineage: &SubagentLineage) -> SessionId {
        let session_id = match child_lineage.name.as_ref() {
            "alpha" => SessionId::from_u128(11),
            "beta" => SessionId::from_u128(12),
            "zeta" => SessionId::from_u128(14),
            other => SessionId::from_u128(hash_seed(other)),
        };
        let (endpoint, _wake_rx) = self.tree.register_endpoint(session_id);
        let (command_tx, _command_rx) = mpsc::unbounded_channel();
        let live = Arc::new(LiveChild {
            session_id,
            lineage: child_lineage.clone(),
            workspace_path: self.workspace.clone(),
            endpoint,
            cancel: Mutex::new(CancelToken::new()),
            state: Mutex::new(LiveChildState {
                running: false,
                last_settled: None,
            }),
            command_tx,
        });
        self.tree.register_live_child(&live);
        lock(&self.tree.known_children).insert(
            session_id,
            KnownChild {
                lineage: child_lineage.clone(),
                workspace_path: self.workspace.clone(),
                cargo_target_dir: None,
                rustc_wrapper: None,
            },
        );
        session_id
    }

    fn post(
        &self,
        session_id: SessionId,
        lineage: Option<SubagentLineage>,
        body: &str,
        reply_to: Option<SwarmPostId>,
    ) -> SwarmPostOutput {
        let orch = self.orchestrator(session_id, lineage);
        orch.execute_swarm_post(
            &SwarmPostArgs {
                body: body.to_owned(),
                reply_to,
            },
            &CancelToken::new(),
        )
        .unwrap()
    }
}

fn hash_seed(text: &str) -> u128 {
    text.bytes().fold(100_u128, |acc, b| {
        acc.wrapping_mul(31).wrapping_add(u128::from(b))
    })
}

fn post_ids(out: &SwarmReadOutput) -> Vec<SwarmPostId> {
    out.posts.iter().map(|p| p.post_id).collect()
}

#[test]
fn inbound_board_post_formats_reply_to_field() {
    let items = [
        InboundItem::BoardPost {
            seq: Seq(1),
            post_id: SwarmPostId::from_u128(5),
            author: SwarmAuthor::Lead,
            body: "a".to_owned(),
            mentions: Vec::new(),
            reply_to: None,
        },
        InboundItem::BoardPost {
            seq: Seq(2),
            post_id: SwarmPostId::from_u128(6),
            author: SwarmAuthor::Lead,
            body: "b".to_owned(),
            mentions: Vec::new(),
            reply_to: Some(SwarmPostId::from_u128(5)),
        },
    ];
    let rendered = crate::swarm::format_inbound_batch(&items);
    assert!(rendered.contains("reply_to=none"), "{rendered}");
    assert!(
        rendered.contains(&format!("reply_to={}", SwarmPostId::from_u128(5))),
        "{rendered}"
    );
}

#[test]
fn descriptors_generate_phase2b_sdk_declarations() {
    let sdk = harutal_runtime::generate_sdk(&descriptors());
    for needle in [
        "role: str | None = None",
        "role: NotRequired[str | None]",
        "reply_to: str | None = None",
        "for_me: bool | None = None",
        "tree_usage: Any",
        "per-child `usage`",
    ] {
        assert!(sdk.source.contains(needle), "SDK missing `{needle}`");
    }
}

#[test]
fn board_reply_to_for_me_and_permission_matrix() {
    let fx = BoardFixture::new(None);
    let alpha_lineage = lineage(
        "alpha",
        fx.root_id,
        fx.root_id,
        BoardParticipation::Joined,
        Some("core"),
    );
    let beta_lineage = lineage(
        "beta",
        fx.root_id,
        fx.root_id,
        BoardParticipation::Joined,
        None,
    );
    let gamma_lineage = lineage(
        "gamma",
        fx.root_id,
        fx.root_id,
        BoardParticipation::Isolated,
        None,
    );
    let alpha_id = fx.add_live_child(&alpha_lineage);
    let beta_id = fx.add_live_child(&beta_lineage);

    let lead_orch = fx.orchestrator(fx.root_id, None);
    let alpha_orch = fx.orchestrator(alpha_id, Some(alpha_lineage.clone()));
    let gamma_orch = fx.orchestrator(SessionId::from_u128(13), Some(gamma_lineage));

    let p1 = fx.post(fx.root_id, None, "lead root", None).post_id;
    let p2 = fx
        .post(alpha_id, Some(alpha_lineage.clone()), "alpha post", None)
        .post_id;
    fx.post(beta_id, Some(beta_lineage.clone()), "beta unrelated", None);
    let p4 = fx
        .post(beta_id, Some(beta_lineage.clone()), "hello @alpha", None)
        .post_id;
    let p5 = fx
        .post(beta_id, Some(beta_lineage.clone()), "@all ping", None)
        .post_id;
    let p6 = fx
        .post(
            beta_id,
            Some(beta_lineage.clone()),
            "beta replies to alpha post",
            Some(p2),
        )
        .post_id;
    let p7 = fx
        .post(
            beta_id,
            Some(beta_lineage.clone()),
            "beta thread root",
            None,
        )
        .post_id;
    fx.post(
        beta_id,
        Some(beta_lineage.clone()),
        "beta reply to beta root",
        Some(p7),
    );
    let p9 = fx
        .post(alpha_id, Some(alpha_lineage.clone()), "@lead ping", None)
        .post_id;
    let p10 = fx
        .post(fx.root_id, None, "lead reply to alpha", Some(p2))
        .post_id;
    let p11 = fx
        .post(
            beta_id,
            Some(beta_lineage.clone()),
            "nested reply",
            Some(p6),
        )
        .post_id;
    let l_reply_p1 = fx
        .post(
            beta_id,
            Some(beta_lineage.clone()),
            "beta reply to lead root",
            Some(p1),
        )
        .post_id;

    let alpha_for_me = alpha_orch
        .execute_swarm_read(SwarmReadArgs {
            for_me: true,
            ..SwarmReadArgs::default()
        })
        .unwrap();
    assert_eq!(
        post_ids(&alpha_for_me),
        vec![p2, p4, p5, p6, p9, p10],
        "alpha for_me includes own posts, @alpha, @all, direct replies to alpha posts, and excludes transitive/other replies"
    );

    let lead_for_me = lead_orch
        .execute_swarm_read(SwarmReadArgs {
            for_me: true,
            ..SwarmReadArgs::default()
        })
        .unwrap();
    assert_eq!(
        post_ids(&lead_for_me),
        vec![p1, p5, p9, p10, l_reply_p1],
        "lead for_me includes lead posts, @lead/@all mentions, and direct replies to lead posts"
    );

    let thread_p2 = lead_orch
        .execute_swarm_read(SwarmReadArgs {
            reply_to: Some(p2),
            ..SwarmReadArgs::default()
        })
        .unwrap();
    assert_eq!(post_ids(&thread_p2), vec![p2, p6, p10, p11]);
    assert!(
        thread_p2.posts.windows(2).all(|w| w[0].seq < w[1].seq),
        "thread ordered by seq"
    );
    assert_eq!(thread_p2.posts[1].reply_to, Some(p2));
    assert_eq!(thread_p2.posts[0].reply_to, None);

    let sub_thread = lead_orch
        .execute_swarm_read(SwarmReadArgs {
            reply_to: Some(p6),
            ..SwarmReadArgs::default()
        })
        .unwrap();
    assert_eq!(
        post_ids(&sub_thread),
        vec![p6, p11],
        "target plus nested replies only"
    );

    let unknown = lead_orch
        .execute_swarm_read(SwarmReadArgs {
            reply_to: Some(SwarmPostId::from_u128(999_999)),
            for_me: true,
            ..SwarmReadArgs::default()
        })
        .unwrap();
    assert!(
        unknown.posts.is_empty(),
        "unknown reply_to returns empty list"
    );

    let since = thread_p2.posts[1].seq;
    let composed = alpha_orch
        .execute_swarm_read(SwarmReadArgs {
            reply_to: Some(p2),
            for_me: true,
            since_seq: Some(since),
            limit: NonZeroU32::new(1),
        })
        .unwrap();
    assert_eq!(
        post_ids(&composed),
        vec![p10],
        "filters compose and take earliest limit"
    );

    let before_count = lead_orch
        .execute_swarm_read(SwarmReadArgs {
            limit: NonZeroU32::new(200),
            ..SwarmReadArgs::default()
        })
        .unwrap()
        .posts
        .len();
    let err = alpha_orch
        .execute_swarm_post(
            &SwarmPostArgs {
                body: "bad reply".to_owned(),
                reply_to: Some(SwarmPostId::from_u128(777_777)),
            },
            &CancelToken::new(),
        )
        .unwrap_err();
    assert!(
        matches!(err, ToolError::Validation { .. }),
        "unknown reply_to must be VALIDATION: {err}"
    );
    assert!(
        err.to_string().contains("reply_to"),
        "message names reply_to: {err}"
    );
    let after_count = lead_orch
        .execute_swarm_read(SwarmReadArgs {
            limit: NonZeroU32::new(200),
            ..SwarmReadArgs::default()
        })
        .unwrap()
        .posts
        .len();
    assert_eq!(
        before_count, after_count,
        "failed reply_to must append nothing"
    );

    assert!(matches!(
        gamma_orch.execute_swarm_read(SwarmReadArgs::default()),
        Err(ToolError::PermissionDenied { .. })
    ));
    assert!(matches!(
        gamma_orch.execute_swarm_post(
            &SwarmPostArgs {
                body: "hi".to_owned(),
                reply_to: None
            },
            &CancelToken::new(),
        ),
        Err(ToolError::PermissionDenied { .. })
    ));

    let root_events = fx.root_log.read_valid_prefix().unwrap().events;
    let reply_events = root_events
        .iter()
        .filter(|env| {
            matches!(
                &env.event,
                SessionEvent::SwarmPost {
                    reply_to: Some(_),
                    ..
                }
            )
        })
        .count();
    assert_eq!(
        reply_events, 5,
        "five reply_to posts persisted as SwarmPost.reply_to"
    );
}

#[test]
fn active_peer_roster_dedup_sort_and_board_filtering() {
    let fx = BoardFixture::new(None);
    let alpha_lineage = lineage(
        "alpha",
        fx.root_id,
        fx.root_id,
        BoardParticipation::Joined,
        Some("core runtime"),
    );
    fx.add_live_child(&alpha_lineage);
    // A different session sharing beta's roster name is excluded from beta's own peer list.
    let twin_lineage = lineage(
        "beta",
        fx.root_id,
        fx.root_id,
        BoardParticipation::Joined,
        None,
    );
    let twin_id = SessionId::from_u128(555);
    let (twin_ep, _rx) = fx.tree.register_endpoint(twin_id);
    let (tx, _crx) = mpsc::unbounded_channel();
    fx.tree.register_live_child(&Arc::new(LiveChild {
        session_id: twin_id,
        lineage: twin_lineage,
        workspace_path: fx.workspace.clone(),
        endpoint: twin_ep,
        cancel: Mutex::new(CancelToken::new()),
        state: Mutex::new(LiveChildState {
            running: false,
            last_settled: None,
        }),
        command_tx: tx,
    }));
    // Cancelled peer excluded.
    let zeta_lineage = lineage(
        "zeta",
        fx.root_id,
        fx.root_id,
        BoardParticipation::Joined,
        None,
    );
    let zeta_id = fx.add_live_child(&zeta_lineage);
    if let Some(zeta) = fx.tree.live_child(zeta_id) {
        zeta.cancel_token().cancel();
    }
    // Isolated peer excluded even when known.
    let iso_lineage = lineage(
        "gamma",
        fx.root_id,
        fx.root_id,
        BoardParticipation::Isolated,
        Some("blind"),
    );
    fx.add_live_child(&iso_lineage);
    // Known-only peer included with role "none set".
    let known_only = lineage(
        "delta",
        fx.root_id,
        fx.root_id,
        BoardParticipation::Joined,
        None,
    );
    lock(&fx.tree.known_children).insert(
        SessionId::from_u128(44),
        KnownChild {
            lineage: known_only,
            workspace_path: fx.workspace.clone(),
            cargo_target_dir: None,
            rustc_wrapper: None,
        },
    );

    let beta_lineage = lineage(
        "beta",
        fx.root_id,
        fx.root_id,
        BoardParticipation::Joined,
        Some("ui panels"),
    );
    let beta_orch = fx.orchestrator(SessionId::from_u128(12), Some(beta_lineage.clone()));
    let block = beta_orch.active_peer_roster_block(SessionId::from_u128(12), &beta_lineage);
    let alpha_pos = block.find("- alpha (role: core runtime)").unwrap();
    let delta_pos = block.find("- delta (role: none set)").unwrap();
    assert!(alpha_pos < delta_pos, "peers sorted by name: {block}");
    assert_eq!(
        block.matches("- alpha (role:").count(),
        1,
        "dedup by session_id: {block}"
    );
    assert!(!block.contains("- beta ("), "self excluded: {block}");
    assert!(!block.contains("zeta"), "cancelled peer excluded: {block}");
    assert!(!block.contains("gamma"), "isolated peer excluded: {block}");
    assert!(block.contains("Your roster role: ui panels.\n"));
    assert!(block.ends_with("\n\n"));

    let empty_fx = BoardFixture::new(None);
    let solo = lineage(
        "solo",
        empty_fx.root_id,
        empty_fx.root_id,
        BoardParticipation::Joined,
        None,
    );
    let solo_orch = empty_fx.orchestrator(SessionId::from_u128(99), Some(solo.clone()));
    let empty_block = solo_orch.active_peer_roster_block(SessionId::from_u128(99), &solo);
    assert!(
        empty_block.contains("Swarm Board peers: none currently joined"),
        "{empty_block}"
    );
    assert!(empty_block.contains("peer") || empty_block.contains("peers"));
}

#[test]
fn list_agents_and_tree_usage_sum_exact_usage_once() {
    let fx = BoardFixture::new(None);
    let root_u1 = append_usage(&fx.root_log, 100, 15, 1);
    let root_u2 = append_usage(&fx.root_log, 50, 5, 2);

    // Live child.
    let alpha_lineage = lineage(
        "alpha",
        fx.root_id,
        fx.root_id,
        BoardParticipation::Joined,
        Some("core"),
    );
    let alpha_id = fx.add_live_child(&alpha_lineage);
    let alpha_dir = SessionDir::for_session(&fx.xdg.sessions_dir(), &alpha_id);
    alpha_dir.ensure_layout().unwrap();
    let alpha_log = JsonlLog::for_session(&alpha_dir);
    alpha_log
        .create(
            &SessionHeader::new(
                alpha_id,
                Timestamp::now(),
                fx.workspace.clone(),
                env!("CARGO_PKG_VERSION"),
            )
            .with_lineage(Some(alpha_lineage.clone())),
        )
        .unwrap();
    let a_u1 = append_usage(&alpha_log, 40, 10, 3);

    // Disk-only child discovered by header scan (never inserted into known_children or live_children).
    let cold_id = SessionId::from_u128(77);
    let cold_lineage = lineage(
        "cold",
        fx.root_id,
        alpha_id,
        BoardParticipation::Joined,
        None,
    );
    let cold_dir = SessionDir::for_session(&fx.xdg.sessions_dir(), &cold_id);
    cold_dir.ensure_layout().unwrap();
    let cold_log = JsonlLog::for_session(&cold_dir);
    cold_log
        .create(
            &SessionHeader::new(
                cold_id,
                Timestamp::now(),
                fx.workspace.clone(),
                env!("CARGO_PKG_VERSION"),
            )
            .with_lineage(Some(cold_lineage)),
        )
        .unwrap();
    let c_u1 = append_usage(&cold_log, 7, 3, 4);

    // Unrelated tree child on disk must be ignored.
    let other_id = SessionId::from_u128(88);
    let other_dir = SessionDir::for_session(&fx.xdg.sessions_dir(), &other_id);
    other_dir.ensure_layout().unwrap();
    let other_log = JsonlLog::for_session(&other_dir);
    other_log
        .create(
            &SessionHeader::new(
                other_id,
                Timestamp::now(),
                fx.workspace.clone(),
                env!("CARGO_PKG_VERSION"),
            )
            .with_lineage(Some(lineage(
                "other",
                SessionId::from_u128(999),
                other_id,
                BoardParticipation::Joined,
                None,
            ))),
        )
        .unwrap();
    let _ignored = append_usage(&other_log, 10_000, 10_000, 5);

    let expected_alpha = a_u1;
    let expected_tree = root_u1
        .saturating_add(root_u2)
        .saturating_add(a_u1)
        .saturating_add(c_u1);

    let root_orch = fx.orchestrator(fx.root_id, None);
    let out = root_orch.execute_list_agents();
    let alpha_entry = out.agents.iter().find(|e| e.agent_id == alpha_id).unwrap();
    assert_eq!(alpha_entry.usage, expected_alpha);
    assert_eq!(alpha_entry.role.as_ref().map(|r| r.as_ref()), Some("core"));
    assert_eq!(out.tree_usage, expected_tree);
    assert_eq!(out.tree_usage.total_tokens(), expected_tree.total_tokens());
    assert_eq!(fx.tree.tree_total_usage(), expected_tree);

    assert_eq!(fx.tree.budget_exceeded(None), None);
    let cap = NonZeroU64::new(expected_tree.total_tokens()).unwrap();
    assert_eq!(
        fx.tree.budget_exceeded(Some(cap)),
        Some((expected_tree.total_tokens(), cap.get())),
        "used >= limit is exhausted"
    );
    let higher = NonZeroU64::new(expected_tree.total_tokens().saturating_add(1)).unwrap();
    assert_eq!(fx.tree.budget_exceeded(Some(higher)), None);
}

fn actor_log_and_sink(fx: &BoardFixture, session_id: SessionId) -> (SessionEventSink, JsonlLog) {
    let dir = SessionDir::for_session(&fx.xdg.sessions_dir(), &session_id);
    dir.ensure_layout().unwrap();
    let log = JsonlLog::for_session(&dir);
    (SessionEventSink::new(log.clone()), log)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn deliver_inbound_budget_guard_drains_without_turn_or_rewake() {
    let fx = BoardFixture::new(Some(NonZeroU64::new(100).unwrap()));
    let (raw_sink, log) = actor_log_and_sink(&fx, fx.root_id);
    let reset_sink = Arc::new(crate::actor::SessionResetSink::new(
        fx.root_id,
        Arc::new(SessionEventSink::new(log.clone())),
    ));
    let llm = Arc::new(CountingLlm {
        calls: Arc::clone(&fx.llm_calls),
    });
    let mut actor = SessionActor::new(SessionActorConfig {
        session_id: fx.root_id,
        workspace: fx.workspace.clone(),
        xdg: fx.xdg.clone(),
        config: fx.config.clone(),
        worker_binary: PathBuf::from("unused-worker"),
        resolver: Arc::new(StaticResolver),
        llm,
        runtime: Arc::new(NullRuntime),
        clock: Arc::new(NoopClock),
        sink: Arc::new(raw_sink),
        cancel: Arc::new(Mutex::new(CancelToken::new())),
        reset_sink,
        child_observer: None,
    })
    .unwrap();
    let mut wake_rx = actor.take_wake_receiver().unwrap();
    let used_total = 90 + 20;
    append_usage(&log, 90, 20, 500);
    assert_eq!(
        actor.subagent_tree_budget_exceeded(),
        Some((used_total, 100))
    );

    actor.endpoint().enqueue(InboundItem::BoardPost {
        seq: Seq(42),
        post_id: SwarmPostId::from_u128(42),
        author: SwarmAuthor::Agent {
            name: SubagentName::try_new("alpha").unwrap(),
        },
        body: "ping".to_owned(),
        mentions: vec![SwarmMention::Lead],
        reply_to: None,
    });
    assert!(
        wake_rx.try_recv().is_ok(),
        "initial enqueue signals one wake"
    );
    assert!(actor.endpoint().has_pending());

    let events = actor.handle(SessionCommand::DeliverInbound).await.unwrap();
    assert!(
        events.iter().any(|ev| matches!(ev, UiEvent::Warning(msg) if msg.contains("subagent tree token budget exhausted"))),
        "budget warning emitted: {events:?}"
    );
    assert!(
        events
            .iter()
            .any(|ev| matches!(ev, UiEvent::StatusChanged(SessionStatus::Idle))),
        "idle status emitted: {events:?}"
    );
    assert!(!actor.endpoint().has_pending(), "pending items drained");
    assert!(wake_rx.try_recv().is_err(), "no replacement wake signal");

    let second = actor.handle(SessionCommand::DeliverInbound).await.unwrap();
    assert!(
        second.is_empty(),
        "empty pending second DeliverInbound is a no-op"
    );
    assert!(
        wake_rx.try_recv().is_err(),
        "still no wake signal after second DeliverInbound"
    );

    let turn_starts = log
        .read_valid_prefix()
        .unwrap()
        .events
        .iter()
        .filter(|env| matches!(env.event, SessionEvent::TurnStart { .. }))
        .count();
    assert_eq!(turn_starts, 0, "no TurnStart appended");
    assert_eq!(fx.llm_calls.load(Ordering::SeqCst), 0, "LLM never invoked");
    actor.close().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn child_run_inbound_budget_settles_budget_exhausted_without_llm() {
    let fx = BoardFixture::new(NonZeroU64::new(100));
    // Root log must exist at sessions_dir/<root_id> for SubagentTreeState::tree_total_usage.
    append_usage(&fx.root_log, 150, 20, 900);
    let child_cfg = fx.config.clone();

    let root_endpoint = fx.tree.register_endpoint(fx.root_id).0;
    let child_id = SessionId::from_u128(31);
    let child_lineage = lineage(
        "alpha",
        fx.root_id,
        fx.root_id,
        BoardParticipation::Joined,
        Some("core"),
    );
    let child_dir = SessionDir::for_session(&fx.xdg.sessions_dir(), &child_id);
    child_dir.ensure_layout().unwrap();
    let child_log = JsonlLog::for_session(&child_dir);
    let child_sink: Arc<dyn EventSink> = Arc::new(SessionEventSink::new(child_log.clone()));
    let reset_sink = Arc::new(crate::actor::SessionResetSink::new(
        child_id,
        Arc::clone(&child_sink),
    ));

    let actor = SessionActor::new_with_role(
        SessionActorConfig {
            session_id: child_id,
            workspace: fx.workspace.clone(),
            xdg: fx.xdg.clone(),
            config: child_cfg,
            worker_binary: PathBuf::from("unused-worker"),
            resolver: Arc::new(StaticResolver),
            llm: Arc::new(CountingLlm {
                calls: Arc::clone(&fx.llm_calls),
            }),
            runtime: Arc::new(NullRuntime),
            clock: Arc::new(NoopClock),
            sink: child_sink,
            cancel: Arc::new(Mutex::new(CancelToken::new())),
            reset_sink,
            child_observer: None,
        },
        SessionRole::Child(Box::new(ChildSessionOptions {
            lineage: child_lineage.clone(),
            tree: Arc::clone(&fx.tree),
            forwarded_approvals: ForwardedApprovals {
                parent: Arc::clone(&fx.parent_approvals),
                child_session_id: child_id,
                child_name: child_lineage.name.clone(),
            },
            subagent_context: None,
            result_slot: Arc::new(Mutex::new(None)),
            cargo_target_dir: None,
            rustc_wrapper: None,
        })),
    )
    .unwrap();

    let endpoint = actor.endpoint();
    let (command_tx, command_rx) = mpsc::unbounded_channel();
    let live = Arc::new(LiveChild {
        session_id: child_id,
        lineage: child_lineage.clone(),
        workspace_path: fx.workspace.clone(),
        endpoint: Arc::clone(&endpoint),
        cancel: Mutex::new(CancelToken::new()),
        state: Mutex::new(LiveChildState {
            running: false,
            last_settled: None,
        }),
        command_tx: command_tx.clone(),
    });
    fx.tree.register_live_child(&live);
    endpoint.enqueue(InboundItem::BoardPost {
        seq: Seq(1),
        post_id: SwarmPostId::from_u128(501),
        author: SwarmAuthor::Lead,
        body: "wake up".to_owned(),
        mentions: vec![SwarmMention::Agent {
            name: child_lineage.name.clone(),
        }],
        reply_to: None,
    });

    spawn_child_driver(ChildDriverSetup {
        actor,
        wake_rx: None,
        command_rx,
        live: Arc::clone(&live),
        tree: Arc::clone(&fx.tree),
        runtime: Arc::new(NullRuntime),
        parent_sink: Arc::clone(&fx.root_sink),
        parent_blobs: Arc::new(BlobStore::with_limits(
            SessionDir::for_session(&fx.xdg.sessions_dir(), &fx.root_id),
            BlobLimits {
                max_image_bytes: fx.config.limits.max_image_bytes,
                max_pixels: BlobLimits::default().max_pixels,
            },
        )),
        redactor: shared_redactor(SecretRedactor::empty()),
        xdg: fx.xdg.clone(),
        parent_config: fx.config.clone(),
        child_dir: child_dir.clone(),
        child_log: child_log.clone(),
        result_slot: Arc::new(Mutex::new(None)),
        child_observer: None,
        initial_command: Some(ChildDriverCommand::RunInbound),
        initial_guard: None,
    });

    let snapshot = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let current = lock(&live.state).last_settled.clone();
            if let Some(snap) = current {
                break snap;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();

    assert_eq!(snapshot.status, SubagentStatus::BudgetExhausted);
    assert!(
        snapshot.text.contains("budget exhausted"),
        "settled text: {}",
        snapshot.text
    );
    assert_eq!(snapshot.usage, UsageStats::default());
    assert!(!lock(&live.state).running);
    assert!(!endpoint.has_pending(), "child pending drained");
    assert_eq!(
        fx.llm_calls.load(Ordering::SeqCst),
        0,
        "no LLM call for rejected wake"
    );
    assert!(
        root_endpoint.has_pending(),
        "settlement notice delivered to parent endpoint"
    );
    let root_pending = root_endpoint.take_pending();
    assert!(root_pending.iter().any(|item| matches!(
        item,
        InboundItem::Settlement(notice) if notice.status == SubagentStatus::BudgetExhausted
    )));

    let parent_settled = fx
        .root_log
        .read_valid_prefix()
        .unwrap()
        .events
        .iter()
        .any(|env| {
            matches!(
                &env.event,
                SessionEvent::SubagentSettled {
                    status: SubagentStatus::BudgetExhausted,
                    ..
                }
            )
        });
    assert!(
        parent_settled,
        "SubagentSettled BudgetExhausted written to parent log"
    );
    let listed = fx.orchestrator(fx.root_id, None).execute_list_agents();
    let entry = listed
        .agents
        .iter()
        .find(|e| e.agent_id == child_id)
        .unwrap();
    assert!(
        !entry.active,
        "settled budget-exhausted child is not active"
    );
    assert_eq!(entry.status, Some(SubagentStatus::BudgetExhausted));
    assert_eq!(
        serde_json::to_value(entry.status).unwrap(),
        serde_json::json!("budget_exhausted")
    );

    let child_turn_starts = child_log
        .read_valid_prefix()
        .unwrap()
        .events
        .iter()
        .filter(|env| matches!(env.event, SessionEvent::TurnStart { .. }))
        .count();
    assert_eq!(child_turn_starts, 0, "no child TurnStart for rejected wake");

    let _ignored = command_tx.send(ChildDriverCommand::Cancel);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn deliver_inbound_preserves_approval_when_tree_budget_is_exhausted() {
    let fx = BoardFixture::new(Some(NonZeroU64::new(100).unwrap()));
    let (raw_sink, log) = actor_log_and_sink(&fx, fx.root_id);
    let reset_sink = Arc::new(crate::actor::SessionResetSink::new(
        fx.root_id,
        Arc::new(SessionEventSink::new(log.clone())),
    ));
    let mut actor = SessionActor::new(SessionActorConfig {
        session_id: fx.root_id,
        workspace: fx.workspace.clone(),
        xdg: fx.xdg.clone(),
        config: fx.config.clone(),
        worker_binary: PathBuf::from("unused-worker"),
        resolver: Arc::new(StaticResolver),
        llm: Arc::new(CountingLlm {
            calls: Arc::clone(&fx.llm_calls),
        }),
        runtime: Arc::new(NullRuntime),
        clock: Arc::new(NoopClock),
        sink: Arc::new(raw_sink),
        cancel: Arc::new(Mutex::new(CancelToken::new())),
        reset_sink,
        child_observer: None,
    })
    .unwrap();
    let _wake_rx = actor.take_wake_receiver().unwrap();
    append_usage(&log, 90, 20, 500);
    assert_eq!(actor.subagent_tree_budget_exceeded(), Some((110, 100)));

    let approval_id = harutal_core::ids::ApprovalId::from_u128(555);
    let child_id = SessionId::from_u128(55);
    let prompt = harutal_core::policy::ApprovalPrompt {
        tool: ToolName::try_new("shell.exec").unwrap(),
        call: harutal_core::tools::HostToolCall::ShellExec(harutal_core::tools::ShellExecArgs {
            command: "echo hi".to_owned(),
            cwd: None,
            timeout_ms: None,
        }),
        reason: "approval needed".to_owned(),
    };
    let approvals = actor.approvals_handle();
    let approval_cancel = CancelToken::new();
    let approvals_task = tokio::spawn({
        let approvals = Arc::clone(&approvals);
        let cancel = approval_cancel.clone();
        async move {
            approvals
                .await_on_channel(approval_id, prompt, Some(child_id), cancel)
                .await
        }
    });
    tokio::time::sleep(Duration::from_millis(20)).await;

    actor.endpoint().enqueue(InboundItem::BoardPost {
        seq: Seq(77),
        post_id: SwarmPostId::from_u128(77),
        author: SwarmAuthor::Agent {
            name: SubagentName::try_new("alpha").unwrap(),
        },
        body: "autonomous ping".to_owned(),
        mentions: vec![SwarmMention::Lead],
        reply_to: None,
    });

    let events = actor.handle(SessionCommand::DeliverInbound).await.unwrap();
    assert!(
        events.iter().any(|ev| matches!(
            ev,
            UiEvent::ApprovalRequired { approval_id: got, child_session_id: Some(cid), .. }
                if *got == approval_id && *cid == child_id
        )),
        "forwarded approval must still be emitted when budget is exhausted: {events:?}"
    );
    assert!(
        events
            .iter()
            .any(|ev| matches!(ev, UiEvent::StatusChanged(SessionStatus::AwaitingApproval))),
        "actor must transition to AwaitingApproval: {events:?}"
    );
    assert!(
        events
            .iter()
            .any(|ev| matches!(ev, UiEvent::Warning(msg) if msg.contains("subagent tree token budget exhausted"))),
        "blocked autonomous post must emit budget warning: {events:?}"
    );
    assert!(
        !actor.endpoint().has_pending(),
        "autonomous board post must be dropped rather than requeued forever"
    );
    approval_cancel.cancel();
    assert_eq!(
        approvals_task.await.unwrap(),
        crate::tools::pipeline::ApprovalOutcome::Cancelled
    );
}

#[test]
fn redacts_subagent_role_and_pre_dispatch_swarm_post_body() {
    const CANARY: &str = "sk-phase2b-canary-987654";
    let fx = BoardFixture::new(None);
    let redactor = shared_redactor(SecretRedactor::new([CANARY]).unwrap());
    let mut orch = fx.orchestrator(fx.root_id, None);
    orch.redactor = Arc::clone(&redactor);

    let alpha_lineage = lineage(
        "alpha",
        fx.root_id,
        fx.root_id,
        BoardParticipation::Joined,
        Some(&format!("owns key {CANARY}")),
    );
    let alpha_id = fx.add_live_child(&alpha_lineage);
    let beta_lineage = lineage(
        "beta",
        fx.root_id,
        fx.root_id,
        BoardParticipation::Joined,
        Some("reviewer"),
    );
    let beta_id = fx.add_live_child(&beta_lineage);

    // 1. active_peer_roster_block redacts roles defense-in-depth.
    let roster = orch.active_peer_roster_block(beta_id, &beta_lineage);
    assert!(!roster.contains(CANARY), "roster leaked secret: {roster}");
    assert!(roster.contains("[REDACTED]"), "roster: {roster}");

    // 2. execute_list_agents redacts role values.
    let listed = orch.execute_list_agents();
    let alpha_entry = listed
        .agents
        .iter()
        .find(|entry| entry.agent_id == alpha_id)
        .unwrap();
    assert!(!alpha_entry.role.as_ref().unwrap().as_ref().contains(CANARY));
    assert!(
        alpha_entry
            .role
            .as_ref()
            .unwrap()
            .as_ref()
            .contains("[REDACTED]")
    );

    // 3. redact_subagent_role preserves SubagentRole invariants even when redaction changes length.
    let mut long_role = SubagentRole::try_new(format!("{} {CANARY}", "a".repeat(90))).unwrap();
    crate::redact::redact_subagent_role(&lock(&redactor), &mut long_role);
    assert!(!long_role.as_ref().contains(CANARY));
    assert!(long_role.as_ref().contains("[REDACTED]"));

    // 4. execute_swarm_post redacts body BEFORE in-memory InboundItem::BoardPost dispatch.
    let _posted = orch
        .execute_swarm_post(
            &SwarmPostArgs {
                body: format!("@alpha secret is {CANARY}"),
                reply_to: None,
            },
            &CancelToken::new(),
        )
        .unwrap();
    let alpha_pending = fx.tree.endpoint(alpha_id).unwrap().take_pending();
    assert_eq!(alpha_pending.len(), 1);
    match &alpha_pending[0] {
        InboundItem::BoardPost { body, .. } => {
            assert!(
                !body.contains(CANARY),
                "in-memory board post leaked secret: {body}"
            );
            assert!(body.contains("[REDACTED]"), "body: {body}");
        }
        other => panic!("expected BoardPost, got {other:?}"),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn root_update_settings_propagates_tree_max_tokens_live_to_children_and_board() {
    let fx = BoardFixture::new(Some(NonZeroU64::new(10_000).unwrap()));
    let (raw_sink, log) = actor_log_and_sink(&fx, fx.root_id);
    let reset_sink = Arc::new(crate::actor::SessionResetSink::new(
        fx.root_id,
        Arc::new(SessionEventSink::new(log.clone())),
    ));
    let mut actor = SessionActor::new(SessionActorConfig {
        session_id: fx.root_id,
        workspace: fx.workspace.clone(),
        xdg: fx.xdg.clone(),
        config: fx.config.clone(),
        worker_binary: PathBuf::from("unused-worker"),
        resolver: Arc::new(StaticResolver),
        llm: Arc::new(CountingLlm {
            calls: Arc::clone(&fx.llm_calls),
        }),
        runtime: Arc::new(NullRuntime),
        clock: Arc::new(NoopClock),
        sink: Arc::new(raw_sink),
        cancel: Arc::new(Mutex::new(CancelToken::new())),
        reset_sink,
        child_observer: None,
    })
    .unwrap();
    let shared_tree = actor.deps_tree_for_test();
    append_usage(&log, 80, 30, 500);
    assert_eq!(shared_tree.budget_exceeded_live(), None);

    let mut lowered = fx.config.clone();
    lowered.limits.subagent_tree_max_tokens = Some(NonZeroU64::new(100).unwrap());
    let _ = actor
        .handle(SessionCommand::UpdateSettings(Box::new(lowered)))
        .await
        .unwrap();
    assert_eq!(shared_tree.budget_exceeded_live(), Some((110, 100)));
}

#[test]
fn usage_cache_retains_last_known_usage_on_transient_read_error() {
    let fx = BoardFixture::new(None);
    let child_id = SessionId::from_u128(99);
    let child_dir = SessionDir::for_session(&fx.xdg.sessions_dir(), &child_id);
    child_dir.ensure_layout().unwrap();
    let child_log = JsonlLog::for_session(&child_dir);
    let header = SessionHeader::new(
        child_id,
        Timestamp::now(),
        fx.workspace.clone(),
        env!("CARGO_PKG_VERSION"),
    );
    child_log.create(&header).unwrap();
    append_usage(&child_log, 120, 30, 500);

    let first = fx.tree.session_usage(child_id, &child_log);
    assert_eq!(first.input_tokens, 120);
    assert_eq!(first.output_tokens, 30);

    // Corrupt the log file (changes length/stat key so cache re-reads and hits error).
    std::fs::write(child_log.path(), b"not-valid-jsonl-at-all\n").unwrap();
    let after_error = fx.tree.session_usage(child_id, &child_log);
    assert_eq!(
        after_error, first,
        "transient read error must retain cached usage instead of returning 0"
    );
}
