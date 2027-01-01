use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use dashmap::{DashMap, Entry};
use tokio::sync::watch;

use crate::modules::{
    directory::track::DownstreamSubscription,
    domain::{delivery_control::DeliveryControl, request_key::DownstreamRequestKey},
};

/// A subscription a Joining FETCH may join: live, or ended and kept until its
/// PUBLISH_DONE is sent.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct JoinableSubscription {
    pub(crate) subscription: DownstreamSubscription,
    pub(crate) forward: bool,
    pub(crate) ended: bool,
}

/// An ended subscription until its PUBLISH_DONE is sent.
pub(crate) struct EndingSubscription {
    joinable: Mutex<JoinableSubscription>,
    /// Set when an update was taken and not yet applied as the subscription
    /// ended: its egress waits for the update to send what it holds.
    pub(crate) resuming_delivery: Option<watch::Sender<DeliveryControl>>,
}

impl EndingSubscription {
    pub(crate) fn new(
        joinable: JoinableSubscription,
        resuming_delivery: Option<watch::Sender<DeliveryControl>>,
    ) -> Self {
        Self {
            joinable: Mutex::new(joinable),
            resuming_delivery,
        }
    }

    pub(crate) fn joinable(&self) -> MutexGuard<'_, JoinableSubscription> {
        self.joinable.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// Removes the join state an ended subscription keeps for Joining FETCH. The
/// egress runner drops it after sending PUBLISH_DONE.
pub(crate) struct EndingSubscriptionGuard {
    map: Arc<DashMap<DownstreamRequestKey, Arc<EndingSubscription>>>,
    key: DownstreamRequestKey,
    ending: Arc<EndingSubscription>,
}

impl EndingSubscriptionGuard {
    pub(crate) fn new(
        map: Arc<DashMap<DownstreamRequestKey, Arc<EndingSubscription>>>,
        key: DownstreamRequestKey,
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
