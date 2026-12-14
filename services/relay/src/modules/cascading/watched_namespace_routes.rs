use std::{collections::HashSet, sync::Arc};

use crate::modules::{
    cascading::route_registry::RelayRouteRegistry,
    domain::track_key::{TrackNamespace, namespace_and_prefixes},
    namespace_registry::NamespaceRegistry,
};

/// Registers and withdraws the watched-namespace routes in the route
/// registry; the namespace registry records which ones this relay holds.
/// `watch` registers them as soon as a client asks for a track: one for the
/// track's namespace and one for each of its prefixes, since a publisher of
/// any of them serves the track (draft-18 §9.5). `reconcile` drops a route
/// only after two passes in a row found no client watching the namespace, so
/// a route registered just before its track exists survives.
pub(crate) struct WatchedNamespaceRoutes {
    route_registry: Arc<dyn RelayRouteRegistry>,
}

impl WatchedNamespaceRoutes {
    pub(crate) fn new(route_registry: Arc<dyn RelayRouteRegistry>) -> Self {
        Self { route_registry }
    }

    pub(crate) async fn watch(
        &self,
        track_namespace: &TrackNamespace,
        namespaces: &NamespaceRegistry,
    ) {
        for watched in namespace_and_prefixes(track_namespace) {
            self.watch_one(&watched, namespaces).await;
        }
    }

    async fn watch_one(&self, track_namespace: &TrackNamespace, namespaces: &NamespaceRegistry) {
        if !namespaces.state().watch_route(track_namespace) {
            return;
        }
        if let Err(err) = self
            .route_registry
            .register_watched_namespace(track_namespace)
            .await
        {
            tracing::warn!(error = ?err, %track_namespace, "failed to register the watched namespace");
            namespaces.state().forget_watched_route(track_namespace);
        }
    }

    /// `watched` holds the namespaces of the tracks clients want; their
    /// prefixes stay registered with them.
    pub(crate) async fn reconcile(
        &self,
        watched: &HashSet<TrackNamespace>,
        namespaces: &NamespaceRegistry,
    ) {
        let watched: HashSet<TrackNamespace> =
            watched.iter().flat_map(namespace_and_prefixes).collect();
        for track_namespace in &watched {
            self.watch_one(track_namespace, namespaces).await;
        }

        let released = namespaces.state().pass_watched_routes(&watched);
        for track_namespace in released {
            if let Err(err) = self
                .route_registry
                .unregister_watched_namespace(&track_namespace)
                .await
            {
                tracing::warn!(error = ?err, %track_namespace, "failed to unregister the watched namespace");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::modules::test_support::ns;
    use crate::modules::test_support::stub_route_registry::{PublisherLookup, StubRouteRegistry};

    fn recording_registry() -> Arc<StubRouteRegistry> {
        Arc::new(StubRouteRegistry::new(PublisherLookup::NotFound))
    }

    fn watched(track_namespaces: &[&str]) -> HashSet<TrackNamespace> {
        track_namespaces.iter().map(|path| ns(path)).collect()
    }

    #[tokio::test]
    async fn a_namespace_is_unregistered_after_two_passes_without_a_watcher() {
        // Arrange
        let registry = recording_registry();
        let routes = WatchedNamespaceRoutes::new(registry.clone());
        let namespaces = NamespaceRegistry::default();
        routes.watch(&ns("ns"), &namespaces).await;

        // Act
        routes.reconcile(&watched(&[]), &namespaces).await;
        let after_first_pass = registry.watched_namespace_calls();
        routes.reconcile(&watched(&[]), &namespaces).await;

        // Assert
        assert_eq!(after_first_pass, vec!["register ns"]);
        assert_eq!(
            registry.watched_namespace_calls(),
            vec!["register ns", "unregister ns"]
        );
    }

    #[tokio::test]
    async fn a_watcher_seen_between_passes_keeps_the_namespace_registered() {
        // Arrange
        let registry = recording_registry();
        let routes = WatchedNamespaceRoutes::new(registry.clone());
        let namespaces = NamespaceRegistry::default();
        routes.watch(&ns("ns"), &namespaces).await;

        // Act
        routes.reconcile(&watched(&[]), &namespaces).await;
        routes.reconcile(&watched(&["ns"]), &namespaces).await;
        routes.reconcile(&watched(&[]), &namespaces).await;

        // Assert
        assert_eq!(registry.watched_namespace_calls(), vec!["register ns"]);
    }

    #[tokio::test]
    async fn watching_a_namespace_registers_its_prefixes_too() {
        // Arrange
        let registry = recording_registry();
        let routes = WatchedNamespaceRoutes::new(registry.clone());
        let namespaces = NamespaceRegistry::default();

        // Act
        routes.watch(&ns("a/b"), &namespaces).await;
        routes.reconcile(&watched(&["a/b"]), &namespaces).await;
        routes.reconcile(&watched(&["a/b"]), &namespaces).await;

        // Assert: a relay publishing `a` serves tracks of `a/b` (draft-18 §9.5),
        // so `a` stays registered while `a/b` is watched
        assert_eq!(
            registry.watched_namespace_calls(),
            vec!["register a/b", "register a"]
        );
    }

    #[tokio::test]
    async fn a_watched_namespace_found_by_a_pass_is_registered() {
        // Arrange
        let registry = recording_registry();
        let routes = WatchedNamespaceRoutes::new(registry.clone());
        let namespaces = NamespaceRegistry::default();

        // Act
        routes.reconcile(&watched(&["ns"]), &namespaces).await;

        // Assert
        assert_eq!(registry.watched_namespace_calls(), vec!["register ns"]);
    }
}
