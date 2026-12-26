use async_trait::async_trait;
use moqt::{RequestErrorCode, namespace::NamespaceInterest, subscribe::RangeFilters};

use crate::logging::mark_current_span_failed;

#[async_trait]
pub(crate) trait SubscribeNamespaceHandler: 'static + Send + Sync {
    fn trace_context(&self) -> Option<&moqt::TraceContext>;
    fn request_id(&self) -> u64;
    fn track_namespace_prefix(&self) -> &moqt::TrackNamespace;
    fn interest(&self) -> NamespaceInterest;
    fn forward(&self) -> bool;
    fn range_filters(&self) -> RangeFilters;
    async fn ok(&self) -> Result<(), moqt::TransportSendError>;
    async fn error(
        &self,
        code: RequestErrorCode,
        reason_phrase: String,
    ) -> Result<(), moqt::TransportSendError>;
}

#[async_trait]
impl SubscribeNamespaceHandler for moqt::namespace::SubscribeNamespaceHandler {
    fn trace_context(&self) -> Option<&moqt::TraceContext> {
        moqt::namespace::SubscribeNamespaceHandler::trace_context(self)
    }
    fn request_id(&self) -> u64 {
        moqt::namespace::SubscribeNamespaceHandler::request_id(self)
    }
    fn track_namespace_prefix(&self) -> &moqt::TrackNamespace {
        &self.track_namespace_prefix
    }

    fn interest(&self) -> NamespaceInterest {
        self.interest
    }

    fn forward(&self) -> bool {
        self.forward
    }

    fn range_filters(&self) -> RangeFilters {
        self.range_filters.clone()
    }

    async fn ok(&self) -> Result<(), moqt::TransportSendError> {
        self.ok().await
    }

    async fn error(
        &self,
        code: RequestErrorCode,
        reason_phrase: String,
    ) -> Result<(), moqt::TransportSendError> {
        mark_current_span_failed(format!("{code:?}"));
        self.error(code, reason_phrase).await
    }
}
