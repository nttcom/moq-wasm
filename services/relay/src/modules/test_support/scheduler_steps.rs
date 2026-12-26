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
    UpstreamEnded,
}

/// Which sources may wake the scheduler next.
#[derive(Clone, Copy, Debug)]
pub(crate) struct MayWake {
    pub(crate) opened: bool,
    pub(crate) updated: bool,
    pub(crate) upstream_ended: bool,
}

impl MayWake {
    pub(crate) const ANY: Self = Self {
        opened: true,
        updated: true,
        upstream_ended: true,
    };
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

    /// After `hold`, waits for `release` and allows only the source it names;
    /// otherwise any.
    pub(crate) async fn before_wake(&self) -> MayWake {
        if !self.held.load(Ordering::Relaxed) {
            return MayWake::ANY;
        }
        let (release_sender, released_receiver) = oneshot::channel();
        *self.waiting.lock().unwrap() = Some(release_sender);
        let Ok(wake) = released_receiver.await else {
            return MayWake::ANY;
        };
        MayWake {
            opened: wake == SchedulerWake::Opened,
            updated: wake == SchedulerWake::Updated,
            upstream_ended: wake == SchedulerWake::UpstreamEnded,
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
