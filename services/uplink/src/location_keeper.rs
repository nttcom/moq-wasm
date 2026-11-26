use moqt::{object::Location, publish::GroupBoundary};

/// Places objects copied from one track onto another at the locations they
/// had. The target's `Origin` numbers a group's objects itself, from 0, so
/// an object keeps its location only when its group is started at the
/// source's group id and every object before it in the group was copied.
#[derive(Debug, Default)]
pub(crate) struct LocationKeeper {
    /// The group being copied and the object id expected next in it.
    open: Option<Location>,
    last_group: Option<u64>,
}

impl LocationKeeper {
    /// How to write the object at `location`; `None` when it cannot keep its
    /// location: the copy joined its group after the group's first object,
    /// an object before it in the group is missing, or its group is not
    /// after the groups already copied.
    pub(crate) fn place(&mut self, location: Location) -> Option<GroupBoundary> {
        if location.object_id == 0 && self.last_group.is_none_or(|last| location.group_id > last) {
            self.last_group = Some(location.group_id);
            self.open = Some(Location {
                group_id: location.group_id,
                object_id: 1,
            });
            return Some(GroupBoundary::At(location.group_id));
        }
        match &mut self.open {
            Some(next) if *next == location => {
                next.object_id += 1;
                Some(GroupBoundary::Within)
            }
            _ => {
                self.open = None;
                None
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;

    fn at(group_id: u64, object_id: u64) -> Location {
        Location {
            group_id,
            object_id,
        }
    }

    /// The location the target's `Origin` gives each written object.
    #[derive(Default)]
    struct Numbering {
        open: Option<Location>,
    }

    impl Numbering {
        fn place(&mut self, boundary: GroupBoundary) -> Location {
            let location = match (boundary, self.open) {
                (GroupBoundary::At(group_id), _) => at(group_id, 0),
                (GroupBoundary::Within, Some(open)) => at(open.group_id, open.object_id + 1),
                (boundary, open) => panic!("unexpected {boundary:?} after {open:?}"),
            };
            self.open = Some(location);
            location
        }
    }

    #[test]
    fn skips_the_rest_of_a_group_joined_late() {
        // Arrange
        let mut keeper = LocationKeeper::default();

        // Act
        let placed =
            [at(7, 3), at(7, 4), at(8, 0), at(8, 1)].map(|location| keeper.place(location));

        // Assert
        assert_eq!(
            placed,
            [
                None,
                None,
                Some(GroupBoundary::At(8)),
                Some(GroupBoundary::Within)
            ]
        );
    }

    #[test]
    fn skips_the_rest_of_a_group_after_a_missing_object() {
        // Arrange
        let mut keeper = LocationKeeper::default();

        // Act
        let placed =
            [at(5, 0), at(5, 2), at(5, 3), at(6, 0)].map(|location| keeper.place(location));

        // Assert
        assert_eq!(
            placed,
            [
                Some(GroupBoundary::At(5)),
                None,
                None,
                Some(GroupBoundary::At(6))
            ]
        );
    }

    /// Source tracks as groups of objects: the group id step to the next
    /// group (0 repeats a group), its object count, and the objects lost on
    /// the way, by index.
    fn received() -> impl Strategy<Value = Vec<Location>> {
        let group = (0_u64..3, 1_u64..6, prop::collection::vec(0_u64..6, 0..2));
        (0_u64..4, prop::collection::vec(group, 0..8)).prop_map(|(first_object, groups)| {
            let mut group_id = 100;
            let mut received = Vec::new();
            for (index, (step, count, lost)) in groups.into_iter().enumerate() {
                group_id += step;
                let start = if index == 0 { first_object } else { 0 };
                received.extend(
                    (start..count)
                        .filter(|object_id| !lost.contains(object_id))
                        .map(|object_id| at(group_id, object_id)),
                );
            }
            received
        })
    }

    proptest! {
        #[test]
        fn every_written_object_keeps_its_location(received in received()) {
            // Arrange
            let mut keeper = LocationKeeper::default();
            let mut numbering = Numbering::default();
            let mut last_written = None;

            for location in received {
                // Act
                let Some(boundary) = keeper.place(location) else { continue };

                // Assert: written at its own location, after every location written before
                prop_assert_eq!(numbering.place(boundary), location);
                prop_assert!(last_written < Some(location), "{location:?} after {last_written:?}");
                last_written = Some(location);
            }
        }

        #[test]
        fn writes_each_object_of_a_new_group_that_arrived_whole(received in received()) {
            // Arrange
            let mut keeper = LocationKeeper::default();

            for (index, location) in received.iter().enumerate() {
                // Act
                let placed = keeper.place(*location);

                // Assert: the group's objects up to this one arrived in a row, after older groups only
                let first = index.checked_sub(location.object_id as usize);
                let whole = first.is_some_and(|first| {
                    received[first..=index]
                        .iter()
                        .enumerate()
                        .all(|(object_id, earlier)| *earlier == at(location.group_id, object_id as u64))
                        && received[..first]
                            .iter()
                            .all(|earlier| earlier.group_id < location.group_id)
                });
                if whole {
                    prop_assert!(placed.is_some(), "{location:?} was skipped");
                }
            }
        }
    }
}
