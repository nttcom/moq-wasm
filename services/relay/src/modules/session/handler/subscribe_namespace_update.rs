use async_trait::async_trait;
use moqt::{
    RequestErrorCode,
    namespace::{NamespaceInterest, PrefixUpdateAnswer},
};

/// A draft-18 update moving the prefix of a namespace subscription the
/// session holds (draft-18 §10.9.2); see
/// `moqt::namespace::SubscribeNamespaceUpdateHandler`.
#[async_trait]
pub(crate) trait SubscribeNamespaceUpdateHandler: 'static + Send + Sync {
    fn request_id(&self) -> u64;
    fn track_namespace_prefix(&self) -> &moqt::TrackNamespace;
    fn new_track_namespace_prefix(&self) -> &moqt::TrackNamespace;
    fn interest(&self) -> NamespaceInterest;
    async fn ok(&self) -> PrefixUpdateAnswer;
    async fn error(&self, code: RequestErrorCode, reason_phrase: String);
}

#[async_trait]
impl SubscribeNamespaceUpdateHandler for moqt::namespace::SubscribeNamespaceUpdateHandler {
    fn request_id(&self) -> u64 {
        self.request_id()
    }

    fn track_namespace_prefix(&self) -> &moqt::TrackNamespace {
        self.track_namespace_prefix()
    }

    fn new_track_namespace_prefix(&self) -> &moqt::TrackNamespace {
        self.new_track_namespace_prefix()
    }

    fn interest(&self) -> NamespaceInterest {
        self.interest()
    }

    async fn ok(&self) -> PrefixUpdateAnswer {
        self.ok().await
    }

    async fn error(&self, code: RequestErrorCode, reason_phrase: String) {
        self.error(code, reason_phrase).await
    }
}
