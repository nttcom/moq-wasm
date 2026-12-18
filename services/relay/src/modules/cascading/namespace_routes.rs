use std::{collections::HashSet, sync::Arc};

use crate::modules::domain::track_key::TrackNamespace;
#[cfg(test)]
use crate::modules::test_support::{
    namespace_steps::NamespaceStep, steps::Steps, track_route_steps::TrackRouteStep,
};
use crate::modules::{
    cascading::route_registry::RelayRouteRegistry,
    directory::InMemoryLocalPubSubDirectory,
    domain::track_key::TrackKey,
    namespace_registry::{
        NamespaceRegistry,
        keyed_locks::{KeyedGuard, KeyedLocks},
        routes::{NamespaceRoute, RouteChange},
    },
};

enum Route<'a> {
    Namespace(&'a NamespaceRoute),
    Track(&'a TrackKey),
}

impl Route<'_> {
    async fn register(&self, route_registry: &dyn RelayRouteRegistry) -> anyhow::Result<()> {
        match self {
            Self::Namespace(NamespaceRoute::Publisher(track_namespace)) => {
                route_registry
                    .register_namespace_publisher(track_namespace)
                    .await
            }
            Self::Namespace(NamespaceRoute::Subscriber(track_namespace_prefix)) => {
                route_registry
                    .register_namespace_subscriber(track_namespace_prefix)
                    .await
            }
            Self::Track(track_key) => route_registry.register_track_publisher(track_key).await,
        }
    }

    async fn unregister(&self, route_registry: &dyn RelayRouteRegistry) {
        match self {
            Self::Namespace(NamespaceRoute::Publisher(track_namespace)) => {
                if let Err(error) = route_registry
                    .unregister_namespace_publisher(track_namespace)
                    .await
                {
                    tracing::warn!(?error, %track_namespace, "failed to unregister namespace publisher route");
                }
            }
            Self::Namespace(NamespaceRoute::Subscriber(track_namespace_prefix)) => {
                if let Err(error) = route_registry
                    .unregister_namespace_subscriber(track_namespace_prefix)
                    .await
                {
                    tracing::warn!(?error, %track_namespace_prefix, "failed to unregister namespace subscriber route");
                }
            }
            Self::Track(track_key) => {
                if let Err(error) = route_registry.unregister_track_publisher(track_key).await {
                    tracing::warn!(
                        ?error,
                        track_namespace = %track_key.track_namespace,
                        track_name = %track_key.track_name,
                        "failed to unregister track route"
                    );
                }
            }
        }
    }

    async fn change(
        &self,
        route_registry: &dyn RelayRouteRegistry,
        change: RouteChange,
    ) -> anyhow::Result<()> {
        match change {
            RouteChange::Register => self.register(route_registry).await,
            RouteChange::Withdraw => {
                self.unregister(route_registry).await;
                Ok(())
            }
        }
    }
}

pub(crate) struct NamespaceRoutes {
    route_registry: Arc<dyn RelayRouteRegistry>,
    held_tracks: std::sync::Mutex<HashSet<TrackKey>>,
    track_turns: KeyedLocks<TrackKey>,
    #[cfg(test)]
    pub(crate) steps: Steps<TrackRouteStep>,
}

impl NamespaceRoutes {
    pub(crate) fn new(route_registry: Arc<dyn RelayRouteRegistry>) -> Self {
        Self {
            route_registry,
            held_tracks: std::sync::Mutex::default(),
            track_turns: KeyedLocks::default(),
            #[cfg(test)]
            steps: Steps::default(),
        }
    }

    #[cfg(test)]
    pub(crate) fn unregistered() -> Self {
        Self::new(Arc::new(
            crate::modules::cascading::route_registry::NoopRelayRouteRegistry,
        ))
    }

    pub(crate) async fn reconcile_publisher<'a>(
        &self,
        track_namespace: &TrackNamespace,
        namespaces: &'a NamespaceRegistry,
    ) -> anyhow::Result<ReconciledRoute<'a>> {
        self.reconcile_namespace(
            NamespaceRoute::Publisher(track_namespace.clone()),
            namespaces,
        )
        .await
    }

    pub(crate) async fn reconcile_subscriber(
        &self,
        track_namespace_prefix: &TrackNamespace,
        namespaces: &NamespaceRegistry,
    ) -> anyhow::Result<bool> {
        self.reconcile_namespace(
            NamespaceRoute::Subscriber(track_namespace_prefix.clone()),
            namespaces,
        )
        .await
        .map(|reconciled| reconciled.withdrawn)
    }

    async fn reconcile_namespace<'a>(
        &self,
        route: NamespaceRoute,
        namespaces: &'a NamespaceRegistry,
    ) -> anyhow::Result<ReconciledRoute<'a>> {
        #[cfg(test)]
        namespaces
            .steps
            .before(NamespaceStep::Reconcile(route.clone()))
            .await;
        let turn = namespaces.lock_route(route.clone()).await;
        let change = namespaces.state().route_change(&route);
        if let Some(change) = change {
            Route::Namespace(&route)
                .change(self.route_registry.as_ref(), change)
                .await?;
            namespaces.state().route_changed(&route, change);
        }
        Ok(ReconciledRoute {
            withdrawn: change == Some(RouteChange::Withdraw),
            _turn: turn,
        })
    }

    pub(crate) async fn reconcile_track(
        &self,
        track_key: &TrackKey,
        table: &InMemoryLocalPubSubDirectory,
    ) -> anyhow::Result<bool> {
        #[cfg(test)]
        self.steps.before(TrackRouteStep::Reconcile).await;
        let _turn = self.track_turns.lock(track_key.clone()).await;
        let held = self.held_tracks().contains(track_key);
        let Some(change) = RouteChange::needed(table.has_client_published_track(track_key), held)
        else {
            return Ok(false);
        };
        Route::Track(track_key)
            .change(self.route_registry.as_ref(), change)
            .await?;
        match change {
            RouteChange::Register => self.held_tracks().insert(track_key.clone()),
            RouteChange::Withdraw => self.held_tracks().remove(track_key),
        };
        Ok(change == RouteChange::Withdraw)
    }

    pub(crate) async fn withdraw_track(
        &self,
        track_key: &TrackKey,
        table: &InMemoryLocalPubSubDirectory,
    ) {
        if let Err(error) = self.reconcile_track(track_key, table).await {
            tracing::warn!(
                ?error,
                track_namespace = %track_key.track_namespace,
                track_name = %track_key.track_name,
                "failed to register track route"
            );
        }
    }

    /// A publisher of a track's namespace or of any of its prefixes can serve
    /// the track (draft-18 §9.5).
    pub(crate) async fn watch(
        &self,
        track_namespace: &TrackNamespace,
        namespaces: &NamespaceRegistry,
    ) {
        for watched in track_namespace.prefixes() {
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

    pub(crate) async fn reconcile_watched(
        &self,
        watched: &HashSet<TrackNamespace>,
        namespaces: &NamespaceRegistry,
    ) {
        let watched: HashSet<TrackNamespace> =
            watched.iter().flat_map(TrackNamespace::prefixes).collect();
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

    fn held_tracks(&self) -> std::sync::MutexGuard<'_, HashSet<TrackKey>> {
        self.held_tracks
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

pub(crate) struct ReconciledRoute<'a> {
    pub(crate) withdrawn: bool,
    _turn: KeyedGuard<'a, NamespaceRoute>,
}

#[cfg(test)]
mod model_based_tests;
#[cfg(test)]
mod track_route_model_based_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::modules::test_support::ns;
    use crate::modules::{
        domain::session_peer::SessionPeer,
        test_support::{
            in_memory_route_registry::InMemoryRouteRegistry,
            stub_route_registry::{PublisherLookup, StubRouteRegistry},
        },
    };

    fn recording_registry() -> Arc<StubRouteRegistry> {
        Arc::new(StubRouteRegistry::new(PublisherLookup::NotFound))
    }

    fn watched(track_namespaces: &[&str]) -> HashSet<TrackNamespace> {
        track_namespaces.iter().map(|path| ns(path)).collect()
    }

    #[tokio::test]
    async fn the_route_follows_the_client_publishers_of_the_namespace() {
        // Arrange
        let registry = Arc::new(InMemoryRouteRegistry::default());
        let routes = NamespaceRoutes::new(registry.clone());
        let namespaces = NamespaceRegistry::default();
        namespaces
            .state()
            .publish(1, SessionPeer::Client, 0, &ns("ns"));
        namespaces
            .state()
            .publish(2, SessionPeer::Client, 0, &ns("ns"));

        // Act
        routes
            .reconcile_publisher(&ns("ns"), &namespaces)
            .await
            .unwrap();
        let registered = registry.routes().namespace_publishers;
        namespaces.state().unpublish(1, None, &ns("ns"));
        let one_left = routes
            .reconcile_publisher(&ns("ns"), &namespaces)
            .await
            .unwrap()
            .withdrawn;
        namespaces.state().unpublish(2, None, &ns("ns"));
        let none_left = routes
            .reconcile_publisher(&ns("ns"), &namespaces)
            .await
            .unwrap()
            .withdrawn;

        // Assert
        assert!(registered.contains(&ns("ns")));
        assert_eq!([one_left, none_left], [false, true]);
        assert!(registry.routes().namespace_publishers.is_empty());
        assert!(namespaces.state().is_empty());
    }

    #[tokio::test]
    async fn a_relay_publisher_takes_no_route() {
        // Arrange
        let registry = Arc::new(InMemoryRouteRegistry::default());
        let routes = NamespaceRoutes::new(registry.clone());
        let namespaces = NamespaceRegistry::default();
        namespaces
            .state()
            .publish(1, SessionPeer::Relay, 0, &ns("ns"));

        // Act
        routes
            .reconcile_publisher(&ns("ns"), &namespaces)
            .await
            .unwrap();

        // Assert
        assert!(registry.routes().namespace_publishers.is_empty());
    }

    #[tokio::test]
    async fn a_namespace_is_unregistered_after_two_passes_without_a_watcher() {
        // Arrange
        let registry = recording_registry();
        let routes = NamespaceRoutes::new(registry.clone());
        let namespaces = NamespaceRegistry::default();
        routes.watch(&ns("ns"), &namespaces).await;

        // Act
        routes.reconcile_watched(&watched(&[]), &namespaces).await;
        let after_first_pass = registry.watched_namespace_calls();
        routes.reconcile_watched(&watched(&[]), &namespaces).await;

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
        let routes = NamespaceRoutes::new(registry.clone());
        let namespaces = NamespaceRegistry::default();
        routes.watch(&ns("ns"), &namespaces).await;

        // Act
        routes.reconcile_watched(&watched(&[]), &namespaces).await;
        routes
            .reconcile_watched(&watched(&["ns"]), &namespaces)
            .await;
        routes.reconcile_watched(&watched(&[]), &namespaces).await;

        // Assert
        assert_eq!(registry.watched_namespace_calls(), vec!["register ns"]);
    }

    #[tokio::test]
    async fn watching_a_namespace_registers_its_prefixes_too() {
        // Arrange
        let registry = recording_registry();
        let routes = NamespaceRoutes::new(registry.clone());
        let namespaces = NamespaceRegistry::default();

        // Act
        routes.watch(&ns("a/b"), &namespaces).await;
        routes
            .reconcile_watched(&watched(&["a/b"]), &namespaces)
            .await;
        routes
            .reconcile_watched(&watched(&["a/b"]), &namespaces)
            .await;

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
        let routes = NamespaceRoutes::new(registry.clone());
        let namespaces = NamespaceRegistry::default();

        // Act
        routes
            .reconcile_watched(&watched(&["ns"]), &namespaces)
            .await;

        // Assert
        assert_eq!(registry.watched_namespace_calls(), vec!["register ns"]);
    }
}
