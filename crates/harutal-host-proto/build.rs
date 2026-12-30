//! Computes `HARUTAL_BUILD_VERSION` for `harutal-host-proto` (ADR 0051).
//!
//! Version rules:
//! - Clean tagged release (`PROFILE == "release"`, clean tree, exact `v<version>` tag) or
//!   `HARUTAL_RELEASE=1`: `<CARGO_PKG_VERSION>`.
//! - Off-tag or dirty release build: `<version>+<short-sha>[.dirty.<tree-hash8>]`.
//! - Local debug build: `<version>+dev.<short-sha>.<tree-hash8>`.
//! - Git unavailable: `+dev.unknown` (debug) or `+unknown` (release), unless
//!   `HARUTAL_RELEASE=1` forces the clean version.

use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use sha2::{Digest as _, Sha256};

fn main() {
    println!("cargo:rerun-if-env-changed=HARUTAL_RELEASE");
    println!("cargo:rerun-if-changed=build.rs");

    let manifest_dir = match env::var("CARGO_MANIFEST_DIR") {
        Ok(dir) => PathBuf::from(dir),
        Err(_) => PathBuf::from("."),
    };

    emit_git_watches(&manifest_dir);
    emit_workspace_source_watches(&manifest_dir);

    let version = env::var("CARGO_PKG_VERSION").unwrap_or_else(|_| "0.0.0".to_owned());
    let profile = env::var("PROFILE").unwrap_or_else(|_| "debug".to_owned());
    let release_override = env::var("HARUTAL_RELEASE").is_ok_and(|value| value == "1");

    let build_version = compute_build_version(&manifest_dir, &version, &profile, release_override);
    println!("cargo:rustc-env=HARUTAL_BUILD_VERSION={build_version}");
}

fn compute_build_version(
    manifest_dir: &Path,
    version: &str,
    profile: &str,
    release_override: bool,
) -> String {
    if release_override {
        return version.to_owned();
    }
    let is_release = profile == "release";
    let Some(repo) = git_repo_root(manifest_dir) else {
        return fallback_version(version, is_release);
    };
    if is_release {
        compute_release_version(&repo, version)
    } else {
        compute_debug_version(&repo, version)
    }
}

fn fallback_version(version: &str, is_release: bool) -> String {
    if is_release {
        format!("{version}+unknown")
    } else {
        format!("{version}+dev.unknown")
    }
}

fn compute_release_version(repo: &Path, version: &str) -> String {
    let Some(short_sha) = git_short_sha(repo) else {
        return format!("{version}+unknown");
    };
    let Some(status) = git_bytes(repo, &["status", "--porcelain"]) else {
        return format!("{version}+unknown");
    };
    if is_clean(&status) {
        if git_has_exact_tag(repo, version) {
            return version.to_owned();
        }
        format!("{version}+{short_sha}")
    } else {
        let Some(diff) = git_bytes(repo, &["diff", "HEAD"]) else {
            return format!("{version}+unknown");
        };
        let hash8 = hash8(&[status.as_slice(), diff.as_slice()]);
        format!("{version}+{short_sha}.dirty.{hash8}")
    }
}

fn compute_debug_version(repo: &Path, version: &str) -> String {
    let Some(short_sha) = git_short_sha(repo) else {
        return format!("{version}+dev.unknown");
    };
    let Some(status) = git_bytes(repo, &["status", "--porcelain"]) else {
        return format!("{version}+dev.unknown");
    };
    let hash8 = if is_clean(&status) {
        hash8(&[b"clean"])
    } else {
        let Some(diff) = git_bytes(repo, &["diff", "HEAD"]) else {
            return format!("{version}+dev.unknown");
        };
        hash8(&[status.as_slice(), diff.as_slice()])
    };
    format!("{version}+dev.{short_sha}.{hash8}")
}

fn is_clean(status: &[u8]) -> bool {
    status.iter().all(u8::is_ascii_whitespace)
}

fn git_repo_root(manifest_dir: &Path) -> Option<PathBuf> {
    let output = run_git(manifest_dir, &["rev-parse", "--show-toplevel"])?;
    let text = String::from_utf8(output.stdout).ok()?;
    let trimmed = text.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(PathBuf::from(trimmed))
    }
}

fn git_short_sha(repo: &Path) -> Option<String> {
    let output = run_git(repo, &["rev-parse", "--short", "HEAD"])?;
    let text = String::from_utf8(output.stdout).ok()?;
    let trimmed = text.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_owned())
    }
}

fn git_has_exact_tag(repo: &Path, version: &str) -> bool {
    let expected = format!("v{version}");
    let Some(output) = run_git(repo, &["tag", "--points-at", "HEAD"]) else {
        return false;
    };
    let Ok(text) = String::from_utf8(output.stdout) else {
        return false;
    };
    text.lines().any(|tag| tag.trim() == expected)
}

fn git_bytes(repo: &Path, args: &[&str]) -> Option<Vec<u8>> {
    run_git(repo, args).map(|output| output.stdout)
}

fn run_git(repo: &Path, args: &[&str]) -> Option<Output> {
    let output = Command::new("git")
        .args(args)
        .current_dir(repo)
        // Avoid refreshing `.git/index` while probing status, which would create a rebuild loop.
        .env("GIT_OPTIONAL_LOCKS", "0")
        .output()
        .ok()?;
    if output.status.success() {
        Some(output)
    } else {
        None
    }
}

fn hash8(parts: &[&[u8]]) -> String {
    let mut hasher = Sha256::new();
    for part in parts {
        hasher.update(part);
    }
    let digest = hasher.finalize();
    let bytes: &[u8] = digest.as_ref();
    let mut out = String::with_capacity(8);
    for byte in bytes.iter().take(4) {
        out.push_str(&format!("{byte:02x}"));
    }
    out
}

fn emit_workspace_source_watches(manifest_dir: &Path) {
    let Some(repo) = git_repo_root(manifest_dir) else {
        return;
    };
    let mut watched: Vec<PathBuf> = Vec::new();
    for root_file in ["Cargo.toml", "Cargo.lock"] {
        let candidate = repo.join(root_file);
        if candidate.is_file() {
            watched.push(candidate);
        }
    }
    let crates_dir = repo.join("crates");
    if crates_dir.is_dir() {
        collect_source_files(&crates_dir, &mut watched);
    }
    watched.sort();
    watched.dedup();
    for path in watched {
        println!("cargo:rerun-if-changed={}", path.display());
    }
}

fn collect_source_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if name == "target" || name.starts_with('.') {
            continue;
        }
        if path.is_dir() {
            collect_source_files(&path, out);
        } else if path.is_file()
            && matches!(
                path.extension().and_then(|ext| ext.to_str()),
                Some("rs" | "toml")
            )
        {
            out.push(path);
        }
    }
}

fn emit_git_watches(manifest_dir: &Path) {
    let mut watched: Vec<PathBuf> = Vec::new();
    if let Some(git_entry) = find_git_entry(manifest_dir) {
        if git_entry.is_dir() {
            push_git_files(&git_entry, &mut watched);
        } else if let Some(git_dir) = resolve_git_dir(&git_entry) {
            push_git_files(&git_dir, &mut watched);
            if let Some(common_dir) = resolve_common_dir(&git_dir) {
                push_git_file(&common_dir, "packed-refs", &mut watched);
            }
        }
    }
    watched.sort();
    watched.dedup();
    for path in watched {
        println!("cargo:rerun-if-changed={}", path.display());
    }
}

fn find_git_entry(manifest_dir: &Path) -> Option<PathBuf> {
    manifest_dir
        .ancestors()
        .map(|dir| dir.join(".git"))
        .find(|candidate| candidate.exists())
}

fn resolve_git_dir(git_entry: &Path) -> Option<PathBuf> {
    let contents = fs::read_to_string(git_entry).ok()?;
    let line = contents.lines().next()?.trim();
    let rest = line.strip_prefix("gitdir:")?.trim();
    let path = PathBuf::from(rest);
    if path.is_absolute() {
        Some(path)
    } else {
        git_entry.parent().map(|parent| parent.join(path))
    }
}

fn resolve_common_dir(git_dir: &Path) -> Option<PathBuf> {
    let commondir_file = git_dir.join("commondir");
    if !commondir_file.is_file() {
        return None;
    }
    let contents = fs::read_to_string(commondir_file).ok()?;
    let trimmed = contents.trim();
    if trimmed.is_empty() {
        return None;
    }
    let path = PathBuf::from(trimmed);
    if path.is_absolute() {
        Some(path)
    } else {
        Some(git_dir.join(path))
    }
}

fn push_git_files(dir: &Path, watched: &mut Vec<PathBuf>) {
    for name in ["HEAD", "index", "packed-refs"] {
        push_git_file(dir, name, watched);
    }
}

fn push_git_file(dir: &Path, name: &str, watched: &mut Vec<PathBuf>) {
    let path = dir.join(name);
    if path.is_file() {
        let normalized = fs::canonicalize(&path).unwrap_or(path);
        watched.push(normalized);
    }
}
