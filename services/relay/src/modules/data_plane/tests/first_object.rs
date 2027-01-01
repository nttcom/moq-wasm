//! The FIRST_OBJECT bit of a forwarded subgroup (draft-18 §2.2).

use bytes::Bytes;
use moqt::{
    object::{SubgroupPart, SubgroupStart},
    subscribe::FilterType,
};

use crate::modules::test_support::relay_harness::{
    EgressRunnerHandle, RelayHarness, Sent,
    fixtures::{
        data_object::{make_object_start, make_payload_object, make_payload_piece, subgroup_start},
        location,
    },
};

fn header(first_object: bool) -> SubgroupPart {
    SubgroupPart::Header(SubgroupStart {
        first_object,
        ..subgroup_start(0, 0, false)
    })
}

fn object(object_id: u64) -> SubgroupPart {
    make_payload_object(0, object_id, Bytes::from_static(b"payload"))
}

async fn forwarded_first_object(egress: &mut EgressRunnerHandle) -> bool {
    match egress.expect_sent().await {
        Sent::Object(SubgroupPart::Header(start)) => start.first_object,
        other => panic!("expected a subgroup header, got {other:?}"),
    }
}

async fn assert_forwards(upstream_bit: bool, object_id: u64, expected: bool) {
    // Arrange
    let harness = RelayHarness::new();
    let mut egress = harness.start_egress(None).await;
    let upstream = harness.open_upstream_stream();

    // Act
    upstream.send(header(upstream_bit));
    upstream.send(object(object_id));

    // Assert
    assert_eq!(forwarded_first_object(&mut egress).await, expected);
}

#[tokio::test]
async fn a_subgroup_forwarded_from_its_first_object_keeps_the_bit() {
    assert_forwards(true, 3, true).await;
}

#[tokio::test]
async fn a_subgroup_of_unknown_start_is_forwarded_without_the_bit() {
    assert_forwards(false, 3, false).await;
}

/// No object of a group precedes Object ID 0.
#[tokio::test]
async fn a_subgroup_forwarded_from_object_zero_sets_the_bit() {
    assert_forwards(false, 0, true).await;
}

#[tokio::test]
async fn a_first_object_still_arriving_is_forwarded_with_the_bit() {
    // Arrange
    let harness = RelayHarness::new();
    let mut egress = harness.start_egress(None).await;
    let upstream = harness.open_upstream_stream();

    // Act
    upstream.send(header(true));
    upstream.send(make_object_start(0, 3, 8));
    let first_object = forwarded_first_object(&mut egress).await;
    upstream.send(make_payload_piece(b"keyframe", true));

    // Assert
    assert!(first_object);
}

#[tokio::test]
async fn a_subscription_starting_inside_a_subgroup_gets_it_without_the_bit() {
    // Arrange
    let harness = RelayHarness::new();
    let mut upstream = harness.open_upstream_stream();
    upstream.send(header(true));
    upstream.send(object(3));
    upstream.send(object(4));
    upstream.fin();
    upstream.wait_reader_end().await;
    let filter_type = FilterType::AbsoluteStart {
        location: location(0, 4),
    };

    // Act
    let mut egress = harness.start_egress_with_filter(filter_type, None).await;

    // Assert
    assert!(!forwarded_first_object(&mut egress).await);
}

#[tokio::test]
async fn a_later_copy_of_a_cached_object_supplies_the_bit() {
    // Arrange: the same object first on a stream that joined the subgroup late
    let harness = RelayHarness::new();
    for upstream_bit in [false, true] {
        let mut upstream = harness.open_upstream_stream();
        upstream.send(header(upstream_bit));
        upstream.send(object(3));
        upstream.fin();
        upstream.wait_reader_end().await;
    }

    // Act
    let filter_type = FilterType::AbsoluteStart {
        location: location(0, 0),
    };
    let mut egress = harness.start_egress_with_filter(filter_type, None).await;

    // Assert
    assert!(forwarded_first_object(&mut egress).await);
}
