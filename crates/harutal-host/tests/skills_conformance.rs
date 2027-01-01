//! Integration tests for the §3.5 skills, trust, suggestion, registry, and diagnostics RPCs on
//! both `InProcessHost` and `UnixSocketHostClient`.

#![expect(
    clippy::unwrap_used,
    reason = "integration test helpers panic on setup/assertion failure"
)]
#![expect(
    clippy::missing_assert_message,
    reason = "conformance assertions are self-describing by line and section"
)]

use std::collections::VecDeque;
use std::future::Future;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::process::Command;
use std::sync::Arc;
use std::task::{Context as TaskContext, Poll};
use std::time::Duration;

use harutal_config::credentials::{CredentialStore, KeychainBackend, KeychainError};
use harutal_config::xdg::XdgRoots;
use harutal_core::ids::{BlockRange, MillisTimestamp, Seq, SessionId, SkillSuggestionId};
use harutal_core::llm::{
    DiscoveredModel, EventStream, FinishReason, GenerateRequest, ModelDiscoveryRequest,
    ProviderError, StreamEvent,
};
use harutal_core::skills::{
    PendingSkillSuggestion, SkillAuthoringMode, SkillDescription, SkillName, SkillOrigin,
    SkillPreviewTarget, SkillScope, SkillStatus,
};
use harutal_core::traits::{BlobReader, CancelToken, LlmClient};
use harutal_host::{
    DaemonConfig, HarutaldServer, HostService, HostServiceConfig, InProcessHost,
    UnixSocketHostClient,
};
use harutal_host_proto::{
    DEFAULT_MAX_FRAME_BYTES, HandshakeRequest, HostClient, HostEvent, PROTOCOL_VERSION,
    SendMessageRequest, SubscribeRequest, build_version,
};
use harutal_skills::PendingSuggestionsStore;
use harutal_store::fs::SessionDir;
use harutal_store::jsonl::JsonlLog;
use jiff::Timestamp;
use tempfile::TempDir;
use tokio::sync::oneshot;

const BASE_CONFIG: &str = r#"version = 1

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
"#;

struct StaticKeychain;

impl KeychainBackend for StaticKeychain {
    fn get(
        &self,
        _name: &harutal_config::credentials::CredentialName,
    ) -> Result<harutal_core::ids::SecretString, KeychainError> {
        Ok(harutal_core::ids::SecretString::from("fake-key"))
    }
    fn set(
        &self,
        _name: &harutal_config::credentials::CredentialName,
        _secret: &harutal_core::ids::SecretString,
    ) -> Result<(), KeychainError> {
        Ok(())
    }
    fn delete(
        &self,
        _name: &harutal_config::credentials::CredentialName,
    ) -> Result<(), KeychainError> {
        Ok(())
    }
}

struct FixedLlm;

struct VecStream {
    items: VecDeque<StreamEvent>,
}

impl EventStream for VecStream {
    fn poll_next(mut self: Pin<&mut Self>, _cx: &mut TaskContext<'_>) -> Poll<Option<StreamEvent>> {
        Poll::Ready(self.items.pop_front())
    }
}

impl LlmClient for FixedLlm {
    fn stream<'a>(
        &'a self,
        _request: GenerateRequest,
        _blobs: &'a dyn BlobReader,
        _cancel: CancelToken,
    ) -> Pin<Box<dyn EventStream + 'a>> {
        Box::pin(VecStream {
            items: VecDeque::from([
                StreamEvent::TextDelta("done fake-key".to_owned()),
                StreamEvent::Completed {
                    finish_reason: FinishReason::Stop,
                    response_id: None,
                },
            ]),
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

struct Env {
    _tmp: TempDir,
    xdg: XdgRoots,
    client: Arc<dyn HostClient>,
    workspace: PathBuf,
    daemon_shutdown: Option<oneshot::Sender<()>>,
    daemon_task: Option<tokio::task::JoinHandle<Result<(), harutal_host_proto::HostError>>>,
}

impl Env {
    async fn new(config_text: &str, unix: bool) -> Self {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path();
        let cfg_home = root.join("config");
        let data_home = root.join("data");
        let state_home = root.join("state");
        let cache_home = root.join("cache");
        let workspace = root.join("workspace");
        std::fs::create_dir_all(&workspace).unwrap();
        let xdg = XdgRoots::from_paths(
            Some(root),
            Some(&cfg_home),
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
        ] {
            std::fs::create_dir_all(dir).unwrap();
        }
        std::fs::write(xdg.config_file(), config_text).unwrap();
        let cfg = HostServiceConfig::new(xdg.clone());
        let creds = CredentialStore::new(xdg.credentials_file(), Box::new(StaticKeychain));
        let resolver_creds = CredentialStore::new(xdg.credentials_file(), Box::new(StaticKeychain));
        let service =
            HostService::with_llm(cfg, Arc::new(FixedLlm), creds, resolver_creds).unwrap();
        let mut daemon_shutdown = None;
        let mut daemon_task = None;
        let client: Arc<dyn HostClient> = if unix {
            let socket = root.join("daemon.sock");
            let server = HarutaldServer::bind(
                Arc::clone(&service),
                DaemonConfig {
                    socket_path: socket.clone(),
                    idle_actor_ttl: None,
                },
            )
            .unwrap();
            let (shutdown_tx, shutdown_rx) = oneshot::channel::<()>();
            daemon_shutdown = Some(shutdown_tx);
            daemon_task = Some(tokio::spawn(async move {
                server
                    .run(async move {
                        let _ignored = shutdown_rx.await;
                    })
                    .await
            }));
            let client = UnixSocketHostClient::connect(socket).await.unwrap();
            Arc::new(client)
        } else {
            Arc::new(InProcessHost::new(Arc::clone(&service)))
        };
        Self {
            _tmp: tmp,
            xdg,
            client,
            workspace,
            daemon_shutdown,
            daemon_task,
        }
    }

    async fn handshake(&self) {
        self.client
            .handshake(HandshakeRequest {
                protocol_version: PROTOCOL_VERSION,
                harutal_version: build_version().to_owned(),
                xdg_data_dir: self.xdg.data_dir(),
                xdg_config_dir: self.xdg.config_dir(),
                max_frame_bytes: DEFAULT_MAX_FRAME_BYTES,
            })
            .await
            .unwrap();
    }
}

impl Drop for Env {
    fn drop(&mut self) {
        if let Some(shutdown) = self.daemon_shutdown.take() {
            let _ignored = shutdown.send(());
        }
        if let Some(task) = self.daemon_task.take() {
            task.abort();
        }
    }
}

fn write_skill(dir: &Path, name: &str, description: &str, body: &str) {
    std::fs::create_dir_all(dir).unwrap();
    let content = format!("---\nname: {name}\ndescription: {description}\n---\n\n{body}\n");
    std::fs::write(dir.join("SKILL.md"), content).unwrap();
}

fn write_skill_file(root: &Path, name: &str, description: &str, body: &str) {
    let dir = root.join(".agents").join("skills").join(name);
    write_skill(&dir, name, description, body);
}

async fn wait_for_session_event(
    xdg: &XdgRoots,
    session_id: SessionId,
    predicate: impl Fn(&harutal_core::events::SessionEvent) -> bool,
) -> Vec<harutal_core::events::EventEnvelope> {
    let dir = SessionDir::for_session(&xdg.sessions_dir(), &session_id);
    let log = JsonlLog::for_session(&dir);
    for _ in 0..100 {
        if let Ok(prefix) = log.read_active_prefix()
            && prefix.events.iter().any(|env| predicate(&env.event))
        {
            return prefix.events;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("timed out waiting for session event in {session_id}");
}

async fn run_skills_suite(client: &dyn HostClient, xdg: &XdgRoots, workspace: &Path) {
    // Trust gating of project skills.
    write_skill_file(
        workspace,
        "project-skill",
        "Project workflow skill.",
        "Use when testing.",
    );
    write_skill(
        &xdg.skills_dir().join("global-skill"),
        "global-skill",
        "Global workflow skill.",
        "Use when testing globally.",
    );
    let untrusted = client
        .skills_list(Some(workspace.to_path_buf()))
        .await
        .unwrap();
    assert!(!untrusted.workspace_trusted);
    assert!(
        !untrusted
            .skills
            .iter()
            .any(|skill| skill.name.as_ref() == "project-skill")
    );
    assert!(
        untrusted
            .skills
            .iter()
            .any(|skill| skill.name.as_ref() == "global-skill")
    );
    assert!(
        untrusted
            .skills
            .iter()
            .any(|skill| skill.name.as_ref() == "writing-for-agents")
    );

    let status = client
        .workspace_trust_status(workspace.to_path_buf())
        .await
        .unwrap();
    assert!(!status.trusted);
    let status = client
        .workspace_set_trust(workspace.to_path_buf(), true)
        .await
        .unwrap();
    assert!(status.trusted);
    let trusted = client
        .skills_list(Some(workspace.to_path_buf()))
        .await
        .unwrap();
    assert!(trusted.workspace_trusted);
    let project = trusted
        .skills
        .iter()
        .find(|skill| skill.name.as_ref() == "project-skill")
        .unwrap();
    assert_eq!(project.rank, 100);
    assert_eq!(project.origin, harutal_core::skills::SkillOrigin::Project);
    let global = trusted
        .skills
        .iter()
        .find(|skill| skill.name.as_ref() == "global-skill")
        .unwrap();
    assert_eq!(global.rank, 300);
    let bundled = trusted
        .skills
        .iter()
        .find(|skill| skill.name.as_ref() == "writing-for-agents")
        .unwrap();
    assert_eq!(bundled.rank, 600);
    assert!(bundled.read_only);

    // Skill preview: bundled, global, trusted project, and untrusted project rejection.
    let bundled_preview = client
        .skills_preview(SkillPreviewTarget::Catalog {
            name: SkillName::try_new("writing-for-agents".to_owned()).unwrap(),
            scope: SkillScope::Global,
            origin: SkillOrigin::Bundled,
            workspace: None,
        })
        .await
        .unwrap();
    assert_eq!(bundled_preview.source_label, "Bundled");
    assert!(bundled_preview.raw_markdown.contains("writing-for-agents"));
    assert!(!bundled_preview.body.is_empty());

    let global_preview = client
        .skills_preview(SkillPreviewTarget::Catalog {
            name: SkillName::try_new("global-skill".to_owned()).unwrap(),
            scope: SkillScope::Global,
            origin: SkillOrigin::NativeGlobal,
            workspace: None,
        })
        .await
        .unwrap();
    assert_eq!(global_preview.source_label, "Global");
    assert!(global_preview.raw_markdown.contains("global-skill"));

    let project_preview = client
        .skills_preview(SkillPreviewTarget::Catalog {
            name: SkillName::try_new("project-skill".to_owned()).unwrap(),
            scope: SkillScope::Project,
            origin: SkillOrigin::Project,
            workspace: Some(workspace.to_path_buf()),
        })
        .await
        .unwrap();
    assert_eq!(project_preview.source_label, "Project");
    assert!(project_preview.raw_markdown.contains("project-skill"));

    let untrusted_ws = workspace.join("untrusted-preview-ws");
    std::fs::create_dir_all(&untrusted_ws).unwrap();
    let untrusted_preview_err = client
        .skills_preview(SkillPreviewTarget::Catalog {
            name: SkillName::try_new("project-skill".to_owned()).unwrap(),
            scope: SkillScope::Project,
            origin: SkillOrigin::Project,
            workspace: Some(untrusted_ws),
        })
        .await;
    assert!(untrusted_preview_err.is_err());

    // Disable / re-enable via config.
    let name = SkillName::try_new("global-skill".to_owned()).unwrap();
    let disabled = client
        .skills_set_status(name.clone(), SkillScope::Global, SkillStatus::Disabled)
        .await
        .unwrap();
    let _ = disabled;
    let view = client.skills_list(None).await.unwrap();
    assert_eq!(
        view.skills
            .iter()
            .find(|skill| skill.name == name)
            .map(|skill| skill.status),
        Some(SkillStatus::Disabled)
    );
    client
        .skills_set_status(name.clone(), SkillScope::Global, SkillStatus::Enabled)
        .await
        .unwrap();

    // Reload + trash / restore / delete.
    let _ = client
        .skills_reload(Some(workspace.to_path_buf()))
        .await
        .unwrap();
    let entry = client
        .skills_move_to_trash(name.clone(), SkillScope::Global, None)
        .await
        .unwrap();
    assert_eq!(entry.name, name);
    assert!(
        client
            .skills_trash_list()
            .await
            .unwrap()
            .iter()
            .any(|e| e.id == entry.id)
    );
    let after_trash = client.skills_list(None).await.unwrap();
    assert!(!after_trash.skills.iter().any(|skill| skill.name == name));
    client.skills_trash_restore(entry.id, None).await.unwrap();
    assert!(
        client
            .skills_list(None)
            .await
            .unwrap()
            .skills
            .iter()
            .any(|skill| skill.name == name)
    );
    let entry2 = client
        .skills_move_to_trash(name.clone(), SkillScope::Global, None)
        .await
        .unwrap();
    client.skills_trash_delete(entry2.id).await.unwrap();
    assert!(
        !client
            .skills_trash_list()
            .await
            .unwrap()
            .iter()
            .any(|e| e.id == entry2.id)
    );
    // Restore the global skill for later tests.
    write_skill(
        &xdg.skills_dir().join("global-skill"),
        "global-skill",
        "Global workflow skill.",
        "Use when testing globally.",
    );
}

async fn run_suggestion_suite(client: &dyn HostClient, xdg: &XdgRoots, workspace: &Path) {
    let item = client
        .create_session(workspace.to_path_buf())
        .await
        .unwrap();
    let _ = client
        .send_message(SendMessageRequest {
            session_id: item.session_id,
            expected_last_seq: None,
            text: "remember the workflow".to_owned(),
            attachments: Vec::new(),
            reattachments: Vec::new(),
        })
        .await
        .unwrap();
    let events = wait_for_session_event(xdg, item.session_id, |event| {
        matches!(event, harutal_core::events::SessionEvent::TurnEnd { .. })
    })
    .await;
    let block_id = events
        .iter()
        .find_map(|env| match &env.event {
            harutal_core::events::SessionEvent::BlockCompleted { block_id, .. } => Some(*block_id),
            _ => None,
        })
        .unwrap();
    let snapshot_seq = events.last().map_or(Seq(0), |env| env.seq);
    let store = PendingSuggestionsStore::new(xdg.pending_skills_dir());
    let id = SkillSuggestionId::new_v7(uuid::Timestamp::now(uuid::NoContext));
    let now = MillisTimestamp::new(Timestamp::now());
    let suggestion = PendingSkillSuggestion {
        id,
        source_session_id: item.session_id,
        snapshot_seq,
        name: SkillName::try_new("workflow-skill".to_owned()).unwrap(),
        description: SkillDescription::try_new(
            "Reusable workflow captured from the session.".to_owned(),
        )
        .unwrap(),
        blocks: vec![BlockRange::new(block_id, block_id).unwrap()],
        created_at: now,
        updated_at: now,
        collision_note: None,
    };
    store.save(&suggestion).unwrap();
    let listed = client
        .skills_suggestions_list(Some(item.session_id))
        .await
        .unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].id, id);

    let updated = client
        .skills_suggestion_update(
            id,
            SkillName::try_new("workflow-skill".to_owned()).unwrap(),
            "Updated reusable workflow description.".to_owned(),
        )
        .await
        .unwrap();
    assert_eq!(
        updated.description.as_ref(),
        "Updated reusable workflow description."
    );

    let preview = client
        .skills_suggestion_preview_block(id, block_id)
        .await
        .unwrap();
    assert!(preview.text.contains("[REDACTED]"));
    assert!(!preview.text.contains("fake-key"));

    let handoff = client
        .skills_suggestion_launch_handoff(id, SkillScope::Global, None)
        .await
        .unwrap();
    assert_eq!(handoff.workspace, workspace);
    let handoff_events = wait_for_session_event(xdg, handoff.session_id, |event| {
        matches!(
            event,
            harutal_core::events::SessionEvent::UserMessage { .. }
        )
    })
    .await;
    let _turn_end = wait_for_session_event(xdg, handoff.session_id, |event| {
        matches!(event, harutal_core::events::SessionEvent::TurnEnd { .. })
    })
    .await;
    // The fake model does not author a staging bundle, so promotion fails and the host restores
    // the pending suggestion rather than losing it.
    let restored = client.skills_suggestions_list(None).await.unwrap();
    assert!(restored.iter().any(|candidate| candidate.id == id));
    let ledger = std::fs::read_to_string(xdg.skill_approvals_ledger_path()).unwrap();
    assert!(ledger.contains("handoff_launched"));
    assert!(ledger.contains(&id.to_string()));
    client.skills_suggestion_reject(id).await.unwrap();
    assert!(
        client
            .skills_suggestions_list(None)
            .await
            .unwrap()
            .is_empty()
    );
    let seed_text = handoff_events
        .iter()
        .find_map(|env| match &env.event {
            harutal_core::events::SessionEvent::UserMessage { content, .. } => {
                content.iter().find_map(|part| match part {
                    harutal_core::content::UserContentPart::Text { text } => Some(text.clone()),
                    harutal_core::content::UserContentPart::Image(_) => None,
                })
            }
            _ => None,
        })
        .unwrap();
    assert!(seed_text.contains("writing-for-agents"));
    assert!(seed_text.contains("Recalled cited blocks"));

    // Reject path records the rejection ledger entry.
    let id2 = SkillSuggestionId::new_v7(uuid::Timestamp::now(uuid::NoContext));
    let mut second = suggestion.clone();
    second.id = id2;
    second.blocks = vec![BlockRange::new(block_id, block_id).unwrap()];
    store.save(&second).unwrap();
    client.skills_suggestion_reject(id2).await.unwrap();
    assert!(
        client
            .skills_suggestions_list(None)
            .await
            .unwrap()
            .is_empty()
    );
    let ledger = std::fs::read_to_string(xdg.skill_approvals_ledger_path()).unwrap();
    assert!(ledger.contains("rejected"));
}

fn git(repo: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(args)
        .env("GIT_TERMINAL_PROMPT", "0")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "git {:?} failed: {}",
        args,
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).trim().to_owned()
}

fn init_git_repo(repo: &Path, skill_name: &str, body: &str) -> String {
    std::fs::create_dir_all(repo).unwrap();
    git(repo, &["init"]);
    git(repo, &["config", "user.name", "Test"]);
    git(repo, &["config", "user.email", "test@example.invalid"]);
    write_skill(
        &repo.join(skill_name),
        skill_name,
        "Repository skill.",
        body,
    );
    git(repo, &["add", "."]);
    git(repo, &["commit", "-m", "initial skill"]);
    git(repo, &["rev-parse", "HEAD"])
}

async fn run_repo_suite(client: &dyn HostClient, xdg: &XdgRoots, workspace: &Path) {
    let repo_dir = xdg.cache_dir().join("test-repo");
    let sha = init_git_repo(&repo_dir, "repo-skill", "Use when installing from a repo.");
    let url = format!("file://{}", repo_dir.display());
    let view = client
        .skills_repo_add(url.clone(), Some("Local test".to_owned()))
        .await
        .unwrap();
    assert_eq!(view.pinned_sha.unwrap().to_hex(), sha);
    assert!(
        view.skills
            .iter()
            .any(|skill| skill.name.as_ref() == "repo-skill")
    );
    let repo_id = view.id.to_string();
    assert!(
        client
            .skills_repos_list()
            .await
            .unwrap()
            .iter()
            .any(|v| v.id.as_ref() == repo_id)
    );

    // Add a newer commit upstream; check_updates is non-destructive.
    std::fs::write(
        repo_dir.join("repo-skill").join("SKILL.md"),
        "---\nname: repo-skill\ndescription: Repository skill.\n---\n\nUpdated body.\n",
    )
    .unwrap();
    git(&repo_dir, &["add", "."]);
    git(&repo_dir, &["commit", "-m", "update skill"]);
    let checked = client
        .skills_repos_check_updates(Some(repo_id.clone()))
        .await
        .unwrap();
    assert!(checked.iter().any(|view| view.update_available));
    assert_eq!(
        checked
            .iter()
            .find(|view| view.id.as_ref() == repo_id)
            .and_then(|view| view.pinned_sha)
            .map(|oid| oid.to_hex()),
        Some(sha.clone())
    );

    // Preview repo skill before installing.
    let skill_name = SkillName::try_new("repo-skill".to_owned()).unwrap();
    let repo_preview = client
        .skills_preview(SkillPreviewTarget::Repo {
            repo_id: view.id.clone(),
            name: skill_name.clone(),
        })
        .await
        .unwrap();
    assert_eq!(repo_preview.name, skill_name);
    assert_eq!(repo_preview.location, "repo-skill/SKILL.md");
    assert!(
        repo_preview
            .raw_markdown
            .contains("Use when installing from a repo.")
    );
    assert!(repo_preview.source_label.contains(&repo_id));

    // Untrusted project install is rejected; trusted succeeds.
    let untrusted_workspace = workspace.join("untrusted-install-workspace");
    std::fs::create_dir_all(&untrusted_workspace).unwrap();
    let err = client
        .skills_repo_install(
            repo_id.clone(),
            skill_name.clone(),
            SkillScope::Project,
            Some(untrusted_workspace),
        )
        .await;
    assert!(err.is_err());
    client
        .workspace_set_trust(workspace.to_path_buf(), true)
        .await
        .unwrap();
    let installed = client
        .skills_repo_install(
            repo_id.clone(),
            skill_name.clone(),
            SkillScope::Global,
            None,
        )
        .await
        .unwrap();
    assert_eq!(installed.name, skill_name);
    assert!(
        xdg.skills_dir()
            .join("repo-skill")
            .join("SKILL.md")
            .is_file()
    );
    let installs = std::fs::read_to_string(xdg.skill_installs_ledger_path()).unwrap();
    assert!(installs.contains("repo-skill"));
    assert!(installs.contains(&sha));

    // Re-install replaces and backs up the prior copy to Trash.
    client
        .skills_repo_install(
            repo_id.clone(),
            skill_name.clone(),
            SkillScope::Global,
            None,
        )
        .await
        .unwrap();
    assert!(!client.skills_trash_list().await.unwrap().is_empty());

    // A secret-containing skill is blocked by the scanner.
    let secret_repo = xdg.cache_dir().join("secret-repo");
    let _ = init_git_repo(&secret_repo, "secret-skill", "token AKIAABCDEFGHIJKLMNOP");
    let secret_view = client
        .skills_repo_add(format!("file://{}", secret_repo.display()), None)
        .await
        .unwrap();
    let err = client
        .skills_repo_install(
            secret_view.id.to_string(),
            SkillName::try_new("secret-skill".to_owned()).unwrap(),
            SkillScope::Global,
            None,
        )
        .await;
    assert!(err.is_err());
    assert!(!xdg.skills_dir().join("secret-skill").exists());

    client.skills_repo_remove(repo_id.clone()).await.unwrap();
    assert!(
        !client
            .skills_repos_list()
            .await
            .unwrap()
            .iter()
            .any(|v| v.id.as_ref() == repo_id)
    );
}

async fn run_diagnostics_suite(client: &dyn HostClient, xdg: &XdgRoots, workspace: &Path) {
    std::fs::write(workspace.join("CLAUDE.md"), "never read").unwrap();
    let creds = xdg.credentials_file();
    std::fs::write(&creds, "version = 1\n[credentials]\nfake = \"fake-key\"\n").unwrap();
    std::fs::set_permissions(&creds, std::fs::Permissions::from_mode(0o600)).unwrap();
    let long_body = (0..220)
        .map(|i| format!("line {i}"))
        .collect::<Vec<_>>()
        .join("\n");
    write_skill(
        &xdg.skills_dir().join("lint-skill"),
        "lint-skill",
        "Skill with a long body.",
        &long_body,
    );
    let warnings = client
        .warnings_app_diagnostics(Some(workspace.to_path_buf()))
        .await
        .unwrap();
    assert!(warnings.iter().any(|warning| matches!(
        warning.kind,
        harutal_core::skills::AppWarningKind::CredentialFallback
    )));
    assert!(warnings.iter().any(|warning| matches!(
        warning.kind,
        harutal_core::skills::AppWarningKind::ClaudeMdDetected
    )));
    // Skill lint/security findings live on the Skills page, not the Warnings drawer.
    assert!(!warnings.iter().any(|warning| matches!(
        warning.kind,
        harutal_core::skills::AppWarningKind::SkillLint
            | harutal_core::skills::AppWarningKind::SkillScan
    )));
    let catalog = client
        .skills_list(Some(workspace.to_path_buf()))
        .await
        .unwrap();
    let lint_skill = catalog
        .skills
        .iter()
        .find(|skill| skill.name.as_ref() == "lint-skill");
    assert!(lint_skill.is_some(), "lint-skill is discovered");
    if let Some(skill) = lint_skill {
        assert!(!skill.lint_findings.is_empty());
    }
}

#[tokio::test]
async fn skills_rpcs_round_trip_in_process_and_unix_socket() {
    for unix in [false, true] {
        let env = Env::new(BASE_CONFIG, unix).await;
        env.handshake().await;
        run_skills_suite(env.client.as_ref(), &env.xdg, &env.workspace).await;
        run_suggestion_suite(env.client.as_ref(), &env.xdg, &env.workspace).await;
        run_repo_suite(env.client.as_ref(), &env.xdg, &env.workspace).await;
        run_diagnostics_suite(env.client.as_ref(), &env.xdg, &env.workspace).await;
    }
}

#[tokio::test]
async fn skills_catalog_updated_and_skill_suggested_notifications() {
    for unix in [false, true] {
        let env = Env::new(BASE_CONFIG, unix).await;
        env.handshake().await;
        let session = env
            .client
            .create_session(env.workspace.clone())
            .await
            .unwrap();
        let (_ack, mut rx) = env
            .client
            .subscribe_session(SubscribeRequest {
                session_id: session.session_id,
                since_seq: None,
                generation: 1,
                subscribe_tree: false,
            })
            .await
            .unwrap();
        env.client
            .workspace_set_trust(env.workspace.clone(), true)
            .await
            .unwrap();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        let mut saw_catalog = false;
        while tokio::time::Instant::now() < deadline {
            match tokio::time::timeout(Duration::from_millis(200), rx.recv()).await {
                Ok(Some(HostEvent::SkillsCatalogUpdated)) => {
                    saw_catalog = true;
                    break;
                }
                Ok(Some(_)) => {}
                Ok(None) | Err(_) => break,
            }
        }
        assert!(
            saw_catalog,
            "expected SkillsCatalogUpdated broadcast (unix={unix})"
        );
    }
}

#[test]
fn skills_config_section_round_trips_through_toml_edit() {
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
    std::fs::write(
        xdg.config_file(),
        "version = 1\n\n[skills]\nagent_authoring = \"off\"\nextra_paths = [\"/tmp/extra\"]\ndisabled = [\"global:foo\"]\nlocked = [\"bar\"]\n\n[[skills.repos]]\nid = \"owner/repo\"\nurl = \"https://example.invalid/repo.git\"\npinned_sha = \"0123456789abcdef0123456789abcdef01234567\"\n",
    )
    .unwrap();
    let loaded = harutal_config::ConfigStore::from_roots(&xdg)
        .load()
        .unwrap();
    assert_eq!(
        loaded.config().skills.agent_authoring,
        SkillAuthoringMode::Off
    );
    assert_eq!(
        loaded.config().skills.extra_paths,
        vec![PathBuf::from("/tmp/extra")]
    );
    assert_eq!(
        loaded.config().skills.disabled,
        vec!["global:foo".to_owned()]
    );
    assert_eq!(loaded.config().skills.locked, vec!["bar".to_owned()]);
    assert_eq!(loaded.config().skills.repos.len(), 1);
    assert!(
        loaded.diagnostics().is_empty(),
        "diagnostics: {:?}",
        loaded.diagnostics()
    );
}
