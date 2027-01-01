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
