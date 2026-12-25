use std::{sync::Arc, time::Duration};

use moqt::{RequestErrorCode, SessionEvent, TrackNamespace, namespace::NamespaceInterest};

use crate::modules::{
    auth::{
        test_support::{
            RunningRelay, app_token, connect_draft14_client, spawn_relay_with_verifier,
        },
        verified_token::VerifiedToken,
    },
    domain::session_peer::SessionPeer,
    session::{session_queues::MAX_WAITING, session_repository::NewSession},
    test_support::{
        directory_fixtures::client_subscription,
        mock_session::recorded_session_delaying_publish_namespace,
        ns, ns_path,
        relay_clients::{next_event, publish_namespace, subscribe_namespace},
        running_session_workers::RunningSessionWorkers,
        scripted_session::Sent,
        within,
    },
};

async fn wait_until_announced_is_forgotten(relay: &RunningRelay, track_namespace: &TrackNamespace) {
    let forgotten = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if !relay
                .server
                .namespaces()
                .state()
                .any_session_announced(track_namespace)
            {
                return;
            }
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await;
    assert!(
        forgotten.is_ok(),
        "the relay kept {} announced",
        ns_path(track_namespace)
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn no_publish_namespace_done_follows_the_subscribers_publish_namespace_cancel() {
    // Arrange: a draft-14 watcher accepted the relay's PUBLISH_NAMESPACE, then cancelled it
    let relay = spawn_relay_with_verifier(app_token(Some(""), Some(""))).await;
    let watcher = connect_draft14_client(&relay).await;
    let announcer = connect_draft14_client(&relay).await;
    subscribe_namespace(&watcher, "APP/room").await;
    publish_namespace(&announcer, "APP/room/x").await;
    let SessionEvent::PublishNamespace(announced) = next_event(&watcher).await else {
        panic!("expected PUBLISH_NAMESPACE");
    };
    announced.ok().await.unwrap();
    watcher
        .publisher()
        .publish_namespace_cancel(
            ns("APP/room/x"),
            RequestErrorCode::Uninterested,
            "no longer interested".into(),
        )
        .await
        .unwrap();

    // Act: the publisher withdraws the cancelled namespace and announces it again
    wait_until_announced_is_forgotten(&relay, &ns("APP/room/x")).await;
    announcer
        .publisher()
        .publish_namespace_done(ns("APP/room/x"))
        .await
        .unwrap();
    publish_namespace(&announcer, "APP/room/x").await;
    let event = next_event(&watcher).await;

    // Assert: draft-14 §6.2, after PUBLISH_NAMESPACE_CANCEL no PUBLISH_NAMESPACE_DONE is sent
    assert!(
        matches!(&event, SessionEvent::PublishNamespace(announced) if announced.track_namespace == ns("APP/room/x")),
        "the relay sent {event:?} instead of the next PUBLISH_NAMESPACE"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn no_publish_namespace_done_follows_the_subscribers_refusal_of_publish_namespace() {
    // Arrange: a draft-14 watcher refuses the relay's PUBLISH_NAMESPACE
    let relay = spawn_relay_with_verifier(app_token(Some(""), Some(""))).await;
    let watcher = connect_draft14_client(&relay).await;
    let publisher = connect_draft14_client(&relay).await;
    subscribe_namespace(&watcher, "APP/room").await;
    publish_namespace(&publisher, "APP/room/cam1").await;
    let SessionEvent::PublishNamespace(announced) = next_event(&watcher).await else {
        panic!("expected PUBLISH_NAMESPACE");
    };
    announced
        .error(RequestErrorCode::Unauthorized, "not interested".to_string())
        .await
        .unwrap();

    // Act: the publisher withdraws the refused namespace and announces another one
    wait_until_announced_is_forgotten(&relay, &ns("APP/room/cam1")).await;
    publisher
        .publisher()
        .publish_namespace_done(ns("APP/room/cam1"))
        .await
        .unwrap();
    publish_namespace(&publisher, "APP/room/cam2").await;
    let event = next_event(&watcher).await;

    // Assert: the watcher refused PUBLISH_NAMESPACE, so it gets no PUBLISH_NAMESPACE_DONE
    assert!(
        matches!(&event, SessionEvent::PublishNamespace(announced) if announced.track_namespace == ns("APP/room/cam2")),
        "the relay sent {event:?} instead of the next PUBLISH_NAMESPACE"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn no_publish_namespace_done_follows_a_publish_namespace_dropped_unanswered() {
    // Arrange: a draft-14 watcher drops the relay's PUBLISH_NAMESPACE handler without answering
    let relay = spawn_relay_with_verifier(app_token(Some(""), Some(""))).await;
    let watcher = connect_draft14_client(&relay).await;
    let publisher = connect_draft14_client(&relay).await;
    subscribe_namespace(&watcher, "APP/room").await;
    publish_namespace(&publisher, "APP/room/cam1").await;
    let SessionEvent::PublishNamespace(announced) = next_event(&watcher).await else {
        panic!("expected PUBLISH_NAMESPACE");
    };
    drop(announced);

    // Act: the publisher withdraws the unanswered namespace and announces another one
    wait_until_announced_is_forgotten(&relay, &ns("APP/room/cam1")).await;
    publisher
        .publisher()
        .publish_namespace_done(ns("APP/room/cam1"))
        .await
        .unwrap();
    publish_namespace(&publisher, "APP/room/cam2").await;
    let event = next_event(&watcher).await;

    // Assert: the dropped handler refused PUBLISH_NAMESPACE, so no PUBLISH_NAMESPACE_DONE follows
    assert!(
        matches!(&event, SessionEvent::PublishNamespace(announced) if announced.track_namespace == ns("APP/room/cam2")),
        "the relay sent {event:?} instead of the next PUBLISH_NAMESPACE"
    );
}

#[tokio::test]
async fn a_publisher_toggling_its_namespace_does_not_close_a_subscriber_that_waits() {
    // Arrange: the subscriber takes no PUBLISH_NAMESPACE
    let workers = RunningSessionWorkers::start();
    let credit = Arc::new(tokio::sync::Semaphore::new(0));
    let (session, subscriber) = recorded_session_delaying_publish_namespace(credit.clone());
    workers.repo.lock().await.add(NewSession {
        session_id: 2,
        session,
        session_span: tracing::Span::none(),
        peer: SessionPeer::Client,
        verified_token: VerifiedToken::full_access(),
    });
    assert!(workers.namespaces.state().subscribe(
        2,
        &ns("room"),
        client_subscription(NamespaceInterest::Namespaces)
    ));
    let publisher = workers.connect(1).await;

    // Act: the namespace ends up published, then the subscriber takes what waits
    for _ in 0..=MAX_WAITING {
        publisher.publish_namespace("room/alice");
        publisher.publish_namespace_done("room/alice", None);
    }
    publisher.publish_namespace("room/alice");
    publisher.publish_namespace("room/last");
    let handled_the_last = || {
        publisher.sent().iter().rev().any(|sent| {
            matches!(sent, Sent::PublishNamespaceOk { track_namespace, .. } if track_namespace == "room/last")
        })
    };
    within(async {
        while !handled_the_last() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await;
    credit.add_permits(tokio::sync::Semaphore::MAX_PERMITS);
    within(async {
        while !subscriber
            .publish_namespaces()
            .contains(&"room/last".to_string())
        {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await;

    // Assert: it stays open and is told that room/alice is published
    assert!(subscriber.closes().is_empty());
    let last_of_alice = subscriber
        .namespace_announcements()
        .into_iter()
        .rfind(|sent| sent.ends_with(" room/alice"));
    assert_eq!(last_of_alice.as_deref(), Some("publish room/alice"));
}
