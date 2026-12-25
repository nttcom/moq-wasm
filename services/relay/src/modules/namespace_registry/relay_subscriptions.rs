use std::collections::{BTreeMap, BTreeSet};

use crate::modules::domain::{
    request_key::UpstreamRequestKey, session_id::SessionId, track_key::TrackNamespace,
};

/// The namespaces this relay subscribed with SUBSCRIBE_NAMESPACE at the relays
/// publishing them. draft-18 withdraws a namespace only on the request that
/// told of it (§10.17: NAMESPACE_DONE answers a SUBSCRIBE_NAMESPACE), and a
/// namespace learned from the route registry came on no request, so this relay
/// subscribes it at its publisher relay to be told when it is withdrawn.
#[derive(Default)]
pub(crate) struct RelaySubscriptions {
    /// Whether the subscribed namespace itself was withdrawn while the session
    /// still published one under it.
    subscribed: BTreeMap<(SessionId, TrackNamespace), bool>,
    superseded: BTreeSet<UpstreamRequestKey>,
    replacing: BTreeMap<SessionId, Replacement>,
}

struct Replacement {
    prefixes: Vec<TrackNamespace>,
    withdrawn: Vec<TrackNamespace>,
}

impl RelaySubscriptions {
    /// Holds the namespace for the relay session and returns the narrower
    /// subscriptions of the session it replaces, which the caller ends before
    /// subscribing it: draft-18 §10.18 refuses an overlapping one.
    pub(crate) fn insert(
        &mut self,
        session_id: SessionId,
        track_namespace: &TrackNamespace,
    ) -> Option<Vec<TrackNamespace>> {
        if let Some(((_, held), withdrawn)) = self.covering(session_id, track_namespace) {
            // Published again: its announcement is on the way.
            *withdrawn &= held != track_namespace;
            return None;
        }
        let replaced: Vec<TrackNamespace> = self
            .subscribed
            .keys()
            .filter(|(subscriber, held)| {
                *subscriber == session_id && held.starts_with(track_namespace)
            })
            .map(|(_, held)| held.clone())
            .collect();
        for held in &replaced {
            self.subscribed.remove(&(session_id, held.clone()));
        }
        self.subscribed
            .insert((session_id, track_namespace.clone()), false);
        if !replaced.is_empty() {
            self.replacing.insert(
                session_id,
                Replacement {
                    prefixes: replaced.clone(),
                    withdrawn: Vec::new(),
                },
            );
        }
        Some(replaced)
    }

    pub(crate) fn remove(
        &mut self,
        session_id: SessionId,
        track_namespace: &TrackNamespace,
    ) -> bool {
        self.subscribed
            .remove(&(session_id, track_namespace.clone()))
            .is_some()
    }

    fn covering(
        &mut self,
        session_id: SessionId,
        track_namespace: &TrackNamespace,
    ) -> Option<(&(SessionId, TrackNamespace), &mut bool)> {
        self.subscribed.iter_mut().find(|((subscriber, held), _)| {
            *subscriber == session_id && track_namespace.starts_with(held)
        })
    }

    /// Notes that the session withdrew `track_namespace` and returns the
    /// subscription covering it once its own namespace was withdrawn. Until
    /// then that announcement may still be on the way.
    pub(super) fn withdrawn_covering(
        &mut self,
        session_id: SessionId,
        track_namespace: &TrackNamespace,
    ) -> Option<TrackNamespace> {
        let ((_, held), withdrawn) = self.covering(session_id, track_namespace)?;
        *withdrawn |= held == track_namespace;
        withdrawn.then(|| held.clone())
    }

    pub(crate) fn sessions_under_prefix(
        &self,
        track_namespace_prefix: &TrackNamespace,
    ) -> BTreeSet<SessionId> {
        self.subscribed
            .keys()
            .filter(|(_, track_namespace)| track_namespace.starts_with(track_namespace_prefix))
            .map(|(session_id, _)| *session_id)
            .collect()
    }

    pub(super) fn remove_under_prefix(
        &mut self,
        session_id: SessionId,
        track_namespace_prefix: &TrackNamespace,
        still_wanted: impl Fn(&TrackNamespace) -> bool,
    ) -> Vec<TrackNamespace> {
        let released: Vec<TrackNamespace> = self
            .subscribed
            .keys()
            .filter(|(subscriber, track_namespace)| {
                *subscriber == session_id
                    && track_namespace.starts_with(track_namespace_prefix)
                    && !still_wanted(track_namespace)
            })
            .map(|(_, track_namespace)| track_namespace.clone())
            .collect();
        for track_namespace in &released {
            self.subscribed
                .remove(&(session_id, track_namespace.clone()));
        }
        released
    }

    pub(crate) fn supersede(
        &mut self,
        session_id: SessionId,
        request_ids: impl IntoIterator<Item = u64>,
    ) {
        self.superseded.extend(
            request_ids
                .into_iter()
                .map(|request_id| UpstreamRequestKey::new(session_id, request_id)),
        );
    }

    pub(super) fn is_superseded(&self, key: UpstreamRequestKey) -> bool {
        self.superseded.contains(&key)
    }

    pub(super) fn take_superseded(&mut self, key: UpstreamRequestKey) -> bool {
        self.superseded.remove(&key)
    }

    pub(super) fn defer_withdrawal(
        &mut self,
        session_id: SessionId,
        track_namespace: &TrackNamespace,
    ) -> bool {
        let Some(replacement) = self.replacing.get_mut(&session_id) else {
            return false;
        };
        let replaced = replacement
            .prefixes
            .iter()
            .any(|prefix| track_namespace.starts_with(prefix));
        if replaced {
            replacement.withdrawn.push(track_namespace.clone());
        }
        replaced
    }

    pub(crate) fn finish_replacement(&mut self, session_id: SessionId) -> Vec<TrackNamespace> {
        self.replacing
            .remove(&session_id)
            .map(|replacement| replacement.withdrawn)
            .unwrap_or_default()
    }

    pub(super) fn forget_session(&mut self, session_id: SessionId) {
        self.subscribed
            .retain(|(subscriber, _), _| *subscriber != session_id);
        self.superseded.retain(|key| key.session_id != session_id);
        self.replacing.remove(&session_id);
    }

    #[cfg(test)]
    pub(super) fn is_empty(&self) -> bool {
        self.subscribed.is_empty() && self.superseded.is_empty() && self.replacing.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::modules::test_support::ns;

    const RELAY_A: SessionId = SessionId::new(1);
    const RELAY_B: SessionId = SessionId::new(2);

    #[test]
    fn a_namespace_is_subscribed_once_per_session() {
        // Arrange
        let mut subscriptions = RelaySubscriptions::default();
        subscriptions.insert(RELAY_A, &ns("room/alice"));

        // Act / Assert
        assert_eq!(subscriptions.insert(RELAY_A, &ns("room/alice")), None);
        assert_eq!(
            subscriptions.insert(RELAY_B, &ns("room/alice")),
            Some(vec![])
        );
    }

    #[test]
    fn a_namespace_under_a_subscribed_one_is_not_subscribed_again() {
        // Arrange
        let mut subscriptions = RelaySubscriptions::default();
        subscriptions.insert(RELAY_A, &ns("room/alice"));

        // Act / Assert
        assert_eq!(
            subscriptions.insert(RELAY_A, &ns("room/alice/screen")),
            None
        );
        assert_eq!(
            subscriptions.insert(RELAY_A, &ns("room/alice2")),
            Some(vec![])
        );
    }

    #[test]
    fn a_namespace_over_subscribed_ones_replaces_them_on_that_session() {
        // Arrange
        let mut subscriptions = RelaySubscriptions::default();
        for track_namespace in ["room/alice/screen", "room/alice/camera", "room/alice2"] {
            subscriptions.insert(RELAY_A, &ns(track_namespace));
        }
        subscriptions.insert(RELAY_B, &ns("room/alice/screen"));

        // Act
        let mut replaced = subscriptions.insert(RELAY_A, &ns("room/alice")).unwrap();

        // Assert: room/alice2 lies outside room/alice; RELAY_B keeps its own
        replaced.sort();
        assert_eq!(replaced, [ns("room/alice/camera"), ns("room/alice/screen")]);
        assert!(!subscriptions.remove(RELAY_A, &ns("room/alice/screen")));
        assert!(subscriptions.remove(RELAY_A, &ns("room/alice")));
        assert!(subscriptions.remove(RELAY_A, &ns("room/alice2")));
        assert!(subscriptions.remove(RELAY_B, &ns("room/alice/screen")));
    }

    #[test]
    fn a_superseded_publication_is_taken_once_and_forgotten_with_its_session() {
        // Arrange
        let mut subscriptions = RelaySubscriptions::default();
        subscriptions.supersede(RELAY_A, [3, 5]);
        subscriptions.supersede(RELAY_B, [3]);

        // Act
        let taken = subscriptions.take_superseded(UpstreamRequestKey::new(RELAY_A, 3));
        subscriptions.forget_session(RELAY_A);

        // Assert
        assert!(taken);
        assert!(!subscriptions.take_superseded(UpstreamRequestKey::new(RELAY_A, 3)));
        assert!(!subscriptions.take_superseded(UpstreamRequestKey::new(RELAY_A, 5)));
        assert!(subscriptions.take_superseded(UpstreamRequestKey::new(RELAY_B, 3)));
    }

    #[test]
    fn withdrawals_under_replaced_subscriptions_are_deferred_until_the_replacement_finishes() {
        // Arrange
        let mut subscriptions = RelaySubscriptions::default();
        subscriptions.insert(RELAY_A, &ns("room/alice/screen"));
        subscriptions.insert(RELAY_A, &ns("room/alice"));

        // Act
        let deferred = ["room/alice/screen/hd", "room/alice/camera", "room/bob"]
            .map(|track_namespace| subscriptions.defer_withdrawal(RELAY_A, &ns(track_namespace)));
        let other_session = subscriptions.defer_withdrawal(RELAY_B, &ns("room/alice/screen/hd"));
        let withdrawn = subscriptions.finish_replacement(RELAY_A);

        // Assert: only room/alice/screen was replaced; nothing is deferred once it finishes
        assert_eq!(deferred, [true, false, false]);
        assert!(!other_session);
        assert_eq!(withdrawn, [ns("room/alice/screen/hd")]);
        assert!(!subscriptions.defer_withdrawal(RELAY_A, &ns("room/alice/screen/hd")));
    }

    #[test]
    fn removing_under_a_prefix_keeps_the_wanted_and_the_unrelated() {
        // Arrange
        let mut subscriptions = RelaySubscriptions::default();
        for track_namespace in ["room/alice", "room/bob", "lobby/carol"] {
            subscriptions.insert(RELAY_A, &ns(track_namespace));
        }

        // Act
        let released = subscriptions.remove_under_prefix(RELAY_A, &ns("room"), |track_namespace| {
            *track_namespace == ns("room/bob")
        });

        // Assert: only room/alice goes; room/bob is still wanted and lobby/carol lies elsewhere
        assert_eq!(released, [ns("room/alice")]);
        assert!(!subscriptions.remove(RELAY_A, &ns("room/alice")));
        assert!(subscriptions.remove(RELAY_A, &ns("room/bob")));
        assert!(subscriptions.remove(RELAY_A, &ns("lobby/carol")));
    }

    #[test]
    fn a_closed_session_drops_its_subscriptions_only() {
        // Arrange
        let mut subscriptions = RelaySubscriptions::default();
        subscriptions.insert(RELAY_A, &ns("room/alice"));
        subscriptions.insert(RELAY_B, &ns("room/alice"));

        // Act
        subscriptions.forget_session(RELAY_A);

        // Assert
        assert!(!subscriptions.remove(RELAY_A, &ns("room/alice")));
        assert!(subscriptions.remove(RELAY_B, &ns("room/alice")));
    }
}
