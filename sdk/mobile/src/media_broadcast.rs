use std::{
    future::Future,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use bytes::Bytes;
use moq_wasm::media::{
    self as rust_media, AudioDelivery as RustAudioDelivery,
    BroadcastBuilder as RustBroadcastBuilder, EventTimeline as RustEventTimeline,
    LocalBroadcast as RustLocalBroadcast, MediaSourceOptions as RustMediaSourceOptions,
    TrackKind as RustTrackKind,
};
use moq_wasm::{Retention as RustRetention, Session as RustSession};

use crate::errors::{MoqError, anyhow_error, media_error};
use crate::runtime::{RuntimeValue, SessionContext, lock};
use crate::track_writer::TrackWriter;

/// How long a track's cache keeps objects to answer FETCH.
#[derive(Debug, Clone, Copy, uniffi::Enum)]
pub enum Retention {
    /// Only the newest object is served.
    NewestOnly,
    /// Each object is served until this many milliseconds after it was written.
    ForMs { ms: u64 },
}

impl Retention {
    fn into_rust(self) -> RustRetention {
        match self {
            Self::NewestOnly => RustRetention::NewestOnly,
            Self::ForMs { ms } => RustRetention::For(Duration::from_millis(ms)),
        }
    }
}

/// Options of `Session::publish_track`, `BroadcastBuilder::publish_track` and
/// `LocalBroadcast::publish_track`.
#[derive(Debug, Clone, uniffi::Record)]
pub struct PublishTrackOptions {
    /// `None` keeps objects for 60 s.
    #[uniffi(default = None)]
    pub retention: Option<Retention>,
    /// Also sends the track with PUBLISH (draft-14 §9.13). The namespace must
    /// be announced first; a broadcast builder refuses it before `announce`.
    #[uniffi(default = false)]
    pub publish: bool,
    /// Sends each object in its own datagram instead of on subgroup streams.
    #[uniffi(default = false)]
    pub datagram: bool,
    /// Publisher Priority (draft-14 §7.1), lower is sent first.
    #[uniffi(default = 128)]
    pub priority: u8,
    /// Sends the track only while a subscription is in Forward State 1.
    #[uniffi(default = false)]
    pub on_demand: bool,
}

impl PublishTrackOptions {
    pub(crate) fn into_rust(self) -> moq_wasm::PublishTrackOptions {
        moq_wasm::PublishTrackOptions {
            retention: self
                .retention
                .map(Retention::into_rust)
                .unwrap_or_else(|| moq_wasm::PublishTrackOptions::default().retention),
            publish: self.publish,
            datagram: self.datagram,
            priority: self.priority,
            on_demand: self.on_demand,
        }
    }
}

/// How a media source's audio travels.
#[derive(Debug, Clone, Copy, uniffi::Enum)]
pub enum AudioDelivery {
    /// On subgroup streams.
    Subgroup,
    /// Each audio object in a datagram of its own.
    Datagram,
}

impl AudioDelivery {
    fn into_rust(self) -> RustAudioDelivery {
        match self {
            Self::Subgroup => RustAudioDelivery::Subgroup,
            Self::Datagram => RustAudioDelivery::Datagram,
        }
    }
}

/// A video and audio source of a `LocalBroadcast`.
#[derive(Debug, Clone, uniffi::Record)]
pub struct MediaSourceOptions {
    /// The video track.
    #[uniffi(default = "video")]
    pub video: String,
    /// The audio track; `None` for a video-only source.
    #[uniffi(default = Some("audio"))]
    pub audio: Option<String>,
    /// The catalog's label of the video.
    pub label: String,
    #[uniffi(default = None)]
    pub video_bitrate: Option<u64>,
    #[uniffi(default = None)]
    pub video_framerate: Option<u32>,
    /// Sends tracks only while subscribed, reported by `demand_change`.
    #[uniffi(default = true)]
    pub on_demand: bool,
    /// `None` is `Subgroup`.
    #[uniffi(default = None)]
    pub audio_delivery: Option<AudioDelivery>,
}

impl MediaSourceOptions {
    fn into_rust(self) -> RustMediaSourceOptions {
        RustMediaSourceOptions {
            video: self.video,
            audio: self.audio,
            label: self.label,
            video_bitrate: self.video_bitrate,
            video_framerate: self.video_framerate,
            on_demand: self.on_demand,
            audio_delivery: self
                .audio_delivery
                .map(AudioDelivery::into_rust)
                .unwrap_or_default(),
        }
    }
}

/// A video or audio track kind of a `MediaSource`.
#[derive(Debug, Clone, Copy, uniffi::Enum)]
pub enum TrackKind {
    Video,
    Audio,
}

impl TrackKind {
    fn into_rust(self) -> RustTrackKind {
        match self {
            Self::Video => RustTrackKind::Video,
            Self::Audio => RustTrackKind::Audio,
        }
    }
}

/// Whether a subscriber takes a track of an `on_demand` media source.
#[derive(Debug, Clone, uniffi::Record)]
pub struct Demand {
    pub track_name: String,
    pub wanted: bool,
}

/// Builds an MSF broadcast before announcing its namespace. It is good for one
/// `announce`: after a failed or cancelled one, create the broadcast again.
#[derive(uniffi::Object)]
pub struct BroadcastBuilder {
    inner: RuntimeValue<tokio::sync::Mutex<Option<RustBroadcastBuilder>>>,
    session: Arc<RustSession>,
}

impl BroadcastBuilder {
    pub(crate) fn new(
        builder: RustBroadcastBuilder,
        session: Arc<RustSession>,
        context: SessionContext,
    ) -> Self {
        Self {
            session,
            inner: RuntimeValue::new(tokio::sync::Mutex::new(Some(builder)), context),
        }
    }
}

fn used_builder() -> MoqError {
    MoqError::invalid_argument(
        "the builder was used: it is good for one announce attempt, so create the broadcast again",
    )
}

#[uniffi::export]
impl BroadcastBuilder {
    /// Registers a track before `PUBLISH_NAMESPACE` so immediate SUBSCRIBEs
    /// succeed; `publish` must be false until after `announce`.
    #[uniffi::method(async_runtime = "tokio")]
    pub async fn publish_track(
        &self,
        name: String,
        options: PublishTrackOptions,
    ) -> Result<Arc<TrackWriter>, MoqError> {
        let options = options.into_rust();
        let context = self.inner.context().clone();
        let guard = self.inner.lock().await;
        let builder = guard.as_ref().ok_or_else(used_builder)?;
        let writer = context
            .scoped(builder.publish_track(&name, options))
            .await
            .map_err(anyhow_error)?;
        Ok(Arc::new(TrackWriter::new_broadcast(writer, context)))
    }

    /// Registers an event timeline before `PUBLISH_NAMESPACE`.
    #[uniffi::method(async_runtime = "tokio")]
    pub async fn event_timeline(
        &self,
        name: String,
        retention: Retention,
    ) -> Result<Arc<EventTimeline>, MoqError> {
        let context = self.inner.context().clone();
        let guard = self.inner.lock().await;
        let builder = guard.as_ref().ok_or_else(used_builder)?;
        let timeline = context
            .scoped(builder.event_timeline(&name, retention.into_rust()))
            .await
            .map_err(anyhow_error)?;
        Ok(Arc::new(EventTimeline::new(timeline, context)))
    }

    /// PUBLISH_NAMESPACE (draft-14 §9.23).
    #[uniffi::method(async_runtime = "tokio")]
    pub async fn announce(&self) -> Result<Arc<LocalBroadcast>, MoqError> {
        let context = self.inner.context().clone();
        let builder = self.inner.lock().await.take().ok_or_else(used_builder)?;
        let broadcast = context
            .scoped(builder.announce())
            .await
            .map_err(anyhow_error)?;
        Ok(Arc::new(LocalBroadcast::new(
            broadcast,
            self.session.clone(),
            context,
        )))
    }
}

/// A published namespace with media sources. Dropping it closes the broadcast
/// like `close` does.
#[derive(uniffi::Object)]
pub struct LocalBroadcast {
    inner: RuntimeValue<RustLocalBroadcast>,
    session: Arc<RustSession>,
    closed: AtomicBool,
}

impl LocalBroadcast {
    pub(crate) fn new(
        broadcast: RustLocalBroadcast,
        session: Arc<RustSession>,
        context: SessionContext,
    ) -> Self {
        Self {
            session,
            inner: RuntimeValue::new(broadcast, context),
            closed: AtomicBool::new(false),
        }
    }

    fn broadcast(&self) -> Result<&RustLocalBroadcast, MoqError> {
        if self.closed.load(Ordering::SeqCst) {
            return Err(MoqError::invalid_argument("the broadcast was closed"));
        }
        Ok(&self.inner)
    }
}

#[uniffi::export]
impl LocalBroadcast {
    #[uniffi::method(async_runtime = "tokio")]
    pub async fn publish_track(
        &self,
        name: String,
        options: PublishTrackOptions,
    ) -> Result<Arc<TrackWriter>, MoqError> {
        let broadcast = self.broadcast()?;
        let context = self.inner.context().clone();
        let writer = context
            .scoped(broadcast.publish_track(&name, options.into_rust()))
            .await
            .map_err(anyhow_error)?;
        Ok(Arc::new(TrackWriter::new_broadcast(writer, context)))
    }

    #[uniffi::method(async_runtime = "tokio")]
    pub async fn event_timeline(
        &self,
        name: String,
        retention: Retention,
    ) -> Result<Arc<EventTimeline>, MoqError> {
        let broadcast = self.broadcast()?;
        let context = self.inner.context().clone();
        let timeline = context
            .scoped(broadcast.event_timeline(&name, retention.into_rust()))
            .await
            .map_err(anyhow_error)?;
        Ok(Arc::new(EventTimeline::new(timeline, context)))
    }

    /// Adds a media source; frames it pushes before any subscriber are kept
    /// for `on_demand` sources only while subscribed.
    pub fn add_media_source(
        &self,
        options: MediaSourceOptions,
    ) -> Result<Arc<MediaSource>, MoqError> {
        let broadcast = self.broadcast()?;
        let context = self.inner.context();
        let source = context.enter(|| broadcast.add_media_source(options.into_rust()));
        Ok(Arc::new(MediaSource::new(
            source,
            self.session.clone(),
            context.clone(),
        )))
    }

    /// Ends the sources' tracks with PUBLISH_DONE, then the other tracks and
    /// the catalog, then withdraws the namespace. A later call awaits the
    /// first and returns its result; calls that still run fail. A close goes
    /// on when its caller is cancelled.
    #[uniffi::method(async_runtime = "tokio")]
    pub async fn close(&self) -> Result<(), MoqError> {
        self.closed.store(true, Ordering::SeqCst);
        // A task of the session's runtime: a cancelled caller drops only its
        // handle.
        let context = self.inner.context();
        let closing = context.handle().spawn(context.scoped(self.inner.close()));
        closing
            .await
            .map_err(|error| MoqError::Other {
                reason: error.to_string(),
            })?
            .map_err(anyhow_error)
    }
}

/// One source of a `LocalBroadcast`: a video and an audio track, fed with
/// encoded frames.
#[derive(uniffi::Object)]
pub struct MediaSource {
    inner: RuntimeValue<rust_media::MediaSource>,
    session: Arc<RustSession>,
}

impl MediaSource {
    pub(crate) fn new(
        source: rust_media::MediaSource,
        session: Arc<RustSession>,
        context: SessionContext,
    ) -> Self {
        Self {
            session,
            inner: RuntimeValue::new(source, context),
        }
    }

    /// `wait`, which the source's broadcast ends only when it closes, or
    /// `MediaStopped` once the session ended.
    async fn until_session_ends<T>(
        &self,
        wait: impl Future<Output = Result<T, MoqError>>,
    ) -> Result<T, MoqError> {
        let wait = async {
            tokio::select! {
                biased;
                result = wait => result,
                end = self.session.closed() => Err(MoqError::MediaStopped {
                    reason: format!("the session ended: {end:?}"),
                }),
            }
        };
        self.inner.context().scoped(wait).await
    }
}

#[uniffi::export]
impl MediaSource {
    /// `codec` is a WebCodecs codec string, such as `avc1.42e01f`.
    pub fn configure_video(&self, codec: String) -> Result<(), MoqError> {
        self.inner.configure_video(&codec).map_err(media_error)
    }

    /// One encoded frame, after `configure_video`. `timestamp_micros` must
    /// not run backwards.
    pub fn push_video(&self, data: Vec<u8>, timestamp_micros: u64) -> Result<(), MoqError> {
        self.inner
            .push_video(Bytes::from(data), timestamp_micros)
            .map_err(media_error)
    }

    /// `codec` is `opus`, or an AAC `mp4a.40.*` whose `description` is the
    /// AudioSpecificConfig.
    pub fn configure_audio(
        &self,
        codec: String,
        sample_rate: u32,
        channels: u8,
        description: Option<Vec<u8>>,
    ) -> Result<(), MoqError> {
        self.inner
            .configure_audio(&codec, sample_rate, channels, description.as_deref())
            .map_err(media_error)
    }

    /// One encoded audio frame, after `configure_audio`. `level` is written
    /// as its LOC Audio Level property when given.
    pub fn push_audio(
        &self,
        data: Vec<u8>,
        timestamp_micros: u64,
        level: Option<u8>,
        voice_activity: bool,
    ) -> Result<(), MoqError> {
        let level = level.map(|level| rust_media::AudioLevel {
            level,
            voice_activity,
        });
        self.inner
            .push_audio(Bytes::from(data), timestamp_micros, level)
            .map_err(media_error)
    }

    /// Adds another video encoding `<video>_<name>` in the video's switching
    /// set (draft-ietf-moq-cmsf-01 §3.2).
    pub fn add_rendition(
        &self,
        name: String,
        label: String,
        bitrate: Option<u64>,
        framerate: Option<u32>,
    ) -> Result<Arc<Rendition>, MoqError> {
        let context = self.inner.context();
        let rendition = context
            .enter(|| self.inner.add_rendition(&name, label, bitrate, framerate))
            .map_err(media_error)?;
        Ok(Arc::new(Rendition::new(rendition, context.clone())))
    }

    /// Ends video (and renditions) or audio with PUBLISH_DONE and updates the
    /// catalog.
    #[uniffi::method(async_runtime = "tokio")]
    pub async fn remove_track(&self, kind: TrackKind) -> Result<(), MoqError> {
        self.inner
            .context()
            .scoped(self.inner.remove_track(kind.into_rust()))
            .await
            .map_err(anyhow_error)
    }

    /// Resolves when a subscriber asks for a keyframe; fails with
    /// `MediaStopped` once the broadcast closed or the session ended.
    #[uniffi::method(async_runtime = "tokio")]
    pub async fn keyframe_request(&self) -> Result<(), MoqError> {
        self.until_session_ends(async {
            // It fails only once the broadcast closed.
            self.inner
                .keyframe_request()
                .await
                .map_err(|error| MoqError::MediaStopped {
                    reason: format!("{error:#}"),
                })
        })
        .await
    }

    /// Resolves with the latest subscriber demand change; fails when the
    /// source was added with `on_demand` false, and with `MediaStopped` once
    /// the session ended.
    #[uniffi::method(async_runtime = "tokio")]
    pub async fn demand_change(&self) -> Result<Demand, MoqError> {
        self.until_session_ends(async {
            let demand = self.inner.demand_change().await.map_err(anyhow_error)?;
            Ok(Demand {
                track_name: String::from_utf8_lossy(demand.track_name.as_bytes()).into_owned(),
                wanted: demand.wanted,
            })
        })
        .await
    }
}

/// Another encoding of a `MediaSource`'s video, fed with frames of the same
/// pictures as the video.
#[derive(uniffi::Object)]
pub struct Rendition {
    inner: RuntimeValue<Mutex<rust_media::Rendition>>,
}

impl Rendition {
    fn new(rendition: rust_media::Rendition, context: SessionContext) -> Self {
        Self {
            inner: RuntimeValue::new(Mutex::new(rendition), context),
        }
    }
}

#[uniffi::export]
impl Rendition {
    pub fn configure_video(&self, codec: String) -> Result<(), MoqError> {
        self.inner
            .context()
            .enter(|| lock(&self.inner).configure_video(&codec))
            .map_err(media_error)
    }

    pub fn push_video(&self, data: Vec<u8>, timestamp_micros: u64) -> Result<(), MoqError> {
        self.inner
            .context()
            .enter(|| lock(&self.inner).push_video(Bytes::from(data), timestamp_micros))
            .map_err(media_error)
    }
}

/// Writes a draft-ietf-moq-msf-02 §8 event timeline as one group.
#[derive(uniffi::Object)]
pub struct EventTimeline {
    inner: RuntimeValue<RustEventTimeline>,
}

impl EventTimeline {
    fn new(timeline: RustEventTimeline, context: SessionContext) -> Self {
        Self {
            inner: RuntimeValue::new(timeline, context),
        }
    }
}

#[uniffi::export]
impl EventTimeline {
    /// Appends one record, a §8 JSON object such as `{"T": 0, "data": "start"}`.
    #[uniffi::method(async_runtime = "tokio")]
    pub async fn append(&self, record_json: String) -> Result<(), MoqError> {
        let record: serde_json::Value = serde_json::from_str(&record_json).map_err(|error| {
            MoqError::invalid_argument(format!("invalid event record: {error}"))
        })?;
        self.inner
            .context()
            .scoped(self.inner.append(&record))
            .await
            .map_err(anyhow_error)
    }
}
