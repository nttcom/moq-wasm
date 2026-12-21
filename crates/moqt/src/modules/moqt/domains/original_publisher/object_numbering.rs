use anyhow::{Context, Result, ensure};

use crate::object::Location;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GroupBoundary {
    /// Dropped when no group is open: a group must not start on it.
    Within,
    Next,
    At(u64),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Placement {
    pub location: Location,
    pub starts_group: bool,
    pub(crate) prior_group_id_gap: u64,
}

pub(super) struct ObjectNumbering {
    first_group_id: u64,
    largest: Option<Location>,
    closed: bool,
}

impl ObjectNumbering {
    pub(super) fn new(first_group_id: u64) -> Self {
        Self {
            first_group_id,
            largest: None,
            closed: false,
        }
    }

    pub(super) fn largest(&self) -> Option<Location> {
        self.largest
    }

    /// Closes the group of `largest`, if any: the next object must start a
    /// new group. Objects `Within` the closed group are dropped, and a later
    /// `At` of it is refused like any other group id not past `largest`.
    pub(super) fn end_group(&mut self) {
        if self.largest.is_some() {
            self.closed = true;
        }
    }

    #[cfg(test)]
    pub(super) fn is_closed(&self) -> bool {
        self.closed
    }

    /// Computes what `place` would return without changing the numbering.
    pub(super) fn preview(&self, boundary: GroupBoundary) -> Result<Option<Placement>> {
        match boundary {
            GroupBoundary::Within => self.preview_in_open_group(),
            GroupBoundary::Next => {
                let group_id = match self.largest {
                    None => self.first_group_id,
                    Some(largest) => largest
                        .group_id
                        .checked_add(1)
                        .context("no group follows group u64::MAX")?,
                };
                Ok(Some(Self::starting_group(group_id, 0)))
            }
            GroupBoundary::At(group_id) => {
                let gap = match self.largest {
                    None => 0,
                    Some(largest) => {
                        ensure!(
                            group_id > largest.group_id,
                            "group {group_id} does not follow the open group {}",
                            largest.group_id
                        );
                        group_id - largest.group_id - 1
                    }
                };
                Ok(Some(Self::starting_group(group_id, gap)))
            }
        }
    }

    /// Applies a `Placement` returned by `preview`.
    pub(super) fn commit(&mut self, placement: Placement) {
        self.largest = Some(placement.location);
        self.closed = false;
    }

    #[cfg(test)]
    pub(super) fn place(&mut self, boundary: GroupBoundary) -> Result<Option<Placement>> {
        let placement = self.preview(boundary)?;
        if let Some(placement) = placement {
            self.commit(placement);
        }
        Ok(placement)
    }

    fn preview_in_open_group(&self) -> Result<Option<Placement>> {
        if self.closed {
            return Ok(None);
        }
        let Some(largest) = self.largest else {
            return Ok(None);
        };
        let object_id = largest
            .object_id
            .checked_add(1)
            .context("no object follows object u64::MAX")?;
        Ok(Some(Placement {
            location: Location {
                group_id: largest.group_id,
                object_id,
            },
            starts_group: false,
            prior_group_id_gap: 0,
        }))
    }

    fn starting_group(group_id: u64, prior_group_id_gap: u64) -> Placement {
        Placement {
            location: Location {
                group_id,
                object_id: 0,
            },
            starts_group: true,
            prior_group_id_gap,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn placed(group_id: u64, object_id: u64, starts_group: bool) -> Option<Placement> {
        Some(Placement {
            location: Location {
                group_id,
                object_id,
            },
            starts_group,
            prior_group_id_gap: 0,
        })
    }

    #[test]
    fn drops_within_objects_until_a_group_is_open_and_numbers_objects_per_group() {
        // Arrange
        let mut numbering = ObjectNumbering::new(10);

        // Act
        let dropped = numbering.place(GroupBoundary::Within).unwrap();
        let first = numbering.place(GroupBoundary::Next).unwrap();
        let second = numbering.place(GroupBoundary::Within).unwrap();
        let next_group = numbering.place(GroupBoundary::Next).unwrap();

        // Assert
        assert_eq!(dropped, None);
        assert_eq!(first, placed(10, 0, true));
        assert_eq!(second, placed(10, 1, false));
        assert_eq!(next_group, placed(11, 0, true));
    }

    #[test]
    fn the_first_group_may_start_before_the_seed() {
        // Arrange
        let mut numbering = ObjectNumbering::new(500);

        // Act
        let first = numbering.place(GroupBoundary::At(8)).unwrap();
        let next = numbering.place(GroupBoundary::Next).unwrap();

        // Assert
        assert_eq!(first, placed(8, 0, true));
        assert_eq!(next, placed(9, 0, true));
    }

    #[test]
    fn chosen_group_ids_move_the_numbering_forward_and_may_not_go_back() {
        // Arrange
        let mut numbering = ObjectNumbering::new(5);
        numbering.place(GroupBoundary::At(8)).unwrap();

        // Act
        let skipped = numbering.place(GroupBoundary::At(12)).unwrap();
        let stale = numbering.place(GroupBoundary::At(12));
        let next = numbering.place(GroupBoundary::Next).unwrap();

        // Assert
        assert_eq!(
            skipped,
            Some(Placement {
                prior_group_id_gap: 3,
                ..placed(12, 0, true).unwrap()
            })
        );
        assert!(stale.is_err());
        assert_eq!(next, placed(13, 0, true));
    }

    #[test]
    fn the_largest_group_id_is_written_and_no_group_follows_it() {
        // Arrange
        let mut numbering = ObjectNumbering::new(0);

        // Act
        let last = numbering.place(GroupBoundary::At(u64::MAX)).unwrap();
        let within = numbering.place(GroupBoundary::Within).unwrap();
        let next = numbering.place(GroupBoundary::Next);

        // Assert: the failed `Next` leaves group u64::MAX open
        assert_eq!(last, placed(u64::MAX, 0, true));
        assert_eq!(within, placed(u64::MAX, 1, false));
        assert!(next.is_err());
        assert_eq!(
            numbering.largest(),
            Some(Location {
                group_id: u64::MAX,
                object_id: 1,
            })
        );
    }

    #[test]
    fn an_ended_group_takes_no_more_objects_and_the_next_group_starts_after_it() {
        // Arrange: ending without a group is a no-op
        let mut numbering = ObjectNumbering::new(10);
        numbering.end_group();
        assert!(!numbering.is_closed());

        // Act: close a group once, then again
        numbering.place(GroupBoundary::Next).unwrap();
        numbering.place(GroupBoundary::Within).unwrap();
        numbering.end_group();
        let after = numbering.largest();
        numbering.end_group();

        // Assert: `Within` is dropped, `At` of the ended group fails, and `Next` opens the next group
        assert!(numbering.is_closed());
        assert_eq!(
            after,
            Some(Location {
                group_id: 10,
                object_id: 1,
            })
        );
        assert_eq!(numbering.place(GroupBoundary::Within).unwrap(), None);
        assert!(numbering.place(GroupBoundary::At(10)).is_err());
        assert_eq!(
            numbering.place(GroupBoundary::Next).unwrap(),
            placed(11, 0, true)
        );
        assert!(!numbering.is_closed());
        assert!(numbering.place(GroupBoundary::At(11)).is_err());
    }

    mod properties {
        use proptest::{collection::vec, prelude::*};

        use super::super::*;

        fn group_id() -> impl Strategy<Value = u64> {
            prop_oneof![
                0..4u64,
                (1u64 << 62) - 2..=(1 << 62) + 1,
                u64::MAX - 3..=u64::MAX,
            ]
        }

        fn boundary() -> impl Strategy<Value = GroupBoundary> {
            prop_oneof![
                Just(GroupBoundary::Within),
                Just(GroupBoundary::Next),
                group_id().prop_map(GroupBoundary::At),
            ]
        }

        #[derive(Debug, Clone, Copy)]
        enum Action {
            Place(GroupBoundary),
            EndGroup,
        }

        fn action() -> impl Strategy<Value = Action> {
            prop_oneof![boundary().prop_map(Action::Place), Just(Action::EndGroup),]
        }

        proptest! {
            #[test]
            fn each_placement_follows_the_largest_object_and_ids_never_wrap(
                first_group_id in group_id(),
                boundaries in vec(boundary(), 1..32),
            ) {
                // Arrange
                let mut numbering = ObjectNumbering::new(first_group_id);

                for boundary in boundaries {
                    let before = numbering.largest();

                    // Act
                    let placed = numbering.place(boundary);

                    // Assert: a placement is the least Location its boundary allows after `before`; a failure changes nothing
                    let expected = match (boundary, before) {
                        (GroupBoundary::Within, None) => Some(None),
                        (GroupBoundary::Within, Some(largest)) => Some(Some((largest.group_id, largest.object_id + 1))),
                        (GroupBoundary::Next, None) => Some(Some((first_group_id, 0))),
                        (GroupBoundary::Next, Some(largest)) => largest.group_id.checked_add(1).map(|group_id| Some((group_id, 0))),
                        (GroupBoundary::At(group_id), largest) => largest
                            .is_none_or(|largest| group_id > largest.group_id)
                            .then_some(Some((group_id, 0))),
                    };
                    match (placed, expected) {
                        (Ok(placed), Some(expected)) => {
                            let placed = placed.map(|placement| {
                                prop_assert_eq!(placement.starts_group, placement.location.object_id == 0);
                                let gap = match (boundary, before) {
                                    (GroupBoundary::At(group_id), Some(largest)) => group_id - largest.group_id - 1,
                                    _ => 0,
                                };
                                prop_assert_eq!(placement.prior_group_id_gap, gap);
                                prop_assert!(before.is_none_or(|largest| placement.location > largest));
                                Ok((placement.location.group_id, placement.location.object_id))
                            }).transpose()?;
                            prop_assert_eq!(placed, expected);
                        }
                        (Err(_), None) => prop_assert_eq!(numbering.largest(), before),
                        (placed, expected) => prop_assert!(false, "{boundary:?} after {before:?}: {placed:?}, expected {expected:?}"),
                    }
                }
            }

            #[test]
            fn ended_groups_take_no_object_at_or_past_their_end(
                first_group_id in group_id(),
                actions in vec(action(), 0..48),
            ) {
                // Arrange
                let mut numbering = ObjectNumbering::new(first_group_id);
                let mut largest: Option<(u64, u64)> = None;
                let mut closed = false;
                let mut ended: Vec<(u64, u128)> = Vec::new();

                for action in actions {
                    match action {
                        Action::EndGroup => {
                            if let Some((group_id, object_id)) = largest
                                && !closed
                            {
                                closed = true;
                                ended.push((group_id, u128::from(object_id) + 1));
                            }

                            // Act
                            numbering.end_group();
                        }
                        Action::Place(boundary) => {
                            // Act
                            let placed = numbering.place(boundary);

                            // Assert: same result as a model of the open and closed states
                            let expected: Result<Option<(u64, u64)>, ()> = match boundary {
                                GroupBoundary::Within if closed => Ok(None),
                                GroupBoundary::Within => match largest {
                                    None => Ok(None),
                                    Some((group_id, object_id)) => object_id
                                        .checked_add(1)
                                        .map(|object_id| Some((group_id, object_id)))
                                        .ok_or(()),
                                },
                                GroupBoundary::Next => largest
                                    .map_or(Some(first_group_id), |(group_id, _)| group_id.checked_add(1))
                                    .map(|group_id| Some((group_id, 0)))
                                    .ok_or(()),
                                GroupBoundary::At(group_id) => largest
                                    .is_none_or(|(largest, _)| group_id > largest)
                                    .then_some(Some((group_id, 0)))
                                    .ok_or(()),
                            };
                            let actual = match &placed {
                                Ok(Some(placement)) => Ok(Some((
                                    placement.location.group_id,
                                    placement.location.object_id,
                                ))),
                                Ok(None) => Ok(None),
                                Err(_) => Err(()),
                            };
                            if actual != expected {
                                prop_assert!(
                                    false,
                                    "{boundary:?} after {largest:?}, closed {closed}: {actual:?}, expected {expected:?}"
                                );
                            }
                            if let Ok(Some((group_id, object_id))) = actual {
                                for &(ended_group, ended_object) in &ended {
                                    if group_id == ended_group {
                                        prop_assert!(
                                            u128::from(object_id) < ended_object,
                                            "placed ({group_id}, {object_id}) at or past End of Group ({ended_group}, {ended_object})"
                                        );
                                    }
                                }
                                largest = Some((group_id, object_id));
                                closed = false;
                            }
                        }
                    }

                    // Assert: the numbering's largest and open state follow the model; an ended group is closed
                    prop_assert_eq!(
                        numbering.largest().map(|location| (location.group_id, location.object_id)),
                        largest
                    );
                    prop_assert_eq!(numbering.is_closed(), closed);
                    for &(ended_group, ended_object) in &ended {
                        if let Some((group_id, object_id)) = largest
                            && group_id == ended_group
                        {
                            prop_assert!(u128::from(object_id) < ended_object);
                        }
                    }
                }
            }

            #[test]
            fn preview_then_commit_matches_place_and_an_uncommitted_preview_changes_nothing(
                first_group_id in group_id(),
                actions in vec(action(), 0..48),
            ) {
                // Arrange
                let mut placed = ObjectNumbering::new(first_group_id);
                let mut split = ObjectNumbering::new(first_group_id);
                let outcome = |result: &Result<Option<Placement>>| {
                    result
                        .as_ref()
                        .map(|placement| *placement)
                        .map_err(|_| ())
                };

                for action in actions {
                    match action {
                        Action::EndGroup => {
                            placed.end_group();
                            split.end_group();
                        }
                        Action::Place(boundary) => {
                            let before = (placed.largest(), placed.is_closed());

                            // Act
                            let placed_result = placed.place(boundary);
                            let preview = split.preview(boundary);
                            let uncommitted = split.preview(boundary);
                            let uncommitted_state = (split.largest(), split.is_closed());

                            // Assert: preview matches place, changes nothing until committed, and leaves the next preview unchanged
                            prop_assert_eq!(outcome(&preview), outcome(&placed_result));
                            prop_assert_eq!(outcome(&uncommitted), outcome(&placed_result));
                            prop_assert_eq!(uncommitted_state, before);
                            if let Ok(Some(placement)) = preview {
                                split.commit(placement);
                            }
                            prop_assert_eq!(
                                (split.largest(), split.is_closed()),
                                (placed.largest(), placed.is_closed())
                            );
                        }
                    }
                }
            }
        }
    }
}
