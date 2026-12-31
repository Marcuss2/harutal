//! V1 append-only JSONL session event log, single-writer locking, content-addressed image blobs, deterministic projections, and crash recovery (ADRs 0017/0018).
//!
//! Post-v1: search index, blob retention/GC.
pub mod blobs;
pub mod export;
pub mod fs;
pub mod jsonl;
pub mod lock;
pub mod projection;
pub mod recovery;

pub use blobs::{BlobLimits, BlobStore, ImageMetadata, StoredBlob};
pub use export::export_session;
pub use fs::{SessionDir, StoreError};
pub use jsonl::{
    JsonlLog, JsonlWriter, LogPrefix, RepairReport, SPLIT_EVENT_THRESHOLD, SplitReport,
};
pub use lock::{LockHolder, SessionLock};
pub use projection::{
    ProjectedHistory, ProjectionEngine, UiProjection, expand_context_checkpoints,
    live_events_for_checkpoint,
};
pub use recovery::{RecoveryOutcome, RecoveryPlan, RecoveryScanner, recover_writer};

#[cfg(test)]
mod test_support;
