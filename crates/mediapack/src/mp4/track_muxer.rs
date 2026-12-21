use anyhow::{Result, bail, ensure};
use bytes::Bytes;

use crate::{
    mp4::{
        held_video::HeldVideo,
        isobmff::{self, TrackInit},
    },
    sample::{AudioConfig, MediaEvent, VideoConfig, VideoSample},
};

const TRACK_ID: u32 = 1;

/// Muxes a single track so the init segment and the fragments travel apart:
/// draft-ietf-moq-cmsf-01 §3.1 places the init segment in the catalog and §3.3
/// gives each fragment, one sample as a `moof` followed by its `mdat`, its own
/// MoQT object.
pub struct Fmp4TrackMuxer {
    track: Track,
    sequence_number: u32,
    held_video: HeldVideo,
}

enum Track {
    Video(VideoConfig),
    Audio(AudioConfig),
}

impl Fmp4TrackMuxer {
    pub fn video(config: VideoConfig) -> Self {
        Self::new(Track::Video(config))
    }

    pub fn audio(config: AudioConfig) -> Self {
        Self::new(Track::Audio(config))
    }

    fn new(track: Track) -> Self {
        Self {
            track,
            sequence_number: 0,
            held_video: HeldVideo::default(),
        }
    }

    pub fn init_segment(&self) -> Result<Bytes> {
        let trak = match &self.track {
            Track::Video(config) => isobmff::video_trak(TRACK_ID, config)?,
            Track::Audio(config) => isobmff::audio_trak(TRACK_ID, config),
        };
        Ok(isobmff::init_segment(&[TrackInit {
            track_id: TRACK_ID,
            trak,
        }]))
    }

    /// A video sample is held back until the next one arrives, because its
    /// duration is the gap between the two decode times.
    pub fn push(&mut self, event: &MediaEvent) -> Result<Option<Bytes>> {
        match event {
            MediaEvent::Video(sample) => {
                if !matches!(self.track, Track::Video(_)) {
                    bail!("video sample pushed into an audio track");
                }
                let Some((previous, duration)) = self.held_video.push(sample) else {
                    return Ok(None);
                };
                self.video_fragment(&previous, duration).map(Some)
            }
            MediaEvent::Audio(sample) => {
                let Track::Audio(config) = &self.track else {
                    bail!("audio sample pushed into a video track");
                };
                self.sequence_number += 1;
                isobmff::audio_fragment(self.sequence_number, TRACK_ID, sample, config).map(Some)
            }
            MediaEvent::VideoConfig(update) => {
                let Track::Video(config) = &self.track else {
                    bail!("video configuration pushed into an audio track");
                };
                ensure!(
                    config == update,
                    "video configuration changed after the init segment"
                );
                Ok(None)
            }
            MediaEvent::AudioConfig(update) => {
                let Track::Audio(config) = &self.track else {
                    bail!("audio configuration pushed into a video track");
                };
                ensure!(
                    config == update,
                    "audio configuration changed after the init segment"
                );
                Ok(None)
            }
            MediaEvent::Streams(_) => Ok(None),
        }
    }

    pub fn finish(&mut self) -> Result<Option<Bytes>> {
        let Some((sample, duration)) = self.held_video.finish() else {
            return Ok(None);
        };
        self.video_fragment(&sample, duration).map(Some)
    }

    fn video_fragment(&mut self, sample: &VideoSample, duration: u32) -> Result<Bytes> {
        let Track::Video(config) = &self.track else {
            bail!("video sample pushed into an audio track");
        };
        self.sequence_number += 1;
        isobmff::video_fragment(self.sequence_number, TRACK_ID, sample, duration, config)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        mp4::{Demuxer, muxer::tests::boxes},
        sample::Timestamp,
        test_support::{audio_event, fixture_record, mono_48k, video_event},
    };

    fn kinds(data: &[u8]) -> Vec<String> {
        boxes(data).into_iter().map(|(kind, _)| kind).collect()
    }

    fn traf_box<'a>(fragment: &'a [u8], kind: &str) -> &'a [u8] {
        let find = |data: &'a [u8], kind: &str| {
            let mut children = boxes(data).into_iter();
            children.find(|(child, _)| child == kind).unwrap().1
        };
        find(find(find(fragment, "moof"), "traf"), kind)
    }

    fn traf_track_id(fragment: &[u8]) -> u32 {
        u32::from_be_bytes(traf_box(fragment, "tfhd")[4..8].try_into().unwrap())
    }

    fn video_samples(init: &[u8], fragments: &[&[u8]]) -> Vec<VideoSample> {
        let mut demuxer = Demuxer::new();
        std::iter::once(&init)
            .chain(fragments)
            .flat_map(|data| demuxer.push(data).unwrap())
            .filter_map(|event| match event {
                MediaEvent::Video(sample) => Some(sample),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn init_segment_describes_exactly_one_track() {
        // Arrange
        let muxer = Fmp4TrackMuxer::video(VideoConfig::Avc(fixture_record()));

        // Act
        let init = muxer.init_segment().unwrap();

        // Assert
        assert_eq!(kinds(&init), ["ftyp", "moov"]);
        let moov = boxes(boxes(&init)[1].1);
        assert_eq!(moov.iter().filter(|(kind, _)| kind == "trak").count(), 1);
        let mvex = moov.iter().find(|(kind, _)| kind == "mvex").unwrap().1;
        assert_eq!(boxes(mvex).len(), 1);
    }

    #[test]
    fn video_fragments_lag_one_sample_and_flag_the_keyframe() {
        // Arrange
        let mut muxer = Fmp4TrackMuxer::video(VideoConfig::Avc(fixture_record()));

        let init = muxer.init_segment().unwrap();

        // Act
        let first = muxer.push(&video_event(0, true)).unwrap();
        let second = muxer.push(&video_event(40, false)).unwrap().unwrap();
        let flushed = muxer.finish().unwrap().unwrap();

        // Assert
        assert!(first.is_none());
        let samples = video_samples(&init, &[&second, &flushed]);
        assert_eq!(samples.len(), 2);
        assert!(samples[0].is_keyframe);
        assert_eq!(samples[0].pts, Timestamp::from_millis(40));
        assert_eq!(kinds(&second), ["moof", "mdat"]);
        assert_eq!(traf_track_id(&second), TRACK_ID);
        assert!(!samples[1].is_keyframe);
        assert_eq!(kinds(&flushed), ["moof", "mdat"]);
    }

    #[test]
    fn a_video_fragment_finished_after_one_sample_lasts_a_nominal_frame() {
        // Arrange
        let mut muxer = Fmp4TrackMuxer::video(VideoConfig::Avc(fixture_record()));
        assert!(muxer.push(&video_event(0, true)).unwrap().is_none());

        // Act
        let flushed = muxer.finish().unwrap().unwrap();

        // Assert
        let trun = traf_box(&flushed, "trun");
        assert_eq!(&trun[12..16], 3_000_u32.to_be_bytes());
    }

    #[test]
    fn audio_fragments_are_emitted_per_sample() {
        // Arrange
        let mut muxer = Fmp4TrackMuxer::audio(AudioConfig::Aac(mono_48k()));

        // Act
        let fragment = muxer.push(&audio_event(0)).unwrap().unwrap();

        // Assert
        let sample_flags = &traf_box(&fragment, "trun")[20..24];
        assert_eq!(sample_flags, isobmff::SYNC_SAMPLE_FLAGS.to_be_bytes());
        assert_eq!(kinds(&fragment), ["moof", "mdat"]);
        assert_eq!(traf_track_id(&fragment), TRACK_ID);
        assert_eq!(boxes(&fragment)[1].1, [0xDE, 0xAD]);
        assert!(muxer.finish().unwrap().is_none());
    }

    #[test]
    fn numbers_the_fragments_of_each_track_from_one_in_order() {
        // Arrange
        let mut audio = Fmp4TrackMuxer::audio(AudioConfig::Aac(mono_48k()));
        let mut video = Fmp4TrackMuxer::video(VideoConfig::Avc(fixture_record()));
        let sequence_numbers = |fragments: &[Bytes]| -> Vec<u32> {
            fragments
                .iter()
                .map(|fragment| {
                    let moof = boxes(fragment)[0].1;
                    let mfhd = boxes(moof)[0].1;
                    u32::from_be_bytes(mfhd[4..8].try_into().unwrap())
                })
                .collect()
        };

        // Act
        let mut audio_fragments = Vec::new();
        for pts_ms in [0, 21, 42] {
            audio_fragments.extend(audio.push(&audio_event(pts_ms)).unwrap());
        }
        let mut video_fragments = Vec::new();
        for (dts_ms, is_keyframe) in [(0, true), (40, false), (80, false)] {
            video_fragments.extend(video.push(&video_event(dts_ms, is_keyframe)).unwrap());
        }
        video_fragments.extend(video.finish().unwrap());

        // Assert
        assert_eq!(sequence_numbers(&audio_fragments), [1, 2, 3]);
        assert_eq!(sequence_numbers(&video_fragments), [1, 2, 3]);
    }

    #[test]
    fn rejects_samples_of_the_other_track_kind() {
        // Arrange
        let mut video_muxer = Fmp4TrackMuxer::video(VideoConfig::Avc(fixture_record()));
        let mut audio_muxer = Fmp4TrackMuxer::audio(AudioConfig::Aac(mono_48k()));

        // Act / Assert
        assert!(video_muxer.push(&audio_event(0)).is_err());
        assert!(audio_muxer.push(&video_event(0, true)).is_err());
    }
}
