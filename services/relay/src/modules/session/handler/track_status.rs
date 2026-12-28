use futures::future::BoxFuture;
use moqt::RequestErrorCode;
use moqt::{AuthorizationToken, TrackProperties, object::ContentExists};
use std::time::Duration;

use crate::logging::mark_current_span_failed;

pub(crate) trait TrackStatusHandler: 'static + Send + Sync {
    fn request_id(&self) -> u64;
    fn track_namespace(&self) -> &moqt::TrackNamespace;
    fn track_name(&self) -> &moqt::TrackName;
    fn authorization_tokens(&self) -> &[AuthorizationToken];
    fn ok(
        &self,
        expires: Duration,
        content_exists: ContentExists,
        track_properties: TrackProperties,
    ) -> BoxFuture<'_, Result<(), moqt::TransportSendError>>;
    fn error(
        &self,
        code: RequestErrorCode,
        reason_phrase: String,
    ) -> BoxFuture<'_, Result<(), moqt::TransportSendError>>;
}

impl TrackStatusHandler for moqt::subscribe::TrackStatusHandler {
    fn request_id(&self) -> u64 {
        self.request_id()
    }

    fn track_namespace(&self) -> &moqt::TrackNamespace {
        self.track_namespace()
    }

    fn track_name(&self) -> &moqt::TrackName {
        self.track_name()
    }

    fn authorization_tokens(&self) -> &[AuthorizationToken] {
        self.authorization_tokens()
    }

    fn ok(
        &self,
        expires: Duration,
        content_exists: ContentExists,
        track_properties: TrackProperties,
    ) -> BoxFuture<'_, Result<(), moqt::TransportSendError>> {
        Box::pin(async move { self.ok(expires, content_exists, track_properties).await })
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
