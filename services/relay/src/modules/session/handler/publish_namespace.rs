use async_trait::async_trait;
use moqt::RequestErrorCode;

use crate::logging::mark_current_span_failed;

#[async_trait]
pub(crate) trait PublishNamespaceHandler: 'static + Send + Sync {
    fn trace_context(&self) -> Option<&moqt::TraceContext>;
    fn request_id(&self) -> u64;
    fn track_namespace(&self) -> &moqt::TrackNamespace;
    async fn ok(&self) -> Result<(), moqt::TransportSendError>;
    async fn error(
        &self,
        code: RequestErrorCode,
        reason_phrase: String,
    ) -> Result<(), moqt::TransportSendError>;
}

#[async_trait]
impl PublishNamespaceHandler for moqt::namespace::PublishNamespaceHandler {
    fn trace_context(&self) -> Option<&moqt::TraceContext> {
        moqt::namespace::PublishNamespaceHandler::trace_context(self)
    }
    fn request_id(&self) -> u64 {
        moqt::namespace::PublishNamespaceHandler::request_id(self)
    }
    fn track_namespace(&self) -> &moqt::TrackNamespace {
        &self.track_namespace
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
