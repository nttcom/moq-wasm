use std::sync::Arc;

use moqt::{
    RequestFailure, TrackProperties,
    object::{ContentExists, GroupOrder},
    subscribe::{FilterType, SubscribeOption},
};
use tracing::Instrument;

use crate::modules::domain::track_key::{TrackName, TrackNamespace};
use crate::modules::session::session_queues::{LatestJob, SessionQueues};
use crate::modules::{
    domain::{publish_done_reason::PublishDoneReason, session_id::SessionId},
    session::{
        publisher::Publisher,
        session_repository::SessionRepository,
        subscriber::{Subscriber, UpdateAnswered},
        subscription::{DownstreamSubscription, UpstreamSubscription},
    },
};

#[derive(Clone)]
pub(crate) struct ControlMessageForwarder {
    pub(crate) repository: Arc<tokio::sync::Mutex<SessionRepository>>,
    /// What is sent to a session on behalf of another one goes through here,
    /// so no session's worker waits for it.
    pub(crate) queues: SessionQueues,
}

impl ControlMessageForwarder {
    /// Queues what `send` does behind what is already waiting for the session.
    /// Nothing is queued while a job named `latest` waits.
    pub(crate) async fn queue<F>(
        &self,
        session_id: SessionId,
        latest: Option<LatestJob>,
        send: impl FnOnce(Self) -> F,
    ) where
        F: Future<Output = ()> + Send + 'static,
    {
        let job = send(self.clone()).in_current_span();
        self.queues
            .push_latest(&self.repository, session_id, latest, job)
            .await;
    }

    async fn publisher(&self, session_id: SessionId) -> Result<Box<dyn Publisher>, RequestFailure> {
        let publisher = self.repository.lock().await.publisher(session_id);
        publisher.ok_or(RequestFailure::SessionClosed(None))
    }

    async fn subscriber(
        &self,
        session_id: SessionId,
    ) -> Result<Box<dyn Subscriber>, RequestFailure> {
        let subscriber = self.repository.lock().await.subscriber(session_id);
        subscriber.ok_or(RequestFailure::SessionClosed(None))
    }

    /// Sends a PUBLISH with the Forward State `forward` returns, or nothing
    /// when it returns `None`. `forward` runs after the publisher lookup so no
    /// await separates the decision from handing the PUBLISH to moqt.
    #[tracing::instrument(
        level = "info",
        name = "relay.control_message_forwarder.publish",
        skip_all,
        fields(subscriber_session_id = %session_id, track_namespace = %track_namespace, track_name = %track_name)
    )]
    pub(crate) async fn publish(
        &self,
        session_id: SessionId,
        track_namespace: TrackNamespace,
        track_name: TrackName,
        content_exists: ContentExists,
        track_properties: TrackProperties,
        forward: impl FnOnce() -> Option<bool>,
    ) -> Result<Option<DownstreamSubscription>, RequestFailure> {
        let publisher = self.publisher(session_id).await?;
        let Some(forward) = forward() else {
            return Ok(None);
        };
        publisher
            .send_publish(
                track_namespace,
                track_name,
                content_exists,
                track_properties,
                forward,
            )
            .await
            .map(Some)
    }

    #[tracing::instrument(
        level = "info",
        name = "relay.control_message_forwarder.publish_done",
        skip_all,
        fields(subscriber_session_id = %session_id, request_id = %subscription.request_id())
    )]
    pub(crate) async fn publish_done(
        &self,
        session_id: SessionId,
        subscription: &DownstreamSubscription,
        reason: PublishDoneReason,
    ) -> anyhow::Result<()> {
        let publisher = self.publisher(session_id).await?;
        publisher
            .send_publish_done(subscription, reason.status_code, 0, reason.error_reason)
            .await
    }

    #[tracing::instrument(
        level = "info",
        name = "relay.control_message_forwarder.subscribe",
        skip_all,
        fields(publisher_session_id = %session_id, track_namespace = %track_namespace, track_name = %track_name)
    )]
    pub(crate) async fn subscribe(
        &self,
        session_id: SessionId,
        track_namespace: TrackNamespace,
        track_name: TrackName,
        new_group_request: Option<u64>,
    ) -> Result<UpstreamSubscription, RequestFailure> {
        let mut subscriber = self.subscriber(session_id).await?;
        let option = SubscribeOption {
            subscriber_priority: 128,
            group_order: GroupOrder::Ascending,
            forward: true,
            filter_type: FilterType::LargestObject,
            new_group_request,
            delivery_timeout: None,
            // The relay holds the downstream SUBSCRIBE itself (draft-18
            // §10.2.6), so its upstream one asks for no hold.
            rendezvous_timeout: None,
        };
        tracing::debug!("forwarding SUBSCRIBE");
        subscriber
            .send_subscribe(track_namespace, track_name, option)
            .await
    }

    #[tracing::instrument(
        level = "info",
        name = "relay.control_message_forwarder.new_group_request",
        skip_all,
        fields(publisher_session_id = %session_id, request_id = %subscription.request_id())
    )]
    pub(crate) async fn new_group_request(
        &self,
        session_id: SessionId,
        subscription: &UpstreamSubscription,
        new_group_request: u64,
    ) -> anyhow::Result<bool> {
        let subscriber = self.subscriber(session_id).await?;
        tracing::debug!("forwarding NEW_GROUP_REQUEST");
        subscriber
            .send_new_group_request(subscription, new_group_request)
            .await
    }

    pub(crate) async fn update_forward(
        &self,
        session_id: SessionId,
        subscription: &UpstreamSubscription,
        forward: bool,
    ) -> anyhow::Result<UpdateAnswered> {
        let subscriber = self.subscriber(session_id).await?;
        subscriber.send_forward_update(subscription, forward).await
    }

    #[tracing::instrument(
        level = "info",
        name = "relay.control_message_forwarder.fetch",
        skip_all,
        fields(publisher_session_id = %session_id, track_namespace = %track_namespace, track_name = %track_name)
    )]
    pub(crate) async fn fetch(
        &self,
        session_id: SessionId,
        track_namespace: TrackNamespace,
        track_name: TrackName,
        start_location: moqt::object::Location,
        end_location: moqt::object::Location,
        option: moqt::fetch::FetchOption,
    ) -> Result<moqt::fetch::FetchHandle, RequestFailure> {
        let mut subscriber = self.subscriber(session_id).await?;
        tracing::debug!("forwarding FETCH");
        subscriber
            .send_fetch(
                track_namespace,
                track_name,
                start_location,
                end_location,
                option,
            )
            .await
    }

    #[tracing::instrument(
        level = "info",
        name = "relay.control_message_forwarder.unsubscribe",
        skip_all,
        fields(publisher_session_id = %session_id, request_id = %subscription.request_id())
    )]
    pub(crate) async fn unsubscribe(
        &self,
        session_id: SessionId,
        subscription: &UpstreamSubscription,
    ) -> anyhow::Result<()> {
        let subscriber = self.subscriber(session_id).await?;
        tracing::debug!("forwarding UNSUBSCRIBE");
        subscriber.send_unsubscribe(subscription).await
    }

    #[tracing::instrument(
        level = "info",
        name = "relay.control_message_forwarder.subscribe_namespace",
        skip_all,
        fields(publisher_session_id = %session_id, track_namespace_prefix = %track_namespace_prefix)
    )]
    pub(crate) async fn subscribe_namespace(
        &self,
        session_id: SessionId,
        track_namespace_prefix: TrackNamespace,
    ) -> anyhow::Result<()> {
        let subscriber = self.subscriber(session_id).await?;
        subscriber
            .send_subscribe_namespace(track_namespace_prefix)
            .await
    }

    #[tracing::instrument(
        level = "info",
        name = "relay.control_message_forwarder.unsubscribe_namespace",
        skip_all,
        fields(publisher_session_id = %session_id, track_namespace_prefix = %track_namespace_prefix)
    )]
    pub(crate) async fn unsubscribe_namespace(
        &self,
        session_id: SessionId,
        track_namespace_prefix: TrackNamespace,
    ) -> anyhow::Result<Vec<u64>> {
        let subscriber = self.subscriber(session_id).await?;
        tracing::debug!("forwarding UNSUBSCRIBE_NAMESPACE");
        subscriber
            .send_unsubscribe_namespace(track_namespace_prefix)
            .await
    }
}
