use crate::modules::{
    control_plane::{
        relay_context::RelayContext,
        sequences::{session_peer, subscribe::pending_producer_task::subscribe_publishers},
        upstream_publisher_resolver::{ResolvedPublisher, UpstreamPublisher},
    },
    domain::{session_id::SessionId, session_peer::SessionPeer},
};

pub(crate) struct GoAway;

impl GoAway {
    /// draft-14 §3.5: an upstream relay that is going away will close its
    /// session. Before that happens, every track it feeds is offered to the
    /// other publishers the resolver knows (local client publishers and the
    /// relays still active in the route registry); a publisher that already
    /// feeds the track is left alone. A client sending GOAWAY only announces
    /// that it leaves; nothing is resolved for it.
    pub(crate) async fn handle(&self, ctx: &RelayContext, session_id: SessionId) {
        let RelayContext {
            directory: table,
            upstream_publisher_resolver,
            ..
        } = ctx;
        if session_peer(session_id, &ctx.forwarder).await == SessionPeer::Client {
            tracing::info!("client announced that it is leaving");
            return;
        }
        let fed_tracks = table.tracks_fed_by(session_id);
        tracing::info!(
            track_count = fed_tracks.len(),
            "upstream relay is going away; subscribing the other publishers of its tracks"
        );
        for entry in fed_tracks {
            let track_key = &entry.track_key;
            let feeding = table
                .entry_state(&entry)
                .map(|track| track.producers.keys().copied().collect::<Vec<_>>())
                .unwrap_or_default();
            let publishers: Vec<ResolvedPublisher> = upstream_publisher_resolver
                .resolve(
                    table,
                    &ctx.namespaces,
                    &track_key.track_namespace,
                    &track_key.track_name,
                    SessionPeer::Client,
                )
                .await
                .into_iter()
                .filter(|resolved| {
                    !matches!(resolved.publisher, UpstreamPublisher::Session(id) if feeding.contains(&id))
                })
                .collect();
            if publishers.is_empty() {
                tracing::warn!(track_namespace = %track_key.track_namespace, track_name = %track_key.track_name, "no other publisher for a track of the departing relay");
                continue;
            }
            tracing::debug!(
                track_namespace = %track_key.track_namespace,
                track_name = %track_key.track_name,
                publishers = publishers.len(),
                "subscribing other publishers"
            );
            subscribe_publishers(ctx, &entry, session_id, publishers, None);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{sync::Arc, time::Duration};

    use super::GoAway;
    use crate::modules::test_support::ns;
    use crate::modules::{
        auth::verified_token::VerifiedToken,
        control_plane::relay_context::RelayContext,
        directory::{InMemoryLocalPubSubDirectory, track::SubscriptionInitiator},
        domain::{session_id::SessionId, session_peer::SessionPeer},
        session::session_repository::NewSession,
        test_support::{
            directory_fixtures::{producer, track_key},
            mock_session::{
                RecordedControlMessages, detached_session_repository, mock_new_session,
                recorded_session_answering_subscribe,
            },
        },
    };

    const DEPARTING_RELAY: SessionId = 9;
    const OTHER_PUBLISHER: SessionId = 3;

    /// `DEPARTING_RELAY` with the given peer feeding `ns/track`, and client
    /// `OTHER_PUBLISHER` publishing the namespace and answering SUBSCRIBE.
    async fn context(departing_peer: SessionPeer) -> (RelayContext, RecordedControlMessages) {
        let mut repository = detached_session_repository();
        let (mut departing, _) = mock_new_session(DEPARTING_RELAY, VerifiedToken::full_access());
        departing.peer = departing_peer;
        repository.add(departing);
        let (other, recorded) =
            recorded_session_answering_subscribe(|| moqt::object::ContentExists::False);
        repository.add(NewSession {
            session_id: OTHER_PUBLISHER,
            session: other,
            session_span: tracing::Span::none(),
            peer: SessionPeer::Client,
            verified_token: VerifiedToken::full_access(),
        });
        let table = Arc::new(InMemoryLocalPubSubDirectory::new());
        table.register_upstream_subscription(
            track_key(),
            DEPARTING_RELAY,
            producer(SubscriptionInitiator::Subscriber),
        );
        let ctx = RelayContext {
            directory: table,
            ..RelayContext::for_test(Arc::new(tokio::sync::Mutex::new(repository)))
        };
        ctx.namespaces
            .state()
            .publish(OTHER_PUBLISHER, SessionPeer::Client, 0, &ns("ns"));
        (ctx, recorded)
    }

    async fn wait_for_unsubscribe(recorded: &RecordedControlMessages) -> bool {
        tokio::time::timeout(Duration::from_secs(1), async {
            while recorded.unsubscribed_request_ids().is_empty() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .is_ok()
    }

    #[tokio::test]
    async fn go_away_from_an_upstream_relay_subscribes_the_other_publishers_of_its_tracks() {
        // Arrange
        let (ctx, recorded) = context(SessionPeer::Relay).await;

        // Act
        GoAway.handle(&ctx, DEPARTING_RELAY).await;

        // Assert: the other publisher was subscribed; nobody watches the track,
        // so the join released that subscription again
        assert!(wait_for_unsubscribe(&recorded).await);
    }

    #[tokio::test]
    async fn go_away_from_a_client_resolves_nothing() {
        // Arrange
        let (ctx, recorded) = context(SessionPeer::Client).await;

        // Act
        GoAway.handle(&ctx, DEPARTING_RELAY).await;

        // Assert
        assert!(!wait_for_unsubscribe(&recorded).await);
    }
}
