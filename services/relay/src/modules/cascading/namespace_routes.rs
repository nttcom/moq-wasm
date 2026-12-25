use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
};

use crate::modules::domain::track_key::TrackNamespace;
#[cfg(test)]
use crate::modules::test_support::{
    namespace_steps::NamespaceStep, steps::Steps, track_route_steps::TrackRouteStep,
};
use crate::modules::{
    cascading::route_registry::{RelayRouteRegistry, Route},
    directory::InMemoryLocalPubSubDirectory,
    domain::track_key::TrackKey,
    namespace_registry::{
        NamespaceRegistry,
        keyed_locks::{KeyedGuard, KeyedLocks},
        routes::{NamespaceRoute, RouteChange},
    },
};

#[derive(Default)]
struct WatchedRoutes(HashMap<TrackNamespace, bool>);

impl WatchedRoutes {
    fn watch(&mut self, track_namespace: &TrackNamespace) -> bool {
        self.0.insert(track_namespace.clone(), false).is_none()
    }

    fn forget(&mut self, track_namespace: &TrackNamespace) {
        self.0.remove(track_namespace);
    }

    fn pass(&mut self, watched: &HashSet<TrackNamespace>) -> Vec<TrackNamespace> {
        let mut released = Vec::new();
        for (track_namespace, unwatched_at_last_pass) in self.0.iter_mut() {
            if watched.contains(track_namespace) {
                *unwatched_at_last_pass = false;
            } else if *unwatched_at_last_pass {
                released.push(track_namespace.clone());
            } else {
                *unwatched_at_last_pass = true;
            }
        }
        for track_namespace in &released {
            self.0.remove(track_namespace);
        }
        released
    }
}

pub(crate) struct NamespaceRoutes {
    route_registry: Arc<dyn RelayRouteRegistry>,
    held_tracks: std::sync::Mutex<HashSet<TrackKey>>,
    watched_routes: std::sync::Mutex<WatchedRoutes>,
    track_turns: KeyedLocks<TrackKey>,
    #[cfg(test)]
    pub(crate) steps: Steps<TrackRouteStep>,
}

impl NamespaceRoutes {
    pub(crate) fn new(route_registry: Arc<dyn RelayRouteRegistry>) -> Self {
        Self {
            route_registry,
            held_tracks: std::sync::Mutex::default(),
            watched_routes: std::sync::Mutex::default(),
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
    pub(crate) async fn watch(&self, track_namespace: &TrackNamespace) {
        for watched in track_namespace.prefixes() {
            self.watch_one(&watched).await;
        }
    }

    async fn watch_one(&self, track_namespace: &TrackNamespace) {
        let newly_watched = self.watched_routes().watch(track_namespace);
        if !newly_watched {
            return;
        }
        if let Err(err) = Route::Watched(track_namespace)
            .change(self.route_registry.as_ref(), RouteChange::Register)
            .await
        {
            tracing::warn!(error = ?err, %track_namespace, "failed to register the watched namespace");
            self.watched_routes().forget(track_namespace);
        }
    }

    pub(crate) async fn reconcile_watched(&self, watched: &HashSet<TrackNamespace>) {
        let watched: HashSet<TrackNamespace> =
            watched.iter().flat_map(TrackNamespace::prefixes).collect();
        for track_namespace in &watched {
            self.watch_one(track_namespace).await;
        }

        let released = self.watched_routes().pass(&watched);
        for track_namespace in &released {
            let _ = Route::Watched(track_namespace)
                .change(self.route_registry.as_ref(), RouteChange::Withdraw)
                .await;
        }
    }

    fn held_tracks(&self) -> std::sync::MutexGuard<'_, HashSet<TrackKey>> {
        self.held_tracks
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn watched_routes(&self) -> std::sync::MutexGuard<'_, WatchedRoutes> {
        self.watched_routes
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
    use std::collections::BTreeMap;

    use proptest::{collection::vec, prelude::*};

    use super::*;
    use crate::modules::test_support::{ns, ns_path};
    use crate::modules::{
        domain::{
            request_key::UpstreamRequestKey, session_id::SessionId, session_peer::SessionPeer,
        },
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
        namespaces.state().publish(
            UpstreamRequestKey::new(SessionId::new(1), 0),
            SessionPeer::Client,
            &ns("ns"),
        );
        namespaces.state().publish(
            UpstreamRequestKey::new(SessionId::new(2), 0),
            SessionPeer::Client,
            &ns("ns"),
        );

        // Act
        routes
            .reconcile_publisher(&ns("ns"), &namespaces)
            .await
            .unwrap();
        let registered = registry.routes().namespace_publishers;
        namespaces
            .state()
            .unpublish(SessionId::new(1), None, &ns("ns"));
        let one_left = routes
            .reconcile_publisher(&ns("ns"), &namespaces)
            .await
            .unwrap()
            .withdrawn;
        namespaces
            .state()
            .unpublish(SessionId::new(2), None, &ns("ns"));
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
        namespaces.state().publish(
            UpstreamRequestKey::new(SessionId::new(1), 0),
            SessionPeer::Relay,
            &ns("ns"),
        );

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
        routes.watch(&ns("ns")).await;

        // Act
        routes.reconcile_watched(&watched(&[])).await;
        let after_first_pass = registry.watched_namespace_calls();
        routes.reconcile_watched(&watched(&[])).await;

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
        routes.watch(&ns("ns")).await;

        // Act
        routes.reconcile_watched(&watched(&[])).await;
        routes.reconcile_watched(&watched(&["ns"])).await;
        routes.reconcile_watched(&watched(&[])).await;

        // Assert
        assert_eq!(registry.watched_namespace_calls(), vec!["register ns"]);
    }

    #[tokio::test]
    async fn watching_a_namespace_registers_its_prefixes_too() {
        // Arrange
        let registry = recording_registry();
        let routes = NamespaceRoutes::new(registry.clone());

        // Act
        routes.watch(&ns("a/b")).await;
        routes.reconcile_watched(&watched(&["a/b"])).await;
        routes.reconcile_watched(&watched(&["a/b"])).await;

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

        // Act
        routes.reconcile_watched(&watched(&["ns"])).await;

        // Assert
        assert_eq!(registry.watched_namespace_calls(), vec!["register ns"]);
    }

    const WATCHED_NAMESPACES: [&str; 5] = ["a", "a/b", "a/b/c", "a/c", "ab"];

    #[derive(Clone, Debug)]
    enum WatchedOperation {
        Watch { namespace: usize },
        ForgetWatched { namespace: usize },
        PassWatched { watched: Vec<usize> },
    }

    fn watched_operation() -> impl Strategy<Value = WatchedOperation> {
        let namespace = || 0..WATCHED_NAMESPACES.len();
        prop_oneof![
            1 => namespace().prop_map(|namespace| WatchedOperation::Watch { namespace }),
            1 => namespace().prop_map(|namespace| WatchedOperation::ForgetWatched { namespace }),
            1 => vec(namespace(), 0..3).prop_map(|watched| WatchedOperation::PassWatched { watched }),
        ]
    }

    #[derive(Debug, PartialEq, Eq)]
    enum WatchedOutput {
        None,
        Bool(bool),
        Namespaces(Vec<String>),
    }

    fn apply_watched(routes: &mut WatchedRoutes, operation: &WatchedOperation) -> WatchedOutput {
        match operation {
            WatchedOperation::Watch { namespace } => {
                WatchedOutput::Bool(routes.watch(&ns(WATCHED_NAMESPACES[*namespace])))
            }
            WatchedOperation::ForgetWatched { namespace } => {
                routes.forget(&ns(WATCHED_NAMESPACES[*namespace]));
                WatchedOutput::None
            }
            WatchedOperation::PassWatched { watched } => {
                let watched = watched
                    .iter()
                    .map(|namespace| ns(WATCHED_NAMESPACES[*namespace]))
                    .collect();
                let mut released: Vec<String> = routes.pass(&watched).iter().map(ns_path).collect();
                released.sort();
                WatchedOutput::Namespaces(released)
            }
        }
    }

    fn apply_watched_model(
        model: &mut BTreeMap<String, u8>,
        operation: &WatchedOperation,
    ) -> WatchedOutput {
        match operation {
            WatchedOperation::Watch { namespace } => {
                let newly_watched = model
                    .insert(WATCHED_NAMESPACES[*namespace].to_string(), 0)
                    .is_none();
                WatchedOutput::Bool(newly_watched)
            }
            WatchedOperation::ForgetWatched { namespace } => {
                model.remove(WATCHED_NAMESPACES[*namespace]);
                WatchedOutput::None
            }
            WatchedOperation::PassWatched { watched } => {
                for (track_namespace, unwatched_passes) in model.iter_mut() {
                    if watched
                        .iter()
                        .any(|namespace| WATCHED_NAMESPACES[*namespace] == track_namespace)
                    {
                        *unwatched_passes = 0;
                    } else {
                        *unwatched_passes += 1;
                    }
                }
                let released: Vec<String> = model
                    .iter()
                    .filter(|(_, unwatched_passes)| **unwatched_passes >= 2)
                    .map(|(track_namespace, _)| track_namespace.clone())
                    .collect();
                model.retain(|_, unwatched_passes| *unwatched_passes < 2);
                WatchedOutput::Namespaces(released)
            }
        }
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(1024))]

        #[test]
        fn watched_routes_match_a_model_over_any_transition_sequence(
            operations in vec(watched_operation(), 1..80)
        ) {
            // Arrange
            let mut routes = WatchedRoutes::default();
            let mut model = BTreeMap::new();

            for operation in &operations {
                // Act
                let output = apply_watched(&mut routes, operation);

                // Assert
                prop_assert_eq!(
                    output,
                    apply_watched_model(&mut model, operation),
                    "after {:?}",
                    operation
                );
            }
        }
    }
}
