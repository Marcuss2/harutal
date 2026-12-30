//! GUI-equivalent session commands, UI events, and the actor command seam.

use std::future::Future;
use std::num::NonZeroU32;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use harutal_config::schema::{ConfigError, ConfigV1};
use harutal_core::error::{ImageError, ToolError};
use harutal_core::events::{CompactionStatus, EventEnvelope};
use harutal_core::ids::{ApprovalId, RequestId, SessionId, StepId, TurnId, UserMessageRef};
use harutal_core::llm::{ProviderError, ProviderErrorSummary};
use harutal_core::policy::{ApprovalDecision, ApprovalPrompt};
use harutal_core::source::SourceState;
use harutal_core::traits::CancelToken;
use harutal_runtime::RuntimeInitError;
use harutal_store::fs::StoreError;
use thiserror::Error;
use tokio::sync::mpsc;

/// One user-attached image supplied to the session actor.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UserImageAttachment {
    /// Optional display name retained in the image metadata.
    pub name: Option<String>,
    /// Raw PNG, JPEG, or WebP bytes; never a path or base64 string.
    pub bytes: Vec<u8>,
}

/// One explicit user source reattachment prepared by the composer.
///
/// The quote text is already included in the outgoing `user/message` text; this record supplies
/// the provenance fields for the additive `source/reattach` audit event.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourceReattachment {
    /// Typed reference to the original `user/message` event.
    pub source: UserMessageRef,
    /// Visibility/storage state of the source at attach time.
    pub state: SourceState,
    /// Exact quote text attached to the outgoing user message.
    pub quote: String,
    /// Whether the quote was truncated to a bounded page.
    pub truncated: bool,
    /// Whether secret redaction changed the quote text.
    pub redacted: bool,
}

/// Commands accepted by one serialized session actor.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionCommand {
    /// Start a new turn with text and optional validated image attachments.
    SendMessage {
        /// User text content.
        text: String,
        /// Raw user-attached images.
        images: Vec<UserImageAttachment>,
    },
    /// Start a new turn with explicit user source reattachments recorded as audit events.
    SendMessageWithSources {
        /// User text content (including the exact reattached quotes).
        text: String,
        /// Raw user-attached images.
        images: Vec<UserImageAttachment>,
        /// Explicit reattachment provenance records, in order.
        reattachments: Vec<SourceReattachment>,
    },
    /// Start a turn carrying coalesced inbound `@mention`/settlement notices when unread items
    /// are queued; a no-op when the inbound queue is empty.
    DeliverInbound,
    /// Cancel every active wait and settle the current turn.
    Stop,
    /// Decide one pending host-tool approval.
    DecideApproval {
        /// Approval card identifier.
        approval_id: ApprovalId,
        /// User's exact decision.
        decision: ApprovalDecision,
    },
    /// Run host complete compaction, including while idle.
    FullCompaction,
    /// Rename the session by appending a `session/renamed` event.
    RenameSession {
        /// The user-supplied title; an empty title clears the custom name.
        title: String,
    },
    /// Replace settings for the next request; the in-flight request keeps its snapshot.
    UpdateSettings(Box<ConfigV1>),
    /// Close the actor and release its session resources.
    Close,
}

/// Provisional text channel used for UI-only stream deltas.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StreamChannel {
    /// Assistant-visible text.
    Text,
    /// Provider reasoning text.
    Reasoning,
}

/// High-level actor status suitable for the GUI header.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionStatus {
    /// No active turn.
    Idle,
    /// A turn or request is active.
    RunningTurn,
    /// A host approval is pending.
    AwaitingApproval,
    /// Host or model compaction is active.
    Compacting,
    /// The root session finished its turn and is waiting at zero token cost for `running`
    /// actively executing descendant subagents (ADR 0049).
    WaitingForChildren {
        /// Number of actively running descendant subagents.
        running: u32,
    },
    /// The actor is closed.
    Closed,
}

/// Notifications emitted by the actor for GUI rendering.
#[derive(Debug, Clone, PartialEq)]
pub enum UiEvent {
    /// Provisional model output; never written to the session log.
    StreamDelta {
        /// Turn that owns the delta.
        turn_id: TurnId,
        /// Step that owns the delta.
        step_id: StepId,
        /// Text or reasoning channel.
        channel: StreamChannel,
        /// Delta text.
        text: String,
    },
    /// A durable event was appended with its assigned sequence number and timestamp.
    EventAppended(EventEnvelope),
    /// A transient provider retry was scheduled; live-only and never written to the session log.
    RetryScheduled {
        /// The request identifier.
        request_id: RequestId,
        /// The attempt that failed.
        attempt: NonZeroU32,
        /// The configured maximum attempts.
        max_attempts: NonZeroU32,
        /// The backoff delay before the next attempt.
        delay: Duration,
        /// The sanitized provider error summary.
        error: ProviderErrorSummary,
    },
    /// A host approval card should be shown.
    ApprovalRequired {
        /// Host-assigned identifier bound to this approval request.
        approval_id: ApprovalId,
        /// Host-rendered approval card content.
        prompt: ApprovalPrompt,
        /// Child subagent session id when the approval was forwarded from a child.
        child_session_id: Option<SessionId>,
    },
    /// A pending host approval was decided.
    ApprovalDecided {
        /// Host-assigned identifier of the settled approval.
        approval_id: ApprovalId,
        /// User decision that settled the approval.
        decision: ApprovalDecision,
    },
    /// Actor status changed.
    StatusChanged(SessionStatus),
    /// Compaction transaction status changed.
    CompactionProgress {
        /// Transaction outcome.
        status: CompactionStatus,
    },
    /// A sanitized error should be shown inline.
    Error(String),
    /// A typed command failure suitable for outcome-specific UI handling.
    CommandError {
        /// Stable category of the failed command.
        kind: CommandErrorKind,
        /// Sanitized error message.
        message: String,
    },
    /// A sanitized warning should be shown inline.
    Warning(String),
}

/// Stable categories for errors returned by a session command.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CommandErrorKind {
    /// No content was eligible for compaction.
    NoopCompaction,
    /// The command was cancelled by Stop.
    Cancelled,
    /// Any other typed command failure.
    Other,
}

impl UiEvent {
    /// Converts an actor error into a typed UI command error.
    #[must_use]
    pub fn command_error(error: &AgentError) -> Self {
        let kind = match error {
            AgentError::Tool(ToolError::Compaction(
                harutal_core::error::CompactionError::Noop { .. },
            )) => CommandErrorKind::NoopCompaction,
            AgentError::Tool(ToolError::Cancelled) => CommandErrorKind::Cancelled,
            _ => CommandErrorKind::Other,
        };
        Self::CommandError {
            kind,
            message: error.to_string(),
        }
    }
}

/// Errors returned by the session actor and its construction.
#[derive(Debug, Error)]
pub enum AgentError {
    /// Durable session storage failed.
    #[error(transparent)]
    Store(#[from] StoreError),
    /// Typed configuration failed.
    #[error(transparent)]
    Config(#[from] ConfigError),
    /// Provider transport or wire handling failed.
    #[error(transparent)]
    Provider(#[from] ProviderError),
    /// Host tool execution or policy failed.
    #[error(transparent)]
    Tool(#[from] ToolError),
    /// Image validation or blob storage failed.
    #[error(transparent)]
    Image(#[from] ImageError),
    /// Monty runtime initialization failed.
    #[error(transparent)]
    Runtime(#[from] RuntimeInitError),
    /// A command was invalid for the actor's current state.
    #[error("invalid session state: {0}")]
    InvalidState(String),
}

/// Observer receiving live [`UiEvent`]s emitted by child subagent sessions (ADR 0049 / ADR 0050).
pub trait ChildSessionObserver: Send + Sync {
    /// Called when a child subagent emits a live UI event.
    fn on_child_event(&self, child_session_id: SessionId, event: UiEvent);
}

/// Async GUI-equivalent command handler implemented by `SessionActor` in Wave 1.
pub trait SessionCommandHandler: Send {
    /// Handles one command serially and returns resulting UI events.
    fn handle<'a>(
        &'a mut self,
        command: SessionCommand,
    ) -> Pin<Box<dyn Future<Output = Result<Vec<UiEvent>, AgentError>> + Send + 'a>>;

    /// Handles one command while forwarding UI events as they become available.
    ///
    /// The default implementation preserves the older batching behavior for test doubles and
    /// other command handlers. `SessionActor` overrides it to stream live events.
    fn handle_with_events<'a>(
        &'a mut self,
        command: SessionCommand,
        events: mpsc::UnboundedSender<UiEvent>,
        settings: Option<Arc<Mutex<mpsc::UnboundedReceiver<ConfigV1>>>>,
    ) -> Pin<Box<dyn Future<Output = Result<(), AgentError>> + Send + 'a>> {
        Box::pin(async move {
            let _settings = settings;
            let new_events = self.handle(command).await?;
            for event in new_events {
                if events.send(event).is_err() {
                    return Err(AgentError::InvalidState(
                        "the UI event receiver is closed".to_owned(),
                    ));
                }
            }
            Ok(())
        })
    }

    /// Handles one command with an optional cancellation token bound to its operation.
    ///
    /// The bridge binds a fresh token before a cancellable command is queued, so a Stop issued
    /// after the command is enqueued cancels that command rather than a later one. The default
    /// implementation delegates to [`Self::handle_with_events`] and ignores the binding for test
    /// doubles that do not own a cancellation lifecycle.
    fn handle_with_cancel<'a>(
        &'a mut self,
        command: SessionCommand,
        cancel: Option<CancelToken>,
        events: mpsc::UnboundedSender<UiEvent>,
        settings: Option<Arc<Mutex<mpsc::UnboundedReceiver<ConfigV1>>>>,
    ) -> Pin<Box<dyn Future<Output = Result<(), AgentError>> + Send + 'a>> {
        let _ = cancel;
        self.handle_with_events(command, events, settings)
    }

    /// Takes the actor's reactive wakeup receiver, when it has one (ADR 0049).
    ///
    /// Drivers select on this channel to wake an idle session immediately when an inbound
    /// board post or child settlement notice is queued.
    fn take_wake_receiver(&mut self) -> Option<mpsc::UnboundedReceiver<()>> {
        None
    }

    /// Closes the actor and releases session resources.
    fn close<'a>(&'a mut self)
    -> Pin<Box<dyn Future<Output = Result<(), AgentError>> + Send + 'a>>;
}
