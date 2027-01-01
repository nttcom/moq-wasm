use std::{collections::BTreeSet, time::Duration};

use moqt::{object::ObjectStatus, publish::PublishDoneCode, subscribe::FilterType};
use proptest::prelude::*;
use tokio::time::Instant;

use crate::modules::{
    data_plane::cache::subgroup_key::SubgroupKey,
    domain::delivery_control::DeliveryControl,
    test_support::{
        relay_harness::{
            EgressRunnerHandle, RelayHarness, Sent, UpstreamTrack,
            fixtures::{cached_object::datagram_object, location},
        },
        within,
    },
};

const QUIET_WINDOW: Duration = Duration::from_millis(200);

async fn send_datagram(
    harness: &RelayHarness,
    upstream: &UpstreamTrack,
    group_id: u64,
    object_id: u64,
) {
    send_object(
        harness,
        upstream,
        datagram_object(group_id, object_id).object,
    )
    .await;
}

async fn send_object(
    harness: &RelayHarness,
    upstream: &UpstreamTrack,
    object: moqt::object::Object,
) {
    let expected = object.location;
    upstream.datagram(object);
    within(async {
        loop {
            if harness
                .cache()
                .cached_payloads()
                .iter()
                .any(|(at, _)| *at == expected)
            {
                return;
            }
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await;
}

async fn expect_datagrams_exactly(egress: &mut EgressRunnerHandle, expected: &[(u64, u64)]) {
    let mut missing = expected.to_vec();
    while !missing.is_empty() {
        match egress.expect_sent().await {
            Sent::Datagram(object) => {
                let sent = (object.location.group_id, object.location.object_id);
                let Some(index) = missing.iter().position(|expected| *expected == sent) else {
                    panic!("unexpected or duplicate datagram {sent:?}");
                };
                missing.swap_remove(index);
            }
            other => panic!("expected a datagram, got {other:?}"),
        }
    }
    egress.assert_nothing_sent_within(QUIET_WINDOW).await;
}

/// The sends of different groups run apart, so their order is not kept.
async fn expect_datagrams(egress: &mut EgressRunnerHandle, expected: &[(u64, u64)]) {
    let mut missing = expected.to_vec();
    while !missing.is_empty() {
        match egress.expect_sent().await {
            Sent::Datagram(object) => {
                let sent = (object.location.group_id, object.location.object_id);
                missing.retain(|expected| *expected != sent);
            }
            other => panic!("expected a datagram, got {other:?}"),
        }
    }
}

#[tokio::test]
async fn datagrams_reordered_within_a_group_are_all_delivered() {
    // Arrange
    let harness = RelayHarness::new();
    let mut egress = harness.start_egress(None).await;
    let upstream = harness.start_track_ingest();

    // Act
    for (group_id, object_id) in [(1, 0), (1, 2), (1, 1)] {
        send_datagram(&harness, &upstream, group_id, object_id).await;
    }

    // Assert
    expect_datagrams(&mut egress, &[(1, 0), (1, 1), (1, 2)]).await;
}

#[tokio::test]
async fn a_duplicate_datagram_is_sent_once() {
    // Arrange
    let harness = RelayHarness::new();
    let mut egress = harness.start_egress(None).await;
    let upstream = harness.start_track_ingest();

    // Act: the final distinct datagram flushes the duplicate through ingress
    for (group_id, object_id) in [(1, 0), (1, 2), (1, 1), (1, 1), (1, 3)] {
        send_datagram(&harness, &upstream, group_id, object_id).await;
    }

    // Assert
    expect_datagrams_exactly(&mut egress, &[(1, 0), (1, 1), (1, 2), (1, 3)]).await;
}

#[tokio::test]
async fn a_late_datagram_after_a_newer_group_is_delivered() {
    // Arrange
    let harness = RelayHarness::new();
    let mut egress = harness.start_egress(None).await;
    let upstream = harness.start_track_ingest();

    // Act
    for (group_id, object_id) in [(0, 0), (1, 0), (0, 1), (1, 1), (1, 2), (2, 0)] {
        send_datagram(&harness, &upstream, group_id, object_id).await;
    }

    // Assert
    expect_datagrams_exactly(
        &mut egress,
        &[(0, 0), (0, 1), (1, 0), (1, 1), (1, 2), (2, 0)],
    )
    .await;
}

#[tokio::test]
async fn a_late_datagram_below_the_start_location_is_not_sent() {
    // Arrange
    let harness = RelayHarness::new();
    let filter = FilterType::AbsoluteStart {
        location: location(1, 2),
    };
    let mut egress = harness.start_egress_with_filter(filter, None).await;
    let upstream = harness.start_track_ingest();

    // Act
    for (group_id, object_id) in [(1, 3), (1, 1), (1, 2), (0, 1)] {
        send_datagram(&harness, &upstream, group_id, object_id).await;
    }

    // Assert
    expect_datagrams_exactly(&mut egress, &[(1, 2), (1, 3)]).await;
}

#[tokio::test]
async fn a_paused_datagram_subscription_delivers_on_resume() {
    // Arrange
    let harness = RelayHarness::new();
    let mut egress = harness.start_egress(None).await;
    let upstream = harness.start_track_ingest();
    send_datagram(&harness, &upstream, 1, 0).await;
    match egress.expect_sent().await {
        Sent::Datagram(object) => assert_eq!(object.location, location(1, 0)),
        other => panic!("expected a datagram, got {other:?}"),
    }
    egress.pause();

    // Act
    send_datagram(&harness, &upstream, 1, 1).await;
    egress.assert_nothing_sent_within(QUIET_WINDOW).await;
    egress.resume(None);

    // Assert
    expect_datagrams_exactly(&mut egress, &[(1, 1)]).await;
}

#[tokio::test]
async fn a_resumed_datagram_subscription_skips_objects_up_to_the_largest_object() {
    // Arrange
    let harness = RelayHarness::new();
    let mut egress = harness.start_egress(None).await;
    let upstream = harness.start_track_ingest();
    send_datagram(&harness, &upstream, 1, 0).await;
    match egress.expect_sent().await {
        Sent::Datagram(object) => assert_eq!(object.location, location(1, 0)),
        other => panic!("expected a datagram, got {other:?}"),
    }
    egress.pause();
    send_datagram(&harness, &upstream, 1, 1).await;
    send_datagram(&harness, &upstream, 1, 2).await;

    // Act
    egress.resume(Some(location(1, 1)));

    // Assert: 1/1 is at or before the Largest Object at the update
    expect_datagrams_exactly(&mut egress, &[(1, 2)]).await;
}

#[tokio::test]
async fn an_update_ending_the_range_ends_an_open_datagram_group() {
    // Arrange
    let harness = RelayHarness::new();
    let mut egress = harness.start_egress(None).await;
    let upstream = harness.start_track_ingest();
    send_datagram(&harness, &upstream, 3, 0).await;
    match egress.expect_sent().await {
        Sent::Datagram(object) => assert_eq!(object.location, location(3, 0)),
        other => panic!("expected a datagram, got {other:?}"),
    }

    // Act
    egress.apply_subscribe_update(DeliveryControl::from_subscribe_update(
        true,
        location(0, 0),
        3,
    ));

    // Assert
    let publish_done = egress.expect_publish_done().await;
    assert_eq!(publish_done.status_code, PublishDoneCode::SubscriptionEnded);
}

#[tokio::test]
async fn a_paused_datagram_group_ends_when_its_end_group_moves_back() {
    // Arrange
    let harness = RelayHarness::new();
    let mut egress = harness.start_egress(None).await;
    let upstream = harness.start_track_ingest();
    send_datagram(&harness, &upstream, 3, 0).await;
    match egress.expect_sent().await {
        Sent::Datagram(object) => assert_eq!(object.location, location(3, 0)),
        other => panic!("expected a datagram, got {other:?}"),
    }
    egress.pause();

    // Act
    egress.apply_subscribe_update(DeliveryControl::from_subscribe_update(
        false,
        location(0, 0),
        3,
    ));

    // Assert
    let publish_done = egress.expect_publish_done().await;
    assert_eq!(publish_done.status_code, PublishDoneCode::SubscriptionEnded);
}

#[tokio::test]
async fn a_datagram_past_the_end_group_is_not_sent() {
    // Arrange
    let harness = RelayHarness::new();
    let filter = FilterType::AbsoluteRange {
        location: location(0, 0),
        end_group: 1,
    };
    let mut egress = harness.start_egress_with_filter(filter, None).await;
    let upstream = harness.start_track_ingest();

    // Act
    for (group_id, object_id) in [(0, 2), (1, 1), (0, 1), (2, 0)] {
        send_datagram(&harness, &upstream, group_id, object_id).await;
    }

    // Assert: the groups before End Group arrive; group 2 ends the subscription
    let mut missing = vec![(0, 1), (0, 2), (1, 1)];
    while !missing.is_empty() {
        match egress.expect_sent().await {
            Sent::Datagram(object) => {
                let sent = (object.location.group_id, object.location.object_id);
                let Some(index) = missing.iter().position(|expected| *expected == sent) else {
                    panic!("unexpected or duplicate datagram {sent:?}");
                };
                missing.swap_remove(index);
            }
            other => panic!("expected a datagram, got {other:?}"),
        }
    }
    let publish_done = egress.expect_publish_done().await;
    assert_eq!(
        publish_done.status_code,
        moqt::publish::PublishDoneCode::SubscriptionEnded
    );
    assert!(
        egress
            .sent_so_far()
            .iter()
            .all(|sent| !matches!(sent, Sent::Datagram(_)))
    );
}

#[tokio::test]
async fn a_late_joiner_does_not_replay_old_datagrams() {
    // Arrange: groups 0 and 1 are cached before the subscriber joins
    let harness = RelayHarness::new();
    let upstream = harness.start_track_ingest();
    for (group_id, object_id) in [(0, 0), (1, 1), (1, 0)] {
        send_datagram(&harness, &upstream, group_id, object_id).await;
    }
    let mut egress = harness.start_egress(Some(location(1, 1))).await;

    // Act
    for (group_id, object_id) in [(1, 0), (0, 1), (1, 2), (2, 0)] {
        send_datagram(&harness, &upstream, group_id, object_id).await;
    }

    // Assert: only objects after the subscribe-time Largest Object arrive
    expect_datagrams_exactly(&mut egress, &[(1, 2), (2, 0)]).await;
}

#[tokio::test]
async fn a_start_at_or_before_the_largest_object_does_not_replay_old_datagrams() {
    // Arrange: the group is still open when the subscriber joins with a start inside it
    let harness = RelayHarness::new();
    let upstream = harness.start_track_ingest();
    for object_id in [0, 2, 1] {
        send_datagram(&harness, &upstream, 1, object_id).await;
    }
    let mut egress = harness
        .start_egress_with_filter(
            FilterType::AbsoluteStart {
                location: location(1, 0),
            },
            Some(location(1, 2)),
        )
        .await;

    // Act
    send_datagram(&harness, &upstream, 1, 3).await;

    // Assert
    expect_datagrams_exactly(&mut egress, &[(1, 3)]).await;
}

#[tokio::test]
async fn a_start_moved_back_delivers_datagrams_after_the_largest_object_of_an_open_group() {
    // Arrange
    let harness = RelayHarness::new();
    let mut egress = harness
        .start_egress_with_filter(
            FilterType::AbsoluteStart {
                location: location(1, 10),
            },
            None,
        )
        .await;
    let upstream = harness.start_track_ingest();
    send_datagram(&harness, &upstream, 1, 0).await;
    send_datagram(&harness, &upstream, 1, 10).await;
    expect_datagrams_exactly(&mut egress, &[(1, 10)]).await;

    // Act
    let mut moved_back = DeliveryControl::from_subscribe_update(true, location(1, 0), 0);
    moved_back.largest_at_restart = Some(location(1, 3));
    egress.apply_subscribe_update(moved_back);
    for object_id in [2, 5, 4] {
        send_datagram(&harness, &upstream, 1, object_id).await;
    }

    // Assert
    expect_datagrams_exactly(&mut egress, &[(1, 4), (1, 5)]).await;
}

#[tokio::test]
async fn status_datagrams_are_delivered_once_in_arrival_order() {
    // Arrange
    let harness = RelayHarness::new();
    let mut egress = harness.start_egress(None).await;
    let upstream = harness.start_track_ingest();
    let mut end_of_group = datagram_object(1, 1).object;
    end_of_group.status = ObjectStatus::EndOfGroup;
    end_of_group.payload = Default::default();
    let mut end_of_track = datagram_object(1, 2).object;
    end_of_track.status = ObjectStatus::EndOfTrack;
    end_of_track.payload = Default::default();

    // Act: status datagrams arrive around normal datagrams out of order
    send_datagram(&harness, &upstream, 1, 0).await;
    send_object(&harness, &upstream, end_of_track.clone()).await;
    send_object(&harness, &upstream, end_of_group.clone()).await;

    // Assert
    let mut seen = Vec::new();
    while seen.len() < 3 {
        match egress.expect_sent().await {
            Sent::Datagram(object) => seen.push((object.location, object.status)),
            other => panic!("expected a datagram, got {other:?}"),
        }
    }
    assert_eq!(
        seen,
        vec![
            (location(1, 0), ObjectStatus::Normal),
            (location(1, 2), ObjectStatus::EndOfTrack),
            (location(1, 1), ObjectStatus::EndOfGroup),
        ]
    );
    egress.assert_nothing_sent_within(QUIET_WINDOW).await;
}

#[tokio::test]
async fn reordered_datagrams_keep_their_priorities() {
    // Arrange
    let harness = RelayHarness::new();
    let mut egress = harness.start_egress(None).await;
    let upstream = harness.start_track_ingest();
    let mut high = datagram_object(1, 0).object;
    high.publisher_priority = 7;
    let mut low = datagram_object(1, 1).object;
    low.publisher_priority = 200;

    // Act
    send_object(&harness, &upstream, high).await;
    send_object(&harness, &upstream, low).await;
    for _ in 0..2 {
        match egress.expect_sent().await {
            Sent::Datagram(object) => {
                let expected = if object.location.object_id == 0 {
                    7
                } else {
                    200
                };
                assert_eq!(object.location.group_id, 1);
                assert_eq!(object.publisher_priority, expected);
            }
            other => panic!("expected a datagram, got {other:?}"),
        }
    }
    egress.assert_nothing_sent_within(QUIET_WINDOW).await;
}

#[tokio::test]
async fn reordered_datagrams_from_two_publishers_are_delivered_once() {
    // Arrange
    let harness = RelayHarness::new();
    let mut egress = harness.start_egress(None).await;
    let first = harness.start_track_ingest();
    let second = harness.start_track_ingest();

    // Act
    send_datagram(&harness, &first, 1, 0).await;
    send_datagram(&harness, &first, 1, 2).await;
    send_datagram(&harness, &second, 1, 0).await;
    send_datagram(&harness, &second, 1, 2).await;
    send_datagram(&harness, &second, 1, 1).await;

    // Assert
    expect_datagrams_exactly(&mut egress, &[(1, 0), (1, 1), (1, 2)]).await;
}

#[tokio::test(start_paused = true)]
async fn a_copy_of_an_evicted_datagram_is_not_sent_again() {
    // Arrange: two datagrams of an open group were sent and the first evicted
    let harness = RelayHarness::new();
    let mut egress = harness.start_egress(None).await;
    let first = harness.start_track_ingest();
    send_datagram(&harness, &first, 1, 0).await;
    send_datagram(&harness, &first, 1, 1).await;
    expect_datagrams(&mut egress, &[(1, 0), (1, 1)]).await;
    harness.cache().evict_one_for_memory_cap();

    // Act: a second publisher's copy comes late
    let second = harness.start_track_ingest();
    send_datagram(&harness, &second, 1, 0).await;
    send_datagram(&harness, &second, 1, 2).await;

    // Assert
    expect_datagrams_exactly(&mut egress, &[(1, 2)]).await;
}

#[tokio::test(start_paused = true)]
async fn a_datagram_evicted_before_it_was_sent_is_sent_when_it_comes_again() {
    // Arrange: datagram 0 expired before it was sent, and datagram 1 went out
    let harness = RelayHarness::new();
    let mut egress = harness.start_egress(None).await;
    let cache = harness.cache();
    let key = SubgroupKey::Datagram { group_id: 1 };
    let first = cache.open_subgroup(key);
    let second = cache.open_subgroup(key);
    let mut expired = datagram_object(1, 0);
    expired.expires_at = Some(Instant::now());
    first.insert(expired).unwrap();
    first.insert(datagram_object(1, 1)).unwrap();
    expect_datagrams_exactly(&mut egress, &[(1, 1)]).await;
    cache.evict(Duration::from_secs(60));

    // Act: another publisher brings it again
    second.insert(datagram_object(1, 0)).unwrap();
    second.insert(datagram_object(1, 2)).unwrap();

    // Assert
    expect_datagrams_exactly(&mut egress, &[(1, 0), (1, 2)]).await;
}

#[tokio::test(start_paused = true)]
async fn a_datagram_refilled_before_the_reader_woke_is_sent_once() {
    // Arrange: datagram 0 is evicted before the subscriber's task read it
    let harness = RelayHarness::new();
    let mut egress = harness.start_egress(None).await;
    let cache = harness.cache();
    let key = SubgroupKey::Datagram { group_id: 1 };
    let first = cache.open_subgroup(key);
    let second = cache.open_subgroup(key);
    first.insert(datagram_object(1, 0)).unwrap();
    first.insert(datagram_object(1, 1)).unwrap();
    cache.evict_one_for_memory_cap().unwrap();
    assert!(cache.begun_object(location(1, 0)).is_none());

    // Act
    second.insert(datagram_object(1, 0)).unwrap();
    second.insert(datagram_object(1, 2)).unwrap();

    // Assert
    expect_datagrams_exactly(&mut egress, &[(1, 0), (1, 1), (1, 2)]).await;
}

#[tokio::test(start_paused = true)]
async fn a_datagram_of_a_track_that_started_over_is_sent_again() {
    // Arrange: datagrams 0 and 1 were sent, and 0 was evicted
    let harness = RelayHarness::new();
    let mut egress = harness.start_egress(None).await;
    let cache = harness.cache();
    let key = SubgroupKey::Datagram { group_id: 1 };
    let open = cache.open_subgroup(key);
    open.insert(datagram_object(1, 0)).unwrap();
    open.insert(datagram_object(1, 1)).unwrap();
    expect_datagrams_exactly(&mut egress, &[(1, 0), (1, 1)]).await;
    cache.evict_one_for_memory_cap().unwrap();

    // Act: the last publisher leaves, and the next one sends the same Location
    drop(open);
    cache.publisher_left();
    let again = cache.open_subgroup(key);
    again.insert(datagram_object(1, 0)).unwrap();

    // Assert
    expect_datagrams_exactly(&mut egress, &[(1, 0)]).await;
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(48))]

    #[test]
    fn egress_sends_each_admitted_datagram_once_in_any_arrival_order(
        arrivals in prop::collection::vec((0u8..3, 0u8..5), 1..=10),
        (start_group, start_object) in (0u8..3, 0u8..5),
    ) {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("test runtime");
        runtime.block_on(async move {
            // Arrange
            let harness = RelayHarness::new();
            let start = location(start_group as u64, start_object as u64);
            let mut egress = harness
                .start_egress_with_filter(
                    FilterType::AbsoluteStart { location: start },
                    None,
                )
                .await;
            let upstream = harness.start_track_ingest();
            let mut arrivals: Vec<(u64, u64)> = arrivals
                .into_iter()
                .map(|(group_id, object_id)| (group_id as u64, object_id as u64))
                .collect();
            // Barrier 2/9 is admitted by every generated filter and is sent last
            // into the single ingest queue, after every duplicate.
            arrivals.push((2, 9));
            for &(group_id, object_id) in &arrivals {
                send_datagram(&harness, &upstream, group_id, object_id).await;
            }
            let model: BTreeSet<(u64, u64)> = arrivals
                .into_iter()
                .filter(|&(group_id, object_id)| location(group_id, object_id) >= start)
                .collect();
            let mut missing: Vec<(u64, u64)> = model.into_iter().collect();

            // Act
            while !missing.is_empty() {
                match tokio::time::timeout(Duration::from_secs(2), egress.expect_sent()).await {
                    Ok(Sent::Datagram(object)) => {
                        let sent = (object.location.group_id, object.location.object_id);
                        let Some(index) = missing.iter().position(|expected| *expected == sent)
                        else {
                            prop_assert!(false, "unexpected or duplicate datagram {sent:?}");
                            break;
                        };
                        missing.swap_remove(index);
                    }
                    Ok(other) => {
                        prop_assert!(false, "expected a datagram, got {other:?}");
                        break;
                    }
                    Err(_) => {
                        prop_assert!(false, "timed out waiting for {missing:?}");
                        break;
                    }
                }
            }

            // Assert: nothing beyond the admitted set was sent
            tokio::time::sleep(Duration::from_millis(20)).await;
            let extras: Vec<_> = egress
                .sent_so_far()
                .into_iter()
                .filter(|sent| matches!(sent, Sent::Datagram(_)))
                .collect();
            prop_assert!(
                extras.is_empty(),
                "unexpected or duplicate datagrams after the model set: {extras:?}"
            );
            Ok(())
        })?;
    }
}

#[tokio::test]
async fn a_late_datagram_of_an_older_group_does_not_stop_the_newest_group() {
    // Arrange
    let harness = RelayHarness::new();
    let mut egress = harness.start_egress(None).await;
    let upstream = harness.start_track_ingest();

    // Act
    for (group_id, object_id) in [(0, 0), (1, 0), (0, 1), (1, 1), (1, 2), (2, 0)] {
        send_datagram(&harness, &upstream, group_id, object_id).await;
    }

    // Assert
    expect_datagrams(&mut egress, &[(1, 0), (1, 1), (1, 2), (2, 0)]).await;
}

#[tokio::test]
async fn a_group_that_begins_after_a_newer_one_is_delivered_with_the_newer_one() {
    // Arrange
    let harness = RelayHarness::new();
    let mut egress = harness.start_egress(None).await;
    let upstream = harness.start_track_ingest();

    // Act
    for (group_id, object_id) in [(0, 0), (2, 0), (1, 0), (1, 1), (2, 1)] {
        send_datagram(&harness, &upstream, group_id, object_id).await;
    }

    // Assert
    expect_datagrams(&mut egress, &[(0, 0), (1, 0), (1, 1), (2, 0), (2, 1)]).await;
}

#[tokio::test(start_paused = true)]
async fn a_priority_only_update_does_not_skip_a_datagram_past_the_resume() {
    // Arrange: 0/0 was sent, delivery paused, then resumed past 0/0
    let harness = RelayHarness::new();
    let mut egress = harness.start_egress(None).await;
    let group = harness
        .cache()
        .open_subgroup(SubgroupKey::Datagram { group_id: 0 });
    group.insert(datagram_object(0, 0)).unwrap();
    expect_datagrams_exactly(&mut egress, &[(0, 0)]).await;
    egress.pause();
    egress.resume(Some(location(0, 0)));

    // Act: 0/1 arrives before the update that names it as Largest
    group.insert(datagram_object(0, 1)).unwrap();
    egress.apply_subscribe_update(DeliveryControl::new(
        42,
        true,
        &FilterType::AbsoluteStart {
            location: location(0, 0),
        },
        Some(location(0, 1)),
    ));

    // Assert
    expect_datagrams_exactly(&mut egress, &[(0, 1)]).await;
}

#[tokio::test(start_paused = true)]
async fn a_subscription_starting_in_a_reopened_group_gets_the_datagrams_of_each_opening() {
    // Arrange: 0/1 arrived after group 0 closed
    let harness = RelayHarness::new();
    for object_id in [0, 1] {
        let group = harness
            .cache()
            .open_subgroup(SubgroupKey::Datagram { group_id: 0 });
        group.insert(datagram_object(0, object_id)).unwrap();
        group.finish();
    }

    // Act: the subscription's Largest Object was read before either arrived
    let mut egress = harness.start_egress(None).await;

    // Assert
    expect_datagrams_exactly(&mut egress, &[(0, 0), (0, 1)]).await;
}

#[tokio::test(start_paused = true)]
async fn a_resume_applied_late_delivers_the_datagrams_of_forward_0_once() {
    // Arrange
    let harness = RelayHarness::new();
    let mut egress = harness.start_egress(None).await;
    let upstream = harness.start_track_ingest();
    send_datagram(&harness, &upstream, 1, 0).await;
    expect_datagrams_exactly(&mut egress, &[(1, 0)]).await;
    egress.pause();

    // Act: the update is taken, datagrams arrive, then it is applied with an
    // older Largest
    egress.set_resuming(true);
    for (group_id, object_id) in [(1, 1), (2, 0), (2, 1), (3, 0)] {
        send_datagram(&harness, &upstream, group_id, object_id).await;
    }
    egress.assert_nothing_sent_within(QUIET_WINDOW).await;
    egress.resume(Some(location(1, 0)));

    // Assert
    expect_datagrams_exactly(&mut egress, &[(1, 1), (2, 0), (2, 1), (3, 0)]).await;
}
