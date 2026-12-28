use futures::future::BoxFuture;
use moqt::{
    RequestErrorCode, TrackProperties,
    fetch::{JoinedSubscription, JoiningFetchRefusal},
};

use crate::logging::mark_current_span_failed;

pub(crate) trait FetchHandler: 'static + Send + Sync {
    fn trace_context(&self) -> Option<&moqt::TraceContext>;
    fn request_id(&self) -> u64;
    fn group_order(&self) -> moqt::object::GroupOrder;
    fn fetch_params(&self) -> moqt::fetch::FetchParams;
    fn fill_timeout(&self) -> Option<std::time::Duration>;
    fn marks_unknown_ranges(&self) -> bool;
    fn understands(&self, track_properties: &TrackProperties) -> bool;
    fn check_joining(&self, subscription: JoinedSubscription) -> Result<(), JoiningFetchRefusal>;
    fn ok(
        &self,
        end_of_track: bool,
        end_location: moqt::object::Location,
        track_properties: TrackProperties,
    ) -> BoxFuture<'_, anyhow::Result<()>>;
    fn error(
        &self,
        code: RequestErrorCode,
        reason: String,
    ) -> BoxFuture<'_, Result<(), moqt::TransportSendError>>;
}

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

    fn marks_unknown_ranges(&self) -> bool {
        moqt::fetch::FetchHandler::marks_unknown_ranges(self)
    }

    fn understands(&self, track_properties: &TrackProperties) -> bool {
        moqt::fetch::FetchHandler::understands(self, track_properties)
    }

    fn check_joining(&self, subscription: JoinedSubscription) -> Result<(), JoiningFetchRefusal> {
        moqt::fetch::FetchHandler::check_joining(self, subscription)
    }

    fn ok(
        &self,
        end_of_track: bool,
        end_location: moqt::object::Location,
        track_properties: TrackProperties,
    ) -> BoxFuture<'_, anyhow::Result<()>> {
        Box::pin(async move {
            let mut handler = self.clone();
            handler.track_properties = track_properties;
            moqt::fetch::FetchHandler::ok(&handler, end_of_track, end_location).await
        })
    }

    fn error(
        &self,
        code: RequestErrorCode,
        reason: String,
    ) -> BoxFuture<'_, Result<(), moqt::TransportSendError>> {
        Box::pin(async move {
            mark_current_span_failed(format!("{code:?}"));
            self.error(code, reason).await
        })
    }
}
