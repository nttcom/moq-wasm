use crate::modules::moqt::names::TrackNamespace;

#[derive(Clone, Debug)]
pub struct PublishNamespaceDoneHandler {
    pub track_namespace: TrackNamespace,
    /// The Request ID of the PUBLISH_NAMESPACE this withdraws, as its
    /// `PublishNamespaceHandler::request_id` gave it. `None` on draft-14,
    /// whose PUBLISH_NAMESPACE_DONE carries only the namespace (§9.26).
    pub request_id: Option<u64>,
}
