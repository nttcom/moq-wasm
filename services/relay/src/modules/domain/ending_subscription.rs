use std::sync::{Arc, OnceLock};

use dashmap::{DashMap, Entry};

use crate::modules::{directory::track::DownstreamSubscription, domain::session_id::SessionId};

/// What a Joining FETCH of an ended downstream subscription still needs until
/// its PUBLISH_DONE is sent.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct EndingSubscription {
    pub(crate) subscription: DownstreamSubscription,
    pub(crate) forward: bool,
}

/// Removes the join state an ended subscription keeps for Joining FETCH.
pub(crate) struct EndingSubscriptionGuard {
    map: Arc<DashMap<(SessionId, u64), Arc<EndingSubscription>>>,
    key: (SessionId, u64),
    ending: Arc<EndingSubscription>,
}

impl EndingSubscriptionGuard {
    pub(crate) fn new(
        map: Arc<DashMap<(SessionId, u64), Arc<EndingSubscription>>>,
        key: (SessionId, u64),
        ending: Arc<EndingSubscription>,
    ) -> Self {
        Self { map, key, ending }
    }
}

impl Drop for EndingSubscriptionGuard {
    fn drop(&mut self) {
        if let Entry::Occupied(occupied) = self.map.entry(self.key)
            && Arc::ptr_eq(occupied.get(), &self.ending)
        {
            occupied.remove();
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
