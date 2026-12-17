use std::sync::{
    Mutex,
    atomic::{AtomicBool, Ordering},
};

use tokio::sync::oneshot;

/// The source the model-based test of
/// `docs/architecture/relay/models/egress_scheduler.qnt` lets wake the egress
/// scheduler. Without the stop, `select!` picks one of the ready sources at
/// random.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SchedulerWake {
    /// A subgroup run opened, or the subgroup-opened receiver lagged.
    Opened,
    Updated,
}

/// Lets every wake pass until `hold`.
#[derive(Default)]
pub(crate) struct SchedulerSteps {
    held: AtomicBool,
    waiting: Mutex<Option<oneshot::Sender<SchedulerWake>>>,
}

impl SchedulerSteps {
    pub(crate) fn hold(&self) {
        self.held.store(true, Ordering::Relaxed);
    }

    /// Whether an opened subgroup run and a delivery control update, in that
    /// order, may wake the scheduler next. After `hold`, waits for `release`
    /// and allows only the source it names; otherwise both.
    pub(crate) async fn before_wake(&self) -> (bool, bool) {
        if !self.held.load(Ordering::Relaxed) {
            return (true, true);
        }
        let (release_sender, released_receiver) = oneshot::channel();
        *self.waiting.lock().unwrap() = Some(release_sender);
        match released_receiver.await {
            Ok(SchedulerWake::Opened) => (true, false),
            Ok(SchedulerWake::Updated) => (false, true),
            Err(_) => (true, true),
        }
    }

    pub(crate) fn is_waiting(&self) -> bool {
        self.waiting.lock().unwrap().is_some()
    }

    pub(crate) fn release(&self, wake: SchedulerWake) {
        let release_sender = self
            .waiting
            .lock()
            .unwrap()
            .take()
            .expect("the scheduler waits to wake");
        let _ = release_sender.send(wake);
    }
}
