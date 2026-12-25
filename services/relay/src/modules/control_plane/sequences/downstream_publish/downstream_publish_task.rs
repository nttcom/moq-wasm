use std::sync::Arc;

use moqt::subscribe::RangeFilters;
use tokio::task::JoinHandle;
use tracing::Instrument;

use super::DownstreamPublish;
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
        forward: bool,
        range_filters: Arc<RangeFilters>,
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
                    .send(
                        &ctx,
                        subscriber_session_id,
                        forwarding,
                        forward,
                        range_filters,
                    )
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
