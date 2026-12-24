use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use tokio::sync::watch;

/// Cancellation signal for one downstream FETCH. Dropping the sender in
/// [`RunningFetches`] cancels every stage of the FETCH.
#[derive(Clone)]
pub(crate) struct FetchCancellation {
    receiver: watch::Receiver<()>,
}

impl FetchCancellation {
    pub(crate) fn is_cancelled(&self) -> bool {
        self.receiver.has_changed().is_err()
    }

    pub(crate) async fn cancelled(&mut self) {
        let _ = self.receiver.changed().await;
    }
}

/// The FETCHes a session worker is running, keyed by downstream Request ID.
#[derive(Default)]
pub(crate) struct RunningFetches {
    entries: Mutex<HashMap<u64, watch::Sender<()>>>,
}

impl RunningFetches {
    /// Registers a FETCH; the entry is removed when the last clone of the
    /// returned guard is dropped or when the FETCH is cancelled.
    pub(crate) fn register(self: &Arc<Self>, request_id: u64) -> RunningFetch {
        let (sender, receiver) = watch::channel(());
        self.entries
            .lock()
            .expect("running fetches poisoned")
            .insert(request_id, sender);
        RunningFetch {
            _guard: Arc::new(RunningFetchGuard {
                running: self.clone(),
                request_id,
            }),
            cancellation: FetchCancellation { receiver },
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
    cancellation: FetchCancellation,
}

impl RunningFetch {
    pub(crate) fn cancellation(&self) -> FetchCancellation {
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
