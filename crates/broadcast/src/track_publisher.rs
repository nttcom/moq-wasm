use std::sync::{Arc, OnceLock};

use anyhow::{Context, Result, bail};
use bytes::Bytes;
use mediapack::{
    AudioConfig, AudioSample, MediaEvent, Timestamp, VideoSample,
    loc::{Muxer as LocMuxer, VideoCodec, to_extension_headers},
    mp4::Fmp4TrackMuxer,
};
use moqt::{
    executor,
    publish::{GroupBoundary, OutgoingObject},
};

use crate::{
    broadcast::{
        AudioTrackInfo, Broadcast, SourceTracks, VideoTrackInfo, cmaf_track_name,
        timeline_track_name,
    },
    cmaf_video::CmafVideo,
    group_alignment::{GroupAlignment, StartedGroups},
    media_timeline::MediaTimeline,
};

/// One DEBUG line per sample as it enters (`ingest`) and as it is sent to the
/// relay (`publish`, with the group id and LOC capture timestamp a viewer
/// sees), so that what a viewer received can be checked against
/// what was sent: `RUST_LOG=broadcast::delivery=debug`.
const DELIVERY_LOG_TARGET: &str = "broadcast::delivery";
/// A late joiner starts at a group, so this bounds how far it joins behind the
/// live edge.
const AUDIO_ONLY_GROUP_DURATION_US: u64 = 1_000_000;

/// The clocks every track of one switching set stamps from, so renditions of
/// the source video carry the same capture timestamp and group id for the same
/// presentation time (draft-ietf-moq-cmsf-01 §3.2).
#[derive(Clone)]
pub(crate) struct SharedTiming {
    /// The wall-clock time of presentation time zero.
    capture_origin: Arc<OnceLock<Timestamp>>,
    pub(crate) alignment: Arc<GroupAlignment>,
}

impl SharedTiming {
    fn new() -> Self {
        Self {
            capture_origin: Arc::new(OnceLock::new()),
            alignment: Arc::new(GroupAlignment::new(wall_clock().micros())),
        }
    }

    /// The first call takes the wall clock as the capture time of
    /// `presentation_time`; later calls ignore it.
    pub(crate) fn capture_origin(&self, presentation_time: Timestamp) -> Timestamp {
        *self
            .capture_origin
            .get_or_init(|| wall_clock().saturating_sub(presentation_time))
    }

    pub(crate) fn seeded_capture_origin(&self) -> Option<Timestamp> {
        self.capture_origin.get().copied()
    }
}

pub(crate) struct TrackPublisher {
    broadcast: Broadcast,
    tracks: SourceTracks,
    /// The group the audio is being written into: the latest video keyframe
    /// group, so the audio tracks start a group when the video tracks do, or,
    /// while the source publishes no video, one the audio started itself.
    audio_group_id: Option<u64>,
    audio_only_group_start_us: Option<u64>,
    /// Between the video's configuration and its removal.
    video_published: bool,
    audio_config: Option<AudioConfig>,
    timeline: MediaTimeline,
    timing: SharedTiming,
    video_codec: VideoCodec,
    video_groups: StartedGroups,
    video_cmaf: Option<CmafVideo>,
    audio_cmaf: Option<Fmp4TrackMuxer>,
}

impl TrackPublisher {
    pub(crate) fn broadcast(&self) -> &Broadcast {
        &self.broadcast
    }

    pub(crate) fn new(broadcast: Broadcast, tracks: SourceTracks) -> Self {
        Self {
            broadcast,
            tracks,
            audio_group_id: None,
            audio_only_group_start_us: None,
            video_published: false,
            audio_config: None,
            timeline: MediaTimeline::default(),
            timing: SharedTiming::new(),
            video_codec: VideoCodec::H264,
            video_groups: StartedGroups::default(),
            video_cmaf: None,
            audio_cmaf: None,
        }
    }

    pub(crate) async fn remove_track(&mut self, track_name: &str) -> Result<()> {
        if track_name == self.tracks.video {
            self.video_published = false;
        }
        // Audio published again starts a group at once instead of writing into
        // the group the removal ended.
        if self.tracks.audio.as_deref() == Some(track_name) {
            self.audio_only_group_start_us = None;
        }
        self.broadcast.remove_track(track_name).await
    }

    pub(crate) fn shared_timing(&self) -> SharedTiming {
        self.timing.clone()
    }

    pub(crate) async fn push(&mut self, event: &MediaEvent) -> Result<()> {
        match event {
            MediaEvent::Streams(_) => Ok(()),
            MediaEvent::VideoConfig(config) => {
                self.video_published = true;
                self.video_codec = VideoCodec::from(config);
                self.video_cmaf = self.tracks.cmaf.then(|| CmafVideo::new(config.clone()));
                let info = VideoTrackInfo {
                    cmaf: self.tracks.cmaf,
                    switching_set: self.tracks.switching_set.clone(),
                    source: self.tracks.video.clone(),
                    bitrate: self.tracks.video_bitrate,
                    framerate: self.tracks.video_framerate,
                    still_frame_repeat: self.tracks.video_still_frame_repeat,
                    source_audio: self.tracks.audio.clone(),
                    ..VideoTrackInfo::from_config(config, self.tracks.video_label.clone())?
                };
                self.broadcast
                    .prepare_encoded_video(
                        &self.tracks.video,
                        self.tracks.cmaf,
                        self.tracks.keyframe_requests.as_ref(),
                        self.tracks.demand_sender.as_ref(),
                    )
                    .await?;
                self.broadcast
                    .update_video_catalog(&self.tracks.video, info)
                    .await
            }
            MediaEvent::AudioConfig(config) => {
                let audio = self
                    .tracks
                    .audio
                    .clone()
                    .context("the source has no audio track")?;
                self.audio_cmaf = match config {
                    AudioConfig::Aac(_) if self.tracks.cmaf => {
                        Some(Fmp4TrackMuxer::audio(config.clone()))
                    }
                    _ => None,
                };
                let info = AudioTrackInfo {
                    label: self.tracks.audio_label.clone(),
                    config: config.clone(),
                    cmaf: self.tracks.cmaf,
                    switching_set: self.tracks.switching_set.clone(),
                    source: self.tracks.video.clone(),
                };
                if let Some(demand_sender) = &self.tracks.demand_sender {
                    let cmaf_name = self.audio_cmaf.is_some().then(|| cmaf_track_name(&audio));
                    for name in std::iter::once(&audio).chain(cmaf_name.as_ref()) {
                        self.broadcast
                            .publish_on_demand(name, demand_sender.clone())
                            .await?;
                    }
                }
                self.broadcast.update_audio_catalog(&audio, info).await?;
                self.audio_config = Some(config.clone());
                // A track published while a group is open is sent from its
                // next group, which the audio starts at the next video
                // keyframe.
                if self.video_published
                    && let Some(requested) = &self.tracks.keyframe_requests
                {
                    requested.notify_one();
                }
                Ok(())
            }
            MediaEvent::Video(sample) => self.publish_video(sample).await,
            MediaEvent::Audio(sample) => self.publish_audio(sample).await,
        }
    }

    async fn publish_video(&mut self, sample: &VideoSample) -> Result<()> {
        tracing::debug!(
            target: DELIVERY_LOG_TARGET,
            stage = "ingest",
            namespace = %self.broadcast.namespace().join("/"),
            track = %self.tracks.video,
            pts_us = sample.pts.micros(),
            bytes = sample.data.len(),
            keyframe = sample.is_keyframe
        );
        let capture_origin = self.timing.capture_origin(sample.pts);
        let Some(object) = LocMuxer::new(capture_origin)
            .with_video_codec(self.video_codec)
            .push(&MediaEvent::Video(sample.clone()))
        else {
            return Ok(());
        };
        let captured_at = object.capture_timestamp();
        let bytes = object.payload.len();
        let group = self.video_groups.boundary(
            sample
                .is_keyframe
                .then(|| self.timing.alignment.keyframe(sample.pts.micros())),
        );
        let written = self
            .broadcast
            .send_object(
                &self.tracks.video,
                OutgoingObject {
                    group,
                    extension_headers: to_extension_headers(&object.extensions),
                    payload: object.payload,
                },
            )
            .await?;
        if written {
            tracing::debug!(
                target: DELIVERY_LOG_TARGET,
                stage = "publish",
                namespace = %self.broadcast.namespace().join("/"),
                track = %self.tracks.video,
                group_id = self
                    .timing
                    .alignment
                    .group_covering(sample.pts.micros())
                    .unwrap_or_default(),
                capture_us = captured_at.map_or(0, |at| at.micros()),
                pts_us = sample.pts.micros(),
                bytes,
                keyframe = sample.is_keyframe
            );
        }
        self.publish_cmaf_video(sample, group, capture_origin)
            .await?;
        let (GroupBoundary::At(group_id), Some(captured_at)) = (group, captured_at) else {
            return Ok(());
        };
        self.publish_timeline(group_id, captured_at).await
    }

    async fn publish_cmaf_video(
        &mut self,
        sample: &VideoSample,
        group: GroupBoundary,
        capture_origin: Timestamp,
    ) -> Result<()> {
        let Some(cmaf) = &mut self.video_cmaf else {
            return Ok(());
        };
        let Some(object) = cmaf.push(sample, group, capture_origin)? else {
            return Ok(());
        };
        self.broadcast
            .send_object(&cmaf_track_name(&self.tracks.video), object)
            .await?;
        Ok(())
    }

    /// The group's first sample was captured at `captured_at`, which is also
    /// its presentation time on the LOC and CMAF tracks.
    async fn publish_timeline(&mut self, group_id: u64, captured_at: Timestamp) -> Result<()> {
        self.timeline
            .record(group_id, captured_at.micros(), captured_at.millis());
        self.broadcast
            .send_object(
                &timeline_track_name(&self.tracks.video),
                OutgoingObject::plain(GroupBoundary::Next, Bytes::from(self.timeline.document()?)),
            )
            .await?;
        Ok(())
    }

    /// Audio pushed after the video's configuration and before its first
    /// keyframe has no group to belong to and is dropped, as the video before
    /// its first keyframe is. Without video the audio starts the source's
    /// groups, so it writes their media timeline records.
    async fn publish_audio(&mut self, sample: &AudioSample) -> Result<()> {
        let (Some(_), Some(audio)) = (&self.audio_config, self.tracks.audio.clone()) else {
            bail!("audio sample received before its AudioConfig");
        };
        tracing::debug!(
            target: DELIVERY_LOG_TARGET,
            stage = "ingest",
            namespace = %self.broadcast.namespace().join("/"),
            track = %audio,
            pts_us = sample.pts.micros(),
            bytes = sample.data.len()
        );
        let follows_video = self.audio_follows_video();
        let Some(group) = self.audio_group(sample.pts.micros()) else {
            return Ok(());
        };
        let capture_origin = self.timing.capture_origin(sample.pts);
        let Some(object) = LocMuxer::new(capture_origin).push(&MediaEvent::Audio(sample.clone()))
        else {
            return Ok(());
        };
        let captured_at = object.capture_timestamp();
        let bytes = object.payload.len();
        let written = self
            .broadcast
            .send_object(
                &audio,
                OutgoingObject {
                    group,
                    extension_headers: to_extension_headers(&object.extensions),
                    payload: object.payload,
                },
            )
            .await?;
        if written {
            tracing::debug!(
                target: DELIVERY_LOG_TARGET,
                stage = "publish",
                namespace = %self.broadcast.namespace().join("/"),
                track = %audio,
                group_id = self.audio_group_id.unwrap_or_default(),
                capture_us = captured_at.map_or(0, |at| at.micros()),
                pts_us = sample.pts.micros(),
                bytes
            );
        }
        self.publish_cmaf_audio(&audio, sample, group, capture_origin)
            .await?;
        let (GroupBoundary::At(group_id), false, Some(captured_at)) =
            (group, follows_video, captured_at)
        else {
            return Ok(());
        };
        self.publish_timeline(group_id, captured_at).await
    }

    async fn publish_cmaf_audio(
        &mut self,
        audio: &str,
        sample: &AudioSample,
        group: GroupBoundary,
        capture_origin: Timestamp,
    ) -> Result<()> {
        let Some(muxer) = &mut self.audio_cmaf else {
            return Ok(());
        };
        let captured = AudioSample {
            pts: capture_origin.saturating_add(sample.pts),
            ..sample.clone()
        };
        let Some(fragment) = muxer.push(&MediaEvent::Audio(captured))? else {
            return Ok(());
        };
        self.broadcast
            .send_object(
                &cmaf_track_name(audio),
                OutgoingObject::plain(group, fragment.data),
            )
            .await?;
        Ok(())
    }

    /// A rendition numbers a keyframe on its own task, which can be before this
    /// task takes the video's configuration. A group the audio then numbered for
    /// an earlier time would have a later id than the keyframe's group, which
    /// the audio enters next, so the audio numbers none until it has entered
    /// the newest group.
    fn audio_follows_video(&self) -> bool {
        self.video_published || self.timing.alignment.newest() != self.audio_group_id
    }

    /// Without video the audio takes its group ids from the video's alignment,
    /// so they keep increasing when video starts.
    fn audio_group(&mut self, presentation_us: u64) -> Option<GroupBoundary> {
        if !self.audio_follows_video() {
            let due = self.audio_only_group_start_us.is_none_or(|start| {
                presentation_us.saturating_sub(start) >= AUDIO_ONLY_GROUP_DURATION_US
            });
            if !due {
                return Some(GroupBoundary::Within);
            }
            self.audio_only_group_start_us = Some(presentation_us);
            let group_id = self.timing.alignment.keyframe(presentation_us);
            self.audio_group_id = Some(group_id);
            return Some(GroupBoundary::At(group_id));
        }
        self.audio_only_group_start_us = None;
        let group_id = self.timing.alignment.group_covering(presentation_us)?;
        if self.audio_group_id == Some(group_id) {
            return Some(GroupBoundary::Within);
        }
        self.audio_group_id = Some(group_id);
        Some(GroupBoundary::At(group_id))
    }
}

fn wall_clock() -> Timestamp {
    Timestamp::from_micros(executor::system_time().as_micros() as u64)
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use mediapack::aac::AudioSpecificConfig;
    use tokio::sync::{Notify, mpsc};

    use super::*;
    use crate::{
        broadcast::{VIDEO_TRACK_NAME, VideoTrackInfo},
        test_support::{
            FakeRelay, TEST_TIMEOUT, VIDEO_TICK_US, decode_times, keyframe_at, unwatched_broadcast,
            video_sample, vp8_config,
        },
    };

    /// A publisher whose relay the test does not look at; `name` keeps the
    /// relay's certificate apart from other tests'.
    async fn publisher(name: &str) -> TrackPublisher {
        TrackPublisher::new(
            unwatched_broadcast(name, &["ns"]).await,
            SourceTracks::default(),
        )
    }

    fn opus_config() -> MediaEvent {
        MediaEvent::AudioConfig(AudioConfig::Opus {
            sample_rate: 48_000,
            channels: 1,
        })
    }

    fn audio_at(pts_us: u64) -> MediaEvent {
        MediaEvent::Audio(AudioSample {
            data: Bytes::from_static(b"opus"),
            pts: Timestamp::from_micros(pts_us),
            audio_level: None,
        })
    }

    fn video_at(dts_us: u64, is_keyframe: bool) -> MediaEvent {
        MediaEvent::Video(video_sample(dts_us, is_keyframe))
    }

    fn recorded(publisher: &TrackPublisher) -> Vec<(u64, u64)> {
        let records: Vec<(u64, (u64, u64), u64)> =
            serde_json::from_slice(&publisher.timeline.document().unwrap()).unwrap();
        records
            .into_iter()
            .map(|(presentation_ms, (group_id, _), _)| (presentation_ms, group_id))
            .collect()
    }

    fn captured_ms(publisher: &TrackPublisher, pts_us: u64) -> u64 {
        let origin = publisher.timing.seeded_capture_origin().unwrap();
        origin
            .saturating_add(Timestamp::from_micros(pts_us))
            .millis()
    }

    #[tokio::test]
    async fn audio_published_while_video_is_published_asks_for_a_keyframe() {
        // Arrange: a source that keyframes on request has published its video
        let requested = Arc::new(Notify::new());
        let mut publisher = TrackPublisher::new(
            unwatched_broadcast("audio-published-while-video-is-published", &["ns"]).await,
            SourceTracks {
                keyframe_requests: Some(requested.clone()),
                ..SourceTracks::default()
            },
        );
        let video = MediaEvent::VideoConfig(vp8_config());
        publisher.push(&video).await.unwrap();

        // Act
        publisher.push(&opus_config()).await.unwrap();

        // Assert: the audio is sent from the group that keyframe starts
        let asked = tokio::time::timeout(Duration::ZERO, requested.notified()).await;
        assert!(asked.is_ok());
    }

    #[tokio::test]
    async fn without_video_the_audio_records_each_group_it_starts() {
        // Arrange
        let mut publisher = publisher("without-video-the-audio-records-each-gro").await;
        publisher.push(&opus_config()).await.unwrap();

        // Act
        for pts in [0, 20_000, 1_000_000] {
            publisher.push(&audio_at(pts)).await.unwrap();
        }

        // Assert
        let first = publisher.timing.alignment.aligned(0).unwrap();
        assert_eq!(
            recorded(&publisher),
            [
                (captured_ms(&publisher, 0), first),
                (captured_ms(&publisher, 1_000_000), first + 1)
            ]
        );
    }

    #[tokio::test]
    async fn the_audio_continues_the_timeline_once_the_video_is_removed() {
        // Arrange: the audio at 20 ms takes the group of the video keyframe at 0
        let mut publisher = publisher("the-audio-continues-the-timeline-once-th").await;
        publisher.push(&opus_config()).await.unwrap();
        publisher.video_published = true;
        publisher.push(&keyframe_at(0)).await.unwrap();
        publisher.push(&audio_at(20_000)).await.unwrap();

        // Act
        publisher.remove_track(VIDEO_TRACK_NAME).await.unwrap();
        publisher.push(&audio_at(1_500_000)).await.unwrap();

        // Assert
        let keyframe = publisher.timing.alignment.aligned(0).unwrap();
        assert_eq!(
            recorded(&publisher),
            [
                (captured_ms(&publisher, 0), keyframe),
                (captured_ms(&publisher, 1_500_000), keyframe + 1)
            ]
        );
    }

    #[tokio::test]
    async fn audio_without_video_starts_a_group_every_second() {
        // Arrange
        let mut publisher = publisher("audio-without-video-starts-a-group-every").await;

        // Act
        let groups: Vec<_> = [0, 20_000, 1_000_000, 1_020_000]
            .map(|pts| publisher.audio_group(pts))
            .into();

        // Assert
        let first = publisher.timing.alignment.aligned(0).unwrap();
        assert_eq!(
            groups,
            [
                Some(GroupBoundary::At(first)),
                Some(GroupBoundary::Within),
                Some(GroupBoundary::At(first + 1)),
                Some(GroupBoundary::Within)
            ]
        );
    }

    #[tokio::test]
    async fn audio_published_again_after_its_removal_starts_a_group_at_once() {
        // Arrange
        let mut publisher = publisher("audio-published-again-after-its-removal-").await;
        let first = publisher.audio_group(0);
        let audio = publisher.tracks.audio.clone().unwrap();

        // Act
        publisher.remove_track(&audio).await.unwrap();
        let again = publisher.audio_group(20_000);

        // Assert
        let Some(GroupBoundary::At(first)) = first else {
            panic!("expected the first audio sample to start a group");
        };
        assert_eq!(again, Some(GroupBoundary::At(first + 1)));
    }

    #[tokio::test]
    async fn audio_waits_for_the_keyframe_a_rendition_numbered_before_the_video_configuration() {
        // Arrange
        let mut publisher = publisher("audio-waits-for-the-keyframe-a-rendition").await;
        let keyframe = publisher.timing.alignment.keyframe(50_000);

        // Act
        let before_keyframe = publisher.audio_group(40_000);
        let at_keyframe = publisher.audio_group(60_000);
        publisher.video_published = true;
        let after_configuration = publisher.audio_group(80_000);

        // Assert
        assert_eq!(before_keyframe, None);
        assert_eq!(at_keyframe, Some(GroupBoundary::At(keyframe)));
        assert_eq!(after_configuration, Some(GroupBoundary::Within));
    }

    #[tokio::test]
    async fn the_audio_leaves_the_record_of_a_group_a_rendition_started_to_the_video() {
        // Arrange
        let mut publisher = publisher("the-audio-leaves-the-record-of-a-group-a").await;
        publisher.timing.alignment.keyframe(50_000);
        publisher.push(&opus_config()).await.unwrap();

        // Act
        publisher.push(&audio_at(60_000)).await.unwrap();

        // Assert
        assert_eq!(recorded(&publisher), []);
    }

    #[tokio::test]
    async fn audio_follows_the_video_keyframes_until_the_video_is_removed() {
        // Arrange: video is published and has a keyframe at 0
        let mut publisher = publisher("audio-follows-the-video-keyframes-until-").await;
        publisher.video_published = true;
        let keyframe = publisher.timing.alignment.keyframe(0);

        // Act
        let with_video = publisher.audio_group(1_500_000);
        publisher.remove_track(VIDEO_TRACK_NAME).await.unwrap();
        let without_video = publisher.audio_group(1_520_000);

        // Assert
        assert_eq!(with_video, Some(GroupBoundary::At(keyframe)));
        assert_eq!(without_video, Some(GroupBoundary::At(keyframe + 1)));
    }

    #[tokio::test]
    async fn the_cmaf_keyframe_whose_decode_time_repeats_takes_the_loc_keyframe_group() {
        // Arrange: the CMAF muxer moves a keyframe that repeats the previous decode time one tick later
        let mut publisher = TrackPublisher::new(
            unwatched_broadcast("the-cmaf-keyframe-whose-decode-time-repe", &["ns"]).await,
            SourceTracks {
                cmaf: true,
                ..SourceTracks::default()
            },
        );
        let video = MediaEvent::VideoConfig(vp8_config());
        publisher.push(&video).await.unwrap();
        publisher.push(&opus_config()).await.unwrap();

        // Act
        for (dts_us, is_keyframe) in [(0, true), (40_000, false), (40_000, true), (80_000, false)] {
            publisher
                .push(&video_at(dts_us, is_keyframe))
                .await
                .unwrap();
        }
        publisher.push(&audio_at(60_000)).await.unwrap();

        // Assert: no group is numbered beyond the LOC keyframe's, and the audio enters it
        let keyframe = publisher.timing.alignment.aligned(40_000);
        assert_eq!(publisher.timing.alignment.newest(), keyframe);
        assert_eq!(publisher.audio_group_id, keyframe);
    }

    mod properties {
        use std::collections::BTreeSet;

        use proptest::prelude::*;

        use super::*;
        use crate::{
            cmaf_video::CmafVideo,
            group_alignment::{REMEMBERED_KEYFRAMES, StartedGroups},
        };

        /// One VIDEO_TIMESCALE tick of the fMP4 muxer is 11.1 µs, so gaps of
        /// 0 to 3 ticks reach the samples it moves one tick later.
        fn gap_us(frame_us: u64) -> impl Strategy<Value = u64> {
            prop_oneof![Just(0), 1..=34u64, Just(frame_us)]
        }

        #[derive(Debug, Clone)]
        enum Step {
            /// The source's next frame, and whether the rendition keyframes on it.
            Source {
                gap_us: u64,
                is_keyframe: bool,
                rendition_keyframe: bool,
            },
            /// The rendition takes the next frame the source has taken, if any.
            Rendition,
            Audio {
                gap_us: u64,
            },
        }

        fn step() -> impl Strategy<Value = Step> {
            prop_oneof![
                (gap_us(33_333), any::<bool>(), any::<bool>()).prop_map(
                    |(gap_us, is_keyframe, rendition_keyframe)| Step::Source {
                        gap_us,
                        is_keyframe,
                        rendition_keyframe,
                    }
                ),
                Just(Step::Rendition),
                gap_us(21_333).prop_map(|gap_us| Step::Audio { gap_us }),
            ]
        }

        fn group_ids(boundaries: &[GroupBoundary]) -> Vec<u64> {
            boundaries
                .iter()
                .filter_map(|boundary| match boundary {
                    GroupBoundary::At(group_id) => Some(*group_id),
                    _ => None,
                })
                .collect()
        }

        #[derive(Default)]
        struct Published {
            video: Vec<GroupBoundary>,
            video_cmaf: Vec<GroupBoundary>,
            rendition: Vec<GroupBoundary>,
            rendition_cmaf: Vec<GroupBoundary>,
            audio: Vec<GroupBoundary>,
            /// The rendition keyframes on a source keyframe still remembered
            /// that neither took its group id nor followed a rendition frame of
            /// the same time that did, with the id they missed.
            rendition_misses: Vec<(u64, GroupBoundary)>,
        }

        /// The broadcast of every case's publisher, which numbers groups
        /// without sending anything: a broadcast takes a relay session, too
        /// slow to open per case. Its runtime keeps serving that session.
        fn numbering_broadcast() -> Broadcast {
            static SHARED: OnceLock<(tokio::runtime::Runtime, Broadcast)> = OnceLock::new();
            let (_, broadcast) = SHARED.get_or_init(|| {
                let runtime = tokio::runtime::Runtime::new().unwrap();
                let broadcast = runtime.block_on(unwatched_broadcast("numbering", &["ns"]));
                (runtime, broadcast)
            });
            broadcast.clone()
        }

        /// Numbers the groups the way `publish_video`, a `FollowSource`
        /// `RenditionTrack` and `publish_audio` do.
        fn publish(steps: &[Step]) -> Published {
            let mut publisher = TrackPublisher::new(numbering_broadcast(), SourceTracks::default());
            publisher.video_published = true;
            let alignment = publisher.timing.alignment.clone();
            let mut video_cmaf = CmafVideo::new(vp8_config());
            let mut rendition_cmaf = CmafVideo::new(vp8_config());
            let mut published = Published::default();
            let mut source_frames = Vec::new();
            let mut source_keyframes = 0;
            let mut rendition_taken = 0;
            let (mut video_us, mut audio_us) = (0, 0);
            let (mut video_groups, mut rendition_groups) =
                (StartedGroups::default(), StartedGroups::default());
            for step in steps {
                match *step {
                    Step::Source {
                        gap_us,
                        is_keyframe,
                        rendition_keyframe,
                    } => {
                        video_us += gap_us;
                        let frame = video_sample(video_us, is_keyframe);
                        let group = video_groups
                            .boundary(frame.is_keyframe.then(|| alignment.keyframe(video_us)));
                        published.video.push(group);
                        source_keyframes += usize::from(is_keyframe);
                        if let Some(object) =
                            video_cmaf.push(&frame, group, Timestamp::ZERO).unwrap()
                        {
                            published.video_cmaf.push(object.group);
                        }
                        source_frames.push((
                            video_sample(video_us, rendition_keyframe),
                            group,
                            source_keyframes,
                        ));
                    }
                    Step::Rendition => {
                        let Some((frame, source_group, keyframe_number)) =
                            source_frames.get(rendition_taken)
                        else {
                            continue;
                        };
                        rendition_taken += 1;
                        let group = rendition_groups.boundary(
                            frame
                                .is_keyframe
                                .then(|| alignment.aligned(frame.pts.micros()))
                                .flatten(),
                        );
                        let already_started =
                            |id: &u64| published.rendition.contains(&GroupBoundary::At(*id));
                        if let GroupBoundary::At(source_id) = source_group
                            && frame.is_keyframe
                            && source_keyframes - keyframe_number < REMEMBERED_KEYFRAMES
                            && group != *source_group
                            && !already_started(source_id)
                        {
                            published.rendition_misses.push((*source_id, group));
                        }
                        published.rendition.push(group);
                        if let Some(object) =
                            rendition_cmaf.push(frame, group, Timestamp::ZERO).unwrap()
                        {
                            published.rendition_cmaf.push(object.group);
                        }
                    }
                    Step::Audio { gap_us } => {
                        audio_us += gap_us;
                        if let Some(group) = publisher.audio_group(audio_us) {
                            published.audio.push(group);
                        }
                    }
                }
            }
            published
        }

        proptest! {
            #[test]
            fn every_track_takes_source_video_group_ids_in_increasing_order(
                steps in prop::collection::vec(step(), 0..600),
            ) {
                // Act
                let published = publish(&steps);

                // Assert: `OriginalPublisher` rejects a group id that does not increase
                let source_ids: BTreeSet<u64> = group_ids(&published.video).into_iter().collect();
                for (track, boundaries) in [
                    ("video", &published.video),
                    ("video_cmaf", &published.video_cmaf),
                    ("rendition", &published.rendition),
                    ("rendition_cmaf", &published.rendition_cmaf),
                    ("audio", &published.audio),
                ] {
                    let ids = group_ids(boundaries);
                    prop_assert!(ids.windows(2).all(|pair| pair[0] < pair[1]), "{track}: {ids:?}");
                    prop_assert!(ids.iter().all(|id| source_ids.contains(id)), "{track}: {ids:?}");
                }
                // Assert: a rendition keyframe takes the id of the source keyframe it follows
                prop_assert_eq!(&published.rendition_misses, &[]);
                // Assert: each fragment starts the group its LOC object started (cmsf-01 §3.2)
                prop_assert_eq!(
                    &published.video_cmaf[..],
                    &published.video[..published.video_cmaf.len()]
                );
                prop_assert_eq!(
                    &published.rendition_cmaf[..],
                    &published.rendition[..published.rendition_cmaf.len()]
                );
            }
        }
    }
    async fn relay_publisher(relay: &FakeRelay, tracks: SourceTracks) -> TrackPublisher {
        TrackPublisher::new(relay.broadcast(&["live"]).await, tracks)
    }

    #[tokio::test]
    async fn the_video_is_listed_with_its_source_s_tracks() {
        // Arrange: the source is a camera profile, as `ingest-gateway pull` names it
        let mut relay = FakeRelay::spawn("publisher-catalog");
        let broadcast = relay.broadcast(&["live"]).await;
        broadcast
            .update_video_catalog(
                "video/profile_2",
                VideoTrackInfo {
                    switching_set: "profile".to_string(),
                    source: "video/profile_2".to_string(),
                    cmaf: false,
                    ..VideoTrackInfo::from_config(&vp8_config(), "Profile 2".to_string()).unwrap()
                },
            )
            .await
            .unwrap();
        let mut publisher = TrackPublisher::new(
            broadcast,
            SourceTracks {
                video: "video/profile_1".to_string(),
                switching_set: "profile".to_string(),
                cmaf: false,
                video_bitrate: Some(300_000),
                video_framerate: Some(15),
                video_still_frame_repeat: Some(1_000),
                ..SourceTracks::default()
            },
        );

        // Act
        publisher
            .push(&MediaEvent::VideoConfig(vp8_config()))
            .await
            .unwrap();
        let catalog = relay.newest_catalog().await;

        // Assert
        let tracks = catalog.tracks;
        let track = |name: &str| tracks.iter().find(|track| track.name == name);
        let video = track("video/profile_1").expect("the video must be listed");
        let other = track("video/profile_2").unwrap();
        assert_eq!(video.bitrate, Some(300_000));
        assert_eq!(video.framerate, Some(15.0));
        assert_eq!(video.still_frame_repeat, Some(1_000));
        assert_eq!(other.still_frame_repeat, None);
        assert!(video.alt_group.is_some() && video.alt_group == other.alt_group);
        assert!(track("video/profile_1_cmaf").is_none());
        assert!(track("video/profile_1_timeline").is_some());
        assert!(track("video_timeline").is_none());
    }

    #[tokio::test]
    async fn a_source_with_another_audio_name_lists_no_audio_placeholder() {
        // Arrange
        let mut relay = FakeRelay::spawn("publisher-no-audio-placeholder");
        let mut publisher = relay_publisher(
            &relay,
            SourceTracks {
                video: "video".to_string(),
                audio: Some("mic".to_string()),
                ..SourceTracks::default()
            },
        )
        .await;

        // Act
        publisher
            .push(&MediaEvent::VideoConfig(vp8_config()))
            .await
            .unwrap();
        let catalog = relay.newest_catalog().await;

        // Assert
        assert!(catalog.tracks.iter().any(|track| track.name == "video"));
        assert!(!catalog.tracks.iter().any(|track| track.name == "audio"));
    }

    #[tokio::test]
    async fn a_subscriber_of_the_cmaf_video_receives_its_fragments() {
        // Arrange
        let mut relay = FakeRelay::spawn("publisher-cmaf-video");
        let mut publisher = relay_publisher(&relay, SourceTracks::default()).await;
        publisher
            .push(&MediaEvent::VideoConfig(vp8_config()))
            .await
            .unwrap();
        let subscription = relay.subscribe("live", "video_cmaf").await;

        // Act: a fragment is muxed once the next sample gives its duration
        publisher.push(&keyframe_at(40_000)).await.unwrap();
        publisher.push(&video_at(80_000, false)).await.unwrap();

        // Assert
        let fragment = relay.first_object(&subscription).await;
        assert!(fragment.payload.windows(4).any(|window| window == b"moof"));
    }

    #[tokio::test]
    async fn the_cmaf_video_decodes_at_the_capture_timestamp_of_the_loc_video() {
        // Arrange
        let mut relay = FakeRelay::spawn("publisher-cmaf-video-clock");
        let mut publisher = relay_publisher(&relay, SourceTracks::default()).await;
        publisher
            .push(&MediaEvent::VideoConfig(vp8_config()))
            .await
            .unwrap();
        let subscription = relay.subscribe("live", "video_cmaf").await;

        // Act
        publisher.push(&keyframe_at(40_000)).await.unwrap();
        publisher.push(&video_at(80_000, false)).await.unwrap();

        // Assert
        let fragment = relay.first_object(&subscription).await;
        let init = Fmp4TrackMuxer::video(vp8_config()).init_segment().unwrap();
        let decoded = decode_times(&init, &[fragment.payload]);
        let captured = publisher
            .timing
            .seeded_capture_origin()
            .unwrap()
            .saturating_add(Timestamp::from_micros(40_000));
        assert_eq!(decoded.len(), 1);
        assert!(decoded[0].micros().abs_diff(captured.micros()) <= VIDEO_TICK_US);
    }

    #[tokio::test]
    async fn the_cmaf_audio_decodes_at_the_capture_timestamp_of_the_loc_audio() {
        // Arrange
        let mut relay = FakeRelay::spawn("publisher-cmaf-audio-clock");
        let mut publisher = relay_publisher(&relay, SourceTracks::default()).await;
        let config = AudioConfig::Aac(AudioSpecificConfig::new(2, 48_000, 1));
        publisher
            .push(&MediaEvent::AudioConfig(config.clone()))
            .await
            .unwrap();
        let subscription = relay.subscribe("live", "audio_cmaf").await;

        // Act
        publisher.push(&audio_at(20_000)).await.unwrap();

        // Assert: 21 µs is one tick of the 48 kHz timescale, rounded up
        let fragment = relay.first_object(&subscription).await;
        let init = Fmp4TrackMuxer::audio(config).init_segment().unwrap();
        let decoded = decode_times(&init, &[fragment.payload]);
        let captured = publisher
            .timing
            .seeded_capture_origin()
            .unwrap()
            .saturating_add(Timestamp::from_micros(20_000));
        assert_eq!(decoded.len(), 1);
        assert!(decoded[0].micros().abs_diff(captured.micros()) <= 21);
    }

    #[tokio::test]
    async fn a_subscriber_of_the_cmaf_audio_receives_its_fragments() {
        // Arrange
        let mut relay = FakeRelay::spawn("publisher-cmaf-audio");
        let mut publisher = relay_publisher(&relay, SourceTracks::default()).await;
        publisher
            .push(&MediaEvent::AudioConfig(AudioConfig::Aac(
                AudioSpecificConfig::new(2, 48_000, 1),
            )))
            .await
            .unwrap();
        let subscription = relay.subscribe("live", "audio_cmaf").await;

        // Act
        publisher.push(&audio_at(0)).await.unwrap();

        // Assert
        let fragment = relay.first_object(&subscription).await;
        assert!(fragment.payload.windows(4).any(|window| window == b"moof"));
    }

    #[tokio::test]
    async fn an_on_demand_aac_audio_reports_the_demand_of_its_cmaf_sibling() {
        // Arrange
        let relay = FakeRelay::spawn("publisher-cmaf-audio-demand");
        let (demand_sender, mut demand_receiver) = mpsc::unbounded_channel();
        let mut publisher = relay_publisher(
            &relay,
            SourceTracks {
                demand_sender: Some(demand_sender),
                ..SourceTracks::default()
            },
        )
        .await;

        // Act
        publisher
            .push(&MediaEvent::AudioConfig(AudioConfig::Aac(
                AudioSpecificConfig::new(2, 48_000, 1),
            )))
            .await
            .unwrap();
        let mut reported = Vec::new();
        while reported.len() < 2 {
            let demand = tokio::time::timeout(TEST_TIMEOUT, demand_receiver.recv())
                .await
                .expect("each audio track must report its demand")
                .unwrap();
            reported.push(demand.track_name);
        }

        // Assert
        reported.sort();
        assert_eq!(reported, ["audio", "audio_cmaf"]);
    }
}
