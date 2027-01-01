use tokio::task::JoinHandle;
use tracing::Instrument;

use super::{DownstreamPublish, PublishOffer};
use crate::modules::{
    control_plane::relay_context::RelayContext,
    domain::{session_id::SessionId, track_key::TrackKey},
};

pub(crate) struct DownstreamPublishTask {
    join_handle: JoinHandle<()>,
}

impl DownstreamPublishTask {
    pub(crate) fn run(
        ctx: RelayContext,
        subscriber_session_id: SessionId,
        track_key: TrackKey,
        offer: PublishOffer,
    ) -> Self {
        // Before the spawn, so that the offer counts as soon as the caller
        // goes on: a draining relay releases a track nobody is offered.
        let forwarding = ctx
            .directory
            .begin_forwarded_publish(&track_key, subscriber_session_id);
        let join_handle = tokio::spawn(
            async move {
                let Some(forwarding) = forwarding else {
                    return;
                };
                match DownstreamPublish
                    .send(&ctx, subscriber_session_id, forwarding, offer)
                    .await
                {
                    Ok(()) => tracing::debug!(
                        subscriber_session_id = %subscriber_session_id,
                        track_namespace = %track_key.track_namespace,
                        track_name = %track_key.track_name,
                        "forwarded PUBLISH answered"
                    ),
                    Err(error) => tracing::warn!(
                        %error,
                        subscriber_session_id = %subscriber_session_id,
                        track_namespace = %track_key.track_namespace,
                        track_name = %track_key.track_name,
                        "forwarded PUBLISH failed"
                    ),
                }
            }
            .in_current_span(),
        );
        Self { join_handle }
    }

    /// Returns once the subscriber answered the PUBLISH, or it was not sent.
    pub(crate) async fn ended(self) {
        // An error means the task panicked, which the panic hook reported.
        let _ = self.join_handle.await;
    }
}
