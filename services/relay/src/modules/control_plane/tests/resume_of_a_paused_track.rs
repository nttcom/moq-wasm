//! How long a SUBSCRIBE of a track whose on-demand publisher is paused waits
//! for the publisher's REQUEST_OK (draft-18 §10.2.11).

use std::{sync::Arc, time::Duration};

use crate::modules::test_support::{
    directory_fixtures::track_key,
    in_memory_route_registry::InMemoryRouteRegistry,
    relay_harness::fixtures::location,
    running_session_workers::RunningSessionWorkers,
    scripted_session::{ScriptedPeer, Sent},
    settle,
};

const RESUME_ANSWER_WAIT: Duration = Duration::from_secs(1);
const MOMENT: Duration = Duration::from_millis(1);

async fn paused_publisher(relay: &RunningSessionWorkers) -> ScriptedPeer {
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
