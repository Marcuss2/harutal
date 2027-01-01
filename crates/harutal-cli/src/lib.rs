//! Official thin local CLI client (`harutal-cli`) built strictly over [`HostClient`] (ADR 0052).
//!
//! Zero `egui`/`eframe` dependencies; all session, config, and event-log work runs through
//! `harutal-host-proto` and `harutal-host`.

pub mod args;

use std::collections::BTreeSet;
use std::fs::OpenOptions;
use std::io::{self, Write};
#[cfg(unix)]
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;

use harutal_config::schema::ConfigV1;
use harutal_config::xdg::XdgRoots;
use harutal_core::events::{SessionEvent, TurnEndReason};
use harutal_core::ids::{ModelId, ProviderId, ReasoningLevel, SessionId};
use harutal_core::llm::{ReasoningCapability, UsageStats};
use harutal_core::policy::ApprovalDecision;
use harutal_host::{HostService, HostServiceConfig, InProcessHost, UnixSocketHostClient};
use harutal_host_proto::{
    DEFAULT_MAX_FRAME_BYTES, ExportSessionRequest, HandshakeRequest, HostClient, HostEvent,
    PROTOCOL_VERSION, SendMessageRequest, SessionActivity, StreamChannel, SubscribeRequest,
    build_version,
};
use serde::{Deserialize, Serialize};

pub use crate::args::{ArgError, CliArgs, ExportArgs, HELP_TEXT, parse_args};

/// Final NDJSON summary emitted on stdout when `--json` is passed.
#[derive(Debug, Clone, Serialize)]
pub struct RunSummary {
    /// Always `"summary"`.
    pub kind: &'static str,
    /// Session identifier created or resumed for this run.
    pub session_id: SessionId,
    /// Exact path to the append-only session event log.
    pub log_path: PathBuf,
    /// Outcome status (`ok`, `limit`, `timeout`, `interrupted`, or `error`).
    pub status: &'static str,
    /// Terminal turn end reason observed from `turn/end`, if any.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub turn_end_reason: Option<TurnEndReason>,
    /// Last reported token usage statistics, if any.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub usage: Option<UsageStats>,
}

/// One configured model reported by `harutal-cli --list-models` (ADR 0052).
///
/// Deliberately carries no base URLs, credential references, or secret material.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ListedModel {
    /// Provider configuration key (for example `"openai"`).
    pub provider: ProviderId,
    /// Wire model identifier sent to the provider.
    pub model: ModelId,
    /// Effective display name (user alias or compact wire-id tail).
    pub display_name: String,
    /// Whether this model is the configured default `agent.provider`/`agent.model` pair.
    pub default: bool,
    /// Supported reasoning effort levels from configured model capability metadata.
    pub reasoning_levels: Vec<ReasoningLevel>,
    /// Default reasoning effort level when known.
    pub default_reasoning: Option<ReasoningLevel>,
}

/// Structured `--json` payload for `harutal-cli --list-models`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ListModelsOutput {
    /// Configured models in deterministic `(provider, model)` order.
    pub models: Vec<ListedModel>,
}

/// Resolves the prompt text from `--prompt`, `--prompt-file`, or stdin.
///
/// `--list-models` and `export` never read a prompt and return an empty string immediately.
///
/// # Errors
///
/// Returns an `io::Error` if reading `--prompt-file` or stdin fails.
pub fn resolve_prompt(args: &CliArgs, stdin: &mut impl std::io::Read) -> std::io::Result<String> {
    if args.list_models || args.export.is_some() {
        return Ok(String::new());
    }
    if let Some(prompt) = &args.prompt {
        return Ok(prompt.clone());
    }
    if let Some(path) = &args.prompt_file {
        return std::fs::read_to_string(path);
    }
    let mut buf = String::new();
    stdin.read_to_string(&mut buf)?;
    Ok(buf)
}

/// Runs `harutal-cli` against the default [`InProcessHost`] created from ambient XDG roots.
pub async fn run_cli(
    args: &CliArgs,
    prompt: String,
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
) -> ExitCode {
    let xdg = match XdgRoots::from_env() {
        Ok(xdg) => xdg,
        Err(error) => {
            let _ignored = writeln!(stderr, "error: failed to resolve XDG roots: {error}");
            return ExitCode::FAILURE;
        }
    };
    if args.daemon {
        if !args.list_models
            && args.export.is_none()
            && (args.overrides != harutal_host_proto::SessionOverrides::default()
                || args.worker_bin.is_some())
        {
            let _ignored = writeln!(
                stderr,
                "warning: runtime overrides and --worker-bin apply only to in-process host mode and are ignored with --daemon"
            );
        }
        let socket_path = match &args.socket {
            Some(path) => path.clone(),
            None => match harutal_host::resolve_socket_path() {
                Ok(path) => path,
                Err(error) => {
                    let _ignored = writeln!(
                        stderr,
                        "error: failed to resolve daemon socket path: {error}"
                    );
                    return ExitCode::FAILURE;
                }
            },
        };
        let client = match UnixSocketHostClient::connect(socket_path).await {
            Ok(client) => client,
            Err(error) => {
                let _ignored = writeln!(stderr, "error: failed to connect to harutald: {error}");
                return ExitCode::FAILURE;
            }
        };
        let host: Arc<dyn HostClient> = Arc::new(client);
        return run_with_client(args, prompt, host, &xdg, stdout, stderr).await;
    }
    let mut host_cfg = HostServiceConfig::new(xdg.clone());
    host_cfg.overrides = args.overrides.clone();
    host_cfg.worker_binary = args
        .worker_bin
        .clone()
        .or_else(|| std::env::var_os("HARUTAL_MONTY_WORKER_BIN").map(PathBuf::from));
    let service = match HostService::new(host_cfg) {
        Ok(service) => service,
        Err(error) => {
            let _ignored = writeln!(stderr, "error: failed to initialize host: {error}");
            return ExitCode::FAILURE;
        }
    };
    let host: Arc<dyn HostClient> = Arc::new(InProcessHost::new(service));
    run_with_client(args, prompt, host, &xdg, stdout, stderr).await
}

/// Executes one CLI run strictly through `host: Arc<dyn HostClient>`.
///
/// Separating this entrypoint lets integration tests inject a deterministic fake `LlmClient`
/// behind `HostService` / `InProcessHost` without touching ambient config or network endpoints.
pub async fn run_with_client(
    args: &CliArgs,
    prompt: String,
    host: Arc<dyn HostClient>,
    xdg: &XdgRoots,
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
) -> ExitCode {
    let handshake = HandshakeRequest {
        protocol_version: PROTOCOL_VERSION,
        harutal_version: build_version().to_owned(),
        xdg_data_dir: xdg.data_dir(),
        xdg_config_dir: xdg.config_dir(),
        max_frame_bytes: DEFAULT_MAX_FRAME_BYTES,
    };
    if let Err(error) = host.handshake(handshake).await {
        let _ignored = writeln!(stderr, "error: handshake failed: {error}");
        return ExitCode::FAILURE;
    }
    if args.list_models {
        return run_list_models(args, host.as_ref(), stdout, stderr).await;
    }
    if let Some(export) = &args.export {
        return run_export(export, host.as_ref(), stdout, stderr).await;
    }

    let workspace =
        std::fs::canonicalize(&args.workspace).unwrap_or_else(|_| args.workspace.clone());
    let session_id = match args.session {
        Some(existing) => existing,
        None => match host.create_session(workspace).await {
            Ok(item) => item.session_id,
            Err(error) => {
                let _ignored = writeln!(stderr, "error: failed to create session: {error}");
                return ExitCode::FAILURE;
            }
        },
    };
    let log_path = session_log_path(&xdg.sessions_dir(), session_id);
    if !args.json {
        let _ignored = writeln!(stderr, "session: {session_id}");
        let _ignored = writeln!(stderr, "log: {}", log_path.display());
    }

    let mut sub_gen: u64 = 1;
    let (ack, mut events_rx) = match host
        .subscribe_session(SubscribeRequest {
            session_id,
            since_seq: None,
            generation: sub_gen,
            subscribe_tree: true,
        })
        .await
    {
        Ok(pair) => pair,
        Err(error) => {
            let _ignored = writeln!(stderr, "error: failed to subscribe to session: {error}");
            return ExitCode::FAILURE;
        }
    };
    let mut last_seen_seq = ack.snapshot_last_seq;

    if let Err(error) = host
        .send_message(SendMessageRequest {
            session_id,
            expected_last_seq: ack.snapshot_last_seq,
            text: prompt,
            attachments: Vec::new(),
            reattachments: Vec::new(),
        })
        .await
    {
        let _ignored = writeln!(stderr, "error: failed to send message: {error}");
        return ExitCode::FAILURE;
    }

    let timeout_fut = async {
        match args.timeout_secs {
            Some(secs) => tokio::time::sleep(Duration::from_secs(secs)).await,
            None => std::future::pending::<()>().await,
        }
    };
    tokio::pin!(timeout_fut);

    let mut turn_end_reason: Option<TurnEndReason> = None;
    let mut last_usage: Option<UsageStats> = None;
    let mut saw_stream_text = false;
    let mut final_assistant_text = String::new();
    let mut stop_sent = false;
    let mut timed_out = false;
    let mut interrupted = false;
    let mut had_error = false;
    let mut waiting_for_children = false;
    let mut cancel_deadline: Option<tokio::time::Instant> = None;

    loop {
        let settle_fut = async {
            match cancel_deadline {
                Some(deadline) => tokio::time::sleep_until(deadline).await,
                None => std::future::pending::<()>().await,
            }
        };
        tokio::select! {
            biased;
            () = &mut timeout_fut, if !stop_sent => {
                timed_out = true;
                stop_sent = true;
                cancel_deadline = Some(tokio::time::Instant::now() + Duration::from_secs(5));
                let _ignored = writeln!(stderr, "timeout reached; sending out-of-band Stop...");
                let _ignored = host.stop_session(session_id).await;
            }
            ctrl = tokio::signal::ctrl_c(), if !stop_sent => {
                if ctrl.is_ok() {
                    interrupted = true;
                    stop_sent = true;
                    cancel_deadline = Some(tokio::time::Instant::now() + Duration::from_secs(5));
                    let _ignored = writeln!(stderr, "SIGINT received; sending out-of-band Stop...");
                    let _ignored = host.stop_session(session_id).await;
                }
            }
            () = settle_fut => {
                break;
            }
            maybe_event = events_rx.recv() => {
                let Some(event) = maybe_event else {
                    break;
                };
                if args.json
                    && let Ok(line) = serde_json::to_string(&event)
                {
                    let _ignored = writeln!(stdout, "{line}");
                    let _ignored = stdout.flush();
                }
                match &event {
                    HostEvent::ResyncRequired {
                        session_id: ev_sid,
                        last_seq,
                    } if *ev_sid == session_id => {
                        let since = last_seen_seq.or(*last_seq);
                        sub_gen = sub_gen.saturating_add(1);
                        let _ignored = writeln!(
                            stderr,
                            "event stream overflow; resyncing session {session_id} from {since:?}..."
                        );
                        match host
                            .subscribe_session(SubscribeRequest {
                                session_id,
                                since_seq: since,
                                generation: sub_gen,
                                subscribe_tree: true,
                            })
                            .await
                        {
                            Ok((new_ack, new_rx)) => {
                                events_rx = new_rx;
                                if let Some(seq) = new_ack.snapshot_last_seq {
                                    last_seen_seq = Some(last_seen_seq.map_or(seq, |prev| prev.max(seq)));
                                }
                            }
                            Err(error) => {
                                let _ignored = writeln!(stderr, "error: resync failed: {error}");
                                had_error = true;
                                break;
                            }
                        }
                    }
                    HostEvent::SnapshotChunk(chunk) if chunk.session_id == session_id && chunk.generation == sub_gen && sub_gen > 1 => {
                        for envelope in &chunk.envelopes {
                            if last_seen_seq.is_none_or(|prev| envelope.seq > prev) {
                                last_seen_seq = Some(envelope.seq);
                            }
                            match &envelope.event {
                                SessionEvent::AssistantMessage { content, .. } => {
                                    if let Some(text) = content.iter().find_map(|part| match part {
                                        harutal_core::content::AssistantPart::Text { text } => {
                                            Some(text.as_str())
                                        }
                                        harutal_core::content::AssistantPart::Reasoning { .. } => None,
                                    }) {
                                        final_assistant_text = text.to_owned();
                                    }
                                }
                                SessionEvent::Usage {
                                    input_tokens,
                                    output_tokens,
                                    reasoning_tokens,
                                    cached_input_tokens,
                                    ..
                                } => {
                                    last_usage = Some(UsageStats {
                                        input_tokens: *input_tokens,
                                        output_tokens: *output_tokens,
                                        reasoning_tokens: *reasoning_tokens,
                                        cached_input_tokens: *cached_input_tokens,
                                    });
                                }
                                SessionEvent::TurnStart { .. } => {
                                    turn_end_reason = None;
                                }
                                SessionEvent::TurnEnd { reason, .. } => {
                                    turn_end_reason = Some(*reason);
                                }
                                _ => {}
                            }
                        }
                        if chunk.done && turn_end_reason.is_some() && !waiting_for_children {
                            if !args.json && !saw_stream_text && !final_assistant_text.is_empty() {
                                let _ignored = writeln!(stdout, "{final_assistant_text}");
                            }
                            break;
                        }
                    }
                    HostEvent::StreamDelta {
                        session_id: ev_sid,
                        channel: StreamChannel::Text,
                        text,
                        ..
                    } if *ev_sid == session_id => {
                        if !args.json {
                            saw_stream_text = true;
                            let _ignored = write!(stdout, "{text}");
                            let _ignored = stdout.flush();
                        }
                    }
                    HostEvent::ApprovalRequired {
                        session_id: ev_sid,
                        approval_id,
                        prompt,
                        ..
                    } => {
                        let _ignored = writeln!(
                            stderr,
                            "approval required ({}) for `{}` in non-interactive CLI; denying (pass --permission-mode danger-full-access to allow autonomously)",
                            approval_id,
                            prompt.tool
                        );
                        let _ignored = host
                            .decide_approval(*ev_sid, *approval_id, ApprovalDecision::Deny)
                            .await;
                    }
                    HostEvent::EventAppended {
                        session_id: ev_sid,
                        envelope,
                    } if *ev_sid == session_id => {
                        if ack.snapshot_last_seq.is_some_and(|last| envelope.seq <= last) {
                            continue;
                        }
                        if last_seen_seq.is_none_or(|prev| envelope.seq > prev) {
                            last_seen_seq = Some(envelope.seq);
                        }
                        match &envelope.event {
                            SessionEvent::ToolCall { payload, .. } => {
                                if !args.json {
                                    let label = match payload {
                                        harutal_core::events::ToolCallPayload::RunCode(_) => {
                                            "run_code".to_owned()
                                        }
                                        harutal_core::events::ToolCallPayload::HostTool {
                                            call,
                                            ..
                                        } => call.tool_name().to_string(),
                                    };
                                    let _ignored = writeln!(stderr, "tool call: {label}");
                                    let _ignored = stderr.flush();
                                }
                            }
                            SessionEvent::CompactionEnd { status, .. } => {
                                if !args.json {
                                    let _ignored = writeln!(
                                        stderr,
                                        "compaction finished: {status:?}"
                                    );
                                    let _ignored = stderr.flush();
                                }
                            }
                            SessionEvent::AssistantMessage { content, .. } => {
                                if let Some(text) = content.iter().find_map(|part| match part {
                                    harutal_core::content::AssistantPart::Text { text } => {
                                        Some(text.as_str())
                                    }
                                    harutal_core::content::AssistantPart::Reasoning { .. } => None,
                                }) {
                                    final_assistant_text = text.to_owned();
                                }
                            }
                            SessionEvent::Usage {
                                input_tokens,
                                output_tokens,
                                reasoning_tokens,
                                cached_input_tokens,
                                ..
                            } => {
                                last_usage = Some(UsageStats {
                                    input_tokens: *input_tokens,
                                    output_tokens: *output_tokens,
                                    reasoning_tokens: *reasoning_tokens,
                                    cached_input_tokens: *cached_input_tokens,
                                });
                            }
                            SessionEvent::SubagentSpawned {
                                lineage,
                                child_session_id,
                                ..
                            } => {
                                let _ignored = writeln!(
                                    stderr,
                                    "subagent spawned: {} ({child_session_id})",
                                    lineage.name
                                );
                            }
                            SessionEvent::SubagentSettled { name, status, .. } => {
                                let _ignored = writeln!(
                                    stderr,
                                    "subagent settled: {name} ({status:?})"
                                );
                            }
                            SessionEvent::TurnStart { .. } => {
                                turn_end_reason = None;
                            }
                            SessionEvent::TurnEnd { reason, .. } => {
                                turn_end_reason = Some(*reason);
                                if !args.json && !saw_stream_text && !final_assistant_text.is_empty() {
                                    let _ignored = writeln!(stdout, "{final_assistant_text}");
                                } else if !args.json && saw_stream_text {
                                    let _ignored = writeln!(stdout);
                                }
                            }
                            _ => {}
                        }
                    }
                    HostEvent::StatusChanged {
                        session_id: ev_sid,
                        activity: SessionActivity::WaitingForChildren { .. },
                        ..
                    } if *ev_sid == session_id => {
                        waiting_for_children = true;
                    }
                    HostEvent::StatusChanged {
                        session_id: ev_sid,
                        activity: SessionActivity::Idle { .. } | SessionActivity::Closed,
                        compaction: None,
                    } if *ev_sid == session_id => {
                        waiting_for_children = false;
                        if turn_end_reason.is_some() || had_error {
                            break;
                        }
                    }
                    HostEvent::StatusChanged {
                        session_id: ev_sid,
                        activity: SessionActivity::Running { .. },
                        ..
                    } if *ev_sid == session_id => {
                        waiting_for_children = false;
                    }
                    HostEvent::HostError {
                        session_id: ev_sid,
                        error,
                    } if ev_sid.is_none() || *ev_sid == Some(session_id) => {
                        let _ignored = writeln!(stderr, "host error: {error}");
                        if !stop_sent {
                            had_error = true;
                        }
                    }
                    _ => {}
                }
            }
        }
    }

    let (status, exit_code) = if timed_out {
        ("timeout", ExitCode::from(124))
    } else if interrupted {
        ("interrupted", ExitCode::from(130))
    } else if had_error
        || matches!(turn_end_reason, Some(TurnEndReason::Error))
        || (turn_end_reason.is_none() && !stop_sent)
    {
        ("error", ExitCode::FAILURE)
    } else if matches!(turn_end_reason, Some(TurnEndReason::Limit)) {
        ("limit", ExitCode::from(2))
    } else {
        ("ok", ExitCode::SUCCESS)
    };

    if args.json {
        let summary = RunSummary {
            kind: "summary",
            session_id,
            log_path,
            status,
            turn_end_reason,
            usage: last_usage,
        };
        if let Ok(line) = serde_json::to_string(&summary) {
            let _ignored = writeln!(stdout, "{line}");
            let _ignored = stdout.flush();
        }
    } else {
        let _ignored = writeln!(
            stderr,
            "done: status={status} session={session_id} log={}",
            log_path.display()
        );
    }

    exit_code
}

async fn run_export(
    export: &ExportArgs,
    host: &dyn HostClient,
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
) -> ExitCode {
    let request = ExportSessionRequest {
        session_id: export.session_id,
        format: export.format,
        include_children: export.include_children,
    };
    let response = match host.export_session(request).await {
        Ok(response) => response,
        Err(error) => {
            let _ignored = writeln!(
                stderr,
                "error: failed to export session {}: {error}",
                export.session_id
            );
            return ExitCode::FAILURE;
        }
    };

    if let Some(path) = &export.output {
        if let Err(error) = write_export_file_atomic(path, response.content.as_bytes()) {
            let _ignored = writeln!(
                stderr,
                "error: failed to write export to {}: {error}",
                path.display()
            );
            return ExitCode::FAILURE;
        }
    } else if let Err(error) = write!(stdout, "{}", response.content).and_then(|()| stdout.flush())
    {
        let _ignored = writeln!(stderr, "error: failed to write export to stdout: {error}");
        return ExitCode::FAILURE;
    }

    if let Some(notice) = &response.notice {
        let _ignored = writeln!(stderr, "warning: {notice}");
    }
    ExitCode::SUCCESS
}

/// Writes `bytes` to `path` via a same-directory temp file, fsync, and atomic rename.
fn write_export_file_atomic(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let raw_name = path
        .file_name()
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "export output path must name a file",
            )
        })?
        .to_string_lossy();
    if raw_name.is_empty() || raw_name == "." || raw_name == ".." {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "export output path must name a file",
        ));
    }
    let stem = truncate_utf8_bytes(&raw_name, 64);
    let parent = path
        .parent()
        .filter(|dir| !dir.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(parent)?;
    let pid = std::process::id();

    for attempt in 0u32..1024 {
        let temp_path = parent.join(format!(".{stem}.tmp-{pid}-{attempt}"));
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        options.mode(0o600);
        let file = options.open(&temp_path);
        let mut temp = match file {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error),
        };
        let write_result = (|| -> io::Result<()> {
            temp.write_all(bytes)?;
            temp.sync_all()?;
            std::fs::rename(&temp_path, path)?;
            Ok(())
        })();
        if write_result.is_err() {
            let _ignored = std::fs::remove_file(&temp_path);
        } else if let Ok(dir_file) = std::fs::File::open(parent) {
            let _ignored = dir_file.sync_all();
        }
        return write_result;
    }

    Err(io::Error::new(
        io::ErrorKind::AlreadyExists,
        "could not allocate a unique temporary file for export output",
    ))
}

fn truncate_utf8_bytes(input: &str, max_bytes: usize) -> &str {
    if input.len() <= max_bytes {
        return input;
    }
    let mut end = max_bytes;
    while end > 0 && !input.is_char_boundary(end) {
        end -= 1;
    }
    &input[..end]
}

async fn run_list_models(
    args: &CliArgs,
    host: &dyn HostClient,
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
) -> ExitCode {
    let view = match host.get_config().await {
        Ok(view) => view,
        Err(error) => {
            let _ignored = writeln!(stderr, "error: failed to get host config: {error}");
            return ExitCode::FAILURE;
        }
    };
    let config: ConfigV1 = match serde_json::from_value(view.config) {
        Ok(config) => config,
        Err(error) => {
            let _ignored = writeln!(stderr, "error: failed to decode host config: {error}");
            return ExitCode::FAILURE;
        }
    };
    let output = ListModelsOutput {
        models: configured_models_from_config(&config),
    };

    if args.json {
        match serde_json::to_string(&output) {
            Ok(line) => {
                let _ignored = writeln!(stdout, "{line}");
                let _ignored = stdout.flush();
            }
            Err(error) => {
                let _ignored = writeln!(stderr, "error: failed to encode model list: {error}");
                return ExitCode::FAILURE;
            }
        }
    } else {
        for entry in &output.models {
            let levels = entry
                .reasoning_levels
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join(",");
            let default_reasoning = entry
                .default_reasoning
                .as_ref()
                .map_or_else(|| "-".to_owned(), ToString::to_string);
            let _ignored = writeln!(
                stdout,
                "{}/{}  display_name={}  default={}  reasoning_levels=[{levels}]  default_reasoning={default_reasoning}",
                entry.provider.as_ref(),
                entry.model.as_ref(),
                entry.display_name,
                entry.default,
            );
        }
        let _ignored = stdout.flush();
    }
    ExitCode::SUCCESS
}

fn configured_models_from_config(config: &ConfigV1) -> Vec<ListedModel> {
    let mut listed = Vec::new();
    for (provider_id, provider) in &config.providers {
        let mut model_ids: BTreeSet<ModelId> = provider.models.keys().cloned().collect();
        if config.agent.provider == *provider_id
            && let Some(active_model) = &config.agent.model
        {
            model_ids.insert(active_model.clone());
        }
        for model_id in model_ids {
            let default = config.agent.provider == *provider_id
                && config.agent.model.as_ref() == Some(&model_id);
            let (reasoning_levels, capability_default_reasoning) = match provider
                .models
                .get(&model_id)
                .and_then(|model| model.reasoning.as_ref())
            {
                Some(ReasoningCapability::Supported { levels, default }) => {
                    (levels.clone(), default.clone())
                }
                Some(ReasoningCapability::Unsupported) | None => (Vec::new(), None),
            };
            let default_reasoning = if default {
                config
                    .agent
                    .reasoning
                    .clone()
                    .or(capability_default_reasoning)
            } else {
                capability_default_reasoning
            };
            listed.push(ListedModel {
                provider: provider_id.clone(),
                model: model_id.clone(),
                display_name: config.model_display_name(provider_id, &model_id),
                default,
                reasoning_levels,
                default_reasoning,
            });
        }
    }
    listed
}

fn session_log_path(sessions_dir: &Path, session_id: SessionId) -> PathBuf {
    sessions_dir
        .join(session_id.to_string())
        .join("events.jsonl")
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use harutal_config::credentials::CredentialRef;
    use harutal_config::schema::{ModelConfig, ProviderConfig, ResponseState};
    use harutal_core::ids::{ApiProtocol, BaseUrl};

    use super::*;

    fn provider(models: BTreeMap<ModelId, ModelConfig>) -> ProviderConfig {
        ProviderConfig {
            display_name: String::new(),
            base_url: BaseUrl::parse("https://example.invalid/v1").unwrap(),
            api: ApiProtocol::Responses,
            response_state: ResponseState::Stateless,
            credential: CredentialRef::parse("env:UNIT_TEST_UNUSED_KEY").unwrap(),
            timeout_ms: 1_000,
            max_retries: 0,
            prompt_cache_key: false,
            models,
        }
    }

    #[test]
    fn configured_models_include_active_unlisted_model_and_mark_only_active_default() {
        let shared = ModelId::try_new("shared-model").unwrap();
        let levels = ReasoningLevel::try_new("medium").unwrap();
        let mut alpha_model = ModelConfig {
            display_name: "Shared Alpha".to_owned(),
            ..ModelConfig::default()
        };
        alpha_model.reasoning = Some(
            ReasoningCapability::supported(
                vec![ReasoningLevel::try_new("low").unwrap(), levels],
                Some(ReasoningLevel::try_new("medium").unwrap()),
            )
            .unwrap(),
        );

        let mut config = ConfigV1::default();
        let alpha_id = ProviderId::try_new("alpha").unwrap();
        let zeta_id = ProviderId::try_new("zeta").unwrap();
        config.providers.insert(
            zeta_id.clone(),
            provider(BTreeMap::from([
                (shared.clone(), ModelConfig::default()),
                (ModelId::try_new("z-model").unwrap(), ModelConfig::default()),
            ])),
        );
        config.providers.insert(
            alpha_id,
            provider(BTreeMap::from([(shared.clone(), alpha_model)])),
        );
        config.agent.provider = zeta_id;
        config.agent.model = Some(ModelId::try_new("zeta-active-only").unwrap());

        let listed = configured_models_from_config(&config);
        let keys: Vec<(String, String)> = listed
            .iter()
            .map(|m| (m.provider.as_ref().to_owned(), m.model.as_ref().to_owned()))
            .collect();
        assert_eq!(
            keys,
            vec![
                ("alpha".to_owned(), "shared-model".to_owned()),
                ("zeta".to_owned(), "shared-model".to_owned()),
                ("zeta".to_owned(), "z-model".to_owned()),
                ("zeta".to_owned(), "zeta-active-only".to_owned()),
            ],
            "deterministic sorted order including active model not in provider.models"
        );
        assert_eq!(listed[0].display_name, "Shared Alpha", "user display alias");
        assert_eq!(
            listed[0].reasoning_levels.len(),
            2,
            "configured reasoning levels"
        );
        assert_eq!(
            listed[0].default_reasoning.as_ref().map(|r| r.as_ref()),
            Some("medium"),
            "capability default reasoning for non-default model"
        );
        assert!(!listed[0].default, "alpha model is not the default");
        assert!(
            !listed[1].default,
            "shared id on another provider is not default"
        );
        assert!(
            listed[3].default && listed[3].display_name == "zeta-active-only",
            "active model on zeta is default with fallback display name"
        );
    }
}
