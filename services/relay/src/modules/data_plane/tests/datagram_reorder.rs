use std::time::Duration;

use crate::modules::test_support::{
    relay_harness::{
        EgressRunnerHandle, RelayHarness, Sent, UpstreamTrack,
        fixtures::{cached_object::datagram_object, location},
    },
    within,
};

async fn send_datagram(
    harness: &RelayHarness,
    upstream: &UpstreamTrack,
    group_id: u64,
    object_id: u64,
) {
    upstream.datagram(datagram_object(group_id, object_id).object);
    let expected = location(group_id, object_id);
    within(async {
        loop {
            if harness
                .cache()
                .cached_payloads()
                .iter()
                .any(|(at, _)| *at == expected)
            {
                return;
            }
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await;
}

/// The sends of different groups run apart, so their order is not kept.
async fn expect_datagrams(egress: &mut EgressRunnerHandle, expected: &[(u64, u64)]) {
    let mut missing = expected.to_vec();
    while !missing.is_empty() {
        match egress.expect_sent().await {
            Sent::Datagram(object) => {
                let sent = (object.location.group_id, object.location.object_id);
                missing.retain(|expected| *expected != sent);
            }
            other => panic!("expected a datagram, got {other:?}"),
        }
    }
}

#[tokio::test]
async fn a_late_datagram_of_an_older_group_does_not_stop_the_newest_group() {
    // Arrange
    let harness = RelayHarness::new();
    let mut egress = harness.start_egress(None).await;
    let upstream = harness.start_track_ingest();

    // Act
    for (group_id, object_id) in [(0, 0), (1, 0), (0, 1), (1, 1), (1, 2), (2, 0)] {
        send_datagram(&harness, &upstream, group_id, object_id).await;
    }

    // Assert
    expect_datagrams(&mut egress, &[(1, 0), (1, 1), (1, 2), (2, 0)]).await;
}

#[tokio::test]
async fn a_group_that_begins_after_a_newer_one_is_delivered_with_the_newer_one() {
    // Arrange
    let harness = RelayHarness::new();
    let mut egress = harness.start_egress(None).await;
    let upstream = harness.start_track_ingest();

    // Act
    for (group_id, object_id) in [(0, 0), (2, 0), (1, 0), (1, 1), (2, 1)] {
        send_datagram(&harness, &upstream, group_id, object_id).await;
    }

    // Assert
    expect_datagrams(&mut egress, &[(0, 0), (1, 0), (1, 1), (2, 0), (2, 1)]).await;
}
