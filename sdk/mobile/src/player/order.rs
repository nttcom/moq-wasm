//! Audio object order gates, ported from the browser player's
//! `groupOrderGate.ts` (groups on their own streams) and `objectOrderGate.ts`
//! (datagrams). A missing object holds the newer ones for a bounded time, so
//! audio is decoded in order and a late packet still plays.

use std::collections::BTreeMap;

use moq_wasm::ReceivedObject;

/// One received audio object with the local time it arrived.
pub(crate) type AudioItem = (ReceivedObject, i64);

/// The order gate of one audio subscription: by group for subgroup streams,
/// by object for datagrams.
pub(crate) enum AudioOrder {
    Groups(GroupOrderGate<AudioItem>),
    Objects(ObjectOrderGate<AudioItem>),
}

impl AudioOrder {
    pub(crate) fn new(datagram: bool) -> Self {
        if datagram {
            Self::Objects(ObjectOrderGate::new())
        } else {
            Self::Groups(GroupOrderGate::new())
        }
    }

    pub(crate) fn push(&mut self, object: ReceivedObject, arrival_micros: i64) -> Vec<AudioItem> {
        let (group_id, object_id) = (object.group_id, object.object_id);
        let item = (object, arrival_micros);
        match self {
            Self::Groups(gate) => gate.push(group_id, item, arrival_micros),
            Self::Objects(gate) => gate.push(group_id, object_id, item, arrival_micros),
        }
    }

    pub(crate) fn end_group(&mut self, group_id: u64) -> Vec<AudioItem> {
        match self {
            Self::Groups(gate) => gate.end_group(group_id),
            Self::Objects(_) => Vec::new(),
        }
    }

    pub(crate) fn release_due(&mut self, now_micros: i64) -> Vec<AudioItem> {
        match self {
            Self::Groups(gate) => gate.release_due(now_micros),
            Self::Objects(gate) => gate.release_due(now_micros),
        }
    }

    pub(crate) fn deadline(&self) -> Option<i64> {
        match self {
            Self::Groups(gate) => gate.deadline(),
            Self::Objects(gate) => gate.deadline(),
        }
    }
}

const GROUP_HOLD_MICROS: i64 = 100_000;
const REORDER_HOLD_MICROS: i64 = 20_000;

struct HeldGroup<T> {
    held_at_micros: i64,
    terminal: bool,
    objects: Vec<T>,
}

/// Releases the objects of a track on subgroup streams in group order. The
/// head of a newer group waits until the open group ends or 100 ms pass.
pub(crate) struct GroupOrderGate<T> {
    open: Option<u64>,
    held: BTreeMap<u64, HeldGroup<T>>,
}

impl<T> GroupOrderGate<T> {
    pub(crate) fn new() -> Self {
        Self {
            open: None,
            held: BTreeMap::new(),
        }
    }

    /// Takes one object of `group_id` and returns the objects to release in
    /// order; a newer group is held.
    pub(crate) fn push(&mut self, group_id: u64, object: T, now_micros: i64) -> Vec<T> {
        if let Some(open) = self.open
            && group_id > open
        {
            let held = self.held.entry(group_id).or_insert_with(|| HeldGroup {
                held_at_micros: now_micros,
                terminal: false,
                objects: Vec::new(),
            });
            held.objects.push(object);
            return Vec::new();
        }
        self.open.get_or_insert(group_id);
        vec![object]
    }

    /// The group ended; releases what follows it.
    pub(crate) fn end_group(&mut self, group_id: u64) -> Vec<T> {
        match self.open {
            Some(open) if group_id == open => self.advance(),
            Some(open) if group_id > open => {
                if let Some(held) = self.held.get_mut(&group_id) {
                    held.terminal = true;
                }
                Vec::new()
            }
            _ => Vec::new(),
        }
    }

    /// Releases the earliest held group once its hold expired.
    pub(crate) fn release_due(&mut self, now_micros: i64) -> Vec<T> {
        if self
            .deadline()
            .is_some_and(|deadline| deadline <= now_micros)
        {
            self.advance()
        } else {
            Vec::new()
        }
    }

    pub(crate) fn deadline(&self) -> Option<i64> {
        self.held
            .values()
            .next()
            .map(|held| held.held_at_micros.saturating_add(GROUP_HOLD_MICROS))
    }

    fn advance(&mut self) -> Vec<T> {
        let mut released = Vec::new();
        loop {
            let Some((group_id, held)) = self.held.pop_first() else {
                self.open = None;
                return released;
            };
            self.open = Some(group_id);
            released.extend(held.objects);
            if !held.terminal {
                return released;
            }
        }
    }
}

/// Releases the objects of a track sent in datagrams in location order. An
/// object whose predecessor has not arrived waits up to 20 ms; one at or
/// before a location already released is dropped.
pub(crate) struct ObjectOrderGate<T> {
    last: Option<(u64, u64)>,
    /// By `(group ID, object ID)`: when it was held, and the object.
    held: BTreeMap<(u64, u64), (i64, T)>,
}

impl<T> ObjectOrderGate<T> {
    pub(crate) fn new() -> Self {
        Self {
            last: None,
            held: BTreeMap::new(),
        }
    }

    pub(crate) fn push(
        &mut self,
        group_id: u64,
        object_id: u64,
        object: T,
        now_micros: i64,
    ) -> Vec<T> {
        let location = (group_id, object_id);
        if self.last.is_some_and(|last| location <= last) || self.held.contains_key(&location) {
            return Vec::new();
        }
        let mut released = Vec::new();
        if self.last.is_none_or(|last| follows(location, last)) {
            self.last = Some(location);
            released.push(object);
            self.drain(&mut released);
        } else {
            self.held.insert(location, (now_micros, object));
        }
        released
    }

    /// Releases one held object and what follows it once it has waited its
    /// hold.
    pub(crate) fn release_due(&mut self, now_micros: i64) -> Vec<T> {
        let mut released = Vec::new();
        while self
            .deadline()
            .is_some_and(|deadline| deadline <= now_micros)
            && let Some((location, (_, object))) = self.held.pop_first()
        {
            self.last = Some(location);
            released.push(object);
            self.drain(&mut released);
        }
        released
    }

    pub(crate) fn deadline(&self) -> Option<i64> {
        self.held
            .values()
            .map(|(held_at_micros, _)| held_at_micros.saturating_add(REORDER_HOLD_MICROS))
            .min()
    }

    fn drain(&mut self, released: &mut Vec<T>) {
        while let Some(first) = self.held.first_entry()
            && self.last.is_some_and(|last| follows(*first.key(), last))
        {
            self.last = Some(*first.key());
            released.push(first.remove().1);
        }
    }
}

fn follows(location: (u64, u64), last: (u64, u64)) -> bool {
    if location.0 == last.0 {
        last.1.checked_add(1) == Some(location.1)
    } else {
        location.0 > last.0 && location.1 == 0
    }
}

#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, BTreeSet};

    use proptest::prelude::*;

    use super::*;

    #[test]
    fn a_later_group_waits_until_the_open_group_ends() {
        // Arrange
        let mut gate = GroupOrderGate::new();
        assert_eq!(gate.push(1, (1, 0), 0), [(1, 0)]);

        // Act: groups arrive out of order
        let held = gate.push(2, (2, 0), 10_000);
        let released = gate.end_group(1);
        let tail = gate.end_group(2);

        // Assert
        assert!(held.is_empty());
        assert_eq!(released, [(2, 0)]);
        assert!(tail.is_empty());
    }

    #[test]
    fn a_late_object_of_the_open_group_plays_before_the_held_group() {
        // Arrange
        let mut gate = GroupOrderGate::new();
        gate.push(1, (1, 0), 0);
        gate.push(2, (2, 0), 10_000);

        // Act: the group 1 tail arrives late, and its end follows
        let late = gate.push(1, (1, 1), 20_000);
        let released = gate.end_group(1);

        // Assert
        assert_eq!(late, [(1, 1)]);
        assert_eq!(released, [(2, 0)]);
    }

    #[test]
    fn without_a_group_end_the_head_of_a_later_group_waits_100_ms() {
        // Arrange
        let mut gate = GroupOrderGate::new();
        gate.push(1, (1, 0), 0);
        gate.push(2, (2, 0), 40_000);

        // Act
        let before = gate.release_due(139_999);
        let due = gate.deadline();
        let after = gate.release_due(140_000);

        // Assert
        assert!(before.is_empty());
        assert_eq!(due, Some(140_000));
        assert_eq!(after, [(2, 0)]);
    }

    #[test]
    fn ending_a_held_group_releases_it_and_the_next_one() {
        // Arrange
        let mut gate = GroupOrderGate::new();
        gate.push(1, (1, 0), 0);
        gate.push(2, (2, 0), 10_000);
        gate.push(3, (3, 0), 20_000);
        assert_eq!(gate.end_group(2), Vec::<(u64, u64)>::new());

        // Act
        let released = gate.end_group(1);

        // Assert
        assert_eq!(released, [(2, 0), (3, 0)]);
    }

    #[test]
    fn a_datagram_object_the_network_reordered_is_released_before_the_one_that_overtook_it() {
        // Arrange
        let mut gate = ObjectOrderGate::new();
        assert_eq!(gate.push(1, 0, (1, 0), 0), [(1, 0)]);
        assert!(gate.push(1, 2, (1, 2), 1_000).is_empty());

        // Act
        let released = gate.push(1, 1, (1, 1), 19_999);

        // Assert
        assert_eq!(released, [(1, 1), (1, 2)]);
    }

    #[test]
    fn the_object_after_a_lost_one_is_released_after_20_ms() {
        // Arrange
        let mut gate = ObjectOrderGate::new();
        gate.push(1, 0, (1, 0), 0);
        gate.push(1, 2, (1, 2), 1_000);
        gate.push(1, 3, (1, 3), 1_001);

        // Act
        let before = gate.release_due(20_999);
        let deadline = gate.deadline();
        let after = gate.release_due(21_000);

        // Assert
        assert!(before.is_empty());
        assert_eq!(deadline, Some(21_000));
        assert_eq!(after, [(1, 2), (1, 3)]);
    }

    #[test]
    fn a_later_object_keeps_its_own_hold_when_an_earlier_gap_fills() {
        // Arrange: object 2 waits for 1, object 4 waits for 3
        let mut gate = ObjectOrderGate::new();
        gate.push(1, 0, (1, 0), 0);
        gate.push(1, 2, (1, 2), 0);
        gate.push(1, 4, (1, 4), 15_000);

        // Act
        let filled = gate.push(1, 1, (1, 1), 15_000);
        let before = gate.release_due(34_999);
        let due = gate.release_due(35_000);

        // Assert
        assert_eq!(filled, [(1, 1), (1, 2)]);
        assert!(before.is_empty());
        assert_eq!(due, [(1, 4)]);
    }

    #[test]
    fn an_object_arriving_after_a_later_one_was_released_is_dropped() {
        // Arrange
        let mut gate = ObjectOrderGate::new();
        gate.push(1, 0, (1, 0), 0);
        gate.push(1, 2, (1, 2), 1_000);
        assert_eq!(gate.release_due(21_000), [(1, 2)]);

        // Act: the late object and a duplicate arrive
        let late = gate.push(1, 1, (1, 1), 22_000);
        let duplicate = gate.push(1, 2, (1, 2), 22_000);

        // Assert
        assert!(late.is_empty());
        assert!(duplicate.is_empty());
    }

    #[test]
    fn the_first_object_of_a_later_group_is_released_at_once() {
        // Arrange
        let mut gate = ObjectOrderGate::new();
        gate.push(1, 0, (1, 0), 0);
        gate.push(1, 1, (1, 1), 1_000);

        // Act
        let released = gate.push(2, 0, (2, 0), 2_000);

        // Assert
        assert_eq!(released, [(2, 0)]);
    }

    #[derive(Clone, Debug)]
    enum Step {
        Push(u64, u64),
        EndGroup(u64),
        Wait,
    }

    /// Steps with the time that passes before each, around both holds.
    fn steps() -> impl Strategy<Value = Vec<(i64, Step)>> {
        let elapsed = prop_oneof![
            Just(0),
            Just(REORDER_HOLD_MICROS - 1),
            Just(REORDER_HOLD_MICROS),
            Just(GROUP_HOLD_MICROS - 1),
            Just(GROUP_HOLD_MICROS),
            0..3 * GROUP_HOLD_MICROS,
        ];
        let step = prop_oneof![
            4 => (0..5u64, prop_oneof![0..5u64, Just(u64::MAX)])
                .prop_map(|(group, object)| Step::Push(group, object)),
            1 => (0..5u64).prop_map(Step::EndGroup),
            1 => Just(Step::Wait),
        ];
        proptest::collection::vec((elapsed, step), 0..40)
    }

    proptest! {
        #[test]
        fn the_group_gate_releases_every_object_once_in_order_and_bounds_the_hold(
            steps in steps(),
        ) {
            // Arrange: an object is its push index; `held` keeps the group and arrival of each
            let mut gate = GroupOrderGate::new();
            let mut held = BTreeMap::<usize, (u64, i64)>::new();
            let mut latest = BTreeMap::<u64, usize>::new();
            let mut now = 0;

            for (tag, (elapsed, step)) in steps.into_iter().enumerate() {
                // Act: time passes, due holds expire, then the step runs
                now += elapsed;
                let mut releases = Vec::new();
                while gate.deadline().is_some_and(|deadline| deadline <= now) {
                    releases.push(gate.release_due(now));
                }
                match step {
                    Step::Push(group, _) => {
                        held.insert(tag, (group, now));
                        let released = gate.push(group, tag, now);
                        prop_assert!(released.is_empty() || released == [tag]);
                        releases.push(released);
                    }
                    Step::EndGroup(group) => releases.push(gate.end_group(group)),
                    Step::Wait => {}
                }
                // A release can leave the next group already due.
                while gate.deadline().is_some_and(|deadline| deadline <= now) {
                    releases.push(gate.release_due(now));
                }

                // Assert: objects leave once, a release by group, a group by arrival
                for released in releases {
                    let mut order = Vec::new();
                    for tag in released {
                        let object = held.remove(&tag);
                        prop_assert!(object.is_some(), "object {tag} released twice");
                        if let Some((group, _)) = object {
                            prop_assert!(latest.insert(group, tag).is_none_or(|last| last < tag));
                            order.push((group, tag));
                        }
                    }
                    prop_assert!(order.is_sorted(), "released out of order: {order:?}");
                }
                // Assert: the head of the oldest held group is younger than the hold
                let oldest = held.iter().min_by_key(|(tag, (group, _))| (*group, **tag));
                prop_assert!(oldest.is_none_or(|(_, (_, at))| now - at < GROUP_HOLD_MICROS));
            }

            // Assert: with no more input the hold expiries release the rest
            while let Some(deadline) = gate.deadline() {
                for tag in gate.release_due(deadline) {
                    prop_assert!(held.remove(&tag).is_some());
                }
            }
            prop_assert!(held.is_empty(), "never released: {held:?}");
        }

        #[test]
        fn the_object_gate_releases_each_location_once_in_order_and_bounds_the_hold(
            steps in steps(),
        ) {
            // Arrange
            let mut gate = ObjectOrderGate::new();
            let mut held = BTreeMap::<(u64, u64), i64>::new();
            let mut released = Vec::<(u64, u64)>::new();
            let mut accepted = BTreeSet::new();
            let mut now = 0;

            for (elapsed, step) in steps {
                // Act
                now += elapsed;
                let mut output = gate.release_due(now);
                for location in &output {
                    held.remove(location);
                }
                // A new group that overtakes a held object is left out: the gate then
                // releases that object late, behind the newer group.
                if let Step::Push(group, object) = step
                    && !(object == 0 && held.keys().any(|(older, _)| *older < group))
                {
                    let location = (group, object);
                    let last = output.last().or(released.last());
                    if last.is_none_or(|last| location > *last) {
                        accepted.insert(location);
                        held.entry(location).or_insert(now);
                    }
                    let pushed = gate.push(group, object, location, now);
                    for location in &pushed {
                        held.remove(location);
                    }
                    output.extend(pushed);
                }
                released.extend(output);

                // Assert: every held object is younger than the hold
                prop_assert!(held.values().all(|at| now - at < REORDER_HOLD_MICROS));
            }
            while let Some(deadline) = gate.deadline() {
                released.extend(gate.release_due(deadline));
            }

            // Assert: in location order without duplicates, and nothing accepted is lost
            prop_assert!(released.is_sorted_by(|a, b| a < b), "{released:?}");
            prop_assert_eq!(released.into_iter().collect::<BTreeSet<_>>(), accepted);
        }
    }
}
