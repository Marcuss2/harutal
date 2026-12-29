//! Test-only checkpoints for observing filesystem scan cancellation mid-chunk.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant};

struct ProbeState {
    reached: bool,
    released: bool,
}

struct ProbeInner {
    prefix: String,
    checkpoint_chunk: usize,
    state: Mutex<ProbeState>,
    cv: Condvar,
    chunks: AtomicUsize,
    files: AtomicUsize,
    active: AtomicUsize,
}

impl ProbeInner {
    fn after_chunk(&self) {
        let index = self.chunks.fetch_add(1, Ordering::SeqCst);
        if index.saturating_add(1) != self.checkpoint_chunk {
            return;
        }
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        state.reached = true;
        self.cv.notify_all();
        while !state.released {
            state = self
                .cv
                .wait(state)
                .unwrap_or_else(|poisoned| poisoned.into_inner());
        }
    }
}

/// Installed scan probe that counts chunks and files and pauses after a chosen chunk.
pub(crate) struct ScanProbe {
    inner: Arc<ProbeInner>,
}

impl ScanProbe {
    /// Blocks until the configured checkpoint chunk has been processed.
    ///
    /// Returns `false` when `timeout` elapses first.
    pub(crate) fn wait_reached_for(&self, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        let mut state = self
            .inner
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        while !state.reached {
            let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                return false;
            };
            let (guard, result) = self
                .inner
                .cv
                .wait_timeout(state, remaining)
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            state = guard;
            if result.timed_out() && !state.reached {
                return false;
            }
        }
        true
    }

    /// Releases the checkpoint so the scan can continue.
    pub(crate) fn release(&self) {
        let mut state = self
            .inner
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        state.released = true;
        self.inner.cv.notify_all();
    }

    /// Returns the number of chunks processed for the matched path.
    pub(crate) fn chunks(&self) -> usize {
        self.inner.chunks.load(Ordering::SeqCst)
    }

    /// Returns the number of files entered for the matched prefix.
    pub(crate) fn files(&self) -> usize {
        self.inner.files.load(Ordering::SeqCst)
    }

    /// Returns the number of scans currently inside `grep_file` for the matched prefix.
    pub(crate) fn active(&self) -> usize {
        self.inner.active.load(Ordering::SeqCst)
    }
}

impl Drop for ScanProbe {
    fn drop(&mut self) {
        let mut registry = registry()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        registry.retain(|probe| !Arc::ptr_eq(probe, &self.inner));
    }
}

fn registry() -> &'static Mutex<Vec<Arc<ProbeInner>>> {
    static REGISTRY: OnceLock<Mutex<Vec<Arc<ProbeInner>>>> = OnceLock::new();
    REGISTRY.get_or_init(|| Mutex::new(Vec::new()))
}

/// Installs a probe for display paths starting with `prefix` that pauses after `checkpoint_chunk`.
pub(crate) fn install(prefix: &str, checkpoint_chunk: usize) -> ScanProbe {
    let inner = Arc::new(ProbeInner {
        prefix: prefix.to_owned(),
        checkpoint_chunk,
        state: Mutex::new(ProbeState {
            reached: false,
            released: false,
        }),
        cv: Condvar::new(),
        chunks: AtomicUsize::new(0),
        files: AtomicUsize::new(0),
        active: AtomicUsize::new(0),
    });
    registry()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .push(Arc::clone(&inner));
    ScanProbe { inner }
}

/// Per-file scan guard. Counts entry and active scans for any matching probe.
pub(crate) struct FileGuard {
    probe: Option<Arc<ProbeInner>>,
}

impl FileGuard {
    /// Records that another chunk has been processed.
    pub(crate) fn after_chunk(&self) {
        if let Some(probe) = &self.probe {
            probe.after_chunk();
        }
    }
}

impl Drop for FileGuard {
    fn drop(&mut self) {
        if let Some(probe) = &self.probe {
            probe.active.fetch_sub(1, Ordering::SeqCst);
        }
    }
}

/// Enters a file scan and returns a guard that tracks its chunks.
pub(crate) fn enter(display: &str) -> FileGuard {
    let probe = {
        let registry = registry()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        registry
            .iter()
            .filter(|probe| display.starts_with(probe.prefix.as_str()))
            .max_by_key(|probe| probe.prefix.len())
            .map(Arc::clone)
    };
    if let Some(probe) = &probe {
        probe.files.fetch_add(1, Ordering::SeqCst);
        probe.active.fetch_add(1, Ordering::SeqCst);
    }
    FileGuard { probe }
}
