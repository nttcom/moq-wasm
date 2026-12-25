//! FETCH past what the cache knows of a track no publisher sends.

use std::sync::Arc;

use moqt::RequestErrorCode;

use crate::modules::{
    auth::verified_token::VerifiedToken,
    control_plane::{relay_context::RelayContext, sequences::fetch::Fetch},
    data_plane::cache::store::TrackCacheStore,
    domain::{session_id::SessionId, session_peer::SessionPeer},
    namespace_registry::NamespaceRegistry,
    session::running_fetches::RunningFetches,
    test_support::{
        directory_fixtures::{standalone_fetch_params, track_key},
        mock_session::{
            FetchAnswer, MockFetchHandler, MockUpstreamSession, RecordedControlMessages,
            mock_session_answering_fetch, session_repository_with_sessions, wait_until,
        },
        ns,
        relay_harness::fixtures::{cached_object::insert_closed_group, location},
    },
};

/// A standalone FETCH of `[(0, 0), (1, 0))` when the cache holds `(0, 0)`,
/// no publisher sends the track and the publishers answer `answer`.
async fn fetch_past_the_cache(
    answer: Option<FetchAnswer>,
) -> (Vec<moqt::object::Location>, Vec<RequestErrorCode>) {
    const SUBSCRIBER: SessionId = 2;
    const PUBLISHER: SessionId = 5;
    let namespaces = Arc::new(NamespaceRegistry::default());
    let mut sessions: Vec<(SessionId, Box<dyn crate::modules::session::Session>)> = vec![(
        SUBSCRIBER,
        Box::new(MockUpstreamSession::new(RecordedControlMessages::default())),
    )];
    if let Some(answer) = answer {
        namespaces
            .state()
            .publish(PUBLISHER, SessionPeer::Client, 0, &ns("ns"));
        sessions.push((PUBLISHER, mock_session_answering_fetch(answer)));
    }
    let repository = session_repository_with_sessions(sessions, VerifiedToken::full_access()).await;
    let cache_store = Arc::new(TrackCacheStore::new());
    insert_closed_group(&cache_store.get_or_create(&track_key()), 0, &[0]);
    let handler =
        MockFetchHandler::fetching(standalone_fetch_params(location(0, 0), location(1, 0)));
    let oks = handler.oks.clone();
    let errors = handler.errors.clone();

    Fetch
        .handle(
            &RelayContext {
                cache_store,
                namespaces,
                ..RelayContext::for_test(repository)
            },
            SUBSCRIBER,
            Box::new(handler),
            &Arc::new(RunningFetches::default()),
        )
        .await;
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
    // Arrange / Act
    let (oks, errors) = fetch_past_the_cache(Some(FetchAnswer::Refuse(
        RequestErrorCode::TrackDoesNotExist,
    )))
    .await;

    // Assert
    assert_eq!(oks, vec![location(0, 1)]);
    assert!(errors.is_empty(), "{errors:?}");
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
