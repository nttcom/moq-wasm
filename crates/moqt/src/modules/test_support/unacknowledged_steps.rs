use std::{
    fmt,
    sync::{Arc, Mutex},
};

use tokio::sync::oneshot;

use crate::modules::moqt::data_plane::stream::unacknowledged_streams::SharedSendStream;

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
    held: Mutex<Option<Vec<oneshot::Sender<()>>>>,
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
        *self.inner.held.lock().unwrap() = Some(Vec::new());
    }

    pub(crate) async fn before(&self) {
        let released = {
            let mut held = self.inner.held.lock().unwrap();
            let Some(held) = held.as_mut() else {
                return;
            };
            let (sender, receiver) = oneshot::channel();
            held.push(sender);
            receiver
        };
        let _ = released.await;
    }

    /// Whether a task waits after `wait_stopped` for the test to release it.
    pub(crate) fn held_at_wait(&self) -> bool {
        let held = self.inner.held.lock().unwrap();
        held.iter().flatten().any(|sender| !sender.is_closed())
    }

    pub(crate) fn release(&self) {
        let mut held = self.inner.held.lock().unwrap();
        let held = held.as_mut().expect("the test holds the steps");
        assert!(!held.is_empty(), "no task waits at the awaited stream");
        let sender = held.remove(0);
        let _ = sender.send(());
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
