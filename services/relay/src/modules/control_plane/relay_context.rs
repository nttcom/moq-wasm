use std::{sync::Arc, time::Duration};

use crate::modules::{
    auth::token_verifier::TokenVerifier,
    cascading::{
        inter_relay_connection_manager::InterRelayConnectionManager,
        namespace_routes::NamespaceRoutes, route_registry::RelayRouteRegistry,
    },
    control_plane::{
        control_message_forwarder::ControlMessageForwarder, sequences::CascadingRelayContext,
        upstream_publisher_resolver::UpstreamPublisherResolver,
    },
    data_plane::cache::store::TrackCacheStore,
    directory::InMemoryLocalPubSubDirectory,
};

/// The relay's shared state and services. `RelayRuntime` builds one; every
/// session worker holds a clone and hands it to the sequences, which clone it
/// into the tasks they spawn.
#[derive(Clone)]
pub(crate) struct RelayContext {
    pub(crate) forwarder: ControlMessageForwarder,
    pub(crate) directory: Arc<InMemoryLocalPubSubDirectory>,
    pub(crate) cache_store: Arc<TrackCacheStore>,
    pub(crate) upstream_publisher_resolver: Arc<UpstreamPublisherResolver>,
    pub(crate) namespace_routes: Arc<NamespaceRoutes>,
    pub(crate) route_registry: Arc<dyn RelayRouteRegistry>,
    pub(crate) inter_relay_connection_manager: Arc<InterRelayConnectionManager>,
    pub(crate) token_verifier: Arc<dyn TokenVerifier>,
    pub(crate) fetch_fill_timeout: Duration,
    /// The most the relay holds a SUBSCRIBE for a publisher (draft-18 §10.2.6).
    pub(crate) rendezvous_timeout: Duration,
}

impl RelayContext {
    pub(crate) fn cascading_relay_context(&self) -> CascadingRelayContext<'_> {
        CascadingRelayContext {
            route_registry: self.route_registry.as_ref(),
            namespace_routes: self.namespace_routes.as_ref(),
            inter_relay_connection_manager: self.inter_relay_connection_manager.as_ref(),
        }
    }
}
