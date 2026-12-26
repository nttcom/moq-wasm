//! A publisher whose data stream breaks a draft-23 rule that names a session
//! close code. The publisher is a raw peer, which writes the bytes.

use std::sync::Arc;

use moqt::{Version, test_support::RawPeer};

use crate::modules::{
    auth::test_support::{app_token, spawn_relay_offering},
    cascading::route_registry::NoopRelayRouteRegistry,
};

const REQUEST_OK: u64 = 0x7;
const PUBLISH: u64 = 0x1D;
/// Request ID 0, "APP/room", "video", Track Alias 5, no parameters.
const PUBLISH_VIDEO: &[u8] = b"\x00\x02\x03APP\x04room\x05video\x05\x00";

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_publisher_data_stream_breaking_a_rule_closes_its_session_with_the_code() {
    // A SUBGROUP_HEADER with properties (0x11) of Track Alias 5, Group 0,
    // Priority 0, then each Object: ID Delta, Properties Length, Properties,
    // Payload Length, then Payload or Object Status
    const HEADER: &[u8] = &[0x11, 5, 0, 0];
    const MAX: [u8; 9] = [0xFF; 9];
    let past_u64 = [&[0, 1, b'x'][..], &[0, 0, 1, b'y']].concat();
    for (rule, objects, code) in [
        ("Object Status 0x7, §11.1.1", vec![0, 0, 0, 7], 0x202),
        (
            "End of Group with a property, §11.1.2",
            vec![0, 2, 0x0C, 1, 0, 3],
            0x202,
        ),
        (
            "an Object ID above 2^64-1, §11.3.1",
            [&MAX[..], &past_u64[..]].concat(),
            0x400,
        ),
        (
            "a property type above 2^64-1, §8.3",
            [&[0, 12, 0x0C, 1][..], &MAX, &[1, 1, b'x']].concat(),
            0x400,
        ),
    ] {
        // Arrange
        let relay = spawn_relay_offering(
            app_token(Some(""), Some("")),
            Arc::new(NoopRelayRouteRegistry),
            &[Version::Draft23],
        );
        let peer = RawPeer::connect(relay.port, Version::Draft23, Some("jwt")).await;
        let mut publish = peer.request(PUBLISH, PUBLISH_VIDEO).await;
        assert_eq!(publish.response().await.0, REQUEST_OK, "{rule}");

        // Act
        peer.send_data_stream(&[HEADER, &objects].concat()).await;
        let closed = peer.closed_code().await;

        // Assert
        assert_eq!(closed, Some(code), "{rule}");
    }
}
