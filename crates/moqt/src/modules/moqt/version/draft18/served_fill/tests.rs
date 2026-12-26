//! A raw draft-23 peer against an `OriginalPublisher`. The peer writes each
//! payload as the draft defines it (§9.5, §9.6, §9.19); every value here is
//! below 128, where a vi64 is one byte.

use std::{collections::HashMap, sync::Arc, time::Duration};

use bytes::Bytes;
use proptest::prelude::*;

use super::{ControlChannel, Fill, MAX_OPEN_FILLS, fill_range};
use crate::{
    Session, SessionEvent, Subscription, TrackName, TrackNamespace, Version,
    modules::{
        moqt::{
            data_plane::stream::fetch_data_sender::FetchDataSender,
            version::draft18::parameters::LocationFilter,
        },
        raw_peer::{RawDataStream, RawPeer, RawRequestStream},
        test_support::{location, next_event, spawn_server, spawn_server_advertising},
    },
    object::{ContentExists, ForwardingPreference, Object, ObjectStatus},
    publish::{GroupBoundary, OriginalPublisher, OutgoingObject, PublishDoneCode, Retention},
    subscribe::SubscribeHandler,
};

const SUBSCRIBE: u64 = 0x3;
const SUBSCRIBE_OK: u64 = 0x4;
const REQUEST_UPDATE: u64 = 0x2;
const REQUEST_ERROR: u64 = 0x5;
const REQUEST_OK: u64 = 0x7;
const PUBLISH_DONE: u64 = 0xB;
const PUBLISH: u64 = 0x1D;
const FETCH_HEADER: u64 = 0x5;
const CANCELLED: u64 = 0x1;
const INTERNAL_ERROR: u64 = 0x0;
const UPDATE_FAILED: u8 = 0x8;
const EXCESSIVE_LOAD: u8 = 0x9;
const INVALID_PARAMETER: u32 = 0x305;

const PAUSED: u8 = 0x11;
const FILL_PARAMETERS: u8 = 0x23;
const LOCATION_FILTER: u8 = 0x21;

/// LOCATION_FILTER Relative Start 1: from the current group.
const CURRENT_GROUP: &[u8] = &[0x01, 1];
/// LOCATION_FILTER Next Object, whose fill range is empty.
const NEXT_OBJECT: &[u8] = &[0x05];

/// Past the stream's flow control window, so that the fill stays open while
/// the peer reads nothing.
const UNREAD_PAYLOAD: usize = 16 << 20;

const FIRST_GROUP_ID: u64 = 7;

struct Served {
    origin: OriginalPublisher,
    peer: RawPeer,
}

async fn served(name: &str, retention: Retention) -> Served {
    let origin = OriginalPublisher::default();
    origin
        .ensure_track(&namespace(), &track(), FIRST_GROUP_ID, retention)
        .await
        .unwrap();
    let (port, session) = spawn_server(name, Version::Draft23);
    let serving = origin.clone();
    tokio::spawn(async move { serve(serving, session.await.unwrap()).await });
    Served {
        origin,
        peer: RawPeer::connect(port, Version::Draft23, None).await,
    }
}

async fn serve(origin: OriginalPublisher, session: Session) {
    let session = Arc::new(session);
    while let Ok(event) = session.receive_event().await {
        origin.handle(event).await;
    }
}

fn namespace() -> TrackNamespace {
    TrackNamespace::from(["ns"])
}

fn track() -> TrackName {
    TrackName::from("track")
}

async fn write_group(served: &Served, payload: Bytes) {
    served
        .origin
        .write(
            &namespace(),
            &track(),
            OutgoingObject::plain(GroupBoundary::Next, payload),
        )
        .await
        .unwrap();
}

/// Track Namespace ("ns"), Track Name ("track").
const FULL_TRACK_NAME: &[u8] = b"\x01\x02ns\x05track";

/// Number of Parameters and the parameters, each (type, value) in type order.
fn parameters(parameters: &[(u8, Vec<u8>)]) -> Vec<u8> {
    let mut bytes = vec![parameters.len() as u8];
    let mut previous = 0;
    for (kind, value) in parameters {
        bytes.push(kind - previous);
        bytes.extend_from_slice(value);
        previous = *kind;
    }
    bytes
}

fn fill_of(filter: &[u8]) -> (u8, Vec<u8>) {
    (
        FILL_PARAMETERS,
        parameters(&[(LOCATION_FILTER, filter.to_vec())]),
    )
}

fn paused(state: u8) -> (u8, Vec<u8>) {
    (PAUSED, vec![state])
}

async fn subscribe(served: &Served, with: &[(u8, Vec<u8>)]) -> RawRequestStream {
    let mut payload = vec![0];
    payload.extend_from_slice(FULL_TRACK_NAME);
    payload.extend(parameters(with));
    let mut request = served.peer.request(SUBSCRIBE, &payload).await;
    assert_eq!(request.response().await.0, SUBSCRIBE_OK);
    request
}

async fn send_update(request: &mut RawRequestStream, request_id: u8, with: &[(u8, Vec<u8>)]) {
    let mut payload = vec![request_id];
    payload.extend(parameters(with));
    request.send(REQUEST_UPDATE, &payload).await;
}

async fn update(request: &mut RawRequestStream, request_id: u8, with: &[(u8, Vec<u8>)]) {
    send_update(request, request_id, with).await;
    assert_eq!(request.response().await.0, REQUEST_OK);
}

/// The next data stream, which carries the fill that `request_id` asked for.
async fn fill_stream(served: &Served, request_id: u64) -> RawDataStream {
    let mut stream = served.peer.accept_data_stream().await;
    assert_eq!(stream.header().await, (FETCH_HEADER, request_id));
    stream
}

fn carries(objects: &Bytes, payload: &[u8]) -> bool {
    objects
        .windows(payload.len())
        .any(|window| window == payload)
}

#[tokio::test]
async fn a_subscribe_fill_delivers_the_current_group_and_ends_with_fin() {
    // Arrange
    let served = served("fill-subscribe", Retention::For(Duration::from_secs(60))).await;
    write_group(&served, Bytes::from_static(b"older")).await;
    write_group(&served, Bytes::from_static(b"current")).await;

    // Act
    let _subscription = subscribe(&served, &[fill_of(CURRENT_GROUP)]).await;
    let objects = fill_stream(&served, 0).await.read_to_end().await.unwrap();

    // Assert
    assert!(carries(&objects, b"current"));
    assert!(!carries(&objects, b"older"));
}

#[tokio::test]
async fn an_update_fill_is_delivered_under_the_update_request_id() {
    // Arrange
    let served = served("fill-update", Retention::For(Duration::from_secs(60))).await;
    write_group(&served, Bytes::from_static(b"current")).await;
    let mut subscription = subscribe(&served, &[]).await;

    // Act
    update(&mut subscription, 2, &[fill_of(CURRENT_GROUP)]).await;
    let objects = fill_stream(&served, 2).await.read_to_end().await.unwrap();

    // Assert
    assert!(carries(&objects, b"current"));
}

#[tokio::test]
async fn an_empty_fill_range_opens_no_stream() {
    // Arrange
    let served = served("fill-empty", Retention::For(Duration::from_secs(60))).await;
    write_group(&served, Bytes::from_static(b"current")).await;
    let mut subscription = subscribe(&served, &[fill_of(NEXT_OBJECT)]).await;

    // Act
    update(&mut subscription, 2, &[fill_of(CURRENT_GROUP)]).await;

    // Assert: the first stream is the update's, so the SUBSCRIBE opened none
    fill_stream(&served, 2).await;
}

#[tokio::test]
async fn a_paused_subscription_opens_no_fill() {
    // Arrange
    let served = served("fill-paused", Retention::For(Duration::from_secs(60))).await;
    write_group(&served, Bytes::from_static(b"current")).await;
    let mut subscription = subscribe(&served, &[paused(1), fill_of(CURRENT_GROUP)]).await;

    // Act
    update(&mut subscription, 2, &[fill_of(CURRENT_GROUP)]).await;
    update(&mut subscription, 4, &[paused(0), fill_of(CURRENT_GROUP)]).await;

    // Assert: only the update that resumes the subscription is filled
    fill_stream(&served, 4).await;
}

#[tokio::test]
async fn cancelling_the_subscription_resets_its_open_fill() {
    // Arrange
    let served = served("fill-cancel", Retention::For(Duration::from_secs(60))).await;
    write_group(&served, Bytes::from(vec![0; UNREAD_PAYLOAD])).await;
    let mut subscription = subscribe(&served, &[fill_of(CURRENT_GROUP)]).await;
    let mut fill = fill_stream(&served, 0).await;

    // Act
    subscription.cancel().await;

    // Assert
    assert_eq!(fill.read_to_end().await, Err(CANCELLED));
}

#[tokio::test]
async fn stopping_a_fill_leaves_the_subscription_alive() {
    // Arrange
    let served = served("fill-stop", Retention::For(Duration::from_secs(60))).await;
    write_group(&served, Bytes::from(vec![0; UNREAD_PAYLOAD])).await;
    let mut subscription = subscribe(&served, &[fill_of(CURRENT_GROUP)]).await;
    let mut fill = fill_stream(&served, 0).await;

    // Act
    fill.stop();

    // Assert
    update(&mut subscription, 2, &[]).await;
}

#[tokio::test]
async fn a_fill_that_cannot_be_served_is_reset_after_its_header() {
    // Arrange: only the current group is retained
    let served = served("fill-failure", Retention::NewestOnly).await;
    write_group(&served, Bytes::from_static(b"evicted")).await;
    write_group(&served, Bytes::from_static(b"current")).await;

    // Act: Range from {7, 0} to the end of group 7
    let _subscription = subscribe(&served, &[fill_of(&[0x04, 7, 0, 0, 0])]).await;
    // A reset may overtake the FETCH_HEADER, so the header is not asserted.
    let mut fill = served.peer.accept_data_stream().await;

    // Assert
    assert_eq!(fill.read_to_end().await, Err(INTERNAL_ERROR));
}

#[tokio::test]
async fn a_fill_beyond_the_limit_is_refused_with_excessive_load() {
    // Arrange: as many fills as a subscription may have open
    let served = served("fill-limit", Retention::For(Duration::from_secs(60))).await;
    write_group(&served, Bytes::from(vec![0; UNREAD_PAYLOAD])).await;
    let mut subscription = subscribe(&served, &[fill_of(CURRENT_GROUP)]).await;
    let mut open = vec![fill_stream(&served, 0).await];
    for request_id in (1..MAX_OPEN_FILLS as u8).map(|fill| fill * 2) {
        update(&mut subscription, request_id, &[fill_of(CURRENT_GROUP)]).await;
        open.push(fill_stream(&served, u64::from(request_id)).await);
    }

    // Act
    send_update(&mut subscription, 40, &[fill_of(CURRENT_GROUP)]).await;
    let (message_type, payload) = subscription.response().await;

    // Assert
    assert_eq!(message_type, REQUEST_ERROR);
    assert_eq!(payload.first(), Some(&EXCESSIVE_LOAD));
}

#[tokio::test]
async fn an_application_that_takes_no_fill_keeps_its_subscription() {
    // Arrange: the application answers the SUBSCRIBE and drops its handler
    let (_peer, mut request, session, handler) = subscribed("fill-not-taken").await;
    handler.ok(0, ContentExists::False).await.unwrap();
    drop(handler);
    assert_eq!(request.response().await.0, SUBSCRIBE_OK);

    // Act / Assert: each update asks for a fill the application does not take,
    // one more of them than may be open at once with the SUBSCRIBE's
    for request_id in (1..=MAX_OPEN_FILLS as u8).map(|update| update * 2) {
        send_update(&mut request, request_id, &[fill_of(CURRENT_GROUP)]).await;
        let SessionEvent::SubscribeUpdate(update) = next_event(&session).await else {
            panic!("expected REQUEST_UPDATE");
        };
        update.ok(Some(location(3, 1)));
        drop(update);
        assert_eq!(request.response().await.0, REQUEST_OK, "{request_id}");
    }
}

#[tokio::test]
async fn publish_done_counts_the_fill_streams() {
    // Arrange: no subgroup stream is opened, as nothing is written after the
    // subscription
    let served = served("fill-publish-done", Retention::For(Duration::from_secs(60))).await;
    write_group(&served, Bytes::from_static(b"current")).await;
    let mut subscription = subscribe(&served, &[fill_of(CURRENT_GROUP)]).await;
    fill_stream(&served, 0).await.read_to_end().await.unwrap();

    // Act
    served
        .origin
        .end_track(&namespace(), &track())
        .await
        .unwrap();
    let (message_type, payload) = subscription.response().await;

    // Assert: Status Code, then Stream Count
    assert_eq!(message_type, PUBLISH_DONE);
    assert_eq!(payload.get(1), Some(&1));
}

/// A draft-23 session whose application answers the SUBSCRIBE itself, and the
/// peer's request.
async fn subscribed(name: &str) -> (RawPeer, RawRequestStream, Session, SubscribeHandler) {
    let (port, session) = spawn_server(name, Version::Draft23);
    let peer = RawPeer::connect(port, Version::Draft23, None).await;
    let session = session.await.unwrap();
    let request = peer
        .request(
            SUBSCRIBE,
            &[
                &[0],
                FULL_TRACK_NAME,
                &parameters(&[fill_of(CURRENT_GROUP)]),
            ]
            .concat(),
        )
        .await;
    let SessionEvent::Subscribe(handler) = next_event(&session).await else {
        panic!("expected SUBSCRIBE");
    };
    (peer, request, session, handler)
}

/// Answers the SUBSCRIBE of `subscribed` and ends the subscription, the fill
/// admitted and not opened.
async fn ended_before_its_fill_opens(
    session: &Session,
    handler: SubscribeHandler,
) -> (Fill, Subscription) {
    let alias = handler.ok(0, ContentExists::False).await.unwrap();
    let fill = handler.fill(Some(location(3, 1))).unwrap();
    let subscription = handler.into_subscription(alias);
    session
        .publisher()
        .publish_done(&subscription, PublishDoneCode::TrackEnded, 0, String::new())
        .await
        .unwrap();
    (fill, subscription)
}

/// PUBLISH_DONE's Stream Count, after its Status Code.
async fn stream_count(request: &mut RawRequestStream) -> u8 {
    let (message_type, payload) = request.response().await;
    assert_eq!(message_type, PUBLISH_DONE);
    payload[1]
}

#[tokio::test]
async fn a_fill_in_progress_is_completed_when_the_track_ends() {
    // Arrange: a fill blocked on flow control
    let served = served("fill-track-end", Retention::For(Duration::from_secs(60))).await;
    write_group(&served, Bytes::from(vec![0; UNREAD_PAYLOAD])).await;
    let mut subscription = subscribe(&served, &[fill_of(CURRENT_GROUP)]).await;
    let mut fill = fill_stream(&served, 0).await;

    // Act
    served
        .origin
        .end_track(&namespace(), &track())
        .await
        .unwrap();
    let objects = fill.read_to_end().await;

    // Assert: a FIN once every object is delivered, then PUBLISH_DONE
    assert!(objects.unwrap().len() > UNREAD_PAYLOAD);
    assert_eq!(stream_count(&mut subscription).await, 1);
}

#[tokio::test]
async fn a_fill_that_makes_no_progress_is_reset_before_publish_done() {
    // Arrange
    let served = served("fill-stalled", Retention::For(Duration::from_secs(60))).await;
    write_group(&served, Bytes::from(vec![0; UNREAD_PAYLOAD])).await;
    let mut subscription = subscribe(&served, &[fill_of(CURRENT_GROUP)]).await;
    let mut fill = fill_stream(&served, 0).await;

    // Act: nothing is read until PUBLISH_DONE arrives
    served
        .origin
        .end_track(&namespace(), &track())
        .await
        .unwrap();
    let count = stream_count(&mut subscription).await;

    // Assert
    assert_eq!(count, 1);
    assert_eq!(fill.read_to_end().await, Err(CANCELLED));
}

#[tokio::test]
async fn an_update_that_fails_while_publish_done_waits_ends_the_subscription_once() {
    // Arrange: PUBLISH_DONE waits for a fill blocked on flow control
    let served = served(
        "fill-failed-update",
        Retention::For(Duration::from_secs(60)),
    )
    .await;
    write_group(&served, Bytes::from(vec![0; UNREAD_PAYLOAD])).await;
    let mut subscription = subscribe(&served, &[fill_of(CURRENT_GROUP)]).await;
    let mut fill = fill_stream(&served, 0).await;
    served
        .origin
        .end_track(&namespace(), &track())
        .await
        .unwrap();

    // Act: a range filter, which this server advertises none of
    send_update(&mut subscription, 2, &[only_object(0)]).await;
    let messages = subscription.rest().await;

    // Assert: the failed update's PUBLISH_DONE replaces the track's
    let types = messages.iter().map(|(kind, _)| *kind).collect::<Vec<_>>();
    assert_eq!(types, [REQUEST_ERROR, PUBLISH_DONE]);
    assert_eq!(messages[1].1[0], UPDATE_FAILED);
    assert_eq!(fill.read_to_end().await, Err(CANCELLED));
}

#[tokio::test]
async fn cancelling_while_publish_done_waits_is_not_reported_as_unsubscribe() {
    // Arrange: PUBLISH_DONE waits for a fill not yet opened
    let (peer, mut request, session, handler) = subscribed("fill-cancel-ending").await;
    ended_before_its_fill_opens(&session, handler).await;

    // Act
    request.cancel().await;
    let _next = peer
        .request(
            SUBSCRIBE,
            &[&[2], FULL_TRACK_NAME, &parameters(&[])].concat(),
        )
        .await;

    // Assert: the application ended the subscription itself
    let event = next_event(&session).await;
    assert!(matches!(event, SessionEvent::Subscribe(_)), "{event:?}");
}

#[tokio::test]
async fn publish_done_waits_for_a_fill_admitted_and_not_yet_opened() {
    // Arrange
    let (peer, mut request, session, handler) = subscribed("fill-not-opened").await;
    let (fill, _subscription) = ended_before_its_fill_opens(&session, handler).await;

    // Act
    let response = session
        .publisher()
        .create_fetch_stream(fill.request_id)
        .await
        .unwrap();
    response.close().await.unwrap();

    // Assert: SUBSCRIBE_OK, then PUBLISH_DONE counting the fill
    peer.accept_data_stream().await.read_to_end().await.unwrap();
    assert_eq!(request.response().await.0, SUBSCRIBE_OK);
    assert_eq!(stream_count(&mut request).await, 1);
}

#[tokio::test]
async fn a_fill_never_opened_is_opened_reset_and_counted_before_publish_done() {
    // Arrange
    let (peer, mut request, session, handler) = subscribed("fill-never-opened").await;

    // Act
    ended_before_its_fill_opens(&session, handler).await;
    let mut fill = peer.accept_data_stream().await;

    // Assert: §3.4.1, the failed fill has its stream; a reset may overtake the header
    assert_eq!(fill.read_to_end().await, Err(CANCELLED));
    assert_eq!(request.response().await.0, SUBSCRIBE_OK);
    assert_eq!(stream_count(&mut request).await, 1);
}

#[tokio::test]
async fn an_update_that_crosses_publish_done_asks_for_no_fill() {
    // Arrange: a subscription that has ended
    let (port, session) = spawn_server("fill-after-publish-done", Version::Draft23);
    let peer = RawPeer::connect(port, Version::Draft23, None).await;
    let session = session.await.unwrap();
    let mut request = peer
        .request(
            SUBSCRIBE,
            &[&[0], FULL_TRACK_NAME, &parameters(&[])].concat(),
        )
        .await;
    let SessionEvent::Subscribe(handler) = next_event(&session).await else {
        panic!("expected SUBSCRIBE");
    };
    let alias = handler.ok(0, ContentExists::False).await.unwrap();
    session
        .publisher()
        .publish_done(
            &handler.into_subscription(alias),
            PublishDoneCode::TrackEnded,
            0,
            String::new(),
        )
        .await
        .unwrap();
    assert_eq!(request.response().await.0, SUBSCRIBE_OK);
    assert_eq!(stream_count(&mut request).await, 0);

    // Act: the subscriber wrote the update before it read PUBLISH_DONE
    send_update(&mut request, 2, &[fill_of(CURRENT_GROUP)]).await;
    let SessionEvent::SubscribeUpdate(update) = next_event(&session).await else {
        panic!("expected REQUEST_UPDATE");
    };

    // Assert: draft-23 §9.9, no stream of the subscription follows PUBLISH_DONE
    assert_eq!(update.fill(Some(location(3, 1))), None);
}

#[tokio::test]
async fn a_parameter_that_cannot_be_in_fill_parameters_closes_the_session() {
    // Arrange
    let served = served("fill-unlisted", Retention::NewestOnly).await;
    let mut payload = vec![0];
    payload.extend_from_slice(FULL_TRACK_NAME);
    payload.extend(parameters(&[(FILL_PARAMETERS, parameters(&[paused(1)]))]));

    // Act
    let _request = served.peer.request(SUBSCRIBE, &payload).await;

    // Assert
    assert_eq!(served.peer.closed_code().await, Some(INVALID_PARAMETER));
}

#[tokio::test]
async fn a_publish_with_fill_parameters_is_answered() {
    // Arrange: Request ID, Full Track Name, Track Alias, FILL_PARAMETERS
    let served = served("fill-publish", Retention::NewestOnly).await;
    let mut payload = vec![0];
    payload.extend_from_slice(FULL_TRACK_NAME);
    payload.push(1);
    payload.extend(parameters(&[fill_of(CURRENT_GROUP)]));

    // Act
    let mut request = served.peer.request(PUBLISH, &payload).await;

    // Assert: the session stays up and answers the request
    let (message_type, _) = request.response().await;
    assert!(matches!(message_type, REQUEST_OK | REQUEST_ERROR));
}

fn fill_object(object_id: u64, status: ObjectStatus) -> Object {
    Object {
        location: location(FIRST_GROUP_ID, object_id),
        forwarding: ForwardingPreference::Subgroup { subgroup_id: 0 },
        publisher_priority: 128,
        status,
        extension_headers: Default::default(),
        payload: Bytes::new(),
        ends_group: false,
    }
}

/// The fill of `subscribed`, accepted, with its stream opened by the
/// application.
async fn opened_fill(
    session: &Session,
    handler: SubscribeHandler,
) -> (Subscription, FetchDataSender) {
    let alias = handler.ok(0, ContentExists::False).await.unwrap();
    let fill = handler.fill(Some(location(3, 1))).unwrap();
    let response = session
        .publisher()
        .create_fetch_stream(fill.request_id)
        .await
        .unwrap();
    (handler.into_subscription(alias), response)
}

/// A second SUBSCRIBE of `peer`, Request ID 2 of ("ns", "other").
async fn subscribe_other(
    peer: &RawPeer,
    session: &Session,
    with: &[(u8, Vec<u8>)],
) -> (RawRequestStream, SubscribeHandler) {
    let request = peer
        .request(
            SUBSCRIBE,
            &[&[2][..], b"\x01\x02ns\x05other", &parameters(with)].concat(),
        )
        .await;
    let SessionEvent::Subscribe(handler) = next_event(session).await else {
        panic!("expected SUBSCRIBE");
    };
    (request, handler)
}

#[tokio::test]
async fn cancelling_one_subscription_leaves_the_fills_of_another_open() {
    // Arrange: two subscriptions, each with an open fill
    let (peer, mut first, session, handler) = subscribed("fill-two-cancelled").await;
    let (_first_subscription, _first_response) = opened_fill(&session, handler).await;
    let mut first_fill = peer.accept_data_stream().await;
    let (mut second, handler) = subscribe_other(&peer, &session, &[fill_of(CURRENT_GROUP)]).await;
    let (_second_subscription, _second_response) = opened_fill(&session, handler).await;
    let mut second_fill = peer.accept_data_stream().await;

    // Act / Assert: §3.4.1, each cancellation resets the fill of its own
    first.cancel().await;
    assert_eq!(first_fill.read_to_end().await, Err(CANCELLED));
    second.cancel().await;
    assert_eq!(second_fill.read_to_end().await, Err(CANCELLED));
}

#[tokio::test]
async fn publish_done_does_not_wait_for_the_fill_of_another_subscription() {
    // Arrange: the first subscription's fill stays open
    let (peer, _first, session, handler) = subscribed("fill-two-done").await;
    let (_first_subscription, _first_response) = opened_fill(&session, handler).await;
    let (mut second, handler) = subscribe_other(&peer, &session, &[]).await;
    let alias = handler.ok(0, ContentExists::False).await.unwrap();

    // Act
    session
        .publisher()
        .publish_done(
            &handler.into_subscription(alias),
            PublishDoneCode::TrackEnded,
            0,
            String::new(),
        )
        .await
        .unwrap();

    // Assert
    assert_eq!(second.response().await.0, SUBSCRIBE_OK);
    assert_eq!(stream_count(&mut second).await, 0);
}

#[tokio::test]
async fn a_stalled_fill_the_application_was_not_given_opens_no_stream() {
    // Arrange: an update asks for a fill the application has not taken yet
    let (port, session) = spawn_server("fill-not-given", Version::Draft23);
    let peer = RawPeer::connect(port, Version::Draft23, None).await;
    let session = session.await.unwrap();
    let mut request = peer
        .request(
            SUBSCRIBE,
            &[&[0], FULL_TRACK_NAME, &parameters(&[])].concat(),
        )
        .await;
    let SessionEvent::Subscribe(handler) = next_event(&session).await else {
        panic!("expected SUBSCRIBE");
    };
    let alias = handler.ok(0, ContentExists::False).await.unwrap();
    let subscription = handler.into_subscription(alias);
    send_update(&mut request, 2, &[fill_of(CURRENT_GROUP)]).await;
    let SessionEvent::SubscribeUpdate(update) = next_event(&session).await else {
        panic!("expected REQUEST_UPDATE");
    };
    update.ok(None);
    assert_eq!(request.response().await.0, SUBSCRIBE_OK);
    assert_eq!(request.response().await.0, REQUEST_OK);

    // Act
    session
        .publisher()
        .publish_done(&subscription, PublishDoneCode::TrackEnded, 0, String::new())
        .await
        .unwrap();
    let count = stream_count(&mut request).await;

    // Assert
    assert_eq!(count, 0);
    drop(update);
}

#[tokio::test]
async fn a_fill_that_wrote_since_the_last_look_is_not_reset_as_stalled() {
    // Arrange
    let (_peer, _request, session, handler) = subscribed("fill-progress").await;
    let (_subscription, response) = opened_fill(&session, handler).await;
    let connection = session.publisher().session.connection();
    let channel = ControlChannel::of(&connection);
    let written = || {
        channel
            .requests()
            .fills
            .iter()
            .map(|(request_id, fill)| (*request_id, fill.written()))
            .collect::<HashMap<_, _>>()
    };
    let before = written();
    response
        .send_object(&fill_object(0, ObjectStatus::Normal))
        .await
        .unwrap();

    // Act / Assert: it made progress, then none
    channel.reset_stalled_fills(&before).await;
    assert_eq!(written().len(), 1);
    channel.reset_stalled_fills(&written()).await;
    assert_eq!(written().len(), 0);
}

#[tokio::test]
async fn cancelling_a_fill_response_frees_its_place() {
    // Arrange
    let (_peer, _request, session, handler) = subscribed("fill-response-cancel").await;
    let (_subscription, response) = opened_fill(&session, handler).await;

    // Act
    response.cancel().await.unwrap();

    // Assert: PUBLISH_DONE has no fill left to wait for
    let connection = session.publisher().session.connection();
    assert!(ControlChannel::of(&connection).requests().fills.is_empty());
}

#[tokio::test]
async fn completed_fills_free_their_places_for_later_ones() {
    // Arrange
    let served = served("fill-places", Retention::For(Duration::from_secs(60))).await;
    write_group(&served, Bytes::from_static(b"current")).await;
    let mut subscription = subscribe(&served, &[]).await;

    // Act / Assert: more fills than may be open at once, one after the other
    for request_id in (1..=MAX_OPEN_FILLS as u8 + 2).map(|fill| fill * 2) {
        update(&mut subscription, request_id, &[fill_of(CURRENT_GROUP)]).await;
        fill_stream(&served, u64::from(request_id))
            .await
            .read_to_end()
            .await
            .unwrap();
    }
}

#[tokio::test]
async fn an_object_left_out_of_a_fill_keeps_the_end_of_group_unwritten() {
    // draft-23 §11.4.2.2: the indicator would claim the object before it ends
    // the group
    for omits in [false, true] {
        // Arrange
        let (peer, _request, session, handler) = subscribed("fill-omitted").await;
        let (_subscription, response) = opened_fill(&session, handler).await;
        let mut fill = peer.accept_data_stream().await;
        response
            .send_object(&fill_object(0, ObjectStatus::Normal))
            .await
            .unwrap();

        // Act
        if omits {
            response.omit_object().await;
        }
        response
            .send_object(&fill_object(2, ObjectStatus::EndOfGroup))
            .await
            .unwrap();
        response.close().await.unwrap();
        let bytes = fill.read_to_end().await.unwrap();

        // Assert: End of Group is 0x80 as a two-byte integer
        assert_eq!(bytes.ends_with(&[0x80, 0x80]), !omits, "{bytes:?}");
    }
}

/// Group IDs at both ends of their range, where Relative Start saturates.
fn group() -> impl Strategy<Value = u64> {
    prop_oneof![0..4u64, u64::MAX - 3..=u64::MAX]
}

/// OBJECTID_FILTER (0x26) of SetID 0 and one range from `start` to `start`.
fn only_object(start: u8) -> (u8, Vec<u8>) {
    (0x26, vec![3, 0, start, 0])
}

/// The Object ID ranges of the fill a SUBSCRIBE with these filters asks for.
async fn filled_objects(subscribed: Option<u8>, filled: Option<u8>) -> Vec<(u64, u64)> {
    let (port, session) = spawn_server_advertising("fill-filters", Version::Draft23, 1);
    let peer = RawPeer::connect(port, Version::Draft23, None).await;
    let session = session.await.unwrap();
    let mut inner = vec![(LOCATION_FILTER, CURRENT_GROUP.to_vec())];
    inner.extend(filled.map(only_object));
    let mut outer = vec![(FILL_PARAMETERS, parameters(&inner))];
    outer.extend(subscribed.map(only_object));
    let _request = peer
        .request(
            SUBSCRIBE,
            &[&[0], FULL_TRACK_NAME, &parameters(&outer)].concat(),
        )
        .await;
    let SessionEvent::Subscribe(handler) = next_event(&session).await else {
        panic!("expected SUBSCRIBE");
    };
    let fill = handler.fill(Some(location(3, 1))).unwrap();
    fill.range_filters
        .iter()
        .flat_map(|filter| filter.ranges())
        .map(|range| (*range.start(), *range.end()))
        .collect()
}

#[tokio::test]
async fn a_fill_inherits_the_range_filters_it_does_not_replace() {
    // Act / Assert: §3.4, parameters inside FILL_PARAMETERS override the
    // subscription's
    assert_eq!(filled_objects(Some(0), None).await, [(0, 0)]);
    assert_eq!(filled_objects(Some(0), Some(2)).await, [(2, 2)]);
    assert_eq!(filled_objects(None, Some(2)).await, [(2, 2)]);
}

proptest! {
    #[test]
    fn a_relative_start_counts_groups_back_from_the_largest_group(
        groups in prop_oneof![0..6u64, any::<u64>()],
        largest in (group(), 0..4u64),
    ) {
        // Arrange
        let largest = location(largest.0, largest.1);

        // Act
        let range = fill_range(LocationFilter::RelativeStart(groups), largest);

        // Assert: {Largest.Group + 1 - StartGroup, 0} up to the Largest Object
        let expected = groups.checked_sub(1).map(|back| {
            (
                location(largest.group_id.saturating_sub(back), 0),
                largest.end_after(),
            )
        });
        prop_assert_eq!(range, expected);
    }

    #[test]
    fn an_absolute_start_is_filled_only_up_to_the_largest_object(
        start in (group(), 0..4u64),
        largest in (group(), 0..4u64),
    ) {
        // Arrange
        let (start, largest) = (location(start.0, start.1), location(largest.0, largest.1));

        // Act
        let range = fill_range(LocationFilter::AbsoluteStart(start), largest);

        // Assert: a start beyond the Largest Object is an empty range
        prop_assert_eq!(range, (start <= largest).then(|| (start, largest.end_after())));
    }
}
