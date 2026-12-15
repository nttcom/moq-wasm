use std::time::Duration;

use moqt::{
    object::{ContentExists, GroupOrder},
    subscribe::FilterType,
};

#[derive(Clone, Debug)]
pub(crate) struct UpstreamSubscription {
    inner: moqt::Subscription,
}

#[derive(Clone, Debug)]
pub(crate) struct DownstreamSubscription {
    inner: moqt::Subscription,
}

impl UpstreamSubscription {
    pub(crate) fn as_moqt(&self) -> &moqt::Subscription {
        &self.inner
    }

    pub(crate) fn request_id(&self) -> u64 {
        self.inner.request_id()
    }

    pub(crate) fn track_alias(&self) -> u64 {
        self.inner.track_alias()
    }

    pub(crate) fn track_namespace(&self) -> &moqt::TrackNamespace {
        self.inner.track_namespace()
    }

    pub(crate) fn track_name(&self) -> &moqt::TrackName {
        self.inner.track_name()
    }

    pub(crate) fn expires(&self) -> Option<u64> {
        self.inner.expires()
    }

    pub(crate) fn content_exists(&self) -> ContentExists {
        self.inner.content_exists()
    }

    pub(crate) fn max_cache_duration(&self) -> Option<Duration> {
        self.inner
            .track_properties()
            .max_cache_duration()
            .map(Duration::from_millis)
    }

    pub(crate) fn publish_accept_options(&self) -> Option<(u8, FilterType)> {
        match &self.inner {
            moqt::Subscription::PublisherInitiated(subscription) => {
                Some((subscription.subscriber_priority, subscription.filter_type))
            }
            moqt::Subscription::SubscriberInitiated(_) => None,
        }
    }
}

impl From<moqt::Subscription> for UpstreamSubscription {
    fn from(inner: moqt::Subscription) -> Self {
        Self { inner }
    }
}

impl From<moqt::PublisherInitiatedSubscription> for UpstreamSubscription {
    fn from(subscription: moqt::PublisherInitiatedSubscription) -> Self {
        Self {
            inner: moqt::Subscription::PublisherInitiated(subscription),
        }
    }
}

impl DownstreamSubscription {
    pub(crate) fn as_moqt(&self) -> &moqt::Subscription {
        &self.inner
    }

    pub(crate) fn request_id(&self) -> u64 {
        self.inner.request_id()
    }

    pub(crate) fn track_alias(&self) -> u64 {
        self.inner.track_alias()
    }

    pub(crate) fn filter_type(&self) -> FilterType {
        self.inner.filter_type()
    }

    pub(crate) fn group_order(&self) -> GroupOrder {
        self.inner.group_order()
    }

    pub(crate) fn subscriber_priority(&self) -> u8 {
        self.inner.subscriber_priority()
    }

    /// The DELIVERY TIMEOUT of the PUBLISH_OK in milliseconds.
    pub(crate) fn publish_ok_delivery_timeout(&self) -> Option<u64> {
        match &self.inner {
            moqt::Subscription::PublisherInitiated(subscription) => subscription.delivery_timeout,
            moqt::Subscription::SubscriberInitiated(_) => None,
        }
    }

    pub(crate) fn publish_ok_new_group_request(&self) -> Option<u64> {
        match &self.inner {
            moqt::Subscription::PublisherInitiated(subscription) => subscription.new_group_request,
            moqt::Subscription::SubscriberInitiated(_) => None,
        }
    }

    pub(crate) fn publish_ok_forward(&self) -> Option<bool> {
        match &self.inner {
            moqt::Subscription::PublisherInitiated(subscription) => Some(subscription.forward),
            moqt::Subscription::SubscriberInitiated(_) => None,
        }
    }
}

impl From<moqt::Subscription> for DownstreamSubscription {
    fn from(inner: moqt::Subscription) -> Self {
        Self { inner }
    }
}
