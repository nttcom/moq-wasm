use std::{collections::HashSet, sync::Arc, time::Duration};

use crate::{
    SessionEvent,
    modules::moqt::domains::connection::{PeerNamespace, PeerNamespaces},
};

/// What retired connections left of the peer's namespaces: all of it is
/// reported ended at one deadline, which every later retirement and move
/// restarts, so each new server gets the whole time to name it again.
#[derive(Default)]
pub(super) struct HeldNamespaceEnds {
    left: Vec<Arc<PeerNamespaces>>,
    deadline: Option<Duration>,
}

impl HeldNamespaceEnds {
    /// What `left` names too is dropped from the earlier records, so that
    /// many moves in a row neither pile up nor end a namespace repeatedly.
    pub(super) fn hold(&mut self, left: Arc<PeerNamespaces>, deadline: Duration) {
        let named = left.parts();
        self.left.retain(|earlier| {
            earlier.remove_all(&named);
            !earlier.is_empty()
        });
        self.left.push(left);
        self.deadline = Some(deadline);
    }

    /// Moves the deadline of what is held, if anything is.
    pub(super) fn restart(&mut self, deadline: Duration) {
        self.deadline = self.deadline.map(|_| deadline);
    }

    pub(super) fn remove(&mut self, namespace: &PeerNamespace) {
        for left in &self.left {
            left.remove(namespace);
        }
    }

    pub(super) fn next_deadline(&self) -> Option<Duration> {
        self.deadline
    }

    /// The events that end everything held that `live`, the parts of the live
    /// connections' records, does not name. Each identical one once: draft-14
    /// ends carry no Request ID to tell them apart.
    pub(super) fn take(&mut self, live: &HashSet<PeerNamespace>) -> Vec<SessionEvent> {
        self.deadline = None;
        let mut told = HashSet::new();
        self.left
            .drain(..)
            .flat_map(|left| {
                left.remove_all(live);
                left.take()
            })
            .filter(|end| told.insert(end.clone()))
            .map(|(namespace, request_id)| namespace.into_end(request_id))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use std::{collections::HashSet, sync::Arc, time::Duration};

    use proptest::{collection::vec, prelude::*};

    use super::HeldNamespaceEnds;
    use crate::{
        SessionEvent, TrackNamespace, Version,
        modules::moqt::domains::connection::{LogicalRequestId, PeerNamespace, PeerNamespaces},
        namespace::NamespaceInterest,
    };

    fn announced(name: u8) -> PeerNamespace {
        PeerNamespace::Announced(TrackNamespace::from([name.to_string()]))
    }

    fn left(version: Version, requests: &[(u64, PeerNamespace)]) -> Arc<PeerNamespaces> {
        let left = PeerNamespaces::new(version);
        for (request_id, namespace) in requests {
            left.insert(LogicalRequestId::new(*request_id), namespace.clone());
        }
        Arc::new(left)
    }

    fn names(ends: Vec<SessionEvent>) -> Vec<PeerNamespace> {
        ends.iter().filter_map(PeerNamespace::of).collect()
    }

    #[test]
    fn a_subscription_is_not_the_announcement_of_its_prefix() {
        // Arrange
        let subscribed =
            PeerNamespace::Subscribed(TrackNamespace::from(["0"]), NamespaceInterest::Namespaces);
        let mut held = HeldNamespaceEnds::default();
        held.hold(
            left(
                Version::Draft18,
                &[(1, announced(0)), (3, subscribed.clone())],
            ),
            Duration::ZERO,
        );

        // Act
        held.remove(&announced(0));

        // Assert
        assert_eq!(names(held.take(&HashSet::new())), [subscribed]);
    }

    #[test]
    fn a_restart_moves_the_deadline_only_while_something_is_held() {
        // Arrange
        let mut held = HeldNamespaceEnds::default();

        // Act
        held.restart(Duration::from_secs(1));
        let empty = held.next_deadline();
        held.hold(left(Version::Draft18, &[]), Duration::from_secs(2));
        held.restart(Duration::from_secs(3));

        // Assert
        assert_eq!(
            (empty, held.next_deadline()),
            (None, Some(Duration::from_secs(3)))
        );
    }

    #[test]
    fn a_record_whose_every_entry_a_newer_one_names_is_dropped() {
        // Arrange
        let mut held = HeldNamespaceEnds::default();

        // Act
        for request_id in [1, 3, 5] {
            held.hold(
                left(Version::Draft18, &[(request_id, announced(0))]),
                Duration::ZERO,
            );
        }

        // Assert
        assert_eq!(held.left.len(), 1);
    }

    #[derive(Debug, Clone)]
    enum Op {
        Hold(Vec<u8>),
        Remove(u8),
        Restart,
        Take { live: Vec<u8> },
    }

    fn ops() -> impl Strategy<Value = Vec<Op>> {
        let op = prop_oneof![
            vec(0..3u8, 0..4).prop_map(Op::Hold),
            (0..3u8).prop_map(Op::Remove),
            Just(Op::Restart),
            vec(0..3u8, 0..2).prop_map(|live| Op::Take { live }),
        ];
        vec(op, 0..24)
    }

    fn version() -> impl Strategy<Value = Version> {
        prop_oneof![Just(Version::Draft14), Just(Version::Draft18)]
    }

    proptest! {
        #[test]
        fn a_take_ends_what_is_held_and_named_by_nothing_newer_once_per_distinct_event(
            version in version(),
            ops in ops(),
        ) {
            // Arrange
            let mut held = HeldNamespaceEnds::default();
            let mut model: Vec<(u64, u8)> = Vec::new();
            let mut deadline = None;
            let mut next_request_id = 0;

            for (now, op) in ops.into_iter().enumerate() {
                let now = Duration::from_secs(now as u64);
                // Act
                match op {
                    Op::Hold(announcements) => {
                        model.retain(|(_, name)| !announcements.contains(name));
                        let requests: Vec<_> = announcements
                            .into_iter()
                            .map(|name| {
                                next_request_id += 1;
                                model.push((next_request_id, name));
                                (next_request_id, announced(name))
                            })
                            .collect();
                        held.hold(left(version, &requests), now);
                        deadline = Some(now);
                    }
                    Op::Remove(name) => {
                        held.remove(&announced(name));
                        model.retain(|(_, held_name)| *held_name != name);
                    }
                    Op::Restart => {
                        held.restart(now);
                        deadline = deadline.map(|_| now);
                    }
                    Op::Take { live } => {
                        model.retain(|(_, name)| !live.contains(name));
                        let live = live.into_iter().map(announced).collect();
                        let ends: Vec<(PeerNamespace, Option<u64>)> = held
                            .take(&live)
                            .into_iter()
                            .map(|end| match end {
                                SessionEvent::PublishNamespaceDone(done) => (
                                    PeerNamespace::Announced(done.track_namespace),
                                    done.request_id,
                                ),
                                other => panic!("unexpected end {other:?}"),
                            })
                            .collect();

                        // Assert
                        let mut expected = Vec::new();
                        for (request_id, name) in model.drain(..) {
                            let id = (version == Version::Draft18).then_some(request_id);
                            let end = (announced(name), id);
                            if !expected.contains(&end) {
                                expected.push(end);
                            }
                        }
                        prop_assert_eq!(ends, expected);
                        deadline = None;
                    }
                }
                prop_assert_eq!(held.next_deadline(), deadline);
            }
        }
    }
}
