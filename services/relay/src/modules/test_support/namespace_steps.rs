use crate::modules::namespace_registry::routes::NamespaceRoute;

/// Where the model-based test of `docs/architecture/relay/models/namespace.qnt`
/// stops a task of the relay (`Steps`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum NamespaceStep {
    Reconcile(NamespaceRoute),
    /// The PUBLISH_NAMESPACE or SUBSCRIBE_NAMESPACE whose route was not
    /// registered leaves the directory next.
    RollBack,
}
