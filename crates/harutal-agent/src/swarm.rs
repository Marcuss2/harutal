//! Reactive inbound delivery, zero-transcript heartbeats, and settlement notice formatting
//! for RLM subagents and the Swarm Board (ADR 0049 amended 2026-12-30).

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use harutal_core::ids::{Seq, SessionId, SwarmPostId, ToolName};
use harutal_core::llm::UsageStats;
use harutal_core::subagent::{
    DataShape, GitBranchName, SubagentHeartbeat, SubagentName, SubagentStatus, SwarmAuthor,
    SwarmMention, WorktreeDiffSummary,
};
use tokio::sync::mpsc;

use crate::actor::ApprovalNotice;

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Live zero-transcript heartbeat for one session's current or last turn.
#[derive(Debug)]
pub(crate) struct HeartbeatTracker {
    started: Instant,
    running: bool,
    steps: u32,
    last_tool: Option<ToolName>,
    last_elapsed: Duration,
}

impl HeartbeatTracker {
    pub(crate) fn new() -> Self {
        Self {
            started: Instant::now(),
            running: false,
            steps: 0,
            last_tool: None,
            last_elapsed: Duration::ZERO,
        }
    }

    pub(crate) fn start_turn(&mut self) {
        self.started = Instant::now();
        self.running = true;
        self.steps = 0;
        self.last_tool = None;
        self.last_elapsed = Duration::ZERO;
    }

    pub(crate) fn finish_turn(&mut self) {
        self.last_elapsed = self.started.elapsed();
        self.running = false;
    }

    pub(crate) fn note_step(&mut self) {
        self.steps = self.steps.saturating_add(1);
    }

    pub(crate) fn note_tool(&mut self, tool: ToolName) {
        self.last_tool = Some(tool);
    }

    pub(crate) fn snapshot(&self) -> SubagentHeartbeat {
        SubagentHeartbeat {
            steps: self.steps,
            elapsed: if self.running {
                self.started.elapsed()
            } else {
                self.last_elapsed
            },
            last_tool: self.last_tool.clone(),
        }
    }
}

/// Compact settlement notice delivered to a parent session when a child turn finishes.
#[derive(Debug, Clone)]
pub(crate) struct SettlementNotice {
    pub(crate) agent_id: SessionId,
    pub(crate) name: SubagentName,
    pub(crate) status: SubagentStatus,
    pub(crate) text_excerpt: String,
    pub(crate) has_data: bool,
    pub(crate) data_shape: Option<DataShape>,
    pub(crate) branch: Option<GitBranchName>,
    pub(crate) diff_summary: Option<WorktreeDiffSummary>,
    pub(crate) usage: UsageStats,
    pub(crate) duration: Duration,
}

/// One queued inbound item for a busy or idle recipient session.
#[derive(Debug, Clone)]
pub(crate) enum InboundItem {
    /// A child subagent turn settled.
    Settlement(SettlementNotice),
    /// A forwarded child approval request waiting for user decision.
    Approval(ApprovalNotice),
    /// A Swarm Board post that mentions the recipient.
    BoardPost {
        seq: Seq,
        post_id: SwarmPostId,
        author: SwarmAuthor,
        body: String,
        mentions: Vec<SwarmMention>,
        /// Post this board post replies to, when threaded.
        reply_to: Option<SwarmPostId>,
    },
}

fn excerpt(text: &str, max_chars: usize) -> String {
    let compact: String = text
        .chars()
        .map(|ch| if ch == '\n' || ch == '\r' { ' ' } else { ch })
        .collect();
    if compact.chars().count() <= max_chars {
        return compact;
    }
    let mut out: String = compact.chars().take(max_chars).collect();
    out.push_str("...");
    out
}

fn author_label(author: &SwarmAuthor) -> String {
    match author {
        SwarmAuthor::Lead => "@lead".to_owned(),
        SwarmAuthor::Agent { name } => format!("@{name}"),
    }
}

fn format_item(item: &InboundItem) -> String {
    match item {
        InboundItem::Approval(notice) => format!(
            "[approval requested] approval_id={} tool={} reason={:?}",
            notice.approval_id, notice.prompt.tool, notice.prompt.reason
        ),
        InboundItem::Settlement(notice) => {
            let data_shape = notice
                .data_shape
                .as_ref()
                .map_or_else(|| "none".to_owned(), DataShape::describe);
            let branch = notice
                .branch
                .as_ref()
                .map_or_else(|| "none".to_owned(), ToString::to_string);
            let diff = notice.diff_summary.as_ref().map_or_else(
                || "none".to_owned(),
                |summary| {
                    format!(
                        "{} files, +{}, -{}",
                        summary.files_changed, summary.insertions, summary.deletions
                    )
                },
            );
            format!(
                "[subagent settled] agent_id={} name={} status={} text_excerpt={:?} has_data={} data_shape={} branch={} diff_summary={} usage=(input={}, output={}, reasoning={}, cached={}) duration_ms={}\nCall tools.agents.get_result(agent_id=\"{}\") to hydrate the full `text` and structured `data`.",
                notice.agent_id,
                notice.name,
                notice.status,
                excerpt(&notice.text_excerpt, 240),
                notice.has_data,
                data_shape,
                branch,
                diff,
                notice.usage.input_tokens,
                notice.usage.output_tokens,
                notice
                    .usage
                    .reasoning_tokens
                    .map_or_else(|| "none".to_owned(), |v| v.to_string()),
                notice
                    .usage
                    .cached_input_tokens
                    .map_or_else(|| "none".to_owned(), |v| v.to_string()),
                notice.duration.as_millis(),
                notice.agent_id,
            )
        }
        InboundItem::BoardPost {
            seq,
            post_id,
            author,
            body,
            mentions,
            reply_to,
        } => {
            let mention_list = if mentions.is_empty() {
                "none".to_owned()
            } else {
                mentions
                    .iter()
                    .map(|mention| match mention {
                        SwarmMention::Lead => "@lead".to_owned(),
                        SwarmMention::All => "@all".to_owned(),
                        SwarmMention::Agent { name } => format!("@{name}"),
                    })
                    .collect::<Vec<_>>()
                    .join(", ")
            };
            let reply_to_label = reply_to.map_or_else(|| "none".to_owned(), |id| id.to_string());
            format!(
                "[swarm board post] seq={} post_id={} reply_to={} from={} mentions={} body={:?}",
                seq,
                post_id,
                reply_to_label,
                author_label(author),
                mention_list,
                body,
            )
        }
    }
}

/// Formats one coalesced inbound batch as a single model-visible runtime notice.
pub(crate) fn format_inbound_batch(items: &[InboundItem]) -> String {
    items
        .iter()
        .map(format_item)
        .collect::<Vec<_>>()
        .join("\n\n")
}

struct EndpointInner {
    busy: bool,
    wake_sent: bool,
    pending: Vec<InboundItem>,
}

/// Shared per-session inbound queue, wake signal sender, and heartbeat tracker.
///
/// Enqueueing while idle sends one wake signal; enqueueing while busy queues the item for
/// delivery right after the active `run_code` program completes, never mid-program.
pub(crate) struct SessionEndpoint {
    inner: Mutex<EndpointInner>,
    wake_tx: mpsc::UnboundedSender<()>,
    heartbeat: Mutex<HeartbeatTracker>,
}

impl SessionEndpoint {
    pub(crate) fn new(_session_id: SessionId, wake_tx: mpsc::UnboundedSender<()>) -> Self {
        Self {
            inner: Mutex::new(EndpointInner {
                busy: false,
                wake_sent: false,
                pending: Vec::new(),
            }),
            wake_tx,
            heartbeat: Mutex::new(HeartbeatTracker::new()),
        }
    }

    /// Enqueues one inbound item, waking the recipient only when it is not busy.
    pub(crate) fn enqueue(&self, item: InboundItem) {
        let mut inner = lock(&self.inner);
        inner.pending.push(item);
        if !inner.busy && !inner.wake_sent {
            inner.wake_sent = true;
            let _ignored = self.wake_tx.send(());
        }
    }

    /// Marks the session busy for the duration of an active turn.
    pub(crate) fn mark_busy(&self) {
        let mut inner = lock(&self.inner);
        inner.busy = true;
        inner.wake_sent = false;
    }

    /// Marks the session idle and re-signals if unread inbound items are still queued.
    pub(crate) fn mark_idle(&self) {
        let mut inner = lock(&self.inner);
        inner.busy = false;
        if !inner.pending.is_empty() && !inner.wake_sent {
            inner.wake_sent = true;
            let _ignored = self.wake_tx.send(());
        }
    }

    /// Drains and returns all queued inbound items in arrival order.
    pub(crate) fn take_pending(&self) -> Vec<InboundItem> {
        let mut inner = lock(&self.inner);
        inner.wake_sent = false;
        std::mem::take(&mut inner.pending)
    }

    /// Restores drained items to the front of the queue and re-arms a wake when idle.
    ///
    /// Used when a wake-driven turn could not start after draining (for example an
    /// already-cancelled turn token), so coalesced notices are never silently lost.
    pub(crate) fn requeue(&self, items: Vec<InboundItem>) {
        if items.is_empty() {
            return;
        }
        self.requeue_silent(items);
        let mut inner = lock(&self.inner);
        if !inner.busy && !inner.wake_sent {
            inner.wake_sent = true;
            let _ignored = self.wake_tx.send(());
        }
    }

    /// Restores drained items to the front of the queue without sending a wake signal.
    pub(crate) fn requeue_silent(&self, items: Vec<InboundItem>) {
        if items.is_empty() {
            return;
        }
        let mut inner = lock(&self.inner);
        let mut restored = items;
        restored.append(&mut inner.pending);
        inner.pending = restored;
    }

    pub(crate) fn has_pending(&self) -> bool {
        !lock(&self.inner).pending.is_empty()
    }

    pub(crate) fn is_busy(&self) -> bool {
        lock(&self.inner).busy
    }

    pub(crate) fn heartbeat_start_turn(&self) {
        lock(&self.heartbeat).start_turn();
    }

    pub(crate) fn heartbeat_finish_turn(&self) {
        lock(&self.heartbeat).finish_turn();
    }

    pub(crate) fn heartbeat_note_step(&self) {
        lock(&self.heartbeat).note_step();
    }

    pub(crate) fn heartbeat_note_tool(&self, tool: ToolName) {
        lock(&self.heartbeat).note_tool(tool);
    }

    pub(crate) fn heartbeat_snapshot(&self) -> SubagentHeartbeat {
        lock(&self.heartbeat).snapshot()
    }
}

/// Convenience alias used across actor/driver state.
pub(crate) type SharedEndpoint = Arc<SessionEndpoint>;
