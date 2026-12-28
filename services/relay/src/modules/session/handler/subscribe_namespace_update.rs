use futures::future::BoxFuture;
use moqt::{
    RequestErrorCode,
    namespace::{NamespaceInterest, PrefixUpdateAnswer},
};

/// A draft-18 update moving the prefix of a namespace subscription the
/// session holds (draft-18 §10.9.2); see
/// `moqt::namespace::SubscribeNamespaceUpdateHandler`.
pub(crate) trait SubscribeNamespaceUpdateHandler: 'static + Send + Sync {
    fn request_id(&self) -> u64;
    fn track_namespace_prefix(&self) -> &moqt::TrackNamespace;
    fn new_track_namespace_prefix(&self) -> &moqt::TrackNamespace;
    fn interest(&self) -> NamespaceInterest;
    fn ok(&self) -> BoxFuture<'_, PrefixUpdateAnswer>;
    fn error(&self, code: RequestErrorCode, reason_phrase: String) -> BoxFuture<'_, ()>;
}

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

    fn ok(&self) -> BoxFuture<'_, PrefixUpdateAnswer> {
        Box::pin(async move { self.ok().await })
    }

    fn error(&self, code: RequestErrorCode, reason_phrase: String) -> BoxFuture<'_, ()> {
        Box::pin(async move { self.error(code, reason_phrase).await })
    }
}
