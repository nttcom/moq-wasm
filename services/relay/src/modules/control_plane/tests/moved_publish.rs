//! A PUBLISHed track whose publisher moves to another relay in the middle of a
//! group (`moqt` session migration).

use std::{sync::Arc, time::Duration};

use bytes::Bytes;
use moqt::{
    Session, TrackReader, Version,
    publish::{GroupBoundary, OriginalPublisher, OutgoingObject, Retention},
    subscribe::{FilterType, SubscribeOption},
};

use crate::modules::{
    auth::{
        test_support::{RunningRelay, app_token, connect_following_go_away, spawn_relay_offering},
        verified_token::VerifiedToken,
    },
    cascading::route_registry::NoopRelayRouteRegistry,
    domain::track_key::{TrackKey, TrackName},
    test_support::{
        ns,
        relay_clients::{
            NAMESPACE, TRACK, fetch_current_group, publish_namespace, subscribe_track,
        },
        within,
    },
};

fn relay(version: Version) -> RunningRelay {
    let token: VerifiedToken = app_token(Some(""), Some(""));
    spawn_relay_offering(token, Arc::new(NoopRelayRouteRegistry), &[version])
}

async fn write(origin: &OriginalPublisher, group: GroupBoundary, payload: &'static str) {
    let object = OutgoingObject::plain(group, Bytes::from_static(payload.as_bytes()));
    origin
        .write(&ns(NAMESPACE), &TrackName::from(TRACK), object)
        .await
        .unwrap();
}

/// A session that follows GOAWAY and has PUBLISHed the track in Forward State 1.
async fn publish_track(
    relay: &RunningRelay,
    version: Version,
) -> (Arc<Session>, OriginalPublisher) {
    let session = Arc::new(connect_following_go_away(relay, version).await);
    let origin = OriginalPublisher::default();
    let (namespace, track) = (ns(NAMESPACE), TrackName::from(TRACK));
    let retention = Retention::For(Duration::from_secs(3600));
    origin
        .ensure_track(&namespace, &track, 0, retention)
        .await
        .unwrap();
    publish_namespace(&session, NAMESPACE).await;
    let (serving, events) = (origin.clone(), session.clone());
    tokio::spawn(async move {
        while let Ok(event) = events.receive_event().await {
            serving.handle(event).await;
        }
    });
    within(origin.publish(&session, &namespace, &track))
        .await
        .unwrap();
    (session, origin)
}

async fn reader(session: &Session, filter_type: FilterType) -> (moqt::Subscription, TrackReader) {
    let option = SubscribeOption {
        filter_type,
        ..Default::default()
    };
    let subscription = subscribe_track(session, option).await;
    let receiver = within(session.subscriber().accept_data_receiver(&subscription))
        .await
        .unwrap();
    (subscription, TrackReader::new(receiver))
}

async fn next_object(reader: &mut TrackReader) -> (u64, u64, Bytes) {
    let object = within(reader.next_object())
        .await
        .unwrap()
        .expect("track still open");
    (object.group_id, object.object_id, object.payload)
}

fn object(group_id: u64, object_id: u64, payload: &'static str) -> (u64, u64, Bytes) {
    (group_id, object_id, Bytes::from_static(payload.as_bytes()))
}

/// Two relays and a track whose publisher moved from the first to the second
/// while group 0 was open.
struct MovedMidGroup {
    _previous: RunningRelay,
    relay: RunningRelay,
    _publisher: Arc<Session>,
    origin: OriginalPublisher,
}

async fn moved_mid_group(version: Version) -> MovedMidGroup {
    let (previous, next) = (relay(version), relay(version));
    let (publisher, origin) = publish_track(&previous, version).await;
    write(&origin, GroupBoundary::Next, "g0-key").await;
    previous
        .server
        .go_away_clients(&format!("moqt://127.0.0.1:{}", next.port))
        .await;
    let key = TrackKey::new(ns(NAMESPACE), TrackName::from(TRACK));
    within(async {
        while !next.server.directory().has_client_published_track(&key) {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await;
    // Waits for the move to commit.
    publish_namespace(&publisher, "APP/after-the-move").await;
    MovedMidGroup {
        _previous: previous,
        relay: next,
        _publisher: publisher,
        origin,
    }
}

#[tokio::test]
async fn a_next_group_viewer_of_a_track_moved_mid_group_starts_at_a_whole_group() {
    for version in [Version::Draft14, Version::Draft18] {
        // Arrange
        let moved = moved_mid_group(version).await;
        let viewer = connect_following_go_away(&moved.relay, version).await;
        let (_, mut next_group) = reader(&viewer, FilterType::NextGroupStart).await;

        // Act
        write(&moved.origin, GroupBoundary::Within, "g0-delta").await;
        write(&moved.origin, GroupBoundary::Next, "g1-key").await;
        let first = next_object(&mut next_group).await;

        // Assert
        assert_eq!(first, object(1, 0, "g1-key"), "{version:?}");
    }
}

#[tokio::test]
async fn a_latest_viewer_of_a_track_moved_mid_group_fetches_the_start_of_the_group() {
    for version in [Version::Draft14, Version::Draft18] {
        // Arrange
        let moved = moved_mid_group(version).await;
        let viewer = connect_following_go_away(&moved.relay, version).await;
        let (subscription, mut latest) = reader(&viewer, FilterType::LargestObject).await;

        // Act
        let joined = within(fetch_current_group(&viewer, &subscription)).await;
        write(&moved.origin, GroupBoundary::Within, "g0-delta").await;
        let live = next_object(&mut latest).await;

        // Assert
        let joined: Vec<_> = joined
            .into_iter()
            .map(|object| (object.location.group_id, object.location.object_id))
            .collect();
        assert_eq!(joined, [(0, 0)], "{version:?}");
        assert_eq!(live, object(0, 1, "g0-delta"), "{version:?}");
    }
}
