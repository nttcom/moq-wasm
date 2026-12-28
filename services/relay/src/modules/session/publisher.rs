use futures::future::BoxFuture;
use moqt::publish::PublishDoneCode;
use moqt::{RequestFailure, TrackProperties, object::ContentExists};

use crate::modules::session::{
    data_sender::{
        datagram_sender::DatagramSender, fetch_sender::FetchSender,
        stream_sender_factory::StreamSenderFactory,
    },
    subscription::DownstreamSubscription,
};

pub(crate) type PublishNamespaceResponse = BoxFuture<'static, Result<(), RequestFailure>>;

pub(crate) trait Publisher: 'static + Send + Sync {
    fn send_publish_namespace(
        &self,
        namespaces: moqt::TrackNamespace,
    ) -> BoxFuture<'_, anyhow::Result<PublishNamespaceResponse>>;
    /// `send_publish_namespace` restricted to the peer's namespace
    /// subscriptions: returns `None`, sending nothing, when none covers the
    /// namespace (draft-18 §10.18).
    fn send_subscribed_namespace(
        &self,
        namespace: moqt::TrackNamespace,
    ) -> BoxFuture<'_, anyhow::Result<Option<PublishNamespaceResponse>>>;
    fn send_publish_namespace_done(
        &self,
        namespace: moqt::TrackNamespace,
    ) -> BoxFuture<'_, anyhow::Result<()>>;
    fn send_publish(
        &self,
        track_namespace: moqt::TrackNamespace,
        track_name: moqt::TrackName,
        content_exists: ContentExists,
        track_properties: TrackProperties,
        forward: bool,
    ) -> BoxFuture<'_, Result<DownstreamSubscription, RequestFailure>>;
    fn send_publish_done<'a>(
        &'a self,
        subscription: &'a DownstreamSubscription,
        status_code: PublishDoneCode,
        stream_count: u64,
        error_reason: String,
    ) -> BoxFuture<'a, anyhow::Result<()>>;
    fn mixes_forwarding_preferences(&self) -> bool;
    fn new_stream_factory(
        &self,
        downstream_subscription: &DownstreamSubscription,
    ) -> Box<dyn StreamSenderFactory>;
    fn new_datagram(
        &self,
        downstream_subscription: &DownstreamSubscription,
    ) -> Box<dyn DatagramSender>;
    fn new_fetch_sender(
        &self,
        request_id: u64,
    ) -> BoxFuture<'_, anyhow::Result<Box<dyn FetchSender>>>;
}

impl Publisher for moqt::Publisher {
    fn send_publish_namespace(
        &self,
        namespaces: moqt::TrackNamespace,
    ) -> BoxFuture<'_, anyhow::Result<PublishNamespaceResponse>> {
        Box::pin(async move {
            let pending = self.begin_publish_namespace(namespaces).await?;
            Ok(Box::pin(pending.accepted()) as PublishNamespaceResponse)
        })
    }

    fn send_subscribed_namespace(
        &self,
        namespace: moqt::TrackNamespace,
    ) -> BoxFuture<'_, anyhow::Result<Option<PublishNamespaceResponse>>> {
        Box::pin(async move {
            match self.begin_publish_subscribed_namespace(namespace).await {
                Ok(pending) => Ok(Some(
                    Box::pin(pending.accepted()) as PublishNamespaceResponse
                )),
                Err(moqt::RequestFailure::NoNamespaceSubscription) => Ok(None),
                Err(error) => Err(error.into()),
            }
        })
    }

    fn send_publish_namespace_done(
        &self,
        namespace: moqt::TrackNamespace,
    ) -> BoxFuture<'_, anyhow::Result<()>> {
        Box::pin(async move { self.publish_namespace_done(namespace).await })
    }

    fn send_publish(
        &self,
        track_namespace: moqt::TrackNamespace,
        track_name: moqt::TrackName,
        content_exists: ContentExists,
        track_properties: TrackProperties,
        forward: bool,
    ) -> BoxFuture<'_, Result<DownstreamSubscription, RequestFailure>> {
        Box::pin(async move {
            let option = moqt::publish::PublishOption {
                content_exists,
                track_properties,
                forward,
            };
            let subscription = self.publish(track_namespace, track_name, option).await?;
            Ok(DownstreamSubscription::from(subscription))
        })
    }

    fn send_publish_done<'a>(
        &'a self,
        subscription: &'a DownstreamSubscription,
        status_code: PublishDoneCode,
        stream_count: u64,
        error_reason: String,
    ) -> BoxFuture<'a, anyhow::Result<()>> {
        Box::pin(async move {
            self.publish_done(
                subscription.as_moqt(),
                status_code,
                stream_count,
                error_reason,
            )
            .await
        })
    }

    fn mixes_forwarding_preferences(&self) -> bool {
        moqt::Publisher::mixes_forwarding_preferences(self)
    }

    fn new_stream_factory(
        &self,
        downstream_subscription: &DownstreamSubscription,
    ) -> Box<dyn StreamSenderFactory> {
        Box::new(self.create_stream(downstream_subscription.as_moqt()))
    }

    fn new_datagram(
        &self,
        downstream_subscription: &DownstreamSubscription,
    ) -> Box<dyn DatagramSender> {
        Box::new(self.create_datagram(downstream_subscription.as_moqt()))
    }

    fn new_fetch_sender(
        &self,
        request_id: u64,
    ) -> BoxFuture<'_, anyhow::Result<Box<dyn FetchSender>>> {
        Box::pin(async move {
            let sender = self.create_fetch_stream(request_id).await?;
            Ok(Box::new(sender) as Box<dyn FetchSender>)
        })
    }
}
