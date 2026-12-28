use futures::future::BoxFuture;
use moqt::RequestFailure;

use crate::modules::session::{
    data_receiver::{fetch_receiver::UpstreamFetchReceiver, receiver::DataReceiver},
    subscription::UpstreamSubscription,
};

/// Resolves once the publisher answered an update, to the Largest Object it
/// told there.
pub(crate) type UpdateAnswered = BoxFuture<'static, anyhow::Result<Option<moqt::object::Location>>>;

pub(crate) trait Subscriber: 'static + Send + Sync {
    fn send_subscribe(
        &mut self,
        track_namespace: moqt::TrackNamespace,
        track_name: moqt::TrackName,
        option: moqt::subscribe::SubscribeOption,
    ) -> BoxFuture<'_, Result<UpstreamSubscription, RequestFailure>>;
    fn send_unsubscribe<'a>(
        &'a self,
        subscription: &'a UpstreamSubscription,
    ) -> BoxFuture<'a, anyhow::Result<()>>;
    /// Sends NEW_GROUP_REQUEST (draft-18 §10.2.13) in a REQUEST_UPDATE of
    /// `subscription`. Returns false when the publisher's session cannot
    /// carry it.
    fn send_new_group_request<'a>(
        &'a self,
        subscription: &'a UpstreamSubscription,
        new_group_request: u64,
    ) -> BoxFuture<'a, anyhow::Result<bool>>;
    /// Sets the Forward State of `subscription`, with a SUBSCRIBE_UPDATE
    /// (draft-14 §9.10) or REQUEST_UPDATE (draft-18 §10.9.1); returns once
    /// it is written, without waiting for the publisher's REQUEST_OK, which
    /// the returned future waits for.
    fn send_forward_update<'a>(
        &'a self,
        subscription: &'a UpstreamSubscription,
        forward: bool,
    ) -> BoxFuture<'a, anyhow::Result<UpdateAnswered>>;
    fn send_subscribe_namespace(
        &self,
        namespace: moqt::TrackNamespace,
    ) -> BoxFuture<'_, anyhow::Result<()>>;
    fn send_unsubscribe_namespace(
        &self,
        namespace: moqt::TrackNamespace,
    ) -> BoxFuture<'_, anyhow::Result<Vec<u64>>>;
    fn create_data_receiver<'a>(
        &'a mut self,
        subscription: &'a UpstreamSubscription,
    ) -> BoxFuture<'a, anyhow::Result<Box<dyn DataReceiver>>>;
    fn send_fetch(
        &mut self,
        track_namespace: moqt::TrackNamespace,
        track_name: moqt::TrackName,
        start_location: moqt::object::Location,
        end_location: moqt::object::Location,
        option: moqt::fetch::FetchOption,
    ) -> BoxFuture<'_, Result<moqt::fetch::FetchHandle, RequestFailure>>;
    fn create_fetch_receiver<'a>(
        &'a mut self,
        handle: &'a moqt::fetch::FetchHandle,
    ) -> BoxFuture<'a, anyhow::Result<Box<dyn UpstreamFetchReceiver>>>;
    fn send_fetch_cancel<'a>(
        &'a self,
        fetch: &'a moqt::fetch::FetchHandle,
    ) -> BoxFuture<'a, anyhow::Result<()>>;
}

impl Subscriber for moqt::Subscriber {
    #[tracing::instrument(
        level = "debug",
        name = "relay.subscriber.send_subscribe",
        skip_all,
        fields(track_namespace = %track_namespace, track_name = %track_name, subscriber_priority = option.subscriber_priority, forward = option.forward)
    )]
    fn send_subscribe(
        &mut self,
        track_namespace: moqt::TrackNamespace,
        track_name: moqt::TrackName,
        option: moqt::subscribe::SubscribeOption,
    ) -> BoxFuture<'_, Result<UpstreamSubscription, RequestFailure>> {
        Box::pin(async move {
            let moqt_sub = self.subscribe(track_namespace, track_name, option).await?;
            Ok(UpstreamSubscription::from(moqt_sub))
        })
    }

    #[tracing::instrument(
        level = "debug",
        name = "relay.subscriber.send_unsubscribe",
        skip_all,
        fields(request_id = %subscription.request_id())
    )]
    fn send_unsubscribe<'a>(
        &'a self,
        subscription: &'a UpstreamSubscription,
    ) -> BoxFuture<'a, anyhow::Result<()>> {
        Box::pin(async move { self.unsubscribe(subscription.as_moqt()).await })
    }

    fn send_new_group_request<'a>(
        &'a self,
        subscription: &'a UpstreamSubscription,
        new_group_request: u64,
    ) -> BoxFuture<'a, anyhow::Result<bool>> {
        Box::pin(async move {
            self.request_new_group(subscription.as_moqt(), new_group_request.checked_sub(1))
                .await
        })
    }

    fn send_forward_update<'a>(
        &'a self,
        subscription: &'a UpstreamSubscription,
        forward: bool,
    ) -> BoxFuture<'a, anyhow::Result<UpdateAnswered>> {
        Box::pin(async move {
            let answered =
                moqt::Subscriber::send_forward_update(self, subscription.as_moqt(), forward)
                    .await?;
            Ok(Box::pin(answered) as UpdateAnswered)
        })
    }

    #[tracing::instrument(
        level = "debug",
        name = "relay.subscriber.send_subscribe_namespace",
        skip_all,
        fields(track_namespace_prefix = %namespace)
    )]
    fn send_subscribe_namespace(
        &self,
        namespace: moqt::TrackNamespace,
    ) -> BoxFuture<'_, anyhow::Result<()>> {
        Box::pin(async move {
            Ok(self
                .subscribe_namespace(namespace, moqt::namespace::NamespaceInterest::Namespaces)
                .await?)
        })
    }

    #[tracing::instrument(
        level = "debug",
        name = "relay.subscriber.send_unsubscribe_namespace",
        skip_all,
        fields(track_namespace_prefix = %namespace)
    )]
    fn send_unsubscribe_namespace(
        &self,
        namespace: moqt::TrackNamespace,
    ) -> BoxFuture<'_, anyhow::Result<Vec<u64>>> {
        Box::pin(async move { self.unsubscribe_namespace(namespace).await })
    }

    #[tracing::instrument(
        level = "debug",
        name = "relay.subscriber.create_data_receiver",
        skip_all,
        fields(track_alias = subscription.track_alias())
    )]
    fn create_data_receiver<'a>(
        &'a mut self,
        subscription: &'a UpstreamSubscription,
    ) -> BoxFuture<'a, anyhow::Result<Box<dyn DataReceiver>>> {
        Box::pin(async move {
            let receiver = self.accept_data_receiver(subscription.as_moqt()).await?;
            Ok(Box::new(receiver) as Box<dyn DataReceiver>)
        })
    }

    #[tracing::instrument(
        level = "debug",
        name = "relay.subscriber.send_fetch",
        skip_all,
        fields(track_namespace = %track_namespace, track_name = %track_name)
    )]
    fn send_fetch(
        &mut self,
        track_namespace: moqt::TrackNamespace,
        track_name: moqt::TrackName,
        start_location: moqt::object::Location,
        end_location: moqt::object::Location,
        option: moqt::fetch::FetchOption,
    ) -> BoxFuture<'_, Result<moqt::fetch::FetchHandle, RequestFailure>> {
        Box::pin(async move {
            self.fetch(
                track_namespace,
                track_name,
                start_location,
                end_location,
                option,
            )
            .await
        })
    }

    #[tracing::instrument(
        level = "debug",
        name = "relay.subscriber.create_fetch_receiver",
        skip_all,
        fields(request_id = handle.request_id)
    )]
    fn create_fetch_receiver<'a>(
        &'a mut self,
        handle: &'a moqt::fetch::FetchHandle,
    ) -> BoxFuture<'a, anyhow::Result<Box<dyn UpstreamFetchReceiver>>> {
        Box::pin(async move {
            let receiver = self.accept_fetch_receiver(handle).await?;
            Ok(Box::new(receiver) as Box<dyn UpstreamFetchReceiver>)
        })
    }

    #[tracing::instrument(
        level = "debug",
        name = "relay.subscriber.send_fetch_cancel",
        skip_all,
        fields(request_id = %fetch.request_id)
    )]
    fn send_fetch_cancel<'a>(
        &'a self,
        fetch: &'a moqt::fetch::FetchHandle,
    ) -> BoxFuture<'a, anyhow::Result<()>> {
        Box::pin(async move { self.fetch_cancel(fetch).await })
    }
}
