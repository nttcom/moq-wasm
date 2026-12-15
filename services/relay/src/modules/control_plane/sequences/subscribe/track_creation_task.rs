use tokio::task::JoinHandle;
use tracing::Instrument;

use super::pending_producer_task::subscribe_publishers;
use crate::modules::{
    control_plane::relay_context::RelayContext,
    directory::{TrackEntry, track::CreationFailure},
    domain::{publisher_match::PublisherMatch, session_id::SessionId, session_peer::SessionPeer},
};

/// Creates a track whose creation a SUBSCRIBE started
/// (`TrackLookup::Started`): resolves its publishers, sends each a SUBSCRIBE
/// in a `PendingProducerTask`, then ends the creator's pending producer.
/// With no publisher found, the creation fails unless a producer feeds the
/// track or another upstream SUBSCRIBE for it is in flight.
///
/// It runs to its end whatever becomes of the SUBSCRIBE that started it:
/// every subscriber of the track waits for the creation, and it holds one
/// of the track's pending producers until it ends.
pub(super) struct TrackCreationTask {
    _join_handle: JoinHandle<()>,
}

/// End the creator's pending producer even if the resolver unwinds.
/// Otherwise every subscriber sharing this creation waits indefinitely.
struct Creation<'a> {
    ctx: &'a RelayContext,
    entry: &'a TrackEntry,
    failure: Option<CreationFailure>,
}

impl Drop for Creation<'_> {
    fn drop(&mut self) {
        let failure = if std::thread::panicking() {
            tracing::error!(
                track_namespace = %self.entry.track_key.track_namespace,
                track_name = %self.entry.track_key.track_name,
                "Publisher lookup panicked"
            );
            Some(CreationFailure::lookup_failed())
        } else {
            self.failure.take()
        };
        if self
            .ctx
            .directory
            .pending_producer_ended(self.entry, failure, PublisherMatch::Exact)
        {
            self.ctx.cache_store.publisher_left(&self.entry.track_key);
        }
    }
}

impl TrackCreationTask {
    pub(super) fn run(
        ctx: RelayContext,
        session_id: SessionId,
        requester: SessionPeer,
        entry: TrackEntry,
        new_group_request: Option<u64>,
    ) -> Self {
        let span = tracing::debug_span!(
            "relay.sequence.subscribe.create_upstream_subscription",
            session_id = %session_id,
            track_namespace = %entry.track_key.track_namespace,
            track_name = %entry.track_key.track_name
        );
        let join_handle = tokio::spawn(
            async move {
                let mut creation = Creation {
                    ctx: &ctx,
                    entry: &entry,
                    failure: None,
                };
                let track_key = &entry.track_key;
                if requester == SessionPeer::Client {
                    ctx.watched_namespace_routes
                        .watch(&track_key.track_namespace, &ctx.namespaces)
                        .await;
                }
                let publishers = ctx
                    .upstream_publisher_resolver
                    .resolve(
                        &ctx.directory,
                        &ctx.namespaces,
                        &track_key.track_namespace,
                        &track_key.track_name,
                        requester,
                    )
                    .await;
                creation.failure = publishers
                    .is_empty()
                    .then(CreationFailure::publisher_not_found);
                subscribe_publishers(&ctx, &entry, session_id, publishers, new_group_request);
            }
            .instrument(span),
        );
        Self {
            _join_handle: join_handle,
        }
    }
}
