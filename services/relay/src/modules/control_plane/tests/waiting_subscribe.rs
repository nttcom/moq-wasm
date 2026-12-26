//! What a SUBSCRIBE that waits for a publisher or for its track gets: what the
//! relay received after it took the SUBSCRIBE is not before the subscription.

use std::{sync::Arc, time::Duration};

use super::resume_of_a_paused_track::{
    Delivery, arrive, paused_publisher, received, release_held_steps,
};
use crate::modules::test_support::{
    directory_fixtures::track_key,
    in_memory_route_registry::InMemoryRouteRegistry,
    relay_harness::fixtures::{cached_object::insert_closed_group, location},
    running_session_workers::RunningSessionWorkers,
    scripted_session::SubscribeAnswer,
    settle,
};

const NAMESPACE_OF_THE_TRACK: &str = "ns";

#[tokio::test(start_paused = true)]
async fn a_publisher_that_takes_over_during_the_hold_is_delivered() {
    for arrives_before_leaving in [true, false] {
        // Arrange: a second publisher of the namespace takes over
        let relay = RunningSessionWorkers::start();
        let first = paused_publisher(&relay).await;
        let second = relay.connect(3).await;
        second.publish_namespace(NAMESPACE_OF_THE_TRACK);
        settle().await;
        let cache = relay.cache_store.get_or_create(&track_key());
        drop(arrive(&cache, Delivery::Stream, location(0, 4)));
        let viewer = relay.connect(2).await;
        let mut objects = viewer.receive_objects();
        viewer.subscribe(&track_key());
        settle().await;
        let _before =
            arrives_before_leaving.then(|| arrive(&cache, Delivery::Stream, location(1, 0)));
        settle().await;
        first.disconnect();
        settle().await;
        for request_id in second.pending_subscribes() {
            second.answer_subscribe(request_id, SubscribeAnswer::Accept);
        }
        settle().await;

        // Act
        let _next = arrive(&cache, Delivery::Stream, location(2, 0));
        settle().await;

        // Assert
        let mut expected = vec![location(2, 0)];
        if arrives_before_leaving {
            expected.insert(0, location(1, 0));
        }
        assert_eq!(received(&mut objects), expected, "{arrives_before_leaving}");
    }
}

#[tokio::test(start_paused = true)]
async fn a_subscribe_retried_on_a_track_started_over_starts_with_it() {
    // Arrange: the publisher answers (5, 3) and leaves before the viewer is
    // registered; the next one starts over
    let relay = RunningSessionWorkers::start();
    let first = paused_publisher(&relay).await;
    let viewer = relay.connect(2).await;
    let mut objects = viewer.receive_objects();
    relay.local_pub_sub_directory.steps.hold();
    viewer.subscribe(&track_key());
    settle().await;
    first.answer_updates(location(5, 3));
    settle().await;
    let register: Vec<_> = relay
        .local_pub_sub_directory
        .steps
        .held()
        .into_iter()
        .map(|(task, _)| task)
        .collect();
    first.disconnect();
    for _ in 0..20 {
        settle().await;
        for (task, _) in relay.local_pub_sub_directory.steps.held() {
            if !register.contains(&task) {
                relay.local_pub_sub_directory.steps.release(task);
            }
        }
    }
    let second = relay.connect(3).await;
    second.publish(&track_key());
    settle().await;
    release_held_steps(&relay).await;

    // Act
    let cache = relay.cache_store.get_or_create(&track_key());
    let _first_object = arrive(&cache, Delivery::Stream, location(0, 0));
    let _next = arrive(&cache, Delivery::Stream, location(1, 0));
    release_held_steps(&relay).await;
    settle().await;

    // Assert
    assert_eq!(received(&mut objects), [location(0, 0), location(1, 0)]);
}

#[tokio::test(start_paused = true)]
async fn a_track_started_over_while_the_viewer_waits_to_be_served_starts_with_it() {
    for answered in [true, false] {
        // Arrange: the old publisher stated (5, 3) in its answer or in PUBLISH
        let registry = Arc::new(InMemoryRouteRegistry::default());
        let relay = RunningSessionWorkers::start_with_route_registry(registry.clone());
        let first = relay.connect(1).await;
        first.hold_update_answers();
        if answered {
            first.publish_on_demand(&track_key());
        } else {
            first.publish_on_demand_holding(&track_key(), location(5, 3));
        }
        settle().await;
        let viewer = relay.connect(2).await;
        let mut objects = viewer.receive_objects();
        viewer.subscribe(&track_key());
        settle().await;
        let held = registry.hold_next_route_call();
        viewer.publish_namespace("other");
        settle().await;
        if answered {
            first.answer_updates(location(5, 3));
        }
        settle().await;
        first.disconnect();
        settle().await;
        let second = relay.connect(3).await;
        second.publish(&track_key());
        settle().await;
        held.notify_one();
        settle().await;

        // Act
        let cache = relay.cache_store.get_or_create(&track_key());
        let _first_object = arrive(&cache, Delivery::Stream, location(0, 0));
        settle().await;
        let _next = arrive(&cache, Delivery::Stream, location(1, 0));
        settle().await;

        // Assert
        assert_eq!(
            received(&mut objects),
            [location(0, 0), location(1, 0)],
            "{answered}"
        );
    }
}

#[derive(Debug, Clone, Copy)]
enum Wait {
    Rendezvous,
    JoinedCreation,
    Takeover,
}

/// The viewer's session worker is busy with another request while the
/// publisher it waits for joins and sends its first object.
#[tokio::test(start_paused = true)]
async fn what_arrives_while_the_viewers_worker_is_busy_is_delivered() {
    for wait in [Wait::Rendezvous, Wait::JoinedCreation, Wait::Takeover] {
        // Arrange
        let registry = Arc::new(InMemoryRouteRegistry::default());
        let relay = RunningSessionWorkers::start_with_route_registry(registry.clone());
        let cache = relay.cache_store.get_or_create(&track_key());
        let publisher = relay.connect(3).await;
        let viewer = relay.connect(2).await;
        let mut objects = viewer.receive_objects();
        let creator = relay.connect(4).await;
        let _creator_objects = creator.receive_objects();
        match wait {
            Wait::Rendezvous => {
                viewer.subscribe_awaiting(&track_key(), Duration::from_secs(10));
            }
            Wait::JoinedCreation => {
                publisher.publish_namespace(NAMESPACE_OF_THE_TRACK);
                settle().await;
                creator.subscribe(&track_key());
                settle().await;
                viewer.subscribe(&track_key());
            }
            Wait::Takeover => {
                let paused = paused_publisher(&relay).await;
                publisher.publish_namespace(NAMESPACE_OF_THE_TRACK);
                settle().await;
                viewer.subscribe(&track_key());
                settle().await;
                paused.disconnect();
            }
        }
        settle().await;
        let held = registry.hold_next_route_call();
        viewer.publish_namespace("other");
        settle().await;
        if matches!(wait, Wait::Rendezvous) {
            publisher.publish(&track_key());
        } else {
            for request_id in publisher.pending_subscribes() {
                publisher.answer_subscribe(request_id, SubscribeAnswer::Accept);
            }
        }
        settle().await;

        // Act
        let _first = arrive(&cache, Delivery::Stream, location(0, 0));
        settle().await;
        held.notify_one();
        settle().await;
        let _next = arrive(&cache, Delivery::Stream, location(1, 0));
        settle().await;

        // Assert
        assert_eq!(
            received(&mut objects),
            [location(0, 0), location(1, 0)],
            "{wait:?}"
        );
    }
}

#[tokio::test(start_paused = true)]
async fn what_was_cached_before_the_publisher_was_replaced_is_before_the_subscription() {
    for by_publish in [false, true] {
        // Arrange: the only publisher is replaced while the viewer is held, by
        // one that states no Largest Object
        let registry = Arc::new(InMemoryRouteRegistry::default());
        let relay = RunningSessionWorkers::start_with_route_registry(registry.clone());
        let first = paused_publisher(&relay).await;
        let second = relay.connect(3).await;
        if !by_publish {
            second.publish_namespace(NAMESPACE_OF_THE_TRACK);
            settle().await;
        }
        let cache = relay.cache_store.get_or_create(&track_key());
        for group_id in 0..3 {
            insert_closed_group(&cache, group_id, &[0, 1]);
        }
        let viewer = relay.connect(2).await;
        let mut objects = viewer.receive_objects();
        viewer.subscribe(&track_key());
        settle().await;
        let held = registry.hold_next_route_call();
        viewer.publish_namespace("other");
        settle().await;
        first.disconnect();
        settle().await;
        if by_publish {
            second.publish(&track_key());
        } else {
            for request_id in second.pending_subscribes() {
                second.answer_subscribe(request_id, SubscribeAnswer::Accept);
            }
        }
        settle().await;
        held.notify_one();
        settle().await;
        for request_id in second.pending_subscribes() {
            second.answer_subscribe(request_id, SubscribeAnswer::Accept);
        }
        settle().await;

        // Act
        let _next = arrive(&cache, Delivery::Stream, location(3, 0));
        settle().await;

        // Assert
        assert_eq!(viewer.told(), [Some(location(2, 1))], "{by_publish}");
        assert_eq!(received(&mut objects), [location(3, 0)], "{by_publish}");
    }
}

#[tokio::test(start_paused = true)]
async fn a_cache_purged_during_a_rendezvous_leaves_nothing_before_the_subscription() {
    // Arrange: the publisher sent up to (5, 3) and left, and the relay purges
    // the track while the viewer waits for the next one
    let relay = RunningSessionWorkers::start();
    let first = relay.connect(1).await;
    first.publish(&track_key());
    settle().await;
    let cache = relay.cache_store.get_or_create(&track_key());
    insert_closed_group(&cache, 5, &[0, 1, 2, 3]);
    first.disconnect();
    settle().await;
    tokio::time::sleep(Duration::from_secs(5)).await;
    let viewer = relay.connect(2).await;
    let mut objects = viewer.receive_objects();
    viewer.subscribe_awaiting(&track_key(), Duration::from_secs(10));
    settle().await;
    tokio::time::sleep(Duration::from_secs(6)).await;
    relay.cache_store.evict(Duration::from_secs(60));
    let second = relay.connect(3).await;
    second.publish(&track_key());
    settle().await;

    // Act
    let _first_object = arrive(&cache, Delivery::Stream, location(0, 0));
    settle().await;
    let _next = arrive(&cache, Delivery::Stream, location(1, 0));
    settle().await;

    // Assert
    assert_eq!(viewer.told(), [None]);
    assert_eq!(received(&mut objects), [location(0, 0), location(1, 0)]);
}

#[tokio::test(start_paused = true)]
async fn what_another_viewers_resume_learned_is_before_the_subscription() {
    // Arrange: the publisher answers the resume another viewer caused while
    // this viewer's worker is busy
    let registry = Arc::new(InMemoryRouteRegistry::default());
    let relay = RunningSessionWorkers::start_with_route_registry(registry.clone());
    let viewer = relay.connect(2).await;
    let mut objects = viewer.receive_objects();
    viewer.subscribe_awaiting(&track_key(), Duration::from_secs(10));
    settle().await;
    let held = registry.hold_next_route_call();
    viewer.publish_namespace("other");
    settle().await;
    let publisher = paused_publisher(&relay).await;
    let other = relay.connect(4).await;
    let _other_objects = other.receive_objects();
    other.subscribe(&track_key());
    settle().await;
    publisher.answer_updates(location(0, 9));
    settle().await;
    held.notify_one();
    settle().await;

    // Act
    let cache = relay.cache_store.get_or_create(&track_key());
    let _next = arrive(&cache, Delivery::Stream, location(1, 0));
    settle().await;

    // Assert
    assert_eq!(viewer.told(), [Some(location(0, 9))]);
    assert_eq!(received(&mut objects), [location(1, 0)]);
}

#[tokio::test(start_paused = true)]
async fn a_subscribe_of_an_unknown_track_creates_no_cache() {
    // Arrange
    let relay = RunningSessionWorkers::start();
    let viewer = relay.connect(2).await;

    // Act
    viewer.subscribe(&track_key());
    settle().await;

    // Assert
    assert!(relay.cache_store.get(&track_key()).is_none());
}

#[tokio::test(start_paused = true)]
async fn what_arrived_and_left_the_cache_during_the_wait_is_before_the_subscription() {
    // Arrange: (1, 0) arrives during the hold and is evicted before its end
    let relay = RunningSessionWorkers::start();
    let publisher = paused_publisher(&relay).await;
    let cache = relay.cache_store.get_or_create(&track_key());
    insert_closed_group(&cache, 0, &[0]);
    let viewer = relay.connect(2).await;
    let mut objects = viewer.receive_objects();
    viewer.subscribe(&track_key());
    settle().await;
    insert_closed_group(&cache, 1, &[0]);
    tokio::time::sleep(Duration::from_millis(100)).await;
    insert_closed_group(&cache, 2, &[0]);
    tokio::time::sleep(Duration::from_millis(100)).await;
    relay.cache_store.evict(Duration::from_millis(150));

    // Act
    publisher.answer_updates(location(0, 0));
    settle().await;

    // Assert: a Joining FETCH can name (1, 0), which only it can give now
    assert_eq!(viewer.told(), [Some(location(1, 0))]);
    assert_eq!(received(&mut objects), [location(2, 0)]);
}

/// A SUBSCRIBE of a flowing track, stopped just before it is registered, is
/// retried once the only publisher was replaced.
#[tokio::test(start_paused = true)]
async fn what_was_cached_before_a_retried_subscribe_is_before_the_subscription() {
    // Arrange
    let relay = RunningSessionWorkers::start();
    let first = relay.connect(1).await;
    first.publish(&track_key());
    settle().await;
    let cache = relay.cache_store.get_or_create(&track_key());
    for group_id in 0..3 {
        insert_closed_group(&cache, group_id, &[0, 1]);
    }
    let viewer = relay.connect(2).await;
    let mut objects = viewer.receive_objects();
    relay.local_pub_sub_directory.steps.hold();
    viewer.subscribe(&track_key());
    settle().await;
    let register: Vec<_> = relay
        .local_pub_sub_directory
        .steps
        .held()
        .into_iter()
        .map(|(task, _)| task)
        .collect();
    first.disconnect();
    for _ in 0..20 {
        settle().await;
        for (task, _) in relay.local_pub_sub_directory.steps.held() {
            if !register.contains(&task) {
                relay.local_pub_sub_directory.steps.release(task);
            }
        }
    }
    let second = relay.connect(3).await;
    second.publish(&track_key());
    settle().await;
    release_held_steps(&relay).await;

    // Act
    let _next = arrive(&cache, Delivery::Stream, location(3, 0));
    release_held_steps(&relay).await;
    settle().await;

    // Assert
    assert_eq!(viewer.told(), [Some(location(2, 1))]);
    assert_eq!(received(&mut objects), [location(3, 0)]);
}

/// The next publisher sends an object again that the cache still holds from
/// the one that left.
#[tokio::test(start_paused = true)]
async fn an_object_sent_again_after_the_publisher_left_is_delivered_once() {
    for delivery in [Delivery::Stream, Delivery::Datagram] {
        // Arrange: (2, 2) is cached from a publisher that left, and the viewer
        // is held for the next one
        let relay = RunningSessionWorkers::start();
        let first = relay.connect(3).await;
        first.publish(&track_key());
        settle().await;
        let cache = relay.cache_store.get_or_create(&track_key());
        drop(arrive(&cache, delivery, location(2, 2)));
        first.disconnect();
        settle().await;
        let second = paused_publisher(&relay).await;
        let viewer = relay.connect(2).await;
        let mut objects = viewer.receive_objects();
        viewer.subscribe(&track_key());
        settle().await;

        // Act
        let _again = arrive(&cache, delivery, location(2, 2));
        settle().await;
        second.answer_updates_with(None);
        settle().await;

        // Assert
        assert_eq!(viewer.told(), [None], "{delivery:?}");
        assert_eq!(received(&mut objects), [location(2, 2)], "{delivery:?}");
    }
}
