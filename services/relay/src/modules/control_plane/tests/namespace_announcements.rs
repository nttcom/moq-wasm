use crate::modules::domain::session_id::SessionId;
use std::{sync::Arc, time::Duration};

use moqt::{RequestErrorCode, Session, SessionEvent, TrackNamespace, namespace::NamespaceInterest};

use crate::modules::{
    auth::{
        test_support::{
            RunningRelay, app_token, connect_draft14_client, spawn_relay_with_verifier,
        },
        verified_token::VerifiedToken,
    },
    domain::session_peer::SessionPeer,
    namespace_registry::routes::NamespaceRoute,
    session::{session_queues::MAX_WAITING, session_repository::NewSession},
    test_support::{
        directory_fixtures::client_subscription,
        mock_session::{recorded_session_delaying_publish_namespace, wait_until},
        namespace_steps::NamespaceStep,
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

#[tokio::test(start_paused = true)]
async fn a_publisher_toggling_its_namespace_does_not_close_a_subscriber_that_waits() {
    // Arrange: the subscriber takes no PUBLISH_NAMESPACE. The paused clock keeps a
    // busy machine from running out the waits
    let workers = RunningSessionWorkers::start();
    let credit = Arc::new(tokio::sync::Semaphore::new(0));
    let (session, subscriber) = recorded_session_delaying_publish_namespace(credit.clone());
    workers.repo.lock().await.add(NewSession {
        session_id: SessionId::new(2),
        session,
        session_span: tracing::Span::none(),
        peer: SessionPeer::Client,
        verified_token: VerifiedToken::full_access(),
    });
    assert!(workers.namespaces.state().subscribe(
        SessionId::new(2),
        &ns("room"),
        client_subscription(NamespaceInterest::Namespaces)
    ));
    let publisher = workers.connect(SessionId::new(1)).await;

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

async fn release_step(relay: &RunningRelay, wanted: impl Fn(&NamespaceStep) -> bool) {
    let steps = &relay.server.namespaces().steps;
    let held = || steps.held().into_iter().find(|(_, step)| wanted(step));
    wait_until(|| held().is_some()).await.unwrap();
    steps.release(held().unwrap().0);
}

/// `publisher` announces `APP/room/cam1` before `watcher` subscribes to it,
/// and the relay notifies of that PUBLISH_NAMESPACE only after `answer` has
/// run on the one the SUBSCRIBE_NAMESPACE brought the watcher. Then the
/// publisher announces `APP/room/cam2`. Returns what the watcher gets next.
async fn offered_before_the_publishers_notification<F>(
    answer: impl FnOnce(Arc<Session>, moqt::namespace::PublishNamespaceHandler) -> F,
) -> SessionEvent
where
    F: Future<Output = ()>,
{
    let relay = spawn_relay_with_verifier(app_token(Some(""), Some(""))).await;
    let watcher = Arc::new(connect_draft14_client(&relay).await);
    let publisher = Arc::new(connect_draft14_client(&relay).await);
    relay.server.namespaces().steps.hold();
    let announcing = tokio::spawn({
        let publisher = publisher.clone();
        async move { publish_namespace(&publisher, "APP/room/cam1").await }
    });
    let publisher_route = NamespaceRoute::Publisher(ns("APP/room/cam1"));
    wait_until(|| !relay.server.namespaces().steps.held().is_empty())
        .await
        .unwrap();
    let subscribing = tokio::spawn({
        let watcher = watcher.clone();
        async move {
            within(
                watcher
                    .subscriber()
                    .subscribe_namespace(ns("APP/room"), NamespaceInterest::Namespaces),
            )
            .await
            .unwrap();
        }
    });
    release_step(
        &relay,
        |step| matches!(step, NamespaceStep::Reconcile(route) if *route != publisher_route),
    )
    .await;
    release_step(&relay, |step| matches!(step, NamespaceStep::Deliver(_))).await;
    subscribing.await.unwrap();
    let SessionEvent::PublishNamespace(announced) = next_event(&watcher).await else {
        panic!("expected PUBLISH_NAMESPACE");
    };
    answer(watcher.clone(), announced).await;
    wait_until_announced_is_forgotten(&relay, &ns("APP/room/cam1")).await;
    // The refused namespace is offered once more and `decide` skips it.
    release_step(&relay, |step| matches!(step, NamespaceStep::Deliver(_))).await;

    release_step(&relay, |step| matches!(step, NamespaceStep::Reconcile(_))).await;
    release_step(&relay, |step| matches!(step, NamespaceStep::Deliver(_))).await;
    announcing.await.unwrap();
    let announcing = tokio::spawn(async move {
        publish_namespace(&publisher, "APP/room/cam2").await;
        publisher
    });
    release_step(&relay, |step| matches!(step, NamespaceStep::Reconcile(_))).await;
    release_step(&relay, |step| matches!(step, NamespaceStep::Deliver(_))).await;
    let _publisher = announcing.await.unwrap();
    next_event(&watcher).await
}

#[tokio::test]
async fn a_refused_publish_namespace_is_not_sent_again_for_the_same_publication() {
    // Act
    let event = offered_before_the_publishers_notification(|_, announced| async move {
        announced
            .error(RequestErrorCode::Unauthorized, "not interested".to_string())
            .await
            .unwrap();
    })
    .await;

    // Assert
    assert!(
        matches!(&event, SessionEvent::PublishNamespace(announced) if announced.track_namespace == ns("APP/room/cam2")),
        "the relay sent {event:?} instead of the next PUBLISH_NAMESPACE"
    );
}

#[tokio::test]
async fn a_cancelled_publish_namespace_is_not_sent_again_for_the_same_publication() {
    // Act
    let event = offered_before_the_publishers_notification(|watcher, announced| async move {
        announced.ok().await.unwrap();
        watcher
            .publisher()
            .publish_namespace_cancel(
                announced.track_namespace.clone(),
                RequestErrorCode::Uninterested,
                "no longer interested".into(),
            )
            .await
            .unwrap();
    })
    .await;

    // Assert
    assert!(
        matches!(&event, SessionEvent::PublishNamespace(announced) if announced.track_namespace == ns("APP/room/cam2")),
        "the relay sent {event:?} instead of the next PUBLISH_NAMESPACE"
    );
}

async fn next_announcement(watcher: &Session) -> moqt::namespace::PublishNamespaceHandler {
    let SessionEvent::PublishNamespace(announced) = next_event(watcher).await else {
        panic!("expected PUBLISH_NAMESPACE");
    };
    announced
}

async fn refuse_and_wait(
    relay: &RunningRelay,
    announced: moqt::namespace::PublishNamespaceHandler,
) {
    announced
        .error(RequestErrorCode::Unauthorized, "not interested".to_string())
        .await
        .unwrap();
    wait_until_announced_is_forgotten(relay, &announced.track_namespace).await;
}

fn spawn_publish_namespace(publisher: &Arc<Session>) -> tokio::task::JoinHandle<()> {
    let publisher = publisher.clone();
    tokio::spawn(async move { publish_namespace(&publisher, "APP/room/cam1").await })
}

async fn wait_until_held(relay: &RunningRelay, count: usize) {
    wait_until(|| relay.server.namespaces().steps.held().len() == count)
        .await
        .unwrap();
}

/// The watcher subscribes to `APP/room` and unsubscribes just before the
/// relay announces `APP/room/cam1` to it, which draft-14 still sends. Returns
/// that announcement, with the relay's steps held.
async fn announced_without_a_subscription(
    relay: &RunningRelay,
    watcher: &Session,
    publisher: &Arc<Session>,
) -> moqt::namespace::PublishNamespaceHandler {
    subscribe_namespace(watcher, "APP/room").await;
    relay.server.namespaces().steps.hold();
    let announcing = spawn_publish_namespace(publisher);
    release_step(relay, |step| matches!(step, NamespaceStep::Reconcile(_))).await;
    wait_until_held(relay, 1).await;
    within(watcher.subscriber().unsubscribe_namespace(ns("APP/room")))
        .await
        .unwrap();
    release_step(relay, |step| matches!(step, NamespaceStep::Reconcile(_))).await;
    release_step(relay, |step| matches!(step, NamespaceStep::Deliver(_))).await;
    announcing.await.unwrap();
    next_announcement(watcher).await
}

#[tokio::test]
async fn a_refusal_without_a_subscription_does_not_hide_the_namespace_from_a_new_one() {
    // Arrange
    let relay = spawn_relay_with_verifier(app_token(Some(""), Some(""))).await;
    let watcher = Arc::new(connect_draft14_client(&relay).await);
    let publisher = Arc::new(connect_draft14_client(&relay).await);
    let announced = announced_without_a_subscription(&relay, &watcher, &publisher).await;
    refuse_and_wait(&relay, announced).await;

    // Act: the watcher subscribes again
    let subscribing = tokio::spawn({
        let watcher = watcher.clone();
        async move { subscribe_namespace(&watcher, "APP/room").await }
    });
    release_step(&relay, |step| matches!(step, NamespaceStep::Reconcile(_))).await;
    subscribing.await.unwrap();
    release_step(&relay, |step| matches!(step, NamespaceStep::Deliver(_))).await;
    let announced = next_announcement(&watcher).await;

    // Assert
    assert_eq!(announced.track_namespace, ns("APP/room/cam1"));
}

#[tokio::test]
async fn a_publication_made_while_a_refusal_is_on_its_way_is_announced() {
    // Arrange: a second publisher publishes the namespace the watcher is about to refuse
    let relay = spawn_relay_with_verifier(app_token(Some(""), Some(""))).await;
    let watcher = connect_draft14_client(&relay).await;
    let first = Arc::new(connect_draft14_client(&relay).await);
    let second = Arc::new(connect_draft14_client(&relay).await);
    subscribe_namespace(&watcher, "APP/room").await;
    publish_namespace(&first, "APP/room/cam1").await;
    let offered = next_announcement(&watcher).await;
    relay.server.namespaces().steps.hold();
    let announcing = spawn_publish_namespace(&second);
    wait_until_held(&relay, 1).await;

    // Act
    refuse_and_wait(&relay, offered).await;
    release_step(&relay, |step| matches!(step, NamespaceStep::Reconcile(_))).await;
    release_step(&relay, |step| matches!(step, NamespaceStep::Deliver(_))).await;
    announcing.await.unwrap();
    let announced = next_announcement(&watcher).await;

    // Assert
    assert_eq!(announced.track_namespace, ns("APP/room/cam1"));
}

#[tokio::test]
async fn a_cancel_after_a_refusal_does_not_hide_a_later_publication() {
    // Arrange: a refused namespace that a second publisher is publishing
    let relay = spawn_relay_with_verifier(app_token(Some(""), Some(""))).await;
    let watcher = Arc::new(connect_draft14_client(&relay).await);
    let first = Arc::new(connect_draft14_client(&relay).await);
    let second = Arc::new(connect_draft14_client(&relay).await);
    subscribe_namespace(&watcher, "APP/room").await;
    publish_namespace(&first, "APP/room/cam1").await;
    refuse_and_wait(&relay, next_announcement(&watcher).await).await;
    relay.server.namespaces().steps.hold();
    let announcing = spawn_publish_namespace(&second);
    wait_until_held(&relay, 1).await;

    // Act: the watcher cancels what it already refused; its next request shows the relay has handled the CANCEL
    watcher
        .publisher()
        .publish_namespace_cancel(
            ns("APP/room/cam1"),
            RequestErrorCode::Uninterested,
            "no longer interested".into(),
        )
        .await
        .unwrap();
    let subscribing = tokio::spawn({
        let watcher = watcher.clone();
        async move { subscribe_namespace(&watcher, "APP/other").await }
    });
    wait_until_held(&relay, 2).await;
    release_step(&relay, |step| matches!(step, NamespaceStep::Reconcile(_))).await;
    release_step(&relay, |step| matches!(step, NamespaceStep::Reconcile(_))).await;
    subscribing.await.unwrap();
    release_step(&relay, |step| matches!(step, NamespaceStep::Deliver(_))).await;
    announcing.await.unwrap();
    let announced = next_announcement(&watcher).await;

    // Assert
    assert_eq!(announced.track_namespace, ns("APP/room/cam1"));
}

#[tokio::test]
async fn a_refusal_without_a_subscription_does_not_count_against_one_made_before_it_arrives() {
    // Arrange
    let relay = spawn_relay_with_verifier(app_token(Some(""), Some(""))).await;
    let watcher = Arc::new(connect_draft14_client(&relay).await);
    let publisher = Arc::new(connect_draft14_client(&relay).await);
    let announced = announced_without_a_subscription(&relay, &watcher, &publisher).await;

    // Act: the relay handles the refusal after it registered the new subscription and before it offers
    let subscribing = tokio::spawn({
        let watcher = watcher.clone();
        async move { subscribe_namespace(&watcher, "APP/room").await }
    });
    wait_until_held(&relay, 1).await;
    refuse_and_wait(&relay, announced).await;
    release_step(&relay, |step| matches!(step, NamespaceStep::Reconcile(_))).await;
    subscribing.await.unwrap();
    release_step(&relay, |step| matches!(step, NamespaceStep::Deliver(_))).await;
    let announced = next_announcement(&watcher).await;

    // Assert
    assert_eq!(announced.track_namespace, ns("APP/room/cam1"));
}

#[tokio::test]
async fn a_refusal_that_crosses_a_new_subscription_announces_to_it() {
    // Arrange: the new subscription's offer is skipped, the refused announcement still standing
    let relay = spawn_relay_with_verifier(app_token(Some(""), Some(""))).await;
    let watcher = Arc::new(connect_draft14_client(&relay).await);
    let publisher = Arc::new(connect_draft14_client(&relay).await);
    let announced = announced_without_a_subscription(&relay, &watcher, &publisher).await;
    let subscribing = tokio::spawn({
        let watcher = watcher.clone();
        async move {
            subscribe_namespace(&watcher, "APP/room").await;
            subscribe_namespace(&watcher, "APP/other").await;
        }
    });
    release_step(&relay, |step| matches!(step, NamespaceStep::Reconcile(_))).await;
    release_step(&relay, |step| matches!(step, NamespaceStep::Deliver(_))).await;
    // The watcher's next request is handled once that offer ended.
    wait_until_held(&relay, 1).await;

    // Act
    refuse_and_wait(&relay, announced).await;
    release_step(&relay, |step| matches!(step, NamespaceStep::Deliver(_))).await;
    let announced = next_announcement(&watcher).await;

    // Assert
    assert_eq!(announced.track_namespace, ns("APP/room/cam1"));
    release_step(&relay, |step| matches!(step, NamespaceStep::Reconcile(_))).await;
    subscribing.await.unwrap();
}

#[tokio::test]
async fn a_refusing_subscriber_is_announced_each_publication_once() {
    // Arrange: a second publisher publishes the namespace while the first's announcement stands
    let relay = spawn_relay_with_verifier(app_token(Some(""), Some(""))).await;
    let watcher = connect_draft14_client(&relay).await;
    let first = connect_draft14_client(&relay).await;
    let second = connect_draft14_client(&relay).await;
    subscribe_namespace(&watcher, "APP/room").await;
    publish_namespace(&first, "APP/room/cam1").await;
    let offered = next_announcement(&watcher).await;
    publish_namespace(&second, "APP/room/cam1").await;
    // The publisher's next request is handled once that notification ended.
    publish_namespace(&second, "APP/other").await;

    // Act: the watcher refuses both
    offered
        .error(RequestErrorCode::Unauthorized, "not interested".to_string())
        .await
        .unwrap();
    let again = next_announcement(&watcher).await;
    assert_eq!(again.track_namespace, ns("APP/room/cam1"));
    refuse_and_wait(&relay, again).await;
    publish_namespace(&second, "APP/room/cam2").await;
    let next = next_announcement(&watcher).await;

    // Assert: nothing more of the first namespace came before the next one
    assert_eq!(next.track_namespace, ns("APP/room/cam2"));
}

#[tokio::test]
async fn a_cancel_announces_what_was_published_while_the_announcement_stood() {
    // Arrange
    let relay = spawn_relay_with_verifier(app_token(Some(""), Some(""))).await;
    let watcher = connect_draft14_client(&relay).await;
    let first = connect_draft14_client(&relay).await;
    let second = connect_draft14_client(&relay).await;
    subscribe_namespace(&watcher, "APP/room").await;
    publish_namespace(&first, "APP/room/cam1").await;
    let offered = next_announcement(&watcher).await;
    offered.ok().await.unwrap();
    publish_namespace(&second, "APP/room/cam1").await;
    // The publisher's next request is handled once that notification ended.
    publish_namespace(&second, "APP/other").await;

    // Act
    watcher
        .publisher()
        .publish_namespace_cancel(
            ns("APP/room/cam1"),
            RequestErrorCode::Uninterested,
            "no longer interested".into(),
        )
        .await
        .unwrap();
    let announced = next_announcement(&watcher).await;

    // Assert
    assert_eq!(announced.track_namespace, ns("APP/room/cam1"));
}

#[tokio::test]
async fn a_refusal_followed_by_an_unsubscribe_announces_nothing() {
    // Arrange: the watcher refuses the only publication
    let relay = spawn_relay_with_verifier(app_token(Some(""), Some(""))).await;
    let watcher = connect_draft14_client(&relay).await;
    let publisher = connect_draft14_client(&relay).await;
    subscribe_namespace(&watcher, "APP/room").await;
    publish_namespace(&publisher, "APP/room/cam1").await;
    let offered = next_announcement(&watcher).await;
    relay.server.namespaces().steps.hold();
    refuse_and_wait(&relay, offered).await;
    wait_until_held(&relay, 1).await;

    // Act: it unsubscribes before the relay takes the next turn
    within(watcher.subscriber().unsubscribe_namespace(ns("APP/room")))
        .await
        .unwrap();
    release_step(&relay, |step| matches!(step, NamespaceStep::Reconcile(_))).await;
    release_step(&relay, |step| matches!(step, NamespaceStep::Deliver(_))).await;
    // A later request of the watcher's is announced to: nothing came before it.
    let subscribing = tokio::spawn(async move {
        subscribe_namespace(&watcher, "APP/other").await;
        watcher
    });
    release_step(&relay, |step| matches!(step, NamespaceStep::Reconcile(_))).await;
    let watcher = subscribing.await.unwrap();
    let publishing = tokio::spawn(async move {
        publish_namespace(&publisher, "APP/other/cam2").await;
        publisher
    });
    release_step(&relay, |step| matches!(step, NamespaceStep::Reconcile(_))).await;
    release_step(&relay, |step| matches!(step, NamespaceStep::Deliver(_))).await;
    let _publisher = publishing.await.unwrap();
    let next = next_announcement(&watcher).await;

    // Assert
    assert_eq!(next.track_namespace, ns("APP/other/cam2"));
}
