use std::{
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use bytes::Bytes;
use moqt::{
    object::{DataStreamResetCode, SubgroupPart},
    subscribe::FilterType,
};

use crate::modules::data_plane::cache::{
    cached_object::OBJECT_OVERHEAD_BYTES,
    track_cache::{NextObject, PIECE_OVERHEAD_BYTES},
};
use crate::modules::domain::{
    delivery_control::DeliveryControl, object_cursor::ObjectCursor,
    publish_done_reason::PublishDoneReason,
};
use crate::modules::test_support::relay_harness::{
    EgressRunnerHandle, OBJECT_COUNT, RelayHarness, Sent, assert_full_ordered_delivery,
    downstream_object_ids,
    fixtures::{
        cached_object::{FIXTURE_PRIORITY, stream_key, stream_object},
        data_object::{make_header, make_object_start, make_payload_object, make_payload_piece},
        location,
    },
    ordered_payload, payloads_of, receive_objects_until_close, receive_objects_until_end,
};
use crate::modules::test_support::within;

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn burst_publish_with_immediate_fin_delivers_all_objects() {
    for _ in 0..100 {
        // Arrange
        let harness = RelayHarness::new();
        let mut egress = harness.start_egress(None).await;

        // Act
        let upstream_stream = harness.open_upstream_stream();
        upstream_stream.header(0);
        for index in 0..OBJECT_COUNT {
            upstream_stream.object(index);
        }
        upstream_stream.fin();

        // Assert
        let objects = receive_objects_until_close(&mut egress).await;
        assert_full_ordered_delivery(&objects);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn egress_start_racing_ingest_burst_delivers_all_objects() {
    for _ in 0..100 {
        // Arrange
        let harness = RelayHarness::new();
        let upstream_stream = harness.open_upstream_stream();
        upstream_stream.header(0);
        for index in 0..OBJECT_COUNT {
            upstream_stream.object(index);
        }
        upstream_stream.fin();

        // Act
        let mut egress = harness.start_egress(None).await;

        // Assert
        let objects = receive_objects_until_close(&mut egress).await;
        assert_full_ordered_delivery(&objects);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn next_group_start_delivers_a_first_group_with_nonzero_id_cached_before_egress_started() {
    const FIRST_GROUP_ID: u64 = 1_757_300_000_000_000;

    // Arrange
    let harness = RelayHarness::new();
    let no_content_before_subscribe = None;
    let upstream_stream = harness.open_upstream_stream();
    upstream_stream.header(FIRST_GROUP_ID);
    upstream_stream.object(0);
    upstream_stream.fin();
    harness
        .wait_largest_location(location(FIRST_GROUP_ID, 0))
        .await;

    // Act
    let mut egress = harness
        .start_egress_with_filter(
            moqt::subscribe::FilterType::NextGroupStart,
            no_content_before_subscribe,
        )
        .await;

    // Assert
    let objects = receive_objects_until_close(&mut egress).await;
    assert!(
        matches!(
            objects.first(),
            Some(SubgroupPart::Header(header)) if header.group_id == FIRST_GROUP_ID
        ),
        "downstream stream should start with the first group's subgroup header"
    );
    assert_eq!(downstream_object_ids(&objects), vec![0]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn egress_started_with_pre_subscribe_snapshot_delivers_head_objects_cached_mid_burst() {
    const IN_FLIGHT_BEFORE_EGRESS_START: usize = 10;

    // Arrange
    let harness = RelayHarness::new();
    let snapshot_before_subscribe = None;
    let upstream_stream = harness.open_upstream_stream();
    upstream_stream.header(0);
    for index in 0..IN_FLIGHT_BEFORE_EGRESS_START {
        upstream_stream.object(index);
    }
    harness
        .wait_largest_location(location(0, (IN_FLIGHT_BEFORE_EGRESS_START - 1) as u64))
        .await;

    // Act
    let mut egress = harness.start_egress(snapshot_before_subscribe).await;
    for index in IN_FLIGHT_BEFORE_EGRESS_START..OBJECT_COUNT {
        upstream_stream.object(index);
    }
    upstream_stream.fin();

    // Assert
    let objects = receive_objects_until_close(&mut egress).await;
    assert_full_ordered_delivery(&objects);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn egress_joining_a_fetch_filled_subgroup_delivers_its_live_stream_opened_later() {
    // Arrange: a joining FETCH cached object 0 before the upstream stream opened
    let harness = RelayHarness::new();
    let _ = harness.cache().insert(stream_object(0, 0));
    let mut egress = harness.start_egress(Some(location(0, 0))).await;
    egress
        .assert_nothing_sent_within(Duration::from_millis(100))
        .await;

    // Act
    let upstream_stream = harness.open_upstream_stream();
    upstream_stream.header(0);
    upstream_stream.object_with_gap(1, 1);
    upstream_stream.fin();

    // Assert
    let objects = receive_objects_until_close(&mut egress).await;
    assert_eq!(downstream_object_ids(&objects), vec![1]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn egress_started_mid_subgroup_delivers_absolute_object_ids() {
    const LARGEST_OBJECT_ID_AT_SUBSCRIBE: usize = 9;

    // Arrange
    let harness = RelayHarness::new();
    let upstream_stream = harness.open_upstream_stream();
    upstream_stream.header(0);
    for index in 0..=LARGEST_OBJECT_ID_AT_SUBSCRIBE {
        upstream_stream.object(index);
    }
    let largest = harness
        .wait_largest_location(location(0, LARGEST_OBJECT_ID_AT_SUBSCRIBE as u64))
        .await;

    // Act
    let mut egress = harness.start_egress(Some(largest)).await;
    for index in LARGEST_OBJECT_ID_AT_SUBSCRIBE + 1..OBJECT_COUNT {
        upstream_stream.object(index);
    }
    upstream_stream.fin();

    // Assert
    let objects = receive_objects_until_close(&mut egress).await;
    let expected: Vec<u64> =
        (LARGEST_OBJECT_ID_AT_SUBSCRIBE as u64 + 1..OBJECT_COUNT as u64).collect();
    assert_eq!(downstream_object_ids(&objects), expected);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn subgroup_closed_without_objects_opens_no_downstream_stream() {
    // Arrange
    let harness = RelayHarness::new();
    let mut egress = harness.start_egress(None).await;

    // Act
    let upstream_stream = harness.open_upstream_stream();
    upstream_stream.header(0);
    upstream_stream.fin();

    // Assert
    egress
        .assert_nothing_sent_within(Duration::from_millis(200))
        .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn downstream_header_is_regenerated_from_the_cached_objects() {
    // Arrange
    let harness = RelayHarness::new();
    let mut egress = harness.start_egress(None).await;

    // Act
    let upstream_stream = harness.open_upstream_stream();
    upstream_stream.header(0);
    upstream_stream.object(0);
    upstream_stream.fin();

    // Assert
    let objects = receive_objects_until_close(&mut egress).await;
    let Some(SubgroupPart::Header(header)) = objects.first() else {
        panic!("downstream stream should start with a subgroup header");
    };
    assert_eq!(header.group_id, 0);
    assert_eq!(header.subgroup_id, 0);
    assert_eq!(header.publisher_priority, FIXTURE_PRIORITY);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn later_group_stream_opens_with_a_lower_transport_priority() {
    // Arrange
    let harness = RelayHarness::new();
    let mut egress = harness.start_egress(None).await;
    // Act
    let first_group = harness.open_upstream_stream();
    first_group.header(0);
    first_group.object(0);
    let first_priority = egress.expect_stream_priority().await;
    let second_group = harness.open_upstream_stream();
    second_group.header(1);
    second_group.object(0);
    let second_priority = egress.expect_stream_priority().await;
    // Assert
    assert_eq!(
        (
            first_priority.group_position,
            second_priority.group_position
        ),
        (0, 1)
    );
    assert_eq!(first_priority.publisher_priority, FIXTURE_PRIORITY);
    assert!(
        first_priority.transport_priority() > second_priority.transport_priority(),
        "the earlier group must be transmitted first under Ascending group order"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_group_takes_the_first_position_once_the_group_before_it_is_sent() {
    // Arrange: group 1 is open downstream behind group 0
    let harness = RelayHarness::new();
    let mut egress = harness.start_egress(None).await;
    let first_group = harness.open_upstream_stream();
    first_group.header(0);
    first_group.object(0);
    egress.expect_stream_priority().await;
    let second_group = harness.open_upstream_stream();
    second_group.header(1);
    second_group.object(0);
    let behind = egress.expect_stream_priority().await;

    // Act
    first_group.fin();

    // Assert
    let reprioritized = loop {
        if let Sent::Reprioritized(priority) = egress.expect_sent().await {
            break priority;
        }
    };
    assert_eq!(
        reprioritized,
        moqt::object::StreamPriority {
            group_position: 0,
            ..behind
        }
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_stream_opened_after_an_update_takes_its_subscriber_priority() {
    // Arrange
    let harness = RelayHarness::new();
    let mut egress = harness.start_egress(None).await;

    // Act
    egress.update_subscriber_priority(7);
    let upstream_stream = harness.open_upstream_stream();
    upstream_stream.header(0);
    upstream_stream.object(0);

    // Assert
    assert_eq!(egress.expect_stream_priority().await.subscriber_priority, 7);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_update_of_the_subscriber_priority_reprioritizes_an_open_stream() {
    // Arrange: the header and object 0 are downstream on a stream of the SUBSCRIBE's priority
    let harness = RelayHarness::new();
    let mut egress = harness.start_egress(None).await;
    let upstream_stream = harness.open_upstream_stream();
    upstream_stream.header(0);
    upstream_stream.object(0);
    let opened = egress.expect_stream_priority().await;
    for _ in 0..2 {
        assert!(matches!(egress.expect_sent().await, Sent::Object(_)));
    }

    // Act
    egress.update_subscriber_priority(7);

    // Assert: draft-14 §7.1, only the Subscriber Priority of the stream changes
    let Sent::Reprioritized(reprioritized) = egress.expect_sent().await else {
        panic!("the open stream should be reprioritized");
    };
    assert_eq!(
        reprioritized,
        moqt::object::StreamPriority {
            subscriber_priority: 7,
            ..opened
        }
    );
    upstream_stream.object(1);
    assert!(matches!(egress.expect_sent().await, Sent::Object(_)));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn upstream_reset_is_relayed_as_a_downstream_reset() {
    // Arrange
    let harness = RelayHarness::new();
    let mut egress = harness.start_egress(None).await;

    // Act
    let upstream_stream = harness.open_upstream_stream();
    upstream_stream.header(0);
    for index in 0..3 {
        upstream_stream.object(index);
    }
    upstream_stream.reset();

    // Assert
    let (objects, end) = receive_objects_until_end(&mut egress).await;
    assert_eq!(
        downstream_object_ids(&objects),
        vec![0, 1, 2],
        "objects received before the reset are still forwarded"
    );
    assert!(
        matches!(end, Sent::Reset(DataStreamResetCode::InternalError)),
        "a partial subgroup must be reset downstream with INTERNAL_ERROR, got {end:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn subscription_with_forward_off_opens_no_stream_for_a_new_group() {
    // Arrange
    let harness = RelayHarness::new();
    let mut egress = harness.start_egress(None).await;
    egress.pause();

    // Act
    let upstream_stream = harness.open_upstream_stream();
    upstream_stream.header(0);
    upstream_stream.object(0);
    upstream_stream.fin();

    // Assert
    egress
        .assert_nothing_sent_within(Duration::from_millis(200))
        .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn while_forward_is_0_no_object_is_sent_even_on_a_stream_open_before_the_pause() {
    // Arrange
    let harness = RelayHarness::new();
    let mut egress = harness.start_egress(None).await;
    let upstream_stream = harness.open_upstream_stream();
    upstream_stream.header(0);
    upstream_stream.object(0);
    egress.expect_stream_priority().await;
    egress.expect_sent_object().await;
    egress.expect_sent_object().await;

    // Act
    egress.pause();
    upstream_stream.object(1);
    upstream_stream.fin();

    // Assert: draft-14 §5.1 / draft-18 §5.1, the open stream is reset (draft-18 §11.4.3)
    let (objects, end) = receive_objects_until_end(&mut egress).await;
    assert!(
        objects.is_empty(),
        "no object is sent at Forward 0: {objects:?}"
    );
    assert!(
        matches!(end, Sent::Reset(DataStreamResetCode::Cancelled)),
        "got {end:?}"
    );
    egress
        .assert_nothing_sent_within(Duration::from_millis(200))
        .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn after_a_resume_an_object_in_a_subgroup_opened_while_paused_is_delivered_once() {
    // Arrange: group 0 opens while Forward is 0
    let harness = RelayHarness::new();
    let mut egress = harness.start_egress(None).await;
    egress.pause();
    let opened_while_paused = harness.open_upstream_stream();
    opened_while_paused.header(0);
    opened_while_paused.object(0);
    harness.wait_largest_location(location(0, 0)).await;
    egress
        .assert_nothing_sent_within(Duration::from_millis(200))
        .await;

    // Act: the update's answer carries Largest Object {0, 0}
    egress.resume(Some(location(0, 0)));
    opened_while_paused.object(1);
    opened_while_paused.fin();

    // Assert: draft-18 §11.4.3 lets the publisher reopen the subgroup on a new stream
    let objects = receive_objects_until_close(&mut egress).await;
    assert!(matches!(
        objects.first(),
        Some(SubgroupPart::Header(header)) if header.group_id == 0
    ));
    assert_eq!(downstream_object_ids(&objects), vec![1]);
    egress
        .assert_nothing_sent_within(Duration::from_millis(200))
        .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn after_a_resume_a_subgroup_open_before_the_pause_continues_on_a_new_stream_without_repeats()
{
    // Arrange: object 0 went out before the pause, object 1 arrived during it
    let harness = RelayHarness::new();
    let mut egress = harness.start_egress(None).await;
    let upstream_stream = harness.open_upstream_stream();
    upstream_stream.header(0);
    upstream_stream.object(0);
    egress.expect_stream_priority().await;
    egress.expect_sent_object().await;
    egress.expect_sent_object().await;
    egress.pause();
    let (_, end) = receive_objects_until_end(&mut egress).await;
    assert!(matches!(end, Sent::Reset(DataStreamResetCode::Cancelled)));
    upstream_stream.object(1);
    harness.wait_largest_location(location(0, 1)).await;

    // Act
    egress.resume(Some(location(0, 1)));
    upstream_stream.object(2);
    upstream_stream.fin();

    // Assert: the objects up to the Largest Object at the resume are left to FETCH
    let objects = receive_objects_until_close(&mut egress).await;
    assert_eq!(downstream_object_ids(&objects), vec![2]);
    egress
        .assert_nothing_sent_within(Duration::from_millis(200))
        .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn subscriber_joining_after_an_upstream_reset_receives_the_reopened_subgroup() {
    // Arrange
    let harness = RelayHarness::new();
    let mut reset_stream = harness.open_upstream_stream();
    reset_stream.header(0);
    for index in 0..3 {
        reset_stream.object(index);
    }
    reset_stream.reset();
    reset_stream.wait_reader_end().await;
    let mut egress = harness.start_egress(Some(location(0, 2))).await;
    // Arrange: give the egress stream task time to find the subgroup aborted
    egress
        .assert_nothing_sent_within(Duration::from_millis(50))
        .await;

    // Act
    let reopened_stream = harness.open_upstream_stream();
    reopened_stream.header(0);
    reopened_stream.object_with_gap(3, 3);
    reopened_stream.object(4);
    reopened_stream.object(5);
    reopened_stream.fin();

    // Assert
    let objects = receive_objects_until_close(&mut egress).await;
    assert_eq!(downstream_object_ids(&objects), vec![3, 4, 5]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn upstream_reopen_after_a_reset_is_relayed_on_a_new_downstream_stream() {
    // Arrange
    let harness = RelayHarness::new();
    let mut egress = harness.start_egress(None).await;
    let reset_stream = harness.open_upstream_stream();
    reset_stream.header(0);
    for index in 0..3 {
        reset_stream.object(index);
    }
    reset_stream.reset();
    let (reset_objects, reset_end) = receive_objects_until_end(&mut egress).await;

    // Act: the reopened stream skips object 3
    let reopened_stream = harness.open_upstream_stream();
    reopened_stream.header(0);
    reopened_stream.object_with_gap(4, 4);
    reopened_stream.object(5);
    reopened_stream.fin();

    // Assert
    let reopened_objects = receive_objects_until_close(&mut egress).await;
    assert_eq!(downstream_object_ids(&reset_objects), vec![0, 1, 2]);
    assert!(
        matches!(reset_end, Sent::Reset(DataStreamResetCode::InternalError)),
        "got {reset_end:?}"
    );
    assert!(matches!(
        reopened_objects.first(),
        Some(SubgroupPart::Header(_))
    ));
    assert_eq!(downstream_object_ids(&reopened_objects), vec![4, 5]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn upstream_reopen_racing_the_reset_relays_each_object_once_on_two_streams() {
    for _ in 0..100 {
        // Arrange
        let harness = RelayHarness::new();
        let mut egress = harness.start_egress(None).await;
        let mut reset_stream = harness.open_upstream_stream();
        reset_stream.header(0);
        for index in 0..3 {
            reset_stream.object(index);
        }

        // Act
        reset_stream.reset();
        reset_stream.wait_reader_end().await;
        let reopened_stream = harness.open_upstream_stream();
        reopened_stream.header(0);
        reopened_stream.object_with_gap(4, 4);
        reopened_stream.object(5);
        reopened_stream.fin();

        // Assert: the two downstream streams may interleave
        let (mut objects, first_end) = receive_objects_until_end(&mut egress).await;
        let (second_objects, second_end) = receive_objects_until_end(&mut egress).await;
        objects.extend(second_objects);
        let header_count = objects
            .iter()
            .filter(|object| matches!(object, SubgroupPart::Header(_)))
            .count();
        let mut payloads = payloads_of(&objects);
        payloads.sort();
        assert_eq!(header_count, 2);
        assert_eq!(
            payloads,
            [0, 1, 2, 4, 5].map(ordered_payload).to_vec(),
            "each object is relayed exactly once"
        );
        assert!(
            matches!(
                (&first_end, &second_end),
                (
                    Sent::Reset(DataStreamResetCode::InternalError),
                    Sent::Closed
                ) | (
                    Sent::Closed,
                    Sent::Reset(DataStreamResetCode::InternalError)
                )
            ),
            "the reset stream is reset and the reopened one finished, got {first_end:?} and {second_end:?}"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_lagging_publisher_does_not_hold_back_the_subgroup_another_publisher_finished() {
    // Arrange
    let harness = RelayHarness::new();
    let mut egress = harness.start_egress(None).await;
    let lagging_stream = harness.open_upstream_stream();
    lagging_stream.header(0);
    lagging_stream.object(0);

    // Act
    let finishing_stream = harness.open_upstream_stream();
    finishing_stream.header(0);
    finishing_stream.object(0);
    finishing_stream.object(1);
    finishing_stream.fin();

    // Assert
    let (objects, end) = receive_objects_until_end(&mut egress).await;
    assert_eq!(downstream_object_ids(&objects), vec![0, 1]);
    assert!(matches!(end, Sent::Closed), "expected a FIN, got {end:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_publisher_reset_is_not_relayed_while_another_publisher_finishes_the_subgroup() {
    // Arrange
    let harness = RelayHarness::new();
    let mut egress = harness.start_egress(None).await;
    let mut subgroup_opened_receiver = harness.subscribe_subgroup_opened();
    let resetting_stream = harness.open_upstream_stream();
    resetting_stream.header(0);
    let finishing_stream = harness.open_upstream_stream();
    finishing_stream.header(0);
    for _ in 0..2 {
        within(subgroup_opened_receiver.recv())
            .await
            .expect("both publishers should open the subgroup");
    }
    resetting_stream.object(0);
    finishing_stream.object(0);
    harness.wait_largest_location(location(0, 0)).await;

    // Act
    resetting_stream.reset();
    finishing_stream.object(1);
    finishing_stream.fin();

    // Assert
    let (objects, end) = receive_objects_until_end(&mut egress).await;
    assert_eq!(downstream_object_ids(&objects), vec![0, 1]);
    assert!(matches!(end, Sent::Closed), "expected a FIN, got {end:?}");
}

fn payload_piece(object: &SubgroupPart) -> (&[u8], bool) {
    match object {
        SubgroupPart::Payload { data, last } => (&data[..], *last),
        other => panic!("expected a payload piece, got {other:?}"),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_arriving_object_is_forwarded_before_its_last_byte() {
    // Arrange
    let harness = RelayHarness::new();
    let mut egress = harness.start_egress(None).await;
    let upstream_stream = harness.open_upstream_stream();
    upstream_stream.header(0);
    upstream_stream.send(make_object_start(0, 0, 8));
    upstream_stream.send(make_payload_piece(b"keyf", false));

    // Act: the downstream receives while the second half is withheld
    let header = egress.expect_sent_object().await;
    let start = egress.expect_sent_object().await;
    let first_piece = egress.expect_sent_object().await;
    upstream_stream.send(make_payload_piece(b"rame", true));
    upstream_stream.fin();
    let (rest, end) = receive_objects_until_end(&mut egress).await;

    // Assert
    assert!(matches!(header, SubgroupPart::Header(_)), "{header:?}");
    assert!(
        matches!(
            &start,
            SubgroupPart::ObjectStart { object, payload_len: 8 }
                if object.location == location(0, 0)
        ),
        "{start:?}"
    );
    assert_eq!(payload_piece(&first_piece), (&b"keyf"[..], false));
    assert_eq!(
        rest.iter().map(payload_piece).collect::<Vec<_>>(),
        vec![(&b"rame"[..], true)]
    );
    assert!(matches!(end, Sent::Closed), "{end:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_upstream_reset_inside_a_payload_resets_the_downstream_stream() {
    // Arrange: the downstream has received the first half
    let harness = RelayHarness::new();
    let mut egress = harness.start_egress(None).await;
    let upstream_stream = harness.open_upstream_stream();
    upstream_stream.header(0);
    upstream_stream.send(make_object_start(0, 0, 8));
    upstream_stream.send(make_payload_piece(b"keyf", false));
    for _ in 0..3 {
        egress.expect_sent_object().await;
    }

    // Act
    upstream_stream.reset();

    // Assert
    let (objects, end) = receive_objects_until_end(&mut egress).await;
    assert!(objects.is_empty(), "{objects:?}");
    assert!(
        matches!(end, Sent::Reset(DataStreamResetCode::InternalError)),
        "an object cut off upstream must be reset downstream, got {end:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_subscriber_joining_inside_a_payload_receives_the_object_from_its_first_byte() {
    // Arrange: the first half has arrived before the subscription starts
    let harness = RelayHarness::new();
    let mut subgroup_opened = harness.subscribe_subgroup_opened();
    let upstream_stream = harness.open_upstream_stream();
    upstream_stream.header(0);
    upstream_stream.send(make_object_start(0, 0, 8));
    upstream_stream.send(make_payload_piece(b"keyf", false));
    let first_half_cached = async {
        subgroup_opened.recv().await.unwrap();
        let NextObject::Partial(partial) = harness
            .cache()
            .next_subgroup_object_or_wait(stream_key(0), 0, ObjectCursor::At(0))
            .await
            .unwrap()
        else {
            panic!("expected the arriving object");
        };
        partial
            .subscribe()
            .wait_for(|progress| !progress.pieces.is_empty())
            .await
            .unwrap();
    };
    tokio::time::timeout(Duration::from_secs(5), first_half_cached)
        .await
        .expect("the first half reaches the cache as an arriving object");

    // Act: the second half is held back until the subscriber has the first,
    // so the object is still arriving when egress reaches it
    let mut egress = harness.start_egress(None).await;
    let header = egress.expect_sent_object().await;
    let start = egress.expect_sent_object().await;
    let first_piece = egress.expect_sent_object().await;
    upstream_stream.send(make_payload_piece(b"rame", true));
    upstream_stream.fin();
    let rest = receive_objects_until_close(&mut egress).await;

    // Assert
    assert!(matches!(header, SubgroupPart::Header(_)), "{header:?}");
    assert!(
        matches!(start, SubgroupPart::ObjectStart { payload_len: 8, .. }),
        "{start:?}"
    );
    assert_eq!(payload_piece(&first_piece), (&b"keyf"[..], false));
    assert_eq!(
        rest.iter().map(payload_piece).collect::<Vec<_>>(),
        vec![(&b"rame"[..], true)]
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn resume_after_a_reopen_during_the_pause_sends_only_objects_after_the_largest() {
    // Arrange: object 0 went out, the upstream stream was reset, and the subgroup reopened during the pause
    let harness = RelayHarness::new();
    let mut egress = harness.start_egress(None).await;
    let reset_stream = harness.open_upstream_stream();
    reset_stream.header(0);
    reset_stream.object(0);
    egress.expect_stream_priority().await;
    egress.expect_sent_object().await;
    egress.expect_sent_object().await;
    reset_stream.reset();
    let (_, end) = receive_objects_until_end(&mut egress).await;
    assert!(
        matches!(end, Sent::Reset(DataStreamResetCode::InternalError)),
        "got {end:?}"
    );
    egress.pause();
    let reopened = harness.open_upstream_stream();
    reopened.header(0);
    reopened.object_with_gap(1, 1);
    harness.wait_largest_location(location(0, 1)).await;
    egress
        .assert_nothing_sent_within(Duration::from_millis(200))
        .await;

    // Act
    egress.resume(Some(location(0, 1)));
    reopened.object(2);
    reopened.fin();

    // Assert
    let objects = receive_objects_until_close(&mut egress).await;
    assert_eq!(downstream_object_ids(&objects), vec![2]);
}

/// A payload piece that counts when its memory is freed.
struct CountedPiece(Arc<AtomicUsize>);

impl AsRef<[u8]> for CountedPiece {
    fn as_ref(&self) -> &[u8] {
        b"x"
    }
}

impl Drop for CountedPiece {
    fn drop(&mut self) {
        self.0.fetch_add(1, Ordering::SeqCst);
    }
}

#[tokio::test]
async fn a_reset_object_is_freed_while_its_subscriber_blocks_the_send() {
    // Arrange: three pieces arrived, and the subscriber blocks the first one
    const PIECES: usize = 3;
    let harness = RelayHarness::new();
    let (mut egress, gate) = harness.start_egress_gating_arriving_writes(None).await;
    let freed = Arc::new(AtomicUsize::new(0));
    let mut stream = harness.open_upstream_stream();
    stream.send(make_header(0));
    stream.send(make_object_start(0, 0, PIECES + 1));
    within(gate.wait_until_entered()).await;
    for _ in 0..PIECES {
        stream.send(SubgroupPart::Payload {
            data: Bytes::from_owner(CountedPiece(freed.clone())),
            last: false,
        });
    }
    let arrived = OBJECT_OVERHEAD_BYTES + (PIECES * (1 + PIECE_OVERHEAD_BYTES)) as u64;
    within(async {
        while harness.unfinished_bytes() != arrived {
            tokio::task::yield_now().await;
        }
    })
    .await;
    gate.release();
    within(gate.wait_until_entered()).await;

    // Act
    stream.reset();
    within(stream.wait_reader_end()).await;

    // Assert: only the piece being sent is held
    assert_eq!(freed.load(Ordering::SeqCst), PIECES - 1);
    gate.release();
    let (_, end) = receive_objects_until_end(&mut egress).await;
    assert!(matches!(
        end,
        Sent::Reset(DataStreamResetCode::InternalError)
    ));
}

#[tokio::test]
async fn an_object_arriving_through_a_pause_and_a_resume_is_sent_once() {
    // Arrange: group 1 object 0 is arriving and the subscriber blocks its write
    let harness = RelayHarness::new();
    let largest = Some(location(0, 0));
    let (mut egress, gate) = harness.start_egress_gating_arriving_writes(largest).await;
    let stream = harness.open_upstream_stream();
    stream.send(make_header(1));
    stream.send(make_object_start(1, 0, 1));
    within(gate.wait_until_entered()).await;

    // Act: one update pauses and moves the start back, another resumes
    let start = FilterType::AbsoluteStart {
        location: location(0, 0),
    };
    egress.apply_subscribe_update(DeliveryControl::new(128, false, &start, largest));
    egress.resume(largest);
    // A permit for every write, also for those of a second copy
    for _ in 0..4 {
        gate.release();
    }
    stream.send(make_payload_piece(b"x", true));
    stream.send(make_payload_object(1, 1, Bytes::from_static(b"y")));
    stream.fin();

    // Assert: the new stream starts after the object the reset one got
    let (_, first_end) = receive_objects_until_end(&mut egress).await;
    assert!(matches!(
        first_end,
        Sent::Reset(DataStreamResetCode::Cancelled)
    ));
    let objects = receive_objects_until_close(&mut egress).await;
    assert_eq!(downstream_object_ids(&objects), vec![1]);
}

#[tokio::test(start_paused = true)]
async fn an_object_that_fills_a_gap_after_a_pause_and_a_resume_is_sent() {
    // Arrange: group 1 object 0 went out, object 2 is arriving on another
    // upstream stream and the subscriber blocks its write
    let harness = RelayHarness::new();
    let largest = Some(location(0, 0));
    let (mut egress, gate) = harness.start_egress_gating_arriving_writes(largest).await;
    let first = harness.open_upstream_stream();
    first.send(make_header(1));
    first.send(make_payload_object(1, 0, Bytes::from_static(b"a")));
    harness.wait_largest_location(location(1, 0)).await;
    let second = harness.open_upstream_stream();
    second.send(make_header(1));
    second.send(make_object_start(1, 2, 1));
    within(gate.wait_until_entered()).await;

    // Act: one update pauses and moves the start back, another resumes; then
    // object 1 arrives
    let start = FilterType::AbsoluteStart {
        location: location(0, 0),
    };
    let told = Some(location(1, 0));
    egress.apply_subscribe_update(DeliveryControl::new(128, false, &start, told));
    egress.resume(told);
    first.send(make_payload_object(1, 1, Bytes::from_static(b"b")));
    within(async {
        while harness.cache().begun_object(location(1, 1)).is_none() {
            tokio::task::yield_now().await;
        }
    })
    .await;
    for _ in 0..8 {
        gate.release();
    }
    second.send(make_payload_piece(b"x", true));
    first.send(make_payload_object(1, 3, Bytes::from_static(b"y")));
    first.fin();
    second.fin();

    // Assert: object 1 is sent, and objects 0 and 2 are not sent again
    let mut events = Vec::new();
    while let Ok(sent) = tokio::time::timeout(Duration::from_secs(1), egress.expect_sent()).await {
        match sent {
            Sent::Object(SubgroupPart::Object(object)) => {
                events.push(object.location.object_id.to_string())
            }
            Sent::Object(SubgroupPart::ObjectStart { object, .. }) => {
                events.push(object.location.object_id.to_string())
            }
            Sent::Object(_) => {}
            Sent::Closed => events.push("fin".to_string()),
            Sent::Reset(_) => events.push("reset".to_string()),
            other => panic!("expected a subgroup stream, got {other:?}"),
        }
    }
    assert_eq!(events, ["0", "reset", "2", "reset", "1", "3", "fin"]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_subgroup_finished_by_a_stream_joining_it_midway_ends_with_fin_for_readers_it_covers() {
    // (Largest Object at SUBSCRIBE, objects of the first stream and of the
    // joining one, objects the reader gets, FIN downstream)
    type Ids = &'static [u64];
    let cases: [(_, Ids, Ids, Ids, bool); 6] = [
        (None, &[0], &[2], &[0, 2], false),
        (Some(location(0, 0)), &[0], &[2], &[2], false),
        (Some(location(0, 1)), &[0], &[2], &[2], true),
        (None, &[0], &[1], &[0, 1], true),
        // The joining stream is behind: its objects 1 and 2 come too late.
        (None, &[0, 3], &[1, 2, 3], &[0, 3], false),
        (None, &[0, 1, 3], &[1, 2, 3], &[0, 1, 3], false),
    ];
    for (largest, first, joining, expected, finished) in cases {
        // Arrange
        let harness = RelayHarness::new();
        let mut egress = harness.start_egress(largest).await;
        let last = *first.last().unwrap();
        let mut first_stream = harness.open_upstream_stream();
        first_stream.header(0);
        first_stream.objects(first);
        harness.wait_largest_location(location(0, last)).await;
        let mut received = Vec::new();
        if largest.is_none() {
            while received.last() != Some(&last) {
                if let Sent::Object(part) = egress.expect_sent().await {
                    received.extend(downstream_object_ids(&[part]));
                }
            }
        }

        // Act: the joining stream ends with a FIN, the first one with a reset
        let mut joining_stream = harness.open_upstream_stream();
        joining_stream.header(0);
        joining_stream.objects(joining);
        joining_stream.fin();
        joining_stream.wait_reader_end().await;
        first_stream.reset();
        first_stream.wait_reader_end().await;

        // Assert: only a reader that missed no object ends with FIN
        let (rest, mut end) = receive_objects_until_end(&mut egress).await;
        received.extend(downstream_object_ids(&rest));
        // An object past an ID nothing accounts for goes on a new stream.
        while received.len() < expected.len() && matches!(end, Sent::Reset(_)) {
            let (rest, next_end) = receive_objects_until_end(&mut egress).await;
            received.extend(downstream_object_ids(&rest));
            end = next_end;
        }
        assert_eq!(received, expected, "{largest:?} {first:?} {joining:?}");
        assert_eq!(
            matches!(end, Sent::Closed),
            finished,
            "{largest:?} {first:?} {joining:?}: {end:?}"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_fin_that_covered_one_run_of_a_subgroup_does_not_finish_the_next_run() {
    // Arrange: the first run ended with a FIN for its reader
    let harness = RelayHarness::new();
    let mut egress = harness.start_egress(None).await;
    let first_stream = harness.open_upstream_stream();
    first_stream.header(0);
    first_stream.objects(&[0]);
    harness.wait_largest_location(location(0, 0)).await;
    let mut joining_stream = harness.open_upstream_stream();
    joining_stream.header(0);
    joining_stream.objects(&[1]);
    joining_stream.fin();
    joining_stream.wait_reader_end().await;
    first_stream.reset();
    let first_run = receive_objects_until_close(&mut egress).await;
    assert_eq!(downstream_object_ids(&first_run), vec![0, 1]);

    // Act
    let reopened = harness.open_upstream_stream();
    reopened.header(0);
    reopened.objects(&[2]);
    reopened.reset();
    let (second_run, end) = receive_objects_until_end(&mut egress).await;

    // Assert
    assert_eq!(downstream_object_ids(&second_run), vec![2]);
    assert!(
        matches!(end, Sent::Reset(DataStreamResetCode::InternalError)),
        "{end:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_reader_resumed_where_a_joining_stream_starts_ends_with_its_fin() {
    // Arrange: object 1 arrived while the reader was paused
    let harness = RelayHarness::new();
    let mut egress = harness.start_egress(None).await;
    let first_stream = harness.open_upstream_stream();
    first_stream.header(0);
    first_stream.objects(&[0]);
    egress.expect_stream_priority().await;
    egress.expect_sent_object().await;
    egress.expect_sent_object().await;
    egress.pause();
    let paused = egress.expect_sent().await;
    assert!(matches!(paused, Sent::Reset(_)), "{paused:?}");
    first_stream.objects(&[1]);
    harness.wait_largest_location(location(0, 1)).await;
    egress.resume(Some(location(0, 1)));

    // Act
    let mut joining_stream = harness.open_upstream_stream();
    joining_stream.header(0);
    joining_stream.objects(&[2]);
    joining_stream.fin();
    joining_stream.wait_reader_end().await;
    first_stream.reset();

    // Assert
    let objects = receive_objects_until_close(&mut egress).await;
    assert_eq!(downstream_object_ids(&objects), vec![2]);
}

#[tokio::test(start_paused = true)]
async fn a_resume_applied_late_delivers_what_arrived_at_forward_0_once() {
    // Arrange: groups 0 and 3 are being sent when Forward turns off
    let harness = RelayHarness::new();
    let mut egress = harness.start_egress(None).await;
    let before_pause = harness.open_upstream_stream();
    before_pause.header(0);
    before_pause.object(0);
    let ends_while_paused = harness.open_upstream_stream();
    ends_while_paused.header(3);
    ends_while_paused.object(0);
    let mut sent_before_pause = received_until_quiet(&mut egress).await;
    sent_before_pause.sort_unstable();
    assert_eq!(sent_before_pause, [(0, 0), (3, 0)]);
    egress.pause();

    // Act: the update is taken, objects arrive, then it is applied with an
    // older Largest
    egress.set_resuming(true);
    before_pause.object(1);
    ends_while_paused.object(1);
    ends_while_paused.fin();
    let closed_while_paused = harness.open_upstream_stream();
    closed_while_paused.header(1);
    closed_while_paused.object(0);
    closed_while_paused.fin();
    let open_while_paused = harness.open_upstream_stream();
    open_while_paused.header(2);
    open_while_paused.object(0);
    let while_paused = received_until_quiet(&mut egress).await;
    egress.resume(Some(location(0, 0)));
    before_pause.object(2);
    before_pause.fin();
    open_while_paused.fin();

    // Assert
    let mut resumed = received_until_quiet(&mut egress).await;
    resumed.sort_unstable();
    assert_eq!(while_paused, []);
    assert_eq!(resumed, [(0, 1), (0, 2), (1, 0), (2, 0), (3, 1)]);
}

#[tokio::test(start_paused = true)]
async fn a_resume_given_up_stays_paused_and_ends_the_held_send_tasks() {
    // Arrange: a group being sent, paused, with a resume taken
    let harness = RelayHarness::new();
    let mut egress = harness.start_egress(None).await;
    let stream = harness.open_upstream_stream();
    stream.header(0);
    stream.object(0);
    assert_eq!(received_until_quiet(&mut egress).await, [(0, 0)]);
    egress.pause();
    egress.set_resuming(true);
    stream.object(1);
    stream.fin();

    // Act: the upstream ends, and only then is the resume given up
    egress.end_upstream(PublishDoneReason::publisher_session_closed());
    let held = tokio::time::timeout(Duration::from_secs(1), egress.expect_publish_done()).await;
    egress.set_resuming(false);

    // Assert
    assert!(held.is_err(), "the task left with an object unsent");
    assert_eq!(egress.expect_publish_done().await.stream_count, 1);
    let objects_sent = egress
        .sent_so_far()
        .iter()
        .filter(|sent| matches!(sent, Sent::Object(SubgroupPart::Object(_))))
        .count();
    assert_eq!(objects_sent, 0);
}

async fn received_until_quiet(egress: &mut EgressRunnerHandle) -> Vec<(u64, u64)> {
    let mut locations = Vec::new();
    while let Ok(sent) =
        tokio::time::timeout(Duration::from_millis(300), egress.expect_sent()).await
    {
        if let Sent::Object(SubgroupPart::Object(object)) = sent {
            locations.push((object.location.group_id, object.location.object_id));
        }
    }
    locations
}
