//! A relay SUBSCRIBE at a track that only other relays feed, while this relay
//! has a client publisher of its own.

use std::sync::Arc;

use moqt::{RequestErrorCode, object::ContentExists};
use tokio::sync::Notify;

use super::{
    pending_producer_task::{PATIENCE, subscribe_publishers},
    *,
};
use crate::modules::{
    auth::verified_token::VerifiedToken,
    cascading::route_registry::RelayInfo,
    control_plane::{
        lost_track_lookup_job::LostTrackLookupJob,
        upstream_publisher_resolver::{ResolvedPublisher, UpstreamPublisher},
    },
    directory::track::{ProducerState, SubscriptionInitiator},
    domain::publisher_match::PublisherMatch,
    domain::request_key::{DownstreamRequestKey, UpstreamRequestKey},
    session::{Session, session_repository::NewSession},
    test_support::{
        directory_fixtures::{
            active_upstream, delivery_control, downstream_subscription, producer_with,
            register_downstream, track_key,
        },
        mock_session::{
            MockSubscribeHandler, RecordedControlMessages, add_recorded_relay_session,
            detached_session_repository, mock_session_never_answering_subscribe,
            recorded_session_answering_subscribe, recorded_session_answering_subscribe_after,
            recorded_session_refusing_subscribe, recorded_session_refusing_subscribe_after,
            wait_until,
        },
        ns,
        steps::settle,
        within,
    },
};

const CLIENT_PUBLISHER: SessionId = SessionId::new(1);
const CLIENT_VIEWER: SessionId = SessionId::new(2);
const RELAY_PRODUCER: SessionId = SessionId::new(7);
const RELAY_SUBSCRIBER: SessionId = SessionId::new(9);
const OTHER_RELAY_SUBSCRIBER: SessionId = SessionId::new(10);

async fn add_client_session(ctx: &RelayContext, session_id: SessionId, session: Box<dyn Session>) {
    ctx.forwarder.repository.lock().await.add(NewSession {
        session_id,
        session,
        session_span: tracing::Span::none(),
        peer: SessionPeer::Client,
        verified_token: VerifiedToken::full_access(),
    });
}

/// A relay whose client viewer is fed only by another relay, with
/// `publisher` as a client that announced the namespace and feeds nothing yet.
async fn relay_fed_track(publisher: Option<Box<dyn Session>>) -> RelayContext {
    let ctx = RelayContext::for_test(Arc::new(tokio::sync::Mutex::new(
        detached_session_repository(),
    )));
    if let Some(session) = publisher {
        add_client_session(&ctx, CLIENT_PUBLISHER, session).await;
        ctx.namespaces.state().publish(
            UpstreamRequestKey::new(CLIENT_PUBLISHER, 0),
            SessionPeer::Client,
            &ns("ns"),
        );
    }
    for session_id in [RELAY_SUBSCRIBER, OTHER_RELAY_SUBSCRIBER] {
        add_recorded_relay_session(&ctx.forwarder.repository, session_id).await;
    }
    ctx.directory.register_upstream_subscription(
        track_key(),
        RELAY_PRODUCER,
        producer_with(ProducerState {
            peer: SessionPeer::Relay,
            ..active_upstream(SubscriptionInitiator::Subscriber)
        }),
    );
    register_downstream(
        &ctx.directory,
        CLIENT_VIEWER,
        0,
        SessionPeer::Client,
        downstream_subscription(track_key(), None),
        delivery_control(true),
    )
    .unwrap();
    ctx
}

async fn finish(ctx: &RelayContext, session_id: SessionId, mut step: SubscribeStep) {
    while let SubscribeStep::Waiting(pending, wait) = step {
        let end = within(wait.run()).await;
        step = Subscribe.resume(ctx, session_id, pending, end).await;
    }
}

async fn serve(ctx: &RelayContext, session_id: SessionId) -> MockSubscribeHandler {
    let handler = MockSubscribeHandler::default();
    let step = Subscribe
        .begin(ctx, session_id, Box::new(handler.clone()))
        .await;
    finish(ctx, session_id, step).await;
    handler
}

/// As `serve`, for waits that outlast the deadline of `within`.
async fn serve_however_long(ctx: &RelayContext, session_id: SessionId) -> MockSubscribeHandler {
    let handler = MockSubscribeHandler::default();
    let mut step = Subscribe
        .begin(ctx, session_id, Box::new(handler.clone()))
        .await;
    while let SubscribeStep::Waiting(pending, wait) = step {
        let end = wait.run().await;
        step = Subscribe.resume(ctx, session_id, pending, end).await;
    }
    handler
}

fn answers(handler: &MockSubscribeHandler) -> (usize, Vec<RequestErrorCode>) {
    (
        handler.subscribe_oks.lock().unwrap().len(),
        handler.subscribe_errors.lock().unwrap().clone(),
    )
}

fn answering_publisher() -> (Box<dyn Session>, RecordedControlMessages) {
    recorded_session_answering_subscribe(|| ContentExists::False)
}

#[tokio::test]
async fn a_relay_subscribe_is_accepted_once_the_relays_own_publisher_answers() {
    // Arrange
    let (publisher, recorded) = answering_publisher();
    let ctx = relay_fed_track(Some(publisher)).await;

    // Act
    let handler = serve(&ctx, RELAY_SUBSCRIBER).await;

    // Assert
    assert_eq!(recorded.subscribed_track_names(), vec!["track"]);
    assert_eq!(answers(&handler), (1, vec![]));
}

#[tokio::test]
async fn a_relay_subscribe_the_relays_own_publisher_refuses_is_never_accepted() {
    // Arrange
    let (publisher, _) = recorded_session_refusing_subscribe(RequestErrorCode::Unauthorized);
    let ctx = relay_fed_track(Some(publisher)).await;

    // Act
    let handler = serve(&ctx, RELAY_SUBSCRIBER).await;

    // Assert
    assert_eq!(answers(&handler), (0, vec![RequestErrorCode::Unauthorized]));
}

#[tokio::test]
async fn a_relay_subscribe_without_a_publisher_of_the_relays_own_is_refused() {
    // Arrange
    let ctx = relay_fed_track(None).await;

    // Act
    let handler = serve(&ctx, RELAY_SUBSCRIBER).await;

    // Assert
    assert_eq!(
        answers(&handler),
        (0, vec![RequestErrorCode::TrackDoesNotExist])
    );
}

#[tokio::test(start_paused = true)]
async fn a_refused_relay_subscribe_unsubscribes_the_client_publisher_that_joined_meanwhile() {
    // Arrange: a relay PUBLISH feeds the track, no client views it, and a client
    // publisher is subscribed for the waiting relay only after its lookup failed
    let ctx = relay_fed_track(None).await;
    ctx.directory.register_published_subscription(
        track_key(),
        RELAY_PRODUCER,
        producer_with(ProducerState {
            peer: SessionPeer::Relay,
            ..active_upstream(SubscriptionInitiator::Publisher)
        }),
    );
    ctx.directory
        .remove_downstream_subscription(DownstreamRequestKey::new(CLIENT_VIEWER, 0));
    let handler = MockSubscribeHandler::default();
    let step = Subscribe
        .begin(&ctx, RELAY_SUBSCRIBER, Box::new(handler.clone()))
        .await;
    let SubscribeStep::Waiting(pending, wait) = step else {
        panic!("the relay SUBSCRIBE did not wait");
    };
    let end = within(wait.run()).await;
    assert!(matches!(end, WaitEnd::Failed(_)));
    let (publisher, recorded) = answering_publisher();
    add_client_session(&ctx, CLIENT_PUBLISHER, publisher).await;
    let entry = ctx.directory.track_entry(&track_key()).unwrap();
    subscribe_publishers(
        &ctx,
        &entry,
        RELAY_SUBSCRIBER,
        vec![ResolvedPublisher::new(
            UpstreamPublisher::Session(CLIENT_PUBLISHER),
            PublisherMatch::Exact,
        )],
        None,
    );
    settle().await;
    assert!(
        ctx.directory
            .track_state(&track_key())
            .unwrap()
            .has_client_producer()
    );

    // Act
    Subscribe.resume(&ctx, RELAY_SUBSCRIBER, pending, end).await;
    settle().await;

    // Assert
    assert_eq!(
        answers(&handler),
        (0, vec![RequestErrorCode::TrackDoesNotExist])
    );
    assert_eq!(recorded.unsubscribed_request_ids().len(), 1);
    assert!(
        !ctx.directory
            .track_state(&track_key())
            .unwrap()
            .has_client_producer()
    );
}

#[tokio::test]
async fn a_second_relay_subscribe_during_the_lookup_waits_for_it_too() {
    // Arrange: the publisher holds its answer
    let gate = Arc::new(Notify::new());
    let (publisher, recorded) = recorded_session_answering_subscribe_after(gate.clone());
    let ctx = relay_fed_track(Some(publisher)).await;
    let first = MockSubscribeHandler::default();
    let second = MockSubscribeHandler::default();
    let first_step = Subscribe
        .begin(&ctx, RELAY_SUBSCRIBER, Box::new(first.clone()))
        .await;
    let second_step = Subscribe
        .begin(&ctx, OTHER_RELAY_SUBSCRIBER, Box::new(second.clone()))
        .await;
    assert!(matches!(second_step, SubscribeStep::Waiting(..)));

    // Act
    gate.notify_one();
    finish(&ctx, RELAY_SUBSCRIBER, first_step).await;
    finish(&ctx, OTHER_RELAY_SUBSCRIBER, second_step).await;

    // Assert: one upstream SUBSCRIBE served both
    assert_eq!(recorded.subscribed_track_names().len(), 1);
    assert_eq!(answers(&first), (1, vec![]));
    assert_eq!(answers(&second), (1, vec![]));
}

#[tokio::test]
async fn a_relay_subscribe_outlives_the_relay_producer_leaving_during_its_wait() {
    // Arrange
    let gate = Arc::new(Notify::new());
    let (publisher, _) = recorded_session_answering_subscribe_after(gate.clone());
    let ctx = relay_fed_track(Some(publisher)).await;
    let handler = MockSubscribeHandler::default();
    let step = Subscribe
        .begin(&ctx, RELAY_SUBSCRIBER, Box::new(handler.clone()))
        .await;
    assert!(matches!(step, SubscribeStep::Waiting(..)));

    // Act
    ctx.directory.remove_session(RELAY_PRODUCER);
    gate.notify_one();
    finish(&ctx, RELAY_SUBSCRIBER, step).await;

    // Assert
    assert_eq!(answers(&handler), (1, vec![]));
}

#[tokio::test]
async fn a_relay_subscribe_does_not_wait_for_a_subscribe_pending_at_another_relay() {
    // Arrange: the relay's SUBSCRIBE to another relay is never answered
    const OTHER_RELAY: SessionId = SessionId::new(8);
    let ctx = relay_fed_track(None).await;
    ctx.forwarder.repository.lock().await.add(NewSession {
        session_id: OTHER_RELAY,
        session: mock_session_never_answering_subscribe(),
        session_span: tracing::Span::none(),
        peer: SessionPeer::Relay,
        verified_token: VerifiedToken::full_access(),
    });
    ctx.inter_relay_connection_manager
        .record_dialed("other", OTHER_RELAY);
    let entry = ctx.directory.track_entry(&track_key()).unwrap();
    subscribe_publishers(
        &ctx,
        &entry,
        RELAY_SUBSCRIBER,
        vec![ResolvedPublisher::new(
            UpstreamPublisher::Relay(RelayInfo {
                relay_id: "other".to_string(),
                host: "other".to_string(),
                port: 0,
            }),
            PublisherMatch::Exact,
        )],
        None,
    );

    // Act
    let handler = serve(&ctx, RELAY_SUBSCRIBER).await;

    // Assert
    assert_eq!(
        answers(&handler),
        (0, vec![RequestErrorCode::TrackDoesNotExist])
    );
}

#[tokio::test(start_paused = true)]
async fn a_relay_is_not_accepted_once_the_client_producer_it_waited_for_left() {
    // Arrange: a SUBSCRIBE to another relay is pending all along
    const OTHER_RELAY: SessionId = SessionId::new(8);
    let gate = Arc::new(Notify::new());
    let (publisher, _) = recorded_session_answering_subscribe_after(gate.clone());
    let ctx = relay_fed_track(Some(publisher)).await;
    ctx.forwarder.repository.lock().await.add(NewSession {
        session_id: OTHER_RELAY,
        session: mock_session_never_answering_subscribe(),
        session_span: tracing::Span::none(),
        peer: SessionPeer::Relay,
        verified_token: VerifiedToken::full_access(),
    });
    ctx.inter_relay_connection_manager
        .record_dialed("other", OTHER_RELAY);
    let entry = ctx.directory.track_entry(&track_key()).unwrap();
    subscribe_publishers(
        &ctx,
        &entry,
        RELAY_SUBSCRIBER,
        vec![ResolvedPublisher::new(
            UpstreamPublisher::Relay(RelayInfo {
                relay_id: "other".to_string(),
                host: "other".to_string(),
                port: 0,
            }),
            PublisherMatch::Exact,
        )],
        None,
    );
    let handler = MockSubscribeHandler::default();
    let SubscribeStep::Waiting(pending, wait) = Subscribe
        .begin(&ctx, RELAY_SUBSCRIBER, Box::new(handler.clone()))
        .await
    else {
        panic!("the relay's SUBSCRIBE should wait for a client producer");
    };
    gate.notify_one();
    let end = within(wait.run()).await;

    // Act: the client publisher leaves before the SUBSCRIBE resumes
    ctx.namespaces.state().remove_session(CLIENT_PUBLISHER);
    ctx.directory.remove_session(CLIENT_PUBLISHER);
    let step = Subscribe.resume(&ctx, RELAY_SUBSCRIBER, pending, end).await;
    finish(&ctx, RELAY_SUBSCRIBER, step).await;

    // Assert
    assert_eq!(
        answers(&handler),
        (0, vec![RequestErrorCode::TrackDoesNotExist])
    );
}

#[tokio::test]
async fn a_lookup_for_a_relay_leaves_the_viewers_lost_publisher_to_be_looked_up_again() {
    // Arrange: the relay producer is lost while the relay's own publishers are
    // resolved for another relay, and there are none
    let ctx = relay_fed_track(None).await;
    let mut lost_tracks = ctx.directory.lost_tracks();
    let handler = MockSubscribeHandler::default();
    let step = Subscribe
        .begin(&ctx, RELAY_SUBSCRIBER, Box::new(handler.clone()))
        .await;

    // Act
    ctx.directory.remove_session(RELAY_PRODUCER);
    let lost = within(lost_tracks.recv())
        .await
        .expect("the client viewer's track is kept for a lookup at other relays");
    // The lookup, which the relay waits for too, finds nobody.
    ctx.directory
        .pending_producer_ended(&lost.entry, None, lost.attempt);
    finish(&ctx, RELAY_SUBSCRIBER, step).await;

    // Assert
    assert_eq!(lost.requester, SessionPeer::Client);
    assert_eq!(
        answers(&handler),
        (0, vec![RequestErrorCode::TrackDoesNotExist])
    );
}

/// A publisher that records its SUBSCRIBEs and leaves them unanswered.
fn silent_publisher() -> (Box<dyn Session>, RecordedControlMessages) {
    recorded_session_answering_subscribe_after(Arc::default())
}

#[tokio::test(start_paused = true)]
async fn a_relay_subscribe_waits_until_the_silent_publisher_times_out() {
    // Arrange: moqt gives the SUBSCRIBE up after 10 s
    let timeout = Arc::new(Notify::new());
    let (publisher, silent) =
        recorded_session_refusing_subscribe_after(timeout.clone(), RequestErrorCode::Timeout);
    let ctx = relay_fed_track(Some(publisher)).await;
    let _job = LostTrackLookupJob::run(ctx.clone());
    let first = tokio::spawn({
        let ctx = ctx.clone();
        async move { serve_however_long(&ctx, RELAY_SUBSCRIBER).await }
    });
    tokio::time::sleep(PATIENCE * 2).await;
    let second = tokio::spawn({
        let ctx = ctx.clone();
        async move { serve_however_long(&ctx, OTHER_RELAY_SUBSCRIBER).await }
    });
    tokio::time::sleep(PATIENCE * 2).await;
    let refused_early = first.is_finished() || second.is_finished();

    // Act
    timeout.notify_one();

    // Assert: neither was refused early, and the lookups asked nobody twice
    assert!(!refused_early);
    for handler in [first, second] {
        let handler = within(handler).await.unwrap();
        assert_eq!(answers(&handler), (0, vec![RequestErrorCode::Timeout]));
    }
    assert_eq!(silent.subscribed_track_names(), ["track"]);
}

#[tokio::test(start_paused = true)]
async fn a_waiting_relay_is_served_by_a_local_publisher_that_appeared_meanwhile() {
    // Arrange: the second publisher appears after the silent one was asked
    let (publisher, silent) = silent_publisher();
    let ctx = relay_fed_track(Some(publisher)).await;
    let _job = LostTrackLookupJob::run(ctx.clone());
    let handler = MockSubscribeHandler::default();
    let step = Subscribe
        .begin(&ctx, RELAY_SUBSCRIBER, Box::new(handler.clone()))
        .await;
    wait_until(|| !silent.subscribed_track_names().is_empty())
        .await
        .expect("the silent publisher should be asked");
    const SECOND_PUBLISHER: SessionId = SessionId::new(3);
    let (session, _) = answering_publisher();
    add_client_session(&ctx, SECOND_PUBLISHER, session).await;
    ctx.namespaces.state().publish(
        UpstreamRequestKey::new(SECOND_PUBLISHER, 0),
        SessionPeer::Client,
        &ns("ns"),
    );

    // Act
    finish(&ctx, RELAY_SUBSCRIBER, step).await;

    // Assert
    assert_eq!(answers(&handler), (1, vec![]));
    assert_eq!(silent.subscribed_track_names(), ["track"]);
}

#[tokio::test(start_paused = true)]
async fn a_relays_rendezvous_subscribe_is_held_while_only_another_relay_is_asked() {
    // Arrange: track is fed only by RELAY_PRODUCER, and an upstream SUBSCRIBE to OTHER_RELAY
    // is pending (no client producer exists)
    const OTHER_RELAY: SessionId = SessionId::new(8);
    let ctx = relay_fed_track(None).await;
    ctx.forwarder.repository.lock().await.add(NewSession {
        session_id: OTHER_RELAY,
        session: mock_session_never_answering_subscribe(),
        session_span: tracing::Span::none(),
        peer: SessionPeer::Relay,
        verified_token: VerifiedToken::full_access(),
    });
    ctx.inter_relay_connection_manager
        .record_dialed("other", OTHER_RELAY);
    let entry = ctx.directory.track_entry(&track_key()).unwrap();
    subscribe_publishers(
        &ctx,
        &entry,
        RELAY_SUBSCRIBER,
        vec![ResolvedPublisher::new(
            UpstreamPublisher::Relay(RelayInfo {
                relay_id: "other".to_string(),
                host: "other".to_string(),
                port: 0,
            }),
            PublisherMatch::Exact,
        )],
        None,
    );

    // Act
    let handler = MockSubscribeHandler {
        rendezvous_timeout: Some(Duration::from_secs(5)),
        ..MockSubscribeHandler::default()
    };
    let step = Subscribe
        .begin(&ctx, RELAY_SUBSCRIBER, Box::new(handler.clone()))
        .await;
    let outcome =
        tokio::time::timeout(Duration::from_secs(1), finish(&ctx, RELAY_SUBSCRIBER, step)).await;

    // Assert
    assert!(outcome.is_err(), "{:?}", answers(&handler));
}
