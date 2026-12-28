use std::sync::Arc;

use moqt::{namespace::NamespaceInterest, object::ContentExists};

use super::*;
use crate::modules::test_support::ns;
use crate::modules::{
    auth::verified_token::VerifiedToken,
    domain::request_key::UpstreamRequestKey,
    domain::session_peer::SessionPeer,
    namespace_registry::{
        announcement::{AnnouncementKind, Delivery},
        publish_namespace_response_task::PublishNamespaceResponseTask,
    },
    session::{Session, session_repository::NewSession},
    test_support::{
        mock_session::{
            RecordedControlMessages, recorded_session_answering_subscribe,
            recorded_session_delaying_publish_namespace, session_repository,
        },
        scripted_session::{ScriptedPeer, Sent},
    },
};

const NAMESPACE: &str = "room/alice";
const SUBSCRIBER: SessionId = SessionId::new(1);
const PUBLISHER: SessionId = SessionId::new(2);

type Sessions = Arc<tokio::sync::Mutex<SessionRepository>>;

fn registry_with_session(
    peer: SessionPeer,
    session: Box<dyn Session>,
) -> (Arc<NamespaceRegistry>, Sessions) {
    let (mut repository, _session_added_receiver) = session_repository();
    repository.add(NewSession {
        session_id: SUBSCRIBER,
        session,
        session_span: tracing::Span::none(),
        peer,
        verified_token: VerifiedToken::full_access(),
    });
    let registry = Arc::new(NamespaceRegistry::default());
    registry.state().publish(
        UpstreamRequestKey::new(PUBLISHER, 0),
        SessionPeer::Client,
        &ns(NAMESPACE),
    );
    (registry, Arc::new(tokio::sync::Mutex::new(repository)))
}

fn registry_with_subscriber(
    peer: SessionPeer,
) -> (Arc<NamespaceRegistry>, Sessions, RecordedControlMessages) {
    let (session, recorded) = recorded_session_answering_subscribe(|| ContentExists::False);
    let (registry, sessions) = registry_with_session(peer, session);
    (registry, sessions, recorded)
}

fn announcement(kind: AnnouncementKind) -> Announcement {
    Announcement {
        session_id: SUBSCRIBER,
        track_namespace: ns(NAMESPACE),
        kind,
    }
}

fn published_to_client() -> Announcement {
    announcement(AnnouncementKind::Published {
        subscriber_peer: SessionPeer::Client,
    })
}

fn publisher_withdrew_from_client() -> Announcement {
    announcement(AnnouncementKind::PublisherWithdrew {
        subscriber_peer: SessionPeer::Client,
        publisher: PUBLISHER,
        publisher_is_client: true,
    })
}

async fn let_tasks_run() {
    for _ in 0..10 {
        tokio::task::yield_now().await;
    }
}

#[tokio::test]
async fn a_relay_is_told_done_for_a_namespace_it_learned_from_the_route_registry() {
    // Arrange
    let (registry, sessions, recorded) = registry_with_subscriber(SessionPeer::Relay);

    // Act
    registry
        .deliver(
            &sessions,
            announcement(AnnouncementKind::WithdrawnFromRelay),
        )
        .await;

    // Assert
    assert_eq!(
        recorded.publish_namespace_dones(),
        vec![NAMESPACE.to_string()]
    );
}

#[tokio::test]
async fn a_client_is_not_told_done_for_a_namespace_never_announced_to_it() {
    // Arrange
    let (registry, sessions, recorded) = registry_with_subscriber(SessionPeer::Client);

    // Act
    registry
        .deliver(&sessions, publisher_withdrew_from_client())
        .await;

    // Assert
    assert!(recorded.publish_namespace_dones().is_empty());
}

#[tokio::test]
async fn a_client_is_told_done_for_a_namespace_announced_to_it() {
    // Arrange
    let (registry, sessions, recorded) = registry_with_subscriber(SessionPeer::Client);
    registry.deliver(&sessions, published_to_client()).await;

    // Act
    registry
        .deliver(&sessions, publisher_withdrew_from_client())
        .await;

    // Assert
    assert_eq!(
        recorded.publish_namespace_dones(),
        vec![NAMESPACE.to_string()]
    );
}

#[tokio::test]
async fn a_withdrawal_crossing_an_announcement_reaches_the_subscriber_after_it() {
    // Arrange: the PUBLISH_NAMESPACE is on its way to the subscriber
    let delay = Arc::new(tokio::sync::Semaphore::new(0));
    let (session, recorded) = recorded_session_delaying_publish_namespace(delay.clone());
    let (registry, sessions) = registry_with_session(SessionPeer::Client, session);
    let announcement = tokio::spawn({
        let (registry, sessions) = (registry.clone(), sessions.clone());
        async move { registry.deliver(&sessions, published_to_client()).await }
    });
    let_tasks_run().await;

    // Act
    let withdrawal = tokio::spawn({
        let (registry, sessions) = (registry.clone(), sessions.clone());
        async move {
            registry
                .deliver(&sessions, publisher_withdrew_from_client())
                .await
        }
    });
    let_tasks_run().await;
    delay.add_permits(1);
    announcement.await.unwrap();
    withdrawal.await.unwrap();

    // Assert
    assert_eq!(
        recorded.namespace_announcements(),
        vec![format!("publish {NAMESPACE}"), format!("done {NAMESPACE}")]
    );
}

#[tokio::test]
async fn a_withdrawal_no_longer_wanted_keeps_the_namespace_announced() {
    // Arrange
    let (registry, sessions, recorded) = registry_with_subscriber(SessionPeer::Client);
    registry.deliver(&sessions, published_to_client()).await;

    // Act: PUBLISHER still publishes the namespace
    let sent = registry
        .deliver(&sessions, announcement(AnnouncementKind::Unpublished))
        .await;
    registry.deliver(&sessions, published_to_client()).await;

    // Assert
    assert!(!sent);
    assert!(recorded.publish_namespace_dones().is_empty());
    assert_eq!(recorded.publish_namespaces(), vec![NAMESPACE.to_string()]);
}

#[tokio::test]
async fn a_namespace_no_subscription_covers_is_neither_sent_nor_recorded() {
    // Arrange
    let (new_session, peer) = ScriptedPeer::new_session(SUBSCRIBER);
    let (mut repository, _session_added_receiver) = session_repository();
    repository.add(new_session);
    let sessions = Arc::new(tokio::sync::Mutex::new(repository));
    let registry = Arc::new(NamespaceRegistry::default());
    registry.state().publish(
        UpstreamRequestKey::new(PUBLISHER, 0),
        SessionPeer::Client,
        &ns(NAMESPACE),
    );

    // Act
    registry.deliver(&sessions, published_to_client()).await;
    let uncovered = peer.sent();
    peer.subscribe_namespace("room", NamespaceInterest::Namespaces);
    registry.deliver(&sessions, published_to_client()).await;

    // Assert: draft-18 §10.18
    assert!(uncovered.is_empty());
    assert_eq!(
        peer.sent(),
        vec![Sent::PublishNamespace(NAMESPACE.to_string())]
    );
}

#[tokio::test]
async fn a_client_that_never_answers_an_announcement_is_told_when_the_namespace_ends() {
    // Arrange: the relay recorded a PUBLISH_NAMESPACE that awaits its response
    let (registry, sessions, recorded) = registry_with_subscriber(SessionPeer::Client);
    let Ok(Delivery::SubscribedNamespace(announcement_id)) =
        registry.state().decide(&published_to_client())
    else {
        panic!("expected the namespace to be announced");
    };

    // Act: the response times out, and the publisher then withdraws
    let _response_task = PublishNamespaceResponseTask::run(
        registry.clone(),
        sessions.clone(),
        SUBSCRIBER,
        ns(NAMESPACE),
        announcement_id,
        Box::pin(async { Err(moqt::RequestFailure::Timeout) }),
    );
    let_tasks_run().await;
    registry
        .deliver(&sessions, publisher_withdrew_from_client())
        .await;

    // Assert: only a refusal or a cancel goes without a DONE (draft-14 §6.2)
    assert_eq!(recorded.publish_namespace_dones().len(), 1);
}

#[tokio::test]
async fn queued_announcements_and_withdrawals_reach_the_subscriber_in_order() {
    // Arrange: the subscriber takes nothing yet
    let delay = Arc::new(tokio::sync::Semaphore::new(0));
    let (session, recorded) = recorded_session_delaying_publish_namespace(delay.clone());
    let (registry, sessions) = registry_with_session(SessionPeer::Client, session);

    // Act
    for _ in 0..2 {
        registry.enqueue(&sessions, published_to_client()).await;
        // The one being sent no longer waits.
        let_tasks_run().await;
        registry
            .enqueue(&sessions, publisher_withdrew_from_client())
            .await;
    }
    delay.add_permits(2);
    registry
        .deliver(&sessions, publisher_withdrew_from_client())
        .await;

    // Assert
    let publish = format!("publish {NAMESPACE}");
    let done = format!("done {NAMESPACE}");
    assert_eq!(
        recorded.namespace_announcements(),
        [publish.clone(), done.clone(), publish, done]
    );
}

fn of_bob(announcement: Announcement) -> Announcement {
    Announcement {
        track_namespace: ns("room/bob"),
        ..announcement
    }
}

/// A subscriber that takes no PUBLISH_NAMESPACE until `delay` gets permits.
fn registry_with_delayed_sends() -> (
    Arc<NamespaceRegistry>,
    Sessions,
    RecordedControlMessages,
    Arc<tokio::sync::Semaphore>,
) {
    let delay = Arc::new(tokio::sync::Semaphore::new(0));
    let (session, recorded) = recorded_session_delaying_publish_namespace(delay.clone());
    let (registry, sessions) = registry_with_session(SessionPeer::Client, session);
    registry.state().publish(
        UpstreamRequestKey::new(PUBLISHER, 1),
        SessionPeer::Client,
        &ns("room/bob"),
    );
    (registry, sessions, recorded, delay)
}

#[tokio::test]
async fn an_announcement_withdrawn_and_announced_again_while_waiting_ends_announced() {
    // Arrange: the PUBLISH_NAMESPACE of another namespace holds the queue
    let (registry, sessions, recorded, delay) = registry_with_delayed_sends();
    registry
        .enqueue(&sessions, of_bob(published_to_client()))
        .await;
    let_tasks_run().await;

    // Act: announce, withdraw, announce again, all behind the blocked send
    registry.enqueue(&sessions, published_to_client()).await;
    registry
        .state()
        .unpublish(PUBLISHER, Some(0), &ns(NAMESPACE));
    registry
        .enqueue_followed_by(
            &sessions,
            publisher_withdrew_from_client(),
            announcement(AnnouncementKind::StillPublishedBy {
                publisher: PUBLISHER,
            }),
        )
        .await;
    registry.state().publish(
        UpstreamRequestKey::new(PUBLISHER, 2),
        SessionPeer::Client,
        &ns(NAMESPACE),
    );
    registry.enqueue(&sessions, published_to_client()).await;
    delay.add_permits(tokio::sync::Semaphore::MAX_PERMITS);
    registry.flush_announcements().await;

    // Assert
    let last = recorded
        .namespace_announcements()
        .into_iter()
        .rfind(|sent| sent.ends_with(NAMESPACE));
    assert_eq!(last, Some(format!("publish {NAMESPACE}")));
}

#[tokio::test]
async fn a_namespace_published_anew_after_a_cancel_is_announced_again() {
    // Arrange: an announced namespace, with a second announcement of it waiting
    let (registry, sessions, recorded, delay) = registry_with_delayed_sends();
    delay.add_permits(1);
    registry.deliver(&sessions, published_to_client()).await;
    registry
        .enqueue(&sessions, of_bob(published_to_client()))
        .await;
    let_tasks_run().await;
    registry.enqueue(&sessions, published_to_client()).await;

    // Act: the cancel is queued behind it, then the namespace is published anew
    let cancel = tokio::spawn({
        let (registry, sessions) = (registry.clone(), sessions.clone());
        async move {
            registry
                .decline(&sessions, SUBSCRIBER, &ns(NAMESPACE), None)
                .await
        }
    });
    let_tasks_run().await;
    registry.state().publish(
        UpstreamRequestKey::new(PUBLISHER, 2),
        SessionPeer::Client,
        &ns(NAMESPACE),
    );
    registry.enqueue(&sessions, published_to_client()).await;
    delay.add_permits(tokio::sync::Semaphore::MAX_PERMITS - 1);
    cancel.await.unwrap();
    registry.flush_announcements().await;

    // Assert: draft-14 §6.2
    let announced = recorded
        .publish_namespaces()
        .iter()
        .filter(|sent| *sent == NAMESPACE)
        .count();
    assert_eq!(announced, 2);
}

#[tokio::test]
async fn a_cancel_does_not_decline_an_announcement_sent_after_it_arrived() {
    // Arrange: the namespace was announced and withdrawn, and its next
    // announcement waits
    let (registry, sessions, recorded, delay) = registry_with_delayed_sends();
    delay.add_permits(1);
    registry.deliver(&sessions, published_to_client()).await;
    registry
        .state()
        .unpublish(PUBLISHER, Some(0), &ns(NAMESPACE));
    registry
        .deliver(&sessions, publisher_withdrew_from_client())
        .await;
    registry
        .enqueue(&sessions, of_bob(published_to_client()))
        .await;
    let_tasks_run().await;
    registry.state().publish(
        UpstreamRequestKey::new(PUBLISHER, 2),
        SessionPeer::Client,
        &ns(NAMESPACE),
    );
    registry.enqueue(&sessions, published_to_client()).await;

    // Act: the cancel of the first announcement crossed its withdrawal
    let cancel = tokio::spawn({
        let (registry, sessions) = (registry.clone(), sessions.clone());
        async move {
            registry
                .decline(&sessions, SUBSCRIBER, &ns(NAMESPACE), None)
                .await
        }
    });
    let_tasks_run().await;
    delay.add_permits(tokio::sync::Semaphore::MAX_PERMITS - 1);
    cancel.await.unwrap();
    registry.flush_announcements().await;
    registry
        .state()
        .unpublish(PUBLISHER, Some(2), &ns(NAMESPACE));
    registry
        .deliver(&sessions, publisher_withdrew_from_client())
        .await;

    // Assert: the second announcement still gets its DONE (draft-14 §6.2)
    let sent = recorded
        .namespace_announcements()
        .into_iter()
        .filter(|sent| sent.ends_with(NAMESPACE))
        .collect::<Vec<_>>();
    let (publish, done) = (format!("publish {NAMESPACE}"), format!("done {NAMESPACE}"));
    assert_eq!(sent, [publish.clone(), done.clone(), publish, done]);
}
