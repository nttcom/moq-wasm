use std::{collections::VecDeque, thread};

use anyhow::{Result, ensure};
use bytes::Bytes;
use mediapack::{
    Timestamp,
    raw_video::{RawVideoFormat, RawVideoFrame},
};
use transcode::htj2k::Htj2kDecoder;

use crate::{
    picture::{Picture, Sprite},
    program::{Rect, Segment, Transition},
};

/// Source frames decoded at once, spread over the decoding threads.
const DECODE_BATCH: usize = 12;
const DECODE_THREADS: usize = 6;

/// A segment with the codestreams of its frames, in order.
pub(crate) struct SegmentFrames {
    pub(crate) segment: Segment,
    pub(crate) codestreams: Vec<Bytes>,
}

/// Composites the segments into `format` pictures and hands each to `emit`
/// in output order, with the sprites drawn over it. Fails on a segment
/// without frames or a codestream that does not decode.
pub(crate) fn render(
    segments: &[SegmentFrames],
    sprites: &[Sprite],
    format: RawVideoFormat,
    mut emit: impl FnMut(Picture) -> Result<()>,
) -> Result<()> {
    let lengths: Vec<usize> = segments
        .iter()
        .map(|frames| output_length(frames.codestreams.len(), frames.segment.speed))
        .collect();
    ensure!(
        lengths.iter().all(|&length| length > 0),
        "a segment has no frames"
    );
    let mut held: VecDeque<Picture> = VecDeque::new();
    for (index, frames) in segments.iter().enumerate() {
        let length = lengths[index];
        let previous = index.checked_sub(1).map(|previous| &lengths[previous]);
        let entering = transition_frames(frames.segment.transition, previous, length);
        let leaving = segments
            .get(index + 1)
            .map(|next| {
                transition_frames(next.segment.transition, Some(&length), lengths[index + 1])
            })
            .unwrap_or_default();
        let mut decoded = DecodedWindow::default();
        for output in 0..length {
            let source = source_index(output, frames.segment.speed, frames.codestreams.len());
            let frame = decoded.frame(&frames.codestreams, source)?;
            let progress = if length > 1 {
                output as f64 / (length - 1) as f64
            } else {
                0.0
            };
            let crop = frames
                .segment
                .zoom
                .map_or(Rect::WHOLE, |zoom| zoom.from.towards(zoom.to, progress));
            let mut picture = Picture::placed(frame, crop, format);
            if let Some(amount) = entering.flash_in(output) {
                picture.flash(amount);
            }
            if let Some(amount) = leaving.flash_out(output, length) {
                picture.flash(amount);
            }
            if leaving.crossfade > 0 && output >= length - leaving.crossfade {
                held.push_back(picture);
                continue;
            }
            if output < entering.crossfade
                && let Some(mut previous) = held.pop_front()
            {
                previous.blend(
                    &picture,
                    (output + 1) as f32 / (entering.crossfade + 1) as f32,
                );
                picture = previous;
            }
            emit(overlaid(picture, sprites))?;
        }
        // A crossfade longer than the next segment leaves frames unblended.
        if index + 1 == segments.len() {
            while let Some(picture) = held.pop_front() {
                emit(overlaid(picture, sprites))?;
            }
        }
    }
    Ok(())
}

/// The clip's length in output frames: the segments' lengths less the
/// frames their crossfades overlap.
pub(crate) fn total_frames(segments: &[SegmentFrames]) -> usize {
    let lengths: Vec<usize> = segments
        .iter()
        .map(|frames| output_length(frames.codestreams.len(), frames.segment.speed))
        .collect();
    let overlaps: usize = (1..segments.len())
        .map(|index| {
            transition_frames(
                segments[index].segment.transition,
                Some(&lengths[index - 1]),
                lengths[index],
            )
            .crossfade
        })
        .sum();
    lengths.iter().sum::<usize>() - overlaps
}

/// How many output frames a segment of `count` source frames lasts at
/// `speed`.
fn output_length(count: usize, speed: f64) -> usize {
    (count as f64 / speed.clamp(0.05, 1.0)).ceil() as usize
}

fn source_index(output: usize, speed: f64, count: usize) -> usize {
    ((output as f64 * speed.clamp(0.05, 1.0)) as usize).min(count - 1)
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct TransitionFrames {
    crossfade: usize,
    flash: usize,
}

impl TransitionFrames {
    /// The flash's fade back over the first frames of the segment it enters.
    fn flash_in(self, output: usize) -> Option<f32> {
        (output < self.flash).then(|| 1.0 - (output + 1) as f32 / (self.flash + 1) as f32)
    }

    /// The flash's fade to white over the last frames of the segment it leaves.
    fn flash_out(self, output: usize, length: usize) -> Option<f32> {
        let start = length - self.flash;
        (output >= start).then(|| (output - start + 1) as f32 / (self.flash + 1) as f32)
    }
}

/// The frames a transition takes from each side, at most each side's length;
/// a flash takes half its frames from each.
fn transition_frames(
    transition: Transition,
    previous: Option<&usize>,
    length: usize,
) -> TransitionFrames {
    let Some(&previous) = previous else {
        return TransitionFrames::default();
    };
    match transition {
        Transition::Cut => TransitionFrames::default(),
        Transition::Crossfade { frames } => TransitionFrames {
            crossfade: frames.min(previous).min(length),
            flash: 0,
        },
        Transition::Flash { frames } => TransitionFrames {
            crossfade: 0,
            flash: (frames / 2).min(previous).min(length),
        },
    }
}

fn overlaid(mut picture: Picture, sprites: &[Sprite]) -> Picture {
    for sprite in sprites {
        picture.draw(sprite);
    }
    picture
}

/// The decoded frames of the batch the output is in, so a frame shown
/// several times in slow motion is decoded once.
#[derive(Default)]
struct DecodedWindow {
    start: usize,
    frames: Vec<RawVideoFrame>,
}

impl DecodedWindow {
    fn frame(&mut self, codestreams: &[Bytes], index: usize) -> Result<&RawVideoFrame> {
        if !(self.start..self.start + self.frames.len()).contains(&index) {
            let end = (index + DECODE_BATCH).min(codestreams.len());
            self.frames = decode_parallel(&codestreams[index..end])?;
            self.start = index;
        }
        Ok(&self.frames[index - self.start])
    }
}

fn decode_parallel(codestreams: &[Bytes]) -> Result<Vec<RawVideoFrame>> {
    let chunk = codestreams.len().div_ceil(DECODE_THREADS).max(1);
    thread::scope(|scope| {
        let workers: Vec<_> = codestreams
            .chunks(chunk)
            .map(|chunk| {
                scope.spawn(move || -> Result<Vec<RawVideoFrame>> {
                    let mut decoder = Htj2kDecoder::new()?;
                    chunk
                        .iter()
                        .map(|codestream| decoder.decode(codestream, 0, Timestamp::ZERO))
                        .collect()
                })
            })
            .collect();
        let mut frames = Vec::with_capacity(codestreams.len());
        for worker in workers {
            frames.extend(worker.join().expect("a decoding thread panicked")?);
        }
        Ok(frames)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::program::ClipPoint;

    #[test]
    fn slows_a_segment_by_repeating_its_frames() {
        // Act
        let indexes: Vec<usize> = (0..output_length(3, 0.5))
            .map(|output| source_index(output, 0.5, 3))
            .collect();

        // Assert
        assert_eq!(indexes, [0, 0, 1, 1, 2, 2]);
    }

    #[test]
    fn bounds_a_transition_by_both_segments() {
        // Act
        let crossfade = transition_frames(Transition::Crossfade { frames: 15 }, Some(&10), 30);
        let flash = transition_frames(Transition::Flash { frames: 10 }, Some(&30), 30);
        let first = transition_frames(Transition::Crossfade { frames: 15 }, None, 30);

        // Assert
        assert_eq!(
            crossfade,
            TransitionFrames {
                crossfade: 10,
                flash: 0
            }
        );
        assert_eq!(
            flash,
            TransitionFrames {
                crossfade: 0,
                flash: 5
            }
        );
        assert_eq!(first, TransitionFrames::default());
    }

    #[test]
    fn ramps_a_flash_up_to_the_cut_and_back_down() {
        // Arrange
        let flash = TransitionFrames {
            crossfade: 0,
            flash: 3,
        };

        // Act
        let leaving: Vec<Option<f32>> = (7..10).map(|output| flash.flash_out(output, 10)).collect();
        let entering: Vec<Option<f32>> = (0..4).map(|output| flash.flash_in(output)).collect();

        // Assert
        assert_eq!(leaving, [Some(0.25), Some(0.5), Some(0.75)]);
        assert_eq!(entering, [Some(0.75), Some(0.5), Some(0.25), None]);
    }

    fn solid_codestreams(format: RawVideoFormat, values: &[u8]) -> Vec<Bytes> {
        let mut encoder =
            transcode::htj2k::Htj2kEncoder::new(transcode::htj2k::Htj2kEncoderConfig {
                format,
                qstep: 0.002,
                decompositions: 3,
            })
            .unwrap();
        values
            .iter()
            .map(|&value| {
                encoder
                    .encode(&RawVideoFrame {
                        format,
                        pts: Timestamp::ZERO,
                        data: vec![value; format.frame_len()].into(),
                    })
                    .unwrap()
            })
            .collect()
    }

    fn segment(transition: Transition) -> Segment {
        Segment {
            camera: "cam".to_owned(),
            start: ClipPoint {
                group: 0,
                object: 0,
            },
            end: ClipPoint {
                group: 0,
                object: 0,
            },
            speed: 1.0,
            zoom: None,
            transition,
        }
    }

    #[test]
    fn overlaps_a_crossfade_and_keeps_the_order() {
        // Arrange: three frames of 40, then three of 200 crossfading over two
        let format = RawVideoFormat::new(32, 16).unwrap();
        let segments = [
            SegmentFrames {
                segment: segment(Transition::Cut),
                codestreams: solid_codestreams(format, &[40, 40, 40]),
            },
            SegmentFrames {
                segment: segment(Transition::Crossfade { frames: 2 }),
                codestreams: solid_codestreams(format, &[200, 200, 200]),
            },
        ];
        let mut luma = Vec::new();

        // Act
        render(&segments, &[], format, |picture| {
            luma.push(picture.into_frame(Timestamp::ZERO).data[0]);
            Ok(())
        })
        .unwrap();

        // Assert: four frames, the two overlapped ones a third and two thirds of the way
        assert_eq!(luma.len(), 4);
        assert_eq!(total_frames(&segments), 4);
        assert!(luma[0].abs_diff(40) <= 2);
        assert!(luma[1].abs_diff(93) <= 2);
        assert!(luma[2].abs_diff(147) <= 2);
        assert!(luma[3].abs_diff(200) <= 2);
    }
}
