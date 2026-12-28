use futures::future::BoxFuture;
use moqt::{RequestErrorCode, namespace::NamespaceInterest};

use crate::logging::mark_current_span_failed;

pub(crate) trait SubscribeNamespaceHandler: 'static + Send + Sync {
    fn trace_context(&self) -> Option<&moqt::TraceContext>;
    fn request_id(&self) -> u64;
    fn track_namespace_prefix(&self) -> &moqt::TrackNamespace;
    fn interest(&self) -> NamespaceInterest;
    fn forward(&self) -> bool;
    fn ok(&self) -> BoxFuture<'_, Result<(), moqt::TransportSendError>>;
    fn error(
        &self,
        code: RequestErrorCode,
        reason_phrase: String,
    ) -> BoxFuture<'_, Result<(), moqt::TransportSendError>>;
}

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
