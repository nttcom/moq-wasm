//! Checks which publishers wake a SUBSCRIBE held for one (draft-18
//! §10.2.6), and how long the hold is registered.

use crate::modules::test_support::ns;
use std::sync::Arc;

use crate::modules::{
    directory::{InMemoryLocalPubSubDirectory, RendezvousWaiter},
    domain::{session_peer::SessionPeer, track_key::TrackKey},
};

/// Whether `waiter` was woken, without waiting.
async fn woken(waiter: &RendezvousWaiter) -> bool {
    let wake = waiter.wake();
    tokio::select! {
        biased;
        _ = wake.publisher_appeared() => true,
        _ = tokio::task::yield_now() => false,
    }
}

/// Holds a client's SUBSCRIBE of `ns/track` for `session_id`.
fn hold(table: &Arc<InMemoryLocalPubSubDirectory>, session_id: u64) -> RendezvousWaiter {
    table.register_rendezvous_waiter(
        session_id,
        10,
        TrackKey::new(ns("ns"), "track"),
        SessionPeer::Client,
    )
}

#[tokio::test]
async fn a_dropped_waiter_is_no_longer_watched() {
    // Arrange
    let table = Arc::new(InMemoryLocalPubSubDirectory::new());
    let waiter = hold(&table, 1);

    // Act
    drop(waiter);

    // Assert
    assert!(table.watched_namespaces().is_empty());
}

#[tokio::test]
async fn a_publish_namespace_of_the_track_namespace_wakes_its_waiter() {
    // Arrange
    let table = Arc::new(InMemoryLocalPubSubDirectory::new());
    let waiter = hold(&table, 1);

    // Act
    table.note_publisher_appeared(&ns("ns"), None);

    // Assert
    assert!(woken(&waiter).await);
}

#[tokio::test]
async fn a_publish_namespace_of_a_prefix_of_the_track_namespace_wakes_its_waiter() {
    // Arrange
    let table = Arc::new(InMemoryLocalPubSubDirectory::new());
    let waiter = table.register_rendezvous_waiter(
        1,
        10,
        TrackKey::new(ns("room/member"), "track"),
        SessionPeer::Client,
    );

    // Act
    table.note_publisher_appeared(&ns("room"), None);

    // Assert: draft-18 §9.5
    assert!(woken(&waiter).await);
}

#[tokio::test]
async fn a_publish_namespace_of_another_namespace_leaves_the_waiter_asleep() {
    // Arrange
    let table = Arc::new(InMemoryLocalPubSubDirectory::new());
    let waiter = hold(&table, 1);

    // Act
    table.note_publisher_appeared(&ns("other"), None);

    // Assert
    assert!(!woken(&waiter).await);
}

#[tokio::test]
async fn a_client_waiter_makes_its_namespace_watched() {
    // Arrange
    let table = Arc::new(InMemoryLocalPubSubDirectory::new());

    // Act
    let _waiter = hold(&table, 1);
    let _relay_waiter = table.register_rendezvous_waiter(
        2,
        10,
        TrackKey::new(ns("relay-ns"), "track"),
        SessionPeer::Relay,
    );

    // Assert: only a client's wait is announced to other relays
    assert_eq!(table.watched_namespaces(), [ns("ns")].into());
}
