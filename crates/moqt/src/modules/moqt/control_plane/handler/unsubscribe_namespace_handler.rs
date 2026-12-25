use crate::modules::moqt::control_plane::{
    control_messages::messages::unsubscribe_namespace::UnsubscribeNamespace,
    namespace_interest::NamespaceInterest,
};
use crate::modules::moqt::names::TrackNamespace;

#[derive(Clone, Debug)]
pub struct UnsubscribeNamespaceHandler {
    pub track_namespace_prefix: TrackNamespace,
    /// What the withdrawn subscription asked for: one of a draft-18
    /// session's SUBSCRIBE_NAMESPACE and SUBSCRIBE_TRACKS for the same prefix
    /// can end without the other.
    pub interest: NamespaceInterest,
    /// The Request ID of the SUBSCRIBE_NAMESPACE or SUBSCRIBE_TRACKS that made
    /// the subscription; `None` on draft-14, whose UNSUBSCRIBE_NAMESPACE names
    /// only the prefix.
    pub request_id: Option<u64>,
}

impl UnsubscribeNamespaceHandler {
    pub(crate) fn new(
        unsubscribe_namespace: UnsubscribeNamespace,
        interest: NamespaceInterest,
        request_id: Option<u64>,
    ) -> Self {
        Self {
            track_namespace_prefix: unsubscribe_namespace.track_namespace_prefix,
            interest,
            request_id,
        }
    }
}
