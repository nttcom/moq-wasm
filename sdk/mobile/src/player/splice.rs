//! Rendition switching at group boundaries, ported from the browser player's
//! `renditionSplice.ts`.

/// Where the incoming rendition starts playing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct SpliceStart {
    pub(crate) group_id: u64,
    pub(crate) aligned: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct IncomingVerdict {
    pub(crate) play: bool,
    pub(crate) start: Option<SpliceStart>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum OutgoingVerdict {
    Play,
    Drop,
    Overrun,
}

/// Decides which objects of the old and new rendition play around a switch:
/// the old rendition plays groups before the start, the new one starts at a
/// group boundary when the group ids line up, and both never play one group
/// together.
#[derive(Debug, Clone)]
pub(crate) struct RenditionSplice {
    outgoing_newest: Option<u64>,
    start_group_id: Option<u64>,
    pub(crate) incoming_playing: bool,
    /// The largest group seen when the incoming subscription started, and
    /// whether its reset already asked for another group.
    pub(crate) requested_after: Option<u64>,
    pub(crate) asked_again: bool,
}

impl RenditionSplice {
    pub(crate) fn new(outgoing_newest: Option<u64>) -> Self {
        Self {
            outgoing_newest,
            start_group_id: None,
            incoming_playing: false,
            requested_after: None,
            asked_again: false,
        }
    }

    pub(crate) fn start(&self) -> Option<u64> {
        self.start_group_id
    }

    pub(crate) fn accept_outgoing(&mut self, group_id: u64) -> OutgoingVerdict {
        if self.start_group_id.is_none() {
            if self.outgoing_newest.is_none_or(|newest| group_id > newest) {
                self.outgoing_newest = Some(group_id);
            }
            return OutgoingVerdict::Play;
        }
        match self.start_group_id {
            Some(start) if group_id < start => OutgoingVerdict::Play,
            Some(start) if group_id == start => OutgoingVerdict::Drop,
            _ => OutgoingVerdict::Overrun,
        }
    }

    pub(crate) fn accept_incoming(&mut self, group_id: u64, object_id: u64) -> IncomingVerdict {
        let verdict = self.judge_incoming(group_id, object_id);
        self.incoming_playing |= verdict.play;
        verdict
    }

    fn judge_incoming(&mut self, group_id: u64, object_id: u64) -> IncomingVerdict {
        if let Some(start_group_id) = self.start_group_id {
            return IncomingVerdict {
                play: group_id >= start_group_id,
                start: None,
            };
        }
        if object_id != 0 {
            return IncomingVerdict {
                play: false,
                start: None,
            };
        }
        let newest = self.outgoing_newest;
        // A group one behind the outgoing one waits for the next group
        // instead of replaying it.
        let aligned = newest.is_some_and(|newest| {
            group_id >= newest.saturating_sub(1) && group_id <= newest.saturating_add(1)
        });
        let start_group_id = if aligned {
            newest.expect("aligned needs an outgoing group") + 1
        } else {
            group_id
        };
        self.start_group_id = Some(start_group_id);
        IncomingVerdict {
            play: group_id >= start_group_id,
            start: Some(SpliceStart {
                group_id: start_group_id,
                aligned,
            }),
        }
    }
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;
    use crate::player::gap::VideoSequence;

    #[test]
    fn the_incoming_rendition_starts_after_the_group_the_outgoing_one_already_started() {
        // Arrange
        let mut splice = RenditionSplice::new(Some(10));

        // Act
        let verdict = splice.accept_incoming(10, 0);

        // Assert
        assert_eq!(
            verdict,
            IncomingVerdict {
                play: false,
                start: Some(SpliceStart {
                    group_id: 11,
                    aligned: true
                })
            }
        );
        assert_eq!(splice.accept_outgoing(10), OutgoingVerdict::Play);
        assert_eq!(
            splice.accept_incoming(11, 0),
            IncomingVerdict {
                play: true,
                start: None
            }
        );
    }

    #[test]
    fn an_incoming_group_the_outgoing_rendition_has_not_reached_takes_over_from_its_first_object() {
        // Arrange
        let mut splice = RenditionSplice::new(Some(10));

        // Act
        let verdict = splice.accept_incoming(11, 0);

        // Assert
        assert_eq!(
            verdict,
            IncomingVerdict {
                play: true,
                start: Some(SpliceStart {
                    group_id: 11,
                    aligned: true
                })
            }
        );
        assert_eq!(splice.accept_outgoing(10), OutgoingVerdict::Play);
        assert_eq!(splice.accept_outgoing(11), OutgoingVerdict::Drop);
    }

    #[test]
    fn the_outgoing_rendition_keeps_playing_groups_it_starts_before_the_incoming_one_delivers() {
        // Arrange
        let mut splice = RenditionSplice::new(Some(10));
        assert_eq!(splice.accept_outgoing(11), OutgoingVerdict::Play);

        // Act
        let verdict = splice.accept_incoming(11, 0);

        // Assert
        assert_eq!(
            verdict.start,
            Some(SpliceStart {
                group_id: 12,
                aligned: true
            })
        );
        assert!(!verdict.play);
    }

    #[test]
    fn the_incoming_rendition_waits_for_the_start_of_a_group() {
        // Arrange
        let mut splice = RenditionSplice::new(Some(10));

        // Act
        let verdict = splice.accept_incoming(11, 3);

        // Assert
        assert_eq!(
            verdict,
            IncomingVerdict {
                play: false,
                start: None
            }
        );
        assert_eq!(splice.start(), None);
    }

    #[test]
    fn an_outgoing_object_past_the_start_group_is_an_overrun() {
        // Arrange
        let mut splice = RenditionSplice::new(Some(10));
        assert!(splice.accept_incoming(11, 0).play);

        // Act / Assert
        assert_eq!(splice.accept_outgoing(12), OutgoingVerdict::Overrun);
    }

    #[test]
    fn group_ids_that_do_not_continue_the_outgoing_rendition_cut_over_at_once() {
        // Arrange
        let mut splice = RenditionSplice::new(Some(1_000));

        // Act
        let verdict = splice.accept_incoming(5, 0);

        // Assert
        assert_eq!(
            verdict,
            IncomingVerdict {
                play: true,
                start: Some(SpliceStart {
                    group_id: 5,
                    aligned: false
                })
            }
        );
    }

    #[test]
    fn without_an_outgoing_group_the_incoming_rendition_cuts_over_at_its_first_group() {
        // Arrange
        let mut splice = RenditionSplice::new(None);

        // Act
        let verdict = splice.accept_incoming(7, 0);

        // Assert
        assert_eq!(
            verdict,
            IncomingVerdict {
                play: true,
                start: Some(SpliceStart {
                    group_id: 7,
                    aligned: false
                })
            }
        );
    }

    #[test]
    fn an_incoming_group_one_behind_the_outgoing_one_waits_for_the_next_group() {
        // Arrange
        let mut splice = RenditionSplice::new(Some(10));

        // Act
        let verdict = splice.accept_incoming(9, 0);

        // Assert: group 9 is already behind and is not replayed
        assert_eq!(
            verdict,
            IncomingVerdict {
                play: false,
                start: Some(SpliceStart {
                    group_id: 11,
                    aligned: true
                })
            }
        );
    }

    #[test]
    fn the_incoming_rendition_plays_once_it_delivers_the_start_group() {
        // Arrange
        let mut splice = RenditionSplice::new(Some(10));

        // Act
        splice.accept_incoming(11, 0);

        // Assert
        assert!(splice.incoming_playing);
    }

    #[test]
    fn the_incoming_rendition_is_not_playing_while_it_waits_for_the_start_group() {
        // Arrange
        let mut splice = RenditionSplice::new(Some(10));

        // Act
        splice.accept_incoming(10, 0);
        splice.accept_incoming(10, 1);

        // Assert
        assert_eq!(splice.start(), Some(11));
        assert!(!splice.incoming_playing);
    }

    #[test]
    fn the_incoming_rendition_drops_the_rest_of_a_group_before_the_start() {
        // Arrange
        let mut splice = RenditionSplice::new(Some(10));
        splice.accept_incoming(10, 0);

        // Act
        let verdict = splice.accept_incoming(10, 2);

        // Assert
        assert_eq!(
            verdict,
            IncomingVerdict {
                play: false,
                start: None
            }
        );
    }

    #[derive(Clone, Copy, Debug)]
    struct Frame {
        group: u64,
        object: u64,
        keyframe: bool,
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    struct Emitted {
        group: u64,
        object: u64,
        keyframe: bool,
    }

    struct Model {
        sequence: VideoSequence,
        splice: RenditionSplice,
        newest: Option<u64>,
        retired: bool,
        last_keyframe: Option<u64>,
        last_location: Option<(u64, u64)>,
    }

    impl Model {
        fn next_outgoing(&mut self, frame: Frame) {
            if self.retired {
                return;
            }
            match self.splice.accept_outgoing(frame.group) {
                OutgoingVerdict::Play => self.emit(frame),
                OutgoingVerdict::Drop => {}
                OutgoingVerdict::Overrun => self.retired = true,
            }
        }

        fn next_incoming(&mut self, frame: Frame) {
            let verdict = self.splice.accept_incoming(frame.group, frame.object);
            if let Some(start) = verdict.start
                && !start.aligned
            {
                self.sequence.reset_after_flush();
                self.last_keyframe = None;
                self.retired = true;
            }
            if verdict.play {
                self.emit(frame);
            }
        }

        fn emit(&mut self, frame: Frame) {
            self.newest = Some(
                self.newest
                    .map_or(frame.group, |newest| newest.max(frame.group)),
            );
            let action = self
                .sequence
                .on_object(frame.group, frame.object, frame.keyframe);
            if action.decode {
                let emitted = Emitted {
                    group: frame.group,
                    object: frame.object,
                    keyframe: frame.keyframe,
                };
                if frame.keyframe {
                    self.last_keyframe = Some(frame.group);
                } else {
                    assert_eq!(
                        self.last_keyframe,
                        Some(frame.group),
                        "a delta frame came without its keyframe: {emitted:?}"
                    );
                    assert_eq!(
                        self.last_location
                            .map(|(group, object)| (group, object + 1)),
                        Some((frame.group, frame.object)),
                        "a delta frame came after a gap"
                    );
                }
                if let Some(last) = self.last_location {
                    assert!(
                        (emitted.group, emitted.object) > last,
                        "frame {emitted:?} came after {last:?}"
                    );
                }
                self.last_location = Some((emitted.group, emitted.object));
            }
        }
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(64))]

        #[test]
        fn a_switch_never_reorders_frames_or_decodes_a_delta_without_its_keyframe(
            groups in 1usize..5,
            per_group in 1usize..4,
            switch_group in 0usize..4,
            incoming_offset in 0usize..3,
            outgoing_skip in prop::collection::vec(any::<bool>(), 1..15),
            incoming_skip in prop::collection::vec(any::<bool>(), 1..15),
            order in prop::collection::vec(any::<bool>(), 1..30),
        ) {
            let switch_group = switch_group % groups;
            let frames: Vec<Frame> = (0..groups)
                .flat_map(|group| {
                    (0..per_group).map(move |object| Frame {
                        group: group as u64,
                        object: object as u64,
                        keyframe: object == 0,
                    })
                })
                .collect();
            let frame_at = |group: usize, object: usize| frames[group * per_group + object];
            let incoming_start = (switch_group + incoming_offset).min(groups - 1);
            let mut model = Model {
                sequence: VideoSequence::new(),
                splice: RenditionSplice::new(None),
                newest: None,
                retired: false,
                last_keyframe: None,
                last_location: None,
            };
            let mut skipped = 0usize;
            for group in 0..=switch_group {
                for object in 0..per_group {
                    let skip = outgoing_skip[skipped % outgoing_skip.len()];
                    skipped += 1;
                    if !skip {
                        model.emit(frame_at(group, object));
                    }
                }
            }
            model.splice = RenditionSplice::new(model.newest);
            let outgoing_frames: Vec<Frame> = (switch_group + 1..groups)
                .flat_map(|group| (0..per_group).map(move |object| frame_at(group, object)))
                .collect();
            let incoming_frames: Vec<Frame> = (incoming_start..groups)
                .flat_map(|group| (0..per_group).map(move |object| frame_at(group, object)))
                .collect();
            let mut outgoing_index = 0usize;
            let mut incoming_index = 0usize;
            let mut order_index = 0usize;
            // The incoming subscription's joining fetch delivers its first
            // object first, before the outgoing rendition moves on.
            if let Some(frame) = incoming_frames.first().copied() {
                model.next_incoming(frame);
                incoming_index = 1;
            }
            while outgoing_index < outgoing_frames.len() || incoming_index < incoming_frames.len() {
                let take_incoming = order[order_index % order.len()];
                order_index += 1;
                if take_incoming && incoming_index < incoming_frames.len() {
                    let frame = incoming_frames[incoming_index];
                    if !incoming_skip[incoming_index % incoming_skip.len()] {
                        model.next_incoming(frame);
                    }
                    incoming_index += 1;
                } else if outgoing_index < outgoing_frames.len() {
                    let frame = outgoing_frames[outgoing_index];
                    if !outgoing_skip[(skipped + outgoing_index) % outgoing_skip.len()] {
                        model.next_outgoing(frame);
                    }
                    outgoing_index += 1;
                } else {
                    let frame = incoming_frames[incoming_index];
                    if !incoming_skip[incoming_index % incoming_skip.len()] {
                        model.next_incoming(frame);
                    }
                    incoming_index += 1;
                }
            }
        }
    }
}
