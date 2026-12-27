//! Unit tests for `agents_md`.

use std::os::unix::fs::symlink;

use super::*;

struct Fixture {
    _temp: tempfile::TempDir,
    root: PathBuf,
    config_dir: PathBuf,
    workspace: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let config_dir = root.join("config").join("harutal");
        let workspace = root.join("workspace");
        fs::create_dir_all(&config_dir).unwrap();
        fs::create_dir_all(&workspace).unwrap();
        Self {
            _temp: temp,
            root,
            config_dir,
            workspace,
        }
    }

    fn write_global(&self, content: &str) {
        Self::write(&self.config_dir.join(AGENTS_MD_FILE_NAME), content);
    }

    fn write_project(&self, content: &str) {
        Self::write(&self.workspace.join(AGENTS_MD_FILE_NAME), content);
    }

    fn write_local(&self, content: &str) {
        Self::write(&self.workspace.join(AGENTS_LOCAL_FILE_NAME), content);
    }

    fn write(path: &Path, content: &str) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, content).unwrap();
    }

    fn loader(&self) -> AgentsMdLoader {
        AgentsMdLoader::new(&self.config_dir, &self.workspace, &self.workspace)
    }

    fn load(&self) -> AgentsMdLoadResult {
        self.loader().load()
    }
}

fn numbered_lines(prefix: &str, line_count: usize) -> String {
    let mut text = String::new();
    for index in 0..line_count {
        text.push_str(prefix);
        text.push_str(&format!("{index:06}\n"));
    }
    text
}

fn runtime_message(warning: &DiagnosticWarning) -> &str {
    match warning {
        DiagnosticWarning::RuntimeNotice { message } => message,
        other => panic!("expected runtime notice, got {other:?}"),
    }
}

#[test]
fn chain_order_is_global_then_project_then_local() {
    let fixture = Fixture::new();
    fixture.write_global("global instructions\n");
    fixture.write_project("project instructions\n");
    fixture.write_local("local overlay\n");
    let result = fixture.load();
    assert_eq!(
        result.files(),
        &[
            fixture.config_dir.join(AGENTS_MD_FILE_NAME),
            fixture.workspace.join(AGENTS_MD_FILE_NAME),
            fixture.workspace.join(AGENTS_LOCAL_FILE_NAME),
        ]
    );
    assert_eq!(
        result.text(),
        "global instructions\n\nproject instructions\n\nlocal overlay\n"
    );
    assert!(result.warnings().is_empty());
    assert_eq!(
        result.sha256(),
        Sha256Digest::from_bytes(result.text().as_bytes())
    );
}

#[test]
fn missing_files_produce_empty_snapshot_without_warnings() {
    let fixture = Fixture::new();
    let result = fixture.load();
    assert!(result.is_empty());
    assert!(result.files().is_empty());
    assert_eq!(result.text(), "");
    assert_eq!(result.sha256(), Sha256Digest::from_bytes(b""));
    assert!(result.warnings().is_empty());
    assert_eq!(
        result.to_snapshot_event(),
        SessionEvent::InstructionsSnapshot {
            sha256: Sha256Digest::from_bytes(b""),
            files: Vec::new(),
            text: String::new(),
        }
    );
}

#[test]
fn working_dir_chain_orders_parent_directories_before_child() {
    let fixture = Fixture::new();
    let child = fixture.workspace.join("crates").join("app");
    fs::create_dir_all(&child).unwrap();
    fixture.write_project("root\n");
    fixture.write_local("root local\n");
    Fixture::write(
        &fixture.workspace.join("crates").join(AGENTS_MD_FILE_NAME),
        "crates\n",
    );
    Fixture::write(&child.join(AGENTS_MD_FILE_NAME), "app\n");
    Fixture::write(&child.join(AGENTS_LOCAL_FILE_NAME), "app local\n");
    let result = AgentsMdLoader::new(&fixture.config_dir, &fixture.workspace, &child).load();
    assert_eq!(
        result.files(),
        &[
            fixture.workspace.join(AGENTS_MD_FILE_NAME),
            fixture.workspace.join(AGENTS_LOCAL_FILE_NAME),
            fixture.workspace.join("crates").join(AGENTS_MD_FILE_NAME),
            child.join(AGENTS_MD_FILE_NAME),
            child.join(AGENTS_LOCAL_FILE_NAME),
        ]
    );
    assert_eq!(
        result.text(),
        "root\n\nroot local\n\ncrates\n\napp\n\napp local\n"
    );
}

#[test]
fn default_cap_truncates_both_files_at_line_boundaries_with_warnings() {
    let fixture = Fixture::new();
    let global = numbered_lines("a", 12_500);
    let project = numbered_lines("b", 12_500);
    assert_eq!(global.len(), 100_000);
    assert_eq!(project.len(), 100_000);
    fixture.write_global(&global);
    fixture.write_project(&project);
    let result = fixture.load();
    let global_path = fixture.config_dir.join(AGENTS_MD_FILE_NAME);
    let project_path = fixture.workspace.join(AGENTS_MD_FILE_NAME);
    assert_eq!(result.files(), &[global_path.clone(), project_path.clone()]);
    assert_eq!(
        result.warnings(),
        &[
            DiagnosticWarning::AgentsMdTruncated {
                file: global_path,
                kept_bytes: 61_440,
                original_bytes: 100_000,
            },
            DiagnosticWarning::AgentsMdTruncated {
                file: project_path,
                kept_bytes: 4_096,
                original_bytes: 100_000,
            },
        ]
    );
    assert_eq!(result.text().len(), 61_440 + 1 + 4_096);
    assert!(result.text().starts_with(&global[..61_440]));
    assert!(result.text().ends_with(&project[..4_096]));
    assert!(result.text().ends_with('\n'));
    assert_eq!(
        result.sha256(),
        Sha256Digest::from_bytes(result.text().as_bytes())
    );
}

#[test]
fn small_project_file_is_kept_after_huge_global_file() {
    let fixture = Fixture::new();
    let global = numbered_lines("a", 12_500);
    fixture.write_global(&global);
    fixture.write_project("project instructions\n");
    let result = fixture.load();
    assert_eq!(result.files().len(), 2);
    assert!(result.text().ends_with("project instructions\n"));
    assert_eq!(
        result.warnings(),
        &[DiagnosticWarning::AgentsMdTruncated {
            file: fixture.config_dir.join(AGENTS_MD_FILE_NAME),
            kept_bytes: 65_512,
            original_bytes: 100_000,
        }]
    );
}

#[test]
fn truncation_respects_utf8_line_boundaries() {
    let fixture = Fixture::new();
    let content = "ééé\nééé\n";
    assert_eq!(content.len(), 14);
    fixture.write_project(content);
    let result = AgentsMdLoader::new(&fixture.config_dir, &fixture.workspace, &fixture.workspace)
        .with_limits(AgentsMdLimits::new(8, 8))
        .load();
    assert_eq!(result.text(), "ééé\n");
    assert_eq!(
        result.warnings(),
        &[DiagnosticWarning::AgentsMdTruncated {
            file: fixture.workspace.join(AGENTS_MD_FILE_NAME),
            kept_bytes: 7,
            original_bytes: 14,
        }]
    );
}

#[test]
fn truncation_without_a_line_boundary_contributes_nothing() {
    let fixture = Fixture::new();
    fixture.write_project(&"x".repeat(100));
    let result = AgentsMdLoader::new(&fixture.config_dir, &fixture.workspace, &fixture.workspace)
        .with_limits(AgentsMdLimits::new(10, 10))
        .load();
    assert!(result.is_empty());
    assert!(result.files().is_empty());
    assert_eq!(
        result.warnings(),
        &[DiagnosticWarning::AgentsMdTruncated {
            file: fixture.workspace.join(AGENTS_MD_FILE_NAME),
            kept_bytes: 0,
            original_bytes: 100,
        }]
    );
}

#[test]
fn huge_file_reads_are_bounded() {
    use std::io::Write as _;

    let fixture = Fixture::new();
    let project_path = fixture.workspace.join(AGENTS_MD_FILE_NAME);
    let prefix = numbered_lines("a", 100);
    assert_eq!(prefix.len(), 800);
    {
        let mut file = fs::File::create(&project_path).unwrap();
        file.write_all(prefix.as_bytes()).unwrap();
        file.set_len(1 << 40).unwrap();
    }
    let result = fixture.load();
    assert_eq!(result.files(), std::slice::from_ref(&project_path));
    assert_eq!(result.text(), prefix);
    assert_eq!(
        result.warnings(),
        &[DiagnosticWarning::AgentsMdTruncated {
            file: project_path,
            kept_bytes: 800,
            original_bytes: 1 << 40,
        }]
    );
    assert_eq!(result.sha256(), Sha256Digest::from_bytes(prefix.as_bytes()));
}

#[test]
fn invalid_utf8_file_is_skipped_with_warning() {
    let fixture = Fixture::new();
    fixture.write_global("global\n");
    let project_path = fixture.workspace.join(AGENTS_MD_FILE_NAME);
    fs::write(&project_path, [0xff, 0xfe, b'\n']).unwrap();
    let result = fixture.load();
    assert_eq!(
        result.files(),
        &[fixture.config_dir.join(AGENTS_MD_FILE_NAME)]
    );
    assert_eq!(result.text(), "global\n");
    assert_eq!(
        result.warnings(),
        &[DiagnosticWarning::AgentsMdInvalidUtf8 { file: project_path }]
    );
}

#[test]
fn non_regular_agents_path_is_rejected() {
    let fixture = Fixture::new();
    let directory_path = fixture.workspace.join(AGENTS_MD_FILE_NAME);
    fs::create_dir_all(&directory_path).unwrap();
    fixture.write_local("local\n");
    let result = fixture.load();
    assert_eq!(
        result.files(),
        &[fixture.workspace.join(AGENTS_LOCAL_FILE_NAME)]
    );
    assert_eq!(result.text(), "local\n");
    assert_eq!(result.warnings().len(), 1);
    let message = runtime_message(&result.warnings()[0]);
    assert!(message.contains(&directory_path.display().to_string()));
    assert!(message.contains("not a regular file"));
}

#[test]
fn final_component_symlink_is_rejected() {
    let fixture = Fixture::new();
    let target = fixture.root.join("target.md");
    Fixture::write(&target, "target content canary\n");
    let link_path = fixture.workspace.join(AGENTS_MD_FILE_NAME);
    symlink(&target, &link_path).unwrap();
    let result = fixture.load();
    assert!(result.is_empty());
    assert!(result.files().is_empty());
    assert!(!result.text().contains("canary"));
    assert_eq!(result.warnings().len(), 1);
    let message = runtime_message(&result.warnings()[0]);
    assert!(message.contains(&link_path.display().to_string()));
    assert!(message.contains("symbolic link"));
    assert!(!message.contains("canary"));
}

#[test]
fn symlink_agents_to_credentials_is_rejected_without_canary() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().canonicalize().unwrap();
    let roots = XdgRoots::for_home(&home).unwrap();
    let workspace = home.join("workspace");
    fs::create_dir_all(&workspace).unwrap();
    fs::create_dir_all(roots.config_dir()).unwrap();
    fs::create_dir_all(roots.data_dir()).unwrap();
    let credentials = roots.credentials_file();
    let canary = "canary-credential-secret";
    fs::write(
        &credentials,
        format!("version = 1\n[credentials]\nopenai = \"{canary}\"\n"),
    )
    .unwrap();
    let global_link = roots.config_dir().join(AGENTS_MD_FILE_NAME);
    let project_link = workspace.join(AGENTS_MD_FILE_NAME);
    symlink(&credentials, &global_link).unwrap();
    symlink(&credentials, &project_link).unwrap();

    let result = load_agents_md_from_xdg(&roots, &workspace, &workspace);
    assert!(result.is_empty());
    assert!(result.files().is_empty());
    assert!(!result.text().contains(canary));
    assert!(!format!("{result:?}").contains(canary));
    assert_eq!(result.warnings().len(), 2);
    for (warning, link) in result.warnings().iter().zip([&global_link, &project_link]) {
        let message = runtime_message(warning);
        let link_text = link.display().to_string();
        assert!(message.contains(&link_text));
        assert!(message.contains("symbolic link"));
        assert!(!message.contains(canary));
    }
}

#[test]
fn protected_regular_file_is_rejected() {
    let fixture = Fixture::new();
    let project_path = fixture.workspace.join(AGENTS_MD_FILE_NAME);
    let canary = "canary-protected-secret";
    Fixture::write(&project_path, &format!("{canary}\n"));
    let result = fixture.loader().with_protected_path(&project_path).load();
    assert!(result.is_empty());
    assert!(result.files().is_empty());
    assert!(!result.text().contains(canary));
    assert!(!format!("{result:?}").contains(canary));
    assert_eq!(result.warnings().len(), 1);
    let message = runtime_message(&result.warnings()[0]);
    assert!(message.contains(&project_path.display().to_string()));
    assert!(message.contains("protected"));
    assert!(!message.contains(canary));
}

#[test]
fn hardlinked_agents_to_credentials_is_rejected() {
    let fixture = Fixture::new();
    let credentials = fixture.root.join("credentials.toml");
    let canary = "canary-hardlink-secret";
    Fixture::write(
        &credentials,
        &format!("version = 1\n[credentials]\nopenai = \"{canary}\"\n"),
    );
    let project_path = fixture.workspace.join(AGENTS_MD_FILE_NAME);
    fs::hard_link(&credentials, &project_path).unwrap();
    let result = fixture.loader().with_protected_path(&credentials).load();
    assert!(result.is_empty());
    assert!(result.files().is_empty());
    assert!(!result.text().contains(canary));
    assert!(!format!("{result:?}").contains(canary));
    assert_eq!(result.warnings().len(), 1);
    let message = runtime_message(&result.warnings()[0]);
    assert!(message.contains(&project_path.display().to_string()));
    assert!(message.contains("protected"));
    assert!(!message.contains(canary));
}

#[test]
fn from_xdg_protects_credentials_file() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().canonicalize().unwrap();
    let roots = XdgRoots::for_home(&home).unwrap();
    let workspace = roots.data_dir();
    fs::create_dir_all(&workspace).unwrap();
    let credentials = roots.credentials_file();
    let canary = "canary-xdg-secret";
    Fixture::write(
        &credentials,
        &format!("version = 1\n[credentials]\nopenai = \"{canary}\"\n"),
    );
    let project_path = workspace.join(AGENTS_MD_FILE_NAME);
    fs::hard_link(&credentials, &project_path).unwrap();
    let result = load_agents_md_from_xdg(&roots, &workspace, &workspace);
    assert!(result.is_empty());
    assert!(result.files().is_empty());
    assert!(!result.text().contains(canary));
    assert!(!format!("{result:?}").contains(canary));
    assert_eq!(result.warnings().len(), 1);
    let message = runtime_message(&result.warnings()[0]);
    assert!(message.contains(&project_path.display().to_string()));
    assert!(message.contains("protected"));
    assert!(!message.contains(canary));
}

#[test]
fn workspace_traversal_via_symlinked_directory_is_rejected() {
    let fixture = Fixture::new();
    fixture.write_project("root\n");
    let outside = fixture.root.join("outside");
    fs::create_dir_all(&outside).unwrap();
    Fixture::write(&outside.join(AGENTS_MD_FILE_NAME), "outside canary\n");
    let linked = fixture.workspace.join("crates");
    symlink(&outside, &linked).unwrap();
    let result = AgentsMdLoader::new(&fixture.config_dir, &fixture.workspace, &linked).load();
    assert_eq!(
        result.files(),
        &[fixture.workspace.join(AGENTS_MD_FILE_NAME)]
    );
    assert_eq!(result.text(), "root\n");
    assert!(!result.text().contains("canary"));
    assert!(result.warnings().is_empty());
}

#[test]
fn digest_tracks_edit_add_and_delete_deterministically() {
    let fixture = Fixture::new();
    fixture.write_project("v1\n");
    let first = fixture.load();
    let first_sha = first.sha256();
    assert_eq!(first.text(), "v1\n");

    fixture.write_project("v2\n");
    let edited = fixture.load();
    assert_ne!(edited.sha256(), first_sha);
    assert_eq!(edited.sha256(), Sha256Digest::from_bytes(b"v2\n"));

    fixture.write_local("local\n");
    let added = fixture.load();
    assert_ne!(added.sha256(), edited.sha256());
    assert_eq!(added.files().len(), 2);

    fs::remove_file(fixture.workspace.join(AGENTS_LOCAL_FILE_NAME)).unwrap();
    let deleted = fixture.load();
    assert_eq!(deleted.sha256(), edited.sha256());
    assert_eq!(
        deleted.files(),
        &[fixture.workspace.join(AGENTS_MD_FILE_NAME)]
    );

    fixture.write_global("global\n");
    let global_added = fixture.load();
    assert_ne!(global_added.sha256(), deleted.sha256());
    assert_eq!(
        global_added.files()[0],
        fixture.config_dir.join(AGENTS_MD_FILE_NAME)
    );

    fs::remove_file(fixture.workspace.join(AGENTS_MD_FILE_NAME)).unwrap();
    let only_global = fixture.load();
    assert_eq!(only_global.text(), "global\n");
    assert_eq!(only_global.sha256(), Sha256Digest::from_bytes(b"global\n"));
    assert_eq!(fixture.load(), only_global);
}

#[test]
fn claude_cursorrules_and_agents_directory_are_ignored() {
    let fixture = Fixture::new();
    fixture.write_project("project\n");
    Fixture::write(&fixture.workspace.join("CLAUDE.md"), "claude marker\n");
    Fixture::write(&fixture.workspace.join(".cursorrules"), "cursor marker\n");
    Fixture::write(
        &fixture.workspace.join(".agents").join(AGENTS_MD_FILE_NAME),
        "agents dir marker\n",
    );
    Fixture::write(
        &fixture
            .workspace
            .join(".agents")
            .join("skills")
            .join(AGENTS_MD_FILE_NAME),
        "skills marker\n",
    );
    let result = fixture.load();
    assert_eq!(
        result.files(),
        &[fixture.workspace.join(AGENTS_MD_FILE_NAME)]
    );
    assert_eq!(result.text(), "project\n");
    assert!(!result.text().contains("marker"));
    let chain = fixture.loader().chain_paths();
    assert!(
        chain
            .iter()
            .all(|path| !path.ends_with("CLAUDE.md") && !path.ends_with(".cursorrules"))
    );
    assert!(
        chain
            .iter()
            .all(|path| !path.starts_with(fixture.workspace.join(".agents")))
    );
}

#[test]
fn snapshot_event_carries_exact_digest_and_text() {
    let fixture = Fixture::new();
    fixture.write_project("project\n");
    let result = fixture.load();
    let snapshot = result.snapshot.clone();
    assert_eq!(
        snapshot.sha256,
        Sha256Digest::from_bytes(snapshot.text.as_bytes())
    );
    let event = result.to_snapshot_event();
    assert_eq!(
        event,
        SessionEvent::InstructionsSnapshot {
            sha256: snapshot.sha256,
            files: snapshot.files.clone(),
            text: snapshot.text.clone(),
        }
    );
    assert_eq!(result.clone().into_snapshot_event(), event);
}
