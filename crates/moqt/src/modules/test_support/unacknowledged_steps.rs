use std::{
    fmt,
    sync::{Arc, Mutex},
};

use crate::modules::moqt::data_plane::stream::unacknowledged_streams::SharedSendStream;

use super::task_steps::TaskSteps;

/// Where the model-based test of
/// `docs/architecture/moqt/models/unacknowledged_streams.qnt` stops
/// `UnacknowledgedStreams::acknowledged`: the code after a stop is the
/// `resolve` action, up to the awaited stream's end. Lets every step pass
/// until `hold`.
#[derive(Clone, Default)]
pub(crate) struct UnacknowledgedSteps {
    inner: Arc<Inner>,
}

#[derive(Default)]
struct Inner {
    steps: TaskSteps<()>,
    awaiting: Mutex<Vec<SharedSendStream>>,
}

impl fmt::Debug for UnacknowledgedSteps {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("UnacknowledgedSteps")
    }
}

pub(crate) struct AwaitingGuard {
    steps: UnacknowledgedSteps,
}

impl Drop for AwaitingGuard {
    fn drop(&mut self) {
        self.steps.set_awaiting(Vec::new());
    }
}

impl UnacknowledgedSteps {
    pub(crate) fn hold(&self) {
        self.inner.steps.hold();
    }

    pub(crate) async fn before(&self) {
        self.inner.steps.before(()).await;
    }

    /// Whether a task has seen the awaited stream end and waits for the test to release it.
    pub(crate) fn held_at_wait(&self) -> bool {
        !self.inner.steps.held_live().is_empty()
    }

    pub(crate) fn release(&self) {
        self.inner.steps.release_oldest();
    }

    pub(crate) fn track_awaiting(&self) -> AwaitingGuard {
        AwaitingGuard {
            steps: self.clone(),
        }
    }

    pub(crate) fn set_awaiting(&self, streams: Vec<SharedSendStream>) {
        *self.inner.awaiting.lock().unwrap() = streams;
    }

    pub(crate) fn awaiting(&self) -> Vec<SharedSendStream> {
        self.inner.awaiting.lock().unwrap().clone()
    }
}
