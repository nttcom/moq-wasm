use std::{fmt, time::Duration};

use moqt::{object::Location, subscribe::FilterType};
use tokio::sync::watch;

use crate::modules::domain::object_cursor::ObjectCursor;

/// How many updates have turned Forward from 0 to 1.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) struct Resumes(u64);

/// The bare number: `DeliveryControl` is logged with `?`.
impl fmt::Debug for Resumes {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

impl Resumes {
    pub(crate) const ZERO: Self = Self(0);

    fn next(self) -> Self {
        Self(self.0 + 1)
    }
}

/// The part of a downstream subscription a SUBSCRIBE_UPDATE / REQUEST_UPDATE
/// can change (draft-14 §9.10, draft-18 §10.9.1), shared by its registration
/// and its egress runner.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct DeliveryControl {
    pub(crate) subscriber_priority: u8,
    pub(crate) forward: bool,
    /// An update was taken and is not applied yet. Nothing is sent, skipped
    /// or ended on meanwhile, as what arrives since it was taken may be owed
    /// only under what it sets; a send task that holds unsent objects stays
    /// for them.
    pub(crate) resuming: bool,
    pub(crate) start: Option<Location>,
    /// The first group past the subscription; `None` is open-ended.
    pub(crate) end_group_exclusive: Option<u64>,
    /// The track's Largest Object when delivery started or last restarted.
    /// Delivery restarted by an update (a Start Location moved back,
    /// draft-18 §10.9.1, or Forward turned on) sends only the objects after
    /// it, as a new subscription would; FETCH serves the rest.
    pub(crate) largest_at_restart: Option<Location>,
    pub(crate) restarts: u64,
    /// A stream opened before the latest resume is not continued: Forward 0
    /// sends no object (draft-14 §5.1, draft-18 §5.1), even when egress never
    /// saw it.
    pub(crate) resumes: Resumes,
    /// The subscriber's DELIVERY TIMEOUT (draft-14 §9.2.1.2): how long after
    /// the relay received an object it is still worth sending. `None` sends
    /// every object.
    pub(crate) delivery_timeout: Option<Duration>,
}

impl DeliveryControl {
    /// An AbsoluteRange End Group is the last group included (§9.7).
    pub(crate) fn new(
        subscriber_priority: u8,
        forward: bool,
        filter_type: &FilterType,
        largest: Option<Location>,
    ) -> Self {
        let end_group_exclusive = match filter_type {
            FilterType::AbsoluteRange { end_group, .. } => end_group.checked_add(1),
            _ => None,
        };
        Self {
            subscriber_priority,
            forward,
            resuming: false,
            start: filter_type.start_location(largest),
            end_group_exclusive,
            largest_at_restart: largest,
            restarts: 0,
            resumes: Resumes::ZERO,
            delivery_timeout: None,
        }
    }

    /// A zero DELIVERY TIMEOUT sets no timeout (draft-18 §8).
    pub(crate) fn with_delivery_timeout(self, timeout: Option<Duration>) -> Self {
        Self {
            delivery_timeout: timeout.filter(|timeout| !timeout.is_zero()),
            ..self
        }
    }

    /// `end_group_plus_one` is the SUBSCRIBE_UPDATE field; 0 means open-ended
    /// (§9.10).
    #[cfg(test)]
    pub(crate) fn from_subscribe_update(
        forward: bool,
        start: Location,
        end_group_plus_one: u64,
    ) -> Self {
        Self {
            subscriber_priority: 128,
            forward,
            resuming: false,
            start: Some(start),
            end_group_exclusive: (end_group_plus_one != 0).then_some(end_group_plus_one),
            largest_at_restart: None,
            restarts: 0,
            resumes: Resumes::ZERO,
            delivery_timeout: None,
        }
    }

    pub(crate) fn requested(
        &self,
        subscriber_priority: u8,
        forward: bool,
        filter: Option<FilterType>,
        largest: Option<Location>,
    ) -> Self {
        let range = match filter {
            Some(filter) => Self::new(subscriber_priority, forward, &filter, largest),
            None => *self,
        };
        Self {
            subscriber_priority,
            forward,
            resuming: false,
            largest_at_restart: largest,
            restarts: self.restarts,
            resumes: self.resumes,
            delivery_timeout: self.delivery_timeout,
            ..range
        }
    }

    pub(crate) fn widens_to(&self, requested: &Self) -> bool {
        let end_moves_out = match (self.end_group_exclusive, requested.end_group_exclusive) {
            (Some(current), Some(requested)) => requested > current,
            (Some(_), None) => true,
            (None, _) => false,
        };
        starts_before(requested.start, self.start) || end_moves_out
    }

    pub(crate) fn contains_group(&self, group_id: u64) -> bool {
        self.start.is_some_and(|start| group_id >= start.group_id) && !self.is_past_end(group_id)
    }

    pub(crate) fn is_past_end(&self, group_id: u64) -> bool {
        self.end_group_exclusive.is_some_and(|end| group_id >= end)
    }

    /// Whether a task held for `group_id` may continue: the group passed End
    /// Group, or Forward is on and the group is inside the subscription.
    pub(crate) fn releases_held(&self, group_id: u64) -> bool {
        self.is_past_end(group_id) || (self.forward && self.contains_group(group_id))
    }

    pub(crate) fn apply_update(&mut self, requested: DeliveryControl) {
        let restarts = starts_before(requested.start, self.start);
        let resumes = !self.forward && requested.forward;
        let largest_at_restart = if restarts || resumes {
            requested.largest_at_restart
        } else {
            self.largest_at_restart
        };
        *self = Self {
            largest_at_restart,
            restarts: self.restarts + u64::from(restarts),
            resumes: if resumes {
                self.resumes.next()
            } else {
                self.resumes
            },
            ..requested
        };
    }

    pub(crate) fn resume_object_id(&self, group_id: u64, unsent: ObjectCursor) -> Option<u64> {
        let resumed = match self.largest_at_restart {
            Some(largest) if group_id < largest.group_id => return None,
            Some(largest) if group_id == largest.group_id => {
                unsent.max(ObjectCursor::after(largest.object_id))
            }
            _ => unsent,
        };
        let start = self.start.filter(|start| start.group_id == group_id);
        let first = start.map_or(ObjectCursor::At(0), |start| {
            ObjectCursor::At(start.object_id)
        });
        resumed.max(first).object_id()
    }
}

/// Holds a downstream delivery as `resuming` until dropped. Applying an update
/// to it ends that too.
pub(crate) struct ResumingDelivery(watch::Sender<DeliveryControl>);

impl ResumingDelivery {
    pub(crate) fn mark(sender: watch::Sender<DeliveryControl>) -> Self {
        sender.send_modify(|control| control.resuming = true);
        Self(sender)
    }
}

impl Drop for ResumingDelivery {
    fn drop(&mut self) {
        self.0
            .send_if_modified(|control| std::mem::take(&mut control.resuming));
    }
}

pub(crate) fn starts_before(start: Option<Location>, other: Option<Location>) -> bool {
    match (start, other) {
        (Some(start), Some(other)) => start < other,
        (Some(_), None) => true,
        (None, _) => false,
    }
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;
    use crate::modules::test_support::{
        location_strategies::id_near_bounds, relay_harness::fixtures::location,
    };

    #[test]
    fn a_resume_given_up_leaves_the_delivery_paused() {
        // Arrange
        let paused = DeliveryControl::new(128, false, &FilterType::LargestObject, None);
        let sender = watch::Sender::new(paused);
        let resuming = ResumingDelivery::mark(sender.clone());
        assert!(sender.borrow().resuming);

        // Act
        drop(resuming);

        // Assert
        assert_eq!(*sender.borrow(), paused);
    }

    fn location_near_bounds() -> impl Strategy<Value = Location> {
        (id_near_bounds(), id_near_bounds())
            .prop_map(|(group_id, object_id)| location(group_id, object_id))
    }

    fn bounded(start: Location, end_group_plus_one: u64) -> DeliveryControl {
        DeliveryControl::from_subscribe_update(true, start, end_group_plus_one)
    }

    fn restarted_at(mut control: DeliveryControl, largest: Option<Location>) -> DeliveryControl {
        control.apply_update(control.requested(128, false, None, None));
        control.apply_update(control.requested(128, true, None, largest));
        control
    }

    #[test]
    fn start_follows_the_filter_and_the_largest_location() {
        // Arrange
        let largest = Some(location(5, 3));

        // Act
        let control = DeliveryControl::new(128, true, &FilterType::NextGroupStart, largest);

        // Assert
        assert_eq!(control.start, Some(location(6, 0)));
        assert_eq!(control.end_group_exclusive, None);
    }

    #[test]
    fn next_group_start_in_the_largest_group_contains_no_group() {
        // Act
        let control = DeliveryControl::new(
            128,
            true,
            &FilterType::NextGroupStart,
            Some(location(u64::MAX, 3)),
        );

        // Assert
        assert_eq!(control.start, None);
        assert!(!control.contains_group(u64::MAX));
    }

    #[test]
    fn a_start_that_delivers_nothing_follows_every_location() {
        // Arrange
        let empty =
            DeliveryControl::new(128, true, &FilterType::LargestObject, Some(Location::MAX));
        let last = FilterType::AbsoluteStart {
            location: Location::MAX,
        };

        // Act
        let requested = empty.requested(128, true, Some(last), Some(Location::MAX));

        // Assert: a start at the last Location moves back, which restarts delivery from past the Largest Object
        assert!(empty.widens_to(&requested));
        assert!(!requested.widens_to(&empty));
    }

    #[test]
    fn absolute_range_includes_its_end_group() {
        // Arrange
        let filter_type = FilterType::AbsoluteRange {
            location: location(2, 0),
            end_group: 4,
        };

        // Act
        let control = DeliveryControl::new(128, true, &filter_type, None);

        // Assert
        assert!(control.contains_group(4));
        assert!(!control.contains_group(5));
        assert!(!control.contains_group(1));
    }

    #[test]
    fn a_held_group_resumes_when_forward_is_on_inside_the_range_or_past_end() {
        // Arrange
        let inside = DeliveryControl::new(
            128,
            true,
            &FilterType::AbsoluteStart {
                location: location(1, 0),
            },
            None,
        );
        let mut paused = inside;
        paused.forward = false;
        let mut past_end = inside;
        past_end.end_group_exclusive = Some(2);

        // Act / Assert
        assert!(inside.releases_held(1));
        assert!(!inside.releases_held(0));
        assert!(!paused.releases_held(1));
        assert!(past_end.releases_held(2));
        assert!(past_end.releases_held(1));
    }

    #[test]
    fn absolute_range_ending_at_the_largest_group_id_includes_it() {
        // Arrange
        let filter_type = FilterType::AbsoluteRange {
            location: location(2, 0),
            end_group: u64::MAX,
        };

        // Act
        let control = DeliveryControl::new(128, true, &filter_type, None);

        // Assert
        assert!(control.contains_group(u64::MAX));
    }

    #[test]
    fn subscribe_update_end_group_zero_is_open_ended() {
        // Arrange / Act
        let control = DeliveryControl::from_subscribe_update(true, location(0, 0), 0);

        // Assert
        assert_eq!(control.end_group_exclusive, None);
    }

    #[test]
    fn subscribe_update_end_group_excludes_its_value() {
        // Arrange / Act
        let control = DeliveryControl::from_subscribe_update(true, location(0, 0), 5);

        // Assert
        assert!(control.contains_group(4));
        assert!(!control.contains_group(5));
    }

    #[test]
    fn narrowing_update_moves_start_and_end() {
        // Arrange
        let mut control = DeliveryControl::new(128, true, &FilterType::LargestObject, None);
        let filter = FilterType::AbsoluteRange {
            location: location(3, 1),
            end_group: 7,
        };
        let requested = control.requested(128, true, Some(filter), None);

        // Act
        let widens = control.widens_to(&requested);
        control.apply_update(requested);

        // Assert
        assert!(!widens);
        assert_eq!(control, bounded(location(3, 1), 8));
    }

    #[test]
    fn moving_the_start_back_or_the_end_out_widens() {
        // Arrange
        let control = bounded(location(3, 0), 8);
        let earlier_start = FilterType::AbsoluteRange {
            location: location(2, 0),
            end_group: 6,
        };
        let open_end = FilterType::AbsoluteStart {
            location: location(3, 0),
        };
        let ending_in = |end_group| FilterType::AbsoluteRange {
            location: location(3, 0),
            end_group,
        };

        // Act
        let start_back = control.requested(128, true, Some(earlier_start), None);
        let end_open = control.requested(128, true, Some(open_end), None);
        let end_out = control.requested(128, true, Some(ending_in(8)), None);
        let end_in = control.requested(128, true, Some(ending_in(6)), None);

        // Assert: an End Group moved in narrows the subscription
        assert!(control.widens_to(&start_back));
        assert!(control.widens_to(&end_open));
        assert!(control.widens_to(&end_out));
        assert!(!control.widens_to(&end_in));
    }

    #[test]
    fn an_update_with_a_filter_keeps_the_delivery_timeout() {
        // Arrange
        let timeout = Some(Duration::from_secs(1));
        let mut control = bounded(location(3, 0), 8).with_delivery_timeout(timeout);
        let filter = FilterType::AbsoluteStart {
            location: location(4, 0),
        };

        // Act
        control.apply_update(control.requested(128, true, Some(filter), None));

        // Assert
        assert_eq!(control.delivery_timeout, timeout);
    }

    #[test]
    fn moving_the_start_back_counts_a_restart() {
        // Arrange
        let mut control = bounded(location(3, 0), 8);
        let earlier_start = FilterType::AbsoluteStart {
            location: location(2, 0),
        };
        let later_start = FilterType::AbsoluteStart {
            location: location(4, 0),
        };

        // Act
        control.apply_update(control.requested(128, true, Some(later_start), None));
        let after_narrowing = control.restarts;
        control.apply_update(control.requested(128, true, Some(earlier_start), None));

        // Assert
        assert_eq!((after_narrowing, control.restarts), (0, 1));
    }

    #[test]
    fn a_subgroup_continues_past_the_largest_object_at_the_update() {
        // Arrange
        let control = DeliveryControl::new(128, true, &FilterType::LargestObject, None);

        // Act
        let control = restarted_at(control, Some(location(4, 2)));

        // Assert
        assert_eq!(control.resume_object_id(3, ObjectCursor::At(7)), None);
        assert_eq!(control.resume_object_id(4, ObjectCursor::At(1)), Some(3));
        assert_eq!(control.resume_object_id(4, ObjectCursor::At(5)), Some(5));
        assert_eq!(control.resume_object_id(5, ObjectCursor::At(0)), Some(0));
    }

    #[test]
    fn nothing_of_a_group_follows_a_largest_object_at_the_largest_object_id() {
        // Arrange
        let control = DeliveryControl::new(128, true, &FilterType::LargestObject, None);

        // Act
        let control = restarted_at(control, Some(location(4, u64::MAX)));
        let last = restarted_at(
            DeliveryControl::new(128, true, &FilterType::LargestObject, None),
            Some(Location::MAX),
        );

        // Assert
        assert_eq!(control.resume_object_id(4, ObjectCursor::At(7)), None);
        assert_eq!(control.resume_object_id(5, ObjectCursor::At(0)), Some(0));
        assert_eq!(last.resume_object_id(u64::MAX, ObjectCursor::At(7)), None);
    }

    #[test]
    fn a_subgroup_that_sent_the_largest_object_id_does_not_resume() {
        // Arrange
        let control = DeliveryControl::new(128, true, &FilterType::LargestObject, None);
        let control = restarted_at(control, Some(location(4, 2)));

        // Act
        let resumed = control.resume_object_id(5, ObjectCursor::after(u64::MAX));

        // Assert
        assert_eq!(resumed, None);
    }

    #[test]
    fn a_subgroup_does_not_resume_before_a_start_moved_forward() {
        // Arrange
        let control = DeliveryControl::new(128, true, &FilterType::LargestObject, None);
        let mut control = restarted_at(control, Some(location(4, 2)));
        let start = FilterType::AbsoluteStart {
            location: location(4, 6),
        };

        // Act
        control.apply_update(control.requested(128, true, Some(start), Some(location(4, 5))));

        // Assert
        assert_eq!(control.resume_object_id(4, ObjectCursor::At(3)), Some(6));
        assert_eq!(control.resume_object_id(4, ObjectCursor::At(7)), Some(7));
        assert_eq!(control.resume_object_id(5, ObjectCursor::At(0)), Some(0));
    }

    proptest! {
        #[test]
        fn a_subgroup_resumes_at_the_first_object_after_the_largest_object(
            (largest, group_id) in location_near_bounds().prop_flat_map(|largest| {
                let near = prop_oneof![
                    Just(largest.group_id),
                    Just(largest.group_id.saturating_sub(1)),
                    Just(largest.group_id.saturating_add(1)),
                    id_near_bounds(),
                ];
                (Just(largest), near)
            }),
            object_id in id_near_bounds(),
        ) {
            // Arrange
            let control = DeliveryControl::new(128, true, &FilterType::LargestObject, None);
            let control = restarted_at(control, Some(largest));
            let model = [Some(object_id), largest.object_id.checked_add(1)]
                .into_iter()
                .flatten()
                .filter(|&id| id >= object_id && location(group_id, id) > largest)
                .min();

            // Act
            let resumed = control.resume_object_id(group_id, ObjectCursor::At(object_id));

            // Assert
            prop_assert_eq!(resumed, model);
        }
    }

    #[test]
    fn turning_forward_on_counts_a_resume() {
        // Arrange
        let mut control = DeliveryControl::new(128, true, &FilterType::LargestObject, None);

        // Act
        control.apply_update(control.requested(128, false, None, None));
        let paused = control.resumes;
        control.apply_update(control.requested(128, true, None, Some(location(4, 2))));

        // Assert
        assert_eq!(
            (paused, control.resumes),
            (Resumes::ZERO, Resumes::ZERO.next())
        );
    }

    #[test]
    fn an_update_without_a_filter_keeps_the_range_and_takes_forward() {
        // Arrange
        let control = bounded(location(3, 0), 8);

        // Act
        let requested = control.requested(128, false, None, Some(location(5, 2)));

        // Assert
        assert!(!control.widens_to(&requested));
        assert_eq!(
            (
                requested.forward,
                requested.start,
                requested.end_group_exclusive
            ),
            (false, Some(location(3, 0)), Some(8))
        );
        assert_eq!(requested.largest_at_restart, Some(location(5, 2)));
    }

    #[test]
    fn a_priority_only_update_keeps_the_largest_object_at_the_last_restart() {
        // Arrange
        let mut control =
            DeliveryControl::new(128, true, &FilterType::LargestObject, Some(location(0, 0)));
        control.apply_update(control.requested(128, false, None, None));
        control.apply_update(control.requested(128, true, None, Some(location(0, 0))));
        let requested = control.requested(7, true, None, Some(location(0, 1)));

        // Act
        control.apply_update(requested);

        // Assert
        assert_eq!(control.subscriber_priority, 7);
        assert_eq!(control.largest_at_restart, Some(location(0, 0)));
        assert_eq!(control.resume_object_id(0, ObjectCursor::At(1)), Some(1));
    }

    #[test]
    fn an_update_takes_the_subscriber_priority_and_keeps_the_range() {
        // Arrange
        let mut control = bounded(location(3, 0), 8);

        // Act
        control.apply_update(control.requested(7, true, None, None));

        // Assert
        assert_eq!(control.subscriber_priority, 7);
        assert_eq!(
            (control.start, control.end_group_exclusive),
            (Some(location(3, 0)), Some(8))
        );
        assert_eq!((control.restarts, control.resumes), (0, Resumes::ZERO));
    }

    #[test]
    fn a_relative_filter_in_an_update_starts_from_the_current_largest_object() {
        // Arrange
        let control =
            DeliveryControl::new(128, true, &FilterType::LargestObject, Some(location(1, 0)));

        // Act
        let requested = control.requested(
            128,
            true,
            Some(FilterType::NextGroupStart),
            Some(location(5, 2)),
        );

        // Assert
        assert_eq!(requested.start, Some(location(6, 0)));
    }
}
