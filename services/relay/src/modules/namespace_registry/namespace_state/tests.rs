use moqt::namespace::NamespaceInterest;

use super::*;
use crate::modules::domain::request_key::UpstreamRequestKey;
use crate::modules::test_support::directory_fixtures::{
    client_subscription, namespaces_and_tracks,
};
use crate::modules::test_support::ns;

mod model_equivalence;

fn subscribe(
    state: &mut NamespaceState,
    session_id: SessionId,
    track_namespace_prefix: &TrackNamespace,
    subscription: NamespaceSubscription,
) {
    assert!(state.subscribe(session_id, track_namespace_prefix, subscription));
}

/// Declines whatever the session has been told of, as a cancel does.
fn cancel(
    state: &mut NamespaceState,
    session_id: SessionId,
    track_namespace: &TrackNamespace,
) -> Option<Announcement> {
    let current = state.current_announcement(session_id, track_namespace)?;
    state.decline(session_id, track_namespace, current)
}

#[test]
fn a_namespace_is_published_by_a_client_only_while_a_client_session_publishes_it() {
    // Arrange
    let mut state = NamespaceState::default();
    state.publish(
        UpstreamRequestKey::new(SessionId::new(1), 0),
        SessionPeer::Client,
        &ns("ns"),
    );
    state.publish(
        UpstreamRequestKey::new(SessionId::new(2), 0),
        SessionPeer::Relay,
        &ns("ns"),
    );

    // Act
    state.unpublish(SessionId::new(1), None, &ns("ns"));

    // Assert
    assert!(!state.has_client_publisher(&ns("ns")));
    assert!(state.has_publishers(&ns("ns")));
}

#[test]
fn a_namespace_prefix_matches_whole_fields_only() {
    // Arrange
    let mut state = NamespaceState::default();
    subscribe(
        &mut state,
        SessionId::new(1),
        &ns("room"),
        namespaces_and_tracks(SessionPeer::Client),
    );
    state.publish(
        UpstreamRequestKey::new(SessionId::new(2), 0),
        SessionPeer::Client,
        &ns("room1/member"),
    );
    state.publish(
        UpstreamRequestKey::new(SessionId::new(3), 0),
        SessionPeer::Client,
        &ns("room/member"),
    );

    // Act
    let subscribers =
        state.subscribers(&ns("room1/member"), NamespaceInterest::NamespacesAndTracks);
    let matching = state.published_under(&ns("room"));

    // Assert
    assert!(subscribers.is_empty());
    assert_eq!(matching, [ns("room/member")]);
}

#[test]
fn namespace_subscribers_are_found_by_what_they_ask_for() {
    // Arrange
    let mut state = NamespaceState::default();
    subscribe(
        &mut state,
        SessionId::new(1),
        &ns("room"),
        client_subscription(NamespaceInterest::Namespaces),
    );
    subscribe(
        &mut state,
        SessionId::new(2),
        &ns("room"),
        client_subscription(NamespaceInterest::Tracks),
    );
    subscribe(
        &mut state,
        SessionId::new(3),
        &ns("room"),
        namespaces_and_tracks(SessionPeer::Client),
    );

    // Act
    let namespaces = state.subscribers(&ns("room/alice"), NamespaceInterest::Namespaces);
    let tracks = state.subscribers(&ns("room/alice"), NamespaceInterest::Tracks);

    // Assert
    assert_eq!(
        namespaces.into_keys().collect::<BTreeSet<_>>(),
        [1, 3].map(SessionId::new).into()
    );
    assert_eq!(
        tracks.into_keys().collect::<BTreeSet<_>>(),
        [2, 3].map(SessionId::new).into()
    );
}

#[test]
fn a_session_ends_its_namespace_and_track_subscriptions_apart() {
    // Arrange
    let mut state = NamespaceState::default();
    for interest in [NamespaceInterest::Namespaces, NamespaceInterest::Tracks] {
        subscribe(
            &mut state,
            SessionId::new(1),
            &ns("room"),
            client_subscription(interest),
        );
    }

    // Act
    let removal = state.unsubscribe(
        SessionId::new(1),
        &ns("room"),
        NamespaceInterest::Tracks,
        None,
    );

    // Assert
    assert_eq!(removal, PeerRemoval::ClientsRemain);
    assert!(
        state
            .subscribers(&ns("room/alice"), NamespaceInterest::Tracks)
            .is_empty()
    );
    assert!(
        state
            .subscribers(&ns("room/alice"), NamespaceInterest::Namespaces)
            .contains_key(&SessionId::new(1))
    );
}

#[test]
fn a_namespace_subscription_overlaps_the_prefixes_of_its_session_on_either_side() {
    // Arrange
    let mut state = NamespaceState::default();
    subscribe(
        &mut state,
        SessionId::new(1),
        &ns("room/alice"),
        namespaces_and_tracks(SessionPeer::Client),
    );
    let overlaps = |session_id, prefix: &str| {
        state.overlaps(
            session_id,
            &ns(prefix),
            NamespaceInterest::NamespacesAndTracks,
            None,
        )
    };

    // Act / Assert: draft-14 §9.28
    assert!(overlaps(SessionId::new(1), "room"));
    assert!(overlaps(SessionId::new(1), "room/alice"));
    assert!(overlaps(SessionId::new(1), "room/alice/camera"));
    assert!(overlaps(SessionId::new(1), ""));
    assert!(!overlaps(SessionId::new(1), "room/bob"));
    assert!(!overlaps(SessionId::new(1), "room/alice2"));
    assert!(!overlaps(SessionId::new(2), "room"));
}

#[test]
fn a_tuple_suffix_of_a_held_prefix_does_not_overlap_it() {
    // Arrange
    let mut state = NamespaceState::default();
    subscribe(
        &mut state,
        SessionId::new(1),
        &ns("room/alice"),
        namespaces_and_tracks(SessionPeer::Client),
    );

    // Act
    let overlaps = state.overlaps(
        SessionId::new(1),
        &ns("alice"),
        NamespaceInterest::NamespacesAndTracks,
        None,
    );

    // Assert: draft-14 §9.28 compares prefixes from the first tuple field
    assert!(!overlaps);
}

#[test]
fn subscribe_namespace_and_subscribe_tracks_overlap_only_their_own_kind() {
    // Arrange
    let mut state = NamespaceState::default();
    subscribe(
        &mut state,
        SessionId::new(1),
        &ns("room"),
        client_subscription(NamespaceInterest::Namespaces),
    );
    let overlaps =
        |prefix: &str, interest| state.overlaps(SessionId::new(1), &ns(prefix), interest, None);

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
        SessionId::new(1),
        &ns("room"),
        namespaces_and_tracks(SessionPeer::Relay),
    );
    subscribe(
        &mut state,
        SessionId::new(2),
        &ns("room/a"),
        namespaces_and_tracks(SessionPeer::Client),
    );
    let before = state.has_client_subscriber(&ns("room"));

    // Act
    subscribe(
        &mut state,
        SessionId::new(3),
        &ns("room"),
        namespaces_and_tracks(SessionPeer::Client),
    );

    // Assert
    assert!(!before);
    assert!(state.has_client_subscriber(&ns("room")));
}

#[test]
fn unsubscribe_reports_when_last_client_leaves() {
    // Arrange
    let mut state = NamespaceState::default();
    subscribe(
        &mut state,
        SessionId::new(1),
        &ns("room"),
        namespaces_and_tracks(SessionPeer::Client),
    );
    subscribe(
        &mut state,
        SessionId::new(2),
        &ns("room"),
        namespaces_and_tracks(SessionPeer::Client),
    );

    // Act
    let still_has_clients = state.unsubscribe(
        SessionId::new(1),
        &ns("room"),
        NamespaceInterest::NamespacesAndTracks,
        None,
    );
    let clients_became_empty = state.unsubscribe(
        SessionId::new(2),
        &ns("room"),
        NamespaceInterest::NamespacesAndTracks,
        None,
    );

    // Assert
    assert_eq!(still_has_clients, PeerRemoval::ClientsRemain);
    assert_eq!(clients_became_empty, PeerRemoval::NoClientsRemain);
    assert!(!state.subscriptions.contains_key(&ns("room")));
}

#[test]
fn unsubscribe_ignores_remaining_relay_subscribers() {
    // Arrange
    let mut state = NamespaceState::default();
    subscribe(
        &mut state,
        SessionId::new(1),
        &ns("room"),
        namespaces_and_tracks(SessionPeer::Client),
    );
    subscribe(
        &mut state,
        SessionId::new(2),
        &ns("room"),
        namespaces_and_tracks(SessionPeer::Relay),
    );

    // Act
    let clients_became_empty = state.unsubscribe(
        SessionId::new(1),
        &ns("room"),
        NamespaceInterest::NamespacesAndTracks,
        None,
    );

    // Assert
    assert_eq!(clients_became_empty, PeerRemoval::NoClientsRemain);
    let room_subscribers =
        state.subscribers(&ns("room/member"), NamespaceInterest::NamespacesAndTracks);
    assert!(room_subscribers.contains_key(&SessionId::new(2)));
    assert!(!room_subscribers.contains_key(&SessionId::new(1)));
}

#[test]
fn a_namespace_subscription_is_moved_and_unsubscribed_only_by_its_request_id() {
    // Arrange
    let mut state = NamespaceState::default();
    subscribe(
        &mut state,
        SessionId::new(1),
        &ns("room"),
        NamespaceSubscription {
            request_id: 7,
            ..client_subscription(NamespaceInterest::Namespaces)
        },
    );

    // Act: another stream's request ID moves and unsubscribes nothing
    let moved = state.add_moved_prefix(
        DownstreamRequestKey::new(SessionId::new(1), 8),
        &ns("room"),
        &ns("lobby"),
        NamespaceInterest::Namespaces,
    );
    let unsubscribed = state.unsubscribe(
        SessionId::new(1),
        &ns("room"),
        NamespaceInterest::Namespaces,
        Some(8),
    );

    // Assert: the subscription stays where it was
    assert_eq!(moved, PrefixMove::NotHeld);
    assert_eq!(unsubscribed, PeerRemoval::NotRegistered);
    assert_eq!(
        state
            .subscription(
                SessionId::new(1),
                &ns("room"),
                NamespaceInterest::Namespaces
            )
            .map(|subscription| subscription.request_id),
        Some(7)
    );
    assert!(!state.subscriptions.contains_key(&ns("lobby")));

    // Act: its own request ID moves and unsubscribes it
    let moved = state.add_moved_prefix(
        DownstreamRequestKey::new(SessionId::new(1), 7),
        &ns("room"),
        &ns("lobby"),
        NamespaceInterest::Namespaces,
    );
    let unsubscribed = state.unsubscribe(
        SessionId::new(1),
        &ns("room"),
        NamespaceInterest::Namespaces,
        Some(7),
    );

    // Assert
    assert!(matches!(
        moved,
        PrefixMove::Added(subscription) if subscription.request_id == 7
    ));
    assert_eq!(unsubscribed, PeerRemoval::NoClientsRemain);
    assert!(
        state
            .subscription(
                SessionId::new(1),
                &ns("room"),
                NamespaceInterest::Namespaces
            )
            .is_none()
    );
    assert_eq!(
        state
            .subscription(
                SessionId::new(1),
                &ns("lobby"),
                NamespaceInterest::Namespaces
            )
            .map(|subscription| subscription.request_id),
        Some(7)
    );
    assert_eq!(
        state.unsubscribe(
            SessionId::new(1),
            &ns("lobby"),
            NamespaceInterest::Namespaces,
            Some(7)
        ),
        PeerRemoval::NoClientsRemain
    );
    assert!(state.subscriptions.is_empty());
}

#[test]
fn namespace_subscribers_match_the_prefix_field_by_field() {
    // Arrange
    let mut state = NamespaceState::default();
    subscribe(
        &mut state,
        SessionId::new(1),
        &ns("APP/site1"),
        namespaces_and_tracks(SessionPeer::Client),
    );
    let subscribers = |track_namespace: &str| {
        state.subscribers(&ns(track_namespace), NamespaceInterest::NamespacesAndTracks)
    };

    // Act
    let same_field = subscribers("APP/site1/cam1");
    let longer_field = subscribers("APP/site10");
    let under_longer_field = subscribers("APP/site10/cam1");

    // Assert
    assert!(same_field.contains_key(&SessionId::new(1)));
    assert!(longer_field.is_empty());
    assert!(under_longer_field.is_empty());
}

#[test]
fn remove_session_reports_empty_client_prefix_even_when_relay_subscriber_remains() {
    // Arrange
    let mut state = NamespaceState::default();
    subscribe(
        &mut state,
        SessionId::new(1),
        &ns("room"),
        namespaces_and_tracks(SessionPeer::Client),
    );
    subscribe(
        &mut state,
        SessionId::new(2),
        &ns("room"),
        namespaces_and_tracks(SessionPeer::Relay),
    );

    // Act
    let removed = state.remove_session(SessionId::new(1));

    // Assert
    assert_eq!(removed.client_prefixes, [ns("room")]);
    let room_subscribers =
        state.subscribers(&ns("room/member"), NamespaceInterest::NamespacesAndTracks);
    assert!(room_subscribers.contains_key(&SessionId::new(2)));
    assert!(!room_subscribers.contains_key(&SessionId::new(1)));
}

#[test]
fn remove_session_does_not_report_relay_only_prefixes() {
    // Arrange
    let mut state = NamespaceState::default();
    subscribe(
        &mut state,
        SessionId::new(1),
        &ns("room"),
        namespaces_and_tracks(SessionPeer::Relay),
    );
    subscribe(
        &mut state,
        SessionId::new(2),
        &ns("room"),
        namespaces_and_tracks(SessionPeer::Relay),
    );

    // Act
    let removed = state.remove_session(SessionId::new(1));

    // Assert
    assert!(removed.client_prefixes.is_empty());
    let room_subscribers =
        state.subscribers(&ns("room/member"), NamespaceInterest::NamespacesAndTracks);
    assert!(room_subscribers.contains_key(&SessionId::new(2)));
}

#[test]
fn remove_session_reports_publish_namespace_when_last_client_publisher_leaves() {
    // Arrange
    let mut state = NamespaceState::default();
    state.publish(
        UpstreamRequestKey::new(SessionId::new(1), 0),
        SessionPeer::Client,
        &ns("room/member"),
    );
    state.publish(
        UpstreamRequestKey::new(SessionId::new(2), 0),
        SessionPeer::Relay,
        &ns("room/member"),
    );

    // Act
    let removed = state.remove_session(SessionId::new(1));

    // Assert
    assert_eq!(removed.publications, [ns("room/member")]);
    assert!(
        state
            .publications
            .get(&ns("room/member"))
            .is_some_and(|publishers| publishers
                .contains_key(&UpstreamRequestKey::new(SessionId::new(2), 0)))
    );
}

#[test]
fn remove_session_reports_a_relay_namespace_when_its_last_publisher_leaves() {
    // Arrange
    let mut state = NamespaceState::default();
    state.publish(
        UpstreamRequestKey::new(SessionId::new(1), 0),
        SessionPeer::Relay,
        &ns("room/member"),
    );
    state.publish(
        UpstreamRequestKey::new(SessionId::new(2), 0),
        SessionPeer::Relay,
        &ns("room/member"),
    );

    // Act
    let first = state.remove_session(SessionId::new(1));
    let last = state.remove_session(SessionId::new(2));

    // Assert
    assert!(first.publications.is_empty());
    assert_eq!(last.publications, [ns("room/member")]);
}

#[test]
fn purge_relay_publications_drops_uncovered_relay_entries() {
    // Arrange
    let mut state = NamespaceState::default();
    state.publish(
        UpstreamRequestKey::new(SessionId::new(10), 0),
        SessionPeer::Relay,
        &ns("research/ghost"),
    );
    state.publish(
        UpstreamRequestKey::new(SessionId::new(1), 0),
        SessionPeer::Client,
        &ns("research/local"),
    );

    // Act
    state.purge_relay_publications(&ns("research"));

    // Assert
    assert!(!state.publications.contains_key(&ns("research/ghost")));
    assert!(state.publications.contains_key(&ns("research/local")));
}

#[test]
fn purge_relay_publications_keeps_entries_covered_by_client_prefix() {
    // Arrange
    let mut state = NamespaceState::default();
    state.publish(
        UpstreamRequestKey::new(SessionId::new(10), 0),
        SessionPeer::Relay,
        &ns("research/ghost"),
    );
    subscribe(
        &mut state,
        SessionId::new(2),
        &ns("research"),
        namespaces_and_tracks(SessionPeer::Client),
    );

    // Act
    state.purge_relay_publications(&ns("research"));

    // Assert
    assert!(state.publications.contains_key(&ns("research/ghost")));
}

#[test]
fn unpublish_reports_when_last_client_leaves() {
    // Arrange
    let mut state = NamespaceState::default();
    state.publish(
        UpstreamRequestKey::new(SessionId::new(1), 0),
        SessionPeer::Client,
        &ns("room/member"),
    );
    state.publish(
        UpstreamRequestKey::new(SessionId::new(2), 0),
        SessionPeer::Client,
        &ns("room/member"),
    );

    // Act
    let first = state.unpublish(SessionId::new(1), None, &ns("room/member"));
    let last = state.unpublish(SessionId::new(2), None, &ns("room/member"));

    // Assert
    assert_eq!(first, PeerRemoval::ClientsRemain);
    assert_eq!(last, PeerRemoval::NoClientsRemain);
    assert!(!state.publications.contains_key(&ns("room/member")));
}

#[test]
fn unpublish_withdraws_only_the_named_request() {
    // Arrange: one session published the namespace twice
    let mut state = NamespaceState::default();
    state.publish(
        UpstreamRequestKey::new(SessionId::new(1), 0),
        SessionPeer::Client,
        &ns("room/member"),
    );
    state.publish(
        UpstreamRequestKey::new(SessionId::new(1), 2),
        SessionPeer::Client,
        &ns("room/member"),
    );

    // Act
    let earlier = state.unpublish(SessionId::new(1), Some(0), &ns("room/member"));
    let later = state.unpublish(SessionId::new(1), Some(2), &ns("room/member"));

    // Assert
    assert_eq!(earlier, PeerRemoval::ClientsRemain);
    assert_eq!(later, PeerRemoval::NoClientsRemain);
    assert!(!state.publications.contains_key(&ns("room/member")));
}

#[test]
fn unpublish_without_a_request_withdraws_all_of_the_sessions() {
    // Arrange
    let mut state = NamespaceState::default();
    state.publish(
        UpstreamRequestKey::new(SessionId::new(1), 0),
        SessionPeer::Client,
        &ns("room/member"),
    );
    state.publish(
        UpstreamRequestKey::new(SessionId::new(1), 2),
        SessionPeer::Client,
        &ns("room/member"),
    );

    // Act
    let removal = state.unpublish(SessionId::new(1), None, &ns("room/member"));

    // Assert: draft-14's PUBLISH_NAMESPACE_DONE names only the namespace
    assert_eq!(removal, PeerRemoval::NoClientsRemain);
    assert!(!state.publications.contains_key(&ns("room/member")));
}

#[test]
fn unpublish_reports_a_session_that_never_published_it() {
    // Arrange
    let mut state = NamespaceState::default();
    state.publish(
        UpstreamRequestKey::new(SessionId::new(1), 0),
        SessionPeer::Relay,
        &ns("room/member"),
    );

    // Act
    let unknown_namespace = state.unpublish(SessionId::new(2), None, &ns("room/other"));
    let other_publisher = state.unpublish(SessionId::new(2), None, &ns("room/member"));

    // Assert: the relay publisher is left registered
    assert_eq!(unknown_namespace, PeerRemoval::NotRegistered);
    assert_eq!(other_publisher, PeerRemoval::NotRegistered);
    assert!(
        state
            .publications
            .get(&ns("room/member"))
            .is_some_and(|publishers| publishers
                .contains_key(&UpstreamRequestKey::new(SessionId::new(1), 0)))
    );
}

#[test]
fn unpublish_ignores_remaining_relay_publishers() {
    // Arrange
    let mut state = NamespaceState::default();
    state.publish(
        UpstreamRequestKey::new(SessionId::new(1), 0),
        SessionPeer::Client,
        &ns("room/member"),
    );
    state.publish(
        UpstreamRequestKey::new(SessionId::new(2), 0),
        SessionPeer::Relay,
        &ns("room/member"),
    );

    // Act
    let removal = state.unpublish(SessionId::new(1), None, &ns("room/member"));

    // Assert
    assert_eq!(removal, PeerRemoval::NoClientsRemain);
    assert!(
        state
            .publications
            .get(&ns("room/member"))
            .is_some_and(|publishers| publishers
                .contains_key(&UpstreamRequestKey::new(SessionId::new(2), 0)))
    );
}

#[test]
fn a_namespace_is_watched_by_a_clients_namespace_subscription_not_a_relays() {
    // Arrange
    let mut state = NamespaceState::default();
    subscribe(
        &mut state,
        SessionId::new(1),
        &ns("room"),
        namespaces_and_tracks(SessionPeer::Relay),
    );
    subscribe(
        &mut state,
        SessionId::new(2),
        &ns("lobby"),
        namespaces_and_tracks(SessionPeer::Client),
    );

    // Act / Assert
    assert!(!state.is_watched_by_client(&ns("room/member")));
    assert!(state.is_watched_by_client(&ns("lobby/member")));
}

#[test]
fn a_session_leaving_keeps_the_namespaces_and_prefixes_others_still_hold() {
    // Arrange
    let mut state = NamespaceState::default();
    state.publish(
        UpstreamRequestKey::new(SessionId::new(1), 0),
        SessionPeer::Client,
        &ns("room/member"),
    );
    state.publish(
        UpstreamRequestKey::new(SessionId::new(2), 0),
        SessionPeer::Client,
        &ns("room/member"),
    );
    subscribe(
        &mut state,
        SessionId::new(1),
        &ns("room"),
        namespaces_and_tracks(SessionPeer::Relay),
    );
    subscribe(
        &mut state,
        SessionId::new(2),
        &ns("room"),
        namespaces_and_tracks(SessionPeer::Relay),
    );
    subscribe(
        &mut state,
        SessionId::new(1),
        &ns("solo"),
        namespaces_and_tracks(SessionPeer::Client),
    );

    // Act
    let removed = state.remove_session(SessionId::new(1));

    // Assert: client publisher 2 still holds room/member, so its route stays
    assert_eq!(
        state.client_publishers_of(&ns("room/member")),
        BTreeSet::from([SessionId::new(2)])
    );
    let room_subscribers =
        state.subscribers(&ns("room/member"), NamespaceInterest::NamespacesAndTracks);
    assert_eq!(
        room_subscribers.into_keys().collect::<Vec<_>>(),
        [SessionId::new(2)]
    );
    assert!(!state.subscriptions.contains_key(&ns("solo")));
    assert_eq!(removed.client_prefixes, [ns("solo")]);
    assert!(removed.publications.is_empty());
}

#[test]
fn the_client_publishers_of_a_namespace_include_those_of_its_leading_fields() {
    // Arrange
    let mut state = NamespaceState::default();
    state.publish(
        UpstreamRequestKey::new(SessionId::new(1), 0),
        SessionPeer::Client,
        &ns("room"),
    );
    state.publish(
        UpstreamRequestKey::new(SessionId::new(2), 0),
        SessionPeer::Client,
        &ns("room/member"),
    );
    state.publish(
        UpstreamRequestKey::new(SessionId::new(3), 0),
        SessionPeer::Client,
        &ns("room/memberX"),
    );
    state.publish(
        UpstreamRequestKey::new(SessionId::new(4), 0),
        SessionPeer::Client,
        &ns("room/member/cam"),
    );
    state.publish(
        UpstreamRequestKey::new(SessionId::new(5), 0),
        SessionPeer::Relay,
        &ns("room/member"),
    );

    // Act
    let publishers = state.client_publishers_of(&ns("room/member"));

    // Assert: draft-18 §9.5 matches whole leading fields, not longer namespaces; relays are found in the route registry
    assert_eq!(publishers, BTreeSet::from([1, 2].map(SessionId::new)));
}

#[test]
fn published_namespaces_match_the_prefix_field_by_field() {
    // Arrange
    let mut state = NamespaceState::default();
    for track_namespace in ["APP/site1/cam1", "APP/site10", "APP/site10/cam1"] {
        state.publish(
            UpstreamRequestKey::new(SessionId::new(1), 0),
            SessionPeer::Client,
            &ns(track_namespace),
        );
    }

    // Act
    let matching = state.published_under(&ns("APP/site1"));

    // Assert
    assert_eq!(matching, [ns("APP/site1/cam1")]);
}

#[test]
fn namespaces_forgotten_under_a_prefix_can_be_announced_again() {
    // Arrange
    let mut state = NamespaceState::default();
    for track_namespace in ["room/alice", "lobby/bob", "rooms/carol"] {
        state
            .record_announced(SessionId::new(7), &ns(track_namespace))
            .unwrap();
    }

    // Act
    state.forget_announced(SessionId::new(7), &ns("room"), None);

    // Assert: `rooms` is another field, not under `room`
    assert!(
        state
            .record_announced(SessionId::new(7), &ns("room/alice"))
            .is_ok()
    );
    assert_eq!(
        state.record_announced(SessionId::new(7), &ns("lobby/bob")),
        Err(Skipped::AlreadyAnnounced)
    );
    assert_eq!(
        state.record_announced(SessionId::new(7), &ns("rooms/carol")),
        Err(Skipped::AlreadyAnnounced)
    );
}

fn namespace_announcement_to_client(track_namespace: &str) -> Announcement {
    Announcement {
        session_id: SessionId::new(2),
        track_namespace: ns(track_namespace),
        kind: AnnouncementKind::Published {
            subscriber_peer: SessionPeer::Client,
        },
    }
}

fn namespace_withdrawal_from_client(publisher: SessionId, track_namespace: &str) -> Announcement {
    Announcement {
        session_id: SessionId::new(2),
        track_namespace: ns(track_namespace),
        kind: AnnouncementKind::PublisherWithdrew {
            subscriber_peer: SessionPeer::Client,
            publisher,
            publisher_is_client: true,
        },
    }
}

#[test]
fn no_done_follows_a_refused_announcement() {
    // Arrange
    let mut state = NamespaceState::default();
    state.publish(
        UpstreamRequestKey::new(SessionId::new(1), 0),
        SessionPeer::Client,
        &ns("room/alice"),
    );
    let announcement = namespace_announcement_to_client("room/alice");
    let Delivery::SubscribedNamespace(answered) = state.decide(&announcement).unwrap() else {
        panic!("expected SUBSCRIBED_NAMESPACE");
    };
    let withdrawal = namespace_withdrawal_from_client(SessionId::new(1), "room/alice");

    // Act: the subscriber refuses the forwarded PUBLISH_NAMESPACE
    state.decline(SessionId::new(2), &ns("room/alice"), answered);

    // Assert
    assert!(state.announced(SessionId::new(2)).is_empty());
    assert_eq!(
        state.decide(&withdrawal),
        Err(Skipped::NotAnnounced),
        "a refused namespace must not be withdrawn"
    );
}

fn state_subscribed_by_session_2() -> NamespaceState {
    let mut state = NamespaceState::default();
    state.subscribe(
        SessionId::new(2),
        &ns("room"),
        namespaces_and_tracks(SessionPeer::Client),
    );
    state
}

#[test]
fn a_refused_namespace_is_announced_again_only_for_a_later_publication() {
    // Arrange: the subscriber refused the announcement of session 1's publication
    let mut state = state_subscribed_by_session_2();
    state.publish(
        UpstreamRequestKey::new(SessionId::new(1), 0),
        SessionPeer::Client,
        &ns("room/alice"),
    );
    let announcement = namespace_announcement_to_client("room/alice");
    let Delivery::SubscribedNamespace(answered) = state.decide(&announcement).unwrap() else {
        panic!("expected SUBSCRIBED_NAMESPACE");
    };
    state.decline(SessionId::new(2), &ns("room/alice"), answered);

    // Act: the same publication is offered again, then another session publishes
    let same_publication = state.decide(&announcement);
    state.publish(
        UpstreamRequestKey::new(SessionId::new(3), 0),
        SessionPeer::Client,
        &ns("room/alice"),
    );
    let later_publication = state.decide(&announcement);

    // Assert
    assert_eq!(same_publication, Err(Skipped::Declined));
    assert!(matches!(
        later_publication,
        Ok(Delivery::SubscribedNamespace(_))
    ));
}

#[test]
fn a_publication_made_after_the_announcement_was_decided_is_not_declined() {
    // Arrange: session 3 publishes before session 2's refusal arrives
    let mut state = state_subscribed_by_session_2();
    state.publish(
        UpstreamRequestKey::new(SessionId::new(1), 0),
        SessionPeer::Client,
        &ns("room/alice"),
    );
    let announcement = namespace_announcement_to_client("room/alice");
    let Delivery::SubscribedNamespace(answered) = state.decide(&announcement).unwrap() else {
        panic!("expected SUBSCRIBED_NAMESPACE");
    };
    state.publish(
        UpstreamRequestKey::new(SessionId::new(3), 0),
        SessionPeer::Client,
        &ns("room/alice"),
    );

    // Act
    state.decline(SessionId::new(2), &ns("room/alice"), answered);

    // Assert
    assert!(matches!(
        state.decide(&announcement),
        Ok(Delivery::SubscribedNamespace(_))
    ));
}

#[test]
fn a_refusal_offers_the_namespace_to_a_subscription_made_since_it_was_announced() {
    // Arrange: decided while session 2 had no subscription
    let mut state = NamespaceState::default();
    state.publish(
        UpstreamRequestKey::new(SessionId::new(1), 0),
        SessionPeer::Client,
        &ns("room/alice"),
    );
    let announcement = namespace_announcement_to_client("room/alice");
    let Delivery::SubscribedNamespace(answered) = state.decide(&announcement).unwrap() else {
        panic!("expected SUBSCRIBED_NAMESPACE");
    };
    state.subscribe(
        SessionId::new(2),
        &ns("room"),
        namespaces_and_tracks(SessionPeer::Client),
    );

    // Act
    let next = state.decline(SessionId::new(2), &ns("room/alice"), answered);

    // Assert
    assert_eq!(
        next.map(|next| next.kind),
        Some(AnnouncementKind::PublishedAfterDecline {
            subscriber_peer: SessionPeer::Client,
        })
    );
}

#[test]
fn a_relay_is_not_offered_again_what_it_refused_for_a_relay_publication() {
    // Arrange: a relay publishes while the client publication is announced to relay 2
    let mut state = NamespaceState::default();
    state.subscribe(
        SessionId::new(2),
        &ns("room"),
        namespaces_and_tracks(SessionPeer::Relay),
    );
    state.publish(
        UpstreamRequestKey::new(SessionId::new(1), 0),
        SessionPeer::Client,
        &ns("room/alice"),
    );
    let announcement = Announcement {
        session_id: SessionId::new(2),
        track_namespace: ns("room/alice"),
        kind: AnnouncementKind::Published {
            subscriber_peer: SessionPeer::Relay,
        },
    };
    let Delivery::SubscribedNamespace(answered) = state.decide(&announcement).unwrap() else {
        panic!("expected SUBSCRIBED_NAMESPACE");
    };
    state.publish(
        UpstreamRequestKey::new(SessionId::new(3), 0),
        SessionPeer::Relay,
        &ns("room/alice"),
    );

    // Act
    let next = state.decline(SessionId::new(2), &ns("room/alice"), answered);

    // Assert: split horizon, the relay publication is not for relay 2
    assert_eq!(state.decide(&next.unwrap()), Err(Skipped::Declined));
}

#[test]
fn a_refused_namespace_is_not_announced_again_to_a_session_that_unsubscribed_meanwhile() {
    // Arrange
    let mut state = state_subscribed_by_session_2();
    state.publish(
        UpstreamRequestKey::new(SessionId::new(1), 0),
        SessionPeer::Client,
        &ns("room/alice"),
    );
    let announcement = namespace_announcement_to_client("room/alice");
    let Delivery::SubscribedNamespace(answered) = state.decide(&announcement).unwrap() else {
        panic!("expected SUBSCRIBED_NAMESPACE");
    };
    let next = state
        .decline(SessionId::new(2), &ns("room/alice"), answered)
        .unwrap();

    // Act: UNSUBSCRIBE_NAMESPACE is handled before the next announcement turn
    state.unsubscribe(
        SessionId::new(2),
        &ns("room"),
        NamespaceInterest::NamespacesAndTracks,
        None,
    );
    state.forget_announced(SessionId::new(2), &ns("room"), None);
    let decision = state.decide(&next);

    // Assert
    assert_eq!(decision, Err(Skipped::NotWanted));
}

#[test]
fn a_refused_namespace_unpublished_before_the_follow_up_is_not_announced_again() {
    // Arrange: session 2 cancels, the publisher withdraws, and the withdrawal is
    // decided before the follow-up, which forgets the refusal
    let mut state = state_subscribed_by_session_2();
    state.publish(
        UpstreamRequestKey::new(SessionId::new(1), 0),
        SessionPeer::Client,
        &ns("room/alice"),
    );
    state
        .decide(&namespace_announcement_to_client("room/alice"))
        .unwrap();
    let follow_up = cancel(&mut state, SessionId::new(2), &ns("room/alice"))
        .expect("the subscription still covers the namespace");
    state.unpublish(SessionId::new(1), None, &ns("room/alice"));
    let _ = state.decide(&namespace_withdrawal_from_client(
        SessionId::new(1),
        "room/alice",
    ));

    // Act
    let decision = state.decide(&follow_up);

    // Assert: nothing is published, so the namespace is not announced again
    assert!(matches!(
        follow_up.kind,
        AnnouncementKind::PublishedAfterDecline { .. }
    ));
    assert_eq!(decision, Err(Skipped::NotWanted));
}

#[test]
fn a_cancel_after_a_refusal_keeps_the_declined_publications() {
    // Arrange: session 3 publishes after session 2's refusal
    let mut state = state_subscribed_by_session_2();
    state.publish(
        UpstreamRequestKey::new(SessionId::new(1), 0),
        SessionPeer::Client,
        &ns("room/alice"),
    );
    let announcement = namespace_announcement_to_client("room/alice");
    state.decide(&announcement).unwrap();
    cancel(&mut state, SessionId::new(2), &ns("room/alice"));
    state.publish(
        UpstreamRequestKey::new(SessionId::new(3), 0),
        SessionPeer::Client,
        &ns("room/alice"),
    );

    // Act
    cancel(&mut state, SessionId::new(2), &ns("room/alice"));

    // Assert
    assert!(matches!(
        state.decide(&announcement),
        Ok(Delivery::SubscribedNamespace(_))
    ));
}

#[test]
fn a_declined_namespace_with_no_publisher_left_is_not_announced_to_a_relay() {
    // Arrange: session 2 refused, then the publisher withdrew
    let mut state = state_subscribed_by_session_2();
    state.publish(
        UpstreamRequestKey::new(SessionId::new(1), 0),
        SessionPeer::Client,
        &ns("room/alice"),
    );
    state
        .decide(&namespace_announcement_to_client("room/alice"))
        .unwrap();
    cancel(&mut state, SessionId::new(2), &ns("room/alice"));
    state.unpublish(SessionId::new(1), None, &ns("room/alice"));

    // Act: an announcement to relays still in flight is decided
    let decision = state.decide(&Announcement {
        session_id: SessionId::new(2),
        track_namespace: ns("room/alice"),
        kind: AnnouncementKind::ToRelay,
    });

    // Assert
    assert_eq!(decision, Err(Skipped::Declined));
}

#[test]
fn a_refusal_of_an_announcement_sent_without_a_subscription_is_forgotten() {
    // Arrange: decided while session 2 had no subscription, refused after it subscribed
    let mut state = NamespaceState::default();
    state.publish(
        UpstreamRequestKey::new(SessionId::new(1), 0),
        SessionPeer::Client,
        &ns("room/alice"),
    );
    let announcement = namespace_announcement_to_client("room/alice");
    let Delivery::SubscribedNamespace(answered) = state.decide(&announcement).unwrap() else {
        panic!("expected SUBSCRIBED_NAMESPACE");
    };
    state.subscribe(
        SessionId::new(2),
        &ns("room"),
        namespaces_and_tracks(SessionPeer::Client),
    );

    // Act
    state.decline(SessionId::new(2), &ns("room/alice"), answered);

    // Assert
    assert!(matches!(
        state.decide(&announcement),
        Ok(Delivery::SubscribedNamespace(_))
    ));
}

#[test]
fn a_refusal_stands_while_the_session_still_publishes_the_namespace() {
    // Arrange: session 2 refused session 1's two publications of the namespace
    let mut state = state_subscribed_by_session_2();
    for request_id in [0, 2] {
        state.publish(
            UpstreamRequestKey::new(SessionId::new(1), request_id),
            SessionPeer::Client,
            &ns("room/alice"),
        );
    }
    let announcement = namespace_announcement_to_client("room/alice");
    state.decide(&announcement).unwrap();
    cancel(&mut state, SessionId::new(2), &ns("room/alice"));

    // Act: session 1 withdraws one of them
    state.unpublish(SessionId::new(1), Some(2), &ns("room/alice"));
    let withdrawal = state.decide(&namespace_withdrawal_from_client(
        SessionId::new(1),
        "room/alice",
    ));

    // Assert
    assert_eq!(withdrawal, Err(Skipped::NotAnnounced));
    assert_eq!(state.decide(&announcement), Err(Skipped::Declined));
}

#[test]
fn a_declined_publication_made_again_is_announced() {
    // Arrange
    let mut state = state_subscribed_by_session_2();
    state.publish(
        UpstreamRequestKey::new(SessionId::new(1), 0),
        SessionPeer::Client,
        &ns("room/alice"),
    );
    let announcement = namespace_announcement_to_client("room/alice");
    state.decide(&announcement).unwrap();
    cancel(&mut state, SessionId::new(2), &ns("room/alice"));

    // Act: the same Request ID publishes again, as after a replaced relay subscription
    state.publish(
        UpstreamRequestKey::new(SessionId::new(1), 0),
        SessionPeer::Client,
        &ns("room/alice"),
    );

    // Assert
    assert!(matches!(
        state.decide(&announcement),
        Ok(Delivery::SubscribedNamespace(_))
    ));
}

#[test]
fn a_late_refusal_keeps_a_newer_announcement_of_the_namespace() {
    // Arrange: the first announcement is withdrawn and the namespace announced again
    let mut state = NamespaceState::default();
    state.publish(
        UpstreamRequestKey::new(SessionId::new(1), 0),
        SessionPeer::Client,
        &ns("room/alice"),
    );
    let announcement = namespace_announcement_to_client("room/alice");
    let Delivery::SubscribedNamespace(first) = state.decide(&announcement).unwrap() else {
        panic!("expected SUBSCRIBED_NAMESPACE");
    };
    let withdrawal = namespace_withdrawal_from_client(SessionId::new(1), "room/alice");
    assert_eq!(
        state.decide(&withdrawal),
        Ok(Delivery::PublishNamespaceDone)
    );
    let Delivery::SubscribedNamespace(second) = state.decide(&announcement).unwrap() else {
        panic!("expected SUBSCRIBED_NAMESPACE");
    };
    assert_ne!(first, second);

    // Act: the refusal answers the first announcement only
    state.decline(SessionId::new(2), &ns("room/alice"), first);

    // Assert
    assert_eq!(
        state.announced(SessionId::new(2)),
        BTreeSet::from([ns("room/alice")])
    );
    assert_eq!(
        state.decide(&withdrawal),
        Ok(Delivery::PublishNamespaceDone)
    );
}

#[test]
fn a_cancelled_announcement_is_announced_again_when_published_anew() {
    // Arrange
    let mut state = NamespaceState::default();
    state.publish(
        UpstreamRequestKey::new(SessionId::new(1), 0),
        SessionPeer::Client,
        &ns("room/alice"),
    );
    let announcement = namespace_announcement_to_client("room/alice");
    assert!(matches!(
        state.decide(&announcement),
        Ok(Delivery::SubscribedNamespace(_))
    ));
    let withdrawal = namespace_withdrawal_from_client(SessionId::new(1), "room/alice");

    // Act: the subscriber cancels the forwarded PUBLISH_NAMESPACE
    cancel(&mut state, SessionId::new(2), &ns("room/alice"));

    // Assert: draft-14 §6.2, no PUBLISH_NAMESPACE_DONE follows and a later
    // publication is announced again
    assert_eq!(state.decide(&withdrawal), Err(Skipped::NotAnnounced));
    state.unpublish(SessionId::new(1), None, &ns("room/alice"));
    state.publish(
        UpstreamRequestKey::new(SessionId::new(1), 0),
        SessionPeer::Client,
        &ns("room/alice"),
    );
    assert!(matches!(
        state.decide(&announcement),
        Ok(Delivery::SubscribedNamespace(_))
    ));
}
