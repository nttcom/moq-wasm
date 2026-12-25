use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use tokio_util::sync::{CancellationToken, DropGuard};

/// The FETCHes a session worker is running, keyed by downstream Request ID.
#[derive(Default)]
pub(crate) struct RunningFetches {
    entries: Mutex<HashMap<u64, Entry>>,
}

struct Entry {
    /// The Request ID of the subscription a fill was asked on.
    fill_of: Option<u64>,
    /// Removing the entry cancels the token.
    _cancel: DropGuard,
}

impl RunningFetches {
    #[cfg(test)]
    pub(crate) fn register(self: &Arc<Self>, request_id: u64) -> RunningFetch {
        self.register_fill(request_id, None)
    }

    /// Registers a FETCH, or a fill of the subscription `fill_of`; the entry
    /// is removed when the last clone of the returned guard is dropped or when
    /// the FETCH is cancelled.
    pub(crate) fn register_fill(
        self: &Arc<Self>,
        request_id: u64,
        fill_of: Option<u64>,
    ) -> RunningFetch {
        let cancellation = CancellationToken::new();
        self.entries
            .lock()
            .expect("running fetches poisoned")
            .insert(
                request_id,
                Entry {
                    fill_of,
                    _cancel: cancellation.clone().drop_guard(),
                },
            );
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

    /// Cancels every fill asked on the subscription `request_id`.
    pub(crate) fn cancel_fills_of(&self, request_id: u64) {
        self.entries
            .lock()
            .expect("running fetches poisoned")
            .retain(|_, entry| entry.fill_of != Some(request_id));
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
