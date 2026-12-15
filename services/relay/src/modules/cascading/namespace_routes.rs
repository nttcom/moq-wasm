use std::{collections::HashSet, sync::Arc};

use crate::modules::domain::track_key::TrackNamespace;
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

    /// Logs a failure: the route expires as the heartbeat no longer
    /// refreshes it.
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

    /// Fails only when the route could not be registered.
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

/// Keeps the namespace and track routes this relay holds in the route
/// registry to what its clients want. A reconcile follows each change to a
/// route's clients: on the route's turn it rereads them and registers or
/// withdraws the route to match, so two crossing changes leave the route
/// clients want. The namespace registry holds the namespace routes; this
/// holds the track routes.
pub(crate) struct NamespaceRoutes {
    route_registry: Arc<dyn RelayRouteRegistry>,
    held_tracks: std::sync::Mutex<HashSet<TrackKey>>,
    track_turns: KeyedLocks<TrackKey>,
}

impl NamespaceRoutes {
    pub(crate) fn new(route_registry: Arc<dyn RelayRouteRegistry>) -> Self {
        Self {
            route_registry,
            held_tracks: std::sync::Mutex::default(),
            track_turns: KeyedLocks::default(),
        }
    }

    #[cfg(test)]
    pub(crate) fn unregistered() -> Self {
        Self::new(Arc::new(
            crate::modules::cascading::route_registry::NoopRelayRouteRegistry,
        ))
    }

    /// Registers the namespace's publisher route while a client publishes the
    /// namespace and withdraws it once none does. Fails only when the route
    /// could not be registered; a failed withdrawal is logged. The returned
    /// turn keeps the namespace's next reconcile waiting, so the caller tells
    /// remote subscriber relays of this route change before that one.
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

    /// `reconcile_publisher` for the prefix's subscriber route, held while a
    /// client subscribes to the prefix.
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

    /// `reconcile_publisher` for the track's publisher route, held while a
    /// client PUBLISHes the track here.
    pub(crate) async fn reconcile_track(
        &self,
        track_key: &TrackKey,
        table: &InMemoryLocalPubSubDirectory,
    ) -> anyhow::Result<bool> {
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

    /// `reconcile_track` for a caller that removed a client's PUBLISH from the
    /// directory. It logs a failure instead of returning it: a registration
    /// here is for another client's PUBLISH, whose own `reconcile_track`
    /// registers the route or rejects that PUBLISH.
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

    fn held_tracks(&self) -> std::sync::MutexGuard<'_, HashSet<TrackKey>> {
        self.held_tracks
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

/// Holds the route's turn until dropped.
pub(crate) struct ReconciledRoute<'a> {
    pub(crate) withdrawn: bool,
    _turn: KeyedGuard<'a, NamespaceRoute>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::modules::test_support::ns;
    use crate::modules::{
        domain::session_peer::SessionPeer,
        test_support::in_memory_route_registry::InMemoryRouteRegistry,
    };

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
}
