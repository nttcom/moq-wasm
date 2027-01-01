use std::collections::BTreeSet;

/// Request IDs one endpoint used. It takes them two apart (draft-18 §10.1), so
/// the run from its first ID is kept as its end, and only the IDs that arrived
/// ahead of a missing one are listed.
#[derive(Debug)]
pub(super) struct RequestIdSet {
    /// The lowest ID of the endpoint's parity not in the set.
    missing: u64,
    ahead: BTreeSet<u64>,
}

impl RequestIdSet {
    pub(super) fn new(first_request_id: u64) -> Self {
        Self {
            missing: first_request_id,
            ahead: BTreeSet::new(),
        }
    }

    /// `false` when the set already holds `request_id`, or it is not of the
    /// endpoint's parity.
    pub(super) fn insert(&mut self, request_id: u64) -> bool {
        if !self.has_parity(request_id) || request_id < self.missing {
            return false;
        }
        let inserted = self.ahead.insert(request_id);
        while self.ahead.remove(&self.missing) {
            self.missing += 2;
        }
        inserted
    }

    pub(super) fn contains(&self, request_id: u64) -> bool {
        self.has_parity(request_id)
            && (request_id < self.missing || self.ahead.contains(&request_id))
    }

    /// The lowest ID of the endpoint's parity above every one in the set.
    pub(super) fn past_largest(&self) -> u64 {
        self.ahead
            .last()
            .map_or(self.missing, |largest| largest + 2)
    }

    fn has_parity(&self, request_id: u64) -> bool {
        request_id % 2 == self.missing % 2
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use proptest::prelude::*;

    use super::RequestIdSet;

    proptest! {
        #[test]
        fn matches_a_set_of_every_id_and_lists_only_those_after_a_gap(
            first in 0u64..2,
            ids in proptest::collection::vec(0u64..40, 0..64),
        ) {
            // Arrange
            let mut set = RequestIdSet::new(first);
            let mut model = BTreeSet::new();

            for id in ids {
                // Act
                let inserted = set.insert(id);
                let expected = id % 2 == first && model.insert(id);

                // Assert
                prop_assert_eq!(inserted, expected);
                for probe in 0..44 {
                    prop_assert_eq!(set.contains(probe), model.contains(&probe));
                }
                prop_assert_eq!(
                    set.past_largest(),
                    model.last().map_or(first, |largest| largest + 2)
                );
                let missing = (first..).step_by(2).find(|id| !model.contains(id)).unwrap();
                prop_assert_eq!(set.ahead.len(), model.range(missing..).count());
            }
        }
    }
}
