use async_trait::async_trait;

use super::{MigrationCandidate, RelayInfo, RelayRouteRegistry, Route};
use crate::modules::domain::track_key::{TrackKey, TrackNamespace};

#[derive(Debug)]
pub(crate) struct NoopRelayRouteRegistry;

#[async_trait]
impl RelayRouteRegistry for NoopRelayRouteRegistry {
    async fn withdraw_as_migration_target(&self) -> anyhow::Result<()> {
        Ok(())
    }

    async fn mark_draining(&self) -> anyhow::Result<()> {
        Ok(())
    }

    async fn find_migration_candidates(&self) -> anyhow::Result<Vec<MigrationCandidate>> {
        Ok(Vec::new())
    }

    async fn register(&self, _route: Route<'_>) -> anyhow::Result<()> {
        Ok(())
    }

    async fn unregister(&self, _route: Route<'_>) -> anyhow::Result<()> {
        Ok(())
    }

    async fn find_active_namespace_publishers(
        &self,
        _track_namespace: &TrackNamespace,
    ) -> anyhow::Result<Vec<RelayInfo>> {
        Ok(Vec::new())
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
    ) -> anyhow::Result<Vec<(TrackNamespace, Vec<RelayInfo>)>> {
        Ok(Vec::new())
    }

    async fn find_namespace_subscribers(
        &self,
        _track_namespace: &TrackNamespace,
    ) -> anyhow::Result<Vec<RelayInfo>> {
        Ok(Vec::new())
    }
}
