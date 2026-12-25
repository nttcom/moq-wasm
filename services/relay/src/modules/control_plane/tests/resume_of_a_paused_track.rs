//! How long a SUBSCRIBE of a track whose on-demand publisher is paused waits
//! for the publisher's REQUEST_OK (draft-18 §10.2.11).

use std::{sync::Arc, time::Duration};

use moqt::object::{Location, SubgroupPart};
use tokio::sync::mpsc::UnboundedReceiver;

use crate::modules::{
    data_plane::cache::{
        subgroup_key::SubgroupKey,
        track_cache::{OpenSubgroupGuard, TrackCache},
    },
    test_support::{
        directory_fixtures::track_key,
        in_memory_route_registry::InMemoryRouteRegistry,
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
