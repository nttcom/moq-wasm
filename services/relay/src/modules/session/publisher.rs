use moqt::publish::PublishDoneCode;
use std::{future::Future, pin::Pin};

use async_trait::async_trait;
use moqt::{RequestFailure, TrackProperties, object::ContentExists};

use crate::modules::session::{
    data_sender::{
        datagram_sender::DatagramSender, fetch_sender::FetchSender,
        stream_sender_factory::StreamSenderFactory,
    },
    subscription::DownstreamSubscription,
};

pub(crate) type PublishNamespaceResponse = Pin<Box<dyn Future<Output = anyhow::Result<()>> + Send>>;

#[async_trait]
pub(crate) trait Publisher: 'static + Send + Sync {
    async fn send_publish_namespace(
        &self,
        namespaces: moqt::TrackNamespace,
    ) -> anyhow::Result<PublishNamespaceResponse>;
    /// `send_publish_namespace` restricted to the peer's namespace
    /// subscriptions: returns `None`, sending nothing, when none covers the
    /// namespace (draft-18 §10.18).
    async fn send_subscribed_namespace(
        &self,
        namespace: moqt::TrackNamespace,
    ) -> anyhow::Result<Option<PublishNamespaceResponse>>;
    async fn send_publish_namespace_done(
        &self,
        namespace: moqt::TrackNamespace,
    ) -> anyhow::Result<()>;
    async fn send_publish(
        &self,
        track_namespace: moqt::TrackNamespace,
        track_name: moqt::TrackName,
        content_exists: ContentExists,
        track_properties: TrackProperties,
        forward: bool,
    ) -> Result<DownstreamSubscription, RequestFailure>;
    async fn send_publish_done(
        &self,
        subscription: &DownstreamSubscription,
        status_code: PublishDoneCode,
        stream_count: u64,
        error_reason: String,
    ) -> anyhow::Result<()>;
    /// Whether one track may reach this session on subgroup streams and in
    /// datagrams alike; when not, egress keeps each subscription to one
    /// forwarding preference.
    fn mixes_forwarding_preferences(&self) -> bool;
    fn new_stream_factory(
        &self,
        downstream_subscription: &DownstreamSubscription,
    ) -> Box<dyn StreamSenderFactory>;
    fn new_datagram(
        &self,
        downstream_subscription: &DownstreamSubscription,
    ) -> Box<dyn DatagramSender>;
    async fn new_fetch_sender(&self, request_id: u64) -> anyhow::Result<Box<dyn FetchSender>>;
}

#[async_trait]
impl Publisher for moqt::Publisher {
    async fn send_publish_namespace(
        &self,
        namespaces: moqt::TrackNamespace,
    ) -> anyhow::Result<PublishNamespaceResponse> {
        let pending = self.begin_publish_namespace(namespaces).await?;
        Ok(Box::pin(async move { Ok(pending.accepted().await?) }))
    }

    async fn send_subscribed_namespace(
        &self,
        namespace: moqt::TrackNamespace,
    ) -> anyhow::Result<Option<PublishNamespaceResponse>> {
        match self.begin_publish_subscribed_namespace(namespace).await {
            Ok(pending) => Ok(Some(Box::pin(async move { Ok(pending.accepted().await?) }))),
            Err(moqt::RequestFailure::NoNamespaceSubscription) => Ok(None),
            Err(error) => Err(error.into()),
        }
    }

    async fn send_publish_namespace_done(
        &self,
        namespace: moqt::TrackNamespace,
    ) -> anyhow::Result<()> {
        self.publish_namespace_done(namespace).await
    }

    async fn send_publish(
        &self,
        track_namespace: moqt::TrackNamespace,
        track_name: moqt::TrackName,
        content_exists: ContentExists,
        track_properties: TrackProperties,
        forward: bool,
    ) -> Result<DownstreamSubscription, RequestFailure> {
        let option = moqt::publish::PublishOption {
            content_exists,
            track_properties,
            forward,
        };
        let subscription = self.publish(track_namespace, track_name, option).await?;
        Ok(DownstreamSubscription::from(subscription))
    }

    async fn send_publish_done(
        &self,
        subscription: &DownstreamSubscription,
        status_code: PublishDoneCode,
        stream_count: u64,
        error_reason: String,
    ) -> anyhow::Result<()> {
        self.publish_done(
            subscription.as_moqt(),
            status_code,
            stream_count,
            error_reason,
        )
        .await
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

    async fn new_fetch_sender(&self, request_id: u64) -> anyhow::Result<Box<dyn FetchSender>> {
        let sender = self.create_fetch_stream(request_id).await?;
        Ok(Box::new(sender))
    }
}
