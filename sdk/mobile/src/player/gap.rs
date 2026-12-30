//! Pure decisions about a video object stream: gap detection, keyframe
//! gating, duplicate refusal, and capture-time jumps.

/// How far the capture time may move apart from the arrival time between two
/// objects before it counts as a restarted capture clock.
const MAX_CAPTURE_JUMP_MICROS: i64 = 10_000_000;

/// What to do with one video object that was received in order.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct VideoAction {
    /// Hand the access unit to the platform decoder.
    pub(crate) decode: bool,
    /// Ask the publisher for a new group (once per waiting spell).
    pub(crate) needs_keyframe: bool,
}

/// Orders the objects of one played video stream and gates decoding to
/// keyframes at the start and after every gap. A gap is a missing location:
/// B-frames send capture times that go back.
#[derive(Debug, Default, Clone)]
pub(crate) struct VideoSequence {
    last_seen: Option<(u64, u64)>,
    awaiting_keyframe: bool,
    started: bool,
    /// The largest group seen when the last keyframe request was made.
    requested_after: Option<u64>,
}

impl VideoSequence {
    pub(crate) fn new() -> Self {
        Self {
            awaiting_keyframe: true,
            ..Self::default()
        }
    }

    /// Fresh stream, nothing decoded yet: the first frame must be a keyframe,
    /// with no `Flush` before it.
    pub(crate) fn reset(&mut self) {
        *self = Self::new();
    }

    /// Fresh stream after a `Flush` was queued (capture jump, pause, switch):
    /// the next decoded frame must be a keyframe.
    pub(crate) fn reset_after_flush(&mut self) {
        *self = Self {
            awaiting_keyframe: true,
            started: true,
            ..Self::default()
        };
    }

    pub(crate) fn has_started(&self) -> bool {
        self.started
    }

    /// The actor dropped the frames of a full queue: the next decoded frame
    /// must be a keyframe.
    pub(crate) fn force_keyframe(&mut self, requested_after: Option<u64>) {
        self.awaiting_keyframe = true;
        self.requested_after = requested_after;
    }

    pub(crate) fn mark_keyframe_requested(&mut self, requested_after: Option<u64>) {
        self.requested_after = requested_after;
    }

    /// Whether `(group_id, object_id)` is newer than every location seen so
    /// far. A duplicate or older object is refused without touching the
    /// stream state.
    pub(crate) fn is_new_location(&self, group_id: u64, object_id: u64) -> bool {
        self.last_seen
            .is_none_or(|last| (group_id, object_id) > last)
    }

    /// A subgroup of `group_id` was reset before delivering its remaining
    /// objects: if it is the group last seen, what follows must start with a
    /// keyframe. A group nobody saw yet needs no mark, as `on_object` wants a
    /// keyframe at every new group. Returns whether to request a new group.
    pub(crate) fn begin_gap(&mut self, group_id: u64) -> bool {
        self.awaiting_keyframe |= self.last_seen.is_some_and(|(group, _)| group == group_id);
        self.request_keyframe_if_needed(group_id)
    }

    /// Asks for a new group unless one was requested at `group` or later; a
    /// reset of the answering group asks again.
    fn request_keyframe_if_needed(&mut self, group: u64) -> bool {
        let needed = self.requested_after.is_none_or(|after| group > after);
        if needed {
            self.requested_after = Some(group);
        }
        needed
    }

    /// Decides whether one normalized video frame is decoded. `keyframe` is
    /// whether the access unit holds an IDR slice.
    pub(crate) fn on_object(
        &mut self,
        group_id: u64,
        object_id: u64,
        keyframe: bool,
    ) -> VideoAction {
        let mut action = VideoAction::default();
        let location = (group_id, object_id);
        if let Some(last) = self.last_seen
            && location <= last
        {
            return action;
        }
        let previous = self.last_seen;
        let new_group = previous.is_none_or(|(group, _)| group_id > group);
        let gap = match previous {
            Some((group, object)) if group_id == group => object_id != object.saturating_add(1),
            Some((group, _)) => group_id != group.saturating_add(1) || object_id != 0,
            None => false,
        };
        self.last_seen = Some(location);

        self.awaiting_keyframe |= gap || new_group;
        if self.awaiting_keyframe && !keyframe {
            action.needs_keyframe = self.request_keyframe_if_needed(group_id);
            return action;
        }
        self.awaiting_keyframe = false;
        self.requested_after = None;
        self.started = true;
        action.decode = true;
        action
    }
}

/// The publisher's capture clock. It restarted when capture and arrival moved
/// differently by more than 10 s between two objects.
#[derive(Debug, Default)]
pub(crate) struct CaptureWatch {
    last: Option<(i64, i64)>,
}

impl CaptureWatch {
    pub(crate) fn reset(&mut self) {
        self.last = None;
    }

    /// Records an object's capture and arrival times; returns whether the
    /// publisher restarted.
    pub(crate) fn observe(&mut self, capture: i64, arrival: i64) -> bool {
        let jumped = match self.last {
            Some((last_capture, last_arrival)) => {
                let capture_step = capture.saturating_sub(last_capture);
                let arrival_step = arrival.saturating_sub(last_arrival);
                capture_step.abs_diff(arrival_step) > MAX_CAPTURE_JUMP_MICROS as u64
            }
            None => false,
        };
        self.last = Some((capture, arrival));
        jumped
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key() -> VideoAction {
        VideoAction {
            decode: true,
            ..VideoAction::default()
        }
    }

    #[test]
    fn first_delta_is_dropped_until_the_first_keyframe() {
        // Arrange
        let mut sequence = VideoSequence::new();

        // Act
        let delta = sequence.on_object(1, 0, false);
        let keyframe = sequence.on_object(1, 1, true);

        // Assert
        assert!(!delta.decode && delta.needs_keyframe);
        assert_eq!(keyframe, key());
    }

    #[test]
    fn a_missing_object_drops_to_the_next_keyframe() {
        // Arrange
        let mut sequence = VideoSequence::new();
        assert_eq!(sequence.on_object(2, 0, true), key());
        assert_eq!(
            sequence.on_object(2, 1, false),
            VideoAction {
                decode: true,
                ..VideoAction::default()
            }
        );

        // Act: object 2 is missing, so object 3 is a gap
        let after_gap = sequence.on_object(2, 3, false);
        let still_dropped = sequence.on_object(2, 4, false);
        let keyframe = sequence.on_object(3, 0, true);

        // Assert
        assert!(!after_gap.decode && after_gap.needs_keyframe);
        assert_eq!(still_dropped, VideoAction::default());
        assert_eq!(keyframe, key());
    }

    #[test]
    fn a_keyframe_after_a_missing_group_is_decoded() {
        // Arrange
        let mut sequence = VideoSequence::new();
        assert!(sequence.on_object(0, 0, true).decode);

        // Act: group 2 arrives after group 0
        let gap = sequence.on_object(2, 0, true);
        let again = sequence.on_object(2, 1, false);

        // Assert
        assert_eq!(gap, key());
        assert!(again.decode);
    }

    #[test]
    fn duplicates_and_older_locations_are_refused() {
        // Arrange
        let mut sequence = VideoSequence::new();
        assert!(sequence.on_object(4, 0, true).decode);
        assert!(sequence.on_object(4, 1, false).decode);

        // Act
        let duplicate = sequence.on_object(4, 1, false);
        let older = sequence.on_object(3, 9, false);
        let next = sequence.on_object(4, 2, false);

        // Assert
        assert_eq!(duplicate, VideoAction::default());
        assert_eq!(older, VideoAction::default());
        assert!(next.decode);
        assert!(!sequence.is_new_location(4, 2));
        assert!(sequence.is_new_location(4, 3));
    }

    #[test]
    fn a_new_group_must_start_with_a_keyframe() {
        // Arrange
        let mut sequence = VideoSequence::new();
        assert!(sequence.on_object(1, 0, true).decode);

        // Act: group 2 starts with a delta
        let delta = sequence.on_object(2, 0, false);
        let keyframe = sequence.on_object(2, 1, true);

        // Assert
        assert!(!delta.decode && delta.needs_keyframe);
        assert_eq!(keyframe, key());
    }

    #[test]
    fn only_a_capture_clock_moving_differently_from_arrival_is_a_restart() {
        // Arrange
        let mut watch = CaptureWatch::default();

        // Act / Assert: the first object establishes the offset
        assert!(!watch.observe(1_000_000, 5_000_000));
        // Both clocks advance by 11 s: a mute or a pause, not a restart
        assert!(!watch.observe(12_000_000, 16_000_000));
        // Capture advances 10 s while arrival stays: at the limit, no restart
        assert!(!watch.observe(22_000_000, 16_000_000));
        // Capture advances 10 s and 1 microsecond while arrival stays
        assert!(watch.observe(32_000_001, 16_000_000));
        // A late object moves capture backwards by a second while arrival is close
        assert!(!watch.observe(31_000_000, 16_020_000));
        // A restart to a capture clock far behind arrival
        assert!(watch.observe(0, 16_020_000));
    }

    #[test]
    fn a_reset_of_the_requested_group_asks_for_another_one() {
        // Arrange: object 1 of group 5 is missing, so a new group was requested
        let mut sequence = VideoSequence::new();
        assert!(sequence.on_object(5, 0, true).decode);
        assert!(sequence.on_object(5, 2, false).needs_keyframe);

        // Act: group 6, the answer, is reset before an object of it arrived
        let needs_keyframe = sequence.begin_gap(6);

        // Assert
        assert!(needs_keyframe);
    }
}
