mod demand_changes;
mod rendition_task;

use std::{
    fmt,
    future::Future,
    sync::{Arc, Mutex},
};

use bytes::Bytes;
use mediapack::{
    AudioConfig, AudioLevel, AudioSample, MediaEvent, Timestamp,
    aac::AudioSpecificConfig,
    loc::{Demuxer as LocDemuxer, LocExtension, LocObject, TIMESTAMP_ID, VideoCodec},
};
use moqt::{TrackName, publish::TrackDemand};
use tokio::sync::{Notify, mpsc, oneshot, watch};

use crate::{
    broadcast::{AudioDelivery, Broadcast, SourceTracks, cmaf_track_name, timeline_track_name},
    publish_queue::{PushOutcome, Queued, queue_removal},
    rendition_track::{RenditionConfig, RenditionKeyframes, RenditionTrack},
    writer::{BroadcastWriter, remove_track_after},
};
pub use demand_changes::DemandChanges;
use rendition_task::{RenditionCommand, RenditionTask};

pub struct MediaSourceConfig {
    pub video: String,
    /// `None` for a video-only source, which refuses audio and whose `video`
    /// lists no `audio` placeholder in the catalog.
    pub audio: Option<String>,
    /// The video's label; the audio is labelled `<label> audio`.
    pub label: String,
    /// The video encoder's target in bits per second.
    pub video_bitrate: Option<u64>,
    /// The frame rate the video encoder is capped at.
    pub video_framerate: Option<u32>,
    /// Milliseconds after which the source repeats a picture that stands still.
    pub video_still_frame_repeat: Option<u64>,
    pub cmaf: bool,
    /// Publishes the video, its renditions and the audio on demand
    /// (draft-18 §10.10), reported through `MediaSource::demand_changes`.
    pub on_demand: bool,
    pub audio_delivery: AudioDelivery,
    /// `SourceTracks::audio_dred`.
    pub audio_dred: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrackKind {
    Video,
    Audio,
}

impl TrackKind {
    fn track_name(self, tracks: &SourceTracks) -> Option<&str> {
        match self {
            Self::Video => Some(&tracks.video),
            Self::Audio => tracks.audio.as_deref(),
        }
    }
}

#[derive(Debug)]
#[non_exhaustive]
pub enum MediaSourceError {
    /// The codec, its configuration or the frame cannot be published.
    InvalidMedia(anyhow::Error),
    VideoNotConfigured,
    /// The source stopped publishing, as when its relay session ended or its
    /// broadcast was closed.
    Stopped(anyhow::Error),
}

impl fmt::Display for MediaSourceError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidMedia(error) | Self::Stopped(error) => write!(formatter, "{error:#}"),
            Self::VideoNotConfigured => write!(formatter, "configure the video before its frames"),
        }
    }
}

impl std::error::Error for MediaSourceError {}

/// Publishes pre-encoded video/audio LOC tracks, renditions, catalog, and media timeline to a `Broadcast`,
/// whose `close` ends them. `new` spawns a publish task; call inside `moqt::executor`'s runtime (Tokio on native).
pub struct MediaSource {
    writer: BroadcastWriter,
    video: Option<LocDemuxer>,
    keyframe_requests: Arc<Notify>,
    demand_changes: Option<DemandChanges>,
    ending: Arc<SourceEnding>,
}

pub(crate) struct SourceEnding {
    pub(crate) video: String,
    audio: Option<String>,
    removals: mpsc::WeakSender<Queued>,
    renditions: Mutex<Vec<RenditionCommands>>,
}

struct RenditionCommands {
    track_name: String,
    command_sender: mpsc::Sender<RenditionCommand>,
}

impl MediaSource {
    pub fn new(broadcast: Broadcast, config: MediaSourceConfig) -> Self {
        let keyframe_requests = Arc::new(Notify::new());
        let (demand_sender, demand_changes) = config
            .on_demand
            .then(|| {
                let (demand_sender, demand_receiver) = mpsc::unbounded_channel();
                let on_change =
                    keyframe_on_video_demand(config.audio.as_deref(), keyframe_requests.clone());
                (
                    demand_sender,
                    DemandChanges::run(demand_receiver, on_change),
                )
            })
            .unzip();
        let tracks = SourceTracks {
            switching_set: config.video.clone(),
            video: config.video,
            audio_label: format!("{} audio", config.label),
            video_label: config.label,
            audio: config.audio,
            cmaf: config.cmaf,
            video_bitrate: config.video_bitrate,
            video_framerate: config.video_framerate,
            video_still_frame_repeat: config.video_still_frame_repeat,
            keyframe_requests: Some(keyframe_requests.clone()),
            demand_sender,
            audio_delivery: config.audio_delivery,
            audio_dred: config.audio_dred,
        };
        let writer = BroadcastWriter::run(broadcast.clone(), tracks);
        let ending = Arc::new(SourceEnding {
            video: writer.source_tracks().video.clone(),
            audio: writer.source_tracks().audio.clone(),
            removals: writer.removal_sender(),
            renditions: Mutex::default(),
        });
        broadcast.add_source(&ending);
        Self {
            writer,
            video: None,
            keyframe_requests,
            demand_changes,
            ending,
        }
    }

    /// `codec` is a WebCodecs codec string: `avc1.*` or `avc3.*` and
    /// `hvc1.*` or `hev1.*` in Annex B, `vp8`, `vp09.*` or `av01.*`.
    pub fn configure_video(&mut self, codec: &str) -> Result<(), MediaSourceError> {
        ensure_open(self.writer.broadcast())?;
        self.video = Some(video_demuxer(codec)?);
        Ok(())
    }

    /// One encoded frame. A keyframe opens a group and sets the track's
    /// configuration (for H.264 and H.265, its parameter sets).
    /// `timestamp_micros` must not run backwards.
    pub fn push_video(
        &mut self,
        data: Bytes,
        timestamp_micros: u64,
    ) -> Result<PushOutcome, MediaSourceError> {
        ensure_open(self.writer.broadcast())?;
        let events = demux(self.video.as_mut(), data, timestamp_micros)?;
        push_frame(events, |event| self.push(event))
    }

    /// `codec` is `opus`, or an AAC `mp4a.40.*` whose `description` is the
    /// AudioSpecificConfig. Fails with `InvalidMedia` for a video-only source.
    pub fn configure_audio(
        &mut self,
        codec: &str,
        sample_rate: u32,
        channels: u8,
        description: Option<&[u8]>,
    ) -> Result<(), MediaSourceError> {
        ensure_open(self.writer.broadcast())?;
        self.ensure_audio()?;
        let config = match codec {
            "opus" => AudioConfig::Opus {
                sample_rate,
                channels,
            },
            aac if aac.starts_with("mp4a.40.") => {
                let description = description.ok_or_else(|| {
                    MediaSourceError::InvalidMedia(anyhow::anyhow!(
                        "AAC needs its AudioSpecificConfig"
                    ))
                })?;
                AudioConfig::Aac(
                    AudioSpecificConfig::parse(description)
                        .map_err(MediaSourceError::InvalidMedia)?,
                )
            }
            other => {
                return Err(MediaSourceError::InvalidMedia(anyhow::anyhow!(
                    "unsupported audio codec: {other}"
                )));
            }
        };
        self.push(MediaEvent::AudioConfig(config)).map(drop)
    }

    /// One encoded audio frame, after `configure_audio`. `level` is its
    /// LOC Audio Level property.
    pub fn push_audio(
        &mut self,
        data: Bytes,
        timestamp_micros: u64,
        level: Option<AudioLevel>,
    ) -> Result<PushOutcome, MediaSourceError> {
        self.ensure_audio()?;
        self.push(MediaEvent::Audio(AudioSample {
            data,
            pts: Timestamp::from_micros(timestamp_micros),
            audio_level: level,
        }))
    }

    /// Ends the open audio-only group with an End of Group status object
    /// after the audio pushed before it; the next audio sample opens a new
    /// group. Does nothing while the source follows video groups, has no
    /// audio track, or has no open audio group. Returns whether the end was
    /// queued. Fails after the broadcast was closed and once publishing
    /// stopped.
    pub fn end_audio_group(&mut self) -> Result<bool, MediaSourceError> {
        ensure_open(self.writer.broadcast())?;
        if self.writer.source_tracks().audio.is_none() {
            return Ok(false);
        }
        self.writer
            .end_audio_group()
            .map_err(MediaSourceError::Stopped)
    }

    /// Add a video rendition `<video>_<name>` in the video's switching set (`draft-ietf-moq-cmsf-01` §3.2).
    /// Feed the same pictures and keyframe positions as the primary video (`bitrate` in bits/s).
    pub fn add_rendition(
        &mut self,
        name: &str,
        label: String,
        bitrate: Option<u64>,
        framerate: Option<u32>,
    ) -> MediaRendition {
        let track_name = format!("{}_{name}", self.writer.source_tracks().video);
        let config = RenditionConfig {
            track: track_name.clone(),
            label,
            bitrate,
            framerate,
            cmaf: self.writer.source_tracks().cmaf,
            keyframes: RenditionKeyframes::SameFrames,
        };
        let track = RenditionTrack::new(&self.writer, config);
        let task = RenditionTask::run(track, self.keyframe_requests.clone());
        self.ending
            .renditions
            .lock()
            .unwrap()
            .push(RenditionCommands {
                track_name,
                command_sender: task.command_sender(),
            });
        MediaRendition {
            task,
            video: None,
            broadcast: self.writer.broadcast().clone(),
        }
    }

    /// End video (plus renditions) or audio with `PUBLISH_DONE` and update the catalog.
    /// Stop pushing first; re-configure and push to resume. Removing the
    /// audio of a video-only source does nothing.
    pub fn remove_track(
        &self,
        kind: TrackKind,
    ) -> impl Future<Output = anyhow::Result<()>> + use<> {
        let removal = kind
            .track_name(self.writer.source_tracks())
            .map(|track_name| self.writer.remove_track(track_name));
        let renditions: Vec<_> = match kind {
            TrackKind::Video => self
                .ending
                .renditions
                .lock()
                .unwrap()
                .iter()
                .map(|rendition| remove_rendition(&rendition.command_sender))
                .collect(),
            TrackKind::Audio => Vec::new(),
        };
        async move {
            let mut result = match removal {
                Some(removal) => removal.await,
                None => Ok(()),
            };
            for removed in renditions {
                result = result.and(removed.await);
            }
            result
        }
    }

    /// Notified when a subscriber asks for a new group (NEW_GROUP_REQUEST),
    /// when one starts taking a video track of a source on demand, and when
    /// the broadcast needs a new group: encode the next frame of the video
    /// and of every rendition as a keyframe then.
    pub fn keyframe_requests(&self) -> Arc<Notify> {
        self.keyframe_requests.clone()
    }

    /// Follows whether the relay takes the video (not its renditions) or the
    /// audio, in either Forward State: unlike `demand_changes`, a track the
    /// relay takes without wanting its objects counts, and one it dropped
    /// does not.
    pub fn subscribed(
        &self,
        kind: TrackKind,
    ) -> impl Future<Output = anyhow::Result<watch::Receiver<bool>>> + use<> {
        let broadcast = self.writer.broadcast().clone();
        let track_name = kind
            .track_name(self.writer.source_tracks())
            .map(str::to_string);
        async move {
            let track_name =
                track_name.ok_or_else(|| anyhow::anyhow!("the source has no audio track"))?;
            Ok(broadcast.subscribed(&track_name).await)
        }
    }

    /// The changes of whether a subscriber takes one of the source's tracks,
    /// CMAF siblings included; `None` without `on_demand`.
    pub fn demand_changes(&self) -> Option<DemandChanges> {
        self.demand_changes.clone()
    }

    fn push(&mut self, event: MediaEvent) -> Result<PushOutcome, MediaSourceError> {
        ensure_open(self.writer.broadcast())?;
        self.writer.push(event).map_err(MediaSourceError::Stopped)
    }

    fn ensure_audio(&self) -> Result<(), MediaSourceError> {
        if self.writer.source_tracks().audio.is_none() {
            return Err(MediaSourceError::InvalidMedia(anyhow::anyhow!(
                "the source has no audio track"
            )));
        }
        Ok(())
    }
}

impl SourceEnding {
    pub(crate) fn end(
        &self,
        broadcast: &Broadcast,
    ) -> impl Future<Output = anyhow::Result<()>> + use<> {
        let renditions = self.renditions.lock().unwrap();
        let mut withdrawn = vec![self.video.clone(), timeline_track_name(&self.video)];
        withdrawn.extend(self.audio.clone());
        withdrawn.extend(
            renditions
                .iter()
                .map(|rendition| rendition.track_name.clone()),
        );
        let video = self.end_track(broadcast, &self.video);
        let ended_renditions: Vec<_> = renditions
            .iter()
            .map(|rendition| end_rendition(rendition, broadcast.clone()))
            .collect();
        let audio = self
            .audio
            .as_deref()
            .map(|audio| self.end_track(broadcast, audio));
        let broadcast = broadcast.clone();
        async move {
            broadcast.withdraw_publishes(&withdrawn).await;
            let mut result = video.await;
            for ended in ended_renditions {
                result = result.and(ended.await);
            }
            match audio {
                Some(audio) => result.and(audio.await),
                None => result,
            }
        }
    }

    fn end_track(
        &self,
        broadcast: &Broadcast,
        track_name: &str,
    ) -> impl Future<Output = anyhow::Result<()>> + use<> {
        remove_track_after(
            queue_removal(self.removals.upgrade(), track_name.to_string()),
            broadcast.clone(),
            track_name.to_string(),
        )
    }
}

/// One rendition of a `MediaSource`'s video, fed with frames of the same
/// pictures as the video. Dropping it stops its task.
pub struct MediaRendition {
    task: RenditionTask,
    video: Option<LocDemuxer>,
    broadcast: Broadcast,
}

impl MediaRendition {
    /// As `MediaSource::configure_video`.
    pub fn configure_video(&mut self, codec: &str) -> Result<(), MediaSourceError> {
        ensure_open(&self.broadcast)?;
        self.video = Some(video_demuxer(codec)?);
        Ok(())
    }

    /// The encoded frame of the same picture as a video frame, at that
    /// frame's timestamp. While the relay does not keep up, up to 296 frames
    /// wait in the queue; later frames are dropped up to the next keyframe
    /// that fits (`PushOutcome::Dropped`). Fails once an earlier frame
    /// stopped the rendition.
    pub fn push_video(
        &mut self,
        data: Bytes,
        timestamp_micros: u64,
    ) -> Result<PushOutcome, MediaSourceError> {
        ensure_open(&self.broadcast)?;
        let events = demux(self.video.as_mut(), data, timestamp_micros)?;
        push_frame(events, |event| {
            self.task.push(event).map_err(MediaSourceError::Stopped)
        })
    }
}

/// A track published on demand sends nothing in Forward State 0, so a
/// subscriber that starts taking a video track joins its open group past
/// the keyframe that began it. Every on-demand track of a source other than
/// the audio and its CMAF sibling is a video track.
fn keyframe_on_video_demand(
    audio: Option<&str>,
    keyframe_requests: Arc<Notify>,
) -> impl Fn(&TrackDemand) + Send + 'static {
    let audio_tracks: Vec<TrackName> = audio
        .into_iter()
        .flat_map(|audio| {
            [
                TrackName::from(audio),
                TrackName::from(cmaf_track_name(audio)),
            ]
        })
        .collect();
    move |demand| {
        if demand.wanted && !audio_tracks.contains(&demand.track_name) {
            keyframe_requests.notify_one();
        }
    }
}

fn ensure_open(broadcast: &Broadcast) -> Result<(), MediaSourceError> {
    if broadcast.is_closed() {
        return Err(MediaSourceError::Stopped(anyhow::anyhow!(
            "the broadcast was closed"
        )));
    }
    Ok(())
}

fn push_frame(
    events: Vec<MediaEvent>,
    mut push: impl FnMut(MediaEvent) -> Result<PushOutcome, MediaSourceError>,
) -> Result<PushOutcome, MediaSourceError> {
    let mut outcome = PushOutcome::NoPicture;
    for event in events {
        let is_frame = matches!(event, MediaEvent::Video(_));
        let pushed = push(event)?;
        if is_frame {
            outcome = pushed;
        }
    }
    Ok(outcome)
}

fn remove_rendition(
    command_sender: &mpsc::Sender<RenditionCommand>,
) -> impl Future<Output = anyhow::Result<()>> + use<> {
    let removal = send_rendition_command(command_sender, RenditionCommand::Remove);
    async move {
        removal
            .await
            .ok_or_else(|| anyhow::anyhow!("rendition task ended"))?
    }
}

fn end_rendition(
    rendition: &RenditionCommands,
    broadcast: Broadcast,
) -> impl Future<Output = anyhow::Result<()>> + use<> {
    remove_track_after(
        send_rendition_command(&rendition.command_sender, RenditionCommand::End),
        broadcast,
        rendition.track_name.clone(),
    )
}

fn send_rendition_command(
    command_sender: &mpsc::Sender<RenditionCommand>,
    command: fn(oneshot::Sender<anyhow::Result<()>>) -> RenditionCommand,
) -> impl Future<Output = Option<anyhow::Result<()>>> + use<> {
    let command_sender = command_sender.clone();
    async move {
        let (done_sender, done_receiver) = oneshot::channel();
        command_sender.send(command(done_sender)).await.ok()?;
        done_receiver.await.ok()
    }
}

fn video_demuxer(codec: &str) -> Result<LocDemuxer, MediaSourceError> {
    let video_codec = VideoCodec::from_codec_string(codec).ok_or_else(|| {
        MediaSourceError::InvalidMedia(anyhow::anyhow!("unsupported video codec: {codec}"))
    })?;
    Ok(LocDemuxer::video(video_codec).with_capture_origin(Timestamp::ZERO))
}

fn demux(
    video: Option<&mut LocDemuxer>,
    data: Bytes,
    timestamp_micros: u64,
) -> Result<Vec<MediaEvent>, MediaSourceError> {
    let video = video.ok_or(MediaSourceError::VideoNotConfigured)?;
    video
        .push(&LocObject {
            extensions: vec![LocExtension::varint(TIMESTAMP_ID, timestamp_micros)],
            payload: data,
        })
        .map_err(MediaSourceError::InvalidMedia)
}

#[cfg(test)]
mod tests {
    use std::{
        hint,
        time::{Duration, Instant},
    };

    use mediapack::loc::AUDIO_LEVEL_ID;
    use moqt::{
        Subscription, TrackEvent, Version, client::PublishTrackOptions,
        object::ForwardingPreference,
    };
    use msf::KnownTrackRole;

    use super::*;
    use crate::{
        broadcast::VIDEO_TRACK_NAME,
        test_support::{FakeRelay, TEST_TIMEOUT, unwatched_broadcast},
    };

    fn config(on_demand: bool) -> MediaSourceConfig {
        MediaSourceConfig {
            video: "video".to_string(),
            audio: Some("audio".to_string()),
            label: "camera".to_string(),
            video_bitrate: None,
            video_framerate: None,
            video_still_frame_repeat: None,
            cmaf: false,
            on_demand,
            audio_delivery: AudioDelivery::Subgroup,
            audio_dred: false,
        }
    }

    fn source_on(broadcast: Broadcast, on_demand: bool) -> MediaSource {
        MediaSource::new(broadcast, config(on_demand))
    }

    async fn source(name: &str) -> MediaSource {
        source_on(unwatched_broadcast(name, &["live"]).await, true)
    }

    fn vp8_keyframe() -> Bytes {
        Bytes::from_static(&[0x00, 0x00, 0x00, 0x9d, 0x01, 0x2a, 64, 0, 48, 0])
    }

    fn video_only(broadcast: Broadcast) -> MediaSource {
        MediaSource::new(
            broadcast,
            MediaSourceConfig {
                audio: None,
                ..config(false)
            },
        )
    }

    #[tokio::test]
    async fn the_video_of_a_video_only_source_lists_no_audio_in_the_catalog() {
        // Arrange
        let mut relay = FakeRelay::spawn("media-source-video-only-catalog");
        let mut source = video_only(relay.broadcast(&["live"]).await);
        source.configure_video("vp8").unwrap();

        // Act
        source.push_video(vp8_keyframe(), 0).unwrap();
        let catalog = relay.newest_catalog().await;

        // Assert
        let names: Vec<&str> = catalog
            .tracks
            .iter()
            .map(|track| track.name.as_str())
            .collect();
        assert!(names.contains(&VIDEO_TRACK_NAME), "{names:?}");
        assert!(!names.contains(&"audio"), "{names:?}");
    }

    #[tokio::test]
    async fn a_video_only_source_refuses_audio_and_has_none_to_remove() {
        // Arrange
        let mut source =
            video_only(unwatched_broadcast("a-video-only-source-refuses-audio", &["live"]).await);

        // Act
        let configured = source.configure_audio("opus", 48_000, 1, None);
        let pushed = source.push_audio(Bytes::from_static(b"opus"), 0, None);
        let removed = source.remove_track(TrackKind::Audio).await;

        // Assert
        assert!(matches!(configured, Err(MediaSourceError::InvalidMedia(_))));
        assert!(matches!(pushed, Err(MediaSourceError::InvalidMedia(_))));
        assert!(removed.is_ok(), "{removed:?}");
    }

    #[tokio::test]
    async fn a_frame_before_the_video_configuration_is_refused() {
        // Arrange
        let mut source = source("a-frame-before-the-video-configuration-i").await;

        // Act
        let result = source.push_video(Bytes::from_static(b"frame"), 0);

        // Assert
        assert!(matches!(result, Err(MediaSourceError::VideoNotConfigured)));
    }

    #[tokio::test]
    async fn a_codec_the_broadcast_does_not_publish_is_invalid_media() {
        // Arrange
        let mut source = source("a-codec-the-broadcast-does-not-publish-i").await;

        // Act
        let video = source.configure_video("h264");
        let audio = source.configure_audio("aac", 48_000, 1, None);

        // Assert
        assert!(matches!(video, Err(MediaSourceError::InvalidMedia(_))));
        assert!(matches!(audio, Err(MediaSourceError::InvalidMedia(_))));
    }

    #[tokio::test]
    async fn aac_needs_an_audio_specific_config_that_parses() {
        // Arrange
        let mut source = source("aac-needs-an-audio-specific-config-that-").await;

        // Act
        let missing = source.configure_audio("mp4a.40.2", 48_000, 1, None);
        let invalid = source.configure_audio("mp4a.40.2", 48_000, 1, Some(&[0xff]));

        // Assert
        assert!(matches!(missing, Err(MediaSourceError::InvalidMedia(_))));
        assert!(matches!(invalid, Err(MediaSourceError::InvalidMedia(_))));
    }

    #[tokio::test]
    async fn only_a_source_on_demand_has_demand_changes() {
        // Arrange
        let on_demand = source("on-demand-changes").await;
        let always_sent = source_on(unwatched_broadcast("always-sent", &["live"]).await, false);

        // Act
        let on_demand_changes = on_demand.demand_changes();
        let always_sent_changes = always_sent.demand_changes();

        // Assert
        assert!(on_demand_changes.is_some());
        assert!(always_sent_changes.is_none());
    }

    #[tokio::test]
    async fn a_rendition_frame_before_its_configuration_is_refused() {
        // Arrange
        let mut source = source("a-rendition-frame-before-its-configurati").await;
        let mut rendition = source.add_rendition("low", "low".to_string(), None, None);

        // Act
        let result = rendition.push_video(Bytes::from_static(b"frame"), 0);

        // Assert
        assert!(matches!(result, Err(MediaSourceError::VideoNotConfigured)));
    }

    #[tokio::test]
    async fn a_removal_outlives_the_borrow_of_its_source() {
        // Arrange
        let source =
            std::sync::Mutex::new(source("a-removal-outlives-the-borrow-of-its-sou").await);

        // Act: the future leaves the lock, as an SDK holding the source behind one awaits it
        let removal = source.lock().unwrap().remove_track(TrackKind::Audio);
        let removed = removal.await;

        // Assert: no catalog listed the audio, so nothing is sent
        assert!(removed.is_ok(), "{removed:?}");
    }

    #[tokio::test]
    async fn removing_the_video_ends_the_source_s_video_track() {
        // Arrange
        let mut relay = FakeRelay::spawn("media-source-remove-video");
        let mut source = source_on(relay.broadcast(&["live"]).await, false);
        source.configure_video("vp8").unwrap();
        source.push_video(vp8_keyframe(), 0).unwrap();

        // Act
        let removed = source.remove_track(TrackKind::Video).await;

        // Assert
        assert!(removed.is_ok(), "{removed:?}");
        relay.wait_for_publish_done("live", &["video"]).await;
    }

    #[tokio::test]
    async fn aac_accepts_mp4a_40_with_a_valid_audio_specific_config() {
        // Arrange
        let mut source = source("aac-accepts-mp4a-40-with-a-valid-audio-s").await;
        let description = AudioSpecificConfig::new(2, 48_000, 1).to_bytes();

        // Act
        let result = source.configure_audio("mp4a.40.2", 48_000, 1, Some(&description));

        // Assert
        assert!(result.is_ok(), "{result:?}");
    }

    #[tokio::test]
    async fn an_unsupported_audio_codec_with_an_audio_specific_config_is_invalid_media() {
        // Arrange
        let mut source = source("an-unsupported-audio-codec-with-an-audio").await;
        let description = AudioSpecificConfig::new(2, 48_000, 1).to_bytes();

        // Act
        let result = source.configure_audio("aac", 48_000, 1, Some(&description));

        // Assert
        assert!(matches!(result, Err(MediaSourceError::InvalidMedia(_))));
    }

    #[tokio::test]
    async fn push_audio_sends_the_audio_object_to_the_relay() {
        // Arrange
        let mut relay = FakeRelay::spawn("media-source-audio");
        let mut source = source_on(relay.broadcast(&["live"]).await, false);
        source.configure_audio("opus", 48_000, 1, None).unwrap();

        // Act
        let outcome = source
            .push_audio(Bytes::from_static(b"opus"), 0, None)
            .unwrap();
        let object = relay.first_track_object("audio").await;

        // Assert
        assert_eq!(outcome, PushOutcome::Queued);
        assert_eq!(object.payload.as_ref(), b"opus");
    }

    async fn published_audio(
        relay: &mut FakeRelay,
        config: MediaSourceConfig,
    ) -> (Vec<moqt::TrackObject>, msf::Track) {
        let mut source = MediaSource::new(relay.broadcast(&["live"]).await, config);
        source.configure_audio("opus", 48_000, 1, None).unwrap();
        let level = AudioLevel {
            level: 30,
            voice_activity: true,
        };
        for index in 0..3u8 {
            source
                .push_audio(
                    Bytes::from(vec![index]),
                    u64::from(index) * 20_000,
                    Some(level),
                )
                .unwrap();
        }
        let objects = relay.track_objects("audio", 3).await;
        let catalog = relay.newest_catalog().await;
        let audio = catalog
            .tracks
            .into_iter()
            .find(|track| track.has_role(KnownTrackRole::Audio))
            .expect("the catalog must list the audio");
        (objects, audio)
    }

    #[tokio::test]
    async fn a_datagram_source_sends_its_audio_in_datagrams_with_the_loc_properties() {
        // Arrange
        let mut relay = FakeRelay::spawn("datagram-audio");

        // Act
        let (objects, catalog_audio) = published_audio(
            &mut relay,
            MediaSourceConfig {
                audio_delivery: AudioDelivery::Datagram,
                ..config(false)
            },
        )
        .await;

        // Assert
        let payloads: Vec<&[u8]> = objects
            .iter()
            .map(|object| object.payload.as_ref())
            .collect();
        assert_eq!(payloads, [[0], [1], [2]]);
        for object in &objects {
            assert_eq!(object.forwarding, ForwardingPreference::Datagram);
            let properties: Vec<u64> = object
                .extension_headers
                .key_value_pairs
                .iter()
                .map(|pair| pair.key)
                .collect();
            assert!(properties.contains(&TIMESTAMP_ID), "{properties:?}");
            assert!(properties.contains(&AUDIO_LEVEL_ID), "{properties:?}");
        }
        assert!(catalog_audio.datagram);
    }

    #[tokio::test]
    async fn a_source_sends_its_audio_on_subgroups_by_default() {
        // Arrange
        let mut relay = FakeRelay::spawn("subgroup-audio");

        // Act
        let (objects, catalog_audio) = published_audio(&mut relay, config(false)).await;

        // Assert
        assert!(
            objects
                .iter()
                .all(|object| matches!(object.forwarding, ForwardingPreference::Subgroup { .. }))
        );
        assert!(!catalog_audio.datagram);
        assert!(!catalog_audio.dred);
    }

    #[tokio::test]
    async fn a_dred_source_lists_its_audio_as_dred() {
        // Arrange
        let mut relay = FakeRelay::spawn("dred-audio");

        // Act
        let (_, catalog_audio) = published_audio(
            &mut relay,
            MediaSourceConfig {
                audio_delivery: AudioDelivery::Datagram,
                audio_dred: true,
                ..config(false)
            },
        )
        .await;

        // Assert
        assert!(catalog_audio.datagram);
        assert!(catalog_audio.dred);
        assert_eq!(catalog_audio.bitrate, Some(64_000));
    }

    #[tokio::test]
    async fn end_audio_group_finishes_the_open_group_and_the_next_audio_starts_a_new_one() {
        // Arrange
        let mut relay = FakeRelay::spawn("media-source-end-audio-group");
        let mut source = source_on(relay.broadcast(&["live"]).await, false);
        source.configure_audio("opus", 48_000, 1, None).unwrap();
        relay.newest_catalog().await;

        // Act: two audio frames, the end of their group, then another utterance
        source
            .push_audio(Bytes::from_static(b"o0"), 0, None)
            .unwrap();
        source
            .push_audio(Bytes::from_static(b"o1"), 20_000, None)
            .unwrap();
        assert!(source.end_audio_group().unwrap());
        source
            .push_audio(Bytes::from_static(b"o2"), 40_000, None)
            .unwrap();

        // Assert: the first group ends with End of Group, and the next frame opens a new group
        let events = relay.track_events("audio", 4).await;
        let [
            TrackEvent::Object(first),
            TrackEvent::Object(second),
            TrackEvent::EndOfGroup { location, .. },
            TrackEvent::Object(next),
        ] = events.as_slice()
        else {
            panic!("expected two objects, an End of Group, and the next group's object");
        };
        assert_eq!((first.group_id, first.object_id), (second.group_id, 0));
        assert_eq!(second.object_id, 1);
        assert_eq!((location.group_id, location.object_id), (first.group_id, 2));
        assert!(next.group_id > first.group_id);
        assert_eq!(next.object_id, 0);
        assert_eq!(next.payload.as_ref(), b"o2");
    }

    #[tokio::test]
    async fn end_audio_group_ends_the_group_without_waiting_for_the_next_audio() {
        // Arrange
        let mut relay = FakeRelay::spawn("media-source-end-audio-group-at-once");
        let mut source = source_on(relay.broadcast(&["live"]).await, false);
        source.configure_audio("opus", 48_000, 1, None).unwrap();
        relay.newest_catalog().await;
        source
            .push_audio(Bytes::from_static(b"o0"), 0, None)
            .unwrap();

        // Act
        assert!(source.end_audio_group().unwrap());
        let events = relay.track_events("audio", 2).await;

        // Assert
        let [
            TrackEvent::Object(object),
            TrackEvent::EndOfGroup { location, .. },
        ] = events.as_slice()
        else {
            panic!("expected the audio object and the End of Group: {events:?}");
        };
        assert_eq!(
            (location.group_id, location.object_id),
            (object.group_id, 1)
        );
    }

    #[tokio::test]
    async fn end_audio_group_does_nothing_once_video_starts_during_an_audio_only_group() {
        // Arrange: audio opens an audio-only group, then a keyframe at the same time starts video
        let mut relay = FakeRelay::spawn("media-source-end-audio-group-video-starts");
        let mut source = source_on(relay.broadcast(&["live"]).await, false);
        source.configure_audio("opus", 48_000, 1, None).unwrap();
        relay.newest_catalog().await;
        source
            .push_audio(Bytes::from_static(b"o0"), 0, None)
            .unwrap();
        let mut audio = relay.track_reader("audio").await;
        let first = tokio::time::timeout(TEST_TIMEOUT, audio.next_event()).await;
        source.configure_video("vp8").unwrap();
        source.push_video(vp8_keyframe(), 0).unwrap();

        // Act: the next audio follows the keyframe's group
        source.end_audio_group().unwrap();
        source
            .push_audio(Bytes::from_static(b"o1"), 20_000, None)
            .unwrap();
        let second = tokio::time::timeout(TEST_TIMEOUT, audio.next_event()).await;

        // Assert: the audio stays in the same open group with no End of Group between
        let (Ok(Ok(Some(TrackEvent::Object(first)))), Ok(Ok(Some(TrackEvent::Object(second))))) =
            (&first, &second)
        else {
            panic!("expected the audio objects without an End of Group: {first:?} {second:?}");
        };
        assert_eq!((first.group_id, first.object_id), (second.group_id, 0));
        assert_eq!(second.payload.as_ref(), b"o1");
    }

    #[tokio::test]
    async fn the_video_of_a_datagram_source_lists_its_audio_placeholder_as_datagrams() {
        // Arrange
        let mut relay = FakeRelay::spawn("datagram-audio-placeholder");
        let mut source = MediaSource::new(
            relay.broadcast(&["live"]).await,
            MediaSourceConfig {
                audio_delivery: AudioDelivery::Datagram,
                ..config(false)
            },
        );

        // Act
        source.configure_video("vp8").unwrap();
        source.push_video(vp8_keyframe(), 0).unwrap();
        let catalog = relay.newest_catalog().await;

        // Assert
        let placeholder = catalog
            .tracks
            .iter()
            .find(|track| track.name == "audio")
            .expect("the catalog must list the audio placeholder");
        assert!(placeholder.datagram);
    }

    #[tokio::test]
    async fn end_audio_group_does_nothing_for_a_video_only_source() {
        // Arrange: a video-only source publishes its video
        let mut relay = FakeRelay::spawn("media-source-end-audio-group-video-only");
        let mut source = video_only(relay.broadcast(&["live"]).await);
        source.configure_video("vp8").unwrap();
        source.push_video(vp8_keyframe(), 0).unwrap();

        // Act
        let queued = source.end_audio_group();
        let catalog = relay.newest_catalog().await;

        // Assert: there is no audio track to end, and no audio track is listed
        assert!(!queued.unwrap());
        assert!(!catalog.tracks.iter().any(|track| track.name == "audio"));
    }

    #[tokio::test]
    async fn end_audio_group_does_nothing_while_audio_follows_video_groups() {
        // Arrange: the source publishes video and the audio enters the video group
        let mut relay = FakeRelay::spawn("media-source-end-audio-group-follows-video");
        let mut source = source_on(relay.broadcast(&["live"]).await, false);
        source.configure_video("vp8").unwrap();
        source.configure_audio("opus", 48_000, 1, None).unwrap();
        relay.newest_catalog().await;
        source.push_video(vp8_keyframe(), 0).unwrap();
        source
            .push_audio(Bytes::from_static(b"o0"), 20_000, None)
            .unwrap();

        // Act: ending the audio group is a no-op, and the next audio continues the group
        source.end_audio_group().unwrap();
        source
            .push_audio(Bytes::from_static(b"o1"), 40_000, None)
            .unwrap();
        let events = relay.track_events("audio", 2).await;

        // Assert: the audio stays in the same open group with no End of Group between
        let [TrackEvent::Object(first), TrackEvent::Object(second)] = events.as_slice() else {
            panic!("expected the audio objects without an End of Group: {events:?}");
        };
        assert_eq!((first.group_id, first.object_id), (second.group_id, 0));
        assert_eq!(second.object_id, 1);
        assert_eq!(second.payload.as_ref(), b"o1");
    }

    #[tokio::test]
    async fn end_audio_group_before_any_audio_does_nothing() {
        // Arrange: audio is configured but no audio group is open
        let mut relay = FakeRelay::spawn("media-source-end-audio-group-before-audio");
        let mut source = source_on(relay.broadcast(&["live"]).await, false);
        source.configure_audio("opus", 48_000, 1, None).unwrap();
        relay.newest_catalog().await;

        // Act
        source.end_audio_group().unwrap();
        source
            .push_audio(Bytes::from_static(b"o0"), 40_000, None)
            .unwrap();

        // Assert: the first audio starts its group with no preceding End of Group
        let events = relay.track_events("audio", 1).await;
        assert!(
            matches!(&events[0], TrackEvent::Object(object) if object.object_id == 0),
            "{events:?}"
        );
    }

    #[tokio::test]
    async fn a_closed_broadcast_stops_end_audio_group() {
        // Arrange
        let broadcast = unwatched_broadcast("end-audio-group-closed", &["live"]).await;
        let mut source = source_on(broadcast.clone(), false);
        source.configure_audio("opus", 48_000, 1, None).unwrap();
        broadcast.close().await.unwrap();

        // Act
        let result = source.end_audio_group();

        // Assert
        assert!(matches!(result, Err(MediaSourceError::Stopped(_))));
    }

    #[tokio::test]
    async fn push_video_reports_the_frames_the_full_publish_queue_drops() {
        // Arrange: without an await the publish task never takes a frame, as while the relay stalls
        let mut source = source("push-video-reports-the-frames-the-full-p").await;
        source.configure_video("vp8").unwrap();

        // Act
        let outcomes: Vec<_> = (0..3_000)
            .map(|frame| source.push_video(vp8_keyframe(), frame * 33_333).unwrap())
            .collect();

        // Assert
        let queued = outcomes
            .iter()
            .take_while(|outcome| **outcome == PushOutcome::Queued)
            .count();
        assert!(queued > 0 && queued < outcomes.len(), "{queued}");
        assert!(
            outcomes[queued..]
                .iter()
                .all(|outcome| *outcome == PushOutcome::Dropped)
        );
    }

    #[tokio::test]
    async fn a_frame_without_a_slice_has_no_picture() {
        // Arrange
        let mut source = source("a-frame-without-a-slice-has-no-picture").await;
        source.configure_video("avc1.42001f").unwrap();
        let access_unit_delimiter = Bytes::from_static(&[0, 0, 0, 1, 0x09, 0xf0]);

        // Act
        let outcome = source.push_video(access_unit_delimiter, 0);

        // Assert
        assert_eq!(outcome.unwrap(), PushOutcome::NoPicture);
    }

    async fn published(relay: &mut FakeRelay, track_name: &str) -> Subscription {
        tokio::time::timeout(TEST_TIMEOUT, async {
            loop {
                let published = relay.published.recv().await.unwrap();
                if matches!(&published, Subscription::PublisherInitiated(published) if published.track_name == track_name)
                {
                    return published;
                }
            }
        })
        .await
        .expect("the track must be published")
    }

    async fn wanted(changes: &DemandChanges, track_name: &str) {
        let expected = TrackDemand {
            track_name: TrackName::from(track_name),
            wanted: true,
        };
        tokio::time::timeout(TEST_TIMEOUT, async {
            while changes.next().await.expect("the source's tracks must stay") != expected {}
        })
        .await
        .expect("the track must be wanted");
    }

    #[tokio::test]
    async fn a_new_group_request_notifies_the_source_s_keyframe_requests() {
        // Arrange
        let mut relay = FakeRelay::spawn_draft18("media-source-new-group-request");
        let mut source = source_on(relay.broadcast(&["live"]).await, false);
        let keyframe_requests = source.keyframe_requests();
        source.configure_video("vp8").unwrap();
        source.push_video(vp8_keyframe(), 0).unwrap();
        let video = published(&mut relay, VIDEO_TRACK_NAME).await;
        let relay_session = relay.session().await;

        // Act
        let sent = relay_session
            .subscriber()
            .request_new_group(&video, None)
            .await
            .unwrap();

        // Assert
        assert!(sent, "the video must be published with dynamic groups");
        assert!(
            tokio::time::timeout(TEST_TIMEOUT, keyframe_requests.notified())
                .await
                .is_ok()
        );
    }

    #[tokio::test]
    async fn only_a_subscriber_starting_to_take_an_on_demand_video_asks_for_a_keyframe() {
        // Arrange: the relay takes the audio and the video in Forward State 0; the audio is configured first, since configuring it after the video asks for a keyframe
        let mut relay = FakeRelay::spawn_draft18("media-source-demand-keyframe");
        let mut source = source_on(relay.broadcast(&["live"]).await, true);
        let keyframe_requests = source.keyframe_requests();
        let changes = source.demand_changes().unwrap();
        source.configure_audio("opus", 48_000, 1, None).unwrap();
        source.configure_video("vp8").unwrap();
        source.push_video(vp8_keyframe(), 0).unwrap();
        let audio = published(&mut relay, "audio").await;
        let video = published(&mut relay, VIDEO_TRACK_NAME).await;
        let relay_session = relay.session().await;

        // Act: each change is read after the source has handled it
        relay_session
            .subscriber()
            .update_forward(&audio, true)
            .await
            .unwrap();
        wanted(&changes, "audio").await;
        let on_audio = tokio::time::timeout(Duration::ZERO, keyframe_requests.notified()).await;
        relay_session
            .subscriber()
            .update_forward(&video, true)
            .await
            .unwrap();
        wanted(&changes, VIDEO_TRACK_NAME).await;
        let on_video = tokio::time::timeout(Duration::ZERO, keyframe_requests.notified()).await;

        // Assert
        assert!(on_audio.is_err());
        assert!(on_video.is_ok());
    }

    #[tokio::test]
    async fn closing_ends_a_source_s_tracks_after_the_media_queued_before() {
        // Arrange: nothing is sent before the close, since the publish task is still connecting
        let mut relay = FakeRelay::spawn("media-source-end");
        let mut source = source_on(relay.broadcast(&["live"]).await, false);
        let mut rendition = source.add_rendition("low", "low".to_string(), None, None);
        source.configure_video("vp8").unwrap();
        source.push_video(vp8_keyframe(), 0).unwrap();
        rendition.configure_video("vp8").unwrap();
        rendition.push_video(vp8_keyframe(), 0).unwrap();
        source.configure_audio("opus", 48_000, 1, None).unwrap();
        for index in 0..3u8 {
            source
                .push_audio(Bytes::from(vec![index]), u64::from(index) * 20_000, None)
                .unwrap();
        }

        // Act
        let ended = source.writer.broadcast().close().await;
        let before_done = relay
            .wait_for_publish_done("live", &["video", "video_low", "audio"])
            .await;
        let audio = relay.track_objects("audio", 3).await;
        let after_done = relay.received_requests();

        // Assert: the queued media was published before the close, and nothing publishes it again
        assert!(ended.is_ok(), "{ended:?}");
        for track in ["video", "video_low", "audio"] {
            assert!(
                before_done.contains(&format!("PUBLISH live/{track}")),
                "{before_done:?}"
            );
        }
        let payloads: Vec<&[u8]> = audio.iter().map(|object| object.payload.as_ref()).collect();
        assert_eq!(payloads, [[0], [1], [2]]);
        assert!(
            !after_done
                .iter()
                .any(|request| request.starts_with("PUBLISH ")),
            "{after_done:?}"
        );
    }

    #[tokio::test]
    async fn closing_withdraws_a_publish_the_relay_has_not_answered() {
        for version in [Version::Draft14, Version::Draft18, Version::Draft23] {
            // Arrange: the relay holds the audio PUBLISH unanswered
            let (answer_publish, publish_gate) = oneshot::channel();
            let mut relay = FakeRelay::spawn_holding_publish(
                "media-source-end-unanswered",
                version,
                "audio",
                publish_gate,
            );
            let session = relay.connect().await;
            let mut source = source_on(Broadcast::new(&session, vec!["live".to_string()]), false);
            source.configure_audio("opus", 48_000, 1, None).unwrap();
            source
                .push_audio(Bytes::from_static(b"a"), 0, None)
                .unwrap();
            relay.wait_for_request("PUBLISH live/audio").await;

            // Act
            let ended = tokio::time::timeout(TEST_TIMEOUT, source.writer.broadcast().close()).await;
            let _ = answer_publish.send(());

            // Assert: the PUBLISH answered late is ended
            assert!(matches!(ended, Ok(Ok(()))), "{version:?}: {ended:?}");
            relay.wait_for_publish_done("live", &["audio"]).await;
        }
    }

    #[tokio::test]
    async fn closing_a_broadcast_has_one_deadline_however_many_publishes_go_unanswered() {
        for version in [Version::Draft14, Version::Draft18, Version::Draft23] {
            // Arrange: three sources with two renditions each, against a relay answering no PUBLISH
            let (_answer_publish, publish_gate) = oneshot::channel();
            let mut relay = FakeRelay::spawn_holding_publish(
                "media-source-end-silent",
                version,
                "*",
                publish_gate,
            );
            let session = relay.connect().await;
            let broadcast = Broadcast::new(&session, vec!["live".to_string()]);
            broadcast.announce().await.unwrap();
            let mut sources = Vec::new();
            for index in 0..3 {
                let mut source = MediaSource::new(
                    broadcast.clone(),
                    MediaSourceConfig {
                        video: format!("video{index}"),
                        audio: Some(format!("audio{index}")),
                        ..config(false)
                    },
                );
                source.configure_video("vp8").unwrap();
                source.push_video(vp8_keyframe(), 0).unwrap();
                source.configure_audio("opus", 48_000, 1, None).unwrap();
                source
                    .push_audio(Bytes::from_static(b"a"), 0, None)
                    .unwrap();
                let renditions = ["low", "mid"].map(|name| {
                    let mut rendition = source.add_rendition(name, name.to_string(), None, None);
                    rendition.configure_video("vp8").unwrap();
                    rendition.push_video(vp8_keyframe(), 0).unwrap();
                    rendition
                });
                sources.push((source, renditions));
            }

            // Act
            tokio::time::pause();
            let started = tokio::time::Instant::now();
            let ended = broadcast.close().await;
            let waited = started.elapsed();
            tokio::time::resume();

            // Assert: the namespace is withdrawn although the tracks are not all ended
            assert!(ended.is_err(), "{version:?}: {ended:?}");
            assert!(
                (Duration::from_secs(9)..Duration::from_millis(10_100)).contains(&waited),
                "{version:?}: {waited:?}"
            );
            relay.wait_for_request("PUBLISH_NAMESPACE_DONE live").await;
        }
    }

    #[tokio::test]
    async fn a_close_that_gave_up_drops_queued_media_and_leaves_a_newer_broadcast_alone() {
        for version in [Version::Draft14, Version::Draft18, Version::Draft23] {
            // Arrange: a `publish_track` the app stops polling holds the session's publishing lock
            let (_answer_publish, publish_gate) = oneshot::channel();
            let mut relay = FakeRelay::spawn_holding_publish(
                "media-source-end-publishing-lock",
                version,
                "app",
                publish_gate,
            );
            let session = relay.connect().await;
            let broadcast = Broadcast::new(&session, vec!["live".to_string()]);
            broadcast.announce().await.unwrap();
            let mut publishing = Box::pin(broadcast.publish_track(
                "app",
                PublishTrackOptions {
                    publish: true,
                    ..PublishTrackOptions::default()
                },
            ));
            tokio::select! {
                _ = &mut publishing => panic!("the relay holds the PUBLISH"),
                _ = relay.wait_for_request("PUBLISH live/app") => {}
            }
            let mut source = source_on(broadcast.clone(), false);
            source.configure_audio("opus", 48_000, 1, None).unwrap();
            source
                .push_audio(Bytes::from_static(b"old"), 0, None)
                .unwrap();

            // Act: the close gives up, the app starts over, then drops the future holding the lock
            tokio::time::pause();
            let started = tokio::time::Instant::now();
            let ended = tokio::time::timeout(Duration::from_secs(60), broadcast.close()).await;
            let waited = started.elapsed();
            tokio::time::resume();
            let again = broadcast.close().await;
            relay.wait_for_request("PUBLISH_NAMESPACE_DONE live").await;
            let mut next = source_on(Broadcast::new(&session, vec!["live".to_string()]), false);
            next.configure_audio("opus", 48_000, 1, None).unwrap();
            next.push_audio(Bytes::from_static(b"new"), 0, None)
                .unwrap();
            relay.wait_for_request("PUBLISH_NAMESPACE live").await;
            drop(publishing);
            let audio = relay.track_objects("audio", 1).await;

            // Assert: only the newer broadcast's media is sent, and nothing of it is ended
            assert!(matches!(ended, Ok(Err(_))), "{version:?}: {ended:?}");
            assert!(
                waited < Duration::from_millis(10_100),
                "{version:?}: {waited:?}"
            );
            assert!(again.is_err(), "{version:?}: {again:?}");
            assert_eq!(audio[0].payload.as_ref(), b"new", "{version:?}");
            // `live/app` is the request the app itself dropped
            let requests = relay.received_requests();
            assert!(
                !requests
                    .iter()
                    .any(|request| request.contains("_DONE") && request != "PUBLISH_DONE live/app"),
                "{version:?}: {requests:?}"
            );
            assert!(session.announces(&["live"]), "{version:?}");
        }
    }

    #[tokio::test]
    async fn a_removal_running_when_a_close_gives_up_does_not_end_a_newer_broadcast_s_track() {
        for version in [Version::Draft14, Version::Draft18, Version::Draft23] {
            // Arrange: the audio is published, then a `publish_track` the app stops polling
            // holds the session's publishing lock
            let (_answer_publish, publish_gate) = oneshot::channel();
            let mut relay = FakeRelay::spawn_holding_publish(
                "media-source-end-late-removal",
                version,
                "app",
                publish_gate,
            );
            let session = relay.connect().await;
            let broadcast = Broadcast::new(&session, vec!["live".to_string()]);
            let mut source = source_on(broadcast.clone(), false);
            source.configure_audio("opus", 48_000, 1, None).unwrap();
            source
                .push_audio(Bytes::from_static(b"old"), 0, None)
                .unwrap();
            let mut audio = relay.track_reader("audio").await;
            let old = audio.next_object().await.unwrap().unwrap();
            let options = PublishTrackOptions {
                publish: true,
                ..PublishTrackOptions::default()
            };
            let mut publishing = Box::pin(broadcast.publish_track("app", options));
            tokio::select! {
                _ = &mut publishing => panic!("the relay holds the PUBLISH"),
                _ = relay.wait_for_request("PUBLISH live/app") => {}
            }

            // Act: the close gives up while its removal of the audio waits for the lock, the
            // app starts over, then drops the future holding the lock
            tokio::time::pause();
            let ended = broadcast.close().await;
            tokio::time::resume();
            let next_broadcast = Broadcast::new(&session, vec!["live".to_string()]);
            let mut next = source_on(next_broadcast.clone(), false);
            next.configure_audio("opus", 48_000, 1, None).unwrap();
            drop(publishing);
            // Each takes the lock after what already waits for it, more often than a removal does
            for track_name in ["a", "b", "c", "d", "e", "f", "g", "h"] {
                let published = next_broadcast.publish_track(track_name, options);
                tokio::time::timeout(TEST_TIMEOUT, published)
                    .await
                    .unwrap()
                    .unwrap();
            }
            next.push_audio(Bytes::from_static(b"new"), 0, None)
                .unwrap();
            let new = tokio::time::timeout(TEST_TIMEOUT, audio.next_object()).await;

            // Assert: the newer broadcast's audio goes on the publication still open
            assert!(ended.is_err(), "{version:?}: {ended:?}");
            assert_eq!(old.payload.as_ref(), b"old", "{version:?}");
            assert!(
                matches!(&new, Ok(Ok(Some(object))) if object.payload.as_ref() == b"new"),
                "{version:?}: {new:?}"
            );
        }
    }

    #[tokio::test]
    async fn an_announce_in_flight_when_a_close_gives_up_leaves_the_namespace_unannounced() {
        // Arrange: the relay holds every PUBLISH_NAMESPACE_OK, so of the announces of the app
        // and of the source one is sent only once the other timed out
        let (answer_namespace, namespace_gate) = oneshot::channel();
        let mut relay =
            FakeRelay::spawn_gated("media-source-end-late-announce", Some(namespace_gate), None);
        let session = relay.connect().await;
        let broadcast = Broadcast::new(&session, vec!["live".to_string()]);
        let first = tokio::spawn({
            let broadcast = broadcast.clone();
            async move { broadcast.announce().await }
        });
        relay.wait_for_request("PUBLISH_NAMESPACE live").await;
        let second = tokio::spawn({
            let broadcast = broadcast.clone();
            async move { broadcast.announce().await }
        });
        let mut source = source_on(broadcast.clone(), false);
        source.configure_audio("opus", 48_000, 1, None).unwrap();
        source
            .push_audio(Bytes::from_static(b"a"), 0, None)
            .unwrap();

        // Act: the close gives up while the second PUBLISH_NAMESPACE is unanswered, which the
        // relay answers afterwards
        tokio::time::pause();
        tokio::time::advance(Duration::from_secs(5)).await;
        let ended = broadcast.close().await;
        tokio::time::resume();
        let _ = answer_namespace.send(());
        let first = tokio::time::timeout(TEST_TIMEOUT, first).await;
        let second = tokio::time::timeout(TEST_TIMEOUT, second).await;

        // Assert
        assert!(ended.is_err(), "{ended:?}");
        assert!(matches!(first, Ok(Ok(Err(_)))), "{first:?}");
        assert!(matches!(second, Ok(Ok(Err(_)))), "{second:?}");
        assert!(!session.announces(&["live"]));
    }

    #[tokio::test]
    async fn closing_sends_the_queued_media_after_another_broadcast_s_publish_times_out() {
        for version in [Version::Draft14, Version::Draft18, Version::Draft23] {
            // Arrange: another broadcast's PUBLISH, sent 4 s before the close, is never answered
            let (_answer_publish, publish_gate) = oneshot::channel();
            let mut relay = FakeRelay::spawn_holding_publish(
                "media-source-end-other-broadcast",
                version,
                "stuck",
                publish_gate,
            );
            let session = relay.connect().await;
            let mut other = MediaSource::new(
                Broadcast::new(&session, vec!["other".to_string()]),
                MediaSourceConfig {
                    audio: Some("stuck".to_string()),
                    ..config(false)
                },
            );
            other.configure_audio("opus", 48_000, 1, None).unwrap();
            relay.wait_for_request("PUBLISH other/stuck").await;
            tokio::time::pause();
            tokio::time::advance(Duration::from_secs(4)).await;
            tokio::time::resume();
            let broadcast = Broadcast::new(&session, vec!["live".to_string()]);
            // Announced already, so the source's PUBLISH waits for the lock without a round trip
            broadcast.announce().await.unwrap();
            let mut source = source_on(broadcast, false);
            source.configure_audio("opus", 48_000, 1, None).unwrap();
            for index in 0..3u8 {
                source
                    .push_audio(Bytes::from(vec![index]), u64::from(index) * 20_000, None)
                    .unwrap();
            }

            // Act: the other PUBLISH times out 6 s into the close
            tokio::time::pause();
            let (ended, ()) = tokio::join!(source.writer.broadcast().close(), async {
                tokio::time::sleep(Duration::from_millis(6_100)).await;
                tokio::time::resume();
            });

            // Assert
            assert!(ended.is_ok(), "{version:?}: {ended:?}");
            let audio = relay.track_objects("audio", 3).await;
            let payloads: Vec<&[u8]> = audio.iter().map(|object| object.payload.as_ref()).collect();
            assert_eq!(payloads, [[0], [1], [2]], "{version:?}");
        }
    }

    #[tokio::test]
    async fn closing_ends_a_rendition_whose_task_stopped() {
        // Arrange: dropping the rendition once its frame arrived stops its task between frames,
        // so it takes no end
        let mut relay = FakeRelay::spawn("media-source-end-stopped-rendition");
        let mut source = source_on(relay.broadcast(&["live"]).await, false);
        let mut rendition = source.add_rendition("low", "low".to_string(), None, None);
        rendition.configure_video("vp8").unwrap();
        rendition.push_video(vp8_keyframe(), 0).unwrap();
        relay.first_track_object("video_low").await;
        drop(rendition);

        // Act
        let ended = source.writer.broadcast().close().await;

        // Assert
        assert!(ended.is_ok(), "{ended:?}");
        relay.wait_for_publish_done("live", &["video_low"]).await;
    }

    #[tokio::test]
    async fn closing_sends_the_media_its_sources_queued_then_ends_them_before_the_catalog() {
        // Arrange: two sources whose audio is queued while the publish tasks still connect
        let mut relay = FakeRelay::spawn("close-sources");
        let broadcast = relay.broadcast(&["live"]).await;
        let mut camera = source_on(broadcast.clone(), false);
        let mut screen = MediaSource::new(
            broadcast.clone(),
            MediaSourceConfig {
                video: "screen".to_string(),
                audio: Some("screen_audio".to_string()),
                label: "screen".to_string(),
                video_bitrate: None,
                video_framerate: None,
                video_still_frame_repeat: None,
                cmaf: false,
                on_demand: false,
                audio_delivery: AudioDelivery::Subgroup,
                audio_dred: false,
            },
        );
        for source in [&mut camera, &mut screen] {
            source.configure_audio("opus", 48_000, 1, None).unwrap();
            for index in 0..3u8 {
                source
                    .push_audio(Bytes::from(vec![index]), u64::from(index) * 20_000, None)
                    .unwrap();
            }
        }

        // Act
        let closed = broadcast.close().await;
        let requests = relay.wait_for_request("PUBLISH_NAMESPACE_DONE live").await;
        let audio = relay.track_objects("audio", 3).await;

        // Assert: every source's tracks end before the catalog, which ends before the namespace
        assert!(closed.is_ok(), "{closed:?}");
        let position = |expected: &str| {
            requests
                .iter()
                .position(|request| request == expected)
                .unwrap_or_else(|| panic!("{expected} must arrive, saw {requests:?}"))
        };
        let catalog_done = position("PUBLISH_DONE live/catalog");
        assert!(position("PUBLISH_DONE live/audio") < catalog_done);
        assert!(position("PUBLISH_DONE live/screen_audio") < catalog_done);
        let payloads: Vec<&[u8]> = audio.iter().map(|object| object.payload.as_ref()).collect();
        assert_eq!(payloads, [[0], [1], [2]]);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn closing_withdraws_the_namespace_a_dropped_source_announces_meanwhile() {
        for delay_micros in (0..400).step_by(4) {
            // Arrange: the publish task of a dropped source announces the namespace for the
            // audio it queued, and the close starts `delay_micros` later
            let relay = FakeRelay::spawn_draft18("close-dropped-source");
            let broadcast = relay.broadcast(&["live"]).await;
            let mut source = source_on(broadcast.clone(), false);
            source.configure_audio("opus", 48_000, 1, None).unwrap();
            drop(source);
            let start = Instant::now();
            while start.elapsed() < Duration::from_micros(delay_micros) {
                hint::spin_loop();
            }

            // Act: the sleep lets an announce the close did not wait for record its namespace
            let closed = broadcast.close().await;
            tokio::time::sleep(Duration::from_millis(10)).await;

            // Assert
            assert!(closed.is_ok(), "{closed:?}");
            assert!(
                !broadcast.session().announces(broadcast.namespace()),
                "the namespace stays published when the close starts {delay_micros} µs late"
            );
        }
    }

    #[tokio::test]
    async fn a_closed_broadcast_stops_its_sources_and_refuses_an_announce() {
        // Arrange
        let broadcast = unwatched_broadcast("closed-stops-sources", &["live"]).await;
        let mut source = source_on(broadcast.clone(), false);
        let mut rendition = source.add_rendition("low", "low".to_string(), None, None);
        rendition.configure_video("vp8").unwrap();

        // Act
        let _closing = broadcast.close();
        let configured = source.configure_video("vp8");
        let video = source.push_video(vp8_keyframe(), 0);
        let audio = source.configure_audio("opus", 48_000, 1, None);
        let rendition_video = rendition.push_video(vp8_keyframe(), 0);
        let announced = broadcast.announce().await;

        // Assert
        for result in [configured, audio] {
            assert!(matches!(result, Err(MediaSourceError::Stopped(_))));
        }
        for result in [video, rendition_video] {
            assert!(matches!(result, Err(MediaSourceError::Stopped(_))));
        }
        assert!(announced.is_err());
    }

    #[tokio::test]
    async fn closed_resolves_once_the_broadcast_is_closed() {
        // Arrange
        let broadcast = unwatched_broadcast("closed-resolves", &["live"]).await;
        let closed = broadcast.closed();
        let before = broadcast.closed();

        // Act
        let open = tokio::time::timeout(Duration::from_millis(50), before).await;
        broadcast.close().await.unwrap();
        let after = tokio::time::timeout(TEST_TIMEOUT, closed).await;

        // Assert
        assert!(open.is_err());
        assert!(after.is_ok());
    }

    #[tokio::test]
    async fn a_rendition_codec_the_broadcast_does_not_publish_is_invalid_media() {
        // Arrange
        let mut source = source("a-rendition-codec-the-broadcast-does-not").await;
        let mut rendition = source.add_rendition("low", "low".to_string(), None, None);

        // Act
        let result = rendition.configure_video("h264");

        // Assert
        assert!(matches!(result, Err(MediaSourceError::InvalidMedia(_))));
    }

    #[tokio::test]
    async fn a_rendition_sends_its_configured_video_to_the_relay() {
        // Arrange
        let mut relay = FakeRelay::spawn("media-source-rendition");
        let mut source = source_on(relay.broadcast(&["live"]).await, false);
        let mut rendition = source.add_rendition("low", "low".to_string(), None, None);
        let frame = vp8_keyframe();

        // Act
        rendition.configure_video("vp8").unwrap();
        let outcome = rendition.push_video(frame.clone(), 0).unwrap();
        let object = relay.first_track_object("video_low").await;

        // Assert
        assert_eq!(outcome, PushOutcome::Queued);
        assert_eq!(object.payload, frame);
    }

    #[tokio::test]
    async fn a_rendition_frame_without_a_slice_has_no_picture() {
        // Arrange
        let mut source = source("a-rendition-frame-without-a-slice-has-no").await;
        let mut rendition = source.add_rendition("low", "low".to_string(), None, None);
        rendition.configure_video("avc1.42001f").unwrap();
        let access_unit_delimiter = Bytes::from_static(&[0, 0, 0, 1, 0x09, 0xf0]);

        // Act
        let outcome = rendition.push_video(access_unit_delimiter, 0);

        // Assert
        assert_eq!(outcome.unwrap(), PushOutcome::NoPicture);
    }
}
