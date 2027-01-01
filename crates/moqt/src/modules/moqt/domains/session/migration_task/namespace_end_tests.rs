//! What the application hears of the peer's namespaces across the
//! connections of one session.

use std::sync::Arc;

use bytes::BytesMut;

use super::{
    Connection, NAMESPACE_END_GRACE,
    tests::{
        absolute_range, accept_subscribe_namespace, announce_namespace, go_to_next_server,
        in_memory_migration, in_memory_migration_over, keep_old_connection_live, next_payload,
        payload, subscribe_namespace, subscribe_with, wait_for_unread,
    },
};
use crate::{
    RequestErrorCode, Session, SessionEvent, Subscription, TerminationErrorCode, TrackNamespace,
    TrackReader,
    modules::{
        moqt::{
            control_plane::control_messages::messages::subscribe_namespace::SubscribeNamespace,
            data_plane::stream::stream_sender::StreamSender,
            version::{
                Version,
                draft18::{codec, messages, parameters},
            },
        },
        test_support::{
            DRAFTS, assert_unsubscribe_namespace_reports_its_withdrawals, connect_in_memory,
            connection_wrapper::ConnectionWrapper, in_memory_transports, next_event, open_subgroup,
            retire_steps::RetireStep, scripted_endpoint::ScriptedEndpoint, send_payload,
            subscribed_track_reader, within,
        },
        transport::transport_connection::{BoxedConnection, TransportClose},
    },
    namespace::{NamespaceInterest, PrefixUpdateAnswer},
    publish::PublishDoneCode,
    subscribe::SubscribeHandler,
};

/// Answers the session's next connection attempt with a new server.
async fn accept_attempt(endpoint: &ScriptedEndpoint, version: Version) -> Session {
    accept_attempt_over(endpoint, version, |transport| transport).await
}

/// `accept_attempt` over the client transport `wrap` makes.
async fn accept_attempt_over(
    endpoint: &ScriptedEndpoint,
    version: Version,
    wrap: impl FnOnce(BoxedConnection) -> BoxedConnection,
) -> Session {
    let attempt = endpoint.attempt().await;
    let (transport, server_transport) = in_memory_transports(version, |source| source).await;
    let transport = wrap(transport);
    let ((control, control_receiver), server) =
        within(connect_in_memory(&transport, server_transport, version)).await;
    let connection = Connection::new(
        transport,
        control,
        false,
        attempt.lineage,
        attempt.to_router,
    );
    assert!(
        attempt
            .answer
            .send(Ok((connection, control_receiver)))
            .is_ok()
    );
    server
}

/// A transport over which a loss looks like a network drop.
fn lost_without_a_code(transport: BoxedConnection) -> BoxedConnection {
    Box::new(ClosedWithoutACode(transport))
}

/// A transport that closes without a termination code, as a network drop
/// does.
#[derive(Debug)]
struct ClosedWithoutACode(BoxedConnection);

#[async_trait::async_trait]
impl ConnectionWrapper for ClosedWithoutACode {
    fn inner(&self) -> &BoxedConnection {
        &self.0
    }

    async fn closed(&self) -> TransportClose {
        TransportClose {
            code: None,
            ..self.0.closed().await
        }
    }
}

#[derive(Clone, Copy, Debug)]
enum Leaving {
    GoAway,
    LostConnection,
}

/// The Request IDs the application got for the announcement of `room` and
/// for the subscription to the namespaces under `mine` of one server.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct NamespaceRequestIds {
    announced: u64,
    subscribed: u64,
}

/// The peer subscribes to the namespaces under `prefix`; returns the Request
/// ID the application got.
async fn peer_subscribes_namespace(
    client: &Session,
    server: &Session,
    prefix: &str,
    interest: NamespaceInterest,
) -> u64 {
    let subscriber = server.subscriber();
    let (subscribed, request_id) = tokio::join!(
        subscriber.subscribe_namespace(TrackNamespace::from([prefix]), interest),
        async {
            let SessionEvent::SubscribeNameSpace(handler) = next_event(client).await else {
                panic!("expected SUBSCRIBE_NAMESPACE");
            };
            within(handler.ok()).await.unwrap();
            handler.request_id()
        }
    );
    subscribed.unwrap();
    request_id
}

async fn announce_and_subscribe_namespaces(
    client: &Session,
    server: &Session,
) -> NamespaceRequestIds {
    NamespaceRequestIds {
        announced: announce_namespace(client, server, &room()).await,
        subscribed: peer_subscribes_namespace(
            client,
            server,
            "mine",
            NamespaceInterest::Namespaces,
        )
        .await,
    }
}

fn room() -> TrackNamespace {
    TrackNamespace::from(["room"])
}

async fn assert_room_is_done(client: &Session, version: Version, request_id: u64) {
    let event = next_event(client).await;
    let SessionEvent::PublishNamespaceDone(done) = event else {
        panic!("{version:?}: expected PUBLISH_NAMESPACE_DONE, got {event:?}");
    };
    assert_eq!(done.track_namespace, TrackNamespace::from(["room"]));
    assert_eq!(
        done.request_id,
        (version == Version::Draft18).then_some(request_id),
        "{version:?}"
    );
}

async fn assert_mine_is_unsubscribed(client: &Session, version: Version, request_id: u64) {
    let event = next_event(client).await;
    let SessionEvent::UnsubscribeNamespace(unsubscribed) = event else {
        panic!("{version:?}: expected UNSUBSCRIBE_NAMESPACE, got {event:?}");
    };
    assert_eq!(
        unsubscribed.track_namespace_prefix,
        TrackNamespace::from(["mine"])
    );
    assert_eq!(
        unsubscribed.request_id,
        (version == Version::Draft18).then_some(request_id),
        "{version:?}"
    );
}

/// Waits past the time a held end is given, on a paused clock.
async fn assert_no_later_event(client: &Session) {
    let event = tokio::time::timeout(2 * NAMESPACE_END_GRACE, client.receive_event()).await;
    assert!(event.is_err(), "{event:?}");
}

#[tokio::test(start_paused = true)]
async fn a_peer_namespace_the_new_server_never_names_ends_after_the_grace_period() {
    for version in DRAFTS {
        for leaving in [Leaving::GoAway, Leaving::LostConnection] {
            // Arrange
            let (client, server_a, endpoint) =
                in_memory_migration_over(version, lost_without_a_code).await;
            let ids = announce_and_subscribe_namespaces(&client, &server_a).await;

            // Act
            match leaving {
                Leaving::GoAway => server_a
                    .go_away("moqt://localhost".to_string())
                    .await
                    .unwrap(),
                Leaving::LostConnection => {
                    server_a.close_with_error(TerminationErrorCode::NoError, "")
                }
            }
            let _server_b = accept_attempt(&endpoint, version).await;
            assert!(within(client.moved_past(0)).await);
            within(server_a.closed()).await;
            let retired = tokio::time::Instant::now();

            // Assert
            assert_room_is_done(&client, version, ids.announced).await;
            assert!(
                retired.elapsed() >= NAMESPACE_END_GRACE,
                "{version:?} {leaving:?}: {:?}",
                retired.elapsed()
            );
            assert_mine_is_unsubscribed(&client, version, ids.subscribed).await;
            assert_no_later_event(&client).await;
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum NamedAgain {
    WhileThePreviousIsKept,
    DuringTheWait,
}

/// A session moved from `server_a` to `server_b`, which has not announced
/// or subscribed anything yet.
struct MovedNamespaces {
    client: Session,
    server_a: Session,
    server_b: Session,
    ids_a: NamespaceRequestIds,
    kept: Option<SubscribeHandler>,
    endpoint: Arc<ScriptedEndpoint>,
}

async fn moved_namespaces(version: Version, when: NamedAgain) -> MovedNamespaces {
    let (client, server_a, endpoint) = in_memory_migration(version).await;
    let ids_a = announce_and_subscribe_namespaces(&client, &server_a).await;
    let kept = match when {
        NamedAgain::WhileThePreviousIsKept => {
            Some(keep_old_connection_live(&server_a, &client).await)
        }
        NamedAgain::DuringTheWait => None,
    };
    let server_b = go_to_next_server(&server_a, &endpoint, version).await;
    assert!(within(client.moved_past(0)).await);
    if when == NamedAgain::DuringTheWait {
        within(server_a.closed()).await;
    }
    MovedNamespaces {
        client,
        server_a,
        server_b,
        ids_a,
        kept,
        endpoint,
    }
}

#[tokio::test(start_paused = true)]
async fn a_peer_namespace_the_new_server_names_again_does_not_end() {
    for version in DRAFTS {
        for when in [
            NamedAgain::WhileThePreviousIsKept,
            NamedAgain::DuringTheWait,
        ] {
            // Arrange
            let moved = moved_namespaces(version, when).await;

            // Act
            let ids_b = announce_and_subscribe_namespaces(&moved.client, &moved.server_b).await;
            drop(moved.kept);
            within(moved.server_a.closed()).await;

            // Assert: draft-18 numbers each connection's requests apart
            if version == Version::Draft18 {
                assert_ne!(ids_b.announced, moved.ids_a.announced, "{when:?}");
                assert_ne!(ids_b.subscribed, moved.ids_a.subscribed, "{when:?}");
            }
            assert_no_later_event(&moved.client).await;
        }
    }
}

#[tokio::test(start_paused = true)]
async fn a_peer_namespace_the_new_server_names_and_withdraws_ends_once() {
    for version in DRAFTS {
        for when in [
            NamedAgain::WhileThePreviousIsKept,
            NamedAgain::DuringTheWait,
        ] {
            // Arrange
            let moved = moved_namespaces(version, when).await;
            let ids_b = announce_and_subscribe_namespaces(&moved.client, &moved.server_b).await;

            // Act / Assert: each withdrawal of the new server is reported
            within(
                moved
                    .server_b
                    .publisher()
                    .publish_namespace_done(TrackNamespace::from(["room"])),
            )
            .await
            .unwrap();
            assert_room_is_done(&moved.client, version, ids_b.announced).await;
            within(
                moved
                    .server_b
                    .subscriber()
                    .unsubscribe_namespace(TrackNamespace::from(["mine"])),
            )
            .await
            .unwrap();
            assert_mine_is_unsubscribed(&moved.client, version, ids_b.subscribed).await;

            // Act / Assert: the previous server withdraws them after it
            if moved.kept.is_some() {
                withdraw_room_and_mine(&moved.server_a).await;
                assert_no_later_event(&moved.client).await;
            }

            // Act
            drop(moved.kept);
            within(moved.server_a.closed()).await;

            // Assert: the previous server's are not reported as well
            assert_no_later_event(&moved.client).await;
        }
    }
}

#[tokio::test(start_paused = true)]
async fn a_namespace_of_a_carried_subscription_ends_unless_the_new_server_announces_it() {
    for version in DRAFTS {
        for announced_again in [false, true] {
            // Arrange: server A announces a namespace under this side's
            // SUBSCRIBE_NAMESPACE, which the move sends again
            let (client, server_a, endpoint) = in_memory_migration(version).await;
            subscribe_namespace(&client, &server_a, "room").await;
            let namespace = TrackNamespace::from(["room", "alice"]);
            let announced = announce_namespace(&client, &server_a, &namespace).await;

            // Act
            let server_b = go_to_next_server(&server_a, &endpoint, version).await;
            accept_subscribe_namespace(&server_b).await;
            assert!(within(client.moved_past(0)).await);
            within(server_a.closed()).await;
            if announced_again {
                announce_namespace(&client, &server_b, &namespace).await;
            }

            // Assert
            if !announced_again {
                let event = next_event(&client).await;
                let SessionEvent::PublishNamespaceDone(done) = event else {
                    panic!("{version:?}: expected PUBLISH_NAMESPACE_DONE, got {event:?}");
                };
                assert_eq!(done.track_namespace, namespace);
                assert_eq!(
                    done.request_id,
                    (version == Version::Draft18).then_some(announced)
                );
            }
            assert_no_later_event(&client).await;
        }
    }
}

#[tokio::test(start_paused = true)]
async fn a_failed_attempt_ends_none_of_its_peer_namespaces() {
    for version in DRAFTS {
        // Arrange: the move waits for a carried SUBSCRIBE_NAMESPACE while
        // server B announces a namespace
        let (client, server_a, endpoint) = in_memory_migration(version).await;
        subscribe_namespace(&client, &server_a, "theirs").await;
        let ids = announce_and_subscribe_namespaces(&client, &server_a).await;
        let server_b = go_to_next_server(&server_a, &endpoint, version).await;
        let SessionEvent::SubscribeNameSpace(_unanswered) = next_event(&server_b).await else {
            panic!("expected the carried SUBSCRIBE_NAMESPACE");
        };
        let _announced = within(
            server_b
                .publisher()
                .begin_publish_namespace(TrackNamespace::from(["only-on-b"])),
        )
        .await
        .unwrap();
        let attempted = client.context().migrating_connection().unwrap();
        wait_for_unread(&attempted.event_sender, 1).await;

        // Act: server B closes, and the next attempt moves to server C
        server_b.close_with_error(TerminationErrorCode::NoError, "");
        let server_c = accept_attempt(&endpoint, version).await;
        accept_subscribe_namespace(&server_c).await;
        assert!(within(client.moved_past(0)).await);
        within(server_a.closed()).await;

        // Assert: only server A's end
        assert_room_is_done(&client, version, ids.announced).await;
        assert_mine_is_unsubscribed(&client, version, ids.subscribed).await;
        assert_no_later_event(&client).await;
    }
}

/// An `AbsoluteRange` of group 1 whose End Group server A has handed out,
/// moved to server B with its stream on A still open.
struct FinishedRange {
    client: Session,
    server_a: Session,
    subscription: Subscription,
    served_a: Subscription,
    group_1: crate::modules::test_support::OpenSubgroup,
    // Dropping it would end the open stream and let the previous connection go.
    _reader: TrackReader,
    _server_b: Session,
}

async fn moved_finished_range(version: Version) -> FinishedRange {
    let (client, server_a, endpoint) = in_memory_migration(version).await;
    let (subscription, sender_a, served_a) =
        subscribe_with(&client, &server_a, absolute_range(1, 1)).await;
    let mut group_1 = open_subgroup(&sender_a, 1).await;
    send_payload(&mut group_1, b"a1-0").await;
    let mut reader = subscribed_track_reader(&client, &subscription).await;
    assert_eq!(next_payload(&mut reader).await, payload(1, b"a1-0"));
    let server_b = go_to_next_server(&server_a, &endpoint, version).await;
    assert!(within(client.moved_past(0)).await);
    FinishedRange {
        client,
        server_a,
        subscription,
        served_a,
        group_1,
        _reader: reader,
        _server_b: server_b,
    }
}

#[tokio::test(start_paused = true)]
async fn a_finished_range_without_publish_done_ends_once_the_previous_connection_retires() {
    for version in DRAFTS {
        // Arrange
        let mut range = moved_finished_range(version).await;

        // Act
        range.group_1.sender.close().await.unwrap();
        let event = next_event(&range.client).await;

        // Assert
        let SessionEvent::PublishDone(done) = event else {
            panic!("{version:?}: expected PUBLISH_DONE, got {event:?}");
        };
        assert_eq!(done.request_id(), range.subscription.request_id());
        assert_eq!(done.status_code(), PublishDoneCode::SubscriptionEnded);
        assert!(within(range.subscription.done()).await.is_some());
        within(range.server_a.closed()).await;
        assert_no_later_event(&range.client).await;
    }
}

#[tokio::test(start_paused = true)]
async fn a_finished_range_ended_by_publish_done_is_told_once() {
    for version in DRAFTS {
        // Arrange
        let mut range = moved_finished_range(version).await;

        // Act
        range
            .server_a
            .publisher()
            .publish_done(
                &range.served_a,
                PublishDoneCode::TrackEnded,
                1,
                String::new(),
            )
            .await
            .unwrap();
        let event = next_event(&range.client).await;
        range.group_1.sender.close().await.unwrap();
        within(range.server_a.closed()).await;

        // Assert
        let SessionEvent::PublishDone(done) = event else {
            panic!("{version:?}: expected PUBLISH_DONE, got {event:?}");
        };
        assert_eq!(done.status_code(), PublishDoneCode::TrackEnded);
        assert_no_later_event(&range.client).await;
    }
}

/// A namespace subscription made with raw bytes, whose prefix this side can
/// update: no public API sends that update.
struct RawNamespaceSubscription {
    sender: StreamSender,
    request_id: u64,
}

async fn subscribe_namespace_raw(
    client: &Session,
    server: &Session,
    prefix: &str,
) -> RawNamespaceSubscription {
    let connection = server.context().connection();
    let (send_stream, receive_stream) = connection.transport.open_bi().await.unwrap();
    // Dropping it would stop the peer's responses.
    std::mem::forget(receive_stream);
    let sender = StreamSender::new(send_stream);
    let request_id = connection.control.take_request_id().await.get();
    let subscribe = messages::encode_subscribe_namespace(&SubscribeNamespace {
        request_id,
        track_namespace_prefix: TrackNamespace::from([prefix]),
        authorization_token: vec![],
        trace_context: None,
    })
    .unwrap();
    sender.send(&subscribe).await.unwrap();
    let SessionEvent::SubscribeNameSpace(handler) = next_event(client).await else {
        panic!("expected SUBSCRIBE_NAMESPACE");
    };
    within(handler.ok()).await.unwrap();
    RawNamespaceSubscription { sender, request_id }
}

#[tokio::test(start_paused = true)]
async fn a_previous_subscription_moved_to_another_prefix_ends_under_that_one() {
    // Arrange: A and B both subscribe to `mine`, and A's connection is kept
    let version = Version::Draft18;
    let (client, server_a, endpoint) = in_memory_migration(version).await;
    let subscription = subscribe_namespace_raw(&client, &server_a, "mine").await;
    let kept = keep_old_connection_live(&server_a, &client).await;
    let server_b = go_to_next_server(&server_a, &endpoint, version).await;
    assert!(within(client.moved_past(0)).await);
    peer_subscribes_namespace(&client, &server_b, "mine", NamespaceInterest::Namespaces).await;

    // Act: A's prefix update is accepted and its connection retires
    let update_id = server_a
        .context()
        .connection()
        .control
        .take_request_id()
        .await;
    let mut payload = BytesMut::new();
    codec::put_vi64(&mut payload, update_id.get());
    let prefix = parameters::Parameter::TrackNamespacePrefix(TrackNamespace::from(["other"]));
    parameters::put_parameters(&mut payload, &[prefix]).unwrap();
    let update = messages::frame(messages::REQUEST_UPDATE, &payload).unwrap();
    subscription.sender.send(&update).await.unwrap();
    let SessionEvent::SubscribeNamespaceUpdate(handler) = next_event(&client).await else {
        panic!("expected REQUEST_UPDATE");
    };
    assert_eq!(within(handler.ok()).await, PrefixUpdateAnswer::Accepted);
    drop(kept);
    within(server_a.closed()).await;

    // Assert
    let event = next_event(&client).await;
    let SessionEvent::UnsubscribeNamespace(unsubscribed) = event else {
        panic!("expected UNSUBSCRIBE_NAMESPACE, got {event:?}");
    };
    assert_eq!(
        unsubscribed.track_namespace_prefix,
        TrackNamespace::from(["other"])
    );
    assert_eq!(unsubscribed.request_id, Some(subscription.request_id));
    assert_no_later_event(&client).await;
}

/// What lets the router retire server A's connection.
#[derive(Clone, Copy, Debug)]
enum Retiring {
    /// Nothing holds it any longer.
    Released,
    /// A second move commits.
    SecondMove,
}

/// A session whose router is stopped while it retires server A's connection.
struct RetiringNamespaces {
    moved: MovedNamespaces,
    connection_a: Arc<Connection>,
    // Dropping it would end the session's connection to server C.
    _server_c: Option<Session>,
}

async fn retiring_namespaces(
    version: Version,
    retiring: Retiring,
    step: RetireStep,
) -> RetiringNamespaces {
    let mut moved = moved_namespaces(version, NamedAgain::WhileThePreviousIsKept).await;
    let connection_a = moved.client.context().live_connections()[1].clone();
    moved.client.context().retire_steps.hold();
    let server_c = match retiring {
        Retiring::Released => {
            moved.kept = None;
            None
        }
        Retiring::SecondMove => {
            let server_c = go_to_next_server(&moved.server_b, &moved.endpoint, version).await;
            assert!(within(moved.client.moved_past(1)).await);
            Some(server_c)
        }
    };
    stop_at(&moved.client, step).await;
    RetiringNamespaces {
        moved,
        connection_a,
        _server_c: server_c,
    }
}

/// Lets the router, stopped before it drains a connection, go on to `step`.
async fn stop_at(client: &Session, step: RetireStep) {
    let steps = &client.context().retire_steps;
    for at in [RetireStep::BeforeDrain, RetireStep::BeforeClose] {
        within(async {
            while !steps.held().iter().any(|(_, held)| *held == at) {
                tokio::task::yield_now().await;
            }
        })
        .await;
        if at == step {
            return;
        }
        steps.release_step(at);
    }
}

/// The SUBSCRIBE that held A's connection is still unanswered when a second
/// move retires it, so it ends with it.
async fn assert_kept_subscribe_ends(client: &Session, retiring: Retiring) {
    if let Retiring::SecondMove = retiring {
        let event = next_event(client).await;
        assert!(matches!(event, SessionEvent::Unsubscribe(_)), "{event:?}");
    }
}

async fn withdraw_room_and_mine(server: &Session) {
    within(server.publisher().publish_namespace_done(room()))
        .await
        .unwrap();
    let subscriber = server.subscriber();
    let _unsubscribed = tokio::spawn(async move {
        subscriber
            .unsubscribe_namespace(TrackNamespace::from(["mine"]))
            .await
    });
}

#[tokio::test(start_paused = true)]
async fn a_withdrawal_queued_when_a_connection_retires_is_told_at_once() {
    for version in DRAFTS {
        for retiring in [Retiring::Released, Retiring::SecondMove] {
            // Arrange
            let retired = retiring_namespaces(version, retiring, RetireStep::BeforeDrain).await;
            let MovedNamespaces {
                client,
                server_a,
                ids_a,
                ..
            } = &retired.moved;
            withdraw_room_and_mine(server_a).await;
            wait_for_unread(&retired.connection_a.event_sender, 2).await;

            // Act
            let released = tokio::time::Instant::now();
            client.context().retire_steps.pass();

            // Assert
            assert_room_is_done(client, version, ids_a.announced).await;
            assert_mine_is_unsubscribed(client, version, ids_a.subscribed).await;
            assert_kept_subscribe_ends(client, retiring).await;
            assert!(
                released.elapsed() < NAMESPACE_END_GRACE,
                "{version:?} {retiring:?}: {:?}",
                released.elapsed()
            );
            assert_no_later_event(client).await;
        }
    }
}

#[tokio::test(start_paused = true)]
async fn a_withdrawal_the_router_never_reads_is_still_reported() {
    for version in DRAFTS {
        for retiring in [Retiring::Released, Retiring::SecondMove] {
            // Arrange: the router has drained the connection and not closed it
            let retired = retiring_namespaces(version, retiring, RetireStep::BeforeClose).await;
            let MovedNamespaces {
                client,
                server_a,
                ids_a,
                ..
            } = &retired.moved;
            withdraw_room_and_mine(server_a).await;
            wait_for_unread(&retired.connection_a.event_sender, 2).await;

            // Act
            client.context().retire_steps.pass();

            // Assert
            assert_kept_subscribe_ends(client, retiring).await;
            assert_room_is_done(client, version, ids_a.announced).await;
            assert_mine_is_unsubscribed(client, version, ids_a.subscribed).await;
            assert_no_later_event(client).await;
        }
    }
}

#[tokio::test(start_paused = true)]
async fn a_publish_done_queued_when_a_connection_retires_is_told_once() {
    for version in DRAFTS {
        // Arrange
        let mut range = moved_finished_range(version).await;
        let connection_a = range.client.context().live_connections()[1].clone();
        range.client.context().retire_steps.hold();
        range.group_1.sender.close().await.unwrap();
        stop_at(&range.client, RetireStep::BeforeDrain).await;
        range
            .server_a
            .publisher()
            .publish_done(
                &range.served_a,
                PublishDoneCode::TrackEnded,
                1,
                String::new(),
            )
            .await
            .unwrap();
        wait_for_unread(&connection_a.event_sender, 1).await;

        // Act
        range.client.context().retire_steps.pass();
        let event = next_event(&range.client).await;

        // Assert
        let SessionEvent::PublishDone(done) = event else {
            panic!("{version:?}: expected PUBLISH_DONE, got {event:?}");
        };
        assert_eq!(done.status_code(), PublishDoneCode::TrackEnded);
        assert_no_later_event(&range.client).await;
    }
}

#[tokio::test(start_paused = true)]
async fn a_namespace_the_application_refuses_from_the_new_server_ends() {
    for version in DRAFTS {
        // Arrange
        let moved = moved_namespaces(version, NamedAgain::DuringTheWait).await;
        let publisher = moved.server_b.publisher();
        let announced = tokio::spawn(async move { publisher.publish_namespace(room()).await });
        let SessionEvent::PublishNamespace(handler) = next_event(&moved.client).await else {
            panic!("expected PUBLISH_NAMESPACE");
        };

        // Act
        within(handler.error(RequestErrorCode::InternalError, "no".to_string()))
            .await
            .unwrap();
        assert!(within(announced).await.unwrap().is_err());

        // Assert
        assert_room_is_done(&moved.client, version, moved.ids_a.announced).await;
        assert_mine_is_unsubscribed(&moved.client, version, moved.ids_a.subscribed).await;
        assert_no_later_event(&moved.client).await;
    }
}

#[tokio::test(start_paused = true)]
async fn a_namespace_the_previous_server_withdraws_ends_if_the_application_refuses_the_new_one() {
    for version in DRAFTS {
        // Arrange: the application has not answered the new server yet
        let moved = moved_namespaces(version, NamedAgain::WhileThePreviousIsKept).await;
        let publisher = moved.server_b.publisher();
        let announced = tokio::spawn(async move { publisher.publish_namespace(room()).await });
        let SessionEvent::PublishNamespace(handler) = next_event(&moved.client).await else {
            panic!("expected PUBLISH_NAMESPACE");
        };

        // Act: the unsubscription, which ends at once, shows that the
        // withdrawal before it was read
        withdraw_room_and_mine(&moved.server_a).await;
        assert_mine_is_unsubscribed(&moved.client, version, moved.ids_a.subscribed).await;
        within(handler.error(RequestErrorCode::InternalError, "no".to_string()))
            .await
            .unwrap();
        assert!(within(announced).await.unwrap().is_err());
        drop(moved.kept);

        // Assert
        assert_room_is_done(&moved.client, version, moved.ids_a.announced).await;
        assert_no_later_event(&moved.client).await;
    }
}

#[derive(Clone, Copy, Debug)]
enum Rejected {
    Refused,
    Cancelled,
}

#[tokio::test(start_paused = true)]
async fn what_the_application_rejects_after_its_connection_retired_does_not_end() {
    for version in DRAFTS {
        for rejected in [Rejected::Refused, Rejected::Cancelled] {
            // Arrange
            let (client, server_a, endpoint) = in_memory_migration(version).await;
            let publisher = server_a.publisher();
            let _announced = tokio::spawn(async move { publisher.publish_namespace(room()).await });
            let SessionEvent::PublishNamespace(handler) = next_event(&client).await else {
                panic!("expected PUBLISH_NAMESPACE");
            };
            let _server_b = go_to_next_server(&server_a, &endpoint, version).await;
            assert!(within(client.moved_past(0)).await);
            within(server_a.closed()).await;

            // Act
            match rejected {
                // The answer itself cannot be sent any more.
                Rejected::Refused => {
                    let _ =
                        within(handler.error(RequestErrorCode::InternalError, "no".to_string()))
                            .await;
                }
                Rejected::Cancelled => within(client.publisher().publish_namespace_cancel(
                    room(),
                    RequestErrorCode::InternalError,
                    "no".to_string(),
                ))
                .await
                .unwrap(),
            }

            // Assert
            assert_no_later_event(&client).await;
        }
    }
}

#[tokio::test(start_paused = true)]
async fn a_namespace_announced_twice_on_one_connection_ends_once_per_request_id() {
    for version in DRAFTS {
        // Arrange
        let (client, server_a, endpoint) = in_memory_migration(version).await;
        let first = announce_namespace(&client, &server_a, &room()).await;
        let second = announce_namespace(&client, &server_a, &room()).await;

        // Act
        let _server_b = go_to_next_server(&server_a, &endpoint, version).await;
        assert!(within(client.moved_past(0)).await);
        within(server_a.closed()).await;

        // Assert: draft-14 ends carry no Request ID, so its two are the same
        assert_room_is_done(&client, version, first).await;
        if version == Version::Draft18 {
            assert_room_is_done(&client, version, second).await;
        }
        assert_no_later_event(&client).await;
    }
}

#[tokio::test(start_paused = true)]
async fn a_subscription_that_overlaps_the_new_servers_does_not_end() {
    for (from, to) in [
        (Version::Draft14, Version::Draft18),
        (Version::Draft18, Version::Draft14),
    ] {
        // Arrange: draft-14 subscribes to both namespaces and tracks
        let (client, server_a, endpoint) = in_memory_migration(from).await;
        peer_subscribes_namespace(&client, &server_a, "mine", NamespaceInterest::Namespaces).await;
        let server_b = go_to_next_server(&server_a, &endpoint, to).await;
        assert!(within(client.moved_past(0)).await);

        // Act
        peer_subscribes_namespace(&client, &server_b, "mine", NamespaceInterest::Namespaces).await;
        within(server_a.closed()).await;

        // Assert
        assert_no_later_event(&client).await;
    }
}

#[tokio::test(start_paused = true)]
async fn a_subscription_to_tracks_does_not_keep_the_one_to_namespaces() {
    // Arrange
    let version = Version::Draft18;
    let (client, server_a, endpoint) = in_memory_migration(version).await;
    let namespaces =
        peer_subscribes_namespace(&client, &server_a, "mine", NamespaceInterest::Namespaces).await;
    let server_b = go_to_next_server(&server_a, &endpoint, version).await;
    assert!(within(client.moved_past(0)).await);

    // Act
    peer_subscribes_namespace(&client, &server_b, "mine", NamespaceInterest::Tracks).await;
    within(server_a.closed()).await;

    // Assert
    assert_mine_is_unsubscribed(&client, version, namespaces).await;
    assert_no_later_event(&client).await;
}

#[tokio::test(start_paused = true)]
async fn the_wait_does_not_run_while_no_server_is_connected() {
    for version in DRAFTS {
        // Arrange: server A is lost, then server B
        let (client, server_a, endpoint) =
            in_memory_migration_over(version, lost_without_a_code).await;
        let ids = announce_and_subscribe_namespaces(&client, &server_a).await;
        server_a.close_with_error(TerminationErrorCode::NoError, "");
        let server_b = accept_attempt_over(&endpoint, version, lost_without_a_code).await;
        assert!(within(client.moved_past(0)).await);
        tokio::time::sleep(NAMESPACE_END_GRACE / 2).await;
        server_b.close_with_error(TerminationErrorCode::NoError, "");

        // Act: server C is reached only after A's wait would have ended
        tokio::time::sleep(NAMESPACE_END_GRACE * 3 / 4).await;
        let server_c = accept_attempt(&endpoint, version).await;
        assert!(within(client.moved_past(1)).await);
        announce_namespace(&client, &server_c, &room()).await;

        // Assert: `room` never ended in between
        assert_mine_is_unsubscribed(&client, version, ids.subscribed).await;
        assert_no_later_event(&client).await;
    }
}

#[tokio::test(start_paused = true)]
async fn a_committed_move_gives_the_new_server_the_whole_wait() {
    for version in DRAFTS {
        // Arrange: A's connection retired a while ago
        let moved = moved_namespaces(version, NamedAgain::DuringTheWait).await;
        tokio::time::sleep(NAMESPACE_END_GRACE * 3 / 4).await;
        let kept = keep_old_connection_live(&moved.server_b, &moved.client).await;

        // Act: the session moves on, and C announces after A's first deadline
        let server_c = go_to_next_server(&moved.server_b, &moved.endpoint, version).await;
        assert!(within(moved.client.moved_past(1)).await);
        tokio::time::sleep(NAMESPACE_END_GRACE / 2).await;
        announce_namespace(&moved.client, &server_c, &room()).await;

        // Assert
        assert_mine_is_unsubscribed(&moved.client, version, moved.ids_a.subscribed).await;
        assert_no_later_event(&moved.client).await;
        drop(kept);
    }
}

#[tokio::test(start_paused = true)]
async fn what_a_previous_server_still_announces_does_not_end() {
    for version in DRAFTS {
        // Arrange: A retired, then the session moves from B to C and keeps B
        let moved = moved_namespaces(version, NamedAgain::DuringTheWait).await;
        let kept = keep_old_connection_live(&moved.server_b, &moved.client).await;
        let _server_c = go_to_next_server(&moved.server_b, &moved.endpoint, version).await;
        assert!(within(moved.client.moved_past(1)).await);

        // Act
        let room_b = announce_namespace(&moved.client, &moved.server_b, &room()).await;

        // Assert
        assert_mine_is_unsubscribed(&moved.client, version, moved.ids_a.subscribed).await;
        assert_no_later_event(&moved.client).await;

        // Act
        drop(kept);
        within(moved.server_b.closed()).await;

        // Assert: B's announcement ends with B's connection
        assert_room_is_done(&moved.client, version, room_b).await;
        assert_no_later_event(&moved.client).await;
    }
}

#[tokio::test(start_paused = true)]
async fn a_withdrawal_from_the_previous_server_also_ends_what_an_earlier_one_announced() {
    for version in DRAFTS {
        // Arrange: A retired, then the session moves from B to C and keeps B
        let moved = moved_namespaces(version, NamedAgain::DuringTheWait).await;
        let ids_b = announce_and_subscribe_namespaces(&moved.client, &moved.server_b).await;
        let _kept = keep_old_connection_live(&moved.server_b, &moved.client).await;
        let _server_c = go_to_next_server(&moved.server_b, &moved.endpoint, version).await;
        assert!(within(moved.client.moved_past(1)).await);

        // Act
        withdraw_room_and_mine(&moved.server_b).await;

        // Assert: once each, and nothing more once the wait for A's is over
        assert_room_is_done(&moved.client, version, ids_b.announced).await;
        assert_mine_is_unsubscribed(&moved.client, version, ids_b.subscribed).await;
        assert_no_later_event(&moved.client).await;
    }
}

#[tokio::test(start_paused = true)]
async fn what_several_retired_servers_announced_ends_once_under_the_newest_request_id() {
    for version in DRAFTS {
        // Arrange: A and then B retire with the same namespaces
        let moved = moved_namespaces(version, NamedAgain::DuringTheWait).await;
        let ids_b = announce_and_subscribe_namespaces(&moved.client, &moved.server_b).await;

        // Act
        let _server_c = go_to_next_server(&moved.server_b, &moved.endpoint, version).await;
        assert!(within(moved.client.moved_past(1)).await);
        within(moved.server_b.closed()).await;

        // Assert
        assert_room_is_done(&moved.client, version, ids_b.announced).await;
        assert_mine_is_unsubscribed(&moved.client, version, ids_b.subscribed).await;
        assert_no_later_event(&moved.client).await;
    }
}

#[tokio::test(start_paused = true)]
async fn an_unsubscribe_namespace_from_the_previous_server_is_dropped_while_the_new_one_subscribes()
{
    for version in DRAFTS {
        // Arrange
        let moved = moved_namespaces(version, NamedAgain::WhileThePreviousIsKept).await;
        announce_and_subscribe_namespaces(&moved.client, &moved.server_b).await;

        // Act
        within(
            moved
                .server_a
                .subscriber()
                .unsubscribe_namespace(TrackNamespace::from(["mine"])),
        )
        .await
        .unwrap();

        // Assert
        assert_no_later_event(&moved.client).await;
    }
}

#[tokio::test(start_paused = true)]
async fn a_moved_session_gets_the_request_ids_its_unsubscribe_namespace_ended() {
    // Arrange
    let version = Version::Draft18;
    let (client, server_a, endpoint) = in_memory_migration(version).await;
    let server_b = go_to_next_server(&server_a, &endpoint, version).await;
    assert!(within(client.moved_past(0)).await);
    within(server_a.closed()).await;

    // Act / Assert
    assert_unsubscribe_namespace_reports_its_withdrawals(&client, &server_b).await;
}
