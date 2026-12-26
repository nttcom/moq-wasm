//! A relay this relay dialed is the one draft-18 peer it sends
//! PUBLISH_NAMESPACE to, so the one that can refuse or cancel it
//! (draft-18 §6.2). Here that relay also subscribes to the namespace on the
//! same session, which is where the refused namespace is offered next.

use std::sync::Arc;

use moqt::{RequestErrorCode, Session, SessionEvent, namespace::NamespaceInterest};

use crate::modules::{
    auth::test_support::{RunningRelay, app_token, connect_client, spawn_relay_dialing},
    test_support::{
        dialed_relay::DialedRelay,
        in_memory_route_registry::InMemoryRouteRegistry,
        ns,
        relay_clients::{next_event, publish_namespace},
        within,
    },
};

const CAM1: &str = "APP/room/cam1";
const CAM2: &str = "APP/room/cam2";

struct Announced {
    _relay: RunningRelay,
    dialed: Session,
    publisher: Session,
    offer: moqt::namespace::PublishNamespaceHandler,
}

/// A client publishes `CAM1`, the relay sends PUBLISH_NAMESPACE to the relay
/// it dialed, and that relay then subscribes to `APP/room`.
async fn announced_to_a_dialed_relay() -> Announced {
    let dialed_relay = DialedRelay::listen();
    let relay = spawn_relay_dialing(
        app_token(Some(""), Some("")),
        Arc::new(InMemoryRouteRegistry::with_namespace_subscriber_relay_at(
            "127.0.0.1",
            dialed_relay.port(),
        )),
    );
    let publisher = connect_client(&relay).await;
    publish_namespace(&publisher, CAM1).await;
    let dialed = dialed_relay.accept().await;
    let SessionEvent::PublishNamespace(offer) = next_event(&dialed).await else {
        panic!("expected PUBLISH_NAMESPACE");
    };
    subscribe_namespaces(&dialed, "APP/room").await;
    // The relay handles one request of a session at a time, so the first
    // SUBSCRIBE_NAMESPACE announced what it had to before this one is answered.
    subscribe_namespaces(&dialed, "APP/none").await;
    Announced {
        _relay: relay,
        dialed,
        publisher,
        offer,
    }
}

async fn subscribe_namespaces(session: &Session, prefix: &str) {
    within(
        session
            .subscriber()
            .subscribe_namespace(ns(prefix), NamespaceInterest::Namespaces),
    )
    .await
    .unwrap();
}

async fn expect_announced(session: &Session, namespace: &str) {
    let event = next_event(session).await;
    assert!(
        matches!(&event, SessionEvent::PublishNamespace(announced) if announced.track_namespace == ns(namespace)),
        "the relay sent {event:?} instead of announcing {namespace}"
    );
}

/// A second client publishes `CAM1` too. Its next announcement reaching the
/// dialed relay shows the relay is done with that publication.
async fn published_again(announced: &Announced) -> Session {
    let second = connect_client(&announced._relay).await;
    publish_namespace(&second, CAM1).await;
    publish_namespace(&second, "APP/other").await;
    expect_announced(&announced.dialed, "APP/other").await;
    second
}

async fn refuse(offer: moqt::namespace::PublishNamespaceHandler) {
    within(offer.error(RequestErrorCode::Uninterested, "not interested".to_string()))
        .await
        .unwrap();
}

async fn cancel(dialed: &Session, offer: moqt::namespace::PublishNamespaceHandler) {
    within(offer.ok()).await.unwrap();
    within(
        dialed
            .publisher()
            .publish_namespace_cancel(offer.track_namespace.clone()),
    )
    .await
    .unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_publication_made_while_a_refusal_is_on_its_way_is_announced() {
    // Arrange
    let announced = announced_to_a_dialed_relay().await;
    let _second = published_again(&announced).await;

    // Act
    refuse(announced.offer).await;

    // Assert
    expect_announced(&announced.dialed, CAM1).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_cancel_announces_what_was_published_while_the_announcement_stood() {
    // Arrange
    let announced = announced_to_a_dialed_relay().await;
    within(announced.offer.ok()).await.unwrap();
    let _second = published_again(&announced).await;

    // Act
    within(
        announced
            .dialed
            .publisher()
            .publish_namespace_cancel(ns(CAM1)),
    )
    .await
    .unwrap();

    // Assert
    expect_announced(&announced.dialed, CAM1).await;
}

/// The refused or cancelled PUBLISH_NAMESPACE is followed by the offer on the
/// subscription, whose withdrawal is the only one: no PUBLISH_NAMESPACE_DONE
/// comes before the next announcement.
async fn expect_one_withdrawal(dialed: &Session, publisher: &Session) {
    expect_announced(dialed, CAM1).await;
    within(publisher.publisher().publish_namespace_done(ns(CAM1)))
        .await
        .unwrap();
    publish_namespace(publisher, CAM2).await;
    let event = next_event(dialed).await;
    assert!(
        matches!(&event, SessionEvent::PublishNamespaceDone(done) if done.track_namespace == ns(CAM1)),
        "the relay sent {event:?} instead of the withdrawal"
    );
    expect_announced(dialed, CAM2).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn no_publish_namespace_done_follows_the_subscribers_refusal_of_publish_namespace() {
    // Arrange
    let announced = announced_to_a_dialed_relay().await;

    // Act
    refuse(announced.offer).await;

    // Assert
    expect_one_withdrawal(&announced.dialed, &announced.publisher).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn no_publish_namespace_done_follows_the_subscribers_publish_namespace_cancel() {
    // Arrange
    let announced = announced_to_a_dialed_relay().await;

    // Act
    cancel(&announced.dialed, announced.offer).await;

    // Assert
    expect_one_withdrawal(&announced.dialed, &announced.publisher).await;
}
