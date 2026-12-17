use async_trait::async_trait;

use super::{MigrationCandidate, RelayInfo, RelayRouteRegistry};
use crate::modules::domain::track_key::{TrackKey, TrackNamespace};

#[derive(Debug)]
pub(crate) struct NoopRelayRouteRegistry;

#[async_trait]
impl RelayRouteRegistry for NoopRelayRouteRegistry {
    async fn mark_draining(&self) -> anyhow::Result<()> {
        Ok(())
    }

    async fn find_migration_candidates(&self) -> anyhow::Result<Vec<MigrationCandidate>> {
        Ok(Vec::new())
    }

    async fn register_namespace_publisher(
        &self,
        _track_namespace: &TrackNamespace,
    ) -> anyhow::Result<()> {
        Ok(())
    }

    async fn register_namespace_subscriber(
        &self,
        _track_namespace_prefix: &TrackNamespace,
    ) -> anyhow::Result<()> {
        Ok(())
    }

    async fn find_active_namespace_publishers(
        &self,
        _track_namespace: &TrackNamespace,
    ) -> anyhow::Result<Vec<RelayInfo>> {
        Ok(Vec::new())
    }

    async fn register_track_publisher(&self, _track_key: &TrackKey) -> anyhow::Result<()> {
        Ok(())
    }

    async fn unregister_track_publisher(&self, _track_key: &TrackKey) -> anyhow::Result<()> {
        Ok(())
    }

    async fn find_active_track_publishers(
        &self,
        _track_key: &TrackKey,
    ) -> anyhow::Result<Vec<RelayInfo>> {
        Ok(Vec::new())
    }

    async fn register_watched_namespace(
        &self,
        _track_namespace: &TrackNamespace,
    ) -> anyhow::Result<()> {
        Ok(())
    }

    async fn unregister_watched_namespace(
        &self,
        _track_namespace: &TrackNamespace,
    ) -> anyhow::Result<()> {
        Ok(())
    }

    async fn find_namespace_publishers_by_prefix(
        &self,
        _track_namespace_prefix: &TrackNamespace,
    ) -> anyhow::Result<Vec<TrackNamespace>> {
        Ok(Vec::new())
    }

    async fn unregister_namespace_publisher(
        &self,
        _track_namespace: &TrackNamespace,
    ) -> anyhow::Result<()> {
        Ok(())
    }

    async fn unregister_namespace_subscriber(
        &self,
        _track_namespace_prefix: &TrackNamespace,
    ) -> anyhow::Result<()> {
        Ok(())
    }

    async fn find_namespace_subscribers(
        &self,
        _track_namespace: &TrackNamespace,
    ) -> anyhow::Result<Vec<RelayInfo>> {
        Ok(Vec::new())
    }
}
