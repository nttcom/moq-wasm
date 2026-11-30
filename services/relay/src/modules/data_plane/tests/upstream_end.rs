use std::time::Duration;

use moqt::publish::PublishDoneCode;

use crate::modules::{
    domain::{delivery_stats::UNKNOWN_STREAM_COUNT, publish_done_reason::PublishDoneReason},
    test_support::relay_harness::{RelayHarness, Sent},
};

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn upstream_end_is_relayed_as_publish_done_counting_the_opened_streams() {
    // Arrange
    let harness = RelayHarness::new();
    let mut egress = harness.start_egress(None).await;
    let stream = harness.open_upstream_stream();
    stream.header(0);
    stream.object(0);
    egress.expect_stream_priority().await;
    egress.expect_sent_object().await;

    // Act: removing the producer stops its ingest, then ends the subscription
    harness.stop_ingest();
    egress.end_upstream(PublishDoneReason::publisher_session_closed());

    // Assert
    let publish_done = egress.expect_publish_done().await;
    assert_eq!(publish_done.status_code, PublishDoneCode::TrackEnded);
    assert_eq!(publish_done.request_id, 0);
    assert_eq!(publish_done.stream_count, 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_ended_upstream_has_its_cached_groups_delivered_before_publish_done() {
    // Arrange: two groups the upstream sent and closed before it ended
    let harness = RelayHarness::new();
    let mut egress = harness.start_egress(None).await;
    for group_id in 0..2 {
        let mut stream = harness.open_upstream_stream();
        stream.header(group_id);
        stream.object(0);
        stream.fin();
        stream.wait_reader_end().await;
    }

    // Act
    egress.end_upstream(PublishDoneReason::publisher_session_closed());

    // Assert
    let publish_done = egress.expect_publish_done().await;
    let streams_closed = egress
        .sent_so_far()
        .iter()
        .filter(|sent| matches!(sent, Sent::Closed))
        .count();
    assert_eq!((publish_done.stream_count, streams_closed), (2, 2));
}

#[tokio::test(start_paused = true)]
async fn an_ended_upstream_whose_stream_open_never_completed_counts_unknown_streams() {
    // Arrange: the subscriber grants no stream credit for the cached group
    let harness = RelayHarness::new();
    let mut egress = harness.start_egress_stalling_stream_opens().await;
    let mut stream = harness.open_upstream_stream();
    stream.header(0);
    stream.object(0);
    stream.fin();
    stream.wait_reader_end().await;
    egress.expect_stream_priority().await;

    // Act
    egress.end_upstream(PublishDoneReason::publisher_session_closed());

    // Assert
    let publish_done = egress
        .expect_publish_done_within(Duration::from_secs(60))
        .await;
    assert_eq!(publish_done.stream_count, UNKNOWN_STREAM_COUNT);
}
