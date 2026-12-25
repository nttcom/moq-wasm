use std::{future::Future, pin::Pin};

use async_trait::async_trait;
use moqt::RequestFailure;

use crate::modules::session::{
    data_receiver::{fetch_receiver::UpstreamFetchReceiver, receiver::DataReceiver},
    subscription::UpstreamSubscription,
};

/// Resolves once the publisher answered an update, to the Largest Object it
/// told there.
pub(crate) type UpdateAnswered =
    Pin<Box<dyn Future<Output = anyhow::Result<Option<moqt::object::Location>>> + Send>>;

#[async_trait]
pub(crate) trait Subscriber: 'static + Send + Sync {
    async fn send_subscribe(
        &mut self,
        track_namespace: moqt::TrackNamespace,
        track_name: moqt::TrackName,
        option: moqt::subscribe::SubscribeOption,
    ) -> Result<UpstreamSubscription, RequestFailure>;
    async fn send_unsubscribe(&self, subscription: &UpstreamSubscription) -> anyhow::Result<()>;
    /// Sends NEW_GROUP_REQUEST (draft-18 §10.2.13) in a REQUEST_UPDATE of
    /// `subscription`. Returns false when the publisher's session cannot
    /// carry it.
    async fn send_new_group_request(
        &self,
        subscription: &UpstreamSubscription,
        new_group_request: u64,
    ) -> anyhow::Result<bool>;
    /// Sets the Forward State of `subscription`, with a SUBSCRIBE_UPDATE
    /// (draft-14 §9.10) or REQUEST_UPDATE (draft-18 §10.9.1); returns once
    /// it is written, without waiting for the publisher's REQUEST_OK, which
    /// the returned future waits for.
    async fn send_forward_update(
        &self,
        subscription: &UpstreamSubscription,
        forward: bool,
    ) -> anyhow::Result<UpdateAnswered>;
    async fn send_subscribe_namespace(&self, namespace: moqt::TrackNamespace)
    -> anyhow::Result<()>;
    async fn send_unsubscribe_namespace(
        &self,
        namespace: moqt::TrackNamespace,
    ) -> anyhow::Result<Vec<u64>>;
    async fn create_data_receiver(
        &mut self,
        subscription: &UpstreamSubscription,
    ) -> anyhow::Result<Box<dyn DataReceiver>>;
    async fn send_fetch(
        &mut self,
        track_namespace: moqt::TrackNamespace,
        track_name: moqt::TrackName,
        start_location: moqt::object::Location,
        end_location: moqt::object::Location,
        option: moqt::fetch::FetchOption,
    ) -> Result<moqt::fetch::FetchHandle, RequestFailure>;
    async fn create_fetch_receiver(
        &mut self,
        handle: &moqt::fetch::FetchHandle,
    ) -> anyhow::Result<Box<dyn UpstreamFetchReceiver>>;
    async fn send_fetch_cancel(&self, fetch: &moqt::fetch::FetchHandle) -> anyhow::Result<()>;
}

#[async_trait]
impl Subscriber for moqt::Subscriber {
    #[tracing::instrument(
        level = "debug",
        name = "relay.subscriber.send_subscribe",
        skip_all,
        fields(track_namespace = %track_namespace, track_name = %track_name, subscriber_priority = option.subscriber_priority, forward = option.forward)
    )]
    async fn send_subscribe(
        &mut self,
        track_namespace: moqt::TrackNamespace,
        track_name: moqt::TrackName,
        option: moqt::subscribe::SubscribeOption,
    ) -> Result<UpstreamSubscription, RequestFailure> {
        let moqt_sub = self.subscribe(track_namespace, track_name, option).await?;
        Ok(UpstreamSubscription::from(moqt_sub))
    }

    #[tracing::instrument(
        level = "debug",
        name = "relay.subscriber.send_unsubscribe",
        skip_all,
        fields(request_id = %subscription.request_id())
    )]
    async fn send_unsubscribe(&self, subscription: &UpstreamSubscription) -> anyhow::Result<()> {
        self.unsubscribe(subscription.as_moqt()).await
    }

    async fn send_new_group_request(
        &self,
        subscription: &UpstreamSubscription,
        new_group_request: u64,
    ) -> anyhow::Result<bool> {
        self.request_new_group(subscription.as_moqt(), new_group_request.checked_sub(1))
            .await
    }

    async fn send_forward_update(
        &self,
        subscription: &UpstreamSubscription,
        forward: bool,
    ) -> anyhow::Result<UpdateAnswered> {
        let answered =
            moqt::Subscriber::send_forward_update(self, subscription.as_moqt(), forward).await?;
        Ok(Box::pin(answered))
    }

    #[tracing::instrument(
        level = "debug",
        name = "relay.subscriber.send_subscribe_namespace",
        skip_all,
        fields(track_namespace_prefix = %namespace)
    )]
    async fn send_subscribe_namespace(
        &self,
        namespace: moqt::TrackNamespace,
    ) -> anyhow::Result<()> {
        Ok(self
            .subscribe_namespace(namespace, moqt::namespace::NamespaceInterest::Namespaces)
            .await?)
    }

    #[tracing::instrument(
        level = "debug",
        name = "relay.subscriber.send_unsubscribe_namespace",
        skip_all,
        fields(track_namespace_prefix = %namespace)
    )]
    async fn send_unsubscribe_namespace(
        &self,
        namespace: moqt::TrackNamespace,
    ) -> anyhow::Result<Vec<u64>> {
        self.unsubscribe_namespace(namespace).await
    }

    #[tracing::instrument(
        level = "debug",
        name = "relay.subscriber.create_data_receiver",
        skip_all,
        fields(track_alias = subscription.track_alias())
    )]
    async fn create_data_receiver(
        &mut self,
        subscription: &UpstreamSubscription,
    ) -> anyhow::Result<Box<dyn DataReceiver>> {
        Ok(Box::new(
            self.accept_data_receiver(subscription.as_moqt()).await?,
        ))
    }

    #[tracing::instrument(
        level = "debug",
        name = "relay.subscriber.send_fetch",
        skip_all,
        fields(track_namespace = %track_namespace, track_name = %track_name)
    )]
    async fn send_fetch(
        &mut self,
        track_namespace: moqt::TrackNamespace,
        track_name: moqt::TrackName,
        start_location: moqt::object::Location,
        end_location: moqt::object::Location,
        option: moqt::fetch::FetchOption,
    ) -> Result<moqt::fetch::FetchHandle, RequestFailure> {
        self.fetch(
            track_namespace,
            track_name,
            start_location,
            end_location,
            option,
        )
        .await
    }

    #[tracing::instrument(
        level = "debug",
        name = "relay.subscriber.create_fetch_receiver",
        skip_all,
        fields(request_id = handle.request_id)
    )]
    async fn create_fetch_receiver(
        &mut self,
        handle: &moqt::fetch::FetchHandle,
    ) -> anyhow::Result<Box<dyn UpstreamFetchReceiver>> {
        let receiver = self.accept_fetch_receiver(handle).await?;
        Ok(Box::new(receiver))
    }

    #[tracing::instrument(
        level = "debug",
        name = "relay.subscriber.send_fetch_cancel",
        skip_all,
        fields(request_id = %fetch.request_id)
    )]
    async fn send_fetch_cancel(&self, fetch: &moqt::fetch::FetchHandle) -> anyhow::Result<()> {
        self.fetch_cancel(fetch).await
    }
}
