//! V1 single-agent loop, built-in tools (fs/shell/context), policy/approvals, Stop/cancellation, and agent-driven compaction (ADR 0017).
//!
//! Post-v1: named agents, RLM, teammates, task board, memory, skills, MCP, web, media.

pub mod actor;
pub mod compaction;
pub(crate) mod fs_read_dedup;
pub(crate) mod memory;
pub(crate) mod notices;
pub mod policy;
pub mod prompt;
pub mod protocol;
mod redact;
pub mod redactor;
pub(crate) mod swarm;
pub mod tools;
pub mod turn_loop;

pub use actor::{SessionActor, SessionActorConfig, SessionEventSink, SessionResetSink};
pub use harutal_core::redactor::{REDACTED, RedactorError, SecretRedactor};
pub use harutal_runtime::{MontyRuntime, MontyRuntimeConfig};
pub use policy::{PolicyEngine, PolicyError, ResolvedPath, SessionGrantStore};
pub use protocol::{
    ChildSessionObserver, SessionCommand, SessionCommandHandler, SessionStatus, SourceReattachment,
    UiEvent, UserImageAttachment,
};
pub use tools::agents::{AgentToolsHandler, descriptors as agent_tool_descriptors};
pub use tools::context_read::{ContextBudget, ContextTools};
pub use tools::fs::FsExecutor;
pub use tools::pipeline::{
    ApprovalChannel, ApprovalOutcome, CompactionHandler, EventSink, FsToolHandler,
    ProgramClockPause, StepContext, ToolPipeline, ToolPipelineConfig,
};
pub use tools::shell::{ShellEnvironment, ShellExecutor};
