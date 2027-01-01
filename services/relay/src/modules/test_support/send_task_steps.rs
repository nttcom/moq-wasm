use std::sync::{
    Mutex,
    atomic::{AtomicBool, Ordering},
};

use tokio::sync::oneshot;

/// Where the model-based test of
/// `docs/architecture/relay/models/egress_send_task.qnt` stops a send task, so
/// that it reads the cache, or what releases it, only when the model does.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum SendTaskStep {
    #[default]
    Read,
    Held,
    LeftOut,
}

/// Lets every step pass until `hold`.
#[derive(Default)]
pub(crate) struct SendTaskSteps {
    held: AtomicBool,
    reached: Mutex<(SendTaskStep, Option<oneshot::Sender<()>>)>,
}

impl SendTaskSteps {
    pub(crate) fn hold(&self) {
        self.held.store(true, Ordering::Relaxed);
    }

    /// After `hold`, waits for `release`.
    pub(crate) async fn before(&self, step: SendTaskStep) {
        if !self.held.load(Ordering::Relaxed) {
            return;
        }
        let (release_sender, released_receiver) = oneshot::channel();
        *self.reached.lock().unwrap() = (step, Some(release_sender));
        let _ = released_receiver.await;
    }

    /// The last step the task came to, whether or not it was released since.
    pub(crate) fn last(&self) -> SendTaskStep {
        self.reached.lock().unwrap().0
    }

    pub(crate) fn release(&self) {
        if let Some(release_sender) = self.reached.lock().unwrap().1.take() {
            let _ = release_sender.send(());
        }
    }
}
