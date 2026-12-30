//! Background child session driver: runs child turns, settles results, delivers reactive
//! settlement notices, evicts idle Monty workers, and handles scoped cancellation (ADR 0049).

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use harutal_config::schema::ConfigV1;
use harutal_config::xdg::XdgRoots;
use harutal_core::error::{CompactionError, ToolError};
use harutal_core::events::{SessionEvent, TurnEndReason};
use harutal_core::llm::UsageStats;
use harutal_core::subagent::{DataPayloadRef, SubagentStatus, SubagentWorkspace};
use harutal_core::traits::CodeRuntime;
use harutal_store::blobs::{BlobLimits, BlobStore};
use harutal_store::fs::SessionDir;
use harutal_store::jsonl::JsonlLog;
use tokio::sync::mpsc;

use crate::actor::SessionActor;
use crate::protocol::{
    AgentError, ChildSessionObserver, SessionCommand, SessionCommandHandler as _, UiEvent,
};
use crate::redact::{SharedRedactor, redact_data_payload_ref, redact_memory_value};
use crate::swarm::{InboundItem, SettlementNotice};
use crate::tools::agents::{
    ActiveChildGuard, ChildDriverCommand, LiveChild, SettledSnapshot, SubagentResultSlot,
    SubagentTreeState, compute_worktree_diff_summary, summarize_child_turn,
};
use crate::tools::pipeline::EventSink;
use crate::turn_loop::lock;

/// Construction inputs for one background child session driver task.
pub(crate) struct ChildDriverSetup {
    pub(crate) actor: SessionActor,
    pub(crate) wake_rx: Option<mpsc::UnboundedReceiver<()>>,
    pub(crate) command_rx: mpsc::UnboundedReceiver<ChildDriverCommand>,
    pub(crate) live: Arc<LiveChild>,
    pub(crate) tree: Arc<SubagentTreeState>,
    pub(crate) runtime: Arc<dyn CodeRuntime>,
    pub(crate) parent_sink: Arc<dyn EventSink>,
    pub(crate) parent_blobs: Arc<BlobStore>,
    pub(crate) redactor: SharedRedactor,
    pub(crate) xdg: XdgRoots,
    pub(crate) parent_config: ConfigV1,
    pub(crate) child_dir: SessionDir,
    pub(crate) child_log: JsonlLog,
    pub(crate) result_slot: SubagentResultSlot,
    pub(crate) child_observer: Option<Arc<dyn ChildSessionObserver>>,
    pub(crate) initial_command: Option<ChildDriverCommand>,
    pub(crate) initial_guard: Option<ActiveChildGuard>,
}

/// Waits for one wake signal, disabling the wake arm once its sender channel closes.
async fn wait_wake(wake_rx: &mut Option<mpsc::UnboundedReceiver<()>>) -> bool {
    let Some(receiver) = wake_rx.as_mut() else {
        std::future::pending::<()>().await;
        return false;
    };
    let woke = receiver.recv().await.is_some();
    if !woke {
        *wake_rx = None;
    }
    woke
}

pub(crate) fn spawn_child_driver(setup: ChildDriverSetup) {
    let _ignored = tokio::spawn(run_child_driver(setup));
}

async fn run_child_driver(setup: ChildDriverSetup) {
    let ChildDriverSetup {
        mut actor,
        mut wake_rx,
        mut command_rx,
        live,
        tree,
        runtime,
        parent_sink,
        parent_blobs,
        redactor,
        xdg,
        parent_config,
        child_dir,
        child_log,
        result_slot,
        child_observer,
        initial_command,
        initial_guard,
    } = setup;
    let mut pending: Option<(ChildDriverCommand, Option<ActiveChildGuard>)> =
        initial_command.map(|command| (command, initial_guard));
    loop {
        let (command, guard) = if let Some(item) = pending.take() {
            item
        } else {
            let next = tokio::select! {
                biased;
                command = command_rx.recv() => {
                    if let Some(command) = command {
                        Some((command, None))
                    } else {
                        let _ignored = actor.close().await;
                        tree.remove_live_child(live.session_id);
                        tree.remove_endpoint(live.session_id);
                        return;
                    }
                }
                woke = wait_wake(&mut wake_rx) => {
                    if !woke || live.endpoint.is_busy() || !live.endpoint.has_pending() {
                        continue;
                    }
                    Some((ChildDriverCommand::RunInbound, None))
                }
            };
            let Some(item) = next else {
                continue;
            };
            item
        };
        match command {
            ChildDriverCommand::Cancel => {
                live.cancel_token().cancel();
                if live.is_running() {
                    continue;
                }
                let has_settled = lock(&live.state).last_settled.is_some();
                if !has_settled {
                    settle_cancelled_without_turn(&live, &tree, &parent_sink);
                }
                let _ignored = actor.close().await;
                tree.remove_live_child(live.session_id);
                tree.remove_endpoint(live.session_id);
                return;
            }
            ChildDriverCommand::RunPrompt {
                text,
                config_update,
                run_swap_compaction,
                timeout,
                guard: command_guard,
            } => {
                let guard = guard.or(command_guard);
                let exit = drive_child_turn(
                    &mut actor,
                    ChildTurnInput {
                        prompt: Some(text),
                        config_update,
                        run_swap_compaction,
                        timeout,
                        guard,
                    },
                    &live,
                    &tree,
                    &runtime,
                    &parent_sink,
                    &parent_blobs,
                    &redactor,
                    &xdg,
                    &parent_config,
                    &child_dir,
                    &child_log,
                    &result_slot,
                    &child_observer,
                )
                .await;
                if exit {
                    let _ignored = actor.close().await;
                    tree.remove_live_child(live.session_id);
                    tree.remove_endpoint(live.session_id);
                    return;
                }
            }
            ChildDriverCommand::RunInbound => {
                let exit = drive_child_turn(
                    &mut actor,
                    ChildTurnInput {
                        prompt: None,
                        config_update: None,
                        run_swap_compaction: false,
                        timeout: None,
                        guard: None,
                    },
                    &live,
                    &tree,
                    &runtime,
                    &parent_sink,
                    &parent_blobs,
                    &redactor,
                    &xdg,
                    &parent_config,
                    &child_dir,
                    &child_log,
                    &result_slot,
                    &child_observer,
                )
                .await;
                if exit {
                    let _ignored = actor.close().await;
                    tree.remove_live_child(live.session_id);
                    tree.remove_endpoint(live.session_id);
                    return;
                }
            }
        }
    }
}

struct ChildTurnInput {
    prompt: Option<String>,
    config_update: Option<Box<ConfigV1>>,
    run_swap_compaction: bool,
    timeout: Option<harutal_core::ids::PositiveDuration>,
    guard: Option<ActiveChildGuard>,
}

#[expect(
    clippy::too_many_arguments,
    reason = "child turn driver threads the shared actor, tree, blob, and log seams explicitly"
)]
async fn drive_child_turn(
    actor: &mut SessionActor,
    input: ChildTurnInput,
    live: &Arc<LiveChild>,
    tree: &Arc<SubagentTreeState>,
    runtime: &Arc<dyn CodeRuntime>,
    parent_sink: &Arc<dyn EventSink>,
    parent_blobs: &Arc<BlobStore>,
    redactor: &SharedRedactor,
    _xdg: &XdgRoots,
    parent_config: &ConfigV1,
    child_dir: &SessionDir,
    child_log: &JsonlLog,
    result_slot: &SubagentResultSlot,
    child_observer: &Option<Arc<dyn ChildSessionObserver>>,
) -> bool {
    let ChildTurnInput {
        prompt,
        config_update,
        run_swap_compaction,
        timeout,
        guard,
    } = input;
    let _ = _xdg;
    if prompt.is_none() && !live.endpoint.has_pending() {
        return false;
    }
    let budget_block: Option<(u64, u64)> = if prompt.is_none()
        && let Some((used, limit)) = actor.subagent_tree_budget_exceeded()
    {
        let _drained = live.endpoint.take_pending();
        live.endpoint.mark_idle();
        Some((used, limit))
    } else {
        None
    };
    if budget_block.is_none()
        && let Some(config) = config_update
    {
        let _ignored = actor.handle(SessionCommand::UpdateSettings(config)).await;
    }
    let mut swap_error: Option<AgentError> = None;
    if run_swap_compaction && budget_block.is_none() {
        match actor.handle(SessionCommand::FullCompaction).await {
            Ok(_) | Err(AgentError::Tool(ToolError::Compaction(CompactionError::Noop { .. }))) => {}
            Err(error) => swap_error = Some(error),
        }
    }
    *lock(result_slot) = None;
    let events_before = child_log
        .read_active_prefix()
        .map(|prefix| prefix.events.len())
        .unwrap_or(0);
    let turn_started = Instant::now();
    {
        let mut state = lock(&live.state);
        state.running = true;
    }
    let turn_cancel = live.cancel_token().child();
    let timed_out = Arc::new(AtomicBool::new(false));
    let timeout_handle = timeout.map(|duration| {
        let cancel = turn_cancel.clone();
        let flag = Arc::clone(&timed_out);
        tokio::spawn(async move {
            tokio::time::sleep(duration.as_duration()).await;
            flag.store(true, Ordering::Release);
            cancel.cancel();
        })
    });
    let (ev_tx, mut ev_rx) = mpsc::unbounded_channel::<UiEvent>();
    let child_id = live.session_id;
    let forwarder = match child_observer {
        Some(observer) => {
            let observer = Arc::clone(observer);
            Some(tokio::spawn(async move {
                while let Some(event) = ev_rx.recv().await {
                    observer.on_child_event(child_id, event);
                }
            }))
        }
        None => Some(tokio::spawn(async move {
            while ev_rx.recv().await.is_some() {}
        })),
    };
    let turn_result: Result<(), AgentError> = if let Some((used, limit)) = budget_block {
        Err(AgentError::Tool(ToolError::BudgetExceeded { used, limit }))
    } else if let Some(error) = swap_error {
        Err(error)
    } else if let Some(text) = prompt {
        actor
            .handle_with_cancel(
                SessionCommand::SendMessage {
                    text,
                    images: Vec::new(),
                },
                Some(turn_cancel.clone()),
                ev_tx.clone(),
                None,
            )
            .await
    } else {
        actor
            .handle_with_cancel(
                SessionCommand::DeliverInbound,
                Some(turn_cancel.clone()),
                ev_tx.clone(),
                None,
            )
            .await
    };
    // Release the event sender before awaiting the forwarder (budget/swap short-circuits never pass it).
    drop(ev_tx);
    if let Some(handle) = timeout_handle {
        handle.abort();
    }
    if let Some(forwarder) = forwarder {
        let _ignored = forwarder.await;
    }
    let was_timed_out = timed_out.load(Ordering::Acquire);
    let child_events = child_log
        .read_active_prefix()
        .map(|prefix| prefix.events)
        .unwrap_or_default();
    let invocation_events = if events_before <= child_events.len() {
        &child_events[events_before..]
    } else {
        &child_events[..]
    };
    let (mut final_text, usage, turn_end_reason) = summarize_child_turn(invocation_events);
    let status = if matches!(
        &turn_result,
        Err(AgentError::Tool(ToolError::BudgetExceeded { .. }))
    ) {
        SubagentStatus::BudgetExhausted
    } else if was_timed_out {
        SubagentStatus::TimedOut
    } else if live.cancel_token().is_cancelled() {
        SubagentStatus::Cancelled
    } else if turn_result.is_err() {
        SubagentStatus::Failed
    } else {
        match turn_end_reason {
            Some(TurnEndReason::Complete) => SubagentStatus::Completed,
            Some(TurnEndReason::Limit) => SubagentStatus::MaxStepsReached,
            Some(TurnEndReason::Cancelled | TurnEndReason::Interrupted) => {
                SubagentStatus::Cancelled
            }
            Some(TurnEndReason::Error) | None => SubagentStatus::Failed,
        }
    };
    if final_text.is_empty()
        && let Err(error) = &turn_result
    {
        final_text = error.to_string();
    }
    {
        let guard = lock(redactor);
        guard.redact_in_place(&mut final_text);
    }

    let data_ref = prepare_settled_data(
        result_slot,
        child_dir,
        parent_blobs,
        redactor,
        parent_config,
    );
    let (branch, diff_summary) = match &live.lineage.workspace {
        SubagentWorkspace::Inherit => (None, None),
        SubagentWorkspace::Worktree {
            branch,
            base_commit,
        } => {
            let summary = compute_worktree_diff_summary(&live.workspace_path, *base_commit).await;
            (Some(branch.clone()), summary)
        }
    };
    let duration = turn_started.elapsed();
    let _ignored = parent_sink.append_batch(&[SessionEvent::SubagentSettled {
        child_session_id: live.session_id,
        name: live.lineage.name.clone(),
        status,
        usage,
        duration,
        diff_summary: diff_summary.clone(),
        data_ref: data_ref.clone(),
    }]);
    let snapshot = SettledSnapshot {
        status,
        text: final_text.clone(),
        data_ref: data_ref.clone(),
        branch: branch.clone(),
        diff_summary: diff_summary.clone(),
        usage,
        duration,
    };
    {
        let mut state = lock(&live.state);
        state.running = false;
        state.last_settled = Some(snapshot);
    }
    drop(guard);
    deliver_settlement_notice(
        tree,
        live,
        SettlementNotice {
            agent_id: live.session_id,
            name: live.lineage.name.clone(),
            status,
            text_excerpt: final_text,
            has_data: data_ref.is_some(),
            data_shape: data_ref.as_ref().map(|payload| payload.shape().clone()),
            branch,
            diff_summary,
            usage,
            duration,
        },
    );
    // Evict every settled child's Monty worker, including isolated `board=False` children,
    // so idle `harutal-monty-worker` subprocesses never leak after settlement.
    let _evicted = runtime.evict_session(live.session_id);
    live.cancel_token().is_cancelled()
}

fn prepare_settled_data(
    result_slot: &SubagentResultSlot,
    child_dir: &SessionDir,
    parent_blobs: &Arc<BlobStore>,
    redactor: &SharedRedactor,
    parent_config: &ConfigV1,
) -> Option<DataPayloadRef> {
    let mut payload = lock(result_slot).take()?;
    if let DataPayloadRef::Blob { digest, .. } = &payload {
        let child_blobs = BlobStore::with_limits(
            child_dir.clone(),
            BlobLimits {
                max_image_bytes: parent_config.limits.max_image_bytes,
                max_pixels: BlobLimits::default().max_pixels,
            },
        );
        if let Ok(mut value) = child_blobs.read_data_value(digest) {
            {
                let guard = lock(redactor);
                redact_memory_value(&guard, &mut value);
            }
            if let Ok(stored) =
                parent_blobs.store_data_payload(value, parent_config.limits.subagent_max_data_bytes)
            {
                payload = stored;
            }
        }
    }
    {
        let guard = lock(redactor);
        redact_data_payload_ref(&guard, &mut payload);
    }
    Some(payload)
}

fn deliver_settlement_notice(
    tree: &Arc<SubagentTreeState>,
    live: &Arc<LiveChild>,
    notice: SettlementNotice,
) {
    let parent_id = live.lineage.parent_session_id;
    if let Some(endpoint) = tree.endpoint(parent_id) {
        endpoint.enqueue(InboundItem::Settlement(notice));
    }
}

fn settle_cancelled_without_turn(
    live: &Arc<LiveChild>,
    tree: &Arc<SubagentTreeState>,
    parent_sink: &Arc<dyn EventSink>,
) {
    let usage = UsageStats::default();
    let duration = Duration::ZERO;
    let (branch, diff_summary) = match &live.lineage.workspace {
        SubagentWorkspace::Inherit => (None, None),
        SubagentWorkspace::Worktree { branch, .. } => (Some(branch.clone()), None),
    };
    let _ignored = parent_sink.append_batch(&[SessionEvent::SubagentSettled {
        child_session_id: live.session_id,
        name: live.lineage.name.clone(),
        status: SubagentStatus::Cancelled,
        usage,
        duration,
        diff_summary: diff_summary.clone(),
        data_ref: None,
    }]);
    {
        let mut state = lock(&live.state);
        state.running = false;
        state.last_settled = Some(SettledSnapshot {
            status: SubagentStatus::Cancelled,
            text: String::new(),
            data_ref: None,
            branch: branch.clone(),
            diff_summary: diff_summary.clone(),
            usage,
            duration,
        });
    }
    deliver_settlement_notice(
        tree,
        live,
        SettlementNotice {
            agent_id: live.session_id,
            name: live.lineage.name.clone(),
            status: SubagentStatus::Cancelled,
            text_excerpt: String::new(),
            has_data: false,
            data_shape: None,
            branch,
            diff_summary,
            usage,
            duration,
        },
    );
}
