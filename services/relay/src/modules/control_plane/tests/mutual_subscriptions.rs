//! Two relays that feed each other a track, after their publishers left
//! without closing their last group.

use crate::modules::domain::session_id::SessionId;
use std::time::Duration;

use moqt::{
    object::{DataStreamResetCode, SubgroupPart},
    publish::PublishDoneCode,
};
use tokio::{
    sync::mpsc::UnboundedReceiver,
    time::{Instant, sleep},
};

use crate::modules::test_support::{
    directory_fixtures::track_key,
    relay_harness::{
        UpstreamSubgroupStream, UpstreamTrack, fixtures::cached_object::datagram_object,
        mocks::downstream_client as data,
    },
    running_session_workers::RunningSessionWorkers,
    scripted_session::ScriptedPeer,
    settle,
};

/// The relay under test and the other relay, which has one session for the
/// objects it takes and one for the objects it gives.
struct MutualRelays {
    _relay: RunningSessionWorkers,
    publisher: ScriptedPeer,
    publisher_track: UpstreamTrack,
    taking: ScriptedPeer,
    taken: UnboundedReceiver<data::Sent>,
    giving: ScriptedPeer,
    giving_request_id: u64,
    giving_track: UpstreamTrack,
    viewer: ScriptedPeer,
    viewed: UnboundedReceiver<data::Sent>,
}

impl MutualRelays {
    async fn start() -> Self {
        let relay = RunningSessionWorkers::start();
        let publisher = relay.connect(SessionId::new(1)).await;
        let publisher_track = publisher.feed_next_subscription();
        publisher.publish(&track_key());
        settle().await;
        let giving = relay.connect_relay(SessionId::new(2)).await;
        let giving_track = giving.feed_next_subscription();
        let giving_request_id = giving.publish(&track_key());
        settle().await;
        let taking = relay.connect_relay(SessionId::new(3)).await;
        let taken = taking.receive_objects();
        taking.subscribe(&track_key());
        let viewer = relay.connect(SessionId::new(4)).await;
        let viewed = viewer.receive_objects();
        viewer.subscribe(&track_key());
        settle().await;
        Self {
            _relay: relay,
            publisher,
            publisher_track,
            taking,
            taken,
            giving,
            giving_request_id,
            giving_track,
            viewer,
            viewed,
        }
    }

    async fn publisher_leaves(&self) {
        settle().await;
        self.publisher.disconnect();
        settle().await;
    }
}

const QUIET_TIME: Duration = Duration::from_secs(1);
const WITHIN_QUIET_TIME: Duration = Duration::from_millis(900);

/// How long the relay takes to end the subscription of `peer`.
async fn time_until_ended(peer: &ScriptedPeer) -> Duration {
    let started = Instant::now();
    settle().await;
    while peer.publish_done_statuses().is_empty() {
        sleep(Duration::from_millis(100)).await;
        settle().await;
    }
    started.elapsed()
}

fn open_group(track: &UpstreamTrack) -> UpstreamSubgroupStream {
    open_group_at(track, 0)
}

fn open_group_at(track: &UpstreamTrack, group_id: u64) -> UpstreamSubgroupStream {
    let stream = track.open_stream();
    stream.header(group_id);
    stream.object(0);
    stream
}

fn received(sent: &mut UnboundedReceiver<data::Sent>) -> Vec<String> {
    std::iter::from_fn(|| sent.try_recv().ok())
        .map(|sent| match sent {
            data::Sent::Object(SubgroupPart::Header(_)) => "header".to_string(),
            data::Sent::Object(SubgroupPart::Object(object)) | data::Sent::Datagram(object) => {
                format!("object {}", object.location.object_id)
            }
            data::Sent::Reset(DataStreamResetCode::InternalError) => "reset".to_string(),
            other => format!("{other:?}"),
        })
        .collect()
}

#[tokio::test(start_paused = true)]
async fn a_group_only_the_other_relay_holds_open_ends_after_the_quiet_time() {
    // Arrange: the other relay closes its stream only once this one does
    let mut relays = MutualRelays::start().await;
    let _publisher_stream = open_group(&relays.publisher_track);
    let given = open_group(&relays.giving_track);

    // Act
    relays.publisher_leaves().await;
    let relay_waited = time_until_ended(&relays.taking).await;
    given.reset();
    relays
        .giving
        .publish_done_counting(relays.giving_request_id, 1);
    let viewer_waited = time_until_ended(&relays.viewer).await;

    // Assert
    assert_eq!((relay_waited, viewer_waited), (QUIET_TIME, Duration::ZERO));
    assert_eq!(
        relays.taking.publish_done_statuses(),
        [(PublishDoneCode::TrackEnded, 1)]
    );
    for sent in [&mut relays.taken, &mut relays.viewed] {
        assert_eq!(received(sent), ["header", "object 0", "reset"]);
    }
}

#[tokio::test(start_paused = true)]
async fn groups_only_the_other_relay_holds_open_end_after_one_quiet_time() {
    // Arrange
    let mut relays = MutualRelays::start().await;
    let mut streams = Vec::new();
    for group_id in 0..5 {
        streams.push(open_group_at(&relays.publisher_track, group_id));
        streams.push(open_group_at(&relays.giving_track, group_id));
        settle().await;
    }

    // Act: each send task that ends moves the groups behind it up
    relays.publisher_leaves().await;
    let relay_waited = time_until_ended(&relays.taking).await;

    // Assert
    assert_eq!(relay_waited, QUIET_TIME);
    let resets = received(&mut relays.taken)
        .iter()
        .filter(|sent| *sent == "reset")
        .count();
    assert_eq!(resets, 5);
}

#[tokio::test(start_paused = true)]
async fn a_relay_gets_the_rest_of_a_group_that_comes_within_the_quiet_time() {
    // Arrange
    let mut relays = MutualRelays::start().await;
    let _publisher_stream = open_group(&relays.publisher_track);
    let given = open_group(&relays.giving_track);
    relays.publisher_leaves().await;

    // Act: the group ends later than one quiet time after the publisher left
    sleep(WITHIN_QUIET_TIME).await;
    given.object(1);
    settle().await;
    sleep(WITHIN_QUIET_TIME).await;
    given.object(2);
    given.fin();
    let relay_waited = time_until_ended(&relays.taking).await;

    // Assert
    assert_eq!(relay_waited, Duration::ZERO);
    for sent in [&mut relays.taken, &mut relays.viewed] {
        assert_eq!(
            received(sent),
            ["header", "object 0", "object 1", "object 2", "Closed"]
        );
    }
}

#[tokio::test(start_paused = true)]
async fn a_live_relay_subscription_waits_for_what_only_the_other_relay_sends() {
    // Arrange
    let mut relays = MutualRelays::start().await;
    let publisher_stream = open_group(&relays.publisher_track);
    let given = open_group(&relays.giving_track);
    settle().await;

    // Act: the client ends its stream but not its subscription
    publisher_stream.reset();
    settle().await;
    sleep(QUIET_TIME * 2).await;
    given.object(1);
    settle().await;

    // Assert
    assert_eq!(
        received(&mut relays.taken),
        ["header", "object 0", "object 1"]
    );
}

#[tokio::test(start_paused = true)]
async fn datagrams_the_other_relay_still_sends_are_taken_until_the_quiet_time() {
    // Arrange
    let mut relays = MutualRelays::start().await;
    relays
        .publisher_track
        .datagram(datagram_object(0, 0).object);
    relays.giving_track.datagram(datagram_object(0, 0).object);
    relays.publisher_leaves().await;

    // Act
    sleep(WITHIN_QUIET_TIME).await;
    relays.giving_track.datagram(datagram_object(0, 1).object);
    let relay_waited = time_until_ended(&relays.taking).await;

    // Assert
    assert_eq!(relay_waited, QUIET_TIME);
    assert_eq!(received(&mut relays.taken), ["object 0", "object 1"]);
}
