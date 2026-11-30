//! Checks when a SUBSCRIBE held for a publisher stops waiting (draft-18
//! §10.2.6).

use std::sync::Arc;

use crate::modules::{
    directory::{InMemoryLocalPubSubDirectory, RendezvousEvent, RendezvousWaiter},
    domain::{session_peer::SessionPeer, track_key::TrackKey},
};

/// Returns the event `waiter` already has, or `None` without waiting.
async fn pending_event(waiter: &mut RendezvousWaiter) -> Option<RendezvousEvent> {
    tokio::select! {
        biased;
        event = waiter.next_event() => Some(event),
        _ = tokio::task::yield_now() => None,
    }
}

async fn cancelled(waiter: &mut RendezvousWaiter) -> bool {
    matches!(
        pending_event(waiter).await,
        Some(RendezvousEvent::Cancelled)
    )
}

async fn woken(waiter: &mut RendezvousWaiter) -> bool {
    matches!(
        pending_event(waiter).await,
        Some(RendezvousEvent::PublisherAppeared)
    )
}

/// Holds a client's SUBSCRIBE of `ns/track` for `session_id`.
fn hold(table: &Arc<InMemoryLocalPubSubDirectory>, session_id: u64) -> RendezvousWaiter {
    table.register_rendezvous_waiter(
        session_id,
        10,
        TrackKey::new("ns", "track"),
        SessionPeer::Client,
    )
}

#[tokio::test]
async fn a_session_leaving_cancels_only_its_own_waiter() {
    // Arrange
    let table = Arc::new(InMemoryLocalPubSubDirectory::new());
    let mut leaving = hold(&table, 1);
    let mut staying = hold(&table, 2);

    // Act
    table.remove_session(1);

    // Assert
    assert!(cancelled(&mut leaving).await);
    assert!(!cancelled(&mut staying).await);
}

#[tokio::test]
async fn cancelling_a_waiter_unregisters_it() {
    // Arrange
    let table = Arc::new(InMemoryLocalPubSubDirectory::new());
    let _waiter = hold(&table, 1);

    // Act
    let cancelled = table.cancel_rendezvous_waiter(1, 10);

    // Assert
    assert!(cancelled);
    assert!(!table.cancel_rendezvous_waiter(1, 10));
}

#[tokio::test]
async fn a_dropped_waiter_leaves_nothing_to_cancel() {
    // Arrange
    let table = Arc::new(InMemoryLocalPubSubDirectory::new());
    let waiter = hold(&table, 1);

    // Act
    drop(waiter);

    // Assert
    assert!(!table.cancel_rendezvous_waiter(1, 10));
}

#[tokio::test]
async fn a_publish_namespace_of_the_track_namespace_wakes_its_waiter() {
    // Arrange
    let table = Arc::new(InMemoryLocalPubSubDirectory::new());
    let mut waiter = hold(&table, 1);

    // Act
    table.register_publish_namespace(2, 0, "ns".to_string(), SessionPeer::Relay);

    // Assert
    assert!(woken(&mut waiter).await);
}

#[tokio::test]
async fn a_publish_namespace_of_a_prefix_of_the_track_namespace_wakes_its_waiter() {
    // Arrange
    let table = Arc::new(InMemoryLocalPubSubDirectory::new());
    let mut waiter = table.register_rendezvous_waiter(
        1,
        10,
        TrackKey::new("room/member", "track"),
        SessionPeer::Client,
    );

    // Act
    table.register_publish_namespace(2, 0, "room".to_string(), SessionPeer::Client);

    // Assert: draft-18 §9.5
    assert!(woken(&mut waiter).await);
}

#[tokio::test]
async fn a_publish_namespace_of_another_namespace_leaves_the_waiter_asleep() {
    // Arrange
    let table = Arc::new(InMemoryLocalPubSubDirectory::new());
    let mut waiter = hold(&table, 1);

    // Act
    table.register_publish_namespace(2, 0, "other".to_string(), SessionPeer::Client);

    // Assert
    assert!(!woken(&mut waiter).await);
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
        TrackKey::new("relay-ns", "track"),
        SessionPeer::Relay,
    );

    // Assert: only a client's wait is announced to other relays
    assert_eq!(table.watched_namespaces(), ["ns".to_string()].into());
}
