use std::sync::Arc;

use anyhow::Result;
use moqt::client::{Announcement, Session};

use crate::{TRACKS, track_copy::TrackCopyTask};

/// One camera's namespace published on the target relay, with a copy of
/// each forwarded track.
pub(crate) struct CameraUplink {
    namespace: Vec<String>,
    announcement: Announcement,
    _copies: Vec<TrackCopyTask>,
}

impl CameraUplink {
    /// Fails when the target relay refuses the namespace.
    pub(crate) async fn start(
        source: Arc<Session>,
        target: Arc<Session>,
        namespace: Vec<String>,
    ) -> Result<Self> {
        let announcement = target.announce(&namespace).await?;
        let copies = TRACKS
            .iter()
            .map(|track| {
                TrackCopyTask::run(
                    source.clone(),
                    target.clone(),
                    namespace.clone(),
                    track.to_string(),
                )
            })
            .collect();
        tracing::info!(track_namespace = %namespace.join("/"), "camera forwarded");
        Ok(Self {
            namespace,
            announcement,
            _copies: copies,
        })
    }

    pub(crate) async fn stop(self) {
        let track_namespace = self.namespace.join("/");
        if let Err(error) = self.announcement.close().await {
            tracing::warn!(%track_namespace, ?error, "PUBLISH_NAMESPACE_DONE failed");
        }
        tracing::info!(%track_namespace, "camera no longer forwarded");
    }
}
