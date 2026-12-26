use async_trait::async_trait;
use moqt::{RequestErrorCode, TrackProperties};
use moqt::{
    fetch::Fill,
    object::{ContentExists, GroupOrder, Location},
    subscribe::{FilterType, RangeFilters},
};
use std::time::Duration;

use crate::logging::mark_current_span_failed;
use crate::modules::session::subscription::DownstreamSubscription;

#[async_trait]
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
    fn delivery_timeout_ms(&self) -> Option<u64>;
    fn range_filters(&self) -> RangeFilters;
    fn rendezvous_timeout(&self) -> Option<Duration>;
    fn cancelled(&self);
    fn allocate_track_alias(&self) -> u64;
    fn understands(&self, track_properties: &TrackProperties) -> bool;
    /// The fill the SUBSCRIBE asks for, given the Largest Object its
    /// response reports.
    fn fill(&self, largest: Option<Location>) -> Option<Fill>;
    async fn ok_with_track_alias(
        &self,
        track_alias: u64,
        expires: u64,
        content_exists: ContentExists,
        track_properties: TrackProperties,
    ) -> anyhow::Result<()>;
    async fn error(
        &self,
        code: RequestErrorCode,
        reason_phrase: String,
    ) -> Result<(), moqt::TransportSendError>;
    fn to_downstream_subscription(&self, track_alias: u64) -> DownstreamSubscription;
}

#[async_trait]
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
    fn delivery_timeout_ms(&self) -> Option<u64> {
        self.delivery_timeout
    }
    fn range_filters(&self) -> RangeFilters {
        self.range_filters.clone()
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
    fn fill(&self, largest: Option<Location>) -> Option<Fill> {
        moqt::subscribe::SubscribeHandler::fill(self, largest)
    }

    async fn ok_with_track_alias(
        &self,
        track_alias: u64,
        expires: u64,
        content_exists: ContentExists,
        track_properties: TrackProperties,
    ) -> anyhow::Result<()> {
        let mut handler = self.clone();
        handler.track_properties = track_properties;
        moqt::subscribe::SubscribeHandler::ok_with_track_alias(
            &handler,
            track_alias,
            expires,
            content_exists,
        )
        .await
    }

    async fn error(
        &self,
        code: RequestErrorCode,
        reason_phrase: String,
    ) -> Result<(), moqt::TransportSendError> {
        mark_current_span_failed(format!("{code:?}"));
        self.error(code, reason_phrase).await
    }

    fn to_downstream_subscription(&self, track_alias: u64) -> DownstreamSubscription {
        DownstreamSubscription::from(self.into_subscription(track_alias))
    }
}
