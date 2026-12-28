pub(crate) mod noop;
pub(crate) mod redis;

pub(crate) use noop::NoopRelayRouteRegistry;
pub(crate) use redis::RedisRelayRouteRegistry;

use async_trait::async_trait;

use crate::modules::{
    domain::track_key::{TrackKey, TrackNamespace},
    namespace_registry::routes::{NamespaceRoute, RouteChange},
};

#[derive(Clone, Copy, Debug)]
pub(crate) enum Route<'a> {
    Namespace(&'a NamespaceRoute),
    /// A track published with PUBLISH alone has no namespace route; other
    /// relays find it by its Full Track Name (draft-14 §8.4).
    Track(&'a TrackKey),
    Watched(&'a TrackNamespace),
}

impl Route<'_> {
    pub(crate) async fn change(
        self,
        route_registry: &dyn RelayRouteRegistry,
        change: RouteChange,
    ) -> anyhow::Result<()> {
        match change {
            RouteChange::Register => route_registry.register(self).await,
            RouteChange::Withdraw => {
                if let Err(error) = route_registry.unregister(self).await {
                    match self {
                        Self::Namespace(NamespaceRoute::Publisher(track_namespace)) => {
                            tracing::warn!(?error, %track_namespace, "failed to unregister namespace publisher route");
                        }
                        Self::Namespace(NamespaceRoute::Subscriber(track_namespace_prefix)) => {
                            tracing::warn!(?error, %track_namespace_prefix, "failed to unregister namespace subscriber route");
                        }
                        Self::Track(track_key) => {
                            tracing::warn!(
                                ?error,
                                track_namespace = %track_key.track_namespace,
                                track_name = %track_key.track_name,
                                "failed to unregister track route"
                            );
                        }
                        Self::Watched(track_namespace) => {
                            tracing::warn!(
                                error = ?error,
                                %track_namespace,
                                "failed to unregister the watched namespace"
                            );
                        }
                    }
                }
                Ok(())
            }
        }
    }
}

#[derive(Clone, Debug)]
pub(crate) struct RelayInfo {
    pub(crate) relay_id: String,
    pub(crate) host: String,
    pub(crate) port: u16,
}

/// An active relay other than this one that clients can reconnect to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct MigrationCandidate {
    pub(crate) relay_id: String,
    pub(crate) public_host: String,
    /// `usize::MAX` when the relay reported no parseable count.
    pub(crate) client_sessions: usize,
}

#[async_trait]
pub(crate) trait RelayRouteRegistry: Send + Sync {
    /// Keeps the other relays from naming this one in a GOAWAY. They go on
    /// finding what its clients publish, unlike after `mark_draining`.
    async fn withdraw_as_migration_target(&self) -> anyhow::Result<()>;
    async fn mark_draining(&self) -> anyhow::Result<()>;
    async fn find_migration_candidates(&self) -> anyhow::Result<Vec<MigrationCandidate>>;
    async fn register(&self, route: Route<'_>) -> anyhow::Result<()>;
    async fn unregister(&self, route: Route<'_>) -> anyhow::Result<()>;
    async fn find_active_namespace_publishers(
        &self,
        track_namespace: &TrackNamespace,
    ) -> anyhow::Result<Vec<RelayInfo>>;
    async fn find_active_track_publishers(
        &self,
        track_key: &TrackKey,
    ) -> anyhow::Result<Vec<RelayInfo>>;
    async fn find_namespace_publishers_by_prefix(
        &self,
        track_namespace_prefix: &TrackNamespace,
    ) -> anyhow::Result<Vec<(TrackNamespace, Vec<RelayInfo>)>>;
    async fn find_namespace_subscribers(
        &self,
        track_namespace: &TrackNamespace,
    ) -> anyhow::Result<Vec<RelayInfo>>;
}
