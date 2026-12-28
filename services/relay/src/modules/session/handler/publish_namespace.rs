use futures::future::BoxFuture;
use moqt::RequestErrorCode;

use crate::logging::mark_current_span_failed;

pub(crate) trait PublishNamespaceHandler: 'static + Send + Sync {
    fn trace_context(&self) -> Option<&moqt::TraceContext>;
    fn request_id(&self) -> u64;
    fn track_namespace(&self) -> &moqt::TrackNamespace;
    fn ok(&self) -> BoxFuture<'_, Result<(), moqt::TransportSendError>>;
    fn error(
        &self,
        code: RequestErrorCode,
        reason_phrase: String,
    ) -> BoxFuture<'_, Result<(), moqt::TransportSendError>>;
}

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

    fn ok(&self) -> BoxFuture<'_, Result<(), moqt::TransportSendError>> {
        Box::pin(async move { self.ok().await })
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
}
