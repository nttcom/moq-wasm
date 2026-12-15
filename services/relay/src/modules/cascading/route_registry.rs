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

#[async_trait]
pub(crate) trait RelayRouteRegistry: Send + Sync {
    /// Marks this relay as draining (draft-14 §3.5): other relays stop routing
    /// new subscriptions to it and no longer name it as a migration target.
    async fn mark_draining(&self) -> anyhow::Result<()>;
    /// The client-facing `host[:port]` of the other active relay with the
    /// fewest client sessions, `None` when no other relay is active.
    async fn find_migration_target(&self) -> anyhow::Result<Option<String>>;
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
    /// A relay watching a namespace (receiving one of its tracks for a client)
    /// is told about every publisher that later announces it, like a
    /// namespace subscriber.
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
    /// The other relays whose clients subscribe to the namespace or a prefix
    /// of it, or watch the namespace, each listed once.
    async fn find_namespace_subscribers(
        &self,
        track_namespace: &TrackNamespace,
    ) -> anyhow::Result<Vec<RelayInfo>>;
}
