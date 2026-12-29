//! Per-program deferred compaction event queue shared by the compactor and context tools.
//!
//! `context.compact` validates against the session log plus queued events and returns post-plan
//! statistics immediately, but the actual `compaction/*` events are appended by the turn loop at
//! `program/end` after the memory commit/rejection (ADR 0042). A failed program discards the
//! queue. Provisional sequence numbers are rebased to follow the current log tail before every
//! view and at final commit; summary shadow closures that reference queued summary events are
//! remapped in the same pass.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use harutal_core::events::{EventEnvelope, SessionEvent};
use harutal_core::ids::Seq;
use jiff::Timestamp;

/// Shared queue of deferred compaction events for the current program.
pub(crate) type PendingCompaction = Arc<Mutex<Vec<EventEnvelope>>>;

/// Creates an empty shared pending-compaction queue.
pub(crate) fn new_pending() -> PendingCompaction {
    Arc::new(Mutex::new(Vec::new()))
}

fn lock(pending: &PendingCompaction) -> std::sync::MutexGuard<'_, Vec<EventEnvelope>> {
    pending
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn next_seq(events: &[EventEnvelope]) -> Seq {
    Seq(events
        .iter()
        .map(|event| event.seq.0)
        .max()
        .map_or(0, |max| max.saturating_add(1)))
}

/// Rebases queued events so they start at `base` and remaps pending-sequence references inside
/// summary payloads.
pub(crate) fn rebase_pending(events: &mut [EventEnvelope], base: Seq) {
    if events.is_empty() {
        return;
    }
    let old_base = events
        .iter()
        .map(|event| event.seq.0)
        .min()
        .unwrap_or(base.0);
    let mut mapping: BTreeMap<u64, u64> = BTreeMap::new();
    for index in 0..events.len() {
        let old = old_base.saturating_add(index as u64);
        let new = base.0.saturating_add(index as u64);
        mapping.insert(old, new);
    }
    for (index, envelope) in events.iter_mut().enumerate() {
        envelope.seq = Seq(base.0.saturating_add(index as u64));
        if let SessionEvent::CompactionSummary {
            anchor_seq,
            shadowed_seqs,
            ..
        } = &mut envelope.event
        {
            if let Some(mapped) = mapping.get(&anchor_seq.0) {
                *anchor_seq = Seq(*mapped);
            }
            for seq in shadowed_seqs.iter_mut() {
                if let Some(mapped) = mapping.get(&seq.0) {
                    *seq = Seq(*mapped);
                }
            }
        }
    }
}

/// Returns the current log events followed by the queued pending events rebased after the tail.
pub(crate) fn view_events(
    log_events: &[EventEnvelope],
    pending: &PendingCompaction,
) -> Vec<EventEnvelope> {
    let base = next_seq(log_events);
    let mut guard = lock(pending);
    rebase_pending(&mut guard, base);
    let mut combined = Vec::with_capacity(log_events.len().saturating_add(guard.len()));
    combined.extend(log_events.iter().cloned());
    combined.extend(guard.iter().cloned());
    combined
}

/// Appends `new_events` to the pending queue after `log_events` and existing pending events,
/// returning the combined log-plus-pending view.
pub(crate) fn append_pending(
    log_events: &[EventEnvelope],
    pending: &PendingCompaction,
    new_events: Vec<SessionEvent>,
) -> Vec<EventEnvelope> {
    let base = next_seq(log_events);
    let mut guard = lock(pending);
    rebase_pending(&mut guard, base);
    let mut combined = Vec::with_capacity(
        log_events
            .len()
            .saturating_add(guard.len())
            .saturating_add(new_events.len()),
    );
    combined.extend(log_events.iter().cloned());
    combined.extend(guard.iter().cloned());
    let mut event_base = next_seq(&combined);
    for event in new_events {
        let envelope = EventEnvelope::new(event_base, Timestamp::now(), event);
        event_base = Seq(event_base.0.saturating_add(1));
        guard.push(envelope.clone());
        combined.push(envelope);
    }
    combined
}

/// Removes and returns all pending compaction events, leaving the queue empty.
pub(crate) fn take_pending(pending: &PendingCompaction) -> Vec<EventEnvelope> {
    std::mem::take(&mut *lock(pending))
}

/// Discards all pending compaction events.
pub(crate) fn clear_pending(pending: &PendingCompaction) {
    lock(pending).clear();
}

/// Rebase a taken pending list to an exact final base sequence, updating summary references.
pub(crate) fn rebase_taken(mut events: Vec<EventEnvelope>, base: Seq) -> Vec<SessionEvent> {
    rebase_pending(&mut events, base);
    events.into_iter().map(|event| event.event).collect()
}
