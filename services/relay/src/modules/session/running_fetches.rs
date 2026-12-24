use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use tokio_util::sync::{CancellationToken, DropGuard};

/// The FETCHes a session worker is running, keyed by downstream Request ID.
#[derive(Default)]
pub(crate) struct RunningFetches {
    /// Removing an entry cancels its token.
    entries: Mutex<HashMap<u64, DropGuard>>,
}

impl RunningFetches {
    /// Registers a FETCH; the entry is removed when the last clone of the
    /// returned guard is dropped or when the FETCH is cancelled.
    pub(crate) fn register(self: &Arc<Self>, request_id: u64) -> RunningFetch {
        let cancellation = CancellationToken::new();
        self.entries
            .lock()
            .expect("running fetches poisoned")
            .insert(request_id, cancellation.clone().drop_guard());
        RunningFetch {
            _guard: Arc::new(RunningFetchGuard {
                running: self.clone(),
                request_id,
            }),
            cancellation,
        }
    }

    /// Cancels the FETCH `request_id`; returns whether it was running.
    pub(crate) fn cancel(&self, request_id: u64) -> bool {
        self.entries
            .lock()
            .expect("running fetches poisoned")
            .remove(&request_id)
            .is_some()
    }

    pub(crate) fn cancel_all(&self) {
        self.entries
            .lock()
            .expect("running fetches poisoned")
            .clear();
    }
}

/// Keeps a FETCH's entry in [`RunningFetches`] alive for as long as any stage
/// of it runs.
#[derive(Clone)]
pub(crate) struct RunningFetch {
    _guard: Arc<RunningFetchGuard>,
    cancellation: CancellationToken,
}

impl RunningFetch {
    pub(crate) fn cancellation(&self) -> CancellationToken {
        self.cancellation.clone()
    }
}

struct RunningFetchGuard {
    running: Arc<RunningFetches>,
    request_id: u64,
}

impl Drop for RunningFetchGuard {
    fn drop(&mut self) {
        self.running
            .entries
            .lock()
            .expect("running fetches poisoned")
            .remove(&self.request_id);
    }
}
