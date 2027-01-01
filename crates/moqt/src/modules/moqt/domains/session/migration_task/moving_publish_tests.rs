use std::sync::Arc;

use bytes::Bytes;
use tokio::sync::{Notify, mpsc};

use super::tests::{Hop, Migration, client_announces, next_payload, payload};
use crate::{
    Session, SessionEvent, Subscription, TrackName, TrackNamespace, TrackReader,
    modules::{
        moqt::version::Version,
        test_support::{
            DRAFTS, accept_namespace, accept_publish, location, next_event,
            subscribed_track_reader, within,
        },
    },
    object::ContentExists,
    publish::{
        GroupBoundary, OriginalPublisher, OutgoingObject, PublishDoneCode, PublishHandler,
        PublishOption, Retention, TrackDemand,
    },
    subscribe::FilterType,
};

/// A track of an `OriginalPublisher`, published on demand to the first
/// server and then sent again to the second, which has not answered yet.
struct MovingPublish {
    client: Arc<Session>,
    origin: OriginalPublisher,
    demand: mpsc::UnboundedReceiver<TrackDemand>,
    /// One item per UNSUBSCRIBE and per SUBSCRIBE_UPDATE, once the
    /// `OriginalPublisher` has handled it.
    handled: mpsc::UnboundedReceiver<&'static str>,
    a: Taker,
    server_b: Session,
    on_b: PublishHandler,
    app: tokio::task::JoinHandle<()>,
    /// Notified on draft-18 when a server asks for a new group.
    new_group_requested: Arc<Notify>,
}

/// A server that accepted the PUBLISH.
struct Taker {
    server: Session,
    accepted: Subscription,
    reader: TrackReader,
}

impl Taker {
    async fn accept(
        server: Session,
        publish: &PublishHandler,
        forward: bool,
        filter: FilterType,
    ) -> Self {
        let accepted = within(publish.ok(128, filter, forward)).await.unwrap();
        publish.accept_data_receiver().await;
        let reader = subscribed_track_reader(&server, &accepted).await;
        Self {
            server,
            accepted,
            reader,
        }
    }

    async fn next_object(&mut self) -> (u64, Bytes) {
        next_payload(&mut self.reader).await
    }

    async fn publish_done_stream_count(&self) -> u64 {
        let event = next_event(&self.server).await;
        let SessionEvent::PublishDone(done) = event else {
            panic!("expected PUBLISH_DONE, got {event:?}");
        };
        assert_eq!(done.request_id(), self.accepted.request_id());
        assert_eq!(done.status_code(), PublishDoneCode::TrackEnded);
        done.stream_count()
    }
}

impl MovingPublish {
    async fn start(name: &str, version: Version, forward_a: bool, datagrams: bool) -> Self {
        Self::start_after(name, version, forward_a, datagrams, &[]).await
    }

    /// `start`, where each of `written` begins a group between the PUBLISH and
    /// the move.
    async fn start_after(
        name: &str,
        version: Version,
        forward_a: bool,
        datagrams: bool,
        written: &[&'static str],
    ) -> Self {
        let Migration {
            client,
            server_a,
            server_b,
        } = Migration::connect(name, Hop::within(version)).await;
        let client = Arc::new(client);
        let (namespace, track) = moving_track();
        let origin = OriginalPublisher::default();
        origin
            .ensure_track(&namespace, &track, 0, Retention::NewestOnly)
            .await
            .unwrap();
        origin
            .set_delivery(&namespace, &track, datagrams)
            .await
            .unwrap();
        let new_group_requested = Arc::new(Notify::new());
        if version == Version::Draft18 {
            origin
                .accept_new_group_requests(&namespace, &track, new_group_requested.clone())
                .await
                .unwrap();
        }
        let (demand_sender, demand) = mpsc::unbounded_channel();
        origin
            .publish_on_demand(&namespace, &track, demand_sender)
            .await
            .unwrap();
        client_announces(&client, &server_a).await;
        let (handled_sender, handled) = mpsc::unbounded_channel();
        let app = tokio::spawn({
            let (client, origin) = (client.clone(), origin.clone());
            async move {
                while let Ok(event) = client.receive_event().await {
                    let kind = match &event {
                        SessionEvent::Unsubscribe(_) => Some("unsubscribe"),
                        SessionEvent::SubscribeUpdate(_) => Some("update"),
                        _ => None,
                    };
                    origin.handle(event).await;
                    if let Some(kind) = kind {
                        let _ = handled_sender.send(kind);
                    }
                }
            }
        });
        let on_a = async {
            let SessionEvent::Publish(publish) = next_event(&server_a).await else {
                panic!("expected PUBLISH on the old server");
            };
            let accepted = within(publish.ok(128, FilterType::LargestObject, forward_a))
                .await
                .unwrap();
            publish.accept_data_receiver().await;
            accepted
        };
        let (published, accepted) =
            within(async { tokio::join!(origin.publish(&client, &namespace, &track), on_a) }).await;
        published.unwrap();
        let reader = subscribed_track_reader(&server_a, &accepted).await;
        for payload in written {
            write_moving_object(&origin, GroupBoundary::Next, payload).await;
        }
        let server_b = server_b.named_by(&server_a).await;
        accept_namespace(&server_b).await;
        let SessionEvent::Publish(on_b) = next_event(&server_b).await else {
            panic!("expected the PUBLISH on the new server");
        };
        Self {
            client,
            origin,
            demand,
            handled,
            a: Taker {
                server: server_a,
                accepted,
                reader,
            },
            server_b,
            on_b,
            app,
            new_group_requested,
        }
    }

    /// The new server accepts the PUBLISH, and the move ends.
    async fn accept_on_b(self, forward: bool, filter: FilterType) -> MovedPublish {
        let b = Taker::accept(self.server_b, &self.on_b, forward, filter).await;
        assert!(within(self.client.moved_past(0)).await);
        MovedPublish {
            client: self.client,
            origin: self.origin,
            demand: self.demand,
            handled: self.handled,
            a: self.a,
            b,
            app: self.app,
        }
    }
}

struct MovedPublish {
    client: Arc<Session>,
    origin: OriginalPublisher,
    demand: mpsc::UnboundedReceiver<TrackDemand>,
    handled: mpsc::UnboundedReceiver<&'static str>,
    a: Taker,
    b: Taker,
    app: tokio::task::JoinHandle<()>,
}

fn moving_track() -> (TrackNamespace, TrackName) {
    (TrackNamespace::from(["ns"]), TrackName::from("track"))
}

async fn wanted(demand: &mut mpsc::UnboundedReceiver<TrackDemand>) -> bool {
    within(demand.recv()).await.expect("demand reported").wanted
}

async fn write_moving_object(
    origin: &OriginalPublisher,
    group: GroupBoundary,
    payload: &'static str,
) {
    let (namespace, track) = moving_track();
    origin
        .write(
            &namespace,
            &track,
            OutgoingObject::plain(group, Bytes::from_static(payload.as_bytes())),
        )
        .await
        .unwrap();
}

async fn write_moving_group(origin: &OriginalPublisher, payload: &'static str) {
    let (namespace, track) = moving_track();
    origin
        .write_group(&namespace, &track, Bytes::from_static(payload.as_bytes()))
        .await
        .unwrap();
}

/// Ends the track and returns each server's PUBLISH_DONE Stream Count,
/// checking that neither is sent a second one.
async fn end_moved_track(moved: &MovedPublish) -> (u64, u64) {
    let (namespace, track) = moving_track();
    within(moved.origin.end_track(&namespace, &track))
        .await
        .unwrap();
    let counts = (
        moved.a.publish_done_stream_count().await,
        moved.b.publish_done_stream_count().await,
    );
    assert_ends_without_another_publish_done(&moved.client, &moved.a.server, &moved.b.server).await;
    counts
}

/// The old connection closes with nothing more for the application, and
/// the next thing the new server gets is a later PUBLISH.
async fn assert_ends_without_another_publish_done(
    client: &Session,
    server_a: &Session,
    server_b: &Session,
) {
    within(server_a.closed()).await;
    let last = next_event(server_a).await;
    assert!(matches!(last, SessionEvent::Disconnected()), "{last:?}");
    let publisher = client.publisher();
    let (marker, _accepted) = within(async {
        tokio::join!(
            publisher.publish(
                TrackNamespace::from(["ns"]),
                "marker".into(),
                PublishOption::default()
            ),
            accept_publish(server_b)
        )
    })
    .await;
    marker.unwrap();
}

#[tokio::test]
async fn a_moved_publish_the_new_server_alone_forwards_is_wanted_and_sent_there() {
    for version in DRAFTS {
        // Arrange: the old server asks for nothing
        let mut moving =
            MovingPublish::start("moving-publish-new-forwards", version, false, false).await;
        assert!(!wanted(&mut moving.demand).await, "{version:?}");

        // Act
        let mut moved = moving.accept_on_b(true, FilterType::LargestObject).await;
        let wanted_after_move = wanted(&mut moved.demand).await;
        write_moving_group(&moved.origin, "moved").await;
        let on_b = moved.b.next_object().await;
        let counts = end_moved_track(&moved).await;
        moved.app.abort();

        // Assert
        assert!(wanted_after_move, "{version:?}");
        assert_eq!(on_b, payload(0, b"moved"), "{version:?}");
        assert_eq!(counts, (0, 1), "{version:?}");
    }
}

#[tokio::test]
async fn a_moved_publish_the_old_server_alone_forwards_is_sent_there_only() {
    for version in DRAFTS {
        // Arrange
        let mut moving =
            MovingPublish::start("moving-publish-old-forwards", version, true, false).await;
        assert!(!wanted(&mut moving.demand).await, "{version:?}");
        assert!(wanted(&mut moving.demand).await, "{version:?}");

        // Act
        let mut moved = moving.accept_on_b(false, FilterType::LargestObject).await;
        write_moving_group(&moved.origin, "stays").await;
        let on_a = moved.a.next_object().await;
        let demand_change = moved.demand.try_recv();
        let counts = end_moved_track(&moved).await;
        moved.app.abort();

        // Assert
        assert_eq!(on_a, payload(0, b"stays"), "{version:?}");
        assert!(demand_change.is_err(), "{version:?}: {demand_change:?}");
        assert_eq!(counts, (1, 0), "{version:?}");
    }
}

#[tokio::test]
async fn an_update_stops_only_the_objects_of_the_server_that_sent_it() {
    for version in DRAFTS {
        for from_old in [true, false] {
            // Arrange: both servers forward
            let moving = MovingPublish::start("moving-publish-update", version, true, false).await;
            let mut moved = moving.accept_on_b(true, FilterType::LargestObject).await;
            let (updating, other) = if from_old {
                (&moved.a, &mut moved.b)
            } else {
                (&moved.b, &mut moved.a)
            };

            // Act
            within(
                updating
                    .server
                    .subscriber()
                    .update_forward(&updating.accepted, false),
            )
            .await
            .unwrap();
            assert_eq!(within(moved.handled.recv()).await, Some("update"));
            write_moving_group(&moved.origin, "after").await;
            let on_other = other.next_object().await;
            let counts = end_moved_track(&moved).await;
            moved.app.abort();

            // Assert
            assert_eq!(on_other, payload(0, b"after"), "{version:?} {from_old}");
            let expected = if from_old { (0, 1) } else { (1, 0) };
            assert_eq!(counts, expected, "{version:?} {from_old}");
        }
    }
}

#[tokio::test]
async fn an_end_group_in_the_new_servers_publish_ok_limits_only_that_server() {
    for version in DRAFTS {
        // Arrange
        let moving = MovingPublish::start("moving-publish-filter", version, true, false).await;
        let mut moved = moving
            .accept_on_b(
                true,
                FilterType::AbsoluteRange {
                    location: location(0, 0),
                    end_group: 0,
                },
            )
            .await;

        // Act
        write_moving_group(&moved.origin, "inside").await;
        let inside = (moved.a.next_object().await, moved.b.next_object().await);
        write_moving_group(&moved.origin, "past").await;
        let past_on_a = moved.a.next_object().await;
        let counts = end_moved_track(&moved).await;
        moved.app.abort();

        // Assert
        let expected = payload(0, b"inside");
        assert_eq!(inside, (expected.clone(), expected), "{version:?}");
        assert_eq!(past_on_a, payload(1, b"past"), "{version:?}");
        assert_eq!(counts, (2, 1), "{version:?}");
    }
}

#[tokio::test]
async fn the_old_server_unsubscribing_during_the_overlap_drops_only_its_demand() {
    for version in DRAFTS {
        // Arrange: only the old server forwards
        let mut moving =
            MovingPublish::start("moving-publish-unsubscribe", version, true, false).await;
        assert!(!wanted(&mut moving.demand).await, "{version:?}");
        assert!(wanted(&mut moving.demand).await, "{version:?}");
        let mut moved = moving.accept_on_b(false, FilterType::LargestObject).await;
        let (namespace, track) = moving_track();
        let subscribed = moved.origin.subscribed(&namespace, &track).await;

        // Act
        within(moved.a.server.subscriber().unsubscribe(&moved.a.accepted))
            .await
            .unwrap();
        let wanted_after = wanted(&mut moved.demand).await;
        within(moved.a.server.closed()).await;
        let handled = moved.handled.try_recv();
        let still_subscribed = *subscribed.borrow();
        within(moved.origin.end_track(&namespace, &track))
            .await
            .unwrap();
        let count_b = moved.b.publish_done_stream_count().await;
        moved.app.abort();

        // Assert: the application is not told the track ended
        assert!(!wanted_after, "{version:?}");
        assert!(handled.is_err(), "{version:?}: {handled:?}");
        assert!(still_subscribed, "{version:?}");
        assert_eq!(count_b, 0, "{version:?}");
    }
}

#[tokio::test]
async fn end_track_before_the_new_server_answers_ends_the_publish_once_on_each_server() {
    for version in DRAFTS {
        // Arrange: the old server has a stream, the new one holds the PUBLISH
        let mut moving =
            MovingPublish::start("moving-publish-end-unanswered", version, true, false).await;
        write_moving_group(&moving.origin, "old").await;
        let on_a = moving.a.next_object().await;
        let (namespace, track) = moving_track();

        // Act
        within(moving.origin.end_track(&namespace, &track))
            .await
            .unwrap();
        let count_a = moving.a.publish_done_stream_count().await;
        let b = Taker::accept(
            moving.server_b,
            &moving.on_b,
            true,
            FilterType::LargestObject,
        )
        .await;
        let count_b = b.publish_done_stream_count().await;
        assert!(within(moving.client.moved_past(0)).await);
        assert_ends_without_another_publish_done(&moving.client, &moving.a.server, &b.server).await;
        moving.app.abort();

        // Assert
        assert_eq!(on_a, payload(0, b"old"), "{version:?}");
        assert_eq!((count_a, count_b), (1, 0), "{version:?}");
    }
}

#[tokio::test]
async fn end_track_during_the_overlap_ends_the_publish_once_on_each_server() {
    for version in DRAFTS {
        // Arrange: one group before the new server takes the track
        let mut moving =
            MovingPublish::start("moving-publish-end-overlap", version, true, false).await;
        write_moving_group(&moving.origin, "old").await;
        let first = moving.a.next_object().await;
        let mut moved = moving.accept_on_b(true, FilterType::LargestObject).await;
        write_moving_group(&moved.origin, "both").await;
        let on_a = moved.a.next_object().await;
        let on_b = moved.b.next_object().await;

        // Act
        let counts = end_moved_track(&moved).await;
        moved.app.abort();

        // Assert
        assert_eq!(first, payload(0, b"old"), "{version:?}");
        assert_eq!(on_a, payload(1, b"both"), "{version:?}");
        assert_eq!(on_b, payload(1, b"both"), "{version:?}");
        assert_eq!(counts, (2, 1), "{version:?}");
    }
}

#[tokio::test]
async fn a_new_group_request_in_the_new_servers_publish_ok_reaches_the_producer() {
    // Arrange: draft-14 has no NEW_GROUP_REQUEST
    let mut moving =
        MovingPublish::start("moving-publish-new-group", Version::Draft18, true, false).await;
    moving.on_b.new_group_request = Some(0);
    let requested = moving.new_group_requested.clone();

    // Act / Assert: the producer is asked for a group
    let moved = moving.accept_on_b(true, FilterType::LargestObject).await;
    within(requested.notified()).await;
    moved.app.abort();
}

#[tokio::test]
async fn a_moved_datagram_track_goes_by_each_servers_forward_state() {
    for version in DRAFTS {
        // Arrange: the old server asks for nothing
        let mut moving =
            MovingPublish::start("moving-publish-datagram", version, false, true).await;
        assert!(!wanted(&mut moving.demand).await, "{version:?}");
        let mut moved = moving.accept_on_b(true, FilterType::LargestObject).await;
        assert!(wanted(&mut moved.demand).await, "{version:?}");

        // Act: the old server turns forwarding on after the first object
        write_moving_group(&moved.origin, "new only").await;
        let first_on_b = moved.b.next_object().await;
        within(
            moved
                .a
                .server
                .subscriber()
                .update_forward(&moved.a.accepted, true),
        )
        .await
        .unwrap();
        assert_eq!(within(moved.handled.recv()).await, Some("update"));
        write_moving_group(&moved.origin, "both").await;
        let first_on_a = moved.a.next_object().await;
        let second_on_b = moved.b.next_object().await;
        moved.app.abort();

        // Assert
        assert_eq!(first_on_b, payload(0, b"new only"), "{version:?}");
        assert_eq!(first_on_a, payload(1, b"both"), "{version:?}");
        assert_eq!(second_on_b, payload(1, b"both"), "{version:?}");
    }
}

#[tokio::test]
async fn a_publish_sent_again_reports_the_largest_object_of_the_move() {
    for version in DRAFTS {
        // Arrange / Act: two groups go out before the move
        let moving = MovingPublish::start_after(
            "moving-publish-largest",
            version,
            true,
            false,
            &["g0", "g1"],
        )
        .await;
        moving.app.abort();

        // Assert
        assert_eq!(
            moving.on_b.content_exists,
            ContentExists::True {
                location: location(1, 0)
            },
            "{version:?}"
        );
    }
}

#[tokio::test]
async fn an_outlet_added_after_an_unreported_object_starts_at_the_next_group() {
    for version in DRAFTS {
        for reported in [None, Some("g0-key")] {
            for updated in [false, true] {
                // Arrange: an object is written while the new server holds the PUBLISH
                let moving = MovingPublish::start_after(
                    "moving-publish-gap",
                    version,
                    true,
                    false,
                    reported.as_slice(),
                )
                .await;
                let boundary = match reported {
                    Some(_) => GroupBoundary::Within,
                    None => GroupBoundary::Next,
                };
                write_moving_object(&moving.origin, boundary, "g0-unreported").await;
                let mut moved = moving.accept_on_b(true, FilterType::LargestObject).await;

                // Act: an update repeats the Start Location the new server worked out
                if updated {
                    let subscriber = moved.b.server.subscriber();
                    within(subscriber.update_forward(&moved.b.accepted, true))
                        .await
                        .unwrap();
                    assert_eq!(within(moved.handled.recv()).await, Some("update"));
                }
                write_moving_object(&moved.origin, GroupBoundary::Within, "g0-delta").await;
                write_moving_object(&moved.origin, GroupBoundary::Next, "g1-key").await;
                let first_on_b = moved.b.next_object().await;
                moved.app.abort();

                // Assert
                assert_eq!(
                    first_on_b,
                    payload(1, b"g1-key"),
                    "{version:?} {reported:?} {updated}"
                );
            }
        }
    }
}

#[tokio::test]
async fn a_datagram_track_goes_on_in_its_group_after_an_unreported_object() {
    for version in DRAFTS {
        // Arrange: an object is written while the new server holds the PUBLISH
        let moving = MovingPublish::start_after(
            "moving-publish-datagram-gap",
            version,
            true,
            true,
            &["g0-first"],
        )
        .await;
        write_moving_object(&moving.origin, GroupBoundary::Within, "g0-unreported").await;
        let mut moved = moving.accept_on_b(true, FilterType::LargestObject).await;

        // Act
        write_moving_object(&moved.origin, GroupBoundary::Within, "g0-later").await;
        let first_on_b = moved.b.next_object().await;
        moved.app.abort();

        // Assert
        assert_eq!(first_on_b, payload(0, b"g0-later"), "{version:?}");
    }
}

#[tokio::test]
async fn end_track_ends_the_publish_on_a_connection_it_has_no_outlet_for_yet() {
    for version in DRAFTS {
        // Arrange: only the new server wants objects, and it just took the
        // PUBLISH: the outlet of its first take is gone
        let mut moved =
            MovingPublish::start("moving-publish-end-new-target", version, false, false)
                .await
                .accept_on_b(true, FilterType::LargestObject)
                .await;
        while !wanted(&mut moved.demand).await {}
        let context = moved.client.context();
        let (request_id, ..) = context.publish_subscription_requests().remove(0);
        let targets = context.publish_targets(request_id).unwrap();
        let on_b = targets.borrow().last().unwrap().clone();
        assert!(context.leave_publish_subscription(request_id, &context.connection()));
        while wanted(&mut moved.demand).await {}
        assert!(context.add_publish_subscription_target(request_id, on_b));

        // Act
        let (namespace, track) = moving_track();
        within(moved.origin.end_track(&namespace, &track))
            .await
            .unwrap();
        let count_on_b = moved.b.publish_done_stream_count().await;
        moved.app.abort();

        // Assert
        assert_eq!(count_on_b, 0, "{version:?}");
    }
}
