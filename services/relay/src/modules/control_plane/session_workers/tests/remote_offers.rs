use moqt::object::{ContentExists, Location};

use super::*;
use crate::modules::{
    cascading::inter_relay_connection_manager::RelayDial,
    test_support::{
        relay_harness::{
            fixtures::cached_object::{datagram_object, insert_closed_group},
            mocks::downstream_client as data,
        },
        scripted_session::{PublishAnswer, ScriptedPeer, Sent},
        settle,
    },
};

/// How long a publication waits for a remote relay to answer its PUBLISH.
const ANSWER_LIMIT: Duration = Duration::from_secs(3);

async fn publisher_beside_a_remote_subscriber_relay() -> (
    RunningSessionWorkers,
    ScriptedPeer,
    RecordedControlMessages,
    Arc<RelayDial>,
) {
    let workers = RunningSessionWorkers::start_with_route_registry(Arc::new(
        StubRouteRegistry::with_namespace_subscribers(vec!["relay-b"]),
    ));
    let remote = workers
        .register_remote_relay("relay-b", SessionId::new(10))
        .await;
    let dial = workers.inter_relay_connection_manager.dial_of("relay-b");
    let publisher = workers.connect(SessionId::new(1)).await;
    (workers, publisher, remote, dial)
}

async fn wait_for_publish_ok(publisher: &ScriptedPeer, request_id: u64) {
    wait_until(|| publisher.sent().contains(&Sent::PublishOk { request_id }))
        .await
        .expect("PUBLISH_OK should not wait for the remote relay");
}

#[tokio::test]
async fn a_publish_is_answered_while_a_remote_subscriber_relay_is_dialled() {
    // Arrange
    let (workers, publisher, remote, dial) = publisher_beside_a_remote_subscriber_relay().await;
    let dialing = dial.lock.lock().await;
    let track_key = TrackKey::new(ns("ns"), "a");

    // Act: the publisher sends its first group while the relay is dialled
    wait_for_publish_ok(&publisher, publisher.publish(&track_key)).await;
    wait_for_publish_ok(&publisher, publisher.publish(&TrackKey::new(ns("ns"), "b"))).await;
    insert_closed_group(&workers.cache_store.get_or_create(&track_key), 0, &[0]);
    drop(dialing);

    // Assert: the relay is offered what follows the PUBLISH, that group included
    let publishes = wait_for_publishes(&remote, 2)
        .await
        .expect("both tracks should be offered to the remote relay");
    let first = publishes
        .iter()
        .find(|publish| publish.track_name == track_key.track_name)
        .expect("the first track should be offered");
    assert!(matches!(first.content_exists, ContentExists::False));
}

#[tokio::test]
async fn a_draining_relay_keeps_a_publish_until_the_remote_relay_is_offered_it() {
    // Arrange
    let (workers, publisher, remote, dial) = publisher_beside_a_remote_subscriber_relay().await;
    let dialing = dial.lock.lock().await;
    workers.local_pub_sub_directory.begin_draining(0);

    // Act
    wait_for_publish_ok(&publisher, publisher.publish(&TrackKey::new(ns("ns"), "a"))).await;
    settle().await;

    // Assert
    assert_eq!(
        workers
            .local_pub_sub_directory
            .published_tracks_under(&ns("ns"))
            .len(),
        1
    );
    drop(dialing);
    wait_for_publishes(&remote, 1)
        .await
        .expect("the track should be offered to the remote relay");
}

#[tokio::test]
async fn a_failed_dial_during_a_drain_releases_every_publisher_of_the_track() {
    // Arrange: while a draining relay dials a relay it cannot reach, a
    // client and another relay publish the same track
    let workers = RunningSessionWorkers::start_with_route_registry(Arc::new(
        StubRouteRegistry::with_namespace_subscribers(vec!["no such host"]),
    ));
    let dial = workers
        .inter_relay_connection_manager
        .dial_of("no such host");
    let client = workers.connect(SessionId::new(1)).await;
    let relay = workers.connect_relay(SessionId::new(2)).await;
    let dialing = dial.lock.lock().await;
    workers.local_pub_sub_directory.begin_draining(0);
    let track_key = TrackKey::new(ns("ns"), "a");
    wait_for_publish_ok(&client, client.publish(&track_key)).await;
    wait_for_publish_ok(&relay, relay.publish(&track_key)).await;
    settle().await;

    // Act
    drop(dialing);

    // Assert
    wait_until(|| {
        let directory = &workers.local_pub_sub_directory;
        directory.published_tracks_under(&ns("ns")).is_empty()
    })
    .await
    .expect("neither publisher should keep sending the unwatched track");
}

#[tokio::test]
async fn a_relay_being_dialled_does_not_delay_the_offer_to_the_next_relay() {
    // Arrange: relay-a is listed before relay-b, and its dial does not end
    let workers = RunningSessionWorkers::start_with_route_registry(Arc::new(
        StubRouteRegistry::with_namespace_subscribers(vec!["relay-a", "relay-b"]),
    ));
    let remote = workers
        .register_remote_relay("relay-b", SessionId::new(10))
        .await;
    let dial = workers.inter_relay_connection_manager.dial_of("relay-a");
    let _dialing = dial.lock.lock().await;
    let publisher = workers.connect(SessionId::new(1)).await;

    // Act
    wait_for_publish_ok(&publisher, publisher.publish(&TrackKey::new(ns("ns"), "a"))).await;

    // Assert
    wait_for_publishes(&remote, 1)
        .await
        .expect("relay-b should be offered while relay-a is dialled");
}

/// A publisher sends one datagram and ends its publication by `end` while the
/// remote relay is still being dialled.
async fn assert_offered_after_ending(end: impl FnOnce(&ScriptedPeer, u64)) {
    // Arrange
    let workers = RunningSessionWorkers::start_with_route_registry(Arc::new(
        StubRouteRegistry::with_namespace_subscribers(vec!["relay-b"]),
    ));
    let remote = workers.connect_relay(SessionId::new(10)).await;
    let mut received = remote.receive_objects();
    workers
        .inter_relay_connection_manager
        .record_dialed("relay-b", SessionId::new(10));
    let dial = workers.inter_relay_connection_manager.dial_of("relay-b");
    let publisher = workers.connect(SessionId::new(1)).await;
    let upstream = publisher.feed_next_subscription();
    let dialing = dial.lock.lock().await;
    let request_id = publisher.publish(&TrackKey::new(ns("ns"), "a"));
    wait_for_publish_ok(&publisher, request_id).await;

    // Act
    upstream.datagram(datagram_object(0, 0).object);
    settle().await;
    end(&publisher, request_id);
    settle().await;
    drop(dialing);
    settle().await;
    for offer in remote.pending_publishes() {
        remote.answer_publish(offer, PublishAnswer::Accept);
    }
    settle().await;

    // Assert: the relay is offered the track, sent the datagram, then told it ended
    assert!(matches!(
        remote.sent()[..],
        [Sent::Publish { .. }, Sent::PublishDone { .. }]
    ));
    assert!(matches!(received.try_recv(), Ok(data::Sent::Datagram(_))));
}

#[tokio::test]
async fn a_publication_done_during_the_dial_still_reaches_the_remote_relay() {
    assert_offered_after_ending(|publisher, request_id| publisher.publish_done(request_id)).await;
}

#[tokio::test]
async fn a_publisher_that_leaves_during_the_dial_still_reaches_the_remote_relay() {
    assert_offered_after_ending(|publisher, _| publisher.disconnect()).await;
}

/// A publisher of `ns/a` whose forwarded PUBLISH a remote relay never answers,
/// and a local viewer of the track.
async fn publisher_beside_a_silent_remote_relay()
-> (RunningSessionWorkers, ScriptedPeer, ScriptedPeer, u64, u64) {
    let workers = RunningSessionWorkers::start_with_route_registry(Arc::new(
        StubRouteRegistry::with_namespace_subscribers(vec!["relay-b"]),
    ));
    let _remote = workers.connect_relay(SessionId::new(10)).await;
    workers
        .inter_relay_connection_manager
        .record_dialed("relay-b", SessionId::new(10));
    let publisher = workers.connect(SessionId::new(1)).await;
    let track_key = TrackKey::new(ns("ns"), "a");
    let published = publisher.publish(&track_key);
    wait_for_publish_ok(&publisher, published).await;
    let viewer = workers.connect(SessionId::new(3)).await;
    let subscribed = viewer.subscribe(&track_key);
    settle().await;
    (workers, publisher, viewer, published, subscribed)
}

#[tokio::test(start_paused = true)]
async fn a_silent_remote_relay_holds_a_departed_publishers_viewers_only_up_to_the_answer_limit() {
    // Arrange
    let (_workers, publisher, viewer, _, subscribed) =
        publisher_beside_a_silent_remote_relay().await;

    // Act
    publisher.disconnect();
    settle().await;
    tokio::time::advance(ANSWER_LIMIT).await;
    settle().await;

    // Assert
    assert!(viewer.sent().contains(&Sent::PublishDone {
        request_id: subscribed
    }));
}

#[tokio::test(start_paused = true)]
async fn a_silent_remote_relay_holds_the_publishers_later_requests_only_up_to_the_answer_limit() {
    // Arrange
    let (_workers, publisher, _viewer, published, _) =
        publisher_beside_a_silent_remote_relay().await;

    // Act
    publisher.publish_done(published);
    let next = publisher.publish(&TrackKey::new(ns("ns"), "b"));
    settle().await;
    tokio::time::advance(ANSWER_LIMIT).await;
    settle().await;

    // Assert
    assert!(
        publisher
            .sent()
            .contains(&Sent::PublishOk { request_id: next })
    );
}

#[tokio::test(start_paused = true)]
async fn a_publisher_replaced_while_its_offer_waits_does_not_send_the_old_largest_object() {
    // Arrange: the publisher is past group 100, a viewer holds the track,
    // and the relay has not yet read the announcement of its namespace
    let workers = RunningSessionWorkers::start_with_route_registry(Arc::new(
        StubRouteRegistry::with_namespace_subscribers(vec!["relay-b"]),
    ));
    let _lost_tracks = workers.local_pub_sub_directory.lost_tracks();
    let unwritten = Arc::new(tokio::sync::Semaphore::new(0));
    let (session, remote) = recorded_session_delaying_publish_namespace(unwritten.clone());
    let remote_id = SessionId::new(10);
    workers.repo.lock().await.add(NewSession {
        session_id: remote_id,
        session,
        peer: SessionPeer::Relay,
        verified_token: VerifiedToken::full_access(),
        session_span: tracing::Span::none(),
    });
    workers
        .inter_relay_connection_manager
        .record_dialed("relay-b", remote_id);
    workers.namespaces.state().publish(
        UpstreamRequestKey::new(SessionId::new(2), 0),
        SessionPeer::Client,
        &ns("ns"),
    );
    remote.send_event(MoqtSessionEvent::SubscribeNamespace(Box::new(
        MockSubscribeNamespaceHandler {
            interest: NamespaceInterest::Namespaces,
            ..MockSubscribeNamespaceHandler::new("ns")
        },
    )));
    settle().await;
    let publisher = workers.connect(SessionId::new(1)).await;
    let track_key = TrackKey::new(ns("ns"), "a");
    let cache = workers.cache_store.get_or_create(&track_key);
    cache.note_largest(Location {
        group_id: 100,
        object_id: 0,
    });
    wait_for_publish_ok(&publisher, publisher.publish(&track_key)).await;
    let viewer = workers.connect(SessionId::new(3)).await;
    viewer.subscribe(&track_key);
    settle().await;

    // Act: the publisher leaves, and another takes over while the offer waits
    publisher.disconnect();
    settle().await;
    tokio::time::advance(ANSWER_LIMIT).await;
    settle().await;
    let successor = workers.connect(SessionId::new(4)).await;
    wait_for_publish_ok(&successor, successor.publish(&track_key)).await;
    settle().await;
    unwritten.add_permits(16);

    // Assert: the successor's track has no group yet
    let publishes = wait_for_publishes(&remote, 1)
        .await
        .expect("the track should be offered");
    assert!(matches!(publishes[0].content_exists, ContentExists::False));
}

#[tokio::test]
async fn a_draining_relay_keeps_a_publish_whose_last_viewer_leaves_during_the_dial() {
    // Arrange: a viewer watches while the remote relay is dialled
    let (workers, publisher, remote, dial) = publisher_beside_a_remote_subscriber_relay().await;
    let dialing = dial.lock.lock().await;
    workers.local_pub_sub_directory.begin_draining(0);
    let track_key = TrackKey::new(ns("ns"), "a");
    wait_for_publish_ok(&publisher, publisher.publish(&track_key)).await;
    let viewer = workers.connect(SessionId::new(3)).await;
    let subscribed = viewer.subscribe(&track_key);
    settle().await;

    // Act
    viewer.unsubscribe(subscribed);
    settle().await;
    drop(dialing);

    // Assert
    wait_for_publishes(&remote, 1)
        .await
        .expect("the track should be offered to the remote relay");
}
