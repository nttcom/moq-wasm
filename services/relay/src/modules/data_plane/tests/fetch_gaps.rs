//! What a draft-23 FETCH response says about the objects it does not carry.

use std::sync::Arc;

use bytes::Bytes;
use moqt::{
    SessionEvent, Version,
    fetch::{Fetch, FetchOption},
    object::{ForwardingPreference, Location, Object, ObjectStatus},
    publish::{GroupBoundary, OriginalPublisher, OutgoingObject, Retention},
    test_support::{RawDataStream, RawPeer, RawRequestStream},
};

use crate::modules::{
    auth::test_support::{
        RunningRelay, app_token, connect_draft18_client, connect_draft23_client,
        spawn_relay_offering,
    },
    cascading::route_registry::NoopRelayRouteRegistry,
    domain::track_key::TrackName,
    test_support::{
        ns,
        relay_clients::{NAMESPACE, TRACK, TrackPublisher, next_event, publish_namespace},
        within,
    },
};

const FETCH: u64 = 0x16;
const REQUEST_OK: u64 = 0x7;
const FETCH_HEADER: u64 = 0x5;
/// "APP/room", "video" (draft-23 §9.6), after the Request ID.
const TRACK_FIELDS: &[u8] = b"\x02\x03APP\x04room\x05video";
/// End of Timed-Out Range (0x20C) as a vi64.
const TIMED_OUT_RANGE: [u8; 2] = [0x82, 0x0C];

fn relay() -> RunningRelay {
    spawn_relay_offering(
        app_token(Some(""), Some("")),
        Arc::new(NoopRelayRouteRegistry),
        &[Version::Draft23, Version::Draft18],
    )
}

async fn fetch(peer: &RawPeer, request_id: u8, parameters: &[u8]) -> RawRequestStream {
    let mut request = peer
        .request(FETCH, &[&[request_id], TRACK_FIELDS, parameters].concat())
        .await;
    assert_eq!(request.response().await.0, REQUEST_OK);
    request
}

/// The entries of the FETCH response to `request_id`, to the FIN.
async fn fetch_response(peer: &RawPeer, request_id: u8) -> Vec<u8> {
    let mut stream: RawDataStream = peer.accept_data_stream().await;
    assert_eq!(stream.header().await, (FETCH_HEADER, u64::from(request_id)));
    stream.read_to_end().await.unwrap().to_vec()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_fetch_that_may_not_wait_reports_what_the_relay_lacks_as_timed_out() {
    // Arrange: after a FETCH from group 1, the relay holds that group only
    let relay = relay();
    let keep = Retention::For(std::time::Duration::from_secs(60));
    let publisher =
        TrackPublisher::serve_retaining(&relay, OriginalPublisher::default(), keep).await;
    for payload in [b"group-a", b"group-b"] {
        publisher
            .origin
            .write(
                &ns(NAMESPACE),
                &TrackName::from(TRACK),
                OutgoingObject::plain(GroupBoundary::Next, Bytes::from_static(payload)),
            )
            .await
            .unwrap();
    }
    let peer = RawPeer::connect(relay.port, Version::Draft23, Some("jwt")).await;
    // LOCATION_FILTER (0x21): from {1, 0}
    let _first = fetch(&peer, 0, &[1, 0x21, 0x03, 1, 0, 0]).await;
    fetch_response(&peer, 0).await;

    // Act: the whole track with FILL_TIMEOUT (0x0A) 0
    let _second = fetch(&peer, 2, &[1, 0x0A, 0]).await;
    let response = fetch_response(&peer, 2).await;

    // Assert: draft-23 §9.19.5, group 0 is a Timed-Out gap
    assert_eq!(response[..2], TIMED_OUT_RANGE, "{response:?}");
    assert!(response.windows(7).any(|window| window == b"group-b"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_fill_timeout_that_runs_out_reports_the_rest_as_timed_out() {
    // Arrange: the publisher accepts the FETCH and never sends its objects
    let relay = relay();
    let publisher = connect_draft23_client(&relay).await;
    publish_namespace(&publisher, NAMESPACE).await;
    let peer = RawPeer::connect(relay.port, Version::Draft23, Some("jwt")).await;

    // Act: FILL_TIMEOUT 100 ms, LOCATION_FILTER Range {0, 0} to {0, 0}
    let mut request = peer
        .request(
            FETCH,
            &[&[0], TRACK_FIELDS, &[2, 0x0A, 100, 0x17, 0x04, 0, 0, 0, 0]].concat(),
        )
        .await;
    let SessionEvent::Fetch(upstream) = next_event(&publisher).await else {
        panic!("expected FETCH");
    };
    let object = Location {
        group_id: 0,
        object_id: 0,
    };
    upstream.ok(false, object.end_after()).await.unwrap();
    assert_eq!(request.response().await.0, REQUEST_OK);
    let response = fetch_response(&peer, 0).await;

    // Assert: draft-23 §3.2.3, one Timed-Out gap through {0, 0}
    assert_eq!(response, [&TIMED_OUT_RANGE[..], &[0, 0]].concat());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_fetch_of_a_range_known_to_hold_no_object_gets_an_empty_response() {
    // Arrange: a FETCH of groups 0 to 2 showed the relay that group 1 is empty
    let relay = relay();
    let publisher = connect_draft23_client(&relay).await;
    publish_namespace(&publisher, NAMESPACE).await;
    let peer = RawPeer::connect(relay.port, Version::Draft23, Some("jwt")).await;
    // LOCATION_FILTER Range from {0, 0} to the end of group 2
    let mut first = peer
        .request(
            FETCH,
            &[&[0], TRACK_FIELDS, &[1, 0x21, 0x03, 0, 0, 2]].concat(),
        )
        .await;
    let SessionEvent::Fetch(upstream) = next_event(&publisher).await else {
        panic!("expected FETCH");
    };
    upstream
        .ok(
            false,
            Location {
                group_id: 2,
                object_id: 0,
            },
        )
        .await
        .unwrap();
    let sender = publisher
        .publisher()
        .create_fetch_stream(upstream.request_id)
        .await
        .unwrap();
    for group_id in [0, 2] {
        let object = Object {
            location: Location {
                group_id,
                object_id: 0,
            },
            forwarding: ForwardingPreference::Subgroup { subgroup_id: 0 },
            publisher_priority: 128,
            status: ObjectStatus::Normal,
            extension_headers: Default::default(),
            payload: Bytes::from_static(b"o"),
            ends_group: false,
        };
        sender.send_object(&object).await.unwrap();
    }
    sender.close().await.unwrap();
    assert_eq!(first.response().await.0, REQUEST_OK);
    fetch_response(&peer, 0).await;

    // Act: group 1 alone, on draft-23 and on draft-18
    let _second = fetch(&peer, 2, &[1, 0x21, 0x03, 1, 0, 0]).await;
    let draft23_response = fetch_response(&peer, 2).await;
    let viewer = connect_draft18_client(&relay).await;
    let mut subscriber = viewer.subscriber();
    let group_1 = Location {
        group_id: 1,
        object_id: 0,
    };
    let handle = within(subscriber.fetch(
        ns(NAMESPACE),
        TrackName::from(TRACK),
        group_1,
        group_1,
        FetchOption::default(),
    ))
    .await
    .expect("draft-18 FETCH_OK");
    let mut receiver = within(subscriber.accept_fetch_receiver(&handle))
        .await
        .unwrap();

    // Assert: draft-23 §3.2.1, draft-18 §10.12.3, FETCH_HEADER then FIN
    assert_eq!(draft23_response, Vec::<u8>::new());
    assert_eq!(within(receiver.receive()).await.unwrap(), Fetch::End);
}
