use moqt::namespace::NamespaceInterest;

use super::*;
use crate::modules::test_support::directory_fixtures::{
    client_subscription, namespaces_and_tracks,
};

mod model_equivalence;

fn subscribe(
    state: &mut NamespaceState,
    session_id: SessionId,
    track_namespace_prefix: &str,
    subscription: NamespaceSubscription,
) {
    assert!(state.subscribe(session_id, track_namespace_prefix, subscription));
}

#[test]
fn a_namespace_is_published_by_a_client_only_while_a_client_session_publishes_it() {
    // Arrange
    let mut state = NamespaceState::default();
    state.publish(1, SessionPeer::Client, 0, "ns");
    state.publish(2, SessionPeer::Relay, 0, "ns");

    // Act
    state.unpublish(1, None, "ns");

    // Assert
    assert!(!state.has_client_publisher("ns"));
    assert!(state.has_publishers("ns"));
}

#[test]
fn a_namespace_prefix_matches_whole_fields_only() {
    // Arrange
    let mut state = NamespaceState::default();
    subscribe(
        &mut state,
        1,
        "room",
        namespaces_and_tracks(SessionPeer::Client),
    );
    state.publish(2, SessionPeer::Client, 0, "room1/member");
    state.publish(3, SessionPeer::Client, 0, "room/member");

    // Act
    let subscribers = state.subscribers("room1/member", NamespaceInterest::NamespacesAndTracks);
    let matching = state.published_under("room");

    // Assert
    assert!(subscribers.is_empty());
    assert_eq!(matching, ["room/member"]);
}

#[test]
fn namespace_subscribers_are_found_by_what_they_ask_for() {
    // Arrange
    let mut state = NamespaceState::default();
    subscribe(
        &mut state,
        1,
        "room",
        client_subscription(NamespaceInterest::Namespaces),
    );
    subscribe(
        &mut state,
        2,
        "room",
        client_subscription(NamespaceInterest::Tracks),
    );
    subscribe(
        &mut state,
        3,
        "room",
        namespaces_and_tracks(SessionPeer::Client),
    );

    // Act
    let namespaces = state.subscribers("room/alice", NamespaceInterest::Namespaces);
    let tracks = state.subscribers("room/alice", NamespaceInterest::Tracks);

    // Assert
    assert_eq!(
        namespaces.into_keys().collect::<BTreeSet<_>>(),
        [1, 3].into()
    );
    assert_eq!(tracks.into_keys().collect::<BTreeSet<_>>(), [2, 3].into());
}

#[test]
fn a_session_ends_its_namespace_and_track_subscriptions_apart() {
    // Arrange
    let mut state = NamespaceState::default();
    for interest in [NamespaceInterest::Namespaces, NamespaceInterest::Tracks] {
        subscribe(&mut state, 1, "room", client_subscription(interest));
    }

    // Act
    let no_clients_remain = state.unsubscribe(1, "room", NamespaceInterest::Tracks);

    // Assert
    assert!(!no_clients_remain);
    assert!(
        state
            .subscribers("room/alice", NamespaceInterest::Tracks)
            .is_empty()
    );
    assert!(
        state
            .subscribers("room/alice", NamespaceInterest::Namespaces)
            .contains_key(&1)
    );
}

#[test]
fn a_namespace_subscription_overlaps_the_prefixes_of_its_session_on_either_side() {
    // Arrange
    let mut state = NamespaceState::default();
    subscribe(
        &mut state,
        1,
        "room/alice",
        namespaces_and_tracks(SessionPeer::Client),
    );
    let overlaps = |session_id, prefix| {
        state.overlaps(
            session_id,
            prefix,
            NamespaceInterest::NamespacesAndTracks,
            None,
        )
    };

    // Act / Assert: draft-14 §9.28
    assert!(overlaps(1, "room"));
    assert!(overlaps(1, "room/alice"));
    assert!(overlaps(1, "room/alice/camera"));
    assert!(overlaps(1, ""));
    assert!(!overlaps(1, "room/bob"));
    assert!(!overlaps(1, "room/alice2"));
    assert!(!overlaps(2, "room"));
}

#[test]
fn a_tuple_suffix_of_a_held_prefix_does_not_overlap_it() {
    // Arrange
    let mut state = NamespaceState::default();
    subscribe(
        &mut state,
        1,
        "room/alice",
        namespaces_and_tracks(SessionPeer::Client),
    );

    // Act
    let overlaps = state.overlaps(1, "alice", NamespaceInterest::NamespacesAndTracks, None);

    // Assert: draft-14 §9.28 compares prefixes from the first tuple field
    assert!(!overlaps);
}

#[test]
fn subscribe_namespace_and_subscribe_tracks_overlap_only_their_own_kind() {
    // Arrange
    let mut state = NamespaceState::default();
    subscribe(
        &mut state,
        1,
        "room",
        client_subscription(NamespaceInterest::Namespaces),
    );
    let overlaps = |prefix, interest| state.overlaps(1, prefix, interest, None);

    // Act / Assert: draft-18 §10.18 / §10.19
    assert!(!overlaps("room", NamespaceInterest::Tracks));
    assert!(overlaps("room/alice", NamespaceInterest::Namespaces));
    assert!(overlaps("room", NamespaceInterest::NamespacesAndTracks));
}

#[test]
fn only_a_client_subscription_of_the_prefix_makes_a_client_subscriber() {
    // Arrange: a relay subscribes to the prefix and a client to a longer one
    let mut state = NamespaceState::default();
    subscribe(
        &mut state,
        1,
        "room",
        namespaces_and_tracks(SessionPeer::Relay),
    );
    subscribe(
        &mut state,
        2,
        "room/a",
        namespaces_and_tracks(SessionPeer::Client),
    );
    let before = state.has_client_subscriber("room");

    // Act
    subscribe(
        &mut state,
        3,
        "room",
        namespaces_and_tracks(SessionPeer::Client),
    );

    // Assert
    assert!(!before);
    assert!(state.has_client_subscriber("room"));
}

#[test]
fn unsubscribe_reports_when_last_client_leaves() {
    // Arrange: Register two client subscribers for the same namespace prefix.
    let mut state = NamespaceState::default();
    subscribe(
        &mut state,
        1,
        "room",
        namespaces_and_tracks(SessionPeer::Client),
    );
    subscribe(
        &mut state,
        2,
        "room",
        namespaces_and_tracks(SessionPeer::Client),
    );

    // Act: Remove subscribers one by one.
    let still_has_clients = state.unsubscribe(1, "room", NamespaceInterest::NamespacesAndTracks);
    let clients_became_empty = state.unsubscribe(2, "room", NamespaceInterest::NamespacesAndTracks);

    // Assert: Only the final unsubscribe reports that no client remains.
    assert!(!still_has_clients);
    assert!(clients_became_empty);
    assert!(!state.subscriptions.contains_key("room"));
}

#[test]
fn unsubscribe_ignores_remaining_relay_subscribers() {
    // Arrange: Register a client subscriber alongside a relay subscriber.
    let mut state = NamespaceState::default();
    subscribe(
        &mut state,
        1,
        "room",
        namespaces_and_tracks(SessionPeer::Client),
    );
    subscribe(
        &mut state,
        2,
        "room",
        namespaces_and_tracks(SessionPeer::Relay),
    );

    // Act: Remove the final client subscriber while the relay subscriber remains.
    let clients_became_empty = state.unsubscribe(1, "room", NamespaceInterest::NamespacesAndTracks);

    // Assert: The client-origin route can be cleaned up independently of relay subscribers.
    assert!(clients_became_empty);
    let room_subscribers = state.subscribers("room/member", NamespaceInterest::NamespacesAndTracks);
    assert!(room_subscribers.contains_key(&2));
    assert!(!room_subscribers.contains_key(&1));
}

#[test]
fn namespace_subscribers_match_the_prefix_field_by_field() {
    // Arrange
    let mut state = NamespaceState::default();
    subscribe(
        &mut state,
        1,
        "APP/site1",
        namespaces_and_tracks(SessionPeer::Client),
    );
    let subscribers = |track_namespace| {
        state.subscribers(track_namespace, NamespaceInterest::NamespacesAndTracks)
    };

    // Act
    let same_field = subscribers("APP/site1/cam1");
    let longer_field = subscribers("APP/site10");
    let under_longer_field = subscribers("APP/site10/cam1");

    // Assert
    assert!(same_field.contains_key(&1));
    assert!(longer_field.is_empty());
    assert!(under_longer_field.is_empty());
}

#[test]
fn remove_session_reports_empty_client_prefix_even_when_relay_subscriber_remains() {
    // Arrange: Register one client-origin subscriber and one relay-origin subscriber.
    let mut state = NamespaceState::default();
    subscribe(
        &mut state,
        1,
        "room",
        namespaces_and_tracks(SessionPeer::Client),
    );
    subscribe(
        &mut state,
        2,
        "room",
        namespaces_and_tracks(SessionPeer::Relay),
    );

    // Act: Disconnect the client-origin subscriber.
    let removed = state.remove_session(1);

    // Assert: Redis cleanup is requested while the relay subscriber stays registered locally.
    assert_eq!(removed.client_prefixes, vec!["room".to_string()]);
    let room_subscribers = state.subscribers("room/member", NamespaceInterest::NamespacesAndTracks);
    assert!(room_subscribers.contains_key(&2));
    assert!(!room_subscribers.contains_key(&1));
}

#[test]
fn remove_session_does_not_report_relay_only_prefixes() {
    // Arrange: Register only relay-origin subscribers for the prefix.
    let mut state = NamespaceState::default();
    subscribe(
        &mut state,
        1,
        "room",
        namespaces_and_tracks(SessionPeer::Relay),
    );
    subscribe(
        &mut state,
        2,
        "room",
        namespaces_and_tracks(SessionPeer::Relay),
    );

    // Act: Disconnect one relay subscriber.
    let removed = state.remove_session(1);

    // Assert: No Redis cleanup is requested because no client ever owned the route.
    assert!(removed.client_prefixes.is_empty());
    let room_subscribers = state.subscribers("room/member", NamespaceInterest::NamespacesAndTracks);
    assert!(room_subscribers.contains_key(&2));
}

#[test]
fn remove_session_reports_publish_namespace_when_last_client_publisher_leaves() {
    // Arrange: Register one client-origin publisher and one relay-origin publisher.
    let mut state = NamespaceState::default();
    state.publish(1, SessionPeer::Client, 0, "room/member");
    state.publish(2, SessionPeer::Relay, 0, "room/member");

    // Act: Disconnect the client-origin publisher.
    let removed = state.remove_session(1);

    // Assert: Redis cleanup is requested while the relay publisher stays registered locally.
    assert_eq!(removed.publications, vec!["room/member".to_string()]);
    assert!(
        state
            .publications
            .get("room/member")
            .is_some_and(|publishers| publishers.contains_key(&(2, 0)))
    );
}

#[test]
fn remove_session_reports_a_relay_namespace_when_its_last_publisher_leaves() {
    // Arrange
    let mut state = NamespaceState::default();
    state.publish(1, SessionPeer::Relay, 0, "room/member");
    state.publish(2, SessionPeer::Relay, 0, "room/member");

    // Act
    let first = state.remove_session(1);
    let last = state.remove_session(2);

    // Assert
    assert!(first.publications.is_empty());
    assert_eq!(last.publications, ["room/member"]);
}

#[test]
fn purge_relay_publications_drops_uncovered_relay_entries() {
    // Arrange: A relay-origin namespace learned over an inter-relay session,
    // alongside a local client publisher in another namespace.
    let mut state = NamespaceState::default();
    state.publish(10, SessionPeer::Relay, 0, "research/ghost");
    state.publish(1, SessionPeer::Client, 0, "research/local");

    // Act: The last client subscriber for the prefix is gone.
    state.purge_relay_publications("research");

    // Assert: The relay-origin ghost is dropped, the client publisher stays.
    assert!(!state.publications.contains_key("research/ghost"));
    assert!(state.publications.contains_key("research/local"));
}

#[test]
fn purge_relay_publications_keeps_entries_covered_by_client_prefix() {
    // Arrange: A relay-origin namespace still watched via another client prefix.
    let mut state = NamespaceState::default();
    state.publish(10, SessionPeer::Relay, 0, "research/ghost");
    subscribe(
        &mut state,
        2,
        "research",
        namespaces_and_tracks(SessionPeer::Client),
    );

    // Act: Purge for the same prefix while the client subscriber remains.
    state.purge_relay_publications("research");

    // Assert: The covered namespace must not be purged.
    assert!(state.publications.contains_key("research/ghost"));
}

#[test]
fn unpublish_reports_when_last_client_leaves() {
    // Arrange: Register two client publishers for the same namespace.
    let mut state = NamespaceState::default();
    state.publish(1, SessionPeer::Client, 0, "room/member");
    state.publish(2, SessionPeer::Client, 0, "room/member");

    // Act: Remove publishers one by one.
    let first = state.unpublish(1, None, "room/member");
    let last = state.unpublish(2, None, "room/member");

    // Assert: Only the final withdrawal reports that no client remains.
    assert_eq!(first, PeerRemoval::ClientsRemain);
    assert_eq!(last, PeerRemoval::NoClientsRemain);
    assert!(!state.publications.contains_key("room/member"));
}

#[test]
fn unpublish_withdraws_only_the_named_request() {
    // Arrange: one session published the namespace twice
    let mut state = NamespaceState::default();
    state.publish(1, SessionPeer::Client, 0, "room/member");
    state.publish(1, SessionPeer::Client, 2, "room/member");

    // Act
    let earlier = state.unpublish(1, Some(0), "room/member");
    let later = state.unpublish(1, Some(2), "room/member");

    // Assert
    assert_eq!(earlier, PeerRemoval::ClientsRemain);
    assert_eq!(later, PeerRemoval::NoClientsRemain);
    assert!(!state.publications.contains_key("room/member"));
}

#[test]
fn unpublish_without_a_request_withdraws_all_of_the_sessions() {
    // Arrange
    let mut state = NamespaceState::default();
    state.publish(1, SessionPeer::Client, 0, "room/member");
    state.publish(1, SessionPeer::Client, 2, "room/member");

    // Act
    let removal = state.unpublish(1, None, "room/member");

    // Assert: draft-14's PUBLISH_NAMESPACE_DONE names only the namespace
    assert_eq!(removal, PeerRemoval::NoClientsRemain);
    assert!(!state.publications.contains_key("room/member"));
}

#[test]
fn unpublish_reports_a_session_that_never_published_it() {
    // Arrange
    let mut state = NamespaceState::default();
    state.publish(1, SessionPeer::Relay, 0, "room/member");

    // Act
    let unknown_namespace = state.unpublish(2, None, "room/other");
    let other_publisher = state.unpublish(2, None, "room/member");

    // Assert: the relay publisher is left registered
    assert_eq!(unknown_namespace, PeerRemoval::NotRegistered);
    assert_eq!(other_publisher, PeerRemoval::NotRegistered);
    assert!(
        state
            .publications
            .get("room/member")
            .is_some_and(|publishers| publishers.contains_key(&(1, 0)))
    );
}

#[test]
fn unpublish_ignores_remaining_relay_publishers() {
    // Arrange: Register a client publisher alongside a relay publisher.
    let mut state = NamespaceState::default();
    state.publish(1, SessionPeer::Client, 0, "room/member");
    state.publish(2, SessionPeer::Relay, 0, "room/member");

    // Act: Withdraw the final client publisher while the relay publisher remains.
    let removal = state.unpublish(1, None, "room/member");

    // Assert: Route cleanup is allowed while the relay publisher stays registered.
    assert_eq!(removal, PeerRemoval::NoClientsRemain);
    assert!(
        state
            .publications
            .get("room/member")
            .is_some_and(|publishers| publishers.contains_key(&(2, 0)))
    );
}

#[test]
fn a_namespace_is_watched_by_a_clients_namespace_subscription_not_a_relays() {
    // Arrange
    let mut state = NamespaceState::default();
    subscribe(
        &mut state,
        1,
        "room",
        namespaces_and_tracks(SessionPeer::Relay),
    );
    subscribe(
        &mut state,
        2,
        "lobby",
        namespaces_and_tracks(SessionPeer::Client),
    );

    // Act / Assert
    assert!(!state.is_watched_by_client("room/member"));
    assert!(state.is_watched_by_client("lobby/member"));
}

#[test]
fn a_session_leaving_keeps_the_namespaces_and_prefixes_others_still_hold() {
    // Arrange
    let mut state = NamespaceState::default();
    state.publish(1, SessionPeer::Client, 0, "room/member");
    state.publish(2, SessionPeer::Client, 0, "room/member");
    subscribe(
        &mut state,
        1,
        "room",
        namespaces_and_tracks(SessionPeer::Relay),
    );
    subscribe(
        &mut state,
        2,
        "room",
        namespaces_and_tracks(SessionPeer::Relay),
    );
    subscribe(
        &mut state,
        1,
        "solo",
        namespaces_and_tracks(SessionPeer::Client),
    );

    // Act
    let removed = state.remove_session(1);

    // Assert: client publisher 2 still holds room/member, so its route stays
    assert_eq!(
        state.client_publishers_of("room/member"),
        BTreeSet::from([2])
    );
    let room_subscribers = state.subscribers("room/member", NamespaceInterest::NamespacesAndTracks);
    assert_eq!(room_subscribers.into_keys().collect::<Vec<_>>(), [2]);
    assert!(!state.subscriptions.contains_key("solo"));
    assert_eq!(removed.client_prefixes, ["solo"]);
    assert!(removed.publications.is_empty());
}

#[test]
fn the_client_publishers_of_a_namespace_include_those_of_its_leading_fields() {
    // Arrange
    let mut state = NamespaceState::default();
    state.publish(1, SessionPeer::Client, 0, "room");
    state.publish(2, SessionPeer::Client, 0, "room/member");
    state.publish(3, SessionPeer::Client, 0, "room/memberX");
    state.publish(4, SessionPeer::Client, 0, "room/member/cam");
    state.publish(5, SessionPeer::Relay, 0, "room/member");

    // Act
    let publishers = state.client_publishers_of("room/member");

    // Assert: draft-18 §9.5 matches whole leading fields, not longer namespaces; relays are found in the route registry
    assert_eq!(publishers, BTreeSet::from([1, 2]));
}

#[test]
fn published_namespaces_match_the_prefix_field_by_field() {
    // Arrange
    let mut state = NamespaceState::default();
    for track_namespace in ["APP/site1/cam1", "APP/site10", "APP/site10/cam1"] {
        state.publish(1, SessionPeer::Client, 0, track_namespace);
    }

    // Act
    let matching = state.published_under("APP/site1");

    // Assert
    assert_eq!(matching, ["APP/site1/cam1"]);
}

#[test]
fn namespaces_forgotten_under_a_prefix_can_be_announced_again() {
    // Arrange
    let mut state = NamespaceState::default();
    for track_namespace in ["room/alice", "lobby/bob", "rooms/carol"] {
        state.record_announced(7, track_namespace).unwrap();
    }

    // Act
    state.forget_announced(7, "room", None);

    // Assert: `rooms` is another field, not under `room`
    assert_eq!(state.record_announced(7, "room/alice"), Ok(()));
    assert_eq!(
        state.record_announced(7, "lobby/bob"),
        Err(Skipped::AlreadyAnnounced)
    );
    assert_eq!(
        state.record_announced(7, "rooms/carol"),
        Err(Skipped::AlreadyAnnounced)
    );
}
