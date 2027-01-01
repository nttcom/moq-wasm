use crate::modules::moqt::control_plane::namespace_interest::NamespaceInterest;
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
