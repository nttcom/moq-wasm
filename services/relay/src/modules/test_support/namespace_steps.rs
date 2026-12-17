use crate::modules::{
    domain::track_key::TrackNamespace,
    namespace_registry::{announcement::Announcement, routes::NamespaceRoute},
};

/// Where the model-based tests of `docs/architecture/relay/models/namespace.qnt`
/// and `namespace_announcements.qnt` stop a task of the relay (`Steps`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum NamespaceStep {
    Reconcile(NamespaceRoute),
    /// The PUBLISH_NAMESPACE or SUBSCRIBE_NAMESPACE whose route was not
    /// registered leaves the directory next.
    RollBack,
    Deliver(Announcement),
    /// The withdrawal of the namespace reads its subscribers next.
    Withdraw(TrackNamespace),
}
