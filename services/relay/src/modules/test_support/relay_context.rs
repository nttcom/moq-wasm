use std::sync::Arc;

use crate::{
    config::{DEFAULT_FETCH_FILL_TIMEOUT, DEFAULT_RENDEZVOUS_TIMEOUT},
    modules::{
        auth::test_support::{StubOutcome, StubVerifier},
        cascading::{
            inter_relay_connection_manager::InterRelayConnectionManager,
            namespace_routes::NamespaceRoutes,
            route_registry::{NoopRelayRouteRegistry, RelayRouteRegistry},
            watched_namespace_routes::WatchedNamespaceRoutes,
        },
        control_plane::{
            control_message_forwarder::ControlMessageForwarder, relay_context::RelayContext,
            upstream_publisher_resolver::UpstreamPublisherResolver,
        },
        data_plane::cache::store::TrackCacheStore,
        directory::InMemoryLocalPubSubDirectory,
        session::session_repository::SessionRepository,
        test_support::directory_fixtures::unused_inter_relay_client_config,
    },
};

impl RelayContext {
    /// `for_test_on` with no route registry.
    pub(crate) fn for_test(repository: Arc<tokio::sync::Mutex<SessionRepository>>) -> Self {
        Self::for_test_on(repository, Arc::new(NoopRelayRouteRegistry))
    }

    /// Wired as `RelayRuntime` wires it, over `repository` and
    /// `route_registry`, with an empty directory, namespace registry and
    /// cache. Its inter-relay
    /// connection manager dials no relay; call `record_dialed` to make it
    /// return a relay session of `repository`. Token refreshes are refused.
    pub(crate) fn for_test_on(
        repository: Arc<tokio::sync::Mutex<SessionRepository>>,
        route_registry: Arc<dyn RelayRouteRegistry>,
    ) -> Self {
        let inter_relay_connection_manager = Arc::new(InterRelayConnectionManager::new(
            repository.clone(),
            unused_inter_relay_client_config(),
        ));
        let upstream_publisher_resolver = Arc::new(UpstreamPublisherResolver::new(
            route_registry.clone(),
            inter_relay_connection_manager.clone(),
        ));
        Self {
            forwarder: ControlMessageForwarder { repository },
            directory: Arc::new(InMemoryLocalPubSubDirectory::new()),
            namespaces: Arc::default(),
            cache_store: Arc::new(TrackCacheStore::new()),
            namespace_routes: Arc::new(NamespaceRoutes::new(route_registry.clone())),
            watched_namespace_routes: Arc::new(WatchedNamespaceRoutes::new(route_registry.clone())),
            upstream_publisher_resolver,
            route_registry,
            inter_relay_connection_manager,
            token_verifier: Arc::new(StubVerifier(StubOutcome::Unauthorized)),
            fetch_fill_timeout: DEFAULT_FETCH_FILL_TIMEOUT,
            rendezvous_timeout: DEFAULT_RENDEZVOUS_TIMEOUT,
        }
    }
}
