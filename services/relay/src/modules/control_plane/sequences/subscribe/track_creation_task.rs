use tokio::task::JoinHandle;
use tracing::Instrument;

use super::pending_producer_task::subscribe_publishers;
#[cfg(test)]
use crate::modules::test_support::track_steps::TrackStep;
use crate::modules::{
    control_plane::relay_context::RelayContext,
    directory::{
        TrackEntry,
        publisher_search::{AttemptId, CreationFailure},
    },
    domain::{session_id::SessionId, session_peer::SessionPeer},
};

pub(crate) struct TrackCreationTask {
    _join_handle: JoinHandle<()>,
}

struct Creation<'a> {
    ctx: &'a RelayContext,
    entry: &'a TrackEntry,
    attempt: AttemptId,
}

impl Drop for Creation<'_> {
    fn drop(&mut self) {
        let failure = std::thread::panicking().then(|| {
            tracing::error!(
                track_namespace = %self.entry.track_key.track_namespace,
                track_name = %self.entry.track_key.track_name,
                "Publisher lookup panicked"
            );
            CreationFailure::lookup_failed()
        });
        if self
            .ctx
            .directory
            .pending_producer_ended(self.entry, failure, self.attempt)
        {
            self.ctx.cache_store.publisher_left(&self.entry.track_key);
        }
    }
}

impl TrackCreationTask {
    pub(crate) fn run(
        ctx: RelayContext,
        session_id: SessionId,
        requester: SessionPeer,
        entry: TrackEntry,
        attempt: AttemptId,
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
                let _creation = Creation {
                    ctx: &ctx,
                    entry: &entry,
                    attempt,
                };
                let track_key = &entry.track_key;
                if requester == SessionPeer::Client {
                    ctx.namespace_routes.watch(&track_key.track_namespace).await;
                }
                #[cfg(test)]
                ctx.directory.steps.before(TrackStep::Resolve).await;
                let mut publishers = ctx
                    .upstream_publisher_resolver
                    .resolve(&ctx.directory, &ctx.namespaces, track_key, requester)
                    .await;
                #[cfg(test)]
                ctx.directory.steps.before(TrackStep::Dispatch).await;
                publishers.retain(|resolved| {
                    ctx.directory
                        .may_try(&entry, &resolved.publisher.id(), requester)
                });
                // A relay asks local publishers only, so a client that joins
                // its creation may still find one.
                if publishers.is_empty() && requester == SessionPeer::Client {
                    ctx.directory.found_no_publisher(&entry);
                }
                subscribe_publishers(&ctx, &entry, session_id, publishers, new_group_request);
            }
            .instrument(span),
        );
        Self {
            _join_handle: join_handle,
        }
    }
}
