use std::sync::{
    Mutex,
    atomic::{AtomicBool, Ordering},
};

use async_trait::async_trait;

use crate::modules::{
    cascading::route_registry::{RelayInfo, RelayRouteRegistry},
    domain::track_key::{TrackKey, TrackNamespace},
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
    watched_namespace_calls: Mutex<Vec<String>>,
    namespace_publisher_lookups: Mutex<Vec<String>>,
    namespace_subscriber_calls: Mutex<Vec<String>>,
    unregistered_track_publishers: Mutex<Vec<TrackKey>>,
    migration_target: Option<String>,
    draining: AtomicBool,
    /// `mark_draining` and `find_migration_target` never return, as when
    /// Redis cannot be reached.
    unreachable: bool,
    /// The namespaces other relays publish; `None` leaves the namespace routes
    /// unused, so a call fails the test.
    namespace_routes: Option<Vec<TrackNamespace>>,
    /// The relays `find_namespace_subscribers` returns for any namespace;
    /// `None` makes it and `register_track_publisher` fail the test.
    namespace_subscriber_relay_ids: Option<Vec<&'static str>>,
}

impl StubRouteRegistry {
    pub(crate) fn new(publisher_lookup: PublisherLookup) -> Self {
        Self {
            publisher_lookup,
            watched_namespace_calls: Mutex::new(Vec::new()),
            namespace_publisher_lookups: Mutex::new(Vec::new()),
            namespace_subscriber_calls: Mutex::new(Vec::new()),
            unregistered_track_publishers: Mutex::new(Vec::new()),
            migration_target: None,
            draining: AtomicBool::new(false),
            unreachable: false,
            namespace_routes: None,
            namespace_subscriber_relay_ids: None,
        }
    }

    /// Clients of the relays `relay_ids` subscribe to every namespace.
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

    /// `track_namespaces` are published on the relays `relay_ids`.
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

    pub(crate) fn with_migration_target(migration_target: Option<&str>) -> Self {
        Self {
            migration_target: migration_target.map(str::to_string),
            ..Self::new(PublisherLookup::MustNotBeCalled)
        }
    }

    pub(crate) fn unreachable(migration_target: Option<&str>) -> Self {
        Self {
            unreachable: true,
            ..Self::with_migration_target(migration_target)
        }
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

    pub(crate) fn is_draining(&self) -> bool {
        self.draining.load(Ordering::SeqCst)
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
        self.namespace_publisher_lookups
            .lock()
            .unwrap()
            .push(ns_path(track_namespace));
        Ok(relays(namespace_relay_ids))
    }

    async fn find_active_track_publishers(
        &self,
        _track_key: &TrackKey,
    ) -> anyhow::Result<Vec<RelayInfo>> {
        let (_, track_relay_ids) = self.publisher_relay_ids()?;
        Ok(relays(track_relay_ids))
    }

    async fn register_track_publisher(&self, _track_key: &TrackKey) -> anyhow::Result<()> {
        Ok(())
    }

    async fn unregister_track_publisher(&self, track_key: &TrackKey) -> anyhow::Result<()> {
        self.unregistered_track_publishers
            .lock()
            .unwrap()
            .push(track_key.clone());
        Ok(())
    }

    async fn register_watched_namespace(
        &self,
        track_namespace: &TrackNamespace,
    ) -> anyhow::Result<()> {
        self.watched_namespace_calls
            .lock()
            .unwrap()
            .push(format!("register {}", ns_path(track_namespace)));
        Ok(())
    }

    async fn unregister_watched_namespace(
        &self,
        track_namespace: &TrackNamespace,
    ) -> anyhow::Result<()> {
        self.watched_namespace_calls
            .lock()
            .unwrap()
            .push(format!("unregister {}", ns_path(track_namespace)));
        Ok(())
    }

    async fn mark_draining(&self) -> anyhow::Result<()> {
        self.draining.store(true, Ordering::SeqCst);
        if self.unreachable {
            std::future::pending::<()>().await;
        }
        Ok(())
    }

    async fn find_migration_target(&self) -> anyhow::Result<Option<String>> {
        if self.unreachable {
            std::future::pending::<()>().await;
        }
        Ok(self.migration_target.clone())
    }

    async fn register_namespace_publisher(
        &self,
        _track_namespace: &TrackNamespace,
    ) -> anyhow::Result<()> {
        unimplemented!("not used with the stub route registry")
    }

    async fn register_namespace_subscriber(
        &self,
        track_namespace_prefix: &TrackNamespace,
    ) -> anyhow::Result<()> {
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

    async fn find_namespace_publishers_by_prefix(
        &self,
        _track_namespace_prefix: &TrackNamespace,
    ) -> anyhow::Result<Vec<TrackNamespace>> {
        Ok(self
            .namespace_routes
            .clone()
            .expect("not used with the stub route registry"))
    }

    async fn unregister_namespace_publisher(
        &self,
        _track_namespace: &TrackNamespace,
    ) -> anyhow::Result<()> {
        unimplemented!("not used with the stub route registry")
    }

    async fn unregister_namespace_subscriber(
        &self,
        track_namespace_prefix: &TrackNamespace,
    ) -> anyhow::Result<()> {
        self.namespace_subscriber_calls
            .lock()
            .unwrap()
            .push(format!("unregister {}", ns_path(track_namespace_prefix)));
        Ok(())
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
