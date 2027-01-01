use std::{
    collections::{BTreeMap, HashSet},
    sync::{Mutex, MutexGuard},
};

use super::LogicalRequestId;
use crate::{
    SessionEvent, TrackNamespace,
    modules::{
        extensions::mutex::lock_ignoring_poison,
        moqt::control_plane::handler::{
            publish_namespace_done_handler::PublishNamespaceDoneHandler,
            unsubscribe_namespace_handler::UnsubscribeNamespaceHandler,
        },
        moqt::version::Version,
    },
    namespace::NamespaceInterest,
};

/// A namespace the peer announced, or a namespace subscription it made.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) enum PeerNamespace {
    Announced(TrackNamespace),
    Subscribed(TrackNamespace, NamespaceInterest),
}

impl PeerNamespace {
    /// What `event` announces, subscribes or ends.
    pub(crate) fn of(event: &SessionEvent) -> Option<Self> {
        Some(match event {
            SessionEvent::PublishNamespace(handler) => {
                Self::Announced(handler.track_namespace.clone())
            }
            SessionEvent::PublishNamespaceDone(handler) => {
                Self::Announced(handler.track_namespace.clone())
            }
            SessionEvent::SubscribeNameSpace(handler) => {
                Self::Subscribed(handler.track_namespace_prefix.clone(), handler.interest)
            }
            SessionEvent::UnsubscribeNamespace(handler) => {
                Self::Subscribed(handler.track_namespace_prefix.clone(), handler.interest)
            }
            _ => return None,
        })
    }

    /// Whether both name the same: the announcement of one namespace, or
    /// subscriptions to one prefix that ask for something in common.
    fn overlaps(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Announced(namespace), Self::Announced(other)) => namespace == other,
            (Self::Subscribed(prefix, interest), Self::Subscribed(other, other_interest)) => {
                prefix == other
                    && ((interest.includes_namespaces() && other_interest.includes_namespaces())
                        || (interest.includes_tracks() && other_interest.includes_tracks()))
            }
            _ => false,
        }
    }

    /// What to look this up by in a set: two that overlap share a part.
    fn parts(&self) -> Vec<Self> {
        match self {
            Self::Subscribed(prefix, NamespaceInterest::NamespacesAndTracks) => {
                [NamespaceInterest::Namespaces, NamespaceInterest::Tracks]
                    .map(|interest| Self::Subscribed(prefix.clone(), interest))
                    .to_vec()
            }
            single => vec![single.clone()],
        }
    }

    /// The event that tells the application this ended.
    pub(crate) fn into_end(self, request_id: Option<u64>) -> SessionEvent {
        match self {
            Self::Announced(track_namespace) => {
                SessionEvent::PublishNamespaceDone(PublishNamespaceDoneHandler {
                    track_namespace,
                    request_id,
                })
            }
            Self::Subscribed(track_namespace_prefix, interest) => {
                SessionEvent::UnsubscribeNamespace(UnsubscribeNamespaceHandler {
                    track_namespace_prefix,
                    interest,
                    request_id,
                })
            }
        }
    }
}

/// The peer's announcements and namespace subscriptions on one connection that
/// the application was told of and that neither side has ended or refused.
#[derive(Debug)]
pub(crate) struct PeerNamespaces {
    version: Version,
    requests: Mutex<BTreeMap<LogicalRequestId, PeerNamespace>>,
}

impl PeerNamespaces {
    pub(crate) fn new(version: Version) -> Self {
        Self {
            version,
            requests: Mutex::default(),
        }
    }

    /// Records what `event` announces or subscribes, or removes what it ends.
    /// Returns whether the record changed: an end of something no longer in it
    /// was already told or refused.
    pub(crate) fn apply(&self, event: &SessionEvent) -> bool {
        let Some(namespace) = PeerNamespace::of(event) else {
            return false;
        };
        match event {
            SessionEvent::PublishNamespace(handler) => {
                self.insert(LogicalRequestId::new(handler.request_id()), namespace);
                true
            }
            SessionEvent::SubscribeNameSpace(handler) => {
                self.insert(LogicalRequestId::new(handler.request_id()), namespace);
                true
            }
            SessionEvent::PublishNamespaceDone(PublishNamespaceDoneHandler {
                request_id: Some(request_id),
                ..
            })
            | SessionEvent::UnsubscribeNamespace(UnsubscribeNamespaceHandler {
                request_id: Some(request_id),
                ..
            }) => self.remove_request(LogicalRequestId::new(*request_id)),
            _ => self.remove(&namespace),
        }
    }

    pub(crate) fn insert(&self, request_id: LogicalRequestId, namespace: PeerNamespace) {
        self.requests().insert(request_id, namespace);
    }

    pub(crate) fn remove_request(&self, request_id: LogicalRequestId) -> bool {
        self.requests().remove(&request_id).is_some()
    }

    /// Removes every request for what `namespace` names: draft-14 ends one by
    /// that, not by its Request ID.
    pub(crate) fn remove(&self, namespace: &PeerNamespace) -> bool {
        let mut requests = self.requests();
        let before = requests.len();
        requests.retain(|_, held| !held.overlaps(namespace));
        requests.len() != before
    }

    /// The parts of everything in the record.
    pub(crate) fn parts(&self) -> HashSet<PeerNamespace> {
        self.requests()
            .values()
            .flat_map(PeerNamespace::parts)
            .collect()
    }

    /// `remove` for everything `parts` came from.
    pub(crate) fn remove_all(&self, parts: &HashSet<PeerNamespace>) {
        self.requests()
            .retain(|_, held| !held.parts().iter().any(|part| parts.contains(part)));
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.requests().is_empty()
    }

    /// The prefix update of the namespace subscription `request_id` was
    /// accepted.
    pub(crate) fn move_subscription(&self, request_id: LogicalRequestId, prefix: TrackNamespace) {
        if let Some(PeerNamespace::Subscribed(subscribed, _)) = self.requests().get_mut(&request_id)
        {
            *subscribed = prefix;
        }
    }

    pub(crate) fn contains(&self, namespace: &PeerNamespace) -> bool {
        self.requests()
            .values()
            .any(|held| held.overlaps(namespace))
    }

    /// What is left, with the Request ID the event that ends it carries
    /// (`None` on draft-14), in the order of the Request IDs.
    pub(crate) fn take(&self) -> Vec<(PeerNamespace, Option<u64>)> {
        std::mem::take(&mut *self.requests())
            .into_iter()
            .map(|(request_id, namespace)| {
                let end_request_id = (self.version == Version::Draft18).then_some(request_id.get());
                (namespace, end_request_id)
            })
            .collect()
    }

    fn requests(&self) -> MutexGuard<'_, BTreeMap<LogicalRequestId, PeerNamespace>> {
        lock_ignoring_poison(&self.requests)
    }
}

#[cfg(test)]
mod tests {
    use super::{LogicalRequestId, PeerNamespace, PeerNamespaces, PublishNamespaceDoneHandler};
    use crate::{SessionEvent, TrackNamespace, Version, namespace::NamespaceInterest};

    #[test]
    fn an_end_with_a_request_id_removes_only_that_request() {
        // Arrange: one namespace, announced twice
        let namespace = TrackNamespace::from(["a"]);
        let record = PeerNamespaces::new(Version::Draft18);
        for request_id in [1, 3] {
            record.insert(
                LogicalRequestId::new(request_id),
                PeerNamespace::Announced(namespace.clone()),
            );
        }

        // Act
        let end = SessionEvent::PublishNamespaceDone(PublishNamespaceDoneHandler {
            track_namespace: namespace.clone(),
            request_id: Some(1),
        });
        let removed = (record.apply(&end), record.apply(&end));

        // Assert
        assert_eq!(removed, (true, false));
        assert_eq!(
            record.take(),
            [(PeerNamespace::Announced(namespace), Some(3))]
        );
    }

    #[test]
    fn two_overlap_exactly_when_they_share_a_part() {
        // Arrange
        let all: Vec<_> = ["a", "b"]
            .map(|name| TrackNamespace::from([name]))
            .into_iter()
            .flat_map(|name| {
                let subscribed = [
                    NamespaceInterest::Namespaces,
                    NamespaceInterest::Tracks,
                    NamespaceInterest::NamespacesAndTracks,
                ]
                .map(|interest| PeerNamespace::Subscribed(name.clone(), interest));
                [PeerNamespace::Announced(name)]
                    .into_iter()
                    .chain(subscribed)
            })
            .collect();

        for one in &all {
            for other in &all {
                // Act
                let shared = one.parts().iter().any(|part| other.parts().contains(part));

                // Assert
                assert_eq!(one.overlaps(other), shared, "{one:?} {other:?}");
            }
        }
    }
}
