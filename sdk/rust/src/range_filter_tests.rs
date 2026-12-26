//! Range Filters (draft-23 §3.3.2) through a real relay.
#![allow(
    clippy::single_range_in_vec_init,
    reason = "a filter may hold one range"
)]

use bytes::Bytes;
use moqt::{CertificateVerification, RequestFailure, Version};

use crate::{
    ConnectOptions, FilterTarget, GroupStartOptions, Location, PublishTrackOptions, RangeFilter,
    RangeFilters, RequestError, Session, SubscribeOptions, Subscription, UpdateError,
    test_support::{LocalRelay, TEST_TIMEOUT},
};

const NAMESPACE: [&str; 2] = ["anon", "range-filters"];
const TRACK: &str = "video";

async fn within<F: Future>(future: F) -> F::Output {
    tokio::time::timeout(TEST_TIMEOUT, future)
        .await
        .expect("timed out")
}

fn only(target: FilterTarget, first: u64, last: u64) -> RangeFilters {
    RangeFilters::new(vec![
        RangeFilter::new(0, target, vec![first..=last]).unwrap(),
    ])
    .unwrap()
}

fn keyframes() -> RangeFilters {
    only(FilterTarget::ObjectId, 0, 0)
}

async fn connect_draft23(relay: &LocalRelay) -> Session {
    let options = ConnectOptions {
        certificate_verification: CertificateVerification::Disabled,
        versions: vec![Version::Draft23],
        ..ConnectOptions::default()
    };
    crate::connect(relay.url(), options).await.unwrap()
}

async fn next_payload(subscription: &Subscription) -> Bytes {
    within(subscription.next()).await.unwrap().unwrap().payload
}

#[tokio::test]
async fn a_filtered_subscription_reads_each_group_to_its_end_and_takes_an_update() {
    // Arrange
    let relay = LocalRelay::spawn("range-filters").await;
    let publisher = relay.connect().await;
    let writer = publisher
        .publish_track(&NAMESPACE, TRACK, PublishTrackOptions::default())
        .await
        .unwrap();
    publisher.announce(&NAMESPACE).await.unwrap();
    let viewer = connect_draft23(&relay).await;
    let options = SubscribeOptions {
        range_filters: keyframes(),
        ..SubscribeOptions::default()
    };
    let grouped = within(viewer.subscribe(&NAMESPACE, TRACK, options))
        .await
        .unwrap();
    let write = async |payload: &'static str, new_group| {
        writer
            .write(Bytes::from(payload), new_group, Default::default())
            .await
            .unwrap();
    };

    // Act: the relay leaves d0 out, so it resets group 0's stream when the group ends
    write("k0", true).await;
    write("d0", false).await;
    write("k1", true).await;
    let group = within(grouped.next_group()).await.unwrap().unwrap();
    let first = within(group.next()).await.unwrap().unwrap().payload;
    let end = within(group.next()).await;

    // Assert: the reset is the group's end, not an error
    assert_eq!(first, "k0");
    assert!(matches!(end, Ok(None)), "got {end:?}");
    let group = within(grouped.next_group()).await.unwrap().unwrap();
    assert_eq!(within(group.next()).await.unwrap().unwrap().payload, "k1");

    // Act: the new list has no Object ID filter, so that one is removed
    within(grouped.update_range_filters(only(FilterTarget::PublisherPriority, 0, 255)))
        .await
        .unwrap();
    write("k2", true).await;
    write("d2", false).await;
    write("k3", true).await;

    // Assert
    let group = within(grouped.next_group()).await.unwrap().unwrap();
    assert_eq!(within(group.next()).await.unwrap().unwrap().payload, "k2");
    assert_eq!(within(group.next()).await.unwrap().unwrap().payload, "d2");
}

#[tokio::test]
async fn a_current_group_and_a_fetch_carry_the_filters() {
    // Arrange
    let relay = LocalRelay::spawn("range-filters-joined").await;
    let publisher = relay.connect().await;
    let writer = publisher
        .publish_track(
            &NAMESPACE,
            TRACK,
            PublishTrackOptions {
                publish: true,
                ..PublishTrackOptions::default()
            },
        )
        .await
        .unwrap();
    publisher.announce(&NAMESPACE).await.unwrap();
    let viewer = connect_draft23(&relay).await;
    let unfiltered = within(viewer.subscribe(&NAMESPACE, TRACK, SubscribeOptions::default()))
        .await
        .unwrap();
    for (payload, new_group) in [("k0", true), ("d0", false), ("d1", false)] {
        writer
            .write(Bytes::from(payload), new_group, Default::default())
            .await
            .unwrap();
    }
    let first_group = loop {
        let object = within(unfiltered.next()).await.unwrap().unwrap();
        if object.payload == "d1" {
            break object.group_id;
        }
    };

    // Act
    let options = GroupStartOptions {
        range_filters: keyframes(),
        ..GroupStartOptions::default()
    };
    let joined_viewer = connect_draft23(&relay).await;
    let joined = within(joined_viewer.subscribe_current_group(&NAMESPACE, TRACK, options))
        .await
        .unwrap();
    writer
        .write(Bytes::from("k1"), true, Default::default())
        .await
        .unwrap();
    // Object 0 as the end asks for the whole group
    let whole = Location {
        group_id: first_group,
        object_id: 0,
    };
    let fetch = within(viewer.fetch_filtered(&NAMESPACE, TRACK, whole, whole, keyframes()))
        .await
        .unwrap();

    // Assert
    assert_eq!(next_payload(&joined).await, "k0");
    assert_eq!(next_payload(&joined).await, "k1");
    assert_eq!(within(fetch.next()).await.unwrap().unwrap().payload, "k0");
    assert!(within(fetch.next()).await.unwrap().is_none());
}

#[tokio::test]
async fn a_draft18_session_refuses_range_filters_with_a_typed_error() {
    // Arrange
    let relay = LocalRelay::spawn("range-filters-draft18").await;
    let publisher = relay.connect().await;
    let _writer = publisher
        .publish_track(&NAMESPACE, TRACK, PublishTrackOptions::default())
        .await
        .unwrap();
    publisher.announce(&NAMESPACE).await.unwrap();
    let viewer = relay.connect().await;
    let options = SubscribeOptions {
        range_filters: keyframes(),
        ..SubscribeOptions::default()
    };

    // Act
    let subscribed = within(viewer.subscribe(&NAMESPACE, TRACK, options)).await;
    let plain = within(viewer.subscribe(&NAMESPACE, TRACK, SubscribeOptions::default()))
        .await
        .unwrap();
    let updated = within(plain.update_range_filters(keyframes())).await;

    // Assert
    let unsupported = |error: &RequestError| {
        matches!(
            error.failure,
            RequestFailure::RangeFiltersUnsupported { peer_limit: 0, .. }
        ) && error.code() == moqt::RequestErrorCode::NotSupported
    };
    assert!(matches!(subscribed, Err(error) if unsupported(&error)));
    assert!(matches!(updated, Err(UpdateError::Request(error)) if unsupported(&error)));
}
