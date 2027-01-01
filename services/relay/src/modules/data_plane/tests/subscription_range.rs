use std::{collections::BTreeSet, time::Duration};

use moqt::{
    object::{DataStreamResetCode, SubgroupPart},
    publish::PublishDoneCode,
    subscribe::FilterType,
};
use proptest::prelude::*;

use crate::modules::{
    domain::delivery_control::DeliveryControl,
    test_support::{
        relay_harness::{
            EgressRunnerHandle, RelayHarness, Sent, downstream_object_ids,
            fixtures::{
                cached_object::{open_group, stream_key, stream_object},
                location,
            },
            receive_objects_until_close, receive_objects_until_end,
        },
        settle,
    },
};

const NOTHING_SENT_WINDOW: Duration = Duration::from_millis(200);

fn end_group_update(end_group_plus_one: u64) -> DeliveryControl {
    DeliveryControl::from_subscribe_update(true, location(0, 0), end_group_plus_one)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn absolute_range_delivers_its_end_group_and_nothing_after_it() {
    // Arrange: group 1 is downstream before group 2 opens; upstream streams are read concurrently, so group 2 could otherwise enter the cache first
    let harness = RelayHarness::new();
    let filter_type = FilterType::AbsoluteRange {
        location: location(1, 0),
        end_group: 1,
    };
    let mut egress = harness.start_egress_with_filter(filter_type, None).await;

    let last_group = harness.open_upstream_stream();
    last_group.header(1);
    last_group.object(0);
    last_group.fin();
    let objects = receive_objects_until_close(&mut egress).await;

    // Act
    let past_end = harness.open_upstream_stream();
    past_end.header(2);
    past_end.object(0);
    past_end.fin();

    // Assert
    assert!(matches!(
        objects.first(),
        Some(SubgroupPart::Header(header)) if header.group_id == 1
    ));
    let publish_done = egress.expect_publish_done().await;
    assert_eq!(publish_done.status_code, PublishDoneCode::SubscriptionEnded);
    assert_eq!(publish_done.stream_count, 1);
    egress.assert_nothing_more_sent();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn update_moving_end_group_below_an_open_group_resets_its_stream() {
    // Arrange
    let harness = RelayHarness::new();
    let mut egress = harness.start_egress(None).await;
    let upstream_stream = harness.open_upstream_stream();
    upstream_stream.header(3);
    upstream_stream.object(0);
    egress.expect_stream_priority().await;
    egress.expect_sent_object().await;
    egress.expect_sent_object().await;

    // Act
    egress.apply_subscribe_update(end_group_update(3));
    upstream_stream.object(1);

    // Assert
    let (objects, end) = receive_objects_until_end(&mut egress).await;
    assert!(objects.is_empty(), "no object of a reset group follows");
    assert!(
        matches!(end, Sent::Reset(DataStreamResetCode::Cancelled)),
        "the stream of a group outside the range must be reset, got {end:?}"
    );
    assert_eq!(egress.delivery_counters().streams_reset, 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn update_moving_end_group_keeps_delivering_the_groups_inside_it() {
    // Arrange
    let harness = RelayHarness::new();
    let mut egress = harness.start_egress(None).await;
    let upstream_stream = harness.open_upstream_stream();
    upstream_stream.header(3);
    upstream_stream.object(0);
    egress.expect_stream_priority().await;

    // Act
    egress.apply_subscribe_update(end_group_update(4));
    upstream_stream.object(1);
    upstream_stream.fin();
    let past_end = harness.open_upstream_stream();
    past_end.header(4);
    past_end.object(0);
    past_end.fin();

    // Assert
    let objects = receive_objects_until_close(&mut egress).await;
    assert_eq!(downstream_object_ids(&objects), vec![0, 1]);
    let publish_done = egress.expect_publish_done().await;
    assert_eq!(publish_done.status_code, PublishDoneCode::SubscriptionEnded);
    assert_eq!(publish_done.stream_count, 1);
    egress.assert_nothing_more_sent();
}

/// What an update that moves the start to object `start` of group 0 requests.
fn start_at(start: u64) -> DeliveryControl {
    let filter = FilterType::AbsoluteStart {
        location: location(0, start),
    };
    DeliveryControl::new(128, true, &filter, None)
}

/// What a draft-18 update that moves the start back to (0, 0) requests of a
/// subscription started at `start`, with `largest` as the Largest Object.
fn start_moved_back(start: u64, largest: u64) -> DeliveryControl {
    let started = FilterType::AbsoluteStart {
        location: location(0, start),
    };
    let from_the_start = FilterType::AbsoluteStart {
        location: location(0, 0),
    };
    DeliveryControl::new(128, true, &started, None).requested(
        128,
        true,
        Some(from_the_start),
        Some(location(0, largest)),
    )
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_object_after_the_largest_object_is_delivered_once_the_start_moves_back() {
    // Arrange: the subscription starts at object 5 of the open group 0, whose
    // stream is already waiting for it
    let harness = RelayHarness::new();
    let open = open_group(harness.cache(), 0, &[0, 1]);
    let filter_type = FilterType::AbsoluteStart {
        location: location(0, 5),
    };
    let mut egress = harness.start_egress_with_filter(filter_type, None).await;
    egress.assert_nothing_sent_within(NOTHING_SENT_WINDOW).await;

    // Act
    egress.apply_subscribe_update(start_moved_back(5, 1));
    for object_id in [2, 3] {
        let _ = open.insert(stream_object(0, object_id));
    }
    open.finish();

    // Assert: served like a new subscription, from just past the Largest Object
    let (objects, end) = receive_objects_until_end(&mut egress).await;
    assert_eq!(downstream_object_ids(&objects), vec![2, 3]);
    assert!(matches!(end, Sent::Closed), "got {end:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_start_moved_back_below_the_sent_objects_sends_none_of_them_again() {
    // Arrange: objects 2 and 3 are downstream
    let harness = RelayHarness::new();
    let open = open_group(harness.cache(), 0, &[0, 1, 2, 3]);
    let filter_type = FilterType::AbsoluteStart {
        location: location(0, 2),
    };
    let mut egress = harness.start_egress_with_filter(filter_type, None).await;
    for _header_and_two_objects in 0..3 {
        egress.expect_sent_object().await;
    }

    // Act
    egress.apply_subscribe_update(start_moved_back(2, 2));
    let _ = open.insert(stream_object(0, 4));
    open.finish();

    // Assert
    let (objects, end) = receive_objects_until_end(&mut egress).await;
    assert_eq!(downstream_object_ids(&objects), vec![4]);
    assert!(matches!(end, Sent::Closed), "got {end:?}");
}

/// The egress of a subscription started at object `start` of group 0, once
/// its task waits for that object.
async fn egress_waiting_for(harness: &RelayHarness, start: u64) -> EgressRunnerHandle {
    let filter_type = FilterType::AbsoluteStart {
        location: location(0, start),
    };
    let mut egress = harness.start_egress_with_filter(filter_type, None).await;
    egress.assert_nothing_sent_within(NOTHING_SENT_WINDOW).await;
    egress
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_subgroup_whole_past_a_start_moved_back_ends_with_a_fin() {
    // Arrange: one publisher of the subgroup sent objects 0 and 1
    let harness = RelayHarness::new();
    let first = open_group(harness.cache(), 0, &[0, 1]);
    let mut egress = egress_waiting_for(&harness, 5).await;
    egress.apply_subscribe_update(start_moved_back(5, 1));

    // Act: another sends the rest and its FIN, then the first one aborts
    let second = harness.cache().open_subgroup(stream_key(0));
    for object_id in [2, 3] {
        let _ = second.insert(stream_object(0, object_id));
    }
    second.finish();
    drop(first);

    // Assert
    let (objects, end) = receive_objects_until_end(&mut egress).await;
    assert_eq!(downstream_object_ids(&objects), vec![2, 3]);
    assert!(matches!(end, Sent::Closed), "got {end:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn objects_below_a_start_moved_back_and_forward_again_are_not_sent() {
    // Arrange
    let harness = RelayHarness::new();
    let open = open_group(harness.cache(), 0, &[0, 1]);
    let mut egress = egress_waiting_for(&harness, 5).await;
    egress.apply_subscribe_update(start_moved_back(5, 1));
    egress.assert_nothing_sent_within(NOTHING_SENT_WINDOW).await;

    // Act
    egress.apply_subscribe_update(start_at(5));
    for object_id in 2..=8 {
        let _ = open.insert(stream_object(0, object_id));
    }
    open.finish();

    // Assert
    let (objects, end) = receive_objects_until_end(&mut egress).await;
    assert_eq!(downstream_object_ids(&objects), vec![5, 6, 7, 8]);
    assert!(matches!(end, Sent::Closed), "got {end:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_waiting_task_leaves_out_the_objects_below_a_start_moved_forward() {
    // Arrange
    let harness = RelayHarness::new();
    let open = open_group(harness.cache(), 0, &[0]);
    let mut egress = egress_waiting_for(&harness, 5).await;

    // Act: objects 5 and 6 open no stream
    egress.apply_subscribe_update(start_at(7));
    for object_id in [5, 6] {
        let _ = open.insert(stream_object(0, object_id));
    }
    egress.assert_nothing_sent_within(NOTHING_SENT_WINDOW).await;
    for object_id in [7, 8] {
        let _ = open.insert(stream_object(0, object_id));
    }
    open.finish();

    // Assert
    let (objects, end) = receive_objects_until_end(&mut egress).await;
    assert_eq!(downstream_object_ids(&objects), vec![7, 8]);
    assert!(matches!(end, Sent::Closed), "got {end:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_late_object_below_a_start_moved_forward_leaves_the_fin() {
    // Arrange: the start moved to 3, and object 5 went on the stream that carried 0
    let harness = RelayHarness::new();
    let open = open_group(harness.cache(), 0, &[0]);
    let mut egress = egress_that_sent(&harness, &[0]).await;
    egress.apply_subscribe_update(start_at(3));
    let _ = open.insert(stream_object(0, 5));
    egress.expect_sent_object().await;

    // Act: object 1 comes late, below the start
    let _ = harness.cache().insert(stream_object(0, 1));
    open.finish();

    // Assert: draft-14 §10.4.3, a FIN leaves out what lies before the start
    let (objects, end) = receive_objects_until_end(&mut egress).await;
    assert_eq!(downstream_object_ids(&objects), Vec::<u64>::new());
    assert!(matches!(end, Sent::Closed), "got {end:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_arriving_object_below_the_start_opens_no_stream() {
    // Arrange
    let harness = RelayHarness::new();
    let open = open_group(harness.cache(), 0, &[0]);
    let mut egress = egress_waiting_for(&harness, 5).await;
    egress.apply_subscribe_update(start_at(7));

    // Act
    let object = stream_object(0, 5);
    let arriving = open.begin_object(object.object.clone(), object.object.payload.len());
    egress.assert_nothing_sent_within(NOTHING_SENT_WINDOW).await;
    arriving.append(object.object.payload.clone());
    let _ = open.insert(object);
    arriving.finish();
    let _ = open.insert(stream_object(0, 7));
    open.finish();

    // Assert
    let (objects, end) = receive_objects_until_end(&mut egress).await;
    assert_eq!(downstream_object_ids(&objects), vec![7]);
    assert!(matches!(end, Sent::Closed), "got {end:?}");
}

/// The egress of a subscription from (0, 0), once it has sent `object_ids` of
/// group 0 on an open stream.
async fn egress_that_sent(harness: &RelayHarness, object_ids: &[u64]) -> EgressRunnerHandle {
    let filter_type = FilterType::AbsoluteStart {
        location: location(0, 0),
    };
    let mut egress = harness.start_egress_with_filter(filter_type, None).await;
    // The subgroup header comes first.
    for _ in 0..=object_ids.len() {
        egress.expect_sent_object().await;
    }
    egress
}

/// Expects `object_ids` and then the reset of the stream that carried them.
async fn assert_stream_reset_after(egress: &mut EgressRunnerHandle, object_ids: &[u64]) {
    let (objects, end) = receive_objects_until_end(egress).await;
    assert_eq!(downstream_object_ids(&objects), object_ids);
    assert!(
        matches!(end, Sent::Reset(DataStreamResetCode::Cancelled)),
        "got {end:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_start_moved_past_the_next_object_resets_the_open_stream() {
    // Arrange
    let harness = RelayHarness::new();
    let open = open_group(harness.cache(), 0, &[0, 1]);
    let mut egress = egress_that_sent(&harness, &[0, 1]).await;

    // Act
    egress.apply_subscribe_update(start_at(5));
    for object_id in 2..=6 {
        let _ = open.insert(stream_object(0, object_id));
    }
    open.finish();

    // Assert: draft-18 §11.4.3, object 5 is not the next one of that stream
    assert_stream_reset_after(&mut egress, &[]).await;
    let (objects, end) = receive_objects_until_end(&mut egress).await;
    assert_eq!(downstream_object_ids(&objects), vec![5, 6]);
    assert!(matches!(end, Sent::Closed), "got {end:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_start_moved_back_after_an_object_was_left_out_goes_on_a_new_stream() {
    // Arrange: object 2 arrives below the start. Only one does: the reset tells
    // that it was read, not that a later one was.
    let harness = RelayHarness::new();
    let open = open_group(harness.cache(), 0, &[0, 1]);
    let mut egress = egress_that_sent(&harness, &[0, 1]).await;
    egress.apply_subscribe_update(start_at(5));
    let _ = open.insert(stream_object(0, 2));
    assert_stream_reset_after(&mut egress, &[]).await;

    // Act
    egress.apply_subscribe_update(start_moved_back(5, 2));
    for object_id in 3..=6 {
        let _ = open.insert(stream_object(0, object_id));
    }
    open.finish();

    // Assert
    let (objects, end) = receive_objects_until_end(&mut egress).await;
    assert_eq!(downstream_object_ids(&objects), vec![3, 4, 5, 6]);
    assert!(matches!(end, Sent::Closed), "got {end:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_start_moved_back_while_an_object_left_out_arrives_sends_it() {
    // Arrange: object 1 starts arriving below the start
    let harness = RelayHarness::new();
    let open = open_group(harness.cache(), 0, &[0]);
    let mut egress = egress_that_sent(&harness, &[0]).await;
    egress.apply_subscribe_update(start_at(3));
    let object = stream_object(0, 1);
    let arriving = open.begin_object(object.object.clone(), object.object.payload.len());
    assert_stream_reset_after(&mut egress, &[]).await;

    // Act
    egress.apply_subscribe_update(start_moved_back(3, 0));
    // The new stream opens for the object still arriving.
    egress.expect_sent_object().await;
    let forwarded = egress.expect_sent_object().await;
    assert!(
        matches!(&forwarded, SubgroupPart::ObjectStart { object, .. } if object.location.object_id == 1),
        "got {forwarded:?}"
    );
    arriving.append(object.object.payload.clone());
    let _ = open.insert(object);
    arriving.finish();
    let _ = open.insert(stream_object(0, 2));
    open.finish();

    // Assert
    let (objects, end) = receive_objects_until_end(&mut egress).await;
    assert_eq!(downstream_object_ids(&objects), vec![2]);
    assert!(matches!(end, Sent::Closed), "got {end:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn update_moving_start_past_an_open_group_resets_its_stream() {
    // Arrange
    let harness = RelayHarness::new();
    let mut egress = harness.start_egress(None).await;
    let upstream_stream = harness.open_upstream_stream();
    upstream_stream.header(3);
    upstream_stream.object(0);
    egress.expect_stream_priority().await;

    // Act
    egress.apply_subscribe_update(DeliveryControl::from_subscribe_update(
        true,
        location(4, 0),
        0,
    ));
    upstream_stream.object(1);

    // Assert
    let (_, end) = receive_objects_until_end(&mut egress).await;
    assert!(
        matches!(end, Sent::Reset(DataStreamResetCode::Cancelled)),
        "the stream of a group before the new start must be reset, got {end:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_update_moving_the_end_out_keeps_delivering_past_the_old_end() {
    // Arrange
    let harness = RelayHarness::new();
    let filter_type = FilterType::AbsoluteRange {
        location: location(0, 0),
        end_group: 1,
    };
    let mut egress = harness.start_egress_with_filter(filter_type, None).await;

    // Act: draft-18 §10.9.1 lets the update widen the range
    egress.apply_subscribe_update(end_group_update(0));
    let past_old_end = harness.open_upstream_stream();
    past_old_end.header(2);
    past_old_end.object(0);
    past_old_end.fin();

    // Assert
    let objects = receive_objects_until_close(&mut egress).await;
    assert!(matches!(
        objects.first(),
        Some(SubgroupPart::Header(header)) if header.group_id == 2
    ));
    egress.assert_no_publish_done();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_update_moving_the_start_back_delivers_from_the_new_start() {
    // Arrange: group 4 opens below the subscription's start
    let harness = RelayHarness::new();
    let filter_type = FilterType::AbsoluteStart {
        location: location(5, 0),
    };
    let mut egress = harness.start_egress_with_filter(filter_type, None).await;
    let below_start = harness.open_upstream_stream();
    below_start.header(4);
    below_start.object(0);
    harness.wait_largest_location(location(4, 0)).await;
    egress.assert_nothing_sent_within(NOTHING_SENT_WINDOW).await;

    // Act: draft-18 §10.9.1, served like a new SUBSCRIBE with that start
    let earlier_start = FilterType::AbsoluteStart {
        location: location(4, 0),
    };
    egress.apply_subscribe_update(DeliveryControl::new(
        128,
        true,
        &earlier_start,
        Some(location(4, 0)),
    ));
    below_start.object(1);
    below_start.fin();

    // Assert: objects after the Largest Object at the update; FETCH serves the rest
    let objects = receive_objects_until_close(&mut egress).await;
    assert!(matches!(
        objects.first(),
        Some(SubgroupPart::Header(header)) if header.group_id == 4
    ));
    assert_eq!(downstream_object_ids(&objects), vec![1]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_start_moved_back_over_a_group_an_update_left_out_resumes_it_on_a_new_stream() {
    // Arrange: group 3 is sent until an update moves the start past it
    let harness = RelayHarness::new();
    let mut egress = harness.start_egress(None).await;
    let upstream_stream = harness.open_upstream_stream();
    upstream_stream.header(3);
    upstream_stream.object(0);
    upstream_stream.object(1);
    egress.expect_stream_priority().await;
    egress.apply_subscribe_update(DeliveryControl::from_subscribe_update(
        true,
        location(4, 0),
        0,
    ));
    let (sent_before, end) = receive_objects_until_end(&mut egress).await;
    assert!(matches!(end, Sent::Reset(DataStreamResetCode::Cancelled)));

    // Act: draft-18 §10.9.1
    let back_to_three = FilterType::AbsoluteStart {
        location: location(3, 0),
    };
    egress.apply_subscribe_update(DeliveryControl::new(
        128,
        true,
        &back_to_three,
        Some(location(3, 1)),
    ));
    upstream_stream.object(2);
    upstream_stream.fin();

    // Assert: the new stream starts after the Largest Object, so nothing is sent twice
    let sent_after = receive_objects_until_close(&mut egress).await;
    let mut object_ids = downstream_object_ids(&sent_before);
    object_ids.extend(downstream_object_ids(&sent_after));
    assert_eq!(*object_ids.last().unwrap(), 2);
    let mut deduplicated = object_ids.clone();
    deduplicated.dedup();
    assert_eq!(object_ids, deduplicated);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_paused_subscription_whose_range_ends_still_sends_publish_done() {
    // Arrange: the last group of the range is open when Forward turns to 0
    let harness = RelayHarness::new();
    let filter_type = FilterType::AbsoluteRange {
        location: location(1, 0),
        end_group: 1,
    };
    let mut egress = harness.start_egress_with_filter(filter_type, None).await;
    let last_group = harness.open_upstream_stream();
    last_group.header(1);
    last_group.object(0);
    egress.expect_stream_priority().await;
    egress.pause();
    let (_, end) = receive_objects_until_end(&mut egress).await;
    assert!(matches!(end, Sent::Reset(DataStreamResetCode::Cancelled)));

    // Act: a group past the End Group opens while paused
    let past_end = harness.open_upstream_stream();
    past_end.header(2);
    past_end.object(0);

    // Assert: draft-18 §5.1, control messages are sent regardless of the Forward State
    let publish_done = egress.expect_publish_done().await;
    assert_eq!(publish_done.status_code, PublishDoneCode::SubscriptionEnded);
    assert_eq!(publish_done.stream_count, 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn publish_done_follows_the_close_of_the_last_group_in_range() {
    // Arrange
    let harness = RelayHarness::new();
    let filter_type = FilterType::AbsoluteRange {
        location: location(1, 0),
        end_group: 1,
    };
    let mut egress = harness.start_egress_with_filter(filter_type, None).await;
    let last_group = harness.open_upstream_stream();
    last_group.header(1);
    last_group.object(0);
    egress.expect_stream_priority().await;
    let past_end = harness.open_upstream_stream();
    past_end.header(2);
    past_end.object(0);
    egress
        .assert_no_publish_done_within(NOTHING_SENT_WINDOW)
        .await;

    // Act
    last_group.object(1);
    last_group.fin();

    // Assert
    let objects = receive_objects_until_close(&mut egress).await;
    assert_eq!(downstream_object_ids(&objects), vec![0, 1]);
    let publish_done = egress.expect_publish_done().await;
    assert_eq!(publish_done.status_code, PublishDoneCode::SubscriptionEnded);
    assert_eq!(publish_done.stream_count, 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn update_ending_the_range_sends_publish_done_after_resetting_the_open_stream() {
    // Arrange
    let harness = RelayHarness::new();
    let mut egress = harness.start_egress(None).await;
    let upstream_stream = harness.open_upstream_stream();
    upstream_stream.header(3);
    upstream_stream.object(0);
    egress.expect_stream_priority().await;

    // Act
    egress.apply_subscribe_update(end_group_update(3));

    // Assert
    let (_, end) = receive_objects_until_end(&mut egress).await;
    assert!(matches!(end, Sent::Reset(DataStreamResetCode::Cancelled)));
    let publish_done = egress.expect_publish_done().await;
    assert_eq!(publish_done.status_code, PublishDoneCode::SubscriptionEnded);
    assert_eq!(publish_done.stream_count, 1);
}

#[tokio::test(start_paused = true)]
async fn a_resumed_subgroup_sends_nothing_before_a_start_moved_forward() {
    // Arrange: delivery resumed past 1/0
    let harness = RelayHarness::new();
    let mut egress = harness.start_egress(None).await;
    let subgroup = harness.cache().open_subgroup(stream_key(1));
    subgroup.insert(stream_object(1, 0)).unwrap();
    egress.expect_stream_priority().await;
    egress.pause();
    egress.resume(harness.cache().largest_location());

    // Act: the Start moves past 1/1 before egress handles the resume
    subgroup.insert(stream_object(1, 1)).unwrap();
    egress.apply_subscribe_update(DeliveryControl::new(
        128,
        true,
        &FilterType::AbsoluteStart {
            location: location(1, 2),
        },
        harness.cache().largest_location(),
    ));
    subgroup.insert(stream_object(1, 2)).unwrap();
    subgroup.finish();

    // Assert
    receive_objects_until_end(&mut egress).await;
    let objects = receive_objects_until_close(&mut egress).await;
    assert_eq!(downstream_object_ids(&objects), vec![2]);
}

const MODEL_GROUPS: u64 = 3;

#[derive(Debug, Clone)]
enum Step {
    Insert { group: u64, gap: u64 },
    // Applied back to back, so the egress may only see the last one.
    Update(Vec<(u64, u64)>),
}

fn model_start() -> impl Strategy<Value = (u64, u64)> {
    (0..MODEL_GROUPS, 0..8u64)
}

fn steps() -> impl Strategy<Value = Vec<Step>> {
    let step = prop_oneof![
        3 => (0..MODEL_GROUPS, 0..2u64).prop_map(|(group, gap)| Step::Insert { group, gap }),
        1 => prop::collection::vec(model_start(), 1..4).prop_map(Step::Update),
    ];
    prop::collection::vec(step, 1..30)
}

/// Runs `steps` against a subscription and a model of its range: an object
/// is never sent twice or from before the Start Location in force when it
/// arrived, a stream never passes over an object of its subgroup, and an
/// object is sent when a fresh subscription at the last update that
/// moved the start back would get it too.
async fn check_start_moves(start: (u64, u64), steps: Vec<Step>) {
    let harness = RelayHarness::new();
    let mut start = location(start.0, start.1);
    let filter_type = FilterType::AbsoluteStart { location: start };
    let mut egress = harness.start_egress_with_filter(filter_type, None).await;
    let mut subgroups: Vec<_> = (0..MODEL_GROUPS).map(|_| None).collect();
    let mut next_object_ids = [0; MODEL_GROUPS as usize];
    let mut largest = None;
    let mut fresh_after = None;
    let mut received = BTreeSet::new();
    let mut inserted = BTreeSet::new();
    // The last object on the latest stream of each group.
    let mut last_on_stream = [None; MODEL_GROUPS as usize];
    for step in steps {
        let mut required = None;
        match &step {
            &Step::Insert { group, gap } => {
                let index = group as usize;
                let object = location(group, next_object_ids[index] + gap);
                next_object_ids[index] = object.object_id + 1;
                let _ = subgroups[index]
                    .get_or_insert_with(|| open_group(harness.cache(), group, &[]))
                    .insert(stream_object(group, object.object_id));
                inserted.insert(object);
                if object >= start && Some(object) > fresh_after {
                    required = Some(object);
                }
                largest = largest.max(Some(object));
            }
            Step::Update(starts) => {
                for &(group, object_id) in starts {
                    let requested = location(group, object_id);
                    if requested < start {
                        fresh_after = largest;
                    }
                    start = requested;
                    let filter_type = FilterType::AbsoluteStart { location: start };
                    egress.apply_subscribe_update(
                        DeliveryControl::new(128, true, &filter_type, None).requested(
                            128,
                            true,
                            Some(filter_type),
                            largest,
                        ),
                    );
                }
            }
        }
        let mut sent = Vec::new();
        for part in egress.sent_until_idle().await {
            match part {
                Sent::Object(SubgroupPart::Header(header)) => {
                    last_on_stream[header.group_id as usize] = None;
                }
                Sent::Object(SubgroupPart::Object(object)) => {
                    let object = object.location;
                    if let Some(last) = last_on_stream[object.group_id as usize].replace(object) {
                        let passed_over = inserted.range(last..object).nth(1);
                        assert_eq!(passed_over, None, "after {last:?}: {step:?}");
                    }
                    sent.push(object);
                }
                _ => {}
            }
        }
        for object in &sent {
            assert!(*object >= start, "{object:?} is before {start:?}: {step:?}");
            assert!(received.insert(*object), "{object:?} sent twice: {step:?}");
        }
        if let Some(required) = required {
            assert!(sent.contains(&required), "{required:?} was not sent");
        }
    }
}

proptest! {
    #[test]
    fn a_start_moved_both_ways_sends_the_range_in_force_once(
        start in model_start(),
        steps in steps(),
    ) {
        tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .start_paused(true)
            .build()
            .expect("runtime")
            .block_on(check_start_moves(start, steps));
    }
}

#[tokio::test(start_paused = true)]
async fn an_end_group_before_more_open_groups_than_send_tasks_run_ends_the_subscription() {
    // Arrange: 600 open groups, past the 256 send tasks that run at once
    let harness = RelayHarness::new();
    let mut egress = harness.start_egress(None).await;
    let open: Vec<_> = (1..=600)
        .map(|group_id| open_group(harness.cache(), group_id, &[0]))
        .collect();
    settle().await;

    // Act: the End Group moves before all of them
    egress.apply_subscribe_update(end_group_update(1));

    // Assert
    let publish_done = egress
        .expect_publish_done_within(Duration::from_secs(600))
        .await;
    assert_eq!(publish_done.status_code, PublishDoneCode::SubscriptionEnded);
    drop(open);
}
