use async_trait::async_trait;
use moqt::{
    RequestErrorCode, TrackProperties,
    fetch::{JoinedSubscription, JoiningFetchRefusal},
    subscribe::RangeFilters,
};

use crate::logging::mark_current_span_failed;

#[async_trait]
pub(crate) trait FetchHandler: 'static + Send + Sync {
    fn trace_context(&self) -> Option<&moqt::TraceContext>;
    fn request_id(&self) -> u64;
    /// For a fill, the Request ID of the subscription it was asked on.
    fn fill_of(&self) -> Option<u64> {
        None
    }
    fn group_order(&self) -> moqt::object::GroupOrder;
    fn fetch_params(&self) -> moqt::fetch::FetchParams;
    fn fill_timeout(&self) -> Option<std::time::Duration>;
    fn range_filters(&self) -> RangeFilters;
    fn marks_unknown_ranges(&self) -> bool;
    fn version(&self) -> moqt::Version;
    fn understands(&self, track_properties: &TrackProperties) -> bool;
    fn check_joining(&self, subscription: JoinedSubscription) -> Result<(), JoiningFetchRefusal>;
    /// `largest_object` is the track's Largest Object when the response holds
    /// it and the relay knows it; a draft-23 FETCH_OK names it (§3.2).
    async fn ok(
        &self,
        end_of_track: bool,
        end_location: moqt::object::Location,
        largest_object: Option<moqt::object::Location>,
        track_properties: TrackProperties,
    ) -> anyhow::Result<()>;
    async fn error(
        &self,
        code: RequestErrorCode,
        reason: String,
    ) -> Result<(), moqt::TransportSendError>;
}

#[async_trait]
impl FetchHandler for moqt::fetch::FetchHandler {
    fn trace_context(&self) -> Option<&moqt::TraceContext> {
        moqt::fetch::FetchHandler::trace_context(self)
    }
    fn request_id(&self) -> u64 {
        self.request_id
    }

    fn group_order(&self) -> moqt::object::GroupOrder {
        self.fetch.group_order
    }

    fn fetch_params(&self) -> moqt::fetch::FetchParams {
        self.fetch.fetch_params.clone()
    }

    fn fill_timeout(&self) -> Option<std::time::Duration> {
        moqt::fetch::FetchHandler::fill_timeout(self)
    }

    fn range_filters(&self) -> RangeFilters {
        self.fetch.range_filters.clone()
    }

    fn marks_unknown_ranges(&self) -> bool {
        moqt::fetch::FetchHandler::marks_unknown_ranges(self)
    }

    fn version(&self) -> moqt::Version {
        moqt::fetch::FetchHandler::version(self)
    }

    fn understands(&self, track_properties: &TrackProperties) -> bool {
        moqt::fetch::FetchHandler::understands(self, track_properties)
    }

    fn check_joining(&self, subscription: JoinedSubscription) -> Result<(), JoiningFetchRefusal> {
        moqt::fetch::FetchHandler::check_joining(self, subscription)
    }

    async fn ok(
        &self,
        end_of_track: bool,
        end_location: moqt::object::Location,
        largest_object: Option<moqt::object::Location>,
        track_properties: TrackProperties,
    ) -> anyhow::Result<()> {
        let mut handler = self.clone();
        handler.largest_object = largest_object;
        handler.track_properties = track_properties;
        moqt::fetch::FetchHandler::ok(&handler, end_of_track, end_location).await
    }

    async fn error(
        &self,
        code: RequestErrorCode,
        reason: String,
    ) -> Result<(), moqt::TransportSendError> {
        mark_current_span_failed(format!("{code:?}"));
        self.error(code, reason).await
    }
}
