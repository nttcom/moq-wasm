use std::{collections::BTreeMap, sync::Mutex};

use moqt::publish::GroupBoundary;

/// A rendition that missed a source keyframe, and so has no id for that
/// presentation time, can only find ids that are still recent.
pub(crate) const REMEMBERED_KEYFRAMES: usize = 64;

/// draft-ietf-moq-cmsf-01 §3.2: the tracks of a switching set start their
/// groups at the same presentation times with the same group ids. The source
/// track assigns an id to each of its keyframes here, and renditions, whose
/// keyframes the transcoder forces onto the same presentation times, look the
/// id up instead of numbering on their own. The audio tracks follow the same
/// boundaries: an audio sample belongs to the group of the latest keyframe at
/// or before it, so a viewer replays the audio of a video window by its ids.
/// The audio of a source that publishes no video starts its groups here
/// instead.
pub(crate) struct GroupAlignment {
    inner: Mutex<Inner>,
}

struct Inner {
    next_group_id: u64,
    by_presentation_time: BTreeMap<u64, u64>,
}

impl GroupAlignment {
    pub(crate) fn new(first_group_id: u64) -> Self {
        Self {
            inner: Mutex::new(Inner {
                next_group_id: first_group_id,
                by_presentation_time: BTreeMap::new(),
            }),
        }
    }

    pub(crate) fn keyframe(&self, presentation_us: u64) -> u64 {
        let mut inner = self.inner.lock().expect("group alignment lock");
        if let Some(group_id) = inner.by_presentation_time.get(&presentation_us) {
            return *group_id;
        }
        let group_id = inner.next_group_id;
        inner.next_group_id += 1;
        inner.by_presentation_time.insert(presentation_us, group_id);
        // Each keyframe numbered takes the next id, so the newest ids are the
        // keyframes numbered last, whether or not their times run forward.
        inner
            .by_presentation_time
            .retain(|_, remembered| group_id - *remembered < REMEMBERED_KEYFRAMES as u64);
        group_id
    }

    /// The group numbered last, whichever track numbered it.
    pub(crate) fn newest(&self) -> Option<u64> {
        let inner = self.inner.lock().expect("group alignment lock");
        (!inner.by_presentation_time.is_empty()).then(|| inner.next_group_id - 1)
    }

    pub(crate) fn aligned(&self, presentation_us: u64) -> Option<u64> {
        self.inner
            .lock()
            .expect("group alignment lock")
            .by_presentation_time
            .get(&presentation_us)
            .copied()
    }

    pub(crate) fn group_covering(&self, presentation_us: u64) -> Option<u64> {
        self.inner
            .lock()
            .expect("group alignment lock")
            .by_presentation_time
            .range(..=presentation_us)
            .next_back()
            .map(|(_, group_id)| *group_id)
    }

    pub(crate) fn nearest_keyframe_us(&self, presentation_us: u64) -> Option<u64> {
        let inner = self.inner.lock().expect("group alignment lock");
        let before = inner
            .by_presentation_time
            .range(..=presentation_us)
            .next_back()
            .map(|(pts, _)| *pts);
        let after = inner
            .by_presentation_time
            .range(presentation_us..)
            .next()
            .map(|(pts, _)| *pts);
        [before, after]
            .into_iter()
            .flatten()
            .min_by_key(|pts| pts.abs_diff(presentation_us))
    }
}

/// The groups one video track has started. A keyframe that repeats the
/// presentation time of the track's previous keyframe finds that keyframe's
/// id again, so it continues that group: starting it again would place a
/// group before the track's next one, which the track refuses.
#[derive(Default)]
pub(crate) struct StartedGroups {
    last: Option<u64>,
}

impl StartedGroups {
    /// `group_id` is the id a keyframe found, `None` for any other frame.
    pub(crate) fn boundary(&mut self, group_id: Option<u64>) -> GroupBoundary {
        match group_id {
            Some(group_id) if self.last.is_none_or(|last| group_id > last) => {
                self.last = Some(group_id);
                GroupBoundary::At(group_id)
            }
            _ => GroupBoundary::Within,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numbers_source_keyframes_consecutively_and_once() {
        // Arrange
        let alignment = GroupAlignment::new(700);

        // Act
        let first = alignment.keyframe(0);
        let second = alignment.keyframe(2_000_000);
        let repeated = alignment.keyframe(0);

        // Assert
        assert_eq!((first, second, repeated), (700, 701, 700));
    }

    #[test]
    fn the_newest_group_is_the_one_numbered_last() {
        // Arrange
        let alignment = GroupAlignment::new(700);
        let before = alignment.newest();

        // Act: the second keyframe is numbered for an earlier time than the first
        alignment.keyframe(2_000_000);
        alignment.keyframe(1_000_000);

        // Assert
        assert_eq!((before, alignment.newest()), (None, Some(701)));
    }

    #[test]
    fn renditions_only_find_ids_the_source_assigned() {
        // Arrange
        let alignment = GroupAlignment::new(700);
        alignment.keyframe(2_000_000);

        // Act / Assert
        assert_eq!(alignment.aligned(2_000_000), Some(700));
        assert_eq!(alignment.aligned(2_000_001), None);
    }

    #[test]
    fn group_covering_is_the_latest_keyframe_at_or_before_the_time() {
        // Arrange
        let alignment = GroupAlignment::new(700);
        alignment.keyframe(2_000_000);
        alignment.keyframe(4_000_000);

        // Act / Assert
        assert_eq!(alignment.group_covering(1_999_999), None);
        assert_eq!(alignment.group_covering(2_000_000), Some(700));
        assert_eq!(alignment.group_covering(3_999_999), Some(700));
        assert_eq!(alignment.group_covering(4_000_000), Some(701));
    }

    #[test]
    fn forgets_the_oldest_keyframes_past_the_window() {
        // Arrange
        let alignment = GroupAlignment::new(0);

        // Act
        for index in 0..=REMEMBERED_KEYFRAMES as u64 {
            alignment.keyframe(index * 2_000_000);
        }

        // Assert
        assert_eq!(alignment.aligned(0), None);
        assert_eq!(alignment.aligned(2_000_000), Some(1));
    }

    #[test]
    fn remembers_a_keyframe_numbered_after_the_presentation_time_runs_back() {
        // Arrange
        let alignment = GroupAlignment::new(0);
        for index in 0..REMEMBERED_KEYFRAMES as u64 {
            alignment.keyframe(10_000_000 + index * 2_000_000);
        }

        // Act
        let group_id = alignment.keyframe(1_000_000);

        // Assert
        assert_eq!(alignment.aligned(1_000_000), Some(group_id));
        assert_eq!(alignment.group_covering(1_500_000), Some(group_id));
    }

    #[test]
    fn a_track_starts_each_group_once_and_in_order() {
        // Arrange
        let mut groups = StartedGroups::default();

        // Act
        let boundaries = [Some(7), None, Some(7), Some(8), Some(6)].map(|id| groups.boundary(id));

        // Assert: a repeated or earlier id continues the open group
        assert_eq!(
            boundaries,
            [
                GroupBoundary::At(7),
                GroupBoundary::Within,
                GroupBoundary::Within,
                GroupBoundary::At(8),
                GroupBoundary::Within,
            ]
        );
    }

    mod properties {
        use std::collections::VecDeque;

        use proptest::prelude::*;

        use super::*;

        /// The keyframes numbered last, oldest first.
        #[derive(Default)]
        struct Model {
            next_group_id: u64,
            remembered: VecDeque<(u64, u64)>,
        }

        impl Model {
            fn keyframe(&mut self, presentation_us: u64) -> u64 {
                if let Some(group_id) = self.aligned(presentation_us) {
                    return group_id;
                }
                let group_id = self.next_group_id;
                self.next_group_id += 1;
                self.remembered.push_back((presentation_us, group_id));
                if self.remembered.len() > REMEMBERED_KEYFRAMES {
                    self.remembered.pop_front();
                }
                group_id
            }

            fn aligned(&self, presentation_us: u64) -> Option<u64> {
                self.remembered
                    .iter()
                    .find(|(pts, _)| *pts == presentation_us)
                    .map(|(_, group_id)| *group_id)
            }

            fn group_covering(&self, presentation_us: u64) -> Option<u64> {
                self.remembered
                    .iter()
                    .filter(|(pts, _)| *pts <= presentation_us)
                    .max_by_key(|(pts, _)| *pts)
                    .map(|(_, group_id)| *group_id)
            }
        }

        /// Mostly forward steps, some repeating the previous time, and jumps
        /// back past part or all of the remembered window.
        fn steps() -> impl Strategy<Value = Vec<i64>> {
            let step = prop_oneof![
                8 => prop_oneof![Just(0), 1..=3i64],
                1 => -200..=-1i64,
            ];
            prop::collection::vec(step, 0..400)
        }

        proptest! {
            #[test]
            fn remembers_the_keyframes_numbered_last(steps in steps()) {
                // Arrange
                let alignment = GroupAlignment::new(0);
                let mut model = Model::default();
                let mut presentation_us = 1_000u64;
                let mut numbered = Vec::new();

                for step in steps {
                    presentation_us = presentation_us.saturating_add_signed(step);
                    numbered.push(presentation_us);

                    // Act
                    let group_id = alignment.keyframe(presentation_us);

                    // Assert
                    prop_assert_eq!(group_id, model.keyframe(presentation_us));
                    prop_assert_eq!(alignment.aligned(presentation_us), Some(group_id));
                }

                // Assert: between and on every time ever numbered
                for presentation_us in numbered.into_iter().flat_map(|pts| [pts, pts + 1]) {
                    prop_assert_eq!(alignment.aligned(presentation_us), model.aligned(presentation_us));
                    prop_assert_eq!(
                        alignment.group_covering(presentation_us),
                        model.group_covering(presentation_us)
                    );
                }
            }
        }
    }
}
