use std::{
    future::Future,
    sync::{Arc, Mutex},
};

use broadcast::{
    AudioDelivery, Broadcast, DemandChanges, MediaRendition, MediaSourceConfig, MediaSourceError,
    TrackKind,
};
use bytes::Bytes;
use mediapack::AudioLevel;
use moqt::publish::TrackDemand;
use tokio::sync::Notify;

#[derive(Debug, Clone)]
pub struct MediaSourceOptions {
    /// The video track, `video` by default; its media timeline is
    /// `<video>_timeline`.
    pub video: String,
    /// The audio track, `audio` by default; `None` for a video-only source,
    /// whose catalog lists no audio.
    pub audio: Option<String>,
    /// The catalog's label of the video, and of the audio with ` audio`
    /// after it.
    pub label: String,
    /// The encoder's target in bits per second, for the catalog.
    pub video_bitrate: Option<u64>,
    /// The frames per second the encoder is capped at, for the catalog.
    pub video_framerate: Option<u32>,
    /// Send tracks only while subscribed (draft-18 §10.10), reported via `demand_change()`; default `true`.
    pub on_demand: bool,
    /// How the audio travels, `AudioDelivery::Subgroup` by default.
    /// `Datagram` sends each audio object in a datagram of its own, so a lost
    /// packet stays lost instead of holding up the audio behind it; the
    /// catalog marks the track so the SDKs' players read it object by object.
    pub audio_delivery: AudioDelivery,
}

impl MediaSourceOptions {
    pub fn new(label: impl Into<String>) -> Self {
        Self {
            video: "video".into(),
            audio: Some("audio".into()),
            label: label.into(),
            video_bitrate: None,
            video_framerate: None,
            on_demand: true,
            audio_delivery: AudioDelivery::default(),
        }
    }
}

/// A video track with its renditions and an audio track, fed with encoded
/// frames and published as LOC with the MSF catalog and media timeline.
/// Once its broadcast is closed or dropped, its pushes fail and its waits
/// end with an error.
pub struct MediaSource {
    source: Mutex<broadcast::MediaSource>,
    broadcast: Broadcast,
    keyframe_requests: Arc<Notify>,
    demand_changes: Option<DemandChanges>,
}

impl MediaSource {
    pub(super) fn new(broadcast: &Broadcast, options: MediaSourceOptions) -> Self {
        let config = MediaSourceConfig {
            video: options.video,
            audio: options.audio,
            label: options.label,
            video_bitrate: options.video_bitrate,
            video_framerate: options.video_framerate,
            video_still_frame_repeat: None,
            cmaf: false,
            on_demand: options.on_demand,
            audio_delivery: options.audio_delivery,
            audio_dred: false,
        };
        let source = broadcast::MediaSource::new(broadcast.clone(), config);
        Self {
            keyframe_requests: source.keyframe_requests(),
            demand_changes: source.demand_changes(),
            source: Mutex::new(source),
            broadcast: broadcast.clone(),
        }
    }

    /// `codec` is a WebCodecs codec string: `avc1.*` or `avc3.*` and
    /// `hvc1.*` or `hev1.*` in Annex B, `vp8`, `vp09.*` or `av01.*`.
    pub fn configure_video(&self, codec: &str) -> Result<(), MediaSourceError> {
        self.with(|source| source.configure_video(codec))
    }

    /// One encoded frame, after `configure_video`. A keyframe opens a group
    /// and sets the track's configuration (for H.264 and H.265, its
    /// parameter sets). `timestamp_micros` must not run backwards.
    pub fn push_video(
        &self,
        data: impl Into<Bytes>,
        timestamp_micros: u64,
    ) -> Result<(), MediaSourceError> {
        self.with(|source| source.push_video(data.into(), timestamp_micros).map(drop))
    }

    /// `codec` is `opus`, or an AAC `mp4a.40.*` whose `description` is the
    /// AudioSpecificConfig. Fails for a video-only source.
    pub fn configure_audio(
        &self,
        codec: &str,
        sample_rate: u32,
        channels: u8,
        description: Option<&[u8]>,
    ) -> Result<(), MediaSourceError> {
        self.with(|source| source.configure_audio(codec, sample_rate, channels, description))
    }

    /// One encoded audio frame, after `configure_audio`; `level` is written
    /// as its LOC Audio Level property. `timestamp_micros` is the capture time
    /// of the frame's first sample, not a count of frames sent; `AudioFramer`
    /// produces frames with it from microphone PCM.
    pub fn push_audio(
        &self,
        data: impl Into<Bytes>,
        timestamp_micros: u64,
        level: Option<AudioLevel>,
    ) -> Result<(), MediaSourceError> {
        self.with(|source| {
            source
                .push_audio(data.into(), timestamp_micros, level)
                .map(drop)
        })
    }

    /// Add a video rendition `<video>_<name>` in the video's switching set (`draft-ietf-moq-cmsf-01` §3.2).
    /// Feed the same pictures and keyframe positions as the primary video (`bitrate` in bits/s).
    pub fn add_rendition(
        &self,
        name: &str,
        label: impl Into<String>,
        bitrate: Option<u64>,
        framerate: Option<u32>,
    ) -> Result<Rendition, MediaSourceError> {
        let rendition =
            self.with(|source| Ok(source.add_rendition(name, label.into(), bitrate, framerate)))?;
        Ok(Rendition { rendition })
    }

    /// End video (plus renditions) or audio with `PUBLISH_DONE` and update the catalog.
    /// Stop pushing first; re-configure and push to resume. Fails if the session ended.
    pub async fn remove_track(&self, kind: TrackKind) -> anyhow::Result<()> {
        let removal = self.with(|source| Ok(source.remove_track(kind)))?;
        removal.await
    }

    /// Resolves when a subscriber sends `NEW_GROUP_REQUEST`, when one starts taking the video or
    /// a rendition of an `on_demand` source, or when the broadcast needs a keyframe
    /// (encode the next video and rendition frames as keyframes). Does not resolve on session end; select against `Session::closed()`.
    pub async fn keyframe_request(&self) -> anyhow::Result<()> {
        until_closed(&self.broadcast, self.keyframe_requests.notified()).await
    }

    /// Resolves with the latest subscriber demand change per track (coalesced). Fails if `on_demand` is `false`.
    pub async fn demand_change(&self) -> anyhow::Result<TrackDemand> {
        let demand_changes = self
            .demand_changes
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("the source was added without on_demand"))?;
        until_closed(&self.broadcast, demand_changes.next())
            .await?
            .ok_or_else(|| anyhow::anyhow!("the media source stopped publishing"))
    }

    /// Resolves once the relay holds a subscription to the `kind` track (the
    /// video, not its renditions), at once if it does. Unlike
    /// `demand_change`, a subscription that wants no objects counts. Does not
    /// resolve on session end; select against `Session::closed()`.
    pub async fn subscribed(&self, kind: TrackKind) -> anyhow::Result<()> {
        self.until_subscription(kind, true).await
    }

    /// Resolves once the relay holds no subscription to the `kind` track, at
    /// once if it holds none, as before it takes the track's first PUBLISH:
    /// its frames then reach nobody. After the relay unsubscribes, the
    /// session publishes the track again only on its next connection. Does
    /// not resolve on session end; select against `Session::closed()`.
    pub async fn unsubscribed(&self, kind: TrackKind) -> anyhow::Result<()> {
        self.until_subscription(kind, false).await
    }

    async fn until_subscription(&self, kind: TrackKind, subscribed: bool) -> anyhow::Result<()> {
        let mut receiver = self.with(|source| Ok(source.subscribed(kind)))?.await?;
        until_closed(
            &self.broadcast,
            receiver.wait_for(|state| *state == subscribed),
        )
        .await??;
        Ok(())
    }

    fn with<R>(
        &self,
        call: impl FnOnce(&mut broadcast::MediaSource) -> Result<R, MediaSourceError>,
    ) -> Result<R, MediaSourceError> {
        call(&mut self.source.lock().unwrap())
    }
}

async fn until_closed<F: Future>(broadcast: &Broadcast, future: F) -> anyhow::Result<F::Output> {
    tokio::select! {
        output = future => Ok(output),
        () = broadcast.closed() => anyhow::bail!("the broadcast was closed"),
    }
}

/// Another encoding of a `MediaSource`'s video.
pub struct Rendition {
    rendition: MediaRendition,
}

impl Rendition {
    /// As `MediaSource::configure_video`; it may differ from the video's
    /// codec.
    pub fn configure_video(&mut self, codec: &str) -> Result<(), MediaSourceError> {
        self.rendition.configure_video(codec)
    }

    /// An encoded frame of the same picture as a video frame, at that
    /// frame's timestamp.
    pub fn push_video(
        &mut self,
        data: impl Into<Bytes>,
        timestamp_micros: u64,
    ) -> Result<(), MediaSourceError> {
        self.rendition
            .push_video(data.into(), timestamp_micros)
            .map(drop)
    }
}

#[cfg(test)]
mod tests {
    use std::{
        sync::Arc,
        time::{Duration, Instant},
    };

    use bytes::Bytes;
    use moqt::{client::GroupStartOptions, object::ForwardingPreference};
    use tokio::{sync::mpsc, time::timeout};

    use super::*;
    use crate::{
        media::{FollowOptions, LocalBroadcast, WatchOptions, create_broadcast, watch_broadcasts},
        test_support::{LocalRelay, TEST_TIMEOUT, TestRelay},
    };

    fn vp8_keyframe() -> Bytes {
        Bytes::from_static(&[0x00, 0x00, 0x00, 0x9d, 0x01, 0x2a, 64, 0, 48, 0])
    }

    fn vp8_delta() -> Bytes {
        Bytes::from_static(&[0x01, 0x00, 0x00, 0x00])
    }

    /// Pushes a frame to the video and its rendition every 33 ms, a keyframe
    /// only after `keyframe_request()`, as an encoder whose periodic keyframe
    /// is due long after the test. Ends once the broadcast is gone.
    async fn encode_on_request(source: MediaSource, mut rendition: Rendition) {
        let mut frames = tokio::time::interval(Duration::from_millis(33));
        frames.tick().await;
        let mut timestamp_micros = 0;
        let mut keyframe = false;
        loop {
            tokio::select! {
                requested = source.keyframe_request() => match requested {
                    Ok(()) => keyframe = true,
                    Err(_) => return,
                },
                _ = frames.tick() => {
                    timestamp_micros += 33_333;
                    let frame = if std::mem::take(&mut keyframe) { vp8_keyframe() } else { vp8_delta() };
                    if source.push_video(frame.clone(), timestamp_micros).is_err()
                        || rendition.push_video(frame, timestamp_micros).is_err()
                    {
                        return;
                    }
                }
            }
        }
    }

    /// How long a viewer that joins `track` of an on-demand source
    /// `join_after` its first keyframe, as a player's first video
    /// subscription does, waits for a keyframe; `None` past `TEST_TIMEOUT`.
    async fn keyframe_wait(track: &'static str, join_after: Duration) -> Option<Duration> {
        let namespace = ["anon", "camera"];
        let relay =
            LocalRelay::spawn(&format!("keyframe-wait-{track}-{}", join_after.as_millis())).await;
        let publisher = relay.connect().await;
        let viewer = relay.connect().await;
        let broadcast = create_broadcast(&publisher, &namespace)
            .announce()
            .await
            .unwrap();
        let source = broadcast.add_media_source(MediaSourceOptions::new("camera"));
        let mut rendition = source
            .add_rendition("low", "camera low", None, None)
            .unwrap();
        source.configure_video("vp8").unwrap();
        rendition.configure_video("vp8").unwrap();
        source.push_video(vp8_keyframe(), 0).unwrap();
        rendition.push_video(vp8_keyframe(), 0).unwrap();
        let _encoding = tokio::spawn(encode_on_request(source, rendition));
        tokio::time::sleep(join_after).await;

        let subscription = viewer
            .subscribe_group_start(&namespace, track, 60, GroupStartOptions::default())
            .await
            .unwrap();
        let joined = Instant::now();
        timeout(TEST_TIMEOUT, async {
            while subscription.next().await.unwrap().unwrap().object_id != 0 {}
        })
        .await
        .ok()?;
        Some(joined.elapsed())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_viewer_joining_an_on_demand_video_mid_group_gets_a_keyframe_at_once() {
        // Arrange: the relay holds none of the group the viewer joins, since nobody took the track before
        let joins = [
            ("video", 80),
            ("video", 1_000),
            ("video", 3_000),
            ("video_low", 80),
            ("video_low", 1_000),
            ("video_low", 3_000),
        ];

        // Act
        let viewers = joins.map(|(track, join_after)| {
            tokio::spawn(keyframe_wait(track, Duration::from_millis(join_after)))
        });
        let mut waits = Vec::new();
        for viewer in viewers {
            waits.push(viewer.await.unwrap());
        }

        // Assert: well before the 2 s a held NEW_GROUP_REQUEST takes, let alone the next periodic keyframe
        let late: Vec<_> = joins
            .iter()
            .zip(&waits)
            .filter(|(_, wait)| !wait.is_some_and(|wait| wait < Duration::from_secs(1)))
            .collect();
        assert!(
            late.is_empty(),
            "(track, ms after the first keyframe), wait: {late:?}"
        );
    }

    async fn announced(relay: &mut TestRelay, session: &crate::Session) -> LocalBroadcast {
        let broadcast = create_broadcast(session, &["anon", "camera"])
            .announce()
            .await
            .unwrap();
        relay.next_request().await;
        broadcast
    }

    #[tokio::test]
    async fn a_pushed_keyframe_publishes_the_video() {
        // Arrange
        let mut relay = TestRelay::spawn("media-source-video");
        let session = relay.connect().await;
        let broadcast = announced(&mut relay, &session).await;
        let source = broadcast.add_media_source(MediaSourceOptions::new("camera"));
        source.configure_video("vp8").unwrap();

        // Act
        source.push_video(vp8_keyframe(), 0).unwrap();

        // Assert: the catalog and media timeline may be published first
        while relay.next_request().await != "PUBLISH anon/camera/video" {}
    }

    #[tokio::test]
    async fn a_source_published_always_reports_no_demand() {
        // Arrange
        let mut relay = TestRelay::spawn("media-source-always");
        let session = relay.connect().await;
        let broadcast = announced(&mut relay, &session).await;
        let source = broadcast.add_media_source(MediaSourceOptions {
            on_demand: false,
            ..MediaSourceOptions::new("camera")
        });

        // Act
        let demand = source.demand_change().await;

        // Assert
        assert!(demand.is_err());
    }

    #[tokio::test]
    async fn a_video_the_relay_takes_without_wanting_it_is_subscribed() {
        // Arrange: published on demand, the relay takes the video in Forward State 0
        let mut relay = TestRelay::spawn("media-source-subscribed");
        let session = relay.connect().await;
        let broadcast = announced(&mut relay, &session).await;
        let source = broadcast.add_media_source(MediaSourceOptions::new("camera"));
        source.configure_video("vp8").unwrap();

        // Act
        let before_publish = timeout(TEST_TIMEOUT, source.unsubscribed(TrackKind::Video)).await;
        source.push_video(vp8_keyframe(), 0).unwrap();
        let subscribed = timeout(TEST_TIMEOUT, source.subscribed(TrackKind::Video)).await;
        let unsubscribed = timeout(
            Duration::from_millis(200),
            source.unsubscribed(TrackKind::Video),
        )
        .await;

        // Assert
        assert!(before_publish.is_ok_and(|unsubscribed| unsubscribed.is_ok()));
        assert!(subscribed.is_ok_and(|subscribed| subscribed.is_ok()));
        assert!(unsubscribed.is_err());
    }

    #[tokio::test]
    async fn a_video_the_relay_unsubscribed_from_stays_unsubscribed_while_frames_are_pushed() {
        // Arrange: the relay takes the video's PUBLISH
        let mut relay = TestRelay::spawn("media-source-unsubscribed");
        let session = relay.connect().await;
        let broadcast = announced(&mut relay, &session).await;
        let source = broadcast.add_media_source(MediaSourceOptions {
            on_demand: false,
            ..MediaSourceOptions::new("camera")
        });
        source.configure_video("vp8").unwrap();
        source.push_video(vp8_keyframe(), 0).unwrap();
        let published = relay.published("video").await;
        let taken = timeout(TEST_TIMEOUT, source.subscribed(TrackKind::Video)).await;

        // Act
        relay.unsubscribe(&published).await;
        let dropped = timeout(TEST_TIMEOUT, source.unsubscribed(TrackKind::Video)).await;
        let pushed = source.push_video(vp8_keyframe(), 1_000_000);
        let taken_again = timeout(
            Duration::from_millis(200),
            source.subscribed(TrackKind::Video),
        )
        .await;

        // Assert: pushes still succeed while their frames reach nobody
        assert!(taken.is_ok_and(|taken| taken.is_ok()));
        assert!(dropped.is_ok_and(|dropped| dropped.is_ok()));
        assert!(pushed.is_ok());
        assert!(taken_again.is_err());
    }

    #[tokio::test]
    async fn a_datagram_source_sends_its_audio_in_datagrams() {
        // Arrange
        let mut relay = TestRelay::spawn("media-source-datagram-audio");
        let session = relay.connect().await;
        let broadcast = announced(&mut relay, &session).await;
        let source = broadcast.add_media_source(MediaSourceOptions {
            on_demand: false,
            audio_delivery: AudioDelivery::Datagram,
            ..MediaSourceOptions::new("camera")
        });
        source.configure_audio("opus", 48_000, 1, None).unwrap();

        // Act
        for index in 0..3u8 {
            source
                .push_audio(vec![index], u64::from(index) * 20_000, None)
                .unwrap();
        }
        let published = relay.published("audio").await;
        let object = relay.next_published_object(&published).await;

        // Assert: objects written before the relay took the PUBLISH may not reach it
        assert_eq!(object.forwarding, ForwardingPreference::Datagram);
        assert!(matches!(object.payload.as_ref(), [0..=2]));
    }

    #[tokio::test]
    async fn a_follower_through_a_relay_hears_a_datagram_source() {
        // Arrange: a second session watches the publisher's namespace through the relay
        let relay = LocalRelay::spawn("media-source-datagram-relay").await;
        let publisher = relay.connect().await;
        let watching = Arc::new(relay.connect().await);
        let (remote_sender, mut remote_receiver) = mpsc::unbounded_channel();
        let _watch = tokio::spawn(async move {
            watch_broadcasts(&watching, &["anon"], WatchOptions::default(), |remote| {
                let remote_sender = remote_sender.clone();
                async move {
                    let _ = remote_sender.send(remote);
                    Ok(())
                }
            })
            .await
        });
        let broadcast = create_broadcast(&publisher, &["anon", "camera"])
            .announce()
            .await
            .unwrap();
        let source = broadcast.add_media_source(MediaSourceOptions {
            on_demand: false,
            audio_delivery: AudioDelivery::Datagram,
            ..MediaSourceOptions::new("camera")
        });
        source.configure_audio("opus", 48_000, 1, None).unwrap();
        let remote = timeout(TEST_TIMEOUT, remote_receiver.recv())
            .await
            .unwrap()
            .unwrap();
        let _speaking = tokio::spawn(async move {
            let mut timestamp_micros = 0;
            loop {
                source
                    .push_audio(vec![0xAA], timestamp_micros, None)
                    .unwrap();
                timestamp_micros += 20_000;
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        });

        // Act: the follower hears only what follows its SUBSCRIBE, so the source keeps speaking
        let audio_track = timeout(TEST_TIMEOUT, async {
            let mut catalogs = remote.catalogs().await.unwrap();
            loop {
                let catalog = catalogs.next().await.unwrap().unwrap();
                if let Some(track) = catalog.tracks().iter().find(|track| track.name == "audio") {
                    return track.clone();
                }
            }
        })
        .await
        .unwrap();
        let mut audio = remote.follow("audio", FollowOptions::default()).unwrap();
        let object = timeout(TEST_TIMEOUT, audio.next()).await.unwrap();

        // Assert
        assert!(audio_track.datagram);
        assert_eq!(object.payload.as_ref(), [0xAA]);
    }

    #[tokio::test]
    async fn a_video_only_source_refuses_audio() {
        // Arrange
        let mut relay = TestRelay::spawn("media-source-video-only");
        let session = relay.connect().await;
        let broadcast = announced(&mut relay, &session).await;
        let source = broadcast.add_media_source(MediaSourceOptions {
            audio: None,
            ..MediaSourceOptions::new("camera")
        });

        // Act
        let configured = source.configure_audio("opus", 48_000, 1, None);

        // Assert
        assert!(matches!(configured, Err(MediaSourceError::InvalidMedia(_))));
    }

    #[tokio::test]
    async fn a_rendition_stops_with_its_broadcast() {
        // Arrange
        let mut relay = TestRelay::spawn("media-source-rendition-stop");
        let session = relay.connect().await;
        let broadcast = announced(&mut relay, &session).await;
        let source = broadcast.add_media_source(MediaSourceOptions::new("camera"));
        let mut rendition = source
            .add_rendition("low", "camera low", None, None)
            .unwrap();

        // Act
        broadcast.close().await.unwrap();

        // Assert
        assert!(matches!(
            rendition.configure_video("vp8"),
            Err(MediaSourceError::Stopped(_))
        ));
        assert!(matches!(
            source.push_video(vp8_keyframe(), 0),
            Err(MediaSourceError::Stopped(_))
        ));
    }
}
