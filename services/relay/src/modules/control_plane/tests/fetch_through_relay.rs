//! FETCH through a running relay: a FETCH gives every object that exists
//! upstream, whatever the relay cached, evicted or missed (draft-14 §9.17,
//! draft-18 §10.12).

use std::{sync::Arc, time::Duration};

use moqt::{
    fetch::FetchOption,
    publish::{GroupBoundary, OriginalPublisher, OutgoingObject, Retention},
    subscribe::SubscribeOption,
};

use crate::modules::{
    auth::test_support::{
        RunningRelay, app_token, connect_draft14_client, connect_draft18_client,
        connect_draft23_client, spawn_relay_offering,
    },
    cascading::route_registry::NoopRelayRouteRegistry,
    domain::track_key::{TrackKey, TrackName},
    test_support::{
        mock_session::wait_until,
        ns,
        relay_clients::{
            NAMESPACE, TRACK, TrackPublisher, fetch_current_group, fetch_range, subscribe_track,
        },
        relay_harness::fixtures::location,
        within,
    },
};

async fn write_object(publisher: &TrackPublisher, group: GroupBoundary, payload: &'static str) {
    let object = OutgoingObject::plain(group, bytes::Bytes::from_static(payload.as_bytes()));
    publisher
        .origin
        .write(&ns(NAMESPACE), &TrackName::from(TRACK), object)
        .await
        .unwrap();
}

fn spawn_relay_for_every_draft() -> RunningRelay {
    spawn_relay_offering(
        app_token(Some(""), Some("")),
        Arc::new(NoopRelayRouteRegistry),
        &[
            moqt::Version::Draft23,
            moqt::Version::Draft18,
            moqt::Version::Draft14,
        ],
    )
}

/// A viewer subscribed with the Largest Object filter.
struct Viewer {
    session: moqt::Session,
    subscription: moqt::Subscription,
    live: moqt::TrackReader,
}

impl Viewer {
    async fn join(
        relay: &RunningRelay,
        connect: impl AsyncFn(&RunningRelay) -> moqt::Session,
    ) -> Self {
        let session = connect(relay).await;
        let subscription = subscribe_track(&session, SubscribeOption::default()).await;
        let live = moqt::TrackReader::new(
            within(session.subscriber().accept_data_receiver(&subscription))
                .await
                .unwrap(),
        );
        Self {
            session,
            subscription,
            live,
        }
    }

    /// Waits until the relay has delivered, and so cached, the next object.
    async fn receive(&mut self, payload: &str) {
        let object = within(self.live.next_object()).await.unwrap().unwrap();
        assert_eq!(&object.payload[..], payload.as_bytes());
    }

    async fn current_group(&self) -> Vec<String> {
        fetch_current_group(&self.session, &self.subscription)
            .await
            .into_iter()
            .map(|object| String::from_utf8(object.payload.to_vec()).unwrap())
            .collect()
    }
}

const WHOLE_GROUP: [&str; 4] = ["group-a", "group-b", "group-c", "group-d"];

/// The first viewer watches `group-a` and `group-b` and leaves, the relay
/// unsubscribes, and the publisher writes `group-c` and `group-d`.
async fn leave_in_the_middle_of_a_group(
    relay: &RunningRelay,
    connect: impl AsyncFn(&RunningRelay) -> moqt::Session,
) -> TrackPublisher {
    let mut publisher = TrackPublisher::retaining_every_object(relay).await;
    let mut first = Viewer::join(relay, connect).await;
    write_object(&publisher, GroupBoundary::Next, "group-a").await;
    first.receive("group-a").await;
    write_object(&publisher, GroupBoundary::Within, "group-b").await;
    first.receive("group-b").await;
    drop(first);
    publisher.next_unsubscribe().await;
    write_object(&publisher, GroupBoundary::Within, "group-c").await;
    write_object(&publisher, GroupBoundary::Within, "group-d").await;
    publisher
}

async fn a_rejoined_viewer_fetches_the_whole_group(
    connect: impl AsyncFn(&RunningRelay) -> moqt::Session,
) {
    // Arrange
    let relay = spawn_relay_for_every_draft();
    let publisher = leave_in_the_middle_of_a_group(&relay, &connect).await;
    let second = Viewer::join(&relay, &connect).await;

    // Act
    let objects = second.current_group().await;

    // Assert
    assert_eq!(objects, WHOLE_GROUP);
    assert_eq!(publisher.fetches_received(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_rejoined_draft14_viewer_fetches_the_objects_published_while_nobody_watched() {
    a_rejoined_viewer_fetches_the_whole_group(connect_draft14_client).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_rejoined_draft18_viewer_fetches_the_objects_published_while_nobody_watched() {
    a_rejoined_viewer_fetches_the_whole_group(connect_draft18_client).await;
}

async fn a_rejoined_viewer_fetches_the_group_still_being_written(
    connect: impl AsyncFn(&RunningRelay) -> moqt::Session,
) {
    // Arrange: the relay receives the group again from `group-e` on
    let relay = spawn_relay_for_every_draft();
    let publisher = leave_in_the_middle_of_a_group(&relay, &connect).await;
    let mut second = Viewer::join(&relay, &connect).await;
    write_object(&publisher, GroupBoundary::Within, "group-e").await;
    second.receive("group-e").await;

    // Act
    let objects = second.current_group().await;

    // Assert: the joined Largest Object ends the range before `group-e`
    assert_eq!(objects, WHOLE_GROUP);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_rejoined_draft14_viewer_fetches_the_group_still_being_written() {
    a_rejoined_viewer_fetches_the_group_still_being_written(connect_draft14_client).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_rejoined_draft18_viewer_fetches_the_group_still_being_written() {
    a_rejoined_viewer_fetches_the_group_still_being_written(connect_draft18_client).await;
}

async fn a_viewer_fetches_past_the_prefix_an_earlier_fetch_cached(
    connect: impl AsyncFn(&RunningRelay) -> moqt::Session,
) {
    // Arrange: a first viewer's Joining FETCH brings only `group-a` and
    // `group-b` into the cache, then the publisher writes on
    let relay = spawn_relay_for_every_draft();
    let mut publisher = TrackPublisher::retaining_every_object(&relay).await;
    write_object(&publisher, GroupBoundary::Next, "group-a").await;
    write_object(&publisher, GroupBoundary::Within, "group-b").await;
    let first = Viewer::join(&relay, &connect).await;
    assert_eq!(first.current_group().await, ["group-a", "group-b"]);
    drop(first);
    publisher.next_unsubscribe().await;
    write_object(&publisher, GroupBoundary::Within, "group-c").await;
    write_object(&publisher, GroupBoundary::Within, "group-d").await;
    let second = Viewer::join(&relay, &connect).await;

    // Act
    let objects = second.current_group().await;

    // Assert
    assert_eq!(objects, WHOLE_GROUP);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_draft14_viewer_fetches_past_the_prefix_an_earlier_fetch_cached() {
    a_viewer_fetches_past_the_prefix_an_earlier_fetch_cached(connect_draft14_client).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_draft18_viewer_fetches_past_the_prefix_an_earlier_fetch_cached() {
    a_viewer_fetches_past_the_prefix_an_earlier_fetch_cached(connect_draft18_client).await;
}

async fn a_viewer_joining_a_live_track_is_served_from_the_cache(
    connect: impl AsyncFn(&RunningRelay) -> moqt::Session,
) {
    // Arrange: the relay fetched `group-a`, written before it subscribed,
    // and received `group-b` live
    let relay = spawn_relay_for_every_draft();
    let publisher = TrackPublisher::retaining_every_object(&relay).await;
    write_object(&publisher, GroupBoundary::Next, "group-a").await;
    let mut first = Viewer::join(&relay, &connect).await;
    assert_eq!(first.current_group().await, ["group-a"]);
    write_object(&publisher, GroupBoundary::Within, "group-b").await;
    first.receive("group-b").await;
    let late = Viewer::join(&relay, &connect).await;

    // Act
    let objects = late.current_group().await;

    // Assert: only the first viewer's FETCH went upstream
    assert_eq!(objects, ["group-a", "group-b"]);
    assert_eq!(publisher.fetches_received(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_draft14_viewer_joining_a_live_track_causes_no_upstream_fetch() {
    a_viewer_joining_a_live_track_is_served_from_the_cache(connect_draft14_client).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_draft18_viewer_joining_a_live_track_causes_no_upstream_fetch() {
    a_viewer_joining_a_live_track_is_served_from_the_cache(connect_draft18_client).await;
}

async fn payloads_of_range(
    session: &moqt::Session,
    start: moqt::object::Location,
    end: moqt::object::Location,
) -> Vec<String> {
    fetch_range(session, start, end)
        .await
        .into_iter()
        .map(|object| String::from_utf8(object.payload.to_vec()).unwrap())
        .collect()
}

async fn a_standalone_fetch_of_an_unwatched_track_reaches_the_publisher(
    connect: impl AsyncFn(&RunningRelay) -> moqt::Session,
) {
    // Arrange
    let relay = spawn_relay_for_every_draft();
    let publisher = leave_in_the_middle_of_a_group(&relay, &connect).await;
    let viewer = connect(&relay).await;

    // Act
    let objects = payloads_of_range(&viewer, location(0, 0), location(0, 0)).await;

    // Assert: draft-14 §9.17; the same range again is known to the cache
    assert_eq!(objects, WHOLE_GROUP);
    assert_eq!(publisher.fetches_received(), 1);
    let again = payloads_of_range(&viewer, location(0, 0), location(0, 4)).await;
    assert_eq!(again, WHOLE_GROUP);
    assert_eq!(publisher.fetches_received(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_draft14_standalone_fetch_of_an_unwatched_track_reaches_the_publisher() {
    a_standalone_fetch_of_an_unwatched_track_reaches_the_publisher(connect_draft14_client).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_draft18_standalone_fetch_of_an_unwatched_track_reaches_the_publisher() {
    a_standalone_fetch_of_an_unwatched_track_reaches_the_publisher(connect_draft18_client).await;
}

fn track() -> TrackKey {
    TrackKey::new(ns(NAMESPACE), TRACK)
}

async fn producers(relay: &RunningRelay, count: usize) {
    wait_until(|| {
        relay
            .server
            .directory()
            .track_state(&track())
            .map_or(0, |state| state.producers.len())
            == count
    })
    .await
    .expect("producer count");
}

/// A publisher that wrote `payloads` as one group before it joined the relay.
async fn publisher_holding(relay: &RunningRelay, payloads: &[&'static str]) -> TrackPublisher {
    let origin = OriginalPublisher::default();
    origin
        .ensure_track(&ns(NAMESPACE), &TrackName::from(TRACK), 0, KEEP)
        .await
        .unwrap();
    for (index, payload) in payloads.iter().enumerate() {
        let group = if index == 0 {
            GroupBoundary::Next
        } else {
            GroupBoundary::Within
        };
        let object = OutgoingObject::plain(group, bytes::Bytes::from_static(payload.as_bytes()));
        origin
            .write(&ns(NAMESPACE), &TrackName::from(TRACK), object)
            .await
            .unwrap();
    }
    TrackPublisher::serve_retaining(relay, origin, KEEP).await
}

const KEEP: Retention = Retention::For(Duration::from_secs(3600));

async fn a_joining_fetch_reaches_the_publisher_that_is_ahead(
    connect: impl AsyncFn(&RunningRelay) -> moqt::Session,
) {
    // Arrange: the newer publisher holds only a prefix of what the older one does
    let relay = spawn_relay_for_every_draft();
    let _ahead = publisher_holding(&relay, &WHOLE_GROUP).await;
    let _behind = publisher_holding(&relay, &WHOLE_GROUP[..2]).await;
    let first = connect(&relay).await;
    let _first_subscription = subscribe_track(&first, SubscribeOption::default()).await;
    producers(&relay, 2).await;
    let viewer = Viewer::join(&relay, &connect).await;

    // Act
    let objects = viewer.current_group().await;

    // Assert
    assert_eq!(objects, WHOLE_GROUP);
}

async fn a_joining_fetch_of_objects_only_a_gone_publisher_had_is_an_error(
    connect: impl AsyncFn(&RunningRelay) -> moqt::Session,
) {
    // Arrange: a viewer is told (0, 3), which only the publisher that then
    // leaves holds
    let relay = spawn_relay_for_every_draft();
    let behind = publisher_holding(&relay, &[]).await;
    let mut first = Viewer::join(&relay, &connect).await;
    write_object(&behind, GroupBoundary::Next, "group-a").await;
    first.receive("group-a").await;
    write_object(&behind, GroupBoundary::Within, "group-b").await;
    first.receive("group-b").await;
    let ahead = publisher_holding(&relay, &WHOLE_GROUP).await;
    producers(&relay, 2).await;
    let viewer = Viewer::join(&relay, &connect).await;
    assert_eq!(
        viewer.subscription.content_exists().largest(),
        Some(location(0, 3))
    );
    drop(ahead);
    producers(&relay, 1).await;
    let mut subscriber = viewer.session.subscriber();

    // Act
    let fetched =
        within(subscriber.fetch_relative_joining(&viewer.subscription, 0, FetchOption::default()))
            .await;

    // Assert: draft-14 §9.16.3; no success that ends before an object the
    // relay knows to exist
    assert!(
        fetched.is_err(),
        "answered {:?}",
        fetched.ok().map(|handle| handle.end_location)
    );
}

async fn a_joining_fetch_reads_an_object_evicted_from_the_middle_of_the_open_group(
    connect: impl AsyncFn(&RunningRelay) -> moqt::Session,
) {
    // Arrange: the eviction leaves (0, 0), (0, 1) and (0, 3) of the open group
    let relay = spawn_relay_for_every_draft();
    let publisher = publisher_holding(&relay, &[]).await;
    let mut first = Viewer::join(&relay, &connect).await;
    for (group, payload) in [
        (GroupBoundary::Next, "group-a"),
        (GroupBoundary::Within, "group-b"),
        (GroupBoundary::Within, "group-c"),
    ] {
        write_object(&publisher, group, payload).await;
        first.receive(payload).await;
    }
    let cache = relay.server.cache_store().get(&track()).unwrap();
    cache.evict(Duration::ZERO);
    let refilled = tokio::time::Instant::now();
    let second = Viewer::join(&relay, &connect).await;
    assert_eq!(second.current_group().await, WHOLE_GROUP[..3]);
    write_object(&publisher, GroupBoundary::Within, "group-d").await;
    first.receive("group-d").await;
    cache.evict(refilled.elapsed());
    let held: Vec<_> = cache
        .cached_payloads()
        .iter()
        .map(|(at, _)| at.object_id)
        .collect();
    assert_eq!(held, [0, 1, 3]);
    let third = Viewer::join(&relay, &connect).await;

    // Act
    let objects = third.current_group().await;

    // Assert
    assert_eq!(objects, WHOLE_GROUP);
}

/// `group-a` and `group-b` of an on-demand track are watched; the viewer
/// leaves, the relay turns Forward off, and the publisher writes `group-c` and
/// `group-d`.
async fn pause_in_the_middle_of_a_group(
    relay: &RunningRelay,
    connect: impl AsyncFn(&RunningRelay) -> moqt::Session,
) -> TrackPublisher {
    let mut publisher = TrackPublisher::on_demand(connect(relay).await).await;
    let mut first = Viewer::join(relay, &connect).await;
    publisher.demand(true).await;
    write_object(&publisher, GroupBoundary::Next, "group-a").await;
    first.receive("group-a").await;
    write_object(&publisher, GroupBoundary::Within, "group-b").await;
    first.receive("group-b").await;
    drop(first);
    publisher.demand(false).await;
    write_object(&publisher, GroupBoundary::Within, "group-c").await;
    write_object(&publisher, GroupBoundary::Within, "group-d").await;
    publisher
}

async fn a_viewer_resuming_a_paused_track_fetches_what_was_published_meanwhile(
    connect: impl AsyncFn(&RunningRelay) -> moqt::Session,
) {
    // Arrange
    let relay = spawn_relay_for_every_draft();
    let mut publisher = pause_in_the_middle_of_a_group(&relay, &connect).await;
    let mut second = Viewer::join(&relay, &connect).await;
    publisher.demand(true).await;

    // Act
    let objects = second.current_group().await;
    write_object(&publisher, GroupBoundary::Within, "group-e").await;

    // Assert: the fetch and the live objects leave no gap
    assert_eq!(objects, WHOLE_GROUP);
    second.receive("group-e").await;
}

async fn a_viewer_joining_after_a_resume_fetches_what_was_published_while_paused(
    connect: impl AsyncFn(&RunningRelay) -> moqt::Session,
) {
    // Arrange
    let relay = spawn_relay_for_every_draft();
    let mut publisher = pause_in_the_middle_of_a_group(&relay, &connect).await;
    let mut second = Viewer::join(&relay, &connect).await;
    publisher.demand(true).await;
    write_object(&publisher, GroupBoundary::Within, "group-e").await;
    second.receive("group-e").await;
    let third = Viewer::join(&relay, &connect).await;

    // Act
    let objects = third.current_group().await;

    // Assert
    assert_eq!(
        objects,
        ["group-a", "group-b", "group-c", "group-d", "group-e"]
    );
}

async fn a_standalone_fetch_of_a_paused_track_reads_what_was_published_meanwhile(
    connect: impl AsyncFn(&RunningRelay) -> moqt::Session,
) {
    // Arrange
    let relay = spawn_relay_for_every_draft();
    let _publisher = pause_in_the_middle_of_a_group(&relay, &connect).await;
    let viewer = connect(&relay).await;

    // Act
    let objects = payloads_of_range(&viewer, location(0, 2), location(0, 4)).await;

    // Assert
    assert_eq!(objects, ["group-c", "group-d"]);
}

async fn a_fetch_reads_a_group_newer_than_the_on_demand_publish_reported(
    connect: impl AsyncFn(&RunningRelay) -> moqt::Session,
) {
    // Arrange: the PUBLISH reports (0, 0); group 1 is written while nobody
    // watches
    let relay = spawn_relay_for_every_draft();
    let publisher = TrackPublisher::on_demand_holding(connect(&relay).await, &["old"]).await;
    producers(&relay, 1).await;
    write_object(&publisher, GroupBoundary::Next, "group-a").await;
    write_object(&publisher, GroupBoundary::Within, "group-b").await;
    let viewer = connect(&relay).await;

    // Act
    let objects = payloads_of_range(&viewer, location(1, 0), location(1, 2)).await;

    // Assert
    assert_eq!(objects, ["group-a", "group-b"]);
}

async fn a_reconnected_publisher_is_fetched_from(
    connect: impl AsyncFn(&RunningRelay) -> moqt::Session,
) {
    // Arrange: the publisher leaves and returns with two more objects
    let relay = spawn_relay_for_every_draft();
    let publisher = publisher_holding(&relay, &[]).await;
    let mut first = Viewer::join(&relay, &connect).await;
    write_object(&publisher, GroupBoundary::Next, "group-a").await;
    first.receive("group-a").await;
    write_object(&publisher, GroupBoundary::Within, "group-b").await;
    first.receive("group-b").await;
    drop(publisher);
    producers(&relay, 0).await;
    let _again = publisher_holding(&relay, &WHOLE_GROUP).await;
    let second = Viewer::join(&relay, &connect).await;

    // Act
    let objects = second.current_group().await;

    // Assert
    assert_eq!(objects, WHOLE_GROUP);
}

macro_rules! on_both_drafts {
    ($($behaviour:ident: $draft14:ident, $draft18:ident;)*) => {$(
        #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
        async fn $draft14() {
            $behaviour(connect_draft14_client).await;
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
        async fn $draft18() {
            $behaviour(connect_draft18_client).await;
        }
    )*};
}

/// draft-18 only: a draft-14 SUBSCRIBE_UPDATE has no answer that could tell
/// what was published while the publisher was paused.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn draft18_viewer_resuming_a_paused_track_fetches_what_was_published_meanwhile() {
    a_viewer_resuming_a_paused_track_fetches_what_was_published_meanwhile(connect_draft18_client)
        .await;
}

on_both_drafts! {
    a_joining_fetch_reaches_the_publisher_that_is_ahead:
        draft14_joining_fetch_reaches_the_publisher_that_is_ahead,
        draft18_joining_fetch_reaches_the_publisher_that_is_ahead;
    a_joining_fetch_of_objects_only_a_gone_publisher_had_is_an_error:
        draft14_joining_fetch_of_objects_only_a_gone_publisher_had_is_an_error,
        draft18_joining_fetch_of_objects_only_a_gone_publisher_had_is_an_error;
    a_joining_fetch_reads_an_object_evicted_from_the_middle_of_the_open_group:
        draft14_joining_fetch_reads_an_object_evicted_from_the_middle_of_the_open_group,
        draft18_joining_fetch_reads_an_object_evicted_from_the_middle_of_the_open_group;
    a_viewer_joining_after_a_resume_fetches_what_was_published_while_paused:
        draft14_viewer_joining_after_a_resume_fetches_what_was_published_while_paused,
        draft18_viewer_joining_after_a_resume_fetches_what_was_published_while_paused;
    a_standalone_fetch_of_a_paused_track_reads_what_was_published_meanwhile:
        draft14_standalone_fetch_of_a_paused_track_reads_what_was_published_meanwhile,
        draft18_standalone_fetch_of_a_paused_track_reads_what_was_published_meanwhile;
    a_fetch_reads_a_group_newer_than_the_on_demand_publish_reported:
        draft14_fetch_reads_a_group_newer_than_the_on_demand_publish_reported,
        draft18_fetch_reads_a_group_newer_than_the_on_demand_publish_reported;
    a_reconnected_publisher_is_fetched_from:
        draft14_reconnected_publisher_is_fetched_from,
        draft18_reconnected_publisher_is_fetched_from;
}

/// draft-23 has no Joining FETCH, so only the Standalone behaviours.
macro_rules! on_draft23 {
    ($($behaviour:ident: $draft23:ident;)*) => {$(
        #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
        async fn $draft23() {
            $behaviour(connect_draft23_client).await;
        }
    )*};
}

on_draft23! {
    a_standalone_fetch_of_an_unwatched_track_reaches_the_publisher:
        draft23_standalone_fetch_of_an_unwatched_track_reaches_the_publisher;
    a_standalone_fetch_of_a_paused_track_reads_what_was_published_meanwhile:
        draft23_standalone_fetch_of_a_paused_track_reads_what_was_published_meanwhile;
    a_fetch_reads_a_group_newer_than_the_on_demand_publish_reported:
        draft23_fetch_reads_a_group_newer_than_the_on_demand_publish_reported;
}
