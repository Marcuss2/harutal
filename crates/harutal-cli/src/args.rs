//! Hand-written argument parser for `harutal-cli` (zero `clap` dependency).

use std::ffi::OsString;
use std::num::NonZeroU32;
use std::path::PathBuf;
use std::str::FromStr as _;

use harutal_core::export::ExportFormat;
use harutal_core::ids::{ModelId, ProviderId, ReasoningLevel, SessionId};
use harutal_core::policy::PermissionMode;
use harutal_host_proto::SessionOverrides;
use thiserror::Error;

/// Parsed `export` subcommand arguments (`harutal-cli export <SESSION_ID> ...`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExportArgs {
    /// Session identifier to export (positional `<SESSION_ID>`).
    pub session_id: SessionId,
    /// Export format (`markdown` or `json`).
    pub format: ExportFormat,
    /// Whether to include descendant RLM child sessions of the root tree.
    pub include_children: bool,
    /// Optional output path; stdout is used when omitted.
    pub output: Option<PathBuf>,
}

/// Parsed CLI invocation for `harutal-cli`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CliArgs {
    /// Target workspace directory (defaults to current working directory).
    pub workspace: PathBuf,
    /// Inline prompt text, if provided via `--prompt`.
    pub prompt: Option<String>,
    /// File path to read prompt text from, if provided via `--prompt-file`.
    pub prompt_file: Option<PathBuf>,
    /// Existing session id to resume instead of creating a new session.
    pub session: Option<SessionId>,
    /// Non-mutating runtime overrides applied in memory to the host/session.
    pub overrides: SessionOverrides,
    /// Optional wall-clock timeout in seconds (triggers out-of-band Stop, exit code `124`).
    pub timeout_secs: Option<u64>,
    /// Optional explicit `harutal-monty-worker` binary path.
    pub worker_bin: Option<PathBuf>,
    /// Connect to an opt-in `harutald` daemon instead of running in-process.
    pub daemon: bool,
    /// Explicit daemon Unix socket path (defaults to the ambient `harutald` socket).
    pub socket: Option<PathBuf>,
    /// Emit NDJSON `HostEvent`s + final `summary` JSON line on stdout (or JSON for `--list-models`).
    pub json: bool,
    /// List configured models across providers and exit without running a prompt.
    pub list_models: bool,
    /// Export a session transcript and exit without running a prompt.
    pub export: Option<ExportArgs>,
    /// Print help text and exit `0`.
    pub help: bool,
    /// Print version text and exit `0`.
    pub version: bool,
}

impl Default for CliArgs {
    fn default() -> Self {
        Self {
            workspace: PathBuf::from("."),
            prompt: None,
            prompt_file: None,
            session: None,
            overrides: SessionOverrides::default(),
            timeout_secs: None,
            worker_bin: None,
            daemon: false,
            socket: None,
            json: false,
            list_models: false,
            export: None,
            help: false,
            version: false,
        }
    }
}

/// Errors produced when parsing command-line flags.
#[derive(Debug, Error, PartialEq, Eq)]
pub enum ArgError {
    /// A flag requiring a value had none following it.
    #[error("flag `{0}` requires a value")]
    MissingValue(&'static str),
    /// A flag value failed domain validation.
    #[error("invalid value for `{flag}`: {reason}")]
    InvalidValue {
        /// Flag name.
        flag: &'static str,
        /// Validation failure explanation.
        reason: String,
    },
    /// An unrecognized flag or positional argument was passed.
    #[error("unexpected argument: `{0}`")]
    UnexpectedArg(String),
    /// Flags or subcommands were combined in an unsupported way or required fields were missing.
    #[error("invalid command usage: {0}")]
    InvalidUsage(String),
}

/// Usage text printed for `--help`.
pub const HELP_TEXT: &str = "\
harutal-cli — command-line client for Harutal

Usage:
  harutal-cli [OPTIONS]                      Run one prompt turn, resume, or --list-models
  harutal-cli export <SESSION_ID> --format <markdown|json> [EXPORT OPTIONS]

Options:
  --workspace <PATH>          Workspace directory (default: .)
  --prompt <TEXT>             Prompt text (reads stdin if neither --prompt nor --prompt-file)
  --prompt-file <PATH>        Read prompt text from file
  --session <UUID>            Resume an existing session
  --permission-mode <MODE>    read-only | workspace-write | danger-full-access (in-memory)
  --provider <ID>             Override provider id (in-memory)
  --model <ID>                Override model id (in-memory)
  --reasoning <LEVEL>         Override reasoning level (in-memory)
  --rlm                       Enable RLM subagents (in-memory)
  --no-rlm                    Disable RLM subagents (in-memory)
  --ast                       Enable ast-grep structural tools (in-memory)
  --no-ast                    Disable ast-grep structural tools (in-memory)
  --max-steps <N>             Override max steps per turn (in-memory)
  --timeout-secs <N>          Wall-clock timeout; calls out-of-band Stop (exit 124)
  --worker-bin <PATH>         Override harutal-monty-worker executable path
  --daemon                    Connect to an opt-in harutald daemon instead of in-process (run, --list-models, export)
  --socket <PATH>             Daemon Unix socket path (default: resolved harutald socket)
  --json                      Emit NDJSON HostEvents + final summary (or JSON with --list-models)
  --list-models               List configured models across providers and exit (no prompt needed)
  --format <FORMAT>           Export format: markdown | json (required with `export`)
  --include-children          Include descendant RLM child sessions (with `export`)
  --output <PATH>             Write exported transcript atomically to PATH instead of stdout
  -h, --help                  Show this help text
  -V, --version               Show version

Export:
  harutal-cli export <SESSION_ID> --format markdown|json [--include-children] [--output <PATH>]
  Supports --daemon / --socket on either side of `export` and never reads stdin or creates sessions.
  --json and runtime override flags cannot be combined with `export` (use `--format json` instead).
";

#[derive(Default)]
struct ExportDraft {
    session_id: Option<SessionId>,
    format: Option<ExportFormat>,
    include_children: bool,
    output: Option<PathBuf>,
}

/// Parses CLI arguments (excluding `argv[0]`).
///
/// # Errors
///
/// Returns [`ArgError`] on unknown flags, missing values, invalid domain values, missing
/// `export` arguments, or incompatible flag/subcommand combinations.
pub fn parse_args<I>(iter: I) -> Result<CliArgs, ArgError>
where
    I: IntoIterator<Item = OsString>,
{
    let mut args = CliArgs::default();
    let mut export_draft: Option<ExportDraft> = None;
    let mut workspace_seen = false;
    let mut it = iter.into_iter();
    while let Some(raw) = it.next() {
        let s = raw
            .to_str()
            .ok_or_else(|| ArgError::UnexpectedArg(raw.to_string_lossy().into_owned()))?;
        if s == "-h" || s == "--help" {
            args.help = true;
            return Ok(args);
        }

        if let Some(draft) = export_draft.as_mut() {
            match s {
                "--format" => {
                    let raw_format = next_str(&mut it, "--format")?;
                    draft.format = Some(ExportFormat::from_str(&raw_format).map_err(|error| {
                        ArgError::InvalidValue {
                            flag: "--format",
                            reason: error.to_string(),
                        }
                    })?);
                }
                "--include-children" => draft.include_children = true,
                "--output" => {
                    draft.output = Some(PathBuf::from(next_os(&mut it, "--output")?));
                }
                "--daemon" => args.daemon = true,
                "--socket" => {
                    args.socket = Some(PathBuf::from(next_os(&mut it, "--socket")?));
                }
                "export" => {
                    return Err(ArgError::InvalidUsage(
                        "`export` subcommand specified more than once".to_owned(),
                    ));
                }
                other if other.starts_with('-') => {
                    if is_known_non_export_flag(other) {
                        return Err(ArgError::InvalidUsage(format!(
                            "flag `{other}` cannot be used with `export`"
                        )));
                    }
                    return Err(ArgError::UnexpectedArg(other.to_owned()));
                }
                positional => {
                    if draft.session_id.is_some() {
                        return Err(ArgError::UnexpectedArg(positional.to_owned()));
                    }
                    draft.session_id = Some(SessionId::from_str(positional).map_err(|error| {
                        ArgError::InvalidValue {
                            flag: "<SESSION_ID>",
                            reason: error.to_string(),
                        }
                    })?);
                }
            }
            continue;
        }

        if s == "-V" || s == "--version" {
            args.version = true;
            return Ok(args);
        }

        match s {
            "--json" => args.json = true,
            "--list-models" => args.list_models = true,
            "--daemon" => args.daemon = true,
            "--rlm" => args.overrides.subagents_enabled = Some(true),
            "--no-rlm" => args.overrides.subagents_enabled = Some(false),
            "--ast" => args.overrides.ast_tools_enabled = Some(true),
            "--no-ast" => args.overrides.ast_tools_enabled = Some(false),
            "--workspace" => {
                workspace_seen = true;
                args.workspace = PathBuf::from(next_os(&mut it, "--workspace")?);
            }
            "--prompt" => {
                args.prompt = Some(next_str(&mut it, "--prompt")?);
            }
            "--prompt-file" => {
                args.prompt_file = Some(PathBuf::from(next_os(&mut it, "--prompt-file")?));
            }
            "--worker-bin" => {
                args.worker_bin = Some(PathBuf::from(next_os(&mut it, "--worker-bin")?));
            }
            "--socket" => {
                args.socket = Some(PathBuf::from(next_os(&mut it, "--socket")?));
            }
            "--session" => {
                let raw_id = next_str(&mut it, "--session")?;
                let session_id =
                    SessionId::from_str(&raw_id).map_err(|error| ArgError::InvalidValue {
                        flag: "--session",
                        reason: error.to_string(),
                    })?;
                args.session = Some(session_id);
            }
            "--permission-mode" => {
                let raw_mode = next_str(&mut it, "--permission-mode")?;
                let mode =
                    PermissionMode::parse_str(&raw_mode).ok_or_else(|| ArgError::InvalidValue {
                        flag: "--permission-mode",
                        reason: "expected read-only, workspace-write, or danger-full-access"
                            .to_owned(),
                    })?;
                args.overrides.permission_mode = Some(mode);
            }
            "--provider" => {
                let raw_provider = next_str(&mut it, "--provider")?;
                let provider =
                    ProviderId::try_new(raw_provider).map_err(|error| ArgError::InvalidValue {
                        flag: "--provider",
                        reason: error.to_string(),
                    })?;
                args.overrides.provider = Some(provider);
            }
            "--model" => {
                let raw_model = next_str(&mut it, "--model")?;
                let model =
                    ModelId::try_new(raw_model).map_err(|error| ArgError::InvalidValue {
                        flag: "--model",
                        reason: error.to_string(),
                    })?;
                args.overrides.model = Some(model);
            }
            "--reasoning" => {
                let raw_level = next_str(&mut it, "--reasoning")?;
                let level =
                    ReasoningLevel::try_new(raw_level).map_err(|error| ArgError::InvalidValue {
                        flag: "--reasoning",
                        reason: error.to_string(),
                    })?;
                args.overrides.reasoning = Some(level);
            }
            "--max-steps" => {
                let raw_steps = next_str(&mut it, "--max-steps")?;
                let steps: NonZeroU32 =
                    raw_steps
                        .parse()
                        .map_err(|error: std::num::ParseIntError| ArgError::InvalidValue {
                            flag: "--max-steps",
                            reason: error.to_string(),
                        })?;
                args.overrides.max_steps_per_turn = Some(steps);
            }
            "--timeout-secs" => {
                let raw_secs = next_str(&mut it, "--timeout-secs")?;
                let secs: u64 = raw_secs.parse().map_err(|error: std::num::ParseIntError| {
                    ArgError::InvalidValue {
                        flag: "--timeout-secs",
                        reason: error.to_string(),
                    }
                })?;
                args.timeout_secs = Some(secs);
            }
            "export" => export_draft = Some(ExportDraft::default()),
            "--format" | "--include-children" | "--output" => {
                return Err(ArgError::InvalidUsage(format!(
                    "`{s}` requires the `export` subcommand"
                )));
            }
            other => return Err(ArgError::UnexpectedArg(other.to_owned())),
        }
    }

    if let Some(draft) = export_draft {
        if args.prompt.is_some()
            || args.prompt_file.is_some()
            || args.session.is_some()
            || args.list_models
            || args.json
            || args.worker_bin.is_some()
            || args.timeout_secs.is_some()
            || args.overrides != SessionOverrides::default()
            || workspace_seen
        {
            return Err(ArgError::InvalidUsage(
                "run-only flags (--prompt, --prompt-file, --session, --list-models, --json, \
                 --workspace, runtime overrides, --timeout-secs, --worker-bin) cannot be combined \
                 with `export`"
                    .to_owned(),
            ));
        }
        let session_id = draft
            .session_id
            .ok_or_else(|| ArgError::InvalidUsage("export requires `<SESSION_ID>`".to_owned()))?;
        let format = draft.format.ok_or_else(|| {
            ArgError::InvalidUsage("export requires `--format <markdown|json>`".to_owned())
        })?;
        args.export = Some(ExportArgs {
            session_id,
            format,
            include_children: draft.include_children,
            output: draft.output,
        });
    }

    Ok(args)
}

fn is_known_non_export_flag(flag: &str) -> bool {
    matches!(
        flag,
        "--workspace"
            | "--prompt"
            | "--prompt-file"
            | "--session"
            | "--permission-mode"
            | "--provider"
            | "--model"
            | "--reasoning"
            | "--rlm"
            | "--no-rlm"
            | "--ast"
            | "--no-ast"
            | "--max-steps"
            | "--timeout-secs"
            | "--worker-bin"
            | "--json"
            | "--list-models"
            | "-V"
            | "--version"
    )
}

fn next_os(
    it: &mut impl Iterator<Item = OsString>,
    flag: &'static str,
) -> Result<OsString, ArgError> {
    it.next().ok_or(ArgError::MissingValue(flag))
}

fn next_str(
    it: &mut impl Iterator<Item = OsString>,
    flag: &'static str,
) -> Result<String, ArgError> {
    let os = next_os(it, flag)?;
    os.into_string().map_err(|bad| ArgError::InvalidValue {
        flag,
        reason: format!("non-UTF-8 value: {}", bad.to_string_lossy()),
    })
}
