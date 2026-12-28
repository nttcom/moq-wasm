use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
};

use async_trait::async_trait;

use crate::modules::{
    cascading::route_registry::{MigrationCandidate, RelayInfo, RelayRouteRegistry, Route},
    domain::track_key::{TrackKey, TrackNamespace},
    namespace_registry::routes::NamespaceRoute,
    test_support::{ns, ns_path},
};

pub(crate) enum PublisherLookup {
    NotFound,
    Found {
        namespace_relay_ids: Vec<&'static str>,
        track_relay_ids: Vec<&'static str>,
    },
    Fails,
    Panics,
    MustNotBeCalled,
}

fn relays(relay_ids: &[&str]) -> Vec<RelayInfo> {
    relay_ids
        .iter()
        .map(|relay_id| RelayInfo {
            relay_id: relay_id.to_string(),
            host: relay_id.to_string(),
            port: 4434,
        })
        .collect()
}

pub(crate) struct StubRouteRegistry {
    publisher_lookup: PublisherLookup,
    publisher_lookup_gate: Option<Arc<tokio::sync::Barrier>>,
    watched_namespace_calls: Mutex<Vec<String>>,
    namespace_publisher_lookups: Mutex<Vec<String>>,
    namespace_subscriber_calls: Mutex<Vec<String>>,
    unregistered_track_publishers: Mutex<Vec<TrackKey>>,
    migration_candidates: Mutex<Vec<MigrationCandidate>>,
    withdrawn: AtomicBool,
    withdrawal_fails: bool,
    draining: AtomicBool,
    unreachable: AtomicBool,
    fail_first_lookup: bool,
    failed_track_lookup: AtomicBool,
    namespace_routes: Option<Vec<TrackNamespace>>,
    namespace_subscriber_relay_ids: Option<Vec<&'static str>>,
}

impl StubRouteRegistry {
    pub(crate) fn new(publisher_lookup: PublisherLookup) -> Self {
        Self {
            publisher_lookup,
            publisher_lookup_gate: None,
            watched_namespace_calls: Mutex::new(Vec::new()),
            namespace_publisher_lookups: Mutex::new(Vec::new()),
            namespace_subscriber_calls: Mutex::new(Vec::new()),
            unregistered_track_publishers: Mutex::new(Vec::new()),
            migration_candidates: Mutex::default(),
            withdrawn: AtomicBool::new(false),
            withdrawal_fails: false,
            draining: AtomicBool::new(false),
            unreachable: AtomicBool::new(false),
            fail_first_lookup: false,
            failed_track_lookup: AtomicBool::new(false),
            namespace_routes: None,
            namespace_subscriber_relay_ids: None,
        }
    }

    pub(crate) fn holding_publisher_lookups(mut self, gate: Arc<tokio::sync::Barrier>) -> Self {
        self.publisher_lookup_gate = Some(gate);
        self
    }

    pub(crate) fn failing_first_lookup(mut self) -> Self {
        self.fail_first_lookup = true;
        self
    }

    pub(crate) fn with_namespace_subscribers(relay_ids: Vec<&'static str>) -> Self {
        Self {
            namespace_subscriber_relay_ids: Some(relay_ids),
            ..Self::new(PublisherLookup::MustNotBeCalled)
        }
    }

    pub(crate) fn with_namespace_routes(track_namespaces: &[&str]) -> Self {
        Self {
            namespace_routes: Some(
                track_namespaces
                    .iter()
                    .map(|namespace| ns(namespace))
                    .collect(),
            ),
            ..Self::new(PublisherLookup::MustNotBeCalled)
        }
    }

    pub(crate) fn with_remote_namespaces(
        track_namespaces: &[&str],
        relay_ids: Vec<&'static str>,
    ) -> Self {
        Self {
            publisher_lookup: PublisherLookup::Found {
                namespace_relay_ids: relay_ids,
                track_relay_ids: Vec::new(),
            },
            ..Self::with_namespace_routes(track_namespaces)
        }
    }

    pub(crate) fn with_migration_candidates(public_hosts: &[&str]) -> Self {
        Self {
            migration_candidates: public_hosts
                .iter()
                .map(|public_host| MigrationCandidate {
                    relay_id: public_host.to_string(),
                    public_host: public_host.to_string(),
                    client_sessions: 0,
                })
                .collect::<Vec<_>>()
                .into(),
            ..Self::new(PublisherLookup::MustNotBeCalled)
        }
    }

    pub(crate) fn unreachable(public_hosts: &[&str]) -> Self {
        let registry = Self::with_migration_candidates(public_hosts);
        registry.become_unreachable();
        registry
    }

    pub(crate) fn become_unreachable(&self) {
        self.unreachable.store(true, Ordering::SeqCst);
    }

    async fn reach(&self) {
        if self.unreachable.load(Ordering::SeqCst) {
            std::future::pending::<()>().await;
        }
    }

    pub(crate) fn failing_withdrawal(public_hosts: &[&str]) -> Self {
        Self {
            withdrawal_fails: true,
            ..Self::with_migration_candidates(public_hosts)
        }
    }

    /// The relay at `public_host` withdraws as a migration target.
    pub(crate) fn remove_migration_candidate(&self, public_host: &str) {
        self.migration_candidates
            .lock()
            .unwrap()
            .retain(|candidate| candidate.public_host != public_host);
    }

    pub(crate) fn watched_namespace_calls(&self) -> Vec<String> {
        self.watched_namespace_calls.lock().unwrap().clone()
    }

    pub(crate) fn namespace_subscriber_calls(&self) -> Vec<String> {
        self.namespace_subscriber_calls.lock().unwrap().clone()
    }

    pub(crate) fn namespace_publisher_lookups(&self) -> Vec<String> {
        self.namespace_publisher_lookups.lock().unwrap().clone()
    }

    pub(crate) fn unregistered_track_publishers(&self) -> Vec<TrackKey> {
        self.unregistered_track_publishers.lock().unwrap().clone()
    }

    pub(crate) fn is_withdrawn(&self) -> bool {
        self.withdrawn.load(Ordering::SeqCst)
    }

    pub(crate) fn is_draining(&self) -> bool {
        self.draining.load(Ordering::SeqCst)
    }

    async fn pass_publisher_lookup(&self) {
        if let Some(gate) = &self.publisher_lookup_gate {
            gate.wait().await;
        }
    }

    fn publisher_relay_ids(&self) -> anyhow::Result<(&[&'static str], &[&'static str])> {
        match &self.publisher_lookup {
            PublisherLookup::NotFound => Ok((&[], &[])),
            PublisherLookup::Found {
                namespace_relay_ids,
                track_relay_ids,
            } => Ok((namespace_relay_ids, track_relay_ids)),
            PublisherLookup::Fails => Err(anyhow::anyhow!("route registry down")),
            PublisherLookup::Panics => panic!("publisher lookup panicked"),
            PublisherLookup::MustNotBeCalled => {
                panic!("a relay requester must not be routed to another relay")
            }
        }
    }
}

#[async_trait]
impl RelayRouteRegistry for StubRouteRegistry {
    async fn find_active_namespace_publishers(
        &self,
        track_namespace: &TrackNamespace,
    ) -> anyhow::Result<Vec<RelayInfo>> {
        let (namespace_relay_ids, _) = self.publisher_relay_ids()?;
        let lookup = ns_path(track_namespace);
        let first = {
            let mut lookups = self.namespace_publisher_lookups.lock().unwrap();
            let first = !lookups.contains(&lookup);
            lookups.push(lookup);
            first
        };
        if self.fail_first_lookup && first {
            anyhow::bail!("route registry connection dropped");
        }
        self.pass_publisher_lookup().await;
        Ok(relays(namespace_relay_ids))
    }

    async fn find_active_track_publishers(
        &self,
        _track_key: &TrackKey,
    ) -> anyhow::Result<Vec<RelayInfo>> {
        let (_, track_relay_ids) = self.publisher_relay_ids()?;
        if self.fail_first_lookup && !self.failed_track_lookup.swap(true, Ordering::SeqCst) {
            anyhow::bail!("route registry connection dropped");
        }
        self.pass_publisher_lookup().await;
        Ok(relays(track_relay_ids))
    }

    async fn register(&self, route: Route<'_>) -> anyhow::Result<()> {
        match route {
            Route::Namespace(NamespaceRoute::Publisher(_)) => {
                unimplemented!("not used with the stub route registry")
            }
            Route::Namespace(NamespaceRoute::Subscriber(track_namespace_prefix)) => {
                assert!(
                    self.namespace_routes.is_some(),
                    "not used with the stub route registry"
                );
                self.namespace_subscriber_calls
                    .lock()
                    .unwrap()
                    .push(format!("register {}", ns_path(track_namespace_prefix)));
                Ok(())
            }
            Route::Track(_) => Ok(()),
            Route::Watched(track_namespace) => {
                self.watched_namespace_calls
                    .lock()
                    .unwrap()
                    .push(format!("register {}", ns_path(track_namespace)));
                Ok(())
            }
        }
    }

    async fn unregister(&self, route: Route<'_>) -> anyhow::Result<()> {
        match route {
            Route::Namespace(NamespaceRoute::Publisher(_)) => {
                unimplemented!("not used with the stub route registry")
            }
            Route::Namespace(NamespaceRoute::Subscriber(track_namespace_prefix)) => {
                self.namespace_subscriber_calls
                    .lock()
                    .unwrap()
                    .push(format!("unregister {}", ns_path(track_namespace_prefix)));
                Ok(())
            }
            Route::Track(track_key) => {
                self.unregistered_track_publishers
                    .lock()
                    .unwrap()
                    .push(track_key.clone());
                Ok(())
            }
            Route::Watched(track_namespace) => {
                self.watched_namespace_calls
                    .lock()
                    .unwrap()
                    .push(format!("unregister {}", ns_path(track_namespace)));
                Ok(())
            }
        }
    }

    async fn withdraw_as_migration_target(&self) -> anyhow::Result<()> {
        self.reach().await;
        anyhow::ensure!(!self.withdrawal_fails, "route registry down");
        self.withdrawn.store(true, Ordering::SeqCst);
        Ok(())
    }

    async fn mark_draining(&self) -> anyhow::Result<()> {
        self.draining.store(true, Ordering::SeqCst);
        self.reach().await;
        Ok(())
    }

    async fn find_migration_candidates(&self) -> anyhow::Result<Vec<MigrationCandidate>> {
        self.reach().await;
        Ok(self.migration_candidates.lock().unwrap().clone())
    }

    async fn find_namespace_publishers_by_prefix(
        &self,
        _track_namespace_prefix: &TrackNamespace,
    ) -> anyhow::Result<Vec<(TrackNamespace, Vec<RelayInfo>)>> {
        let namespaces = self
            .namespace_routes
            .clone()
            .expect("not used with the stub route registry");
        let relays = match &self.publisher_lookup {
            PublisherLookup::Found {
                namespace_relay_ids,
                ..
            } => relays(namespace_relay_ids),
            _ => Vec::new(),
        };
        Ok(namespaces
            .into_iter()
            .map(|track_namespace| (track_namespace, relays.clone()))
            .collect())
    }

    async fn find_namespace_subscribers(
        &self,
        _track_namespace: &TrackNamespace,
    ) -> anyhow::Result<Vec<RelayInfo>> {
        let Some(relay_ids) = &self.namespace_subscriber_relay_ids else {
            unimplemented!("not used with the stub route registry")
        };
        Ok(relays(relay_ids))
    }
}
