use std::{ops::Deref, time::Duration};

#[derive(Clone, Debug)]
pub(crate) struct UpstreamSubscription {
    inner: moqt::Subscription,
}

#[derive(Clone, Debug)]
pub(crate) struct DownstreamSubscription {
    inner: moqt::Subscription,
}

impl Deref for UpstreamSubscription {
    type Target = moqt::Subscription;

    fn deref(&self) -> &moqt::Subscription {
        &self.inner
    }
}

impl UpstreamSubscription {
    pub(crate) fn max_cache_duration(&self) -> Option<Duration> {
        self.inner
            .track_properties()
            .max_cache_duration()
            .map(Duration::from_millis)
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

impl Deref for DownstreamSubscription {
    type Target = moqt::Subscription;

    fn deref(&self) -> &moqt::Subscription {
        &self.inner
    }
}

impl From<moqt::Subscription> for DownstreamSubscription {
    fn from(inner: moqt::Subscription) -> Self {
        Self { inner }
    }
}
