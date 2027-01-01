//! FETCH the cache cannot serve before the publishers were asked.

use crate::modules::domain::request_key::UpstreamRequestKey;
use std::sync::Arc;

use moqt::RequestErrorCode;

use crate::modules::{
    auth::verified_token::VerifiedToken,
    control_plane::{relay_context::RelayContext, sequences::fetch::Fetch},
    data_plane::cache::{store::TrackCacheStore, subgroup_key::SubgroupKey},
    directory::{
        InMemoryLocalPubSubDirectory,
        track::{ProducerState, SubscriptionInitiator},
    },
    domain::{session_id::SessionId, session_peer::SessionPeer},
    namespace_registry::NamespaceRegistry,
    session::running_fetches::RunningFetches,
    test_support::{
        directory_fixtures::{
            UPSTREAM_REQUEST_ID, active_upstream, producer_with, standalone_fetch_params,
            table_with_upstream, track_key,
        },
        mock_session::{
            FetchAnswer, MockFetchHandler, MockUpstreamSession, RecordedControlMessages,
            mock_session_answering_fetch, recorded_session_answering_fetch,
            session_repository_with_sessions, wait_until,
        },
        ns,
        relay_harness::fixtures::{
            cached_object::{insert_aborted_group, insert_closed_group, open_group},
            location,
        },
        settle,
    },
};

/// The publisher a FETCH is sent to.
const PUBLISHER: SessionId = SessionId::new(5);

/// A standalone FETCH of `[(0, 0), (1, 0))` when the cache holds `(0, 0)`,
/// no publisher sends the track and the publishers answer `answer`.
async fn fetch_past_the_cache(
    answer: Option<FetchAnswer>,
) -> (Vec<moqt::object::Location>, Vec<RequestErrorCode>) {
    let cache_store = Arc::new(TrackCacheStore::new());
    insert_closed_group(&cache_store.get_or_create(&track_key()), 0, &[0]);
    let directory = Arc::new(InMemoryLocalPubSubDirectory::new());
    fetch(cache_store, directory, answer, location(1, 0)).await
}

/// A track with one publisher, paused when it is `on_demand`.
fn directory_with_publisher(on_demand: bool) -> Arc<InMemoryLocalPubSubDirectory> {
    let directory = Arc::new(InMemoryLocalPubSubDirectory::new());
    directory.register_upstream_subscription(
        track_key(),
        PUBLISHER,
        producer_with(ProducerState {
            on_demand,
            ..active_upstream(SubscriptionInitiator::Publisher)
        }),
    );
    directory
}

/// The FETCH_OK End Locations and error codes of a standalone FETCH from
/// `(0, 0)` to `end`.
async fn fetch(
    cache_store: Arc<TrackCacheStore>,
    directory: Arc<InMemoryLocalPubSubDirectory>,
    answer: Option<FetchAnswer>,
    end: moqt::object::Location,
) -> (Vec<moqt::object::Location>, Vec<RequestErrorCode>) {
    let publisher = answer.map(mock_session_answering_fetch);
    fetch_while(cache_store, directory, publisher, end, || {}).await
}

/// `fetch` with the publisher's session, running `meanwhile` after the FETCH
/// arrived and before any publisher is asked.
async fn fetch_while(
    cache_store: Arc<TrackCacheStore>,
    directory: Arc<InMemoryLocalPubSubDirectory>,
    publisher: Option<Box<dyn crate::modules::session::Session>>,
    end: moqt::object::Location,
    meanwhile: impl FnOnce(),
) -> (Vec<moqt::object::Location>, Vec<RequestErrorCode>) {
    const SUBSCRIBER: SessionId = SessionId::new(2);
    let namespaces = Arc::new(NamespaceRegistry::default());
    let mut sessions: Vec<(SessionId, Box<dyn crate::modules::session::Session>)> = vec![(
        SUBSCRIBER,
        Box::new(MockUpstreamSession::new(RecordedControlMessages::default())),
    )];
    if let Some(publisher) = publisher {
        namespaces.state().publish(
            UpstreamRequestKey::new(PUBLISHER, 0),
            SessionPeer::Client,
            &ns("ns"),
        );
        sessions.push((PUBLISHER, publisher));
    }
    let repository = session_repository_with_sessions(sessions, VerifiedToken::full_access()).await;
    let handler = MockFetchHandler::fetching(standalone_fetch_params(location(0, 0), end));
    let oks = handler.oks.clone();
    let errors = handler.errors.clone();

    Fetch
        .handle(
            &RelayContext {
                directory,
                cache_store,
                namespaces,
                ..RelayContext::for_test(repository)
            },
            SUBSCRIBER,
            Box::new(handler),
            &Arc::new(RunningFetches::default()),
        )
        .await;
    meanwhile();
    wait_until(|| !oks.lock().unwrap().is_empty() || !errors.lock().unwrap().is_empty())
        .await
        .expect("the FETCH should be answered");

    let oks = oks.lock().unwrap().clone();
    let errors = errors.lock().unwrap().clone();
    (oks, errors)
}

#[tokio::test]
async fn a_fetch_past_the_cache_of_a_gone_publisher_serves_what_the_cache_holds() {
    // Arrange / Act
    let (oks, errors) = fetch_past_the_cache(None).await;

    // Assert
    assert_eq!(oks, vec![location(0, 1)]);
    assert!(errors.is_empty(), "{errors:?}");
}

#[tokio::test]
async fn a_fetch_past_the_cache_the_publisher_has_nothing_of_serves_what_the_cache_holds() {
    for code in [
        RequestErrorCode::TrackDoesNotExist,
        RequestErrorCode::NoObjects,
        RequestErrorCode::InvalidRange,
        RequestErrorCode::NotSupported,
    ] {
        // Arrange / Act
        let (oks, errors) = fetch_past_the_cache(Some(FetchAnswer::Refuse(code))).await;

        // Assert
        assert_eq!(oks, vec![location(0, 1)], "{code:?}");
        assert!(errors.is_empty(), "{errors:?}");
    }
}

#[tokio::test]
async fn a_fetch_past_the_cache_the_publisher_answers_short_serves_what_the_cache_holds() {
    // Arrange: its FETCH_OK ends before the second object the cache holds
    let cache_store = Arc::new(TrackCacheStore::new());
    insert_closed_group(&cache_store.get_or_create(&track_key()), 0, &[0, 1]);
    let answer = FetchAnswer::FetchOkEnding(location(0, 1));

    // Act
    let directory = Arc::new(InMemoryLocalPubSubDirectory::new());
    let (oks, errors) = fetch(cache_store, directory, Some(answer), location(1, 0)).await;

    // Assert
    assert_eq!(oks, vec![location(0, 2)]);
    assert!(errors.is_empty(), "{errors:?}");
}

#[tokio::test]
async fn a_short_upstream_fetch_is_cancelled_although_its_viewer_cancels_meanwhile() {
    // Arrange: the publisher's FETCH_OK ends before the second object the
    // cache holds, and the relay's FETCH_CANCEL of it is still being sent
    let cache_store = Arc::new(TrackCacheStore::new());
    insert_closed_group(&cache_store.get_or_create(&track_key()), 0, &[0, 1]);
    let (publisher, upstream) =
        recorded_session_answering_fetch(FetchAnswer::FetchOkEnding(location(0, 1)));
    let send_cancel = upstream.hold_fetch_cancels();
    let subscriber = MockUpstreamSession::new(RecordedControlMessages::default());
    let repository = session_repository_with_sessions(
        vec![
            (SessionId::new(2), Box::new(subscriber)),
            (PUBLISHER, publisher),
        ],
        VerifiedToken::full_access(),
    )
    .await;
    let namespaces = Arc::new(NamespaceRegistry::default());
    namespaces.state().publish(
        UpstreamRequestKey::new(PUBLISHER, 0),
        SessionPeer::Client,
        &ns("ns"),
    );
    let ctx = RelayContext {
        cache_store,
        namespaces,
        ..RelayContext::for_test(repository)
    };
    let handler =
        MockFetchHandler::fetching(standalone_fetch_params(location(0, 0), location(1, 0)));
    let running_fetches = Arc::new(RunningFetches::default());
    Fetch
        .handle(&ctx, SessionId::new(2), Box::new(handler), &running_fetches)
        .await;
    wait_until(|| upstream.held_fetch_cancels() == 1)
        .await
        .expect("the FETCH_CANCEL should be under way");

    // Act: the viewer cancels its FETCH, unless the relay answered it already
    running_fetches.cancel(0);
    settle().await;
    send_cancel.add_permits(1);

    // Assert
    upstream.wait_for_upstream_cancel().await;
}

/// A FETCH of `[(0, 0), (0, 3))` of a track its publisher sends, when
/// subgroup 0 of the open group holds objects 0 and 2, object 1 is still to
/// come on subgroup 1, and the publisher refuses with `code`.
async fn fetch_around_an_arriving_subgroup(
    code: RequestErrorCode,
) -> (Vec<moqt::object::Location>, Vec<RequestErrorCode>) {
    let cache_store = Arc::new(TrackCacheStore::new());
    let cache = cache_store.get_or_create(&track_key());
    cache.begin_live_ingest();
    let _first = open_group(&cache, 0, &[0, 2]);
    let _second = cache.open_subgroup(SubgroupKey::Stream {
        group_id: 0,
        subgroup_id: 1,
    });
    let (table, _) = table_with_upstream(SubscriptionInitiator::Subscriber);
    fetch(
        cache_store,
        Arc::new(table),
        Some(FetchAnswer::Refuse(code)),
        location(0, 3),
    )
    .await
}

#[tokio::test]
async fn a_refused_fetch_waits_for_an_object_still_to_come_on_another_subgroup() {
    for code in [
        RequestErrorCode::NotSupported,
        RequestErrorCode::InternalError,
    ] {
        // Arrange / Act
        let (oks, errors) = fetch_around_an_arriving_subgroup(code).await;

        // Assert
        assert_eq!(oks, vec![location(0, 3)], "{code:?}");
        assert!(errors.is_empty(), "{errors:?}");
    }
}

#[tokio::test]
async fn a_fetch_past_the_cache_the_publisher_fails_to_answer_is_an_error() {
    // Arrange / Act
    let (oks, errors) =
        fetch_past_the_cache(Some(FetchAnswer::Refuse(RequestErrorCode::InternalError))).await;

    // Assert: draft-14 §9.16.3
    assert!(oks.is_empty(), "{oks:?}");
    assert_eq!(errors, vec![RequestErrorCode::InternalError]);
}

#[tokio::test]
async fn a_largest_object_forgotten_while_the_publisher_is_asked_still_bounds_the_fetch() {
    // Arrange: a publisher reported (0, 9), and the cache holds 0 and 1
    let cache_store = Arc::new(TrackCacheStore::new());
    let cache = cache_store.get_or_create(&track_key());
    insert_aborted_group(&cache, 0, &[0, 1]);
    cache.note_largest(location(0, 9));
    let answer = FetchAnswer::Refuse(RequestErrorCode::NotSupported);

    // Act: the track loses its publishers
    let directory = Arc::new(InMemoryLocalPubSubDirectory::new());
    let (oks, errors) = fetch_while(
        cache_store,
        directory,
        Some(mock_session_answering_fetch(answer)),
        location(0, 10),
        || cache.publisher_left(),
    )
    .await;

    // Assert
    assert!(oks.is_empty(), "{oks:?}");
    assert_eq!(errors, vec![RequestErrorCode::NotSupported]);
}

#[tokio::test]
async fn a_track_resumed_while_a_failing_publisher_is_asked_may_still_be_behind() {
    // Arrange: the publisher is paused when the FETCH arrives
    let cache_store = Arc::new(TrackCacheStore::new());
    insert_aborted_group(&cache_store.get_or_create(&track_key()), 0, &[0, 1]);
    let directory = directory_with_publisher(true);
    let answer = FetchAnswer::Refuse(RequestErrorCode::InternalError);

    // Act: another viewer resumes it, and the answer has no Largest Object
    let (oks, errors) = fetch_while(
        cache_store,
        directory.clone(),
        Some(mock_session_answering_fetch(answer)),
        location(0, 3),
        || {
            let _demand = directory.demand_resume(&track_key(), SessionPeer::Client);
            let (_, resume) = directory
                .take_upstream_forward_update(&track_key(), PUBLISHER)
                .unwrap();
            directory.forward_update_answered(
                &track_key(),
                UpstreamRequestKey::new(PUBLISHER, UPSTREAM_REQUEST_ID),
                None,
                Some(&resume.unwrap()),
            );
            assert!(
                directory
                    .track_state(&track_key())
                    .unwrap()
                    .receives_the_track
            );
        },
    )
    .await;

    // Assert
    assert!(oks.is_empty(), "{oks:?}");
    assert_eq!(errors, vec![RequestErrorCode::InternalError]);
}

#[tokio::test]
async fn a_fetch_every_publisher_answers_short_of_what_is_known_is_an_internal_error() {
    // Arrange: a publisher reported (0, 5), and the one asked stops at 1
    let cache_store = Arc::new(TrackCacheStore::new());
    let cache = cache_store.get_or_create(&track_key());
    insert_aborted_group(&cache, 0, &[0, 1]);
    cache.note_largest(location(0, 5));
    let (publisher, upstream) =
        recorded_session_answering_fetch(FetchAnswer::FetchOkEnding(location(0, 1)));

    // Act
    let directory = Arc::new(InMemoryLocalPubSubDirectory::new());
    let (oks, errors) = fetch_while(
        cache_store,
        directory,
        Some(publisher),
        location(1, 0),
        || {},
    )
    .await;

    // Assert: the short response is not left running (draft-14 §9.19)
    assert!(oks.is_empty(), "{oks:?}");
    assert_eq!(errors, vec![RequestErrorCode::InternalError]);
    upstream.wait_for_upstream_cancel().await;
    assert_eq!(
        *upstream.fetch_cancelled_request_ids.lock().unwrap(),
        vec![0]
    );
}

#[tokio::test]
async fn a_gap_a_paused_publisher_refuses_to_fill_is_not_waited_for() {
    for on_demand in [true, false] {
        // Arrange: (0, 1) is missing in a group still open
        let cache_store = Arc::new(TrackCacheStore::new());
        let cache = cache_store.get_or_create(&track_key());
        cache.begin_live_ingest();
        let _open = open_group(&cache, 0, &[0, 2]);
        let directory = directory_with_publisher(on_demand);
        let answer = FetchAnswer::Refuse(RequestErrorCode::NotSupported);

        // Act
        let (oks, errors) = fetch(cache_store, directory, Some(answer), location(0, 3)).await;

        // Assert: (0, 1) can still arrive only while the publisher sends
        if on_demand {
            assert!(oks.is_empty(), "{oks:?}");
            assert_eq!(errors, vec![RequestErrorCode::NotSupported]);
        } else {
            assert_eq!(oks, vec![location(0, 3)]);
            assert!(errors.is_empty(), "{errors:?}");
        }
    }
}
