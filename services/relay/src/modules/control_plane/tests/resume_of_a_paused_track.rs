//! How long a SUBSCRIBE of a track whose on-demand publisher is paused waits
//! for the publisher's REQUEST_OK (draft-18 §10.2.11).

use std::time::Duration;

use crate::modules::test_support::{
    directory_fixtures::track_key,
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
