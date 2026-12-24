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
    let (cancel_sender, mut cancel_receiver) = mpsc::unbounded_channel();
    let (fetch_sender, mut fetch_receiver) = mpsc::unbounded_channel();
    let _events = tokio::spawn(async move {
        let mut held = Vec::new();
        while let Ok(event) = publisher.receive_event().await {
            match event {
                SessionEvent::Fetch(handler) => {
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
    let upstream_request_id = within(fetch_receiver.recv()).await.unwrap();

    // Act: dropping the FETCH before its answer cancels the relay's upstream FETCH
    pending.abort();
    let _ = pending.await;
    let cancelled = tokio::time::timeout(Duration::from_secs(5), cancel_receiver.recv()).await;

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

async fn fetch_cancel_reaches_upstream(subscriber: moqt::Session, publisher: moqt::Session) {
    // Arrange: a publisher that answers FETCH_OK and never sends an object
    publish_namespace(&publisher, NAMESPACE).await;
    let (cancel_sender, mut cancel_receiver) = mpsc::unbounded_channel();
    let (fetch_sender, mut fetch_receiver) = mpsc::unbounded_channel();
    let _events = tokio::spawn(async move {
        let mut held = Vec::new();
        while let Ok(event) = publisher.receive_event().await {
            match event {
                SessionEvent::Fetch(handler) => {
                    handler.ok(false, loc(2, 0)).await.unwrap();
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
    let upstream_request_id = within(fetch_receiver.recv()).await.unwrap();

    // Act
    fetcher.fetch_cancel(&handle).await.unwrap();
    let cancelled = tokio::time::timeout(Duration::from_secs(5), cancel_receiver.recv()).await;

    // Assert
    assert!(
        matches!(cancelled, Ok(Some(id)) if id == upstream_request_id),
        "the relay kept its upstream FETCH {upstream_request_id} after the subscriber's FETCH_CANCEL: {cancelled:?}"
    );
}
