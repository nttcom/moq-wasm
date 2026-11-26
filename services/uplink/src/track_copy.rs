use std::sync::Arc;

use anyhow::Result;
use moqt::{
    client::{GroupStartOptions, PublishTrackOptions, Session},
    object::Location,
    publish::OutgoingObject,
};
use tokio::task::JoinHandle;

use crate::location_keeper::LocationKeeper;

/// Copies one track from the source relay to the target relay, from the
/// start of its current group, each object at the location it has on the
/// source; ends when the source track ends.
pub(crate) struct TrackCopyTask {
    handle: JoinHandle<()>,
}

impl TrackCopyTask {
    pub(crate) fn run(
        source: Arc<Session>,
        target: Arc<Session>,
        namespace: Vec<String>,
        track: String,
    ) -> Self {
        let handle = tokio::spawn(async move {
            let track_namespace = namespace.join("/");
            match copy(&source, &target, &namespace, &track).await {
                Ok(()) => {
                    tracing::info!(%track_namespace, track_name = %track, "track copy ended")
                }
                Err(error) => {
                    tracing::warn!(%track_namespace, track_name = %track, ?error, "track copy failed")
                }
            }
        });
        Self { handle }
    }
}

impl Drop for TrackCopyTask {
    fn drop(&mut self) {
        self.handle.abort();
    }
}

async fn copy(source: &Session, target: &Session, namespace: &[String], track: &str) -> Result<()> {
    let subscription = source
        .subscribe_current_group(namespace, track, GroupStartOptions::default())
        .await?;
    target
        .publish_track(
            namespace,
            track,
            PublishTrackOptions {
                publish: true,
                ..PublishTrackOptions::default()
            },
        )
        .await?;
    let joined = namespace.join("/");
    let mut keeper = LocationKeeper::default();
    while let Some(object) = subscription.next().await? {
        if object.status.is_some() {
            continue;
        }
        let location = Location {
            group_id: object.group_id,
            object_id: object.object_id,
        };
        let Some(group) = keeper.place(location) else {
            tracing::debug!(
                track_namespace = %joined,
                track_name = track,
                group_id = location.group_id,
                object_id = location.object_id,
                "object skipped: its location cannot be kept"
            );
            continue;
        };
        target
            .origin()
            .write(
                &joined,
                track,
                OutgoingObject {
                    group,
                    extension_headers: object.extension_headers,
                    payload: object.payload,
                },
            )
            .await?;
    }
    Ok(())
}
