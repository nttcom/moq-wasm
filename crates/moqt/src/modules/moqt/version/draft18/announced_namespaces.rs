use std::collections::HashMap;

use crate::modules::moqt::control_plane::enums::RequestId;

/// The namespaces a SUBSCRIBE_NAMESPACE this side sent announced and no
/// NAMESPACE_DONE withdrew, with the Request ID each reached the application
/// under. Each change raises its event under the lock, so once the request
/// ended, the PUBLISH_NAMESPACE_DONEs its end raises are exactly for the
/// Request IDs `end` returned.
#[derive(Debug, Default)]
pub(super) struct AnnouncedNamespaces(std::sync::Mutex<Announced>);

#[derive(Debug, Default)]
struct Announced {
    namespaces: HashMap<Vec<String>, RequestId>,
    ended: bool,
}

impl AnnouncedNamespaces {
    /// Records `namespace` under the Request ID `announce` raises it with,
    /// unless it is recorded already. Returns `false` once the request ended.
    pub(super) fn announce(
        &self,
        namespace: Vec<String>,
        announce: impl FnOnce() -> RequestId,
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

    /// Forgets `namespace` and passes its Request ID to `withdraw`. Returns
    /// `None` once the request ended, and `Some(false)` when `namespace` was
    /// not announced.
    pub(super) fn withdraw(
        &self,
        namespace: &[String],
        withdraw: impl FnOnce(RequestId),
    ) -> Option<bool> {
        let mut announced = self.lock();
        if announced.ended {
            return None;
        }
        let request_id = announced.namespaces.remove(namespace);
        request_id.map(withdraw);
        Some(request_id.is_some())
    }

    /// Ends the request and returns the Request IDs of the namespaces it
    /// still announces, which `withdraw_all` withdraws.
    pub(super) fn end(&self) -> Vec<RequestId> {
        let mut announced = self.lock();
        announced.ended = true;
        announced.namespaces.values().copied().collect()
    }

    /// Also ends the request.
    pub(super) fn withdraw_all(&self, mut withdraw: impl FnMut(Vec<String>, RequestId)) {
        let mut announced = self.lock();
        announced.ended = true;
        for (namespace, request_id) in announced.namespaces.drain() {
            withdraw(namespace, request_id);
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Announced> {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use proptest::{collection::vec, prelude::*};

    use super::AnnouncedNamespaces;

    /// What a SUBSCRIBE_NAMESPACE stream hears or does, on one of three
    /// namespaces.
    #[derive(Debug, Clone, Copy)]
    enum NamespaceOp {
        Namespace(u8),
        NamespaceDone(u8),
        /// This side unsubscribes.
        End,
        /// The stream ends.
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
        /// `AnnouncedNamespaces` raises events like a map of announced
        /// namespaces until the request ends; afterwards it raises none,
        /// and withdrawing them all raises a withdrawal for exactly the
        /// Request IDs `end` reported.
        #[test]
        fn after_the_end_only_the_reported_namespaces_are_withdrawn(ops in namespace_ops()) {
            // Arrange
            let announced = AnnouncedNamespaces::default();
            let mut model: HashMap<Vec<String>, u64> = HashMap::new();
            let (mut ended, mut next_request_id) = (false, 0);
            let mut reported: Option<Vec<u64>> = None;

            for op in ops {
                let mut raised = Vec::new();

                // Act
                match op {
                    NamespaceOp::Namespace(n) => {
                        let namespace = vec![n.to_string()];
                        let accepted = announced.announce(namespace.clone(), || {
                            next_request_id += 1;
                            raised.push(next_request_id);
                            next_request_id
                        });
                        // Assert
                        prop_assert_eq!(accepted, !ended);
                        if !ended && !model.contains_key(&namespace) {
                            model.insert(namespace, next_request_id);
                        }
                    }
                    NamespaceOp::NamespaceDone(n) => {
                        let namespace = vec![n.to_string()];
                        let withdrawn = announced.withdraw(&namespace, |request_id| raised.push(request_id));
                        // Assert
                        let expected = (!ended).then(|| model.remove(&namespace));
                        prop_assert_eq!(withdrawn, expected.map(|id| id.is_some()));
                        prop_assert_eq!(&raised, &expected.flatten().into_iter().collect::<Vec<_>>());
                    }
                    NamespaceOp::End => {
                        let mut ids = announced.end();
                        ids.sort_unstable();
                        reported.get_or_insert(ids);
                        ended = true;
                    }
                    NamespaceOp::WithdrawAll => {
                        announced.withdraw_all(|_, request_id| raised.push(request_id));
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
