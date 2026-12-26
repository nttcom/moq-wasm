use std::sync::Arc;

use crate::modules::{
    cascading::{
        inter_relay_connection_manager::InterRelayConnectionManager,
        route_registry::{NoopRelayRouteRegistry, RelayRouteRegistry},
    },
    control_plane::{relay_context::RelayContext, session_workers::SessionWorkers},
    data_plane::cache::store::TrackCacheStore,
    directory::InMemoryLocalPubSubDirectory,
    domain::{session_id::SessionId, session_peer::SessionPeer},
    namespace_registry::NamespaceRegistry,
    session::session_repository::SessionRepository,
    test_support::{mock_session::session_repository, scripted_session::ScriptedPeer},
};

pub(crate) struct RunningSessionWorkers {
    _session_workers: SessionWorkers,
    pub(crate) repo: Arc<tokio::sync::Mutex<SessionRepository>>,
    pub(crate) local_pub_sub_directory: Arc<InMemoryLocalPubSubDirectory>,
    pub(crate) namespaces: Arc<NamespaceRegistry>,
    pub(crate) inter_relay_connection_manager: Arc<InterRelayConnectionManager>,
    pub(crate) cache_store: Arc<TrackCacheStore>,
    pub(crate) cache_store_references_without_workers: usize,
}

impl RunningSessionWorkers {
    pub(crate) fn start() -> Self {
        Self::start_with_route_registry(Arc::new(NoopRelayRouteRegistry))
    }

    pub(crate) fn start_with_route_registry(route_registry: Arc<dyn RelayRouteRegistry>) -> Self {
        let (repo, session_added_receiver) = session_repository();
        let repo = Arc::new(tokio::sync::Mutex::new(repo));
        let ctx = RelayContext::for_test_on(repo.clone(), route_registry);
        let session_workers = SessionWorkers::run(session_added_receiver, ctx.clone());
        let cache_store_references_without_workers = Arc::strong_count(&ctx.cache_store);
        Self {
            _session_workers: session_workers,
            repo,
            local_pub_sub_directory: ctx.directory,
            namespaces: ctx.namespaces,
            inter_relay_connection_manager: ctx.inter_relay_connection_manager,
            cache_store: ctx.cache_store,
            cache_store_references_without_workers,
        }
    }

    pub(crate) async fn connect(&self, session_id: SessionId) -> ScriptedPeer {
        let (new_session, peer) = ScriptedPeer::new_session(session_id);
        self.repo.lock().await.add(new_session);
        peer
    }

    pub(crate) async fn connect_relay(&self, session_id: SessionId) -> ScriptedPeer {
        let (mut new_session, peer) = ScriptedPeer::new_session(session_id);
        new_session.peer = SessionPeer::Relay;
        self.repo.lock().await.add(new_session);
        peer
    }
}
