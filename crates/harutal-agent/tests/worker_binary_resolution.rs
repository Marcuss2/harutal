//! Deterministic tests for shared integration-test worker binary resolution.

#![expect(
    clippy::unwrap_used,
    reason = "integration test helpers treat panics as assertion failures"
)]

#[expect(
    dead_code,
    reason = "resolution tests exercise the pure helper; other test targets use the environment entry point"
)]
#[path = "common/worker.rs"]
mod worker;

use std::fs;
use std::path::{Path, PathBuf};

use worker::{resolve_from, worker_file_name};

fn write_worker(path: &Path) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, b"worker").unwrap();
}

fn test_executable(profile_dir: &Path) -> PathBuf {
    let exe = profile_dir.join("deps").join("agent-test");
    fs::create_dir_all(exe.parent().unwrap()).unwrap();
    exe
}

fn build_artifact_executable(profile_dir: &Path) -> PathBuf {
    let exe = profile_dir
        .join("build")
        .join("harutal-agent")
        .join("94487d6394207301")
        .join("out")
        .join("agent-test");
    fs::create_dir_all(exe.parent().unwrap()).unwrap();
    exe
}

#[test]
fn default_debug_layout_resolves_profile_sibling() {
    let temp = tempfile::tempdir().unwrap();
    let profile_dir = temp.path().join("target").join("debug");
    let exe = test_executable(&profile_dir);
    let expected = profile_dir.join(worker_file_name());
    write_worker(&expected);

    assert_eq!(resolve_from(None, &exe).unwrap(), expected);
}

#[test]
fn build_artifact_layout_resolves_profile_sibling() {
    let temp = tempfile::tempdir().unwrap();
    let profile_dir = temp.path().join("target").join("debug");
    let exe = build_artifact_executable(&profile_dir);
    let expected = profile_dir.join(worker_file_name());
    write_worker(&expected);

    assert_eq!(resolve_from(None, &exe).unwrap(), expected);
}

#[test]
fn relocated_target_path_with_spaces_resolves_profile_sibling() {
    let temp = tempfile::tempdir().unwrap();
    let profile_dir = temp.path().join("target dir with spaces").join("debug");
    let exe = test_executable(&profile_dir);
    let expected = profile_dir.join(worker_file_name());
    write_worker(&expected);

    assert_eq!(resolve_from(None, &exe).unwrap(), expected);
}

#[test]
fn target_triple_layout_resolves_profile_sibling() {
    let temp = tempfile::tempdir().unwrap();
    let profile_dir = temp
        .path()
        .join("target")
        .join("x86_64-unknown-linux-gnu")
        .join("debug");
    let exe = test_executable(&profile_dir);
    let expected = profile_dir.join(worker_file_name());
    write_worker(&expected);

    assert_eq!(resolve_from(None, &exe).unwrap(), expected);
}

#[test]
fn release_profile_does_not_fall_back_to_debug_worker() {
    let temp = tempfile::tempdir().unwrap();
    let debug_worker = temp
        .path()
        .join("target")
        .join("debug")
        .join(worker_file_name());
    write_worker(&debug_worker);
    let release_dir = temp.path().join("target").join("release");
    let exe = test_executable(&release_dir);

    let error = resolve_from(None, &exe).unwrap_err();
    let message = error.to_string();
    assert!(message.contains("profile `release`"), "{message}");
    assert!(message.contains("--release"), "{message}");

    let release_worker = release_dir.join(worker_file_name());
    write_worker(&release_worker);
    assert_eq!(resolve_from(None, &exe).unwrap(), release_worker);
}

#[test]
fn stale_default_layout_worker_does_not_mask_missing_worker() {
    let temp = tempfile::tempdir().unwrap();
    let stale = temp
        .path()
        .join("repo")
        .join("target")
        .join("debug")
        .join(worker_file_name());
    write_worker(&stale);
    let relocated_profile = temp.path().join("relocated").join("debug");
    let exe = test_executable(&relocated_profile);

    let error = resolve_from(None, &exe).unwrap_err();
    let message = error.to_string();
    assert!(
        message.contains("missing in the test profile directory"),
        "{message}"
    );
    assert!(!message.contains(&stale.display().to_string()), "{message}");
}

#[test]
fn explicit_override_wins_even_with_spaces() {
    let temp = tempfile::tempdir().unwrap();
    let profile_dir = temp.path().join("target").join("debug");
    let exe = test_executable(&profile_dir);
    let sibling = profile_dir.join(worker_file_name());
    write_worker(&sibling);
    let override_path = temp.path().join("override dir").join("custom worker");
    write_worker(&override_path);

    assert_eq!(
        resolve_from(Some(&override_path), &exe).unwrap(),
        override_path
    );
}

#[test]
fn invalid_explicit_override_is_reported() {
    let temp = tempfile::tempdir().unwrap();
    let profile_dir = temp.path().join("target").join("debug");
    let exe = test_executable(&profile_dir);
    write_worker(&profile_dir.join(worker_file_name()));
    let missing = temp.path().join("missing worker");

    let error = resolve_from(Some(&missing), &exe).unwrap_err();
    let message = error.to_string();
    assert!(
        message.contains("invalid explicit worker binary override"),
        "{message}"
    );
    assert!(
        message.contains(&missing.display().to_string()),
        "{message}"
    );
}
