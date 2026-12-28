use std::time::Duration;

use moqt::{SessionEvent, fetch::FetchOption, object::Location};
use tokio::sync::mpsc;

use crate::modules::{
    auth::test_support::{app_token, connect_client, spawn_relay_and_connect_client},
    domain::track_key::TrackName,
    test_support::{
        ns,
        relay_clients::{NAMESPACE, TRACK, publish_namespace},
        within,
    },
};

fn loc(group_id: u64, object_id: u64) -> Location {
    Location {
        group_id,
        object_id,
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn fetch_cancel_of_a_forwarded_fetch_cancels_the_upstream_fetch() {
    let (relay, subscriber) = spawn_relay_and_connect_client(app_token(Some(""), Some(""))).await;
    let publisher = connect_client(&relay).await;
    fetch_cancel_reaches_upstream(subscriber, publisher).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn draft18_fetch_dropped_before_the_upstream_fetch_ok_cancels_the_upstream_fetch() {
    use crate::modules::auth::test_support::{connect_draft18_client, spawn_draft18_relay};
    let relay = spawn_draft18_relay(app_token(Some(""), Some("")));
    let subscriber = connect_draft18_client(&relay).await;
    let publisher = connect_draft18_client(&relay).await;
    publish_namespace(&publisher, NAMESPACE).await;
    let mut records = record_fetches(publisher, OnFetch::Hold);
    let mut fetcher = subscriber.subscriber();
    let pending = tokio::spawn(async move {
        fetcher
            .fetch(
                ns(NAMESPACE),
                TrackName::from(TRACK),
                loc(0, 0),
                loc(2, 0),
                FetchOption::default(),
            )
            .await
    });
    let upstream_request_id = within(records.fetches.recv()).await.unwrap();

    // Act: dropping the FETCH before its answer cancels the relay's upstream FETCH
    pending.abort();
    let _ = pending.await;
    let cancelled = tokio::time::timeout(Duration::from_secs(5), records.cancels.recv()).await;

    // Assert
    assert!(
        matches!(cancelled, Ok(Some(id)) if id == upstream_request_id),
        "the relay kept its upstream FETCH {upstream_request_id} after the FETCH was cancelled before its answer: {cancelled:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn draft18_fetch_cancel_of_a_forwarded_fetch_cancels_the_upstream_fetch() {
    use crate::modules::auth::test_support::{connect_draft18_client, spawn_draft18_relay};
    let relay = spawn_draft18_relay(app_token(Some(""), Some("")));
    let subscriber = connect_draft18_client(&relay).await;
    let publisher = connect_draft18_client(&relay).await;
    fetch_cancel_reaches_upstream(subscriber, publisher).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn draft18_fetch_past_its_fill_timeout_cancels_the_unanswered_upstream_fetch() {
    use crate::modules::auth::test_support::{connect_draft18_client, spawn_draft18_relay};
    let relay = spawn_draft18_relay(app_token(Some(""), Some("")));
    let subscriber = connect_draft18_client(&relay).await;
    let publisher = connect_draft18_client(&relay).await;
    publish_namespace(&publisher, NAMESPACE).await;
    let mut records = record_fetches(publisher, OnFetch::Hold);
    let mut fetcher = subscriber.subscriber();

    // Act: the publisher holds the upstream FETCH past the FILL_TIMEOUT
    let answer = tokio::time::timeout(
        Duration::from_secs(5),
        fetcher.fetch(
            ns(NAMESPACE),
            TrackName::from(TRACK),
            loc(0, 0),
            loc(2, 0),
            FetchOption {
                fill_timeout: Some(Duration::from_secs(1)),
                ..FetchOption::default()
            },
        ),
    )
    .await
    .expect("the FETCH should be answered at its fill timeout");
    let upstream_request_id = within(records.fetches.recv()).await.unwrap();
    let cancelled = tokio::time::timeout(Duration::from_secs(5), records.cancels.recv()).await;

    // Assert: no FETCH_OK can reach the relay once the upstream FETCH is cancelled
    assert_eq!(answer.unwrap_err().code(), moqt::RequestErrorCode::Timeout);
    assert!(
        matches!(cancelled, Ok(Some(id)) if id == upstream_request_id),
        "the relay kept its upstream FETCH {upstream_request_id} after its fill timeout: {cancelled:?}"
    );
}

async fn fetch_cancel_reaches_upstream(subscriber: moqt::Session, publisher: moqt::Session) {
    // Arrange: a publisher that answers FETCH_OK and never sends an object
    publish_namespace(&publisher, NAMESPACE).await;
    let mut records = record_fetches(publisher, OnFetch::AnswerOk);
    let mut fetcher = subscriber.subscriber();
    let handle = within(fetcher.fetch(
        ns(NAMESPACE),
        TrackName::from(TRACK),
        loc(0, 0),
        loc(2, 0),
        FetchOption::default(),
    ))
    .await
    .unwrap();
    let upstream_request_id = within(records.fetches.recv()).await.unwrap();

    // Act
    fetcher.fetch_cancel(&handle).await.unwrap();
    let cancelled = tokio::time::timeout(Duration::from_secs(5), records.cancels.recv()).await;

    // Assert
    assert!(
        matches!(cancelled, Ok(Some(id)) if id == upstream_request_id),
        "the relay kept its upstream FETCH {upstream_request_id} after the subscriber's FETCH_CANCEL: {cancelled:?}"
    );
}

enum OnFetch {
    Hold,
    AnswerOk,
}

/// The request IDs of the FETCHes and FETCH_CANCELs that reach a publisher.
struct FetchRecords {
    fetches: mpsc::UnboundedReceiver<u64>,
    cancels: mpsc::UnboundedReceiver<u64>,
}

/// Records what reaches `publisher`, which holds each FETCH and, on
/// `OnFetch::AnswerOk`, first answers it FETCH_OK.
fn record_fetches(publisher: moqt::Session, on_fetch: OnFetch) -> FetchRecords {
    let (cancel_sender, cancels) = mpsc::unbounded_channel();
    let (fetch_sender, fetches) = mpsc::unbounded_channel();
    tokio::spawn(async move {
        let mut held = Vec::new();
        while let Ok(event) = publisher.receive_event().await {
            match event {
                SessionEvent::Fetch(handler) => {
                    if matches!(on_fetch, OnFetch::AnswerOk) {
                        handler.ok(false, loc(2, 0)).await.unwrap();
                    }
                    let _ = fetch_sender.send(handler.request_id);
                    held.push(handler);
                }
                SessionEvent::FetchCancel(handler) => {
                    let _ = cancel_sender.send(handler.request_id());
                }
                _ => {}
            }
        }
    });
    FetchRecords { fetches, cancels }
}
