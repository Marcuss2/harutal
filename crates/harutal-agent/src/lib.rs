//! V1 single-agent loop, built-in tools (fs/shell/context), policy/approvals, Stop/cancellation, and agent-driven compaction (ADR 0017).
//!
//! Post-v1: named agents, RLM, teammates, task board, memory, skills, MCP, web, media.

pub mod policy;
pub mod redactor;
pub mod tools;

pub use policy::{PolicyEngine, PolicyError, ResolvedPath, SessionGrantStore};
pub use redactor::{RedactorError, SecretRedactor};
pub use tools::context_read::{ContextBudget, ContextTools};
pub use tools::fs::FsExecutor;
pub use tools::pipeline::{
    ApprovalChannel, ApprovalOutcome, CompactionHandler, EventSink, FsToolHandler,
    ProgramClockPause, StepContext, ToolPipeline, ToolPipelineConfig,
};
pub use tools::shell::{ShellEnvironment, ShellExecutor};
