pub(crate) mod noop;
pub(crate) mod redis;

pub(crate) use noop::NoopRelayRouteRegistry;
pub(crate) use redis::RedisRelayRouteRegistry;

use async_trait::async_trait;

use crate::modules::domain::track_key::{TrackKey, TrackNamespace};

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
    async fn mark_draining(&self) -> anyhow::Result<()>;
    async fn find_migration_candidates(&self) -> anyhow::Result<Vec<MigrationCandidate>>;
    async fn register_namespace_publisher(
        &self,
        track_namespace: &TrackNamespace,
    ) -> anyhow::Result<()>;
    async fn register_namespace_subscriber(
        &self,
        track_namespace_prefix: &TrackNamespace,
    ) -> anyhow::Result<()>;
    async fn find_active_namespace_publishers(
        &self,
        track_namespace: &TrackNamespace,
    ) -> anyhow::Result<Vec<RelayInfo>>;
    /// A track published with PUBLISH alone has no namespace route; other
    /// relays find it by its Full Track Name (draft-14 §8.4).
    async fn register_track_publisher(&self, track_key: &TrackKey) -> anyhow::Result<()>;
    async fn unregister_track_publisher(&self, track_key: &TrackKey) -> anyhow::Result<()>;
    async fn find_active_track_publishers(
        &self,
        track_key: &TrackKey,
    ) -> anyhow::Result<Vec<RelayInfo>>;
    async fn register_watched_namespace(
        &self,
        track_namespace: &TrackNamespace,
    ) -> anyhow::Result<()>;
    async fn unregister_watched_namespace(
        &self,
        track_namespace: &TrackNamespace,
    ) -> anyhow::Result<()>;
    async fn find_namespace_publishers_by_prefix(
        &self,
        track_namespace_prefix: &TrackNamespace,
    ) -> anyhow::Result<Vec<TrackNamespace>>;
    async fn unregister_namespace_publisher(
        &self,
        track_namespace: &TrackNamespace,
    ) -> anyhow::Result<()>;
    async fn unregister_namespace_subscriber(
        &self,
        track_namespace_prefix: &TrackNamespace,
    ) -> anyhow::Result<()>;
    async fn find_namespace_subscribers(
        &self,
        track_namespace: &TrackNamespace,
    ) -> anyhow::Result<Vec<RelayInfo>>;
}
