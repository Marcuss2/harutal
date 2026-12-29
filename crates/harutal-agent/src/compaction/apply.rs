//! Atomic append-only application of validated compaction plans.

use harutal_core::error::ToolError;
use harutal_core::events::{CompactionStatus, CompactionTrigger, SessionEvent};
use harutal_core::ids::CompactionId;
use uuid::Uuid;

use crate::tools::pipeline::EventSink;

/// One validated compaction transaction ready to append to the session log.
///
/// `events` is the complete ordered transaction: `compaction/start`, zero or more
/// `compaction/prune`/`compaction/summary` events, and `compaction/end { status: Ok }`.
#[derive(Debug, Clone, PartialEq)]
pub struct CompactionPlan {
    /// Host-generated compaction identifier shared by every event in the transaction.
    pub compaction_id: CompactionId,
    /// What started the transaction; must match the `compaction/start` event.
    pub trigger: CompactionTrigger,
    /// Ordered transaction events, including the closing `compaction/end { status: Ok }`.
    pub events: Vec<SessionEvent>,
    /// Whether this transaction replaces the first compactable unit (`b0`).
    pub replaced_head: bool,
    /// Whether the actor must reset a stateful Responses chain for this transaction.
    pub chain_reset: bool,
}

/// Generates a fresh `UUIDv7` compaction transaction identifier.
#[must_use]
pub fn next_compaction_id() -> CompactionId {
    CompactionId::from_u128(Uuid::now_v7().as_u128())
}

/// Appends a validated compaction transaction atomically and append-only.
///
/// The transaction is appended in three batches: `compaction/start`, the middle
/// prune/summary events, and the closing `compaction/end { status: Ok }`. A crash or sink
/// failure between batches leaves an unclosed transaction that projection ignores until
/// recovery records it as failed, and the originals in the log are never mutated.
///
/// # Errors
///
/// Returns [`ToolError::Validation`] when `plan` is not a well-formed single transaction, or
/// a sink error when an append fails.
pub fn apply_plan(sink: &dyn EventSink, plan: &CompactionPlan) -> Result<(), ToolError> {
    validate_plan(plan)?;
    let events = &plan.events;
    let last = events.len().saturating_sub(1);
    sink.append_batch(&events[..1])?;
    if last > 1
        && let Err(error) = sink.append_batch(&events[1..last])
    {
        let _ignored = sink.append_batch(&[SessionEvent::CompactionEnd {
            compaction_id: plan.compaction_id,
            status: CompactionStatus::Failed {
                error: "failed to append compaction transaction events".to_owned(),
            },
        }]);
        return Err(error);
    }
    sink.append_batch(&events[last..])?;
    Ok(())
}

fn validate_plan(plan: &CompactionPlan) -> Result<(), ToolError> {
    let events = &plan.events;
    if events.len() < 3 {
        return Err(ToolError::Validation {
            message:
                "compaction plan must contain a start, at least one prune or summary, and an end"
                    .to_owned(),
        });
    }
    let Some(first) = events.first() else {
        return Err(ToolError::Validation {
            message: "compaction plan is empty".to_owned(),
        });
    };
    match first {
        SessionEvent::CompactionStart {
            compaction_id,
            trigger,
        } if *compaction_id == plan.compaction_id && *trigger == plan.trigger => {}
        _ => {
            return Err(ToolError::Validation {
                message: "compaction plan must start with a matching compaction/start event"
                    .to_owned(),
            });
        }
    }
    let Some(last) = events.last() else {
        return Err(ToolError::Validation {
            message: "compaction plan is empty".to_owned(),
        });
    };
    match last {
        SessionEvent::CompactionEnd {
            compaction_id,
            status: CompactionStatus::Ok,
        } if *compaction_id == plan.compaction_id => {}
        _ => {
            return Err(ToolError::Validation {
                message: "compaction plan must end with a matching ok compaction/end event"
                    .to_owned(),
            });
        }
    }
    for event in &events[1..events.len().saturating_sub(1)] {
        match event {
            SessionEvent::CompactionPrune { compaction_id, .. }
            | SessionEvent::CompactionSummary { compaction_id, .. }
            | SessionEvent::CompactionSummarizer { compaction_id, .. }
                if *compaction_id == plan.compaction_id => {}
            _ => {
                return Err(ToolError::Validation {
                    message:
                        "compaction plan middle events must be matching prune or summary events"
                            .to_owned(),
                });
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use harutal_core::events::{CompactionStatus, CompactionTrigger, PruneAction, SessionEvent};
    use harutal_core::ids::{BlockId, CompactionId, Seq};

    use super::*;

    #[derive(Default)]
    struct RecordingSink {
        batches: Mutex<Vec<Vec<SessionEvent>>>,
        fail_batch: Mutex<Option<usize>>,
    }

    impl EventSink for RecordingSink {
        fn append_batch(&self, events: &[SessionEvent]) -> Result<Vec<Seq>, ToolError> {
            let mut batches = self.batches.lock().unwrap();
            let index = batches.len();
            let mut fail = self.fail_batch.lock().unwrap();
            if *fail == Some(index) {
                *fail = None;
                return Err(ToolError::Io {
                    message: "injected sink failure".to_owned(),
                });
            }
            drop(fail);
            batches.push(events.to_vec());
            Ok((0..events.len()).map(|offset| Seq(offset as u64)).collect())
        }
    }

    fn compaction_id() -> CompactionId {
        "00000000-0000-7000-8000-0000000000c1".parse().unwrap()
    }

    fn plan() -> CompactionPlan {
        let id = compaction_id();
        CompactionPlan {
            compaction_id: id,
            trigger: CompactionTrigger::ModelBlocks,
            events: vec![
                SessionEvent::CompactionStart {
                    compaction_id: id,
                    trigger: CompactionTrigger::ModelBlocks,
                },
                SessionEvent::CompactionPrune {
                    compaction_id: id,
                    target_seq: Seq(3),
                    action: PruneAction::ToolResultsDropped {
                        block_id: BlockId::new(0),
                        replacement_text: "[block 0 · tool result dropped]".to_owned(),
                    },
                },
                SessionEvent::CompactionEnd {
                    compaction_id: id,
                    status: CompactionStatus::Ok,
                },
            ],
            replaced_head: true,
            chain_reset: true,
        }
    }

    #[test]
    fn apply_plan_appends_start_middle_end_in_order() {
        let sink = RecordingSink::default();
        let plan = plan();
        apply_plan(&sink, &plan).unwrap();
        let batches = sink.batches.lock().unwrap().clone();
        assert_eq!(
            batches.len(),
            3,
            "start, middle, and end are separate batches"
        );
        assert_eq!(batches[0], vec![plan.events[0].clone()]);
        assert_eq!(batches[1], vec![plan.events[1].clone()]);
        assert_eq!(batches[2], vec![plan.events[2].clone()]);
    }

    #[test]
    fn apply_plan_rejects_malformed_transactions() {
        let sink = RecordingSink::default();
        let mut wrong_trigger = plan();
        wrong_trigger.trigger = CompactionTrigger::Threshold;
        assert!(matches!(
            apply_plan(&sink, &wrong_trigger),
            Err(ToolError::Validation { .. })
        ));
        let mut wrong_end = plan();
        wrong_end.events[2] = SessionEvent::CompactionEnd {
            compaction_id: compaction_id(),
            status: CompactionStatus::Failed {
                error: "boom".to_owned(),
            },
        };
        assert!(matches!(
            apply_plan(&sink, &wrong_end),
            Err(ToolError::Validation { .. })
        ));
        let mut no_effect = plan();
        no_effect.events.remove(1);
        assert!(matches!(
            apply_plan(&sink, &no_effect),
            Err(ToolError::Validation { .. })
        ));
        assert!(sink.batches.lock().unwrap().is_empty());
    }

    #[test]
    fn apply_plan_attempts_failed_end_when_middle_append_fails() {
        let sink = RecordingSink::default();
        *sink.fail_batch.lock().unwrap() = Some(1);
        let plan = plan();
        let error = apply_plan(&sink, &plan).unwrap_err();
        assert!(matches!(error, ToolError::Io { .. }));
        let batches = sink.batches.lock().unwrap().clone();
        assert_eq!(batches.len(), 2, "start plus best-effort failed end");
        assert!(matches!(
            &batches[1][0],
            SessionEvent::CompactionEnd {
                status: CompactionStatus::Failed { .. },
                ..
            }
        ));
    }

    #[test]
    fn next_compaction_id_is_unique() {
        let first = next_compaction_id();
        let second = next_compaction_id();
        assert_ne!(first, second);
    }
}
