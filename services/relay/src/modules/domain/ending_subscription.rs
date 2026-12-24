use std::sync::{Arc, OnceLock};

/// Removes the join state an ended subscription keeps for Joining FETCH.
pub(crate) struct EndingSubscriptionGuard {
    cleanup: Option<Box<dyn FnOnce() + Send + Sync>>,
}

impl EndingSubscriptionGuard {
    pub(crate) fn new(cleanup: impl FnOnce() + Send + Sync + 'static) -> Self {
        Self {
            cleanup: Some(Box::new(cleanup)),
        }
    }
}

impl Drop for EndingSubscriptionGuard {
    fn drop(&mut self) {
        if let Some(cleanup) = self.cleanup.take() {
            cleanup();
        }
    }
}

/// Carries the guard from the directory to the egress runner, which drops it
/// after sending PUBLISH_DONE.
#[derive(Clone, Default)]
pub(crate) struct EndingSubscriptionSlot {
    guard: Arc<OnceLock<EndingSubscriptionGuard>>,
}

impl EndingSubscriptionSlot {
    pub(crate) fn set(&self, guard: EndingSubscriptionGuard) {
        let _ = self.guard.set(guard);
    }
}
