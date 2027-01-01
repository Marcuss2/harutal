//! ADR 0054 SDK generation, typed decode, Monty projection, and worker round-trip tests.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::Mutex;
use std::time::Duration;

use harutal_core::content::ProgramValue;
use harutal_core::error::ToolError;
use harutal_core::ids::{CallId, Sha256Digest, ToolName};
use harutal_core::tools::{
    FieldSpec, FsGrepArgs, FsGrepMatch, FsGrepOutput, FsReadArgs, FsReadOutput, GitDiffArgs,
    GitDiffFile, GitDiffOutput, GitLogArgs, GitLogCommit, GitLogOutput, GitShowArgs, GitShowOutput,
    GitStatusArgs, GitStatusEntry, GitStatusOutput, HostToolCall, HostToolOutput, ParamSpec,
    RunLimits, RunOutcome, RunSpec, ToolAnnotations, ToolDescriptor, ValueType,
};
use harutal_core::traits::{BindingHost, CancelToken, CodeRuntime as _};
use serde_json::{Value, json};

use crate::protocol::{decode_tool_call, host_output_to_monty};
use crate::sdk::{generate_sdk, validate_call};
use crate::{MontyRuntime, MontyRuntimeConfig};

fn tool_name(name: &str) -> ToolName {
    ToolName::try_new(name.to_owned()).unwrap()
}

fn param(name: &str, ty: ValueType, required: bool) -> ParamSpec {
    ParamSpec {
        name: name.to_owned(),
        ty,
        required,
        description: format!("{name} field"),
    }
}

fn field(name: &str, ty: ValueType, required: bool) -> FieldSpec {
    FieldSpec {
        name: name.to_owned(),
        ty,
        required,
        description: format!("{name} result"),
    }
}

fn object(name: &str, fields: Vec<FieldSpec>) -> ValueType {
    ValueType::Object {
        name: name.to_owned(),
        fields,
    }
}

fn list(inner: ValueType) -> ValueType {
    ValueType::List(Box::new(inner))
}

fn descriptor(name: &str, params: Vec<ParamSpec>, returns: ValueType) -> ToolDescriptor {
    ToolDescriptor {
        name: tool_name(name),
        display_name: name.to_owned(),
        description: format!("Descriptor for {name}"),
        params,
        returns,
        annotations: ToolAnnotations {
            read_only: true,
            destructive: false,
            idempotent: true,
            open_world: false,
        },
        version: "1".to_owned(),
    }
}

fn git_status_entry_type() -> ValueType {
    object(
        "GitStatusEntry",
        vec![
            field("path", ValueType::Str, true),
            field("status", ValueType::Str, true),
        ],
    )
}

fn diff_file_type() -> ValueType {
    object(
        "GitDiffFile",
        vec![
            field("path", ValueType::Str, true),
            field("status", ValueType::Str, true),
            field("insertions", ValueType::Int, true),
            field("deletions", ValueType::Int, true),
        ],
    )
}

fn git_descriptors() -> Vec<ToolDescriptor> {
    vec![
        descriptor(
            "git.status",
            vec![
                param("include_untracked", ValueType::Bool, false),
                param("limit", ValueType::Int, false),
            ],
            object(
                "GitStatusResult",
                vec![
                    field("branch", ValueType::Str, false),
                    field("head_oid", ValueType::Str, false),
                    field("detached", ValueType::Bool, true),
                    field("ahead", ValueType::Int, false),
                    field("behind", ValueType::Int, false),
                    field("staged", list(git_status_entry_type()), true),
                    field("unstaged", list(git_status_entry_type()), true),
                    field("untracked", list(ValueType::Str), true),
                    field("truncated", ValueType::Bool, true),
                ],
            ),
        ),
        descriptor(
            "git.diff",
            vec![
                param("base", ValueType::Str, false),
                param("target", ValueType::Str, false),
                param("staged", ValueType::Bool, false),
                param("paths", list(ValueType::Str), false),
                param("stat_only", ValueType::Bool, false),
                param("context_lines", ValueType::Int, false),
                param("max_bytes", ValueType::Int, false),
            ],
            object(
                "GitDiffResult",
                vec![
                    field("files", list(diff_file_type()), true),
                    field("patch", ValueType::Str, false),
                    field("truncated", ValueType::Bool, true),
                    field("total_bytes", ValueType::Int, true),
                ],
            ),
        ),
        descriptor(
            "git.log",
            vec![
                param("limit", ValueType::Int, false),
                param("rev", ValueType::Str, false),
                param("path", ValueType::Str, false),
                param("stat", ValueType::Bool, false),
            ],
            object(
                "GitLogResult",
                vec![
                    field(
                        "commits",
                        list(object(
                            "GitLogCommit",
                            vec![
                                field("oid", ValueType::Str, true),
                                field("short_oid", ValueType::Str, true),
                                field("author", ValueType::Str, true),
                                field("timestamp", ValueType::Str, true),
                                field("subject", ValueType::Str, true),
                                field("files_changed", ValueType::Int, false),
                                field("insertions", ValueType::Int, false),
                                field("deletions", ValueType::Int, false),
                            ],
                        )),
                        true,
                    ),
                    field("truncated", ValueType::Bool, true),
                ],
            ),
        ),
        descriptor(
            "git.show",
            vec![
                param("rev", ValueType::Str, false),
                param("path", ValueType::Str, false),
                param("stat_only", ValueType::Bool, false),
                param("max_bytes", ValueType::Int, false),
            ],
            object(
                "GitShowResult",
                vec![
                    field("oid", ValueType::Str, true),
                    field("short_oid", ValueType::Str, true),
                    field("author", ValueType::Str, true),
                    field("timestamp", ValueType::Str, true),
                    field("subject", ValueType::Str, true),
                    field("body", ValueType::Str, true),
                    field("files", list(diff_file_type()), true),
                    field("patch", ValueType::Str, false),
                    field("truncated", ValueType::Bool, true),
                    field("total_bytes", ValueType::Int, true),
                ],
            ),
        ),
    ]
}

fn upgraded_fs_descriptors() -> Vec<ToolDescriptor> {
    vec![
        descriptor(
            "fs.read",
            vec![
                param("path", ValueType::Str, true),
                param("offset", ValueType::Int, false),
                param("limit", ValueType::Int, false),
                param("end_line", ValueType::Int, false),
            ],
            object(
                "FsReadResult",
                vec![
                    field("content", ValueType::Str, true),
                    field("start_line", ValueType::Int, true),
                    field("end_line", ValueType::Int, true),
                    field("total_lines", ValueType::Int, true),
                    field("truncated", ValueType::Bool, true),
                    field("sha256", ValueType::Str, true),
                ],
            ),
        ),
        descriptor(
            "fs.grep",
            vec![
                param("pattern", ValueType::Str, true),
                param("path", ValueType::Str, false),
                param("paths", list(ValueType::Str), false),
                param("glob", ValueType::Str, false),
                param("limit", ValueType::Int, false),
                param("include_ignored", ValueType::Bool, false),
                param("before_context", ValueType::Int, false),
                param("after_context", ValueType::Int, false),
            ],
            object(
                "FsGrepResult",
                vec![
                    field(
                        "matches",
                        list(object(
                            "FsGrepMatch",
                            vec![
                                field("path", ValueType::Str, true),
                                field("line", ValueType::Int, true),
                                field("text", ValueType::Str, true),
                                field("before", list(ValueType::Str), false),
                                field("after", list(ValueType::Str), false),
                            ],
                        )),
                        true,
                    ),
                    field("truncated", ValueType::Bool, true),
                ],
            ),
        ),
    ]
}

fn all_descriptors() -> Vec<ToolDescriptor> {
    let mut all = git_descriptors();
    all.extend(upgraded_fs_descriptors());
    all
}

fn kwargs(pairs: &[(&str, Value)]) -> BTreeMap<String, Value> {
    pairs
        .iter()
        .map(|(key, value)| ((*key).to_owned(), value.clone()))
        .collect()
}

fn descriptor_by<'a>(all: &'a [ToolDescriptor], name: &str) -> &'a ToolDescriptor {
    all.iter()
        .find(|d| d.name.as_ref() == name)
        .expect("descriptor exists in fixture")
}

#[test]
fn adr0054_sdk_renders_git_namespace_and_new_fs_params() {
    let all = all_descriptors();
    let sdk = generate_sdk(&all);
    assert_eq!(sdk.sha256, Sha256Digest::from_bytes(sdk.source.as_bytes()));
    assert_eq!(generate_sdk(&all), sdk);

    for expected in [
        "# tools.git.status:",
        "async def status(*, include_untracked: bool | None = None, limit: int | None = None) -> GitStatusResult: ...",
        "# tools.git.diff:",
        "async def diff(*, base: str | None = None, target: str | None = None, staged: bool | None = None, paths: list[str] | None = None, stat_only: bool | None = None, context_lines: int | None = None, max_bytes: int | None = None) -> GitDiffResult: ...",
        "# tools.git.log:",
        "async def log(*, limit: int | None = None, rev: str | None = None, path: str | None = None, stat: bool | None = None) -> GitLogResult: ...",
        "# tools.git.show:",
        "async def show(*, rev: str | None = None, path: str | None = None, stat_only: bool | None = None, max_bytes: int | None = None) -> GitShowResult: ...",
        "async def read(*, path: str, offset: int | None = None, limit: int | None = None, end_line: int | None = None) -> FsReadResult: ...",
        "paths: list[str] | None = None",
        "before_context: int | None = None",
        "after_context: int | None = None",
        "before: NotRequired[list[str] | None]",
        "after: NotRequired[list[str] | None]",
        "patch: NotRequired[str | None]",
        "class GitDiffFile(TypedDict):",
        "files_changed: NotRequired[int | None]",
    ] {
        assert!(
            sdk.source.contains(expected),
            "SDK missing `{expected}`:\n{}",
            sdk.source
        );
    }
}

#[test]
fn adr0054_kwargs_decode_to_typed_git_and_fs_calls_and_reject_bad_shapes() {
    let all = all_descriptors();
    let cases: Vec<(&str, BTreeMap<String, Value>, HostToolCall)> = vec![
        (
            "git.status",
            kwargs(&[("include_untracked", json!(false)), ("limit", json!(50))]),
            HostToolCall::GitStatus(GitStatusArgs {
                include_untracked: Some(false),
                limit: Some(50),
            }),
        ),
        (
            "git.status",
            BTreeMap::new(),
            HostToolCall::GitStatus(GitStatusArgs::default()),
        ),
        (
            "git.diff",
            kwargs(&[
                ("base", json!("main")),
                ("target", json!("feature")),
                ("paths", json!(["src/lib.rs", "docs"])),
                ("context_lines", json!(0)),
                ("max_bytes", json!(4096)),
            ]),
            HostToolCall::GitDiff(GitDiffArgs {
                base: Some("main".to_owned()),
                target: Some("feature".to_owned()),
                staged: None,
                paths: Some(vec!["src/lib.rs".to_owned(), "docs".to_owned()]),
                stat_only: None,
                context_lines: Some(0),
                max_bytes: Some(4096),
            }),
        ),
        (
            "git.diff",
            kwargs(&[("staged", json!(true)), ("stat_only", json!(true))]),
            HostToolCall::GitDiff(GitDiffArgs {
                staged: Some(true),
                stat_only: Some(true),
                ..Default::default()
            }),
        ),
        (
            "git.log",
            kwargs(&[
                ("limit", json!(5)),
                ("rev", json!("HEAD~2")),
                ("path", json!("crates")),
                ("stat", json!(true)),
            ]),
            HostToolCall::GitLog(GitLogArgs {
                limit: Some(5),
                rev: Some("HEAD~2".to_owned()),
                path: Some("crates".to_owned()),
                stat: Some(true),
            }),
        ),
        (
            "git.show",
            kwargs(&[
                ("rev", json!("v1.0")),
                ("path", json!("a.txt")),
                ("max_bytes", json!(1024)),
            ]),
            HostToolCall::GitShow(GitShowArgs {
                rev: Some("v1.0".to_owned()),
                path: Some("a.txt".to_owned()),
                stat_only: None,
                max_bytes: Some(1024),
            }),
        ),
        (
            "fs.read",
            kwargs(&[
                ("path", json!("a.rs")),
                ("offset", json!(2)),
                ("end_line", json!(8)),
            ]),
            HostToolCall::FsRead(FsReadArgs {
                path: "a.rs".to_owned(),
                offset: Some(2),
                limit: None,
                end_line: Some(8),
                force: None,
            }),
        ),
        (
            "fs.grep",
            kwargs(&[
                ("pattern", json!("fn main")),
                ("paths", json!(["src", "tests"])),
                ("before_context", json!(2)),
                ("after_context", json!(3)),
            ]),
            HostToolCall::FsGrep(FsGrepArgs {
                pattern: "fn main".to_owned(),
                path: None,
                paths: Some(vec!["src".to_owned(), "tests".to_owned()]),
                glob: None,
                limit: None,
                include_ignored: None,
                before_context: Some(2),
                after_context: Some(3),
            }),
        ),
    ];

    for (name, args, expected) in cases {
        let desc = descriptor_by(&all, name);
        validate_call(desc, &[], &args).unwrap();
        let decoded = decode_tool_call(
            desc,
            &crate::protocol::CallArguments {
                positional: Vec::new(),
                kwargs: args,
            },
        )
        .unwrap();
        assert_eq!(decoded, expected);
        assert_eq!(decoded.tool_name().as_ref(), name);
        // Positional and single-dict calling conventions are always rejected.
        assert!(matches!(
            validate_call(desc, &[json!({})], &BTreeMap::new()),
            Err(ToolError::Validation { .. })
        ));
    }

    for (name, bad_kwargs) in [
        ("git.diff", kwargs(&[("staged", json!("yes"))])),
        ("git.diff", kwargs(&[("paths", json!("src"))])),
        ("git.diff", kwargs(&[("paths", json!([123]))])),
        ("git.diff", kwargs(&[("unknown", json!(1))])),
        ("git.log", kwargs(&[("limit", json!("twenty"))])),
        ("git.status", kwargs(&[("include_untracked", json!(1))])),
        ("git.show", kwargs(&[("rev", json!(7))])),
        (
            "fs.read",
            kwargs(&[("path", json!("a")), ("end_line", json!("4"))]),
        ),
        (
            "fs.grep",
            kwargs(&[("pattern", json!("x")), ("paths", json!([true]))]),
        ),
        (
            "fs.grep",
            kwargs(&[("pattern", json!("x")), ("before_context", json!(true))]),
        ),
    ] {
        let desc = descriptor_by(&all, name);
        assert!(
            matches!(
                decode_tool_call(
                    desc,
                    &crate::protocol::CallArguments {
                        positional: Vec::new(),
                        kwargs: bad_kwargs,
                    },
                ),
                Err(ToolError::Validation { .. })
            ),
            "`{name}` accepted invalid kwargs"
        );
    }
}

#[test]
fn adr0054_host_outputs_round_trip_json_and_monty_projection() {
    let oid: harutal_core::subagent::GitCommitOid =
        harutal_core::subagent::GitCommitOid::from_hex(&"ab".repeat(20)).unwrap();
    let timestamp = serde_json::from_value(json!("2026-12-31T10:20:30.123Z")).unwrap();
    let outputs = vec![
        HostToolOutput::GitStatus(GitStatusOutput {
            branch: Some("main".to_owned()),
            head_oid: Some(oid),
            detached: false,
            ahead: Some(1),
            behind: Some(2),
            staged: vec![GitStatusEntry {
                path: "a.rs".to_owned(),
                status: "M".to_owned(),
            }],
            unstaged: vec![],
            untracked: vec!["new.txt".to_owned()],
            truncated: false,
        }),
        HostToolOutput::GitDiff(GitDiffOutput {
            files: vec![GitDiffFile {
                path: "a.rs".to_owned(),
                status: "M".to_owned(),
                insertions: 3,
                deletions: 1,
            }],
            patch: None,
            truncated: false,
            total_bytes: 0,
        }),
        HostToolOutput::GitLog(GitLogOutput {
            commits: vec![GitLogCommit {
                oid,
                short_oid: "abababab".to_owned(),
                author: "A U Thor <a@example.com>".to_owned(),
                timestamp,
                subject: "subject".to_owned(),
                files_changed: Some(1),
                insertions: Some(3),
                deletions: Some(1),
            }],
            truncated: true,
        }),
        HostToolOutput::GitShow(GitShowOutput {
            oid,
            short_oid: "abababab".to_owned(),
            author: "A U Thor <a@example.com>".to_owned(),
            timestamp,
            subject: "subject".to_owned(),
            body: "body line".to_owned(),
            files: vec![],
            patch: Some("+line".to_owned()),
            truncated: false,
            total_bytes: 5,
        }),
        HostToolOutput::FsGrep(FsGrepOutput {
            matches: vec![
                FsGrepMatch {
                    path: "a.rs".to_owned(),
                    line: 2,
                    text: "two".to_owned(),
                    before: Some(vec!["one".to_owned()]),
                    after: None,
                },
                FsGrepMatch {
                    path: "a.rs".to_owned(),
                    line: 5,
                    text: "five".to_owned(),
                    before: None,
                    after: None,
                },
            ],
            truncated: false,
        }),
    ];

    for output in outputs {
        let json = serde_json::to_value(&output).unwrap();
        let restored: HostToolOutput = serde_json::from_value(json).unwrap();
        assert_eq!(restored, output);
        let monty = host_output_to_monty(&output, 1024 * 1024).unwrap();
        let pairs = monty.as_ref().pairs().unwrap();
        let keys: Vec<&str> = pairs.iter().filter_map(|(key, _)| key.as_str()).collect();
        assert!(!keys.contains(&"tool") && !keys.contains(&"result"));
    }
}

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

struct GitRoundTripHost {
    calls: Mutex<Vec<HostToolCall>>,
}

impl GitRoundTripHost {
    fn new() -> Self {
        Self {
            calls: Mutex::new(Vec::new()),
        }
    }

    fn calls(&self) -> Vec<HostToolCall> {
        self.calls
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }
}

impl BindingHost for GitRoundTripHost {
    fn invoke(
        &self,
        _call_id: CallId,
        call: HostToolCall,
        _cancel: CancelToken,
    ) -> Pin<Box<dyn Future<Output = Result<HostToolOutput, ToolError>> + Send + '_>> {
        self.calls
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .push(call.clone());
        let output = match call {
            HostToolCall::GitStatus(args) => {
                let limit = args.limit.unwrap_or(200);
                HostToolOutput::GitStatus(GitStatusOutput {
                    branch: Some("feature/x".to_owned()),
                    head_oid: Some(
                        harutal_core::subagent::GitCommitOid::from_hex(&"12".repeat(20)).unwrap(),
                    ),
                    detached: false,
                    ahead: Some(2),
                    behind: Some(0),
                    staged: vec![GitStatusEntry {
                        path: format!("staged-{limit}.rs"),
                        status: "M".to_owned(),
                    }],
                    unstaged: vec![],
                    untracked: vec![],
                    truncated: false,
                })
            }
            HostToolCall::GitDiff(args) => {
                let base = args.base.unwrap_or_else(|| "worktree".to_owned());
                let patch = format!("diff {base} context={}", args.context_lines.unwrap_or(3));
                HostToolOutput::GitDiff(GitDiffOutput {
                    total_bytes: if args.stat_only.unwrap_or(false) {
                        0
                    } else {
                        patch.len() as u64
                    },
                    patch: if args.stat_only.unwrap_or(false) {
                        None
                    } else {
                        Some(patch)
                    },
                    truncated: false,
                    files: vec![GitDiffFile {
                        path: "src/lib.rs".to_owned(),
                        status: "M".to_owned(),
                        insertions: 4,
                        deletions: 2,
                    }],
                })
            }
            HostToolCall::GitLog(args) => {
                let subject = format!("log:{}", args.rev.unwrap_or_else(|| "HEAD".to_owned()));
                HostToolOutput::GitLog(GitLogOutput {
                    commits: vec![GitLogCommit {
                        oid: harutal_core::subagent::GitCommitOid::from_hex(&"34".repeat(20))
                            .unwrap(),
                        short_oid: "34343434".to_owned(),
                        author: "Author <a@example.com>".to_owned(),
                        timestamp: serde_json::from_value(json!("2026-12-31T00:00:00.000Z"))
                            .unwrap(),
                        subject,
                        files_changed: args.stat.map(|_| 1),
                        insertions: args.stat.map(|_| 2),
                        deletions: args.stat.map(|_| 3),
                    }],
                    truncated: false,
                })
            }
            HostToolCall::GitShow(args) => HostToolOutput::GitShow(GitShowOutput {
                oid: harutal_core::subagent::GitCommitOid::from_hex(&"56".repeat(20)).unwrap(),
                short_oid: "56565656".to_owned(),
                author: "Author <a@example.com>".to_owned(),
                timestamp: serde_json::from_value(json!("2026-12-31T00:00:00.000Z")).unwrap(),
                subject: format!("show:{}", args.rev.unwrap_or_else(|| "HEAD".to_owned())),
                body: "line one\nline two".to_owned(),
                files: vec![],
                patch: if args.stat_only.unwrap_or(false) {
                    None
                } else {
                    Some("+patch".to_owned())
                },
                truncated: false,
                total_bytes: 6,
            }),
            HostToolCall::FsRead(args) => HostToolOutput::FsRead(FsReadOutput {
                content: format!(
                    "read:{}..{}",
                    args.offset.unwrap_or(1),
                    args.end_line.unwrap_or(0)
                ),
                start_line: args.offset.unwrap_or(1),
                end_line: args.end_line.unwrap_or(1),
                total_lines: 10,
                truncated: false,
                sha256: Sha256Digest::from_bytes(b"sha"),
            }),
            HostToolCall::FsGrep(args) => HostToolOutput::FsGrep(FsGrepOutput {
                matches: vec![FsGrepMatch {
                    path: args
                        .paths
                        .as_ref()
                        .and_then(|paths| paths.first().cloned())
                        .unwrap_or_else(|| "default.rs".to_owned()),
                    line: 3,
                    text: "match".to_owned(),
                    before: args
                        .before_context
                        .filter(|n| *n > 0)
                        .map(|_| vec!["before-line".to_owned()]),
                    after: args
                        .after_context
                        .filter(|n| *n > 0)
                        .map(|_| vec!["after-line".to_owned()]),
                }],
                truncated: false,
            }),
            other => {
                return Box::pin(async move {
                    Err(ToolError::Validation {
                        message: format!("unexpected call {}", other.tool_name()),
                    })
                });
            }
        };
        Box::pin(async move { Ok(output) })
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn adr0054_git_and_fs_tools_round_trip_through_live_monty_worker() {
    let runtime = MontyRuntime::new(
        MontyRuntimeConfig::new(worker_binary())
            .with_tools(all_descriptors())
            .with_max_workers(2),
    )
    .await
    .unwrap();
    let session_id: harutal_core::ids::SessionId =
        serde_json::from_value(json!("0190a5c0-0000-7000-8000-000000000099")).unwrap();
    let host = GitRoundTripHost::new();

    let program = r#"
import asyncio
s = await tools.git.status(include_untracked=False, limit=7)
d1, d2, l, sh = await asyncio.gather(
    tools.git.diff(base="main", target="topic", paths=["src"], context_lines=0, max_bytes=500),
    tools.git.diff(staged=True, stat_only=True),
    tools.git.log(limit=3, rev="v1", path="src", stat=True),
    tools.git.show(rev="abc", stat_only=True),
)
r = await tools.fs.read(path="a.rs", offset=2, end_line=5)
g1 = await tools.fs.grep(pattern="match", paths=["src", "tests"], before_context=2, after_context=1)
g2 = await tools.fs.grep(pattern="match")
[
    s["branch"],
    s["staged"][0]["path"],
    s["head_oid"],
    d1["patch"].startswith("diff main"),
    d2["patch"] is None and d2["total_bytes"] == 0,
    l["commits"][0]["subject"],
    l["commits"][0]["files_changed"],
    sh["patch"] is None and sh["body"] == "line one\nline two",
    r["content"],
    g1["matches"][0]["path"] and g1["matches"][0]["before"][0] == "before-line" and g1["matches"][0]["after"][0] == "after-line",
    "before" not in g2["matches"][0] and "after" not in g2["matches"][0],
]
"#;
    let outcome = runtime
        .run(
            RunSpec {
                program: program.to_owned(),
                cwd: PathBuf::from("/workspace"),
                timeout: Duration::from_secs(10),
                limits: RunLimits::default(),
                state_owner: session_id,
                memory: Default::default(),
            },
            &host,
            CancelToken::new(),
        )
        .await;

    let RunOutcome::Success {
        value: Some(ProgramValue::List(values)),
        ..
    } = outcome
    else {
        panic!("expected list success, got {outcome:?}");
    };
    assert_eq!(
        values,
        vec![
            ProgramValue::Str("feature/x".to_owned()),
            ProgramValue::Str("staged-7.rs".to_owned()),
            ProgramValue::Str("12".repeat(20)),
            ProgramValue::Bool(true),
            ProgramValue::Bool(true),
            ProgramValue::Str("log:v1".to_owned()),
            ProgramValue::Int(1),
            ProgramValue::Bool(true),
            ProgramValue::Str("read:2..5".to_owned()),
            ProgramValue::Bool(true),
            ProgramValue::Bool(true),
        ]
    );

    let calls = host.calls();
    assert_eq!(calls.len(), 8);
    assert_eq!(
        calls[0],
        HostToolCall::GitStatus(GitStatusArgs {
            include_untracked: Some(false),
            limit: Some(7),
        })
    );
    assert_eq!(
        calls[1],
        HostToolCall::GitDiff(GitDiffArgs {
            base: Some("main".to_owned()),
            target: Some("topic".to_owned()),
            paths: Some(vec!["src".to_owned()]),
            context_lines: Some(0),
            max_bytes: Some(500),
            ..Default::default()
        })
    );
    assert_eq!(
        calls[2],
        HostToolCall::GitDiff(GitDiffArgs {
            staged: Some(true),
            stat_only: Some(true),
            ..Default::default()
        })
    );
    assert_eq!(
        calls[3],
        HostToolCall::GitLog(GitLogArgs {
            limit: Some(3),
            rev: Some("v1".to_owned()),
            path: Some("src".to_owned()),
            stat: Some(true),
        })
    );
    assert_eq!(
        calls[4],
        HostToolCall::GitShow(GitShowArgs {
            rev: Some("abc".to_owned()),
            stat_only: Some(true),
            ..Default::default()
        })
    );
    assert_eq!(
        calls[5],
        HostToolCall::FsRead(FsReadArgs {
            path: "a.rs".to_owned(),
            offset: Some(2),
            limit: None,
            end_line: Some(5),
            force: None,
        })
    );
    assert_eq!(
        calls[6],
        HostToolCall::FsGrep(FsGrepArgs {
            pattern: "match".to_owned(),
            path: None,
            paths: Some(vec!["src".to_owned(), "tests".to_owned()]),
            glob: None,
            limit: None,
            include_ignored: None,
            before_context: Some(2),
            after_context: Some(1),
        })
    );
    runtime.close().await;
}
