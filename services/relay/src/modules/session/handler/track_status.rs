use async_trait::async_trait;
use moqt::RequestErrorCode;
use moqt::{AuthorizationToken, TrackProperties, object::ContentExists};
use std::time::Duration;

use crate::logging::mark_current_span_failed;

#[async_trait]
pub(crate) trait TrackStatusHandler: 'static + Send + Sync {
    fn request_id(&self) -> u64;
    fn track_namespace(&self) -> &moqt::TrackNamespace;
    fn track_name(&self) -> &moqt::TrackName;
    fn authorization_tokens(&self) -> &[AuthorizationToken];
    async fn ok(
        &self,
        expires: Duration,
        content_exists: ContentExists,
        track_properties: TrackProperties,
    ) -> Result<(), moqt::TransportSendError>;
    async fn error(
        &self,
        code: RequestErrorCode,
        reason_phrase: String,
    ) -> Result<(), moqt::TransportSendError>;
}

#[async_trait]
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

    async fn ok(
        &self,
        expires: Duration,
        content_exists: ContentExists,
        track_properties: TrackProperties,
    ) -> Result<(), moqt::TransportSendError> {
        self.ok(expires, content_exists, track_properties).await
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
