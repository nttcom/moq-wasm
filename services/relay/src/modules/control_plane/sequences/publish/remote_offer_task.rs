use std::time::Duration;

use moqt::object::Location;
use tokio::task::JoinHandle;
use tracing::Instrument;

use crate::modules::{
    cascading::route_registry::RelayInfo,
    control_plane::{
        relay_context::RelayContext,
        sequences::{
            connect_relay,
            downstream_publish::{PublishOffer, downstream_publish_task::DownstreamPublishTask},
            drain_release::ReleaseUnwatchedPublishes,
        },
    },
    domain::{request_key::UpstreamRequestKey, track_key::TrackKey},
};

/// How long a publication waits for a remote relay to answer its forwarded
/// PUBLISH. A healthy one answers in one round trip.
const ANSWER_TIMEOUT: Duration = Duration::from_secs(3);

/// The forwarded PUBLISH one PUBLISH owes a remote relay that subscribed to the
/// track's namespace.
pub(super) struct RemoteOffer {
    /// The PUBLISH.
    pub(super) publisher: UpstreamRequestKey,
    pub(super) track_key: TrackKey,
    pub(super) relay: RelayInfo,
    pub(super) forward: bool,
    /// The track's Largest Object as the PUBLISH arrived.
    pub(super) largest: Option<Location>,
}

/// Dials the relay and offers it the track, off the publisher's session worker:
/// no PUBLISH waits for a dial, and no relay for the dial of another. The
/// publication does not end until the relay has answered, or `ANSWER_TIMEOUT`
/// after the dial.
pub(super) struct RemoteOfferTask {
    _join_handle: JoinHandle<()>,
}

impl RemoteOfferTask {
    pub(super) fn run(ctx: RelayContext, offer: RemoteOffer) -> Self {
        // Before the spawn: a draining relay releases a track nobody is offered.
        let pending = ctx
            .directory
            .begin_remote_offer(&offer.track_key, offer.publisher);
        let join_handle = tokio::spawn(
            async move {
                let Some(pending) = pending else {
                    return;
                };
                let session_id =
                    connect_relay(&ctx.inter_relay_connection_manager, &offer.relay).await;
                if let Some(session_id) = session_id {
                    tracing::debug!(
                        relay_id = %offer.relay.relay_id,
                        session_id = session_id.as_u64(),
                        "forwarding PUBLISH to remote relay"
                    );
                    let publish_task = DownstreamPublishTask::run(
                        ctx.clone(),
                        session_id,
                        offer.track_key.clone(),
                        PublishOffer::RemoteRelay {
                            publisher: offer.publisher,
                            forward: offer.forward,
                            largest: offer.largest,
                        },
                    );
                    // moqt puts no limit on the wait for a free stream, so a
                    // PUBLISH may never be answered; it goes on by itself.
                    let _ = tokio::time::timeout(ANSWER_TIMEOUT, publish_task.ended()).await;
                }
                drop(pending);
                let repository = ctx.forwarder.repository.lock().await;
                ReleaseUnwatchedPublishes::ask_publishers(
                    &ctx.directory,
                    &repository,
                    &offer.track_key,
                );
            }
            .in_current_span(),
        );
        Self {
            _join_handle: join_handle,
        }
    }
}
