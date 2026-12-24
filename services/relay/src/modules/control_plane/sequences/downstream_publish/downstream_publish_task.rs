use tokio::task::JoinHandle;
use tracing::Instrument;

use super::{DownstreamPublish, PublishOffer};
use crate::modules::{
    control_plane::relay_context::RelayContext,
    domain::{session_id::SessionId, track_key::TrackKey},
};

pub(crate) struct DownstreamPublishTask {
    _join_handle: JoinHandle<()>,
}

impl DownstreamPublishTask {
    pub(crate) fn run(
        ctx: RelayContext,
        subscriber_session_id: SessionId,
        track_key: TrackKey,
        offer: PublishOffer,
    ) -> Self {
        let join_handle = tokio::spawn(
            async move {
                match DownstreamPublish
                    .send(&ctx, subscriber_session_id, &track_key, offer)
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
        Self {
            _join_handle: join_handle,
        }
    }
}
