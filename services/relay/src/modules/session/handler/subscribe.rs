use futures::future::BoxFuture;
use moqt::{RequestErrorCode, TrackProperties};
use moqt::{
    object::{ContentExists, GroupOrder},
    subscribe::FilterType,
};
use std::time::Duration;

use crate::logging::mark_current_span_failed;
use crate::modules::session::subscription::DownstreamSubscription;

pub(crate) trait SubscribeHandler: 'static + Send + Sync {
    fn trace_context(&self) -> Option<&moqt::TraceContext>;
    fn subscribe_id(&self) -> u64;
    fn track_namespace(&self) -> &moqt::TrackNamespace;
    fn track_name(&self) -> &moqt::TrackName;
    fn _subscriber_priority(&self) -> u8;
    fn _group_order(&self) -> GroupOrder;
    fn forward(&self) -> bool;
    fn _filter_type(&self) -> FilterType;
    fn new_group_request(&self) -> Option<u64>;
    fn delivery_timeout(&self) -> Option<Duration>;
    fn rendezvous_timeout(&self) -> Option<Duration>;
    fn cancelled(&self);
    fn allocate_track_alias(&self) -> u64;
    fn understands(&self, track_properties: &TrackProperties) -> bool;
    fn ok_with_track_alias(
        &self,
        track_alias: u64,
        expires: Duration,
        content_exists: ContentExists,
        track_properties: TrackProperties,
    ) -> BoxFuture<'_, anyhow::Result<()>>;
    fn error(
        &self,
        code: RequestErrorCode,
        reason_phrase: String,
    ) -> BoxFuture<'_, Result<(), moqt::TransportSendError>>;
    fn to_downstream_subscription(&self, track_alias: u64) -> DownstreamSubscription;
}

impl SubscribeHandler for moqt::subscribe::SubscribeHandler {
    fn trace_context(&self) -> Option<&moqt::TraceContext> {
        moqt::subscribe::SubscribeHandler::trace_context(self)
    }
    fn subscribe_id(&self) -> u64 {
        self.request_id()
    }
    fn track_namespace(&self) -> &moqt::TrackNamespace {
        &self.track_namespace
    }
    fn track_name(&self) -> &moqt::TrackName {
        &self.track_name
    }
    fn _subscriber_priority(&self) -> u8 {
        self.subscriber_priority
    }
    fn _group_order(&self) -> GroupOrder {
        self.group_order
    }
    fn forward(&self) -> bool {
        self.forward
    }
    fn _filter_type(&self) -> FilterType {
        self.filter_type
    }
    fn new_group_request(&self) -> Option<u64> {
        self.new_group_request
    }
    fn delivery_timeout(&self) -> Option<Duration> {
        self.delivery_timeout
    }
    fn rendezvous_timeout(&self) -> Option<Duration> {
        moqt::subscribe::SubscribeHandler::rendezvous_timeout(self)
    }
    fn cancelled(&self) {
        moqt::subscribe::SubscribeHandler::cancelled(self)
    }
    fn allocate_track_alias(&self) -> u64 {
        moqt::subscribe::SubscribeHandler::allocate_track_alias(self)
    }
    fn understands(&self, track_properties: &TrackProperties) -> bool {
        moqt::subscribe::SubscribeHandler::understands(self, track_properties)
    }

    fn ok_with_track_alias(
        &self,
        track_alias: u64,
        expires: Duration,
        content_exists: ContentExists,
        track_properties: TrackProperties,
    ) -> BoxFuture<'_, anyhow::Result<()>> {
        Box::pin(async move {
            let mut handler = self.clone();
            handler.track_properties = track_properties;
            moqt::subscribe::SubscribeHandler::ok_with_track_alias(
                &handler,
                track_alias,
                expires,
                content_exists,
            )
            .await
        })
    }

    fn error(
        &self,
        code: RequestErrorCode,
        reason_phrase: String,
    ) -> BoxFuture<'_, Result<(), moqt::TransportSendError>> {
        Box::pin(async move {
            mark_current_span_failed(format!("{code:?}"));
            self.error(code, reason_phrase).await
        })
    }

    fn to_downstream_subscription(&self, track_alias: u64) -> DownstreamSubscription {
        DownstreamSubscription::from(self.into_subscription(track_alias))
    }
}
