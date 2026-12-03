use std::{sync::Arc, time::Duration};

use tokio::sync::mpsc;

use crate::{
    config::{CacheConfig, DiskCacheConfig},
    modules::{
        auth::token_verifier::TokenVerifier,
        cascading::{
            inter_relay_connection_manager::{InterRelayClientConfig, InterRelayConnectionManager},
            namespace_routes::NamespaceRoutes,
            route_registry::RelayRouteRegistry,
            watched_namespace_job::WatchedNamespaceJob,
            watched_namespace_routes::WatchedNamespaceRoutes,
        },
        control_plane::{
            control_message_forwarder::ControlMessageForwarder, relay_context::RelayContext,
            session_workers::SessionWorkers,
            upstream_publisher_resolver::UpstreamPublisherResolver,
        },
        data_plane::cache::{
            disk_cache::DiskCacheTask, eviction_job::spawn_cache_eviction_job,
            store::TrackCacheStore,
        },
        directory::InMemoryLocalPubSubDirectory,
        namespace_registry::NamespaceRegistry,
        observability::{
            stats_collector::{StatsCollector, StatsSources},
            stats_export_task::unix_millis_now,
        },
        session::session_repository::{SessionAdded, SessionRepository},
    },
};

pub(crate) struct DataPlaneConfig {
    pub(crate) cache: CacheConfig,
    /// `config.dir` must have gone through `prepare_directory`.
    pub(crate) disk_cache: Option<DiskCacheConfig>,
    pub(crate) fetch_fill_timeout: Duration,
}

pub(crate) struct RelayRuntime {
    ctx: RelayContext,
    _session_workers: SessionWorkers,
    _evict_job: tokio::task::JoinHandle<()>,
    _watched_namespace_job: WatchedNamespaceJob,
    _disk_cache: Option<DiskCacheTask>,
}

impl RelayRuntime {
    pub(crate) fn new(
        repo: Arc<tokio::sync::Mutex<SessionRepository>>,
        route_registry: Arc<dyn RelayRouteRegistry>,
        inter_relay_client: InterRelayClientConfig,
        token_verifier: Arc<dyn TokenVerifier>,
        data_plane: DataPlaneConfig,
        rendezvous_timeout: Duration,
        session_added_receiver: mpsc::UnboundedReceiver<SessionAdded>,
    ) -> Self {
        let disk_cache = data_plane.disk_cache.map(DiskCacheTask::run);
        let cache_store = Arc::new(TrackCacheStore::with_disk(
            disk_cache.as_ref().map(DiskCacheTask::handle),
        ));
        let inter_relay_connection_manager = Arc::new(InterRelayConnectionManager::new(
            repo.clone(),
            inter_relay_client,
        ));
        let upstream_publisher_resolver = Arc::new(UpstreamPublisherResolver::new(
            route_registry.clone(),
            inter_relay_connection_manager.clone(),
        ));
        let local_pub_sub_directory = Arc::new(InMemoryLocalPubSubDirectory::new());
        let namespaces = Arc::new(NamespaceRegistry::default());
        let watched_namespace_routes =
            Arc::new(WatchedNamespaceRoutes::new(route_registry.clone()));
        let watched_namespace_job = WatchedNamespaceJob::run(
            watched_namespace_routes.clone(),
            local_pub_sub_directory.clone(),
            namespaces.clone(),
        );
        let ctx = RelayContext {
            forwarder: ControlMessageForwarder { repository: repo },
            directory: local_pub_sub_directory,
            namespaces,
            namespace_routes: Arc::new(NamespaceRoutes::new(route_registry.clone())),
            watched_namespace_routes,
            upstream_publisher_resolver,
            cache_store,
            route_registry,
            inter_relay_connection_manager,
            token_verifier,
            fetch_fill_timeout: data_plane.fetch_fill_timeout,
            rendezvous_timeout,
        };
        let session_workers = SessionWorkers::run(session_added_receiver, ctx.clone());
        let evict_job = spawn_cache_eviction_job(ctx.cache_store.clone(), data_plane.cache);
        Self {
            ctx,
            _session_workers: session_workers,
            _evict_job: evict_job,
            _watched_namespace_job: watched_namespace_job,
            _disk_cache: disk_cache,
        }
    }

    #[cfg(test)]
    pub(crate) fn cache_store(&self) -> &Arc<TrackCacheStore> {
        &self.ctx.cache_store
    }

    pub(crate) fn begin_draining(&self) {
        self.ctx.directory.begin_draining(unix_millis_now());
    }

    pub(crate) fn stats_collector(&self, relay_id: String) -> StatsCollector {
        StatsCollector::new(
            relay_id,
            StatsSources {
                repo: self.ctx.forwarder.repository.clone(),
                directory: self.ctx.directory.clone(),
                cache_store: self.ctx.cache_store.clone(),
                inter_relay_connection_manager: self.ctx.inter_relay_connection_manager.clone(),
            },
        )
    }
}
