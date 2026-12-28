use std::collections::HashMap;

use crate::modules::moqt::domains::connection::WireRequestId;
use crate::modules::moqt::names::TrackNamespace;

#[derive(Debug, Default)]
pub(super) struct AnnouncedNamespaces(std::sync::Mutex<Announced>);

#[derive(Debug, Default)]
struct Announced {
    namespaces: HashMap<TrackNamespace, WireRequestId>,
    ended: bool,
}

impl AnnouncedNamespaces {
    pub(super) fn announce(
        &self,
        namespace: TrackNamespace,
        announce: impl FnOnce() -> WireRequestId,
    ) -> bool {
        let mut announced = self.lock();
        if announced.ended {
            return false;
        }
        announced
            .namespaces
            .entry(namespace)
            .or_insert_with(announce);
        true
    }

    pub(super) fn withdraw(
        &self,
        namespace: &TrackNamespace,
        withdraw: impl FnOnce(WireRequestId),
    ) -> Option<bool> {
        let mut announced = self.lock();
        if announced.ended {
            return None;
        }
        let request_id = announced.namespaces.remove(namespace);
        request_id.map(withdraw);
        Some(request_id.is_some())
    }

    pub(super) fn end(&self) -> Vec<WireRequestId> {
        let mut announced = self.lock();
        announced.ended = true;
        announced.namespaces.values().copied().collect()
    }

    pub(super) fn withdraw_all(&self, mut withdraw: impl FnMut(TrackNamespace, WireRequestId)) {
        let mut announced = self.lock();
        announced.ended = true;
        for (namespace, request_id) in announced.namespaces.drain() {
            withdraw(namespace, request_id);
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Announced> {
        self.0.lock().expect("announced namespaces poisoned")
    }
}

#[cfg(test)]
mod tests {
    use crate::modules::moqt::domains::connection::WireRequestId;
    use crate::modules::moqt::names::TrackNamespace;
    use std::collections::HashMap;

    use proptest::{collection::vec, prelude::*};

    use super::AnnouncedNamespaces;

    #[derive(Debug, Clone, Copy)]
    enum NamespaceOp {
        Namespace(u8),
        NamespaceDone(u8),
        End,
        WithdrawAll,
    }

    fn namespace_ops() -> impl Strategy<Value = Vec<NamespaceOp>> {
        let op = prop_oneof![
            3 => (0..3u8).prop_map(NamespaceOp::Namespace),
            2 => (0..3u8).prop_map(NamespaceOp::NamespaceDone),
            1 => Just(NamespaceOp::End),
            1 => Just(NamespaceOp::WithdrawAll),
        ];
        vec(op, 0..16)
    }

    proptest! {
        #[test]
        fn after_the_end_only_the_reported_namespaces_are_withdrawn(ops in namespace_ops()) {
            // Arrange
            let announced = AnnouncedNamespaces::default();
            let mut model: HashMap<TrackNamespace, u64> = HashMap::new();
            let (mut ended, mut next_request_id) = (false, 0);
            let mut reported: Option<Vec<u64>> = None;

            for op in ops {
                let mut raised = Vec::new();

                // Act
                match op {
                    NamespaceOp::Namespace(n) => {
                        let namespace = TrackNamespace::from([n.to_string()]);
                        let accepted = announced.announce(namespace.clone(), || {
                            next_request_id += 1;
                            raised.push(next_request_id);
                            WireRequestId::new(next_request_id)
                        });
                        // Assert
                        prop_assert_eq!(accepted, !ended);
                        if !ended && !model.contains_key(&namespace) {
                            model.insert(namespace, next_request_id);
                        }
                    }
                    NamespaceOp::NamespaceDone(n) => {
                        let namespace = TrackNamespace::from([n.to_string()]);
                        let withdrawn = announced.withdraw(&namespace, |request_id| raised.push(request_id.get()));
                        // Assert
                        let expected = (!ended).then(|| model.remove(&namespace));
                        prop_assert_eq!(withdrawn, expected.map(|id| id.is_some()));
                        prop_assert_eq!(&raised, &expected.flatten().into_iter().collect::<Vec<_>>());
                    }
                    NamespaceOp::End => {
                        let mut ids = announced.end();
                        ids.sort_unstable();
                        reported.get_or_insert(ids.into_iter().map(|id| id.get()).collect());
                        ended = true;
                    }
                    NamespaceOp::WithdrawAll => {
                        announced.withdraw_all(|_, request_id| raised.push(request_id.get()));
                        raised.sort_unstable();
                        // Assert
                        let mut expected: Vec<u64> = model.drain().map(|(_, id)| id).collect();
                        expected.sort_unstable();
                        prop_assert_eq!(&raised, &expected);
                        if let Some(reported) = reported.take() {
                            prop_assert_eq!(&raised, &reported);
                        }
                        reported = Some(Vec::new());
                        ended = true;
                    }
                }
                // Assert: no announcement once ended
                if ended {
                    prop_assert!(matches!(op, NamespaceOp::WithdrawAll) || raised.is_empty());
                }
            }
        }
    }
}
