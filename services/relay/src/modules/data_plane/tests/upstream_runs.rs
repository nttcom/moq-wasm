//! One subgroup that several upstream streams feed.

use std::time::Duration;

use moqt::object::SubgroupPart;

use crate::modules::test_support::relay_harness::{
    EgressRunnerHandle, RelayHarness, Sent,
    fixtures::{
        cached_object::{open_group, stream_object, stream_object_in_subgroup},
        data_object::{make_object_start, make_payload_piece},
        location,
    },
};

/// What the downstream gets until the relay has nothing more to send: each
/// object by its Object ID, "fin" and "reset". The clock is paused.
async fn sent_until_quiet(egress: &mut EgressRunnerHandle) -> Vec<String> {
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
    events
}

#[tokio::test(start_paused = true)]
async fn a_subgroup_reset_after_its_header_and_forgotten_is_sent_when_it_opens_again() {
    // Arrange: a stream is reset after its header, and an eviction forgets the
    // group, which holds nothing
    let harness = RelayHarness::new();
    let mut egress = harness.start_egress(None).await;
    let mut lost_stream = harness.open_upstream_stream();
    lost_stream.header(0);
    lost_stream.reset();
    lost_stream.wait_reader_end().await;
    sent_until_quiet(&mut egress).await;
    harness.cache().evict(Duration::from_secs(60));

    // Act
    let mut stream = harness.open_upstream_stream();
    stream.header(0);
    stream.objects(&[0, 1]);
    stream.fin();
    stream.wait_reader_end().await;

    // Assert
    assert_eq!(sent_until_quiet(&mut egress).await, ["0", "1", "fin"]);
}

#[tokio::test(start_paused = true)]
async fn a_subgroup_forgotten_with_its_expired_objects_is_sent_when_it_opens_again() {
    // Arrange: the reader got objects 0 and 1, which then expired and were
    // evicted
    let harness = RelayHarness::new();
    let mut egress = harness.start_egress(None).await;
    let mut first_stream = harness.open_upstream_stream();
    first_stream.header(0);
    first_stream.objects(&[0, 1]);
    first_stream.fin();
    first_stream.wait_reader_end().await;
    assert_eq!(sent_until_quiet(&mut egress).await, ["0", "1", "fin"]);
    tokio::time::advance(Duration::from_secs(61)).await;
    harness.cache().evict(Duration::from_secs(60));
    assert!(harness.cache().begun_object(location(0, 1)).is_none());

    // Act
    let mut second_stream = harness.open_upstream_stream();
    second_stream.header(0);
    second_stream.objects(&[2, 3]);
    second_stream.fin();
    second_stream.wait_reader_end().await;

    // Assert
    assert_eq!(sent_until_quiet(&mut egress).await, ["2", "3", "fin"]);
}

#[tokio::test(start_paused = true)]
async fn a_publisher_lost_inside_an_object_leaves_the_reader_the_other_publishers_objects() {
    // Arrange: object 0 of one publisher is arriving, another one has 0 and 1
    let harness = RelayHarness::new();
    let mut egress = harness.start_egress(None).await;
    let mut lost_stream = harness.open_upstream_stream();
    lost_stream.header(0);
    lost_stream.send(make_object_start(0, 0, 8));
    lost_stream.send(make_payload_piece(b"keyf", false));
    assert_eq!(sent_until_quiet(&mut egress).await, ["0"]);
    let mut other_stream = harness.open_upstream_stream();
    other_stream.header(0);
    other_stream.objects(&[0, 1]);
    harness.wait_largest_location(location(0, 1)).await;

    // Act: the first publisher is lost, the other one goes on to the end
    lost_stream.reset();
    lost_stream.wait_reader_end().await;
    other_stream.objects(&[2]);
    other_stream.fin();
    other_stream.wait_reader_end().await;

    // Assert: the other publisher's objects still arrive, on this stream or on a
    // new one
    let events = sent_until_quiet(&mut egress).await;
    assert!(
        events.ends_with(&["1", "2", "fin"].map(String::from)),
        "{events:?}"
    );
}

#[tokio::test(start_paused = true)]
async fn a_reader_that_passed_objects_a_finished_stream_brought_late_gets_no_fin() {
    // Arrange: the reader got objects 0 and 3
    let harness = RelayHarness::new();
    let mut egress = harness.start_egress(None).await;
    let first_stream = harness.open_upstream_stream();
    first_stream.header(0);
    first_stream.objects(&[0, 3]);
    assert_eq!(sent_until_quiet(&mut egress).await, ["0", "3"]);

    // Act: a second stream brings 0 to 3 and ends with a FIN
    let mut late_stream = harness.open_upstream_stream();
    late_stream.header(0);
    late_stream.objects(&[0, 1, 2, 3]);
    late_stream.fin();
    late_stream.wait_reader_end().await;

    // Assert: objects 1 and 2 never went out, so no FIN claims them
    assert_eq!(sent_until_quiet(&mut egress).await, ["reset"]);
}

#[tokio::test(start_paused = true)]
async fn a_passed_object_evicted_before_the_fin_leaves_the_reader_no_fin() {
    // Arrange: the reader got objects 0 and 3, then a second stream brought 1
    // and 2, which outlive the cache TTL while the subgroup stays open
    let harness = RelayHarness::new();
    let mut egress = harness.start_egress(None).await;
    let first_stream = harness.open_upstream_stream();
    first_stream.header(0);
    first_stream.objects(&[0, 3]);
    assert_eq!(sent_until_quiet(&mut egress).await, ["0", "3"]);
    let mut late_stream = harness.open_upstream_stream();
    late_stream.header(0);
    late_stream.objects(&[0, 1, 2, 3]);
    assert_eq!(sent_until_quiet(&mut egress).await, [""; 0]);
    tokio::time::advance(Duration::from_secs(61)).await;
    harness.cache().evict(Duration::from_secs(60));
    assert!(harness.cache().begun_object(location(0, 1)).is_none());

    // Act
    late_stream.objects(&[4]);
    late_stream.fin();
    late_stream.wait_reader_end().await;

    // Assert: objects 1 and 2 never went out, so no FIN claims them
    assert_eq!(sent_until_quiet(&mut egress).await, ["4", "reset"]);
}

#[tokio::test(start_paused = true)]
async fn a_passed_object_still_arriving_at_the_fin_leaves_the_reader_no_fin() {
    // Arrange: the reader got objects 0 and 2, and object 1 is arriving on a
    // second stream
    let harness = RelayHarness::new();
    let mut egress = harness.start_egress(None).await;
    let mut first_stream = harness.open_upstream_stream();
    first_stream.header(0);
    first_stream.objects(&[0, 2]);
    assert_eq!(sent_until_quiet(&mut egress).await, ["0", "2"]);
    let second_stream = harness.open_upstream_stream();
    second_stream.header(0);
    second_stream.send(make_object_start(0, 1, 8));
    second_stream.send(make_payload_piece(b"keyf", false));
    assert_eq!(sent_until_quiet(&mut egress).await, [""; 0]);

    // Act: the first stream, which started at object 0, ends with a FIN
    first_stream.fin();
    first_stream.wait_reader_end().await;

    // Assert: object 1 never went out, so no FIN claims it
    assert_eq!(sent_until_quiet(&mut egress).await, ["reset"]);
}

#[tokio::test(start_paused = true)]
async fn a_reader_of_a_subgroup_with_id_gaps_nobody_filled_gets_a_fin() {
    // Arrange
    let harness = RelayHarness::new();
    let mut egress = harness.start_egress(None).await;
    let mut stream = harness.open_upstream_stream();
    stream.header(0);

    // Act
    stream.objects(&[0, 2, 4]);
    stream.fin();
    stream.wait_reader_end().await;

    // Assert
    assert_eq!(sent_until_quiet(&mut egress).await, ["0", "2", "4", "fin"]);
}

#[tokio::test(start_paused = true)]
async fn a_reader_behind_the_objects_a_finished_stream_brought_late_gets_a_fin() {
    // Arrange: the reader got object 0
    let harness = RelayHarness::new();
    let mut egress = harness.start_egress(None).await;
    let first_stream = open_group(harness.cache(), 0, &[0]);
    assert_eq!(sent_until_quiet(&mut egress).await, ["0"]);

    // Act: object 3 comes before 1 and 2, all before the reader reads on
    let _ = first_stream.insert(stream_object(0, 3));
    open_group(harness.cache(), 0, &[0, 1, 2, 3]).finish();

    // Assert
    assert_eq!(sent_until_quiet(&mut egress).await, ["1", "2", "3", "fin"]);
}

#[tokio::test(start_paused = true)]
async fn a_late_object_of_another_subgroup_leaves_the_reader_its_fin() {
    // Arrange: the reader got objects 0 and 3 of subgroup 0
    let harness = RelayHarness::new();
    let mut egress = harness.start_egress(None).await;
    let stream = open_group(harness.cache(), 0, &[0, 3]);
    assert_eq!(sent_until_quiet(&mut egress).await, ["0", "3"]);

    // Act: object 1 of subgroup 1 comes late
    let _ = harness.cache().insert(stream_object_in_subgroup(0, 1, 1));
    stream.finish();

    // Assert
    assert_eq!(sent_until_quiet(&mut egress).await, ["fin"]);
}

#[tokio::test(start_paused = true)]
async fn a_stream_joining_midway_does_not_finish_a_subgroup_whose_first_object_is_arriving() {
    // Arrange: object 0 of the first stream is arriving
    let harness = RelayHarness::new();
    let mut egress = harness.start_egress(None).await;
    let mut first_stream = harness.open_upstream_stream();
    first_stream.header(0);
    first_stream.send(make_object_start(0, 0, 8));
    first_stream.send(make_payload_piece(b"keyf", false));
    assert_eq!(sent_until_quiet(&mut egress).await, ["0"]);

    // Act: a stream that starts at object 2 ends with a FIN, then the first one
    // delivers the rest
    let mut joining_stream = harness.open_upstream_stream();
    joining_stream.header(0);
    joining_stream.objects(&[2, 3]);
    joining_stream.fin();
    joining_stream.wait_reader_end().await;
    first_stream.send(make_payload_piece(b"rame", true));
    let mut events = sent_until_quiet(&mut egress).await;
    first_stream.object_with_gap(1, 1);
    first_stream.fin();
    first_stream.wait_reader_end().await;
    events.extend(sent_until_quiet(&mut egress).await);

    // Assert: no FIN claims a stream that lacks object 1
    assert!(
        events.contains(&"1".to_string()) || !events.contains(&"fin".to_string()),
        "{events:?}"
    );
}

#[tokio::test(start_paused = true)]
async fn a_stream_with_no_object_does_not_finish_a_subgroup_another_has_yet_to_bring() {
    // Arrange: the first stream has sent its header only
    let harness = RelayHarness::new();
    let mut egress = harness.start_egress(None).await;
    let mut first_stream = harness.open_upstream_stream();
    first_stream.header(0);
    assert_eq!(sent_until_quiet(&mut egress).await, [""; 0]);

    // Act: a stream with no object ends with a FIN, then the first one delivers
    let mut empty_stream = harness.open_upstream_stream();
    empty_stream.header(0);
    empty_stream.fin();
    empty_stream.wait_reader_end().await;
    let mut events = sent_until_quiet(&mut egress).await;
    first_stream.objects(&[0, 1]);
    first_stream.fin();
    first_stream.wait_reader_end().await;
    events.extend(sent_until_quiet(&mut egress).await);

    // Assert
    assert_eq!(events, ["0", "1", "fin"]);
}

#[tokio::test(start_paused = true)]
async fn a_reader_gets_its_fin_once_a_stream_that_delivered_nothing_is_reset() {
    // Arrange: the reader starts at object 2, as does the stream that ends with a FIN
    let harness = RelayHarness::new();
    let mut egress = harness.start_egress(Some(location(0, 1))).await;
    let mut silent_stream = harness.open_upstream_stream();
    silent_stream.header(0);
    let mut joining_stream = harness.open_upstream_stream();
    joining_stream.header(0);
    joining_stream.objects(&[2, 3]);
    joining_stream.fin();
    joining_stream.wait_reader_end().await;
    assert_eq!(sent_until_quiet(&mut egress).await, ["2", "3"]);

    // Act
    silent_stream.reset();
    silent_stream.wait_reader_end().await;

    // Assert: the reader has every object from where it started
    assert_eq!(sent_until_quiet(&mut egress).await, ["fin"]);
}

#[tokio::test(start_paused = true)]
async fn a_fin_from_object_0_does_not_wait_for_a_stream_that_delivered_nothing() {
    // Arrange: a stream has sent its header only
    let harness = RelayHarness::new();
    let mut egress = harness.start_egress(None).await;
    let silent_stream = harness.open_upstream_stream();
    silent_stream.header(0);

    // Act
    let mut whole_stream = harness.open_upstream_stream();
    whole_stream.header(0);
    whole_stream.objects(&[0, 1]);
    whole_stream.fin();
    whole_stream.wait_reader_end().await;

    // Assert: nothing can come before object 0
    assert_eq!(sent_until_quiet(&mut egress).await, ["0", "1", "fin"]);
}

#[tokio::test(start_paused = true)]
async fn a_fin_that_waited_for_a_silent_stream_is_honoured_once_that_stream_ends_too() {
    // Arrange: a stream has sent its header only when another, with objects 1
    // and 3, ends with a FIN
    let harness = RelayHarness::new();
    let mut egress = harness.start_egress(None).await;
    let mut slow_stream = harness.open_upstream_stream();
    slow_stream.header(0);
    let mut whole_stream = harness.open_upstream_stream();
    whole_stream.header(0);
    whole_stream.objects(&[1, 3]);
    whole_stream.fin();
    whole_stream.wait_reader_end().await;
    assert_eq!(sent_until_quiet(&mut egress).await, ["1", "3"]);

    // Act: the slow one starts at object 3 and ends with a FIN
    slow_stream.objects(&[3]);
    slow_stream.fin();
    slow_stream.wait_reader_end().await;

    // Assert
    assert_eq!(sent_until_quiet(&mut egress).await, ["fin"]);
}

#[tokio::test(start_paused = true)]
async fn a_reader_from_object_0_gets_its_fin_once_a_stream_that_delivered_nothing_is_reset() {
    // Arrange: a stream has sent its header only when another, which starts at
    // object 2, ends with a FIN
    let harness = RelayHarness::new();
    let mut egress = harness.start_egress(None).await;
    let mut silent_stream = harness.open_upstream_stream();
    silent_stream.header(0);
    let mut joining_stream = harness.open_upstream_stream();
    joining_stream.header(0);
    joining_stream.objects(&[2, 3]);
    joining_stream.fin();
    joining_stream.wait_reader_end().await;
    assert_eq!(sent_until_quiet(&mut egress).await, ["2", "3"]);

    // Act
    silent_stream.reset();
    silent_stream.wait_reader_end().await;

    // Assert: no stream can bring an earlier object any more
    assert_eq!(sent_until_quiet(&mut egress).await, ["fin"]);
}

#[tokio::test(start_paused = true)]
async fn an_object_past_a_gap_no_upstream_stream_explains_goes_on_a_new_stream() {
    // Arrange: one stream brought object 0
    let harness = RelayHarness::new();
    let mut egress = harness.start_egress(None).await;
    let first_stream = harness.open_upstream_stream();
    first_stream.header(0);
    first_stream.objects(&[0]);
    assert_eq!(sent_until_quiet(&mut egress).await, ["0"]);

    // Act: another starts at object 2, so object 1 may still come
    let second_stream = harness.open_upstream_stream();
    second_stream.header(0);
    second_stream.objects(&[2]);

    // Assert
    assert_eq!(sent_until_quiet(&mut egress).await, ["reset", "2"]);
}

#[tokio::test(start_paused = true)]
async fn a_gap_one_upstream_stream_skipped_stays_on_the_downstream_stream() {
    // Arrange: one stream brought object 0
    let harness = RelayHarness::new();
    let mut egress = harness.start_egress(None).await;
    let first_stream = harness.open_upstream_stream();
    first_stream.header(0);
    first_stream.objects(&[0]);
    assert_eq!(sent_until_quiet(&mut egress).await, ["0"]);

    // Act: another brings 0 and then 2, so there is no object 1
    let second_stream = harness.open_upstream_stream();
    second_stream.header(0);
    second_stream.objects(&[0, 2]);

    // Assert
    assert_eq!(sent_until_quiet(&mut egress).await, ["2"]);
}

#[tokio::test(start_paused = true)]
async fn a_resumed_reader_gets_no_fin_past_a_stream_reset_before_its_first_object() {
    // A stream reset before its header arrives is unknown to the relay.
    for header_read in [false, true] {
        // Arrange: a subscriber got objects 0 and 1, paused and resumed, and
        // the stream that carries objects 2 and 3 is reset
        let harness = RelayHarness::new();
        let mut egress = harness.start_egress(None).await;
        let mut old_stream = harness.open_upstream_stream();
        old_stream.header(0);
        old_stream.objects(&[0, 1]);
        assert_eq!(sent_until_quiet(&mut egress).await, ["0", "1"]);
        egress.pause();
        assert_eq!(sent_until_quiet(&mut egress).await, ["reset"]);
        egress.resume(Some(location(0, 1)));
        let mut lost_stream = harness.open_upstream_stream();
        if header_read {
            lost_stream.header(0);
        }
        lost_stream.reset();
        lost_stream.wait_reader_end().await;

        // Act: the publisher goes on at object 4, and the old stream is reset
        let mut new_stream = harness.open_upstream_stream();
        new_stream.header(0);
        new_stream.objects(&[4]);
        assert_eq!(sent_until_quiet(&mut egress).await, ["4"]);
        old_stream.reset();
        old_stream.wait_reader_end().await;
        new_stream.fin();
        new_stream.wait_reader_end().await;

        // Assert
        assert_eq!(
            sent_until_quiet(&mut egress).await,
            ["reset"],
            "header read: {header_read}"
        );
    }
}
