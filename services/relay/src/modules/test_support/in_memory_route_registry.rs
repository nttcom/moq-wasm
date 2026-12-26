use std::{
    collections::{BTreeSet, HashSet},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
};

use async_trait::async_trait;
use tokio::sync::Notify;

use crate::modules::{
    cascading::route_registry::{MigrationCandidate, RelayInfo, RelayRouteRegistry, Route},
    domain::track_key::{TrackKey, TrackNamespace},
    namespace_registry::routes::NamespaceRoute,
};

#[derive(Clone, Debug, Default)]
pub(crate) struct Routes {
    pub(crate) namespace_publishers: BTreeSet<TrackNamespace>,
    pub(crate) namespace_subscribers: BTreeSet<TrackNamespace>,
    pub(crate) track_publishers: HashSet<TrackKey>,
}

#[derive(Default)]
pub(crate) struct InMemoryRouteRegistry {
    routes: Mutex<Routes>,
    held_call: Mutex<Option<Arc<Notify>>>,
    held_subscriber_lookup: Mutex<Option<Arc<Notify>>>,
    fail_next_registration: AtomicBool,
    fail_track_registrations: AtomicBool,
    namespace_subscriber_relay: Option<RelayInfo>,
    namespace_publisher_relays: Mutex<Vec<(TrackNamespace, String)>>,
}

impl InMemoryRouteRegistry {
    pub(crate) fn routes(&self) -> Routes {
        self.lock().clone()
    }

    pub(crate) fn hold_next_route_call(&self) -> Arc<Notify> {
        let released = Arc::new(Notify::new());
        *self.held_call.lock().unwrap() = Some(released.clone());
        released
    }

    pub(crate) fn with_namespace_subscriber_relay(relay_id: &str) -> Self {
        Self {
            namespace_subscriber_relay: Some(RelayInfo {
                relay_id: relay_id.to_string(),
                host: relay_id.to_string(),
                port: 4434,
            }),
            ..Self::default()
        }
    }

    pub(crate) fn with_namespace_subscriber_relay_at(host: &str, port: u16) -> Self {
        Self {
            namespace_subscriber_relay: Some(RelayInfo {
                relay_id: host.to_string(),
                host: host.to_string(),
                port,
            }),
            ..Self::default()
        }
    }

    pub(crate) fn hold_next_subscriber_lookup(&self) -> Arc<Notify> {
        let released = Arc::new(Notify::new());
        *self.held_subscriber_lookup.lock().unwrap() = Some(released.clone());
        released
    }

    pub(crate) fn fail_next_namespace_registration(&self) {
        self.fail_next_registration.store(true, Ordering::SeqCst);
    }

    pub(crate) fn fail_track_registrations(&self, fail: bool) {
        self.fail_track_registrations.store(fail, Ordering::SeqCst);
    }

    /// A remote relay `relay_id` publishes `track_namespace`.
    pub(crate) fn add_namespace_publisher_relay(
        &self,
        track_namespace: &TrackNamespace,
        relay_id: &str,
    ) {
        self.namespace_publisher_relays
            .lock()
            .unwrap()
            .push((track_namespace.clone(), relay_id.to_string()));
    }

    pub(crate) fn remove_namespace_publisher_relay(
        &self,
        track_namespace: &TrackNamespace,
        relay_id: &str,
    ) {
        self.namespace_publisher_relays
            .lock()
            .unwrap()
            .retain(|(published, relay)| published != track_namespace || relay != relay_id);
    }

    pub(crate) fn forget_registration_failure(&self) {
        self.fail_next_registration.store(false, Ordering::SeqCst);
    }

    fn registration_fails(&self) -> bool {
        self.fail_next_registration.swap(false, Ordering::SeqCst)
    }

    async fn pass_held_call(&self) {
        let held = self.held_call.lock().unwrap().take();
        if let Some(released) = held {
            released.notified().await;
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Routes> {
        self.routes.lock().unwrap()
    }
}

#[async_trait]
impl RelayRouteRegistry for InMemoryRouteRegistry {
    async fn mark_draining(&self) -> anyhow::Result<()> {
        Ok(())
    }

    async fn find_migration_candidates(&self) -> anyhow::Result<Vec<MigrationCandidate>> {
        Ok(Vec::new())
    }

    async fn register(&self, route: Route<'_>) -> anyhow::Result<()> {
        match route {
            Route::Namespace(NamespaceRoute::Publisher(track_namespace)) => {
                self.pass_held_call().await;
                if self.registration_fails() {
                    anyhow::bail!("route registry down");
                }
                self.lock()
                    .namespace_publishers
                    .insert(track_namespace.clone());
                Ok(())
            }
            Route::Namespace(NamespaceRoute::Subscriber(track_namespace_prefix)) => {
                self.pass_held_call().await;
                if self.registration_fails() {
                    anyhow::bail!("route registry down");
                }
                self.lock()
                    .namespace_subscribers
                    .insert(track_namespace_prefix.clone());
                Ok(())
            }
            Route::Track(track_key) => {
                self.pass_held_call().await;
                if self.fail_track_registrations.load(Ordering::SeqCst) {
                    anyhow::bail!("route registry down");
                }
                self.lock().track_publishers.insert(track_key.clone());
                Ok(())
            }
            Route::Watched(_) => Ok(()),
        }
    }

    async fn unregister(&self, route: Route<'_>) -> anyhow::Result<()> {
        match route {
            Route::Namespace(NamespaceRoute::Publisher(track_namespace)) => {
                self.pass_held_call().await;
                self.lock().namespace_publishers.remove(track_namespace);
                Ok(())
            }
            Route::Namespace(NamespaceRoute::Subscriber(track_namespace_prefix)) => {
                self.pass_held_call().await;
                self.lock()
                    .namespace_subscribers
                    .remove(track_namespace_prefix);
                Ok(())
            }
            Route::Track(track_key) => {
                self.pass_held_call().await;
                self.lock().track_publishers.remove(track_key);
                Ok(())
            }
            Route::Watched(_) => Ok(()),
        }
    }

    async fn find_active_namespace_publishers(
        &self,
        track_namespace: &TrackNamespace,
    ) -> anyhow::Result<Vec<RelayInfo>> {
        Ok(self
            .namespace_publisher_relays
            .lock()
            .unwrap()
            .iter()
            .filter(|(published, _)| published == track_namespace)
            .map(|(_, relay_id)| RelayInfo {
                relay_id: relay_id.clone(),
                host: relay_id.clone(),
                port: 4434,
            })
            .collect())
    }

    async fn find_active_track_publishers(
        &self,
        _track_key: &TrackKey,
    ) -> anyhow::Result<Vec<RelayInfo>> {
        Ok(Vec::new())
    }

    async fn find_namespace_publishers_by_prefix(
        &self,
        _track_namespace_prefix: &TrackNamespace,
    ) -> anyhow::Result<Vec<TrackNamespace>> {
        Ok(Vec::new())
    }

    async fn find_namespace_subscribers(
        &self,
        _track_namespace: &TrackNamespace,
    ) -> anyhow::Result<Vec<RelayInfo>> {
        let held = self.held_subscriber_lookup.lock().unwrap().take();
        if let Some(released) = held {
            released.notified().await;
        }
        Ok(self.namespace_subscriber_relay.iter().cloned().collect())
    }
}
