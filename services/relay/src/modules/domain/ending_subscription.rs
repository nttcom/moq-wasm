use std::sync::Arc;

use dashmap::{DashMap, Entry};

use crate::modules::{directory::track::DownstreamSubscription, domain::session_id::SessionId};

/// A subscription a Joining FETCH may join: live, or ended and kept until its
/// PUBLISH_DONE is sent.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct JoinableSubscription {
    pub(crate) subscription: DownstreamSubscription,
    pub(crate) forward: bool,
    pub(crate) ended: bool,
}

/// Removes the join state an ended subscription keeps for Joining FETCH. The
/// egress runner drops it after sending PUBLISH_DONE.
pub(crate) struct EndingSubscriptionGuard {
    map: Arc<DashMap<(SessionId, u64), Arc<JoinableSubscription>>>,
    key: (SessionId, u64),
    ending: Arc<JoinableSubscription>,
}

impl EndingSubscriptionGuard {
    pub(crate) fn new(
        map: Arc<DashMap<(SessionId, u64), Arc<JoinableSubscription>>>,
        key: (SessionId, u64),
        ending: Arc<JoinableSubscription>,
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
