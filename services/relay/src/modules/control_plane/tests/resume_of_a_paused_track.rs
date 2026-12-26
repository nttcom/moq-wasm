//! How long a SUBSCRIBE of a track whose on-demand publisher is paused waits
//! for the publisher's REQUEST_OK (draft-18 §10.2.11).

use std::{
    sync::{Arc, Mutex},
    time::Duration,
};

use moqt::{
    object::{Location, SubgroupPart},
    publish::PublishDoneCode,
    subscribe::FilterType,
};
use tokio::sync::mpsc::UnboundedReceiver;

use crate::modules::{
    data_plane::cache::{
        subgroup_key::SubgroupKey,
        track_cache::{OpenSubgroupGuard, TrackCache},
    },
    domain::delivery_control::DeliveryControl,
    test_support::{
        directory_fixtures::track_key,
        in_memory_route_registry::InMemoryRouteRegistry,
        mock_session::{MockSubscribeUpdateHandler, UpdateDraft},
        relay_harness::{
            fixtures::{
                cached_object::{datagram_object, stream_key, stream_object},
                location,
            },
            mocks::downstream_client as data,
        },
        running_session_workers::RunningSessionWorkers,
        scripted_session::{ScriptedPeer, Sent},
        settle,
    },
};

const RESUME_ANSWER_WAIT: Duration = Duration::from_secs(1);
const MOMENT: Duration = Duration::from_millis(1);

pub(super) async fn paused_publisher(relay: &RunningSessionWorkers) -> ScriptedPeer {
    let publisher = relay.connect(1).await;
    publisher.hold_update_answers();
    publisher.publish_on_demand(&track_key());
    settle().await;
    publisher
}

fn is_accepted(viewer: &ScriptedPeer, request_id: u64) -> bool {
    viewer.sent().contains(&Sent::SubscribeOk { request_id })
}

#[tokio::test(start_paused = true)]
async fn a_subscribe_waits_one_second_at_most_for_a_resuming_publisher() {
    // Arrange
    let relay = RunningSessionWorkers::start();
    let publisher = paused_publisher(&relay).await;
    let viewer = relay.connect(2).await;
    let request_id = viewer.subscribe(&track_key());

    // Act
    tokio::time::sleep(RESUME_ANSWER_WAIT - MOMENT).await;
    settle().await;
    let accepted_early = is_accepted(&viewer, request_id);
    tokio::time::sleep(2 * MOMENT).await;
    settle().await;

    // Assert: the publisher was asked to resume, and did not answer
    assert_eq!(publisher.forward_updates().len(), 1);
    assert!(!accepted_early);
    assert!(is_accepted(&viewer, request_id));
}

#[tokio::test(start_paused = true)]
async fn a_subscribe_is_accepted_as_soon_as_the_resuming_publisher_answers() {
    // Arrange
    let relay = RunningSessionWorkers::start();
    let publisher = paused_publisher(&relay).await;
    let viewer = relay.connect(2).await;
    let request_id = viewer.subscribe(&track_key());
    settle().await;
    let accepted_early = is_accepted(&viewer, request_id);

    // Act
    publisher.answer_updates(location(0, 9));
    settle().await;

    // Assert: without any time passing
    assert!(!accepted_early);
    assert!(is_accepted(&viewer, request_id));
    let cache = relay.cache_store.get(&track_key()).unwrap();
    assert_eq!(cache.largest_known(), Some(location(0, 9)));
}

#[tokio::test(start_paused = true)]
async fn a_subscribe_of_a_track_already_flowing_waits_for_nothing() {
    // Arrange: the first viewer gave up waiting for the publisher's answer
    let relay = RunningSessionWorkers::start();
    let _publisher = paused_publisher(&relay).await;
    let first = relay.connect(2).await;
    first.subscribe(&track_key());
    tokio::time::sleep(RESUME_ANSWER_WAIT + MOMENT).await;
    settle().await;
    let second = relay.connect(3).await;

    // Act
    let request_id = second.subscribe(&track_key());
    settle().await;

    // Assert
    assert!(is_accepted(&second, request_id));
}

#[tokio::test(start_paused = true)]
async fn a_largest_object_answered_after_the_wait_is_still_recorded() {
    // Arrange
    let relay = RunningSessionWorkers::start();
    let publisher = paused_publisher(&relay).await;
    let viewer = relay.connect(2).await;
    viewer.subscribe(&track_key());
    tokio::time::sleep(3 * RESUME_ANSWER_WAIT).await;
    settle().await;

    // Act
    publisher.answer_updates(location(0, 9));
    settle().await;

    // Assert
    let cache = relay.cache_store.get(&track_key()).unwrap();
    assert_eq!(cache.largest_known(), Some(location(0, 9)));
}

#[tokio::test(start_paused = true)]
async fn a_stalled_update_write_holds_a_subscribe_for_one_second_at_most() {
    // Arrange
    let relay = RunningSessionWorkers::start();
    let publisher = paused_publisher(&relay).await;
    publisher.stall_update_writes();
    let viewer = relay.connect(2).await;
    let request_id = viewer.subscribe(&track_key());

    // Act
    tokio::time::sleep(RESUME_ANSWER_WAIT + MOMENT).await;
    settle().await;

    // Assert: the update was started and never finished
    assert_eq!(publisher.forward_updates().len(), 1);
    assert!(
        is_accepted(&viewer, request_id),
        "still held after the wait"
    );
}

#[tokio::test(start_paused = true)]
async fn a_largest_object_answered_after_the_publisher_left_is_not_recorded() {
    // Arrange: the publisher ends its track while the update is unanswered
    let relay = RunningSessionWorkers::start();
    let publisher = relay.connect(1).await;
    publisher.hold_update_answers();
    let publish = publisher.publish_on_demand(&track_key());
    settle().await;
    let viewer = relay.connect(2).await;
    viewer.subscribe(&track_key());
    settle().await;
    publisher.publish_done(publish);
    settle().await;
    tokio::time::sleep(Duration::from_secs(3)).await;
    settle().await;
    assert!(
        relay
            .local_pub_sub_directory
            .track_state(&track_key())
            .is_none_or(|track| track.producers.is_empty())
    );

    // Act
    publisher.answer_updates(location(0, 9));
    settle().await;

    // Assert
    let largest = relay
        .cache_store
        .get(&track_key())
        .and_then(|cache| cache.largest_known());
    assert_eq!(largest, None);
}

#[tokio::test(start_paused = true)]
async fn a_flowing_publisher_spares_a_subscribe_the_wait_for_a_paused_one() {
    // Arrange
    let relay = RunningSessionWorkers::start();
    let _paused = paused_publisher(&relay).await;
    let flowing = relay.connect(3).await;
    flowing.publish(&track_key());
    settle().await;
    let viewer = relay.connect(2).await;

    // Act
    let request_id = viewer.subscribe(&track_key());
    settle().await;

    // Assert
    assert!(is_accepted(&viewer, request_id));
}

#[tokio::test(start_paused = true)]
async fn a_busy_publisher_session_worker_holds_a_subscribe_for_one_second_at_most() {
    // Arrange: the worker is stuck registering another namespace
    let registry = Arc::new(InMemoryRouteRegistry::default());
    let relay = RunningSessionWorkers::start_with_route_registry(registry.clone());
    let publisher = paused_publisher(&relay).await;
    let held = registry.hold_next_route_call();
    publisher.publish_namespace("other");
    settle().await;
    let viewer = relay.connect(2).await;

    // Act
    let request_id = viewer.subscribe(&track_key());
    tokio::time::sleep(RESUME_ANSWER_WAIT + MOMENT).await;
    settle().await;

    // Assert: the update is not even written yet
    assert!(publisher.forward_updates().is_empty());
    assert!(is_accepted(&viewer, request_id));
    held.notify_one();
}

#[tokio::test(start_paused = true)]
async fn a_resuming_publisher_counts_as_sending_the_track_only_after_the_wait() {
    // Arrange
    let relay = RunningSessionWorkers::start();
    let _publisher = paused_publisher(&relay).await;
    let viewer = relay.connect(2).await;
    viewer.subscribe(&track_key());
    settle().await;
    let receives = || {
        relay
            .local_pub_sub_directory
            .track_state(&track_key())
            .is_some_and(|track| track.receives_the_track)
    };
    let before = receives();

    // Act
    tokio::time::sleep(RESUME_ANSWER_WAIT + MOMENT).await;
    settle().await;

    // Assert: until then a FETCH past the cache is asked upstream
    assert!(!before);
    assert!(receives());
}

#[tokio::test(start_paused = true)]
async fn a_resumed_publisher_stays_resumed_until_the_subscriber_is_registered() {
    // Arrange: the SUBSCRIBE stops before it registers its consumer
    let relay = RunningSessionWorkers::start();
    let publisher = paused_publisher(&relay).await;
    relay.local_pub_sub_directory.steps.hold();
    let viewer = relay.connect(2).await;
    viewer.subscribe(&track_key());
    settle().await;

    // Act
    publisher.answer_updates(location(0, 9));
    settle().await;

    // Assert: the publisher is not paused again in between
    assert_eq!(relay.local_pub_sub_directory.steps.held().len(), 1);
    let forward: Vec<bool> = publisher
        .forward_updates()
        .into_iter()
        .map(|(_, forward)| forward)
        .collect();
    assert_eq!(forward, [true]);
}

#[tokio::test(start_paused = true)]
async fn a_subscribe_waits_for_every_resuming_publisher() {
    // Arrange
    let relay = RunningSessionWorkers::start();
    let first = paused_publisher(&relay).await;
    let second = relay.connect(3).await;
    second.hold_update_answers();
    second.publish_on_demand(&track_key());
    settle().await;
    let viewer = relay.connect(2).await;
    let request_id = viewer.subscribe(&track_key());
    settle().await;

    // Act
    first.answer_updates(location(0, 9));
    settle().await;
    let accepted_after_one = is_accepted(&viewer, request_id);
    second.answer_updates(location(0, 9));
    settle().await;

    // Assert
    assert!(!accepted_after_one);
    assert!(is_accepted(&viewer, request_id));
}

#[tokio::test(start_paused = true)]
async fn a_failed_update_write_ends_the_wait_at_once() {
    // Arrange
    let relay = RunningSessionWorkers::start();
    let publisher = paused_publisher(&relay).await;
    publisher.fail_update_writes();
    let viewer = relay.connect(2).await;

    // Act
    let request_id = viewer.subscribe(&track_key());
    settle().await;

    // Assert: without any time passing
    assert!(is_accepted(&viewer, request_id));
}

#[tokio::test(start_paused = true)]
async fn an_error_answer_to_the_update_ends_the_wait_at_once() {
    // Arrange
    let relay = RunningSessionWorkers::start();
    let publisher = paused_publisher(&relay).await;
    let viewer = relay.connect(2).await;
    let request_id = viewer.subscribe(&track_key());
    settle().await;

    // Act
    publisher.refuse_updates();
    settle().await;

    // Assert: without any time passing
    assert!(is_accepted(&viewer, request_id));
}

#[derive(Clone, Copy, Debug)]
pub(super) enum Delivery {
    Stream,
    Datagram,
}

const DELIVERIES: [Delivery; 2] = [Delivery::Stream, Delivery::Datagram];

/// Puts an object the publisher sends live into the relay's cache. The group
/// stays open while the guard lives.
pub(super) fn arrive(
    cache: &TrackCache,
    delivery: Delivery,
    at: Location,
) -> OpenSubgroupGuard<'_> {
    let (key, object) = match delivery {
        Delivery::Stream => (
            stream_key(at.group_id),
            stream_object(at.group_id, at.object_id),
        ),
        Delivery::Datagram => (
            SubgroupKey::Datagram {
                group_id: at.group_id,
            },
            datagram_object(at.group_id, at.object_id),
        ),
    };
    let open = cache.open_subgroup(key);
    let _ = open.insert(object);
    open
}

/// Lets the held SUBSCRIBE go on, one step after another.
pub(super) async fn release_held_steps(relay: &RunningSessionWorkers) {
    loop {
        let held = relay.local_pub_sub_directory.steps.held();
        if held.is_empty() {
            break;
        }
        for (task, _) in held {
            relay.local_pub_sub_directory.steps.release(task);
        }
        settle().await;
    }
}

pub(super) fn received(objects: &mut UnboundedReceiver<data::Sent>) -> Vec<Location> {
    let mut locations = Vec::new();
    while let Ok(sent) = objects.try_recv() {
        match sent {
            data::Sent::Object(SubgroupPart::Object(object)) => locations.push(object.location),
            data::Sent::Datagram(object) => locations.push(object.location),
            _ => {}
        }
    }
    locations
}

/// A viewer whose SUBSCRIBE is held for the publisher `paused_publisher`
/// returned, and the objects it gets.
pub(super) async fn held_viewer(
    relay: &RunningSessionWorkers,
    session_id: u64,
) -> (ScriptedPeer, UnboundedReceiver<data::Sent>) {
    let viewer = relay.connect(session_id).await;
    let objects = viewer.receive_objects();
    viewer.subscribe(&track_key());
    settle().await;
    (viewer, objects)
}

#[tokio::test(start_paused = true)]
async fn an_object_arriving_before_the_answer_is_delivered() {
    for delivery in DELIVERIES {
        for answer in [Some(location(0, 4)), None] {
            // Arrange
            let relay = RunningSessionWorkers::start();
            let publisher = paused_publisher(&relay).await;
            let cache = relay.cache_store.get_or_create(&track_key());
            let (_viewer, mut objects) = held_viewer(&relay, 2).await;
            let _live = arrive(&cache, delivery, location(1, 0));

            // Act
            publisher.answer_updates_with(answer);
            settle().await;

            // Assert
            assert_eq!(
                received(&mut objects),
                [location(1, 0)],
                "{delivery:?} {answer:?}"
            );
        }
    }
}

#[tokio::test(start_paused = true)]
async fn an_object_arriving_while_the_answer_never_comes_is_delivered() {
    for delivery in DELIVERIES {
        // Arrange
        let relay = RunningSessionWorkers::start();
        let _publisher = paused_publisher(&relay).await;
        let cache = relay.cache_store.get_or_create(&track_key());
        let (_viewer, mut objects) = held_viewer(&relay, 2).await;
        let _live = arrive(&cache, delivery, location(1, 0));

        // Act
        tokio::time::sleep(RESUME_ANSWER_WAIT + MOMENT).await;
        settle().await;

        // Assert
        assert_eq!(received(&mut objects), [location(1, 0)], "{delivery:?}");
    }
}

#[tokio::test(start_paused = true)]
async fn what_the_resumed_publisher_names_as_largest_is_not_sent_live() {
    // Arrange
    let relay = RunningSessionWorkers::start();
    let publisher = paused_publisher(&relay).await;
    let cache = relay.cache_store.get_or_create(&track_key());
    let (_viewer, mut objects) = held_viewer(&relay, 2).await;
    let _live = arrive(&cache, Delivery::Stream, location(1, 0));
    let _next = arrive(&cache, Delivery::Stream, location(2, 0));

    // Act
    publisher.answer_updates(location(1, 0));
    settle().await;

    // Assert
    assert_eq!(received(&mut objects), [location(2, 0)]);
}

#[tokio::test(start_paused = true)]
async fn an_object_arriving_between_the_answers_of_two_publishers_is_delivered() {
    // Arrange
    let relay = RunningSessionWorkers::start();
    let first = paused_publisher(&relay).await;
    let second = relay.connect(3).await;
    second.hold_update_answers();
    second.publish_on_demand(&track_key());
    settle().await;
    let cache = relay.cache_store.get_or_create(&track_key());
    let (_viewer, mut objects) = held_viewer(&relay, 2).await;
    first.answer_updates(location(0, 4));
    settle().await;
    let _live = arrive(&cache, Delivery::Stream, location(1, 0));

    // Act
    second.answer_updates(location(0, 4));
    settle().await;

    // Assert
    assert_eq!(received(&mut objects), [location(1, 0)]);
}

#[tokio::test(start_paused = true)]
async fn a_subscribe_that_joins_the_hold_later_starts_after_what_had_arrived() {
    // Arrange
    let relay = RunningSessionWorkers::start();
    let publisher = paused_publisher(&relay).await;
    let cache = relay.cache_store.get_or_create(&track_key());
    let (_first, mut first_objects) = held_viewer(&relay, 2).await;
    let _live = arrive(&cache, Delivery::Stream, location(1, 0));
    let (_second, mut second_objects) = held_viewer(&relay, 4).await;

    // Act
    publisher.answer_updates(location(0, 4));
    settle().await;
    let _next = arrive(&cache, Delivery::Stream, location(2, 0));
    settle().await;

    // Assert
    assert_eq!(
        received(&mut first_objects),
        [location(1, 0), location(2, 0)]
    );
    assert_eq!(received(&mut second_objects), [location(2, 0)]);
}

#[tokio::test(start_paused = true)]
async fn the_largest_of_the_answers_is_not_sent_live_whichever_publisher_gave_it() {
    // Arrange
    let relay = RunningSessionWorkers::start();
    let first = paused_publisher(&relay).await;
    let second = relay.connect(3).await;
    second.hold_update_answers();
    second.publish_on_demand(&track_key());
    settle().await;
    let cache = relay.cache_store.get_or_create(&track_key());
    let (_viewer, mut objects) = held_viewer(&relay, 2).await;
    let _live = arrive(&cache, Delivery::Stream, location(1, 0));
    let _next = arrive(&cache, Delivery::Stream, location(2, 0));

    // Act
    first.answer_updates(location(1, 0));
    settle().await;
    second.answer_updates(location(0, 4));
    settle().await;

    // Assert
    assert_eq!(received(&mut objects), [location(2, 0)]);
}

#[tokio::test(start_paused = true)]
async fn what_a_publisher_joining_during_the_hold_already_has_is_not_sent_live() {
    // Arrange
    let relay = RunningSessionWorkers::start();
    let first = paused_publisher(&relay).await;
    let cache = relay.cache_store.get_or_create(&track_key());
    let (_viewer, mut objects) = held_viewer(&relay, 2).await;
    let second = relay.connect(3).await;
    second.publish_on_demand_holding(&track_key(), location(1, 0));
    settle().await;
    let _live = arrive(&cache, Delivery::Stream, location(1, 0));
    let _next = arrive(&cache, Delivery::Stream, location(2, 0));

    // Act
    first.answer_updates(location(0, 4));
    settle().await;

    // Assert
    assert_eq!(received(&mut objects), [location(2, 0)]);
}

#[tokio::test(start_paused = true)]
async fn the_largest_answer_of_a_resume_wins_over_one_that_follows_it() {
    // Arrange: the updates of a first viewer that left are still unanswered
    let relay = RunningSessionWorkers::start();
    let publisher = paused_publisher(&relay).await;
    let first = relay.connect(4).await;
    let request_id = first.subscribe(&track_key());
    settle().await;
    first.unsubscribe(request_id);
    settle().await;
    let (viewer, _objects) = held_viewer(&relay, 2).await;

    // Act: the answers of the three updates, on, off and on
    publisher.answer_first_update(Some(location(0, 9)));
    settle().await;
    publisher.answer_first_update(None);
    settle().await;
    publisher.answer_first_update(Some(location(0, 4)));
    settle().await;

    // Assert
    assert_eq!(viewer.told(), [Some(location(0, 9))]);
}

/// A viewer that subscribed, got the track's first object, and paused it.
struct PausedViewer {
    publisher: ScriptedPeer,
    publish: u64,
    viewer: ScriptedPeer,
    objects: UnboundedReceiver<data::Sent>,
    request_id: u64,
    cache: Arc<TrackCache>,
}

async fn paused_viewer(relay: &RunningSessionWorkers) -> PausedViewer {
    let publisher = relay.connect(1).await;
    publisher.hold_update_answers();
    let publish = publisher.publish_on_demand(&track_key());
    settle().await;
    let viewer = relay.connect(2).await;
    let mut objects = viewer.receive_objects();
    let request_id = viewer.subscribe(&track_key());
    settle().await;
    let cache = relay.cache_store.get_or_create(&track_key());
    drop(arrive(&cache, Delivery::Stream, location(0, 0)));
    publisher.answer_updates(location(0, 0));
    settle().await;
    viewer.update_forward(request_id, false);
    settle().await;
    publisher.answer_updates(location(0, 0));
    settle().await;
    received(&mut objects);
    PausedViewer {
        publisher,
        publish,
        viewer,
        objects,
        request_id,
        cache,
    }
}

type Answers = Arc<Mutex<Vec<Option<Location>>>>;

fn answered(answers: &Answers) -> Vec<Option<Location>> {
    answers.lock().unwrap().clone()
}

fn joining_location(relay: &RunningSessionWorkers, request_id: u64) -> Option<Location> {
    relay
        .local_pub_sub_directory
        .get_downstream_subscription(2, request_id)
        .unwrap()
        .joining_location
}

fn delivery_control(relay: &RunningSessionWorkers, request_id: u64) -> DeliveryControl {
    relay
        .local_pub_sub_directory
        .downstream_delivery_control(2, request_id)
        .unwrap()
}

fn last_forward(publisher: &ScriptedPeer) -> Option<bool> {
    publisher
        .forward_updates()
        .last()
        .map(|&(_, forward)| forward)
}

fn resuming(request_id: u64) -> MockSubscribeUpdateHandler {
    MockSubscribeUpdateHandler::new(UpdateDraft::Draft18, request_id, true, None)
}

#[tokio::test(start_paused = true)]
async fn an_update_resuming_a_paused_track_is_told_what_was_published_while_paused() {
    // Arrange
    let relay = RunningSessionWorkers::start();
    let paused = paused_viewer(&relay).await;

    // Act: the publisher reports what it published while paused
    let told = paused.viewer.update_forward(paused.request_id, true);
    settle().await;
    let told_early = answered(&told);
    let asked = paused.publisher.forward_updates();
    paused.publisher.answer_updates(location(0, 1));
    settle().await;

    // Assert: the publisher stays asked for the track once it is answered
    assert_eq!(told_early, []);
    assert_eq!(answered(&told), [Some(location(0, 1))]);
    assert_eq!(
        joining_location(&relay, paused.request_id),
        Some(location(0, 1))
    );
    assert_eq!(paused.publisher.forward_updates(), asked);
}

#[tokio::test(start_paused = true)]
async fn an_object_arriving_while_the_update_waits_is_sent_once_after_the_answer() {
    // Arrange
    let relay = RunningSessionWorkers::start();
    let mut paused = paused_viewer(&relay).await;
    let told = paused.viewer.update_forward(paused.request_id, true);
    settle().await;

    // Act
    let _live = arrive(&paused.cache, Delivery::Stream, location(1, 0));
    settle().await;
    let told_early = answered(&told);
    let sent_early = received(&mut paused.objects);
    paused.publisher.answer_updates(location(0, 1));
    settle().await;

    // Assert
    assert_eq!((told_early, sent_early), (vec![], vec![]));
    assert_eq!(answered(&told), [Some(location(0, 1))]);
    assert_eq!(
        joining_location(&relay, paused.request_id),
        Some(location(0, 1))
    );
    assert_eq!(received(&mut paused.objects), [location(1, 0)]);
}

#[tokio::test(start_paused = true)]
async fn what_a_group_open_before_the_pause_got_while_the_update_waits_is_sent() {
    // Arrange: a group being sent to the viewer, then both paused
    let relay = RunningSessionWorkers::start();
    let mut paused = paused_viewer(&relay).await;
    paused.viewer.update_forward(paused.request_id, true);
    settle().await;
    paused.publisher.answer_updates(location(0, 0));
    let group = arrive(&paused.cache, Delivery::Stream, location(1, 0));
    settle().await;
    paused.viewer.update_forward(paused.request_id, false);
    settle().await;
    paused.publisher.answer_updates(location(1, 0));
    settle().await;
    assert_eq!(received(&mut paused.objects), [location(1, 0)]);
    let told = paused.viewer.update_forward(paused.request_id, true);
    settle().await;

    // Act: the group ends before the publisher states what it published
    let _ = group.insert(stream_object(1, 1));
    drop(group);
    settle().await;
    paused.publisher.answer_updates(location(1, 0));
    settle().await;

    // Assert
    assert_eq!(answered(&told), [Some(location(1, 0))]);
    assert_eq!(received(&mut paused.objects), [location(1, 1)]);
}

#[tokio::test(start_paused = true)]
async fn what_one_publisher_sent_live_and_another_states_is_left_to_the_joining_fetch() {
    // Arrange: two paused publishers, one of which resumes and sends
    let relay = RunningSessionWorkers::start();
    let mut paused = paused_viewer(&relay).await;
    let other = relay.connect(3).await;
    other.hold_update_answers();
    other.publish_on_demand(&track_key());
    settle().await;
    let told = paused.viewer.update_forward(paused.request_id, true);
    settle().await;
    paused.publisher.answer_updates(location(0, 0));
    let _live = arrive(&paused.cache, Delivery::Stream, location(1, 0));
    settle().await;

    // Act: the other one states what the first already sent
    other.answer_updates(location(1, 0));
    settle().await;

    // Assert: a Joining FETCH ends with it, so it is not sent live as well
    assert_eq!(answered(&told), [Some(location(1, 0))]);
    assert_eq!(
        joining_location(&relay, paused.request_id),
        Some(location(1, 0))
    );
    assert_eq!(received(&mut paused.objects), []);
}

#[tokio::test(start_paused = true)]
async fn what_one_publisher_sent_live_and_another_states_is_left_to_the_fill() {
    // Arrange: two paused publishers, one of which resumes and sends
    let relay = RunningSessionWorkers::start();
    let mut paused = paused_viewer(&relay).await;
    let other = relay.connect(3).await;
    other.hold_update_answers();
    other.publish_on_demand(&track_key());
    settle().await;
    let mut update = resuming(paused.request_id);
    update.fill = Some(moqt::fetch::Fill {
        request_id: 0,
        start_location: location(1, 0),
        end_location: location(1, 1),
        subscriber_priority: 128,
        group_order: moqt::object::GroupOrder::Ascending,
        fill_timeout: None,
        range_filters: Default::default(),
    });
    let told = paused.viewer.update(update);
    settle().await;
    paused.publisher.answer_updates(location(0, 0));
    let _live = arrive(&paused.cache, Delivery::Stream, location(1, 0));
    settle().await;

    // Act
    other.answer_updates(location(1, 0));
    settle().await;

    // Assert
    assert_eq!(answered(&told), [Some(location(1, 0))]);
    assert_eq!(paused.viewer.fetched(), [location(1, 0)]);
    assert_eq!(received(&mut paused.objects), []);
}

#[tokio::test(start_paused = true)]
async fn a_relative_filter_is_resolved_against_what_the_resumed_publisher_states() {
    // Arrange
    let relay = RunningSessionWorkers::start();
    let paused = paused_viewer(&relay).await;
    let told = paused.viewer.update(MockSubscribeUpdateHandler::new(
        UpdateDraft::Draft18,
        paused.request_id,
        true,
        Some(FilterType::LargestObject),
    ));
    settle().await;

    // Act
    paused.publisher.answer_updates(location(0, 1));
    settle().await;

    // Assert
    assert_eq!(answered(&told), [Some(location(0, 1))]);
    assert_eq!(
        delivery_control(&relay, paused.request_id).start,
        Some(location(0, 2))
    );
}

#[tokio::test(start_paused = true)]
async fn an_update_resuming_a_track_another_publisher_sends_is_answered_at_once() {
    // Arrange
    let relay = RunningSessionWorkers::start();
    let mut paused = paused_viewer(&relay).await;
    let flowing = relay.connect(3).await;
    flowing.publish(&track_key());
    settle().await;

    // Act
    let told = paused.viewer.update_forward(paused.request_id, true);
    settle().await;
    let told_at_once = answered(&told);
    let _live = arrive(&paused.cache, Delivery::Stream, location(1, 0));
    settle().await;

    // Assert
    assert_eq!(told_at_once, [Some(location(0, 0))]);
    assert_eq!(received(&mut paused.objects), [location(1, 0)]);
}

#[tokio::test(start_paused = true)]
async fn an_update_resuming_a_track_another_viewer_keeps_flowing_is_answered_at_once() {
    // Arrange
    let relay = RunningSessionWorkers::start();
    let paused = paused_viewer(&relay).await;
    let other = relay.connect(3).await;
    other.subscribe(&track_key());
    settle().await;
    paused.publisher.answer_updates(location(0, 1));
    settle().await;

    // Act
    let told = paused.viewer.update_forward(paused.request_id, true);
    settle().await;

    // Assert
    assert_eq!(answered(&told), [Some(location(0, 1))]);
}

#[tokio::test(start_paused = true)]
async fn an_update_keeping_a_paused_track_paused_does_not_resume_the_publisher() {
    // Arrange
    let relay = RunningSessionWorkers::start();
    let paused = paused_viewer(&relay).await;
    let asked_before = paused.publisher.forward_updates();

    // Act
    let told = paused.viewer.update_forward(paused.request_id, false);
    settle().await;

    // Assert
    assert_eq!(answered(&told), [Some(location(0, 0))]);
    assert_eq!(paused.publisher.forward_updates(), asked_before);
}

#[tokio::test(start_paused = true)]
async fn an_update_waits_one_second_at_most_for_a_resuming_publisher() {
    // Arrange
    let relay = RunningSessionWorkers::start();
    let paused = paused_viewer(&relay).await;
    let told = paused.viewer.update_forward(paused.request_id, true);

    // Act
    tokio::time::sleep(RESUME_ANSWER_WAIT - MOMENT).await;
    settle().await;
    let told_early = answered(&told);
    tokio::time::sleep(2 * MOMENT).await;
    settle().await;

    // Assert
    assert_eq!(told_early, []);
    assert_eq!(answered(&told), [Some(location(0, 0))]);
}

#[tokio::test(start_paused = true)]
async fn a_publisher_leaving_ends_the_wait_of_an_update() {
    // Arrange
    let relay = RunningSessionWorkers::start();
    let paused = paused_viewer(&relay).await;
    let told = paused.viewer.update_forward(paused.request_id, true);
    settle().await;
    let told_early = answered(&told);

    // Act
    paused.publisher.publish_done(paused.publish);
    settle().await;

    // Assert: without any time passing
    assert_eq!(told_early, []);
    assert_eq!(answered(&told).len(), 1);
}

#[tokio::test(start_paused = true)]
async fn a_draft14_update_resuming_a_paused_track_does_not_wait() {
    // Arrange
    let relay = RunningSessionWorkers::start();
    let paused = paused_viewer(&relay).await;

    // Act
    let told = paused.viewer.update(MockSubscribeUpdateHandler::new(
        UpdateDraft::Draft14,
        paused.request_id,
        true,
        None,
    ));
    settle().await;

    // Assert
    assert_eq!(answered(&told).len(), 1);
}

#[tokio::test(start_paused = true)]
async fn an_update_answered_too_late_after_the_wait_ends_the_subscription() {
    // Arrange
    let relay = RunningSessionWorkers::start();
    let mut paused = paused_viewer(&relay).await;
    paused.viewer.update(MockSubscribeUpdateHandler::new(
        UpdateDraft::Draft18TimedOut,
        paused.request_id,
        true,
        None,
    ));
    settle().await;
    let _live = arrive(&paused.cache, Delivery::Stream, location(1, 0));
    settle().await;
    let done_early = paused.viewer.publish_done_statuses();

    // Act
    paused.publisher.answer_updates(location(0, 1));
    settle().await;

    // Assert: draft-18 §10.9.1; nothing of the update was applied
    assert_eq!(done_early, []);
    assert_eq!(received(&mut paused.objects), []);
    assert_eq!(
        paused.viewer.publish_done_statuses(),
        [(PublishDoneCode::UpdateFailed, 0)]
    );
}

#[tokio::test(start_paused = true)]
async fn an_update_changing_the_filter_and_priority_applies_them_with_its_answer() {
    // Arrange
    let relay = RunningSessionWorkers::start();
    let mut paused = paused_viewer(&relay).await;
    let filter = FilterType::AbsoluteStart {
        location: location(2, 0),
    };

    // Act
    let told = paused.viewer.update(
        MockSubscribeUpdateHandler::new(
            UpdateDraft::Draft18,
            paused.request_id,
            true,
            Some(filter),
        )
        .with_subscriber_priority(7),
    );
    settle().await;
    let applied = delivery_control(&relay, paused.request_id);
    let _before_start = arrive(&paused.cache, Delivery::Stream, location(1, 0));
    let _from_start = arrive(&paused.cache, Delivery::Stream, location(2, 0));
    settle().await;
    paused.publisher.answer_updates(location(0, 1));
    settle().await;

    // Assert
    assert!(!applied.forward && applied.subscriber_priority != 7);
    let applied = delivery_control(&relay, paused.request_id);
    assert_eq!(applied.subscriber_priority, 7);
    assert_eq!(applied.start, Some(location(2, 0)));
    assert_eq!(answered(&told), [Some(location(0, 1))]);
    assert_eq!(received(&mut paused.objects), [location(2, 0)]);
}

#[tokio::test(start_paused = true)]
async fn a_second_update_turning_forward_off_is_applied_after_the_first_is_answered() {
    // Arrange
    let relay = RunningSessionWorkers::start();
    let mut paused = paused_viewer(&relay).await;
    let first = paused.viewer.update(resuming(paused.request_id));
    let second = paused.viewer.update_forward(paused.request_id, false);
    settle().await;
    let _live = arrive(&paused.cache, Delivery::Stream, location(1, 0));
    settle().await;
    let second_early = answered(&second);

    // Act
    paused.publisher.answer_updates(location(0, 1));
    settle().await;

    // Assert
    assert_eq!(second_early, []);
    assert_eq!(answered(&first), [Some(location(0, 1))]);
    assert_eq!(answered(&second).len(), 1);
    assert_eq!(received(&mut paused.objects), []);
    assert!(!delivery_control(&relay, paused.request_id).forward);
    assert_eq!(
        joining_location(&relay, paused.request_id),
        Some(location(0, 1))
    );
    assert_eq!(last_forward(&paused.publisher), Some(false));
}

#[tokio::test(start_paused = true)]
async fn an_update_held_with_its_subscribe_holds_back_the_next_while_it_waits() {
    // Arrange: two updates wait for a SUBSCRIBE in Forward State 0
    let relay = RunningSessionWorkers::start();
    let viewer = relay.connect(2).await;
    let request_id = viewer.subscribe_paused_awaiting(&track_key(), Duration::from_secs(5));
    settle().await;
    let first = viewer.update(resuming(request_id));
    let second = viewer.update_forward(request_id, false);
    settle().await;

    // Act: the publisher appears paused, so the first update resumes it
    let publisher = paused_publisher(&relay).await;
    let early = (answered(&first), answered(&second));
    publisher.answer_updates(location(0, 1));
    settle().await;

    // Assert
    assert_eq!(early, (vec![], vec![]));
    assert_eq!(answered(&first), [Some(location(0, 1))]);
    assert_eq!(answered(&second).len(), 1);
}

#[tokio::test(start_paused = true)]
async fn a_joining_fetch_during_the_wait_is_held_behind_the_update() {
    // Arrange
    let relay = RunningSessionWorkers::start();
    let paused = paused_viewer(&relay).await;
    paused.viewer.update(resuming(paused.request_id));
    let sent_before = paused.viewer.sent();

    // Act
    paused.viewer.joining_fetch(paused.request_id);
    settle().await;

    // Assert
    assert_eq!(paused.viewer.sent(), sent_before);
}

#[tokio::test(start_paused = true)]
async fn an_unsubscribe_during_the_wait_ends_the_subscription_and_pauses_the_publisher() {
    // Arrange
    let relay = RunningSessionWorkers::start();
    let paused = paused_viewer(&relay).await;
    let first = paused.viewer.update(resuming(paused.request_id));
    let second = paused.viewer.update_forward(paused.request_id, false);
    settle().await;

    // Act
    paused.viewer.unsubscribe(paused.request_id);
    settle().await;
    paused.publisher.answer_updates(location(0, 1));
    settle().await;

    // Assert: the held update is answered as for no subscription
    assert!(
        relay
            .local_pub_sub_directory
            .get_downstream_subscription(2, paused.request_id)
            .is_none()
    );
    assert_eq!(last_forward(&paused.publisher), Some(false));
    assert_eq!(answered(&first), []);
    assert_eq!(answered(&second), [None]);
}

#[tokio::test(start_paused = true)]
async fn a_viewer_leaving_during_the_wait_of_its_update_pauses_the_publisher() {
    // Arrange
    let relay = RunningSessionWorkers::start();
    let paused = paused_viewer(&relay).await;
    let told = paused.viewer.update(resuming(paused.request_id));
    settle().await;

    // Act
    paused.viewer.disconnect();
    settle().await;
    paused.publisher.answer_updates(location(0, 1));
    settle().await;

    // Assert
    assert_eq!(answered(&told), []);
    assert_eq!(last_forward(&paused.publisher), Some(false));
}

/// An update whose filter ends the subscription with group `end_group`.
fn ranged(request_id: u64, forward: bool, end_group: u64) -> MockSubscribeUpdateHandler {
    MockSubscribeUpdateHandler::new(
        UpdateDraft::Draft18,
        request_id,
        forward,
        Some(FilterType::AbsoluteRange {
            location: location(0, 0),
            end_group,
        }),
    )
}

#[tokio::test(start_paused = true)]
async fn a_group_past_the_end_arriving_during_the_wait_leaves_the_ones_inside_to_be_sent() {
    for delivery in DELIVERIES {
        // Arrange: a paused subscription that ends with group 1
        let relay = RunningSessionWorkers::start();
        let mut paused = paused_viewer(&relay).await;
        paused.viewer.update(ranged(paused.request_id, false, 1));
        settle().await;
        paused.viewer.update_forward(paused.request_id, true);
        settle().await;

        // Act: group 1, then group 2 past the end, before the resume is applied
        drop(arrive(&paused.cache, delivery, location(1, 0)));
        let _past = arrive(&paused.cache, delivery, location(2, 0));
        settle().await;
        let done_early = paused.viewer.publish_done_statuses();
        paused.publisher.answer_updates(location(0, 1));
        settle().await;

        // Assert
        assert_eq!(done_early, [], "{delivery:?}");
        assert_eq!(
            received(&mut paused.objects),
            [location(1, 0)],
            "{delivery:?}"
        );
        let done = paused.viewer.publish_done_statuses();
        assert_eq!(done.len(), 1, "{delivery:?}");
        assert_eq!(done[0].0, PublishDoneCode::SubscriptionEnded);
    }
}

#[tokio::test(start_paused = true)]
async fn an_update_moving_the_end_out_gets_what_arrived_past_the_old_end_during_the_wait() {
    for delivery in DELIVERIES {
        // Arrange: a paused subscription that ends with group 1
        let relay = RunningSessionWorkers::start();
        let mut paused = paused_viewer(&relay).await;
        paused.viewer.update(ranged(paused.request_id, false, 1));
        settle().await;
        paused.viewer.update(ranged(paused.request_id, true, 9));
        settle().await;

        // Act
        let _past = arrive(&paused.cache, delivery, location(2, 0));
        settle().await;
        paused.publisher.answer_updates(location(0, 1));
        settle().await;
        let _later = arrive(&paused.cache, delivery, location(3, 0));
        settle().await;

        // Assert
        assert_eq!(
            received(&mut paused.objects),
            [location(2, 0), location(3, 0)],
            "{delivery:?}"
        );
        assert_eq!(paused.viewer.publish_done_statuses(), [], "{delivery:?}");
    }
}

#[tokio::test(start_paused = true)]
async fn a_subgroup_opened_during_the_wait_and_filled_after_it_is_sent() {
    for delivery in DELIVERIES {
        // Arrange
        let relay = RunningSessionWorkers::start();
        let mut paused = paused_viewer(&relay).await;
        paused.viewer.update_forward(paused.request_id, true);
        settle().await;
        let (key, object) = match delivery {
            Delivery::Stream => (stream_key(1), stream_object(1, 0)),
            Delivery::Datagram => (SubgroupKey::Datagram { group_id: 1 }, datagram_object(1, 0)),
        };
        let group = paused.cache.open_subgroup(key);
        settle().await;

        // Act: the first object comes after the resume is applied
        paused.publisher.answer_updates(location(0, 1));
        settle().await;
        let _ = group.insert(object);
        settle().await;

        // Assert
        assert_eq!(
            received(&mut paused.objects),
            [location(1, 0)],
            "{delivery:?}"
        );
    }
}

#[tokio::test(start_paused = true)]
async fn what_arrived_before_the_publisher_ended_the_track_during_the_wait_is_sent() {
    for (delivery, streams) in [(Delivery::Stream, 1), (Delivery::Datagram, 0)] {
        // Arrange
        let relay = RunningSessionWorkers::start();
        let mut paused = paused_viewer(&relay).await;
        let told = paused.viewer.update_forward(paused.request_id, true);
        settle().await;
        drop(arrive(&paused.cache, delivery, location(1, 0)));
        settle().await;

        // Act: the subscription ends before the resume is applied
        paused.publisher.publish_done(paused.publish);
        settle().await;

        // Assert: PUBLISH_DONE counts what the update let be sent
        assert_eq!(answered(&told), [Some(location(0, 0))], "{delivery:?}");
        assert_eq!(
            received(&mut paused.objects),
            [location(1, 0)],
            "{delivery:?}"
        );
        assert_eq!(
            paused.viewer.publish_done_statuses(),
            [(PublishDoneCode::TrackEnded, streams)],
            "{delivery:?}"
        );
    }
}

#[tokio::test(start_paused = true)]
async fn an_update_answered_too_late_for_an_ended_subscription_sends_nothing() {
    // Arrange
    let relay = RunningSessionWorkers::start();
    let mut paused = paused_viewer(&relay).await;
    paused.viewer.update(MockSubscribeUpdateHandler::new(
        UpdateDraft::Draft18TimedOut,
        paused.request_id,
        true,
        None,
    ));
    settle().await;
    drop(arrive(&paused.cache, Delivery::Stream, location(1, 0)));
    settle().await;

    // Act
    paused.publisher.publish_done(paused.publish);
    settle().await;

    // Assert
    assert_eq!(received(&mut paused.objects), []);
    assert_eq!(
        paused.viewer.publish_done_statuses(),
        [(PublishDoneCode::TrackEnded, 0)]
    );
}

#[tokio::test(start_paused = true)]
async fn the_fill_of_an_update_is_served_after_the_publisher_ended_the_track_during_the_wait() {
    // Arrange: an update asking to be filled with what the viewer had got
    let relay = RunningSessionWorkers::start();
    let mut paused = paused_viewer(&relay).await;
    let mut update = resuming(paused.request_id);
    update.fill = Some(moqt::fetch::Fill {
        request_id: 0,
        start_location: location(0, 0),
        end_location: location(0, 1),
        subscriber_priority: 128,
        group_order: moqt::object::GroupOrder::Ascending,
        fill_timeout: None,
        range_filters: Default::default(),
    });
    let told = paused.viewer.update(update);
    settle().await;
    drop(arrive(&paused.cache, Delivery::Stream, location(1, 0)));
    settle().await;

    // Act
    paused.publisher.publish_done(paused.publish);
    settle().await;

    // Assert
    assert_eq!(answered(&told), [Some(location(0, 0))]);
    assert_eq!(paused.viewer.fetched(), [location(0, 0)]);
    assert_eq!(received(&mut paused.objects), [location(1, 0)]);
    assert_eq!(
        paused.viewer.publish_done_statuses(),
        [(PublishDoneCode::TrackEnded, 1)]
    );
}

#[tokio::test(start_paused = true)]
async fn what_arrived_during_the_wait_is_sent_when_the_track_ends_right_behind_the_answer() {
    for delivery in DELIVERIES {
        // How far the answer gets before PUBLISH_DONE follows it, and the
        // order the egress wakes in, are not fixed: try several of each.
        for yields in 0..12 {
            for _ in 0..10 {
                // Arrange
                let relay = RunningSessionWorkers::start();
                let mut paused = paused_viewer(&relay).await;
                paused.viewer.update_forward(paused.request_id, true);
                settle().await;
                drop(arrive(&paused.cache, delivery, location(1, 0)));
                settle().await;

                // Act
                paused.publisher.answer_updates(location(0, 0));
                for _ in 0..yields {
                    tokio::task::yield_now().await;
                }
                paused.publisher.publish_done(paused.publish);
                settle().await;

                // Assert
                assert_eq!(
                    received(&mut paused.objects),
                    [location(1, 0)],
                    "{delivery:?}, {yields} yields"
                );
            }
        }
    }
}
