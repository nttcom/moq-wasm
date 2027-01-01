//! One subgroup that several upstream streams feed.

use std::time::Duration;

use moqt::object::SubgroupPart;

use crate::modules::test_support::relay_harness::{
    EgressRunnerHandle, RelayHarness, Sent,
    fixtures::{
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
