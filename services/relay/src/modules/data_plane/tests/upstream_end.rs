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

mod real_sessions {
    use moqt::{
        Session, SessionEvent, TrackReader,
        object::{
            ContentExists, ExtensionHeaders, ForwardingPreference, Location, Object, ObjectStatus,
            StreamPriority, SubgroupStart,
        },
        publish::PublishDoneCode,
        subscribe::SubscribeOption,
    };
    use tokio::sync::oneshot;

    use super::Duration;

    use crate::modules::{
        auth::test_support::{
            RunningRelay, app_token, connect_client, connect_draft14_client,
            spawn_relay_with_verifier,
        },
        test_support::{
            relay_clients::{NAMESPACE, next_event, publish_namespace, subscribe_track},
            within,
        },
    };

    fn object_0() -> Object {
        Object {
            location: Location {
                group_id: 0,
                object_id: 0,
            },
            forwarding: ForwardingPreference::Subgroup { subgroup_id: 0 },
            publisher_priority: 0,
            status: ObjectStatus::Normal,
            extension_headers: ExtensionHeaders::default(),
            payload: "frame".into(),
            ends_group: false,
        }
    }

    /// Accepts the relay's SUBSCRIBE and, once `go` fires, writes object 0 on
    /// a subgroup stream, closes it and sends PUBLISH_DONE with Stream Count 1
    /// right away.
    fn serve_one_object_then_publish_done(publisher: Session, go: oneshot::Receiver<()>) {
        tokio::spawn(async move {
            let event = publisher.receive_event().await.unwrap();
            let SessionEvent::Subscribe(handler) = event else {
                panic!("expected SUBSCRIBE, got {event:?}");
            };
            let alias = handler.ok(0, ContentExists::False).await.unwrap();
            let subscription = handler.into_subscription(alias);
            let _ = go.await;
            let object = object_0();
            let mut sender = publisher
                .publisher()
                .create_stream(&subscription)
                .next(StreamPriority::NEUTRAL)
                .await
                .unwrap()
                .start(SubgroupStart {
                    group_id: 0,
                    subgroup_id: 0,
                    publisher_priority: 0,
                    ends_group: false,
                })
                .await
                .unwrap();
            sender.send_object(&object).await.unwrap();
            sender.close().await.unwrap();
            publisher
                .publisher()
                .publish_done(&subscription, PublishDoneCode::TrackEnded, 1, String::new())
                .await
                .unwrap();
            let _ = publisher.closed().await;
        });
    }

    /// The subscriber's view of the subscription: the Stream Count of its
    /// PUBLISH_DONE and the first object it reads, as (Group ID, Object ID).
    async fn object_sent_just_before_publish_done(
        relay: &RunningRelay,
        connect: impl AsyncFn(&RunningRelay) -> Session,
    ) -> (u64, Option<(u64, u64)>) {
        let subscriber = connect(relay).await;
        let publisher = connect(relay).await;
        publish_namespace(&publisher, NAMESPACE).await;
        let (go_sender, go_receiver) = oneshot::channel();
        serve_one_object_then_publish_done(publisher, go_receiver);
        let subscription = subscribe_track(&subscriber, SubscribeOption::default()).await;
        let mut reader = TrackReader::new(
            within(subscriber.subscriber().accept_data_receiver(&subscription))
                .await
                .unwrap(),
        );
        go_sender.send(()).unwrap();
        let event = next_event(&subscriber).await;
        let SessionEvent::PublishDone(done) = event else {
            panic!("expected PUBLISH_DONE, got {event:?}");
        };
        let received = tokio::time::timeout(Duration::from_secs(2), reader.next_object())
            .await
            .ok()
            .and_then(|object| object.ok().flatten())
            .map(|object| (object.group_id, object.object_id));
        (done.stream_count(), received)
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn an_object_sent_just_before_publish_done_reaches_the_subscriber() {
        // Arrange
        let relay = spawn_relay_with_verifier(app_token(Some(""), Some(""))).await;

        // Act
        let seen = object_sent_just_before_publish_done(&relay, connect_client).await;

        // Assert
        assert_eq!(seen, (1, Some((0, 0))));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn an_object_sent_just_before_publish_done_reaches_a_draft14_subscriber() {
        // Arrange
        let relay = spawn_relay_with_verifier(app_token(Some(""), Some(""))).await;

        // Act
        let seen = object_sent_just_before_publish_done(&relay, connect_draft14_client).await;

        // Assert
        assert_eq!(seen, (1, Some((0, 0))));
    }
}
