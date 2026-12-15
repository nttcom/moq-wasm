use tokio::sync::oneshot;

pub(crate) struct GroupCutover {
    current_start: u64,
    /// The newest group handed out by the previous connection.
    newest: Option<u64>,
    state: Cutover,
}

enum Cutover {
    Waiting {
        cut_over: Option<oneshot::Sender<()>>,
    },
    At(u64),
}

impl GroupCutover {
    pub(crate) fn waiting_after(
        newest: Option<u64>,
        current_start: u64,
        cut_over: oneshot::Sender<()>,
    ) -> Self {
        Self {
            current_start,
            newest,
            state: Cutover::Waiting {
                cut_over: Some(cut_over),
            },
        }
    }

    /// Returns whether the previous connection may be released: no group
    /// before the cutover may be owed. Releasing an idle previous connection
    /// only drops the cutover signal, so its next group still races the new
    /// connection's.
    pub(crate) fn release_previous(&mut self) -> bool {
        let cutover = match &self.state {
            Cutover::Waiting { .. } => self.cutover_after(self.newest),
            Cutover::At(cutover) => *cutover,
        };
        if self.newest.is_some_and(|newest| newest + 1 < cutover) {
            return false;
        }
        if let Cutover::Waiting { cut_over } = &mut self.state {
            cut_over.take();
        }
        true
    }

    pub(crate) fn take_previous(&mut self, group_id: u64) -> bool {
        let takes = match &self.state {
            Cutover::At(cutover) => group_id < *cutover,
            Cutover::Waiting { .. } => true,
        };
        if takes {
            self.newest = Some(self.newest.map_or(group_id, |newest| newest.max(group_id)));
        }
        takes
    }

    pub(crate) fn take_current(&mut self, group_id: u64) -> bool {
        let fixed = match &self.state {
            Cutover::At(cutover) => Some(*cutover),
            Cutover::Waiting { .. } => None,
        };
        let cutover = match fixed {
            Some(cutover) => cutover,
            None => {
                let cutover = self.cutover_after(self.newest);
                if let Cutover::Waiting { cut_over } = &mut self.state {
                    cut_over.take();
                }
                self.state = Cutover::At(cutover);
                cutover
            }
        };
        group_id >= cutover
    }

    fn cutover_after(&self, newest: Option<u64>) -> u64 {
        newest
            .map_or(0, |newest| newest + 1)
            .max(self.current_start)
    }

    #[cfg(test)]
    fn cutover(&self) -> Option<u64> {
        match self.state {
            Cutover::Waiting { .. } => None,
            Cutover::At(cutover) => Some(cutover),
        }
    }

    #[cfg(test)]
    fn is_cut_over(&self) -> bool {
        self.cutover().is_some()
    }
}

#[cfg(test)]
mod model_based_tests;

#[cfg(test)]
mod tests {
    use super::*;

    fn waiting_after(newest: Option<u64>, current_start: u64) -> GroupCutover {
        GroupCutover::waiting_after(newest, current_start, oneshot::channel().0)
    }

    fn migrating_after(groups: &[u64]) -> GroupCutover {
        waiting_after(groups.iter().copied().max(), 0)
    }

    #[test]
    fn the_first_newer_group_start_on_the_new_session_is_the_cutover() {
        // Arrange
        let mut cutover = migrating_after(&[1]);

        // Act
        let previous_tail = cutover.take_previous(1);
        let current_start = cutover.take_current(2);
        let late_previous_tail = cutover.take_previous(1);
        let previous_cutover_group = cutover.take_previous(2);
        let current_rest = cutover.take_current(2);

        // Assert
        assert!(previous_tail);
        assert!(current_start);
        assert!(cutover.is_cut_over());
        assert!(late_previous_tail);
        assert!(!previous_cutover_group);
        assert!(current_rest);
    }

    #[test]
    fn groups_the_previous_session_already_delivered_stay_with_it() {
        // Arrange
        let mut cutover = migrating_after(&[1]);
        assert!(cutover.take_previous(2));

        // Act
        let current_old_group = cutover.take_current(2);
        let previous_rest = cutover.take_previous(2);
        let current_next_group = cutover.take_current(3);

        // Assert
        assert!(!current_old_group);
        assert!(previous_rest);
        assert!(current_next_group);
    }

    #[test]
    fn a_group_joined_after_its_start_is_left_to_the_previous_session() {
        // Arrange: the current subscription joins group 2 mid-way
        let mut cutover = waiting_after(Some(1), 3);

        // Act
        let current_mid_group = cutover.take_current(2);
        let previous_group = cutover.take_previous(2);
        let current_next_group = cutover.take_current(3);

        // Assert
        assert!(!current_mid_group);
        assert!(cutover.is_cut_over());
        assert!(previous_group);
        assert!(current_next_group);
    }

    #[test]
    fn a_group_the_current_session_joined_mid_way_is_left_to_the_previous_session() {
        // Arrange: the current subscription delivers whole groups from group 3
        let mut cutover = waiting_after(Some(1), 3);

        // Act
        let current_joined_group = cutover.take_current(2);
        let previous_group = cutover.take_previous(2);
        let current_next_group = cutover.take_current(3);

        // Assert
        assert!(!current_joined_group);
        assert!(previous_group);
        assert!(current_next_group);
    }

    #[test]
    fn a_previous_session_that_always_delivers_first_still_hands_over() {
        // Arrange
        let mut cutover = migrating_after(&[1]);
        assert!(cutover.take_previous(2));

        // Act
        let current_same_group = cutover.take_current(2);
        let previous_next_group = cutover.take_previous(3);
        let current_next_group = cutover.take_current(3);

        // Assert
        assert!(!current_same_group);
        assert!(!previous_next_group);
        assert!(current_next_group);
    }

    #[test]
    fn a_released_previous_session_keeps_the_group_arriving_next_there() {
        // Arrange: the previous session went idle between groups
        let mut cutover = waiting_after(Some(1), 0);

        // Act
        let released = cutover.release_previous();
        let previous_next_group = cutover.take_previous(2);
        let current_same_group = cutover.take_current(2);
        let current_next_group = cutover.take_current(3);

        // Assert: releasing the previous session does not fix the cutover
        assert!(released);
        assert!(previous_next_group);
        assert!(!current_same_group);
        assert!(cutover.is_cut_over());
        assert!(current_next_group);
    }

    #[test]
    fn the_previous_session_is_kept_while_it_owes_a_group_before_the_current_start() {
        // Arrange: the new subscription starts at group 3, so only the
        // previous one can deliver group 2
        let mut cutover = waiting_after(Some(1), 3);

        // Act: the new session starts at group 3 before the previous one
        // delivers group 2
        let current_first_group = cutover.take_current(3);
        let released_while_owing = cutover.release_previous();
        let previous_owed_group = cutover.take_previous(2);
        let released_after_owes = cutover.release_previous();

        // Assert
        assert!(current_first_group);
        assert!(!released_while_owing);
        assert!(previous_owed_group);
        assert!(released_after_owes);
    }

    #[test]
    fn a_group_the_current_session_delivers_whole_after_a_later_one_is_kept() {
        // Arrange: the current subscription delivers whole groups from group 2
        let mut cutover = waiting_after(Some(1), 2);

        // Act: group 3's stream overtakes group 2's
        let current_later_group = cutover.take_current(3);
        let current_start = cutover.take_current(2);

        // Assert
        assert!(current_later_group);
        assert!(current_start);
    }

    #[test]
    fn the_previous_session_is_kept_for_the_groups_before_the_current_start() {
        // Arrange: the current subscription starts at group 3
        let mut cutover = waiting_after(Some(1), 3);

        // Act
        let released_owing = cutover.release_previous();
        let previous_owed_group = cutover.take_previous(2);
        let released_after_it = cutover.release_previous();
        let current_start = cutover.take_current(3);

        // Assert
        assert!(!released_owing);
        assert!(previous_owed_group);
        assert!(released_after_it);
        assert!(current_start);
    }

    #[test]
    fn a_current_subscription_without_a_whole_group_keeps_the_previous_one() {
        // Arrange: the migration passes u64::MAX when the current one
        // delivers no whole group
        let mut cutover = waiting_after(Some(1), u64::MAX);

        // Act
        let released = cutover.release_previous();
        let previous_next_group = cutover.take_previous(2);

        // Assert
        assert!(!released);
        assert!(previous_next_group);
        assert!(!cutover.is_cut_over());
    }

    #[test]
    fn releasing_after_the_cutover_keeps_it() {
        // Arrange: the current subscription delivers whole groups from group 3
        let mut cutover = waiting_after(Some(1), 3);
        assert!(cutover.take_current(3));

        // Act
        cutover.release_previous();
        let previous_tail = cutover.take_previous(2);
        let current_group = cutover.take_current(3);

        // Assert
        assert!(previous_tail);
        assert!(current_group);
    }

    #[test]
    fn groups_a_lagging_relay_delivers_again_are_dropped() {
        // Arrange: the previous session handed out up to group 5 and its
        // connection closed; the current relay lags and delivers whole
        // groups from group 3
        let mut cutover = waiting_after(Some(5), 3);

        // Act
        let current_delivered_group = cutover.take_current(4);
        let current_next_group = cutover.take_current(6);

        // Assert
        assert!(!current_delivered_group);
        assert!(current_next_group);
    }

    #[test]
    fn groups_numbered_lower_on_the_new_session_are_taken_once_past_the_newest_handed_out() {
        // Arrange: the publisher numbered the groups on the new session lower
        let mut cutover = waiting_after(Some(10), 4);

        // Act
        let current_start = cutover.take_current(4);
        let current_past_newest = cutover.take_current(11);

        // Assert
        assert!(!current_start);
        assert!(current_past_newest);
    }

    mod properties {
        use std::collections::{BTreeSet, HashMap};

        use proptest::{collection::vec, option, prelude::*};
        use tokio::sync::oneshot::{self, error::TryRecvError};

        use super::{super::GroupCutover, waiting_after};

        const GROUPS: u64 = 10;

        #[derive(Debug, Clone)]
        enum Event {
            Previous { group_id: u64 },
            Current { group_id: u64 },
            ReleasePrevious,
        }

        #[derive(Debug, Clone)]
        struct Migration {
            newest: Option<u64>,
            joined: u64,
            joins_mid_way: bool,
            events: Vec<Event>,
        }

        impl Migration {
            fn current_start(&self) -> u64 {
                self.joined + u64::from(self.joins_mid_way)
            }
        }

        fn migration() -> impl Strategy<Value = Migration> {
            (option::of(0..6u64), 0..6u64, any::<bool>()).prop_flat_map(
                |(newest, joined, joins_mid_way)| {
                    let event = prop_oneof![
                        4 => (0..GROUPS).prop_map(|group_id| Event::Previous { group_id }),
                        4 => (joined..joined + 4).prop_map(|group_id| Event::Current { group_id }),
                        1 => Just(Event::ReleasePrevious),
                    ];
                    vec(event, 0..24).prop_map(move |events| Migration {
                        newest,
                        joined,
                        joins_mid_way,
                        events,
                    })
                },
            )
        }

        proptest! {
            #[test]
            fn each_group_comes_whole_from_one_subscription(migration in migration()) {
                // Arrange
                let current_start = migration.current_start();
                let mut cutover = waiting_after(migration.newest, current_start);
                let mut previous_taken: BTreeSet<u64> =
                    (0..migration.newest.map_or(0, |newest| newest + 1)).collect();
                let mut current_taken = BTreeSet::new();
                let mut decisions = HashMap::new();

                for event in migration.events {
                    match event {
                        Event::Previous { group_id } => {
                            // Act
                            let taken = cutover.take_previous(group_id);

                            // Assert: a subscription either takes every
                            // object of a group or none
                            prop_assert_eq!(*decisions.entry(group_id).or_insert(taken), taken);
                            if taken {
                                prop_assert!(!current_taken.contains(&group_id), "group {} taken from both", group_id);
                                previous_taken.insert(group_id);
                            }
                        }
                        Event::Current { group_id } => {
                            // Act
                            let taken = cutover.take_current(group_id);

                            // Assert: the current subscription takes exactly
                            // the groups it delivers whole that the previous
                            // one has not overtaken, in whatever order they
                            // arrive
                            let delivered_whole = group_id >= current_start;
                            let overtaken = previous_taken.last().is_some_and(|newest| group_id <= *newest);
                            prop_assert_eq!(taken, delivered_whole && !overtaken, "group {}", group_id);
                            if taken {
                                current_taken.insert(group_id);
                            }
                        }
                        Event::ReleasePrevious => {
                            // Act
                            let _ = cutover.release_previous();
                        }
                    }
                }
            }

            #[test]
            fn a_fixed_cutover_separates_the_subscriptions_and_is_signalled(migration in migration()) {
                // Arrange
                let (cut_over, mut cut_over_receiver) = oneshot::channel();
                let mut cutover = GroupCutover::waiting_after(
                    migration.newest,
                    migration.current_start(),
                    cut_over,
                );
                let mut previous_taken: BTreeSet<u64> =
                    (0..migration.newest.map_or(0, |newest| newest + 1)).collect();
                let mut current_taken = BTreeSet::new();
                let mut released = false;

                for event in migration.events {
                    // Act
                    match event {
                        Event::Previous { group_id } => {
                            if cutover.take_previous(group_id) {
                                previous_taken.insert(group_id);
                            }
                        }
                        Event::Current { group_id } => {
                            if cutover.take_current(group_id) {
                                current_taken.insert(group_id);
                            }
                        }
                        Event::ReleasePrevious => {
                            released |= cutover.release_previous();
                        }
                    }

                    // Assert: the cutover is signalled when it is fixed or
                    // the previous subscription is released, and a fixed
                    // cutover lies above every group taken from the previous
                    // subscription and at or below every group taken from the
                    // current one
                    let signalled = matches!(cut_over_receiver.try_recv(), Err(TryRecvError::Closed));
                    prop_assert_eq!(signalled, cutover.is_cut_over() || released);
                    if let Some(cut) = cutover.cutover() {
                        prop_assert!(
                            previous_taken.iter().all(|group_id| *group_id < cut),
                            "previous groups {:?} not before cutover {}", previous_taken, cut
                        );
                        prop_assert!(
                            current_taken.iter().all(|group_id| *group_id >= cut),
                            "current groups {:?} not from cutover {}", current_taken, cut
                        );
                    }
                }
            }
        }
    }
}
