//! The Largest Object of a track whose cached objects expired, and of a track
//! whose publishers left (draft-18 §10.2.11).

use crate::modules::domain::session_id::SessionId;
use std::{sync::Arc, time::Duration};

use moqt::object::ContentExists;

use crate::modules::{
    auth::verified_token::VerifiedToken,
    control_plane::{relay_context::RelayContext, sequences::fetch::Fetch},
    data_plane::cache::{cached_object::CacheStamp, store::TrackCacheStore},
    directory::{
        InMemoryLocalPubSubDirectory,
        track::{ProducerState, SubscriptionInitiator},
    },
    session::running_fetches::RunningFetches,
    test_support::{
        directory_fixtures::{
            PUBLISHER_SESSION, active_upstream, producer_with, standalone_fetch_params, track_key,
        },
        mock_session::{
            FetchAnswer, MockFetchHandler, MockUpstreamSession, RecordedControlMessages,
            recorded_session_answering_fetch, session_repository_with_sessions, wait_until,
        },
        relay_harness::fixtures::{
            cached_object::stream_object, location, subscription::upstream_subscription_with,
        },
    },
};

/// A live track reported as (0, 3) delivered (0, 4)..=(0, 9), which all
/// expired.
fn expired_live_track() -> (Arc<InMemoryLocalPubSubDirectory>, Arc<TrackCacheStore>) {
    let table = Arc::new(InMemoryLocalPubSubDirectory::new());
    table.register_upstream_subscription(
        track_key(),
        PUBLISHER_SESSION,
        producer_with(ProducerState {
            subscription: upstream_subscription_with(0, |subscription| {
                subscription.content_exists = ContentExists::True {
                    location: location(0, 3),
                };
            }),
            ..active_upstream(SubscriptionInitiator::Subscriber)
        }),
    );
    let cache_store = Arc::new(TrackCacheStore::new());
    let cache = cache_store.get_or_create(&track_key());
    cache.begin_live_ingest();
    let stamp = CacheStamp {
        max_cache_duration: Some(Duration::ZERO),
        ..CacheStamp::default()
    };
    for object_id in 4..=9 {
        cache
            .insert(stamp.apply(stream_object(0, object_id)))
            .unwrap();
    }
    cache.evict(Duration::from_secs(60));
    assert!(cache.is_empty());
    (table, cache_store)
}

#[tokio::test]
async fn the_largest_object_of_a_live_track_does_not_go_back_when_its_cache_expires() {
    // Arrange
    let (_table, cache_store) = expired_live_track();

    // Act
    let largest = cache_store.get(&track_key()).unwrap().largest_known();

    // Assert: what SUBSCRIBE_OK and TRACK_STATUS report
    assert_eq!(largest, Some(location(0, 9)));
}

#[test]
fn a_track_without_a_publisher_may_start_over_at_lower_locations() {
    // Arrange
    let cache_store = TrackCacheStore::new();
    let cache = cache_store.get_or_create(&track_key());
    cache.note_largest(location(5, 0));

    // Act: the last publisher leaves and another reports less
    cache.publisher_left();
    cache.note_largest(location(0, 1));

    // Assert
    assert_eq!(cache.largest_known(), Some(location(0, 1)));
}

#[tokio::test]
async fn a_fetch_of_expired_objects_past_the_reported_largest_goes_upstream() {
    // Arrange
    const SUBSCRIBER: SessionId = SessionId::new(2);
    let (table, cache_store) = expired_live_track();
    let (publisher, recorded) = recorded_session_answering_fetch(FetchAnswer::FetchOk);
    let repository = session_repository_with_sessions(
        vec![
            (PUBLISHER_SESSION, publisher),
            (
                SUBSCRIBER,
                Box::new(MockUpstreamSession::new(RecordedControlMessages::default())),
            ),
        ],
        VerifiedToken::full_access(),
    )
    .await;
    let handler =
        MockFetchHandler::fetching(standalone_fetch_params(location(0, 5), location(0, 10)));
    let oks = handler.oks.clone();
    let errors = handler.errors.clone();

    // Act
    Fetch
        .handle(
            &RelayContext {
                directory: table,
                cache_store,
                ..RelayContext::for_test(repository)
            },
            SUBSCRIBER,
            Box::new(handler),
            &Arc::new(RunningFetches::default()),
        )
        .await;

    // Assert: not refused as starting after the Largest Object
    wait_until(|| !oks.lock().unwrap().is_empty() || !errors.lock().unwrap().is_empty())
        .await
        .expect("an answer to the FETCH");
    assert_eq!(*errors.lock().unwrap(), []);
    assert_eq!(recorded.fetch_fill_timeouts().len(), 1, "no upstream FETCH");
}
