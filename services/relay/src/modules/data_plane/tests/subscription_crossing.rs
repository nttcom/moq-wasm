//! A viewer's SUBSCRIBE and the relay's PUBLISH of the same track crossing on
//! the viewer's session, which also holds a SUBSCRIBE_TRACKS matching it
//! (draft-18 §5.1, draft-23 §3.1). The viewer is a raw peer, so that each test
//! fixes which of the two the relay has sent or read first.

use std::sync::Arc;

use bytes::Bytes;
use moqt::{
    Session, SessionEvent, Version,
    object::ContentExists,
    publish::{GroupBoundary, OriginalPublisher, OutgoingObject, Retention},
    test_support::{RawPeer, RawRequestStream},
};

use crate::modules::{
    auth::test_support::{RunningRelay, app_token, connect_client, spawn_relay_offering},
    cascading::route_registry::NoopRelayRouteRegistry,
    domain::{session_id::SessionId, track_key::TrackName},
    test_support::{
        mock_session::wait_until,
        ns,
        relay_clients::{NAMESPACE, TRACK, next_event, publish_namespace},
        within,
    },
};

const REQUEST_ERROR: u64 = 0x5;
const REQUEST_OK: u64 = 0x7;
const SUBSCRIBE: u64 = 0x3;
const SUBSCRIBE_OK: u64 = 0x4;
const PUBLISH: u64 = 0x1D;
const SUBSCRIBE_TRACKS: u64 = 0x51;
const NOT_SUPPORTED: u8 = 0x3;
const DUPLICATE_SUBSCRIPTION: u8 = 0x19;

/// Request ID 0, Track Namespace Prefix "APP/room", no parameters.
const SUBSCRIBE_TRACKS_ROOM: &[u8] = b"\x00\x02\x03APP\x04room\x00";
/// Request ID 2, "APP/room", "video", no parameters.
const SUBSCRIBE_VIDEO: &[u8] = b"\x02\x02\x03APP\x04room\x05video\x00";
const NO_PARAMETERS: &[u8] = &[0];
const GROUPS: [&[u8]; 3] = [b"group-a", b"group-b", b"group-c"];
const OTHER_TRACK: &str = "audio";

/// A relay and a viewer whose SUBSCRIBE_TRACKS it has accepted.
struct Viewer {
    relay: RunningRelay,
    peer: RawPeer,
    _subscribe_tracks: RawRequestStream,
}

async fn viewer_of_the_room(version: Version) -> Viewer {
    let relay = spawn_relay_offering(
        app_token(Some(""), Some("")),
        Arc::new(NoopRelayRouteRegistry),
        &[Version::Draft23, Version::Draft18],
    );
    let peer = RawPeer::connect(relay.port, version, Some("jwt")).await;
    let mut subscribe_tracks = peer.request(SUBSCRIBE_TRACKS, SUBSCRIBE_TRACKS_ROOM).await;
    assert_eq!(subscribe_tracks.response().await.0, REQUEST_OK);
    Viewer {
        relay,
        peer,
        _subscribe_tracks: subscribe_tracks,
    }
}

/// A publisher that starts the track with a PUBLISH of its own.
struct PublishingPublisher {
    session: Arc<Session>,
    origin: OriginalPublisher,
}

impl PublishingPublisher {
    async fn connect(relay: &RunningRelay) -> Self {
        let session = Arc::new(connect_client(relay).await);
        let origin = OriginalPublisher::default();
        tokio::spawn({
            let (session, origin) = (session.clone(), origin.clone());
            async move {
                while let Ok(event) = session.receive_event().await {
                    origin.handle(event).await;
                }
            }
        });
        Self { session, origin }
    }

    async fn publish(&self, track: &str) {
        let (namespace, track) = (ns(NAMESPACE), TrackName::from(track));
        self.origin
            .ensure_track(&namespace, &track, 0, Retention::NewestOnly)
            .await
            .unwrap();
        within(self.origin.publish(&self.session, &namespace, &track))
            .await
            .unwrap();
    }

    async fn write_groups(&self) {
        let (namespace, track) = (ns(NAMESPACE), TrackName::from(TRACK));
        for payload in GROUPS {
            let object = OutgoingObject::plain(GroupBoundary::Next, Bytes::from_static(payload));
            self.origin.write(&namespace, &track, object).await.unwrap();
        }
        self.origin.end_group(&namespace, &track).await.unwrap();
    }
}

/// The next request the relay opens, which is the PUBLISH of `track`, and its
/// Track Alias.
async fn accept_publish(peer: &RawPeer, track: &str) -> (RawRequestStream, u64) {
    let mut publish = peer.accept_request().await;
    let (message_type, payload) = publish.response().await;
    assert_eq!(message_type, PUBLISH);
    // Request ID, Track Namespace, Track Name, then the Track Alias; every
    // integer here is below 128, so one byte.
    let name = [
        b"\x02\x03APP\x04room".as_slice(),
        &[track.len() as u8],
        track.as_bytes(),
    ]
    .concat();
    let after_request_id = &payload[1..];
    assert!(after_request_id.starts_with(&name), "{payload:?}");
    (publish, u64::from(after_request_id[name.len()]))
}

/// The Track Alias of the SUBSCRIBE_OK.
async fn subscribe_ok_alias(subscribe: &mut RawRequestStream) -> u64 {
    let (message_type, payload) = subscribe.response().await;
    assert_eq!(message_type, SUBSCRIBE_OK, "{payload:?}");
    u64::from(payload[0])
}

async fn refuse(request: &mut RawRequestStream, code: u8) {
    // Error Code, Retry Interval 0, Error Reason
    let reason = b"duplicate subscription";
    let payload = [&[code, 0, reason.len() as u8], reason.as_slice()].concat();
    request.send(REQUEST_ERROR, &payload).await;
}

/// Each group reaches the viewer once, all under `alias`.
async fn assert_each_group_once(peer: &RawPeer, alias: u64) {
    let mut received = Vec::new();
    for _ in GROUPS {
        let mut stream = peer.accept_data_stream().await;
        assert_eq!(stream.header().await.1, alias);
        let objects = stream.read_to_end().await.unwrap();
        let group = GROUPS
            .iter()
            .find(|payload| objects.windows(payload.len()).any(|w| w == **payload));
        received.push(*group.expect("a stream without a payload of the track"));
    }
    received.sort();
    assert_eq!(received, GROUPS);
}

/// The session of the one viewer the relay holds for the track, once no PUBLISH
/// to it is still unanswered.
async fn only_video_consumer(relay: &RunningRelay) -> SessionId {
    let directory = relay.server.directory();
    let video_consumers = || {
        directory
            .downstream_subscription_states()
            .into_iter()
            .filter(|state| state.track_key.track_name == TRACK)
            .map(|state| state.subscriber_session_id)
            .collect::<Vec<_>>()
    };
    wait_until(|| {
        let consumers = video_consumers();
        consumers.len() == 1 && !directory.has_forwarded_publish_in_flight(consumers[0])
    })
    .await
    .unwrap_or_else(|_| panic!("video consumers: {:?}", video_consumers()));
    video_consumers()[0]
}

async fn assert_no_consumer_left(relay: &RunningRelay) {
    let directory = relay.server.directory();
    wait_until(|| directory.downstream_subscription_states().is_empty())
        .await
        .expect("the viewer left and the relay still holds its subscription");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_draft18_subscribe_crossing_the_relays_publish_is_refused_and_the_publish_delivers() {
    // Arrange: the relay has sent its PUBLISH, which the viewer leaves unanswered
    let viewer = viewer_of_the_room(Version::Draft18).await;
    let publisher = PublishingPublisher::connect(&viewer.relay).await;
    publisher.publish(TRACK).await;
    let (mut publish, alias) = accept_publish(&viewer.peer, TRACK).await;

    // Act: the SUBSCRIBE crosses it
    let mut subscribe = viewer.peer.request(SUBSCRIBE, SUBSCRIBE_VIDEO).await;
    let (answer, error) = subscribe.response().await;
    publish.send(REQUEST_OK, NO_PARAMETERS).await;

    // Assert: draft-18 §5.1
    assert_eq!((answer, error[0]), (REQUEST_ERROR, DUPLICATE_SUBSCRIPTION));
    only_video_consumer(&viewer.relay).await;
    publisher.write_groups().await;
    assert_each_group_once(&viewer.peer, alias).await;
    let relay = viewer.relay;
    drop((viewer.peer, publish, subscribe, viewer._subscribe_tracks));
    assert_no_consumer_left(&relay).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_draft23_subscribe_crossing_the_relays_publish_delivers_and_the_publish_is_declined() {
    // Arrange: the relay has sent its PUBLISH, which the viewer leaves unanswered
    let viewer = viewer_of_the_room(Version::Draft23).await;
    let publisher = PublishingPublisher::connect(&viewer.relay).await;
    publisher.publish(TRACK).await;
    let (mut publish, publish_alias) = accept_publish(&viewer.peer, TRACK).await;

    // Act: the SUBSCRIBE crosses it, so the viewer declines the PUBLISH
    let mut subscribe = viewer.peer.request(SUBSCRIBE, SUBSCRIBE_VIDEO).await;
    let alias = subscribe_ok_alias(&mut subscribe).await;
    refuse(&mut publish, NOT_SUPPORTED).await;

    // Assert: draft-23 §3.1
    assert_ne!(alias, publish_alias);
    only_video_consumer(&viewer.relay).await;
    publisher.write_groups().await;
    assert_each_group_once(&viewer.peer, alias).await;
    let relay = viewer.relay;
    drop((viewer.peer, publish, subscribe, viewer._subscribe_tracks));
    assert_no_consumer_left(&relay).await;
}

/// The viewer's SUBSCRIBE reaches the relay first and waits there: an announced
/// publisher leaves the relay's SUBSCRIBE unanswered, which shows the relay has
/// read the viewer's.
struct PendingViewerSubscribe {
    viewer: Viewer,
    subscribe: RawRequestStream,
    announcer: Session,
    upstream_subscribe: moqt::subscribe::SubscribeHandler,
    publisher: PublishingPublisher,
}

async fn pending_viewer_subscribe(version: Version) -> PendingViewerSubscribe {
    let viewer = viewer_of_the_room(version).await;
    let announcer = connect_client(&viewer.relay).await;
    publish_namespace(&announcer, NAMESPACE).await;
    let publisher = PublishingPublisher::connect(&viewer.relay).await;
    let subscribe = viewer.peer.request(SUBSCRIBE, SUBSCRIBE_VIDEO).await;
    let SessionEvent::Subscribe(upstream_subscribe) = next_event(&announcer).await else {
        panic!("expected the relay's SUBSCRIBE");
    };
    PendingViewerSubscribe {
        viewer,
        subscribe,
        announcer,
        upstream_subscribe,
        publisher,
    }
}

/// The viewer leaves; the relay then lets go of the upstream SUBSCRIBE that the
/// announcer answers only now.
async fn assert_released(pending: PendingViewerSubscribe) {
    let PendingViewerSubscribe {
        viewer,
        subscribe,
        announcer,
        upstream_subscribe,
        publisher: _publisher,
    } = pending;
    let relay = viewer.relay;
    drop((viewer.peer, subscribe, viewer._subscribe_tracks));
    assert_no_consumer_left(&relay).await;
    upstream_subscribe
        .ok(0, ContentExists::False)
        .await
        .unwrap();
    let event = next_event(&announcer).await;
    assert!(matches!(event, SessionEvent::Unsubscribe(_)), "{event:?}");
}

/// The relay sends no PUBLISH for a track the viewer has already subscribed
/// to, so the next one the viewer gets is of another track. draft-18 §5.1
/// forbids the second subscription; draft-23 §3.1 allows it, and the relay lets
/// the SUBSCRIBE deliver the track all the same.
async fn subscribe_read_before_the_publish(version: Version) {
    // Arrange
    let mut pending = pending_viewer_subscribe(version).await;

    // Act: the track is PUBLISHed while the SUBSCRIBE waits
    pending.publisher.publish(TRACK).await;
    let alias = subscribe_ok_alias(&mut pending.subscribe).await;
    pending.publisher.publish(OTHER_TRACK).await;
    let (mut other, _) = accept_publish(&pending.viewer.peer, OTHER_TRACK).await;
    refuse(&mut other, NOT_SUPPORTED).await;

    // Assert
    only_video_consumer(&pending.viewer.relay).await;
    pending.publisher.write_groups().await;
    assert_each_group_once(&pending.viewer.peer, alias).await;
    drop(other);
    assert_released(pending).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_draft18_subscribe_read_before_the_publish_delivers_and_no_publish_is_sent() {
    subscribe_read_before_the_publish(Version::Draft18).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_draft23_subscribe_read_before_the_publish_delivers_and_no_publish_is_sent() {
    subscribe_read_before_the_publish(Version::Draft23).await;
}
