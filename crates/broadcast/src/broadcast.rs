use std::{
    collections::{BTreeMap, BTreeSet},
    fmt,
    future::Future,
    sync::{Arc, Mutex, Weak},
    time::Duration,
};

use anyhow::{Result, anyhow, ensure};
use base64::{Engine, engine::general_purpose};
use bytes::Bytes;
use mediapack::{AudioConfig, VideoConfig, loc::VideoCodec, mp4::Fmp4TrackMuxer};
use moqt::{
    TrackName, TrackNamespace, TransportStats, client, executor,
    publish::{GroupBoundary, OutgoingObject, Retention, TrackDemand},
};
use msf::{
    Catalog, Dependency, Track,
    types::{KnownPackaging, KnownTrackRole, Packaging, TrackRole},
};

use tokio::sync::{Notify, mpsc, watch};

use crate::{
    e2ee::{BroadcastTrackWriter, E2eeError, NamespaceKeys, TrackDecryption, ensure_draft18},
    media_source::SourceEnding,
    relay_connection::ConnectedRelay,
    stream_ledger::StreamRecord,
};

pub const VIDEO_TRACK_NAME: &str = "video";
const AUDIO_TRACK_NAME: &str = "audio";
const CMAF_TRACK_SUFFIX: &str = "_cmaf";
const TIMELINE_TRACK_SUFFIX: &str = "_timeline";
const CHAT_TRACK_NAME: &str = "chat";
const CHAT_EVENT_TYPE: &str = "io.skyway.research.moqt.chat.v1";
/// `Broadcast::close` takes at most 10 s, as long as `moqt` waits for the
/// answer to one request: this long for its steps,
const CLOSE_TIMEOUT: Duration = Duration::from_secs(9);
/// then this long to end the broadcast without what is left of them.
const ABANDON_TIMEOUT: Duration = Duration::from_secs(1);
const NOMINAL_FRAMERATE: u32 = 30;
const AAC_BITRATE_PER_CHANNEL: u64 = 128_000;
const OPUS_BITRATE_PER_CHANNEL: u64 = 64_000;

#[derive(Debug)]
#[non_exhaustive]
pub enum AnnounceError {
    /// The PUBLISH_NAMESPACE failed.
    Request {
        namespace: String,
        failure: moqt::RequestFailure,
    },
    /// The session ended or the broadcast was closed.
    Other(anyhow::Error),
}

impl fmt::Display for AnnounceError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Request { namespace, .. } => write!(formatter, "publish_namespace {namespace}"),
            Self::Other(error) => write!(formatter, "{error}"),
        }
    }
}

impl std::error::Error for AnnounceError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Request { failure, .. } => Some(failure),
            Self::Other(error) => error.source(),
        }
    }
}

/// One MSF broadcast in a namespace of a client session. Clones share it.
#[derive(Clone)]
pub struct Broadcast {
    relay: Arc<ConnectedRelay>,
    lifecycle: Arc<Lifecycle>,
}

struct Lifecycle {
    closed: watch::Sender<bool>,
    close_result: watch::Sender<Option<Result<(), String>>>,
    sources: Mutex<Vec<Weak<SourceEnding>>>,
}

struct CloseOutcome(Option<Arc<Lifecycle>>);

impl CloseOutcome {
    fn send(&mut self, result: Result<(), String>) {
        if let Some(lifecycle) = self.0.take() {
            lifecycle.close_result.send_replace(Some(result));
        }
    }
}

impl Drop for CloseOutcome {
    fn drop(&mut self) {
        self.send(Err(
            "the first close was cancelled before it finished".to_string()
        ));
    }
}

impl Broadcast {
    /// Adds to `session` a handler that answers SUBSCRIBE, UNSUBSCRIBE, FETCH,
    /// FETCH_CANCEL and TRACK_STATUS for the broadcast's tracks ahead of the
    /// session's `OriginalPublisher`; `close` or dropping the last clone
    /// removes it. Natively, call inside a tokio runtime: it spawns the
    /// catalog refresh.
    pub fn new(session: &Arc<client::Session>, namespace: Vec<String>) -> Self {
        Self::from_relay(ConnectedRelay::new(session, namespace, None))
    }

    /// Like [`Self::new`], encrypting every object; requires MoQT draft-18.
    pub fn with_keys(
        session: &Arc<client::Session>,
        namespace: Vec<String>,
        keys: NamespaceKeys,
    ) -> Result<Self, E2eeError> {
        ensure_draft18(session.version())?;
        Ok(Self::from_relay(ConnectedRelay::new(
            session,
            namespace,
            Some(keys),
        )))
    }

    // The browser session is !Send, but wasm32 runs on one thread.
    #[cfg_attr(target_arch = "wasm32", allow(clippy::arc_with_non_send_sync))]
    fn from_relay(relay: ConnectedRelay) -> Self {
        Self {
            relay: Arc::new(relay),
            lifecycle: Arc::new(Lifecycle {
                closed: watch::Sender::new(false),
                close_result: watch::Sender::new(None),
                sources: Mutex::default(),
            }),
        }
    }

    #[cfg(test)]
    pub(crate) fn relay(&self) -> &Arc<ConnectedRelay> {
        &self.relay
    }

    pub fn session(&self) -> &Arc<client::Session> {
        self.relay.client()
    }

    pub fn namespace(&self) -> &[String] {
        self.relay.namespace()
    }

    /// Decryption of another broadcast's track with this broadcast's keys;
    /// `None` without keys.
    pub fn track_decryption(
        &self,
        namespace: TrackNamespace,
        track_name: TrackName,
    ) -> Result<Option<TrackDecryption>, E2eeError> {
        TrackDecryption::for_track(
            self.relay.keys(),
            self.session().version(),
            namespace,
            track_name,
        )
    }

    /// The group streams sent to the relay that are open or finished less
    /// than 5 s ago. Tracks written through `publish_track` are not recorded.
    pub fn streams(&self) -> Vec<StreamRecord> {
        self.relay.streams()
    }

    pub fn transport_stats(&self) -> TransportStats {
        self.relay.transport_stats()
    }

    /// Ends the broadcast. First each live
    /// `MediaSource` on it ends its tracks with PUBLISH_DONE after the media
    /// it queued before, as `MediaSource::remove_track` does, withdrawing a
    /// PUBLISH still awaiting the relay's answer first; then PUBLISH_DONE
    /// follows for every other track the broadcast lists, declared, sent
    /// PUBLISH for, or registered with `publish_track`, then for the catalog,
    /// then PUBLISH_NAMESPACE_DONE unless
    /// the session withdrew the namespace already. Then it stops answering
    /// for its tracks, whose later requests reach the session's
    /// `OriginalPublisher`. From the call on, `announce`, `declare_tracks`,
    /// the offers and the sources' configurations and pushes fail, the last
    /// with `MediaSourceError::Stopped`; once the sources have ended, so does
    /// adding or sending anything else. A failed step, as once the session
    /// ended, does not stop the others; the first failure is returned. A
    /// later call awaits the first close and returns its failure too.
    ///
    /// All of this takes 10 s at most. Steps not done after 9 s are dropped,
    /// with the media not sent by then: `close` withdraws the PUBLISHes still
    /// unanswered, stops answering for its tracks, sends
    /// PUBLISH_NAMESPACE_DONE and PUBLISH_DONE as far as the last second
    /// allows, and returns an error.
    pub fn close(&self) -> impl Future<Output = Result<()>> + use<> {
        let closing = !self.lifecycle.closed.send_replace(true);
        let sources = if closing {
            std::mem::take(&mut *self.lifecycle.sources.lock().unwrap())
        } else {
            Vec::new()
        };
        let ends: Vec<_> = sources
            .iter()
            .filter_map(Weak::upgrade)
            .map(|source| source.end(self))
            .collect();
        let relay = self.relay.clone();
        let outcome = closing.then(|| CloseOutcome(Some(self.lifecycle.clone())));
        let mut close_result = self.lifecycle.close_result.subscribe();
        async move {
            let Some(mut outcome) = outcome else {
                let result = close_result
                    .wait_for(Option::is_some)
                    .await
                    .map_err(|_| anyhow::anyhow!("the broadcast closed without a result"))?
                    .clone()
                    .expect("the close result is set");
                return result.map_err(anyhow::Error::msg);
            };
            let closing_relay = relay.clone();
            let mut ending = Box::pin(async move {
                let mut result = Ok(());
                for ended in ends {
                    result = result.and(ended.await);
                }
                result.and(closing_relay.close().await)
            });
            let result = tokio::select! {
                biased;
                result = &mut ending => result,
                () = executor::sleep(CLOSE_TIMEOUT) => {
                    // It may hold the locks `abandon` takes.
                    drop(ending);
                    tokio::select! {
                        biased;
                        abandoned = relay.abandon() => {
                            if let Err(error) = abandoned {
                                tracing::debug!(%error, "ending a timed out broadcast failed");
                            }
                        }
                        () = executor::sleep(ABANDON_TIMEOUT) => {}
                    }
                    Err(anyhow!(
                        "the broadcast did not close within 10 s; what was not sent was dropped"
                    ))
                }
            };
            outcome.send(match &result {
                Ok(()) => Ok(()),
                Err(error) => Err(format!("{error:#}")),
            });
            result
        }
    }

    /// Resolves once `close` was called, or every clone of the broadcast
    /// was dropped. The future does not borrow the broadcast.
    pub fn closed(&self) -> impl Future<Output = ()> + use<> {
        let mut closed = self.lifecycle.closed.subscribe();
        async move {
            let _ = closed.wait_for(|closed| *closed).await;
        }
    }

    /// Whether `close` was called.
    pub fn is_closed(&self) -> bool {
        *self.lifecycle.closed.borrow()
    }

    pub(crate) fn add_source(&self, source: &Arc<SourceEnding>) {
        let mut sources = self.lifecycle.sources.lock().unwrap();
        sources.retain(|known| match known.upgrade() {
            Some(known) => known.video != source.video,
            None => false,
        });
        sources.push(Arc::downgrade(source));
    }

    fn ensure_open(&self) -> Result<()> {
        ensure!(!self.is_closed(), "the broadcast was closed");
        Ok(())
    }

    /// Fails once `close` was called.
    pub async fn announce(&self) -> Result<(), AnnounceError> {
        self.ensure_open().map_err(AnnounceError::Other)?;
        self.relay.announce().await
    }

    /// Announces the namespace and accepts SUBSCRIBEs for `track_names` before
    /// the catalog lists them. Fails once `close` was called.
    pub async fn declare_tracks(&self, track_names: &[String]) -> Result<()> {
        self.ensure_open()?;
        self.relay.declare_tracks(track_names).await
    }

    /// Resolves once a SUBSCRIBE for any track of this broadcast, the catalog
    /// included, has been accepted. Call after `announce` or
    /// `declare_tracks`, since no SUBSCRIBE is accepted before. Fails when the
    /// relay session ends.
    pub async fn wait_for_subscriber(&self) -> Result<()> {
        self.relay.wait_for_subscriber().await
    }

    /// `false` when nothing was sent: the peer stopped the stream, or the
    /// write ended in `WriteOutcome::NotSent`.
    pub async fn send_object(&self, track_name: &str, object: OutgoingObject) -> Result<bool> {
        if self.relay.has_keys() && matches!(object.group, GroupBoundary::At(_)) {
            return Err(E2eeError::GroupBoundaryAt.into());
        }
        self.relay.send_object(track_name, object).await
    }

    /// Bypasses the E2EE `GroupBoundary::At` check for internal
    /// wall-clock-aligned writers.
    pub(crate) async fn send_aligned_object(
        &self,
        track_name: &str,
        object: OutgoingObject,
    ) -> Result<bool> {
        self.relay.send_object(track_name, object).await
    }

    /// Registers a track on this broadcast; fails if closed. Writes encrypt
    /// when keys are attached.
    pub async fn publish_track(
        &self,
        name: &str,
        options: client::PublishTrackOptions,
    ) -> Result<BroadcastTrackWriter> {
        self.ensure_open()?;
        self.relay.publish_track(name, options).await
    }

    /// Sends `payload` as a group of its own whose stream ends at once, so
    /// `moqt::Session::close` waits for the peer to acknowledge it. `false`
    /// when nothing was sent, as for `send_object`.
    pub async fn send_group(&self, track_name: &str, payload: Bytes) -> Result<bool> {
        self.relay.send_group(track_name, payload).await
    }

    /// Ends the track's open group with an End of Group status object on its
    /// subscribers. The next object written to the track must open a new
    /// group. Fails once `close` was called. It must not overlap a send that
    /// opens the next group, or `streams` lists that group as finished.
    pub async fn end_group(&self, track_name: &str) -> Result<()> {
        self.ensure_open()?;
        self.relay.end_group(track_name).await
    }

    pub(crate) async fn prepare_encoded_video(
        &self,
        track_name: &str,
        cmaf: bool,
        keyframe_requests: Option<&Arc<Notify>>,
        demand_sender: Option<&mpsc::UnboundedSender<TrackDemand>>,
    ) -> Result<()> {
        let cmaf_name = cmaf.then(|| cmaf_track_name(track_name));
        for name in std::iter::once(track_name).chain(cmaf_name.as_deref()) {
            if let Some(requested) = keyframe_requests {
                self.relay
                    .accept_new_group_requests(name, requested.clone())
                    .await?;
            }
            if let Some(demand_sender) = demand_sender {
                self.publish_on_demand(name, demand_sender.clone()).await?;
            }
        }
        Ok(())
    }

    pub(crate) async fn publish_on_demand(
        &self,
        track_name: &str,
        demand_sender: mpsc::UnboundedSender<TrackDemand>,
    ) -> Result<()> {
        self.relay
            .publish_on_demand(track_name, demand_sender)
            .await
    }

    pub(crate) async fn subscribed(&self, track_name: &str) -> watch::Receiver<bool> {
        self.relay.subscribed(track_name).await
    }

    pub(crate) async fn withdraw_publishes(&self, track_names: &[String]) {
        self.relay.withdraw_publishes(track_names).await;
    }

    pub(crate) async fn update_video_catalog(
        &self,
        track_name: &str,
        info: VideoTrackInfo,
    ) -> Result<()> {
        self.relay
            .update_catalog(track_name, info, |metadata| &mut metadata.video_tracks)
            .await
    }

    pub(crate) async fn update_audio_catalog(
        &self,
        track_name: &str,
        info: AudioTrackInfo,
    ) -> Result<()> {
        self.relay
            .update_catalog(track_name, info, |metadata| &mut metadata.audio_tracks)
            .await
    }

    /// Lists the chat track in the catalog while no default video or audio
    /// lists it, and sends the catalog. Fails once `close` was called and
    /// when the relay session has ended.
    pub async fn offer_chat(&self) -> Result<()> {
        self.ensure_open()?;
        let chat = chat_track(&Some(self.namespace().join("/")));
        self.relay
            .update_metadata(|metadata| metadata.offer_event_timeline(chat))
            .await
    }

    /// Lists `track`, an event timeline (draft-ietf-moq-msf-02 §8), in the
    /// catalog, and sends the catalog. The caller writes its objects with
    /// `send_object`, or with `Self::publish_track` registered with the same
    /// `retention` (how long the track keeps each object for a FETCH) and
    /// `priority`. Its subgroups carry `publisher_priority`, which a new
    /// priority changes from the next group. Offering a track of the same
    /// name again replaces its entry. Fails for a track whose packaging is
    /// not `eventtimeline`, once `close` was called, when the relay session
    /// has ended, and with `PublishTrackError::OtherRetention` for a track
    /// registered before with another retention.
    pub async fn offer_event_timeline(
        &self,
        track: Track,
        publisher_priority: u8,
        retention: Retention,
    ) -> Result<()> {
        self.ensure_open()?;
        ensure!(
            track.packaging == Packaging::Known(KnownPackaging::EventTimeline),
            "track {} is not an event timeline",
            track.name
        );
        self.relay
            .offer_event_timeline(track, publisher_priority, retention)
            .await
    }

    /// Sends the catalog without the video or audio track, then ends with
    /// PUBLISH_DONE every track that catalog no longer lists: the track, its
    /// CMAF sibling, the media timeline of a source left without tracks and,
    /// when it was the last default track, the `audio` placeholder and the
    /// chat unless it was offered. `track_name` may also name an offered
    /// event timeline, the chat included. Stop sending the track's objects
    /// first. Updating its catalog again publishes it again. Fails when the
    /// relay session has ended.
    pub async fn remove_track(&self, track_name: &str) -> Result<()> {
        self.relay.remove_track(track_name).await
    }
}

/// The tracks one `BroadcastWriter` writes its source into. The chat belongs
/// to the default `video` and `audio` tracks, so a writer under other names
/// does not publish it.
#[derive(Debug, Clone)]
pub struct SourceTracks {
    /// Also names the source's media timeline, `<video>_timeline`, which a
    /// source without video publishes as well.
    pub video: String,
    pub video_label: String,
    /// `None` for a source without audio, whose `video` then lists no
    /// `audio` placeholder.
    pub audio: Option<String>,
    pub audio_label: String,
    /// Lists a CMAF sibling next to each LOC track and sends it while a
    /// subscriber takes it.
    pub cmaf: bool,
    /// The video tracks of one switching set are alternates of each other
    /// (draft-ietf-moq-msf-02 §5.2.13), so sources of the same picture, such
    /// as the profiles of one camera, share it and a shared screen does not.
    pub switching_set: String,
    /// The video's target bitrate in bits per second, known when the source
    /// encodes it.
    pub video_bitrate: Option<u64>,
    /// The most frames per second the source encodes the video at, known
    /// when the source caps it.
    pub video_framerate: Option<u32>,
    /// Milliseconds after which the source repeats a picture that stands
    /// still, listed as each video track's `stillFrameRepeat`.
    pub video_still_frame_repeat: Option<u64>,
    /// Set by a source that encodes a keyframe when asked: notified when a
    /// subscriber of the video or of one of its renditions asks for a new
    /// group (draft-18 §10.2.13), which the next keyframe starts.
    pub keyframe_requests: Option<Arc<Notify>>,
    /// Set by a source that stops encoding a track nobody takes: the video,
    /// its renditions, the audio and their CMAF siblings are published on
    /// demand (`Broadcast::publish_on_demand`) and report their demand here.
    pub demand_sender: Option<mpsc::UnboundedSender<TrackDemand>>,
    pub audio_delivery: AudioDelivery,
    /// The source's Opus packets carry DRED (Deep REDundancy, libopus 1.5).
    /// The catalog lists the audio with `io.skyway.research.moqt.dred`, so a
    /// player decodes it with libopus and rebuilds lost packets; meant for
    /// `AudioDelivery::Datagram`, since subgroup streams lose nothing.
    pub audio_dred: bool,
}

/// How the audio track of a source carries its objects (draft-14 §10). The
/// catalog lists a datagram track with `io.skyway.research.moqt.datagram`,
/// so a player reads it object by object; its CMAF sibling stays on subgroup
/// streams.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum AudioDelivery {
    /// On subgroup streams, which resend what the network lost, so a lost
    /// packet holds up the audio behind it.
    #[default]
    Subgroup,
    /// Each object in a datagram of its own (§10.3): a lost one stays lost
    /// and holds up nothing. The objects carry the same groups and LOC
    /// properties. A session that cannot send datagrams, such as a browser
    /// without a WebTransport datagram writer, stops the source at the first
    /// audio object a subscriber takes.
    Datagram,
}

impl Default for SourceTracks {
    fn default() -> Self {
        Self {
            video: VIDEO_TRACK_NAME.to_string(),
            video_label: "Video".to_string(),
            audio: Some(AUDIO_TRACK_NAME.to_string()),
            audio_label: "Audio".to_string(),
            cmaf: true,
            switching_set: VIDEO_TRACK_NAME.to_string(),
            video_bitrate: None,
            video_framerate: None,
            video_still_frame_repeat: None,
            keyframe_requests: None,
            demand_sender: None,
            audio_delivery: AudioDelivery::default(),
            audio_dred: false,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct AudioTrackInfo {
    pub(crate) label: String,
    pub(crate) config: AudioConfig,
    pub(crate) cmaf: bool,
    pub(crate) switching_set: String,
    pub(crate) source: String,
    pub(crate) delivery: AudioDelivery,
    pub(crate) dred: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VideoTrackInfo {
    pub label: String,
    pub codec: String,
    pub width: u32,
    pub height: u32,
    pub config: VideoConfig,
    /// Target bitrate in bits per second, known when the publisher encodes
    /// the track itself; the catalog lists an estimate otherwise.
    pub bitrate: Option<u64>,
    /// Frames per second, known when the publisher caps the track's frame
    /// rate; the catalog lists `NOMINAL_FRAMERATE` otherwise.
    pub framerate: Option<u32>,
    /// `SourceTracks::video_still_frame_repeat` of the track's source.
    pub still_frame_repeat: Option<u64>,
    pub cmaf: bool,
    /// `SourceTracks::switching_set` of the track's source.
    pub switching_set: String,
    /// `SourceTracks::video` of the track's source.
    pub source: String,
    /// `SourceTracks::audio` of the track's source.
    pub source_audio: Option<String>,
    /// `SourceTracks::audio_delivery` of the track's source.
    pub source_audio_delivery: AudioDelivery,
    /// `SourceTracks::audio_dred` of the track's source.
    pub source_audio_dred: bool,
}

impl VideoTrackInfo {
    pub fn from_config(config: &VideoConfig, label: String) -> Result<Self> {
        let (width, height) = match config {
            VideoConfig::Avc(record) => {
                let sps = record.sequence_parameter_set()?;
                (sps.width, sps.height)
            }
            VideoConfig::Hevc(record) => {
                let sps = record.sequence_parameter_set()?;
                (sps.width, sps.height)
            }
            VideoConfig::Vp8(config) => (config.width, config.height),
            VideoConfig::Vp9(config) => (config.width, config.height),
            VideoConfig::Av1(config) => (config.max_width, config.max_height),
        };
        Ok(Self {
            label,
            codec: config.codec_string(),
            width,
            height,
            config: config.clone(),
            bitrate: None,
            framerate: None,
            still_frame_repeat: None,
            cmaf: true,
            switching_set: VIDEO_TRACK_NAME.to_string(),
            source: VIDEO_TRACK_NAME.to_string(),
            source_audio: Some(AUDIO_TRACK_NAME.to_string()),
            source_audio_delivery: AudioDelivery::default(),
            source_audio_dred: false,
        })
    }
}

pub(crate) fn cmaf_track_name(track_name: &str) -> String {
    format!("{track_name}{CMAF_TRACK_SUFFIX}")
}

pub(crate) fn timeline_track_name(source: &str) -> String {
    format!("{source}{TIMELINE_TRACK_SUFFIX}")
}

#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) struct CatalogMetadata {
    pub(crate) video_tracks: BTreeMap<String, VideoTrackInfo>,
    pub(crate) audio_tracks: BTreeMap<String, AudioTrackInfo>,
    default_audio_removed: bool,
    event_timelines: BTreeMap<String, Track>,
}

impl CatalogMetadata {
    pub(crate) fn offer_event_timeline(&mut self, track: Track) -> bool {
        self.event_timelines
            .insert(track.name.clone(), track.clone())
            != Some(track)
    }

    pub(crate) fn remove_track(&mut self, track_name: &str) -> bool {
        if track_name == AUDIO_TRACK_NAME && !self.default_audio_removed {
            self.default_audio_removed = true;
            self.audio_tracks.remove(track_name);
            return true;
        }
        self.video_tracks.remove(track_name).is_some()
            || self.audio_tracks.remove(track_name).is_some()
            || self.event_timelines.remove(track_name).is_some()
    }

    fn has_default_tracks(&self) -> bool {
        self.video_tracks.contains_key(VIDEO_TRACK_NAME)
            || self.audio_tracks.contains_key(AUDIO_TRACK_NAME)
    }
}

pub(crate) fn is_cmaf(track: &Track) -> bool {
    track.packaging == Packaging::Known(KnownPackaging::Cmaf)
}

pub(crate) fn build_catalog(namespace_path: &str, metadata: &CatalogMetadata) -> Result<Catalog> {
    let namespace = Some(namespace_path.to_string());
    let video_role = TrackRole::Known(KnownTrackRole::Video);
    let alt_groups = alt_groups(metadata);
    let render_groups = render_groups(metadata);
    let reference_videos = reference_videos(metadata);

    let mut tracks = Vec::new();
    let mut init_data_list = Vec::new();
    let mut source_track_names = BTreeMap::<&str, Vec<String>>::new();
    for (name, info) in &metadata.video_tracks {
        let alt_group = alt_groups.get(info.switching_set.as_str()).copied();
        let cmaf_alt_group = alt_group.map(|group| group + 1);
        let mut loc = track(&namespace, name, KnownPackaging::Loc, video_role.clone());
        loc.label = Some(info.label.clone());
        loc.alt_group = alt_group;
        loc.render_group = render_groups.get(info.switching_set.as_str()).copied();
        loc.codec = Some(info.codec.clone());
        loc.mime_type = Some(video_mime_type(&info.codec).to_string());
        let framerate = info.framerate.unwrap_or(NOMINAL_FRAMERATE);
        loc.framerate = Some(f64::from(framerate));
        loc.still_frame_repeat = info.still_frame_repeat;
        loc.width = Some(info.width);
        loc.height = Some(info.height);
        loc.bitrate = Some(video_bitrate(
            info,
            framerate,
            reference_videos.get(info.switching_set.as_str()).copied(),
        ));
        let cmaf = if info.cmaf {
            let init_segment = Fmp4TrackMuxer::video(info.config.clone()).init_segment()?;
            let mut cmaf = cmaf_sibling(&loc, "video/mp4", cmaf_alt_group);
            init_data_list
                .push(cmaf.set_inline_init_data(general_purpose::STANDARD.encode(init_segment)));
            Some(cmaf)
        } else {
            None
        };
        let names = source_track_names.entry(info.source.as_str()).or_default();
        names.push(loc.name.clone());
        names.extend(cmaf.as_ref().map(|cmaf| cmaf.name.clone()));
        tracks.push(loc);
        tracks.extend(cmaf);
    }

    for (name, info) in &metadata.audio_tracks {
        let mut audio = audio_track(&namespace, name, &info.label);
        audio.render_group = render_groups.get(info.switching_set.as_str()).copied();
        audio.codec = Some(info.config.codec_string());
        audio.mime_type = Some(audio_mime_type(&info.config).to_string());
        audio.sample_rate = Some(info.config.sample_rate());
        audio.channel_config = Some(msf::channel_config(info.config.channels()));
        audio.bitrate = Some(audio_bitrate(&info.config));
        audio.datagram = info.delivery == AudioDelivery::Datagram;
        audio.dred = info.dred;
        let mut audio_cmaf = None;
        if let AudioConfig::Aac(config) = &info.config {
            let audio_specific_config = general_purpose::STANDARD.encode(config.to_bytes());
            init_data_list.push(audio.set_inline_init_data(audio_specific_config));
        }
        if let (AudioConfig::Aac(_), true) = (&info.config, info.cmaf) {
            let mut cmaf = cmaf_sibling(&audio, "audio/mp4", None);
            let init_segment = Fmp4TrackMuxer::audio(info.config.clone()).init_segment()?;
            init_data_list
                .push(cmaf.set_inline_init_data(general_purpose::STANDARD.encode(init_segment)));
            audio_cmaf = Some(cmaf);
        }
        let names = source_track_names.entry(info.source.as_str()).or_default();
        names.push(audio.name.clone());
        names.extend(audio_cmaf.as_ref().map(|cmaf| cmaf.name.clone()));
        tracks.push(audio);
        tracks.extend(audio_cmaf);
    }
    if let Some(placeholder) = audio_placeholder(
        &namespace,
        metadata,
        render_groups.get(VIDEO_TRACK_NAME).copied(),
    ) {
        source_track_names
            .entry(VIDEO_TRACK_NAME)
            .or_default()
            .push(placeholder.name.clone());
        tracks.push(placeholder);
    }
    let timelines: Vec<Track> = source_track_names
        .into_iter()
        .map(|(source, names)| {
            timeline_track(&namespace, source, Dependency::on_tracks(&tracks, names))
        })
        .collect();
    tracks.extend(timelines);
    tracks.extend(metadata.event_timelines.values().cloned());
    if metadata.has_default_tracks() && !metadata.event_timelines.contains_key(CHAT_TRACK_NAME) {
        tracks.push(chat_track(&namespace));
    }

    let mut catalog = Catalog::new(tracks, executor::system_time().as_millis() as u64);
    catalog.init_data_list = (!init_data_list.is_empty()).then_some(init_data_list);
    Ok(catalog)
}

fn audio_placeholder(
    namespace: &Option<String>,
    metadata: &CatalogMetadata,
    render_group: Option<u64>,
) -> Option<Track> {
    let video = metadata.video_tracks.get(VIDEO_TRACK_NAME)?;
    if video.source_audio.as_deref() != Some(AUDIO_TRACK_NAME)
        || metadata.audio_tracks.contains_key(AUDIO_TRACK_NAME)
        || metadata.default_audio_removed
    {
        return None;
    }
    let mut audio = audio_track(namespace, AUDIO_TRACK_NAME, "Audio");
    // A player that subscribes to the placeholder keeps its reader once the
    // audio arrives.
    audio.datagram = video.source_audio_delivery == AudioDelivery::Datagram;
    audio.dred = video.source_audio_dred;
    audio.render_group = render_group;
    audio.codec = Some("mp4a.40.2".to_string());
    audio.mime_type = Some("audio/aac".to_string());
    audio.sample_rate = Some(48_000);
    audio.channel_config = Some(msf::channel_config(2));
    audio.bitrate = Some(AAC_BITRATE_PER_CHANNEL * 2);
    Some(audio)
}

fn timeline_track(namespace: &Option<String>, source: &str, depends: Vec<Dependency>) -> Track {
    let mut timeline = track(
        namespace,
        &timeline_track_name(source),
        KnownPackaging::MediaTimeline,
        TrackRole::Known(KnownTrackRole::MediaTimeline),
    );
    timeline.label = Some("Media timeline".to_string());
    timeline.depends = Some(depends);
    timeline.mime_type = Some("application/json".to_string());
    timeline
}

/// The chat indexes its records by wallclock time, so it depends on no track
/// (draft-ietf-moq-msf-02 §8.3).
fn chat_track(namespace: &Option<String>) -> Track {
    let mut chat = track(
        namespace,
        CHAT_TRACK_NAME,
        KnownPackaging::EventTimeline,
        TrackRole::Other(CHAT_TRACK_NAME.to_string()),
    );
    chat.event_type = Some(CHAT_EVENT_TYPE.to_string());
    chat.label = Some("Chat".to_string());
    chat.mime_type = Some("application/json".to_string());
    chat
}

fn video_mime_type(codec: &str) -> &'static str {
    match VideoCodec::from_codec_string(codec) {
        Some(VideoCodec::Vp8) => "video/vp8",
        Some(VideoCodec::Vp9) => "video/vp9",
        Some(VideoCodec::Av1) => "video/av1",
        Some(VideoCodec::H265) => "video/h265",
        Some(VideoCodec::H264) | None => "video/h264",
    }
}

fn alt_groups(metadata: &CatalogMetadata) -> BTreeMap<&str, u64> {
    let mut sizes = BTreeMap::<&str, usize>::new();
    for info in metadata.video_tracks.values() {
        *sizes.entry(info.switching_set.as_str()).or_default() += 1;
    }
    sizes
        .into_iter()
        .filter(|(_, size)| *size > 1)
        .zip((1..).step_by(2))
        .map(|((switching_set, _), alt_group)| (switching_set, alt_group))
        .collect()
}

fn render_groups(metadata: &CatalogMetadata) -> BTreeMap<&str, u64> {
    let switching_sets: BTreeSet<&str> = metadata
        .video_tracks
        .values()
        .map(|info| info.switching_set.as_str())
        .chain(
            metadata
                .audio_tracks
                .values()
                .map(|info| info.switching_set.as_str()),
        )
        .collect();
    switching_sets.into_iter().zip(1..).collect()
}

fn reference_videos(metadata: &CatalogMetadata) -> BTreeMap<&str, &VideoTrackInfo> {
    let mut references = BTreeMap::<&str, &VideoTrackInfo>::new();
    for info in metadata.video_tracks.values() {
        if info.bitrate.is_none() {
            continue;
        }
        let reference = references
            .entry(info.switching_set.as_str())
            .or_insert(info);
        if pixels(info) > pixels(reference) {
            *reference = info;
        }
    }
    references
}

fn video_bitrate(info: &VideoTrackInfo, framerate: u32, reference: Option<&VideoTrackInfo>) -> u64 {
    if let Some(bitrate) = info.bitrate {
        return bitrate;
    }
    if let Some(reference) = reference
        && let Some(reference_bitrate) = reference.bitrate
        && pixels(reference) > 0
    {
        return reference_bitrate * pixels(info) / pixels(reference);
    }
    let bits_per_pixel = match VideoCodec::from_codec_string(&info.codec) {
        Some(VideoCodec::H265 | VideoCodec::Vp9 | VideoCodec::Av1) => 0.07,
        Some(VideoCodec::H264 | VideoCodec::Vp8) | None => 0.1,
    };
    (pixels(info) as f64 * f64::from(framerate) * bits_per_pixel) as u64
}

fn pixels(info: &VideoTrackInfo) -> u64 {
    u64::from(info.width) * u64::from(info.height)
}

fn audio_bitrate(config: &AudioConfig) -> u64 {
    let per_channel = match config {
        AudioConfig::Pcma { sample_rate, .. } => u64::from(*sample_rate) * 8,
        AudioConfig::Opus { .. } => OPUS_BITRATE_PER_CHANNEL,
        AudioConfig::Aac(_) | AudioConfig::Mp3 { .. } => AAC_BITRATE_PER_CHANNEL,
    };
    per_channel * u64::from(config.channels())
}

fn cmaf_sibling(loc: &Track, mime_type: &str, alt_group: Option<u64>) -> Track {
    let mut cmaf = loc.cmaf_sibling(&cmaf_track_name(&loc.name), mime_type, alt_group);
    cmaf.label = loc.label.as_ref().map(|label| format!("{label} (CMAF)"));
    cmaf
}

fn track(
    namespace: &Option<String>,
    name: &str,
    packaging: KnownPackaging,
    role: TrackRole,
) -> Track {
    let mut track = Track::new(name, packaging, true);
    track.namespace = namespace.clone();
    track.role = Some(role);
    track
}

fn audio_track(namespace: &Option<String>, name: &str, label: &str) -> Track {
    let mut audio = track(
        namespace,
        name,
        KnownPackaging::Loc,
        TrackRole::Known(KnownTrackRole::Audio),
    );
    audio.label = Some(label.to_string());
    audio
}

fn audio_mime_type(config: &AudioConfig) -> &'static str {
    match config {
        AudioConfig::Aac(_) => "audio/aac",
        AudioConfig::Pcma { .. } => "audio/pcma",
        AudioConfig::Opus { .. } => "audio/opus",
        AudioConfig::Mp3 { .. } => "audio/mpeg",
    }
}

#[cfg(test)]
mod tests {
    use bytes::Bytes;
    use mediapack::{
        aac::AudioSpecificConfig, h264::AvcDecoderConfigurationRecord, vp8::Vp8Config,
        vp9::Vp9Config,
    };

    use super::*;
    use crate::{
        media_source::{MediaSource, MediaSourceConfig},
        test_support::{FakeRelay, unwatched_broadcast},
    };

    const FIXTURE_SPS: [u8; 24] = [
        0x67, 0x42, 0xd0, 0x0b, 0xda, 0x0a, 0x37, 0xe4, 0xc0, 0x44, 0x00, 0x00, 0x03, 0x00, 0x04,
        0x00, 0x00, 0x03, 0x00, 0x78, 0x3c, 0x48, 0x9a, 0x80,
    ];
    const FIXTURE_PPS: [u8; 4] = [0x68, 0xce, 0x3c, 0x80];

    fn metadata_with_video_and_audio() -> CatalogMetadata {
        let record = AvcDecoderConfigurationRecord::from_parameter_sets(
            vec![Bytes::from_static(&FIXTURE_SPS)],
            vec![Bytes::from_static(&FIXTURE_PPS)],
        )
        .unwrap();
        let mut video_tracks = BTreeMap::new();
        video_tracks.insert(
            VIDEO_TRACK_NAME.to_string(),
            VideoTrackInfo::from_config(&VideoConfig::Avc(record), "Video".to_string()).unwrap(),
        );
        CatalogMetadata {
            video_tracks,
            audio_tracks: BTreeMap::from([(
                AUDIO_TRACK_NAME.to_string(),
                AudioTrackInfo {
                    label: "Audio".to_string(),
                    config: AudioConfig::Aac(AudioSpecificConfig::new(2, 48_000, 1)),
                    cmaf: true,
                    switching_set: VIDEO_TRACK_NAME.to_string(),
                    source: VIDEO_TRACK_NAME.to_string(),
                    delivery: AudioDelivery::Subgroup,
                    dred: false,
                },
            )]),
            ..CatalogMetadata::default()
        }
    }

    fn track_named<'a>(catalog: &'a Catalog, name: &str) -> &'a Track {
        catalog
            .tracks
            .iter()
            .find(|track| track.name == name)
            .unwrap_or_else(|| panic!("missing track {name}"))
    }

    #[test]
    fn an_offered_chat_is_listed_without_default_tracks() {
        // Arrange
        let mut metadata = CatalogMetadata::default();
        metadata.offer_event_timeline(chat_track(&Some("live/test".to_string())));

        // Act
        let catalog = build_catalog("live/test", &metadata).unwrap();

        // Assert
        let names: Vec<&str> = catalog
            .tracks
            .iter()
            .map(|track| track.name.as_str())
            .collect();
        assert_eq!(names, [CHAT_TRACK_NAME]);
        assert_eq!(track_named(&catalog, CHAT_TRACK_NAME).depends, None);
    }

    fn video(switching_set: &str) -> VideoTrackInfo {
        VideoTrackInfo {
            label: "Video".to_string(),
            codec: "avc1.42e01e".to_string(),
            width: 640,
            height: 360,
            config: VideoConfig::Vp8(Vp8Config {
                width: 640,
                height: 360,
            }),
            bitrate: None,
            framerate: None,
            still_frame_repeat: None,
            cmaf: true,
            switching_set: switching_set.to_string(),
            source: switching_set.to_string(),
            source_audio: Some(AUDIO_TRACK_NAME.to_string()),
            source_audio_delivery: AudioDelivery::Subgroup,
            source_audio_dred: false,
        }
    }

    fn aac_audio(switching_set: &str) -> AudioTrackInfo {
        AudioTrackInfo {
            label: "Audio".to_string(),
            config: AudioConfig::Aac(AudioSpecificConfig::new(2, 48_000, 1)),
            cmaf: true,
            switching_set: switching_set.to_string(),
            source: switching_set.to_string(),
            delivery: AudioDelivery::Subgroup,
            dred: false,
        }
    }

    #[test]
    fn each_switching_set_takes_its_own_alt_groups() {
        // Arrange: the camera has a rendition, the shared screen has two tracks too
        let metadata = CatalogMetadata {
            video_tracks: BTreeMap::from([
                ("video".to_string(), video("video")),
                ("video_low".to_string(), video("video")),
                ("screen".to_string(), video("screen")),
                ("screen_low".to_string(), video("screen")),
            ]),
            ..CatalogMetadata::default()
        };

        // Act
        let catalog = build_catalog("live/test", &metadata).unwrap();

        // Assert
        let alt_group = |name: &str| track_named(&catalog, name).alt_group;
        assert_eq!(alt_group("video"), alt_group("video_low"));
        assert_eq!(alt_group("screen"), alt_group("screen_low"));
        assert_ne!(alt_group("video"), alt_group("screen"));
        assert_eq!(
            alt_group("video_cmaf"),
            alt_group("video").map(|group| group + 1)
        );
        assert_ne!(alt_group("video_cmaf"), alt_group("screen"));
    }

    #[test]
    fn a_switching_set_of_one_video_takes_no_alt_group() {
        // Arrange
        let metadata = CatalogMetadata {
            video_tracks: BTreeMap::from([("video".to_string(), video("video"))]),
            ..CatalogMetadata::default()
        };

        // Act
        let catalog = build_catalog("live/test", &metadata).unwrap();

        // Assert
        assert_eq!(track_named(&catalog, "video").alt_group, None);
        assert_eq!(track_named(&catalog, "video_cmaf").alt_group, None);
    }

    #[test]
    fn a_video_track_lists_the_frame_rate_its_publisher_caps_it_at_or_a_nominal_one() {
        // Arrange
        let metadata = CatalogMetadata {
            video_tracks: BTreeMap::from([
                (
                    "video".to_string(),
                    VideoTrackInfo {
                        framerate: Some(30),
                        ..video("video")
                    },
                ),
                (
                    "video_low".to_string(),
                    VideoTrackInfo {
                        framerate: Some(2),
                        ..video("video")
                    },
                ),
                ("screen".to_string(), video("screen")),
            ]),
            ..CatalogMetadata::default()
        };

        // Act
        let catalog = build_catalog("live/test", &metadata).unwrap();

        // Assert
        let framerate = |name: &str| track_named(&catalog, name).framerate;
        assert_eq!(framerate("video"), Some(30.0));
        assert_eq!(framerate("video_low"), Some(2.0));
        assert_eq!(framerate("screen"), Some(f64::from(NOMINAL_FRAMERATE)));
    }

    #[test]
    fn each_source_renders_its_video_renditions_and_audio_as_one_group() {
        // Arrange: a camera with a rendition and a shared screen, each with its audio
        let metadata = CatalogMetadata {
            video_tracks: BTreeMap::from([
                ("video".to_string(), video("video")),
                ("video_low".to_string(), video("video")),
                ("screen".to_string(), video("screen")),
            ]),
            audio_tracks: BTreeMap::from([
                ("audio".to_string(), aac_audio("video")),
                ("screen_audio".to_string(), aac_audio("screen")),
            ]),
            ..CatalogMetadata::default()
        };

        // Act
        let catalog = build_catalog("live/test", &metadata).unwrap();

        // Assert
        let render_group = |name: &str| track_named(&catalog, name).render_group;
        assert!(render_group("video").is_some());
        for name in ["video_low", "video_cmaf", "audio", "audio_cmaf"] {
            assert_eq!(render_group(name), render_group("video"), "{name}");
        }
        assert_eq!(render_group("screen_audio"), render_group("screen"));
        assert_ne!(render_group("screen"), render_group("video"));
    }

    #[test]
    fn each_source_has_a_media_timeline_that_depends_on_its_render_group() {
        // Arrange: a camera with a rendition, a shared screen and a source with audio only
        let metadata = CatalogMetadata {
            video_tracks: BTreeMap::from([
                ("video".to_string(), video("video")),
                ("video_low".to_string(), video("video")),
                ("screen".to_string(), video("screen")),
            ]),
            audio_tracks: BTreeMap::from([
                ("audio".to_string(), aac_audio("video")),
                ("mic_audio".to_string(), aac_audio("mic")),
            ]),
            ..CatalogMetadata::default()
        };

        // Act
        let catalog = build_catalog("live/test", &metadata).unwrap();

        // Assert
        let timelines: Vec<(&str, Vec<Dependency>)> = catalog
            .tracks
            .iter()
            .filter(|track| track.packaging == Packaging::Known(KnownPackaging::MediaTimeline))
            .map(|track| {
                (
                    track.name.as_str(),
                    track.depends.clone().unwrap_or_default(),
                )
            })
            .collect();
        let render_group = |name: &str| {
            vec![Dependency::RenderGroup(
                track_named(&catalog, name).render_group.unwrap(),
            )]
        };
        assert_eq!(
            timelines,
            [
                ("mic_timeline", render_group("mic_audio")),
                ("screen_timeline", render_group("screen")),
                ("video_timeline", render_group("video")),
            ]
        );
    }

    #[test]
    fn the_media_timelines_of_sources_sharing_a_switching_set_depend_on_their_tracks() {
        // Arrange: two profiles of one camera
        let profile = |source: &str| VideoTrackInfo {
            source: source.to_string(),
            cmaf: false,
            ..video("camera")
        };
        let metadata = CatalogMetadata {
            video_tracks: BTreeMap::from([
                ("main".to_string(), profile("main")),
                ("sub".to_string(), profile("sub")),
            ]),
            ..CatalogMetadata::default()
        };

        // Act
        let catalog = build_catalog("live/test", &metadata).unwrap();

        // Assert
        assert_eq!(
            track_named(&catalog, "main_timeline").depends,
            Some(vec!["main".into()])
        );
        assert_eq!(
            track_named(&catalog, "sub_timeline").depends,
            Some(vec!["sub".into()])
        );
    }

    #[test]
    fn the_catalog_is_valid_under_the_draft() {
        // Arrange
        let mut metadata = metadata_with_video_and_audio();
        metadata
            .video_tracks
            .insert("screen".to_string(), video("screen"));
        metadata.offer_event_timeline(chat_track(&Some("live/test".to_string())));
        let catalog = build_catalog("live/test", &metadata).unwrap();

        // Act
        let parsed = Catalog::parse(&catalog.to_json());

        // Assert
        assert_eq!(parsed.unwrap(), catalog);
    }

    #[test]
    fn a_source_with_another_audio_name_lists_no_audio_placeholder() {
        // Arrange
        for source_audio in [Some("mic".to_string()), None] {
            let metadata = CatalogMetadata {
                video_tracks: BTreeMap::from([(
                    "video".to_string(),
                    VideoTrackInfo {
                        source_audio,
                        ..video("video")
                    },
                )]),
                ..CatalogMetadata::default()
            };

            // Act
            let catalog = build_catalog("live/test", &metadata).unwrap();

            // Assert
            assert!(
                !catalog.tracks.iter().any(|track| track.name == "audio"),
                "{:?}",
                catalog
                    .tracks
                    .iter()
                    .map(|track| &track.name)
                    .collect::<Vec<_>>()
            );
        }
    }

    #[test]
    fn the_audio_placeholder_joins_the_default_video_s_render_group() {
        // Arrange
        let metadata = CatalogMetadata {
            video_tracks: BTreeMap::from([("video".to_string(), video("video"))]),
            ..CatalogMetadata::default()
        };

        // Act
        let catalog = build_catalog("live/test", &metadata).unwrap();

        // Assert
        assert!(track_named(&catalog, "audio").render_group.is_some());
        assert_eq!(
            track_named(&catalog, "audio").render_group,
            track_named(&catalog, "video").render_group
        );
    }

    #[test]
    fn the_audio_placeholder_lists_the_fields_of_an_aac_stereo_track() {
        // Arrange
        let metadata = CatalogMetadata {
            video_tracks: BTreeMap::from([("video".to_string(), video("video"))]),
            ..CatalogMetadata::default()
        };

        // Act
        let catalog = build_catalog("live/test", &metadata).unwrap();

        // Assert
        let audio = track_named(&catalog, "audio");
        assert_eq!(audio.codec.as_deref(), Some("mp4a.40.2"));
        assert_eq!(audio.sample_rate, Some(48_000));
        assert_eq!(audio.channel_config.as_deref(), Some("stereo"));
        assert_eq!(audio.bitrate, Some(AAC_BITRATE_PER_CHANNEL * 2));
    }

    #[test]
    fn the_audio_placeholder_of_a_datagram_source_is_marked_as_datagrams() {
        // Arrange
        let metadata = CatalogMetadata {
            video_tracks: BTreeMap::from([(
                "video".to_string(),
                VideoTrackInfo {
                    source_audio_delivery: AudioDelivery::Datagram,
                    ..video("video")
                },
            )]),
            ..CatalogMetadata::default()
        };

        // Act
        let catalog = build_catalog("live/test", &metadata).unwrap();

        // Assert
        assert!(track_named(&catalog, "audio").datagram);
    }

    #[test]
    fn the_audio_placeholder_of_a_dred_source_is_marked_as_dred() {
        // Arrange
        let metadata = CatalogMetadata {
            video_tracks: BTreeMap::from([(
                "video".to_string(),
                VideoTrackInfo {
                    source_audio_delivery: AudioDelivery::Datagram,
                    source_audio_dred: true,
                    ..video("video")
                },
            )]),
            ..CatalogMetadata::default()
        };

        // Act
        let catalog = build_catalog("live/test", &metadata).unwrap();

        // Assert
        assert!(track_named(&catalog, "audio").dred);
        assert!(!track_named(&catalog, "video").dred);
    }

    #[test]
    fn a_dred_audio_is_marked_as_dred_and_its_cmaf_sibling_is_not() {
        // Arrange
        let mut metadata = metadata_with_video_and_audio();
        let audio = metadata.audio_tracks.get_mut(AUDIO_TRACK_NAME).unwrap();
        audio.delivery = AudioDelivery::Datagram;
        audio.dred = true;

        // Act
        let catalog = build_catalog("live/test", &metadata).unwrap();

        // Assert
        assert!(track_named(&catalog, "audio").dred);
        assert!(!track_named(&catalog, "audio_cmaf").dred);
        assert!(!track_named(&catalog, "video").dred);
    }

    #[test]
    fn a_datagram_audio_is_marked_as_datagrams_and_its_cmaf_sibling_is_not() {
        // Arrange
        let mut metadata = metadata_with_video_and_audio();
        metadata
            .audio_tracks
            .get_mut(AUDIO_TRACK_NAME)
            .unwrap()
            .delivery = AudioDelivery::Datagram;

        // Act
        let catalog = build_catalog("live/test", &metadata).unwrap();

        // Assert
        assert!(track_named(&catalog, "audio").datagram);
        assert!(!track_named(&catalog, "audio_cmaf").datagram);
        assert!(!track_named(&catalog, "video").datagram);
    }

    #[test]
    fn a_vp9_video_is_listed_with_its_codec_and_a_vp09_cmaf_sibling() {
        // Arrange
        let config = VideoConfig::Vp9(Vp9Config {
            profile: 0,
            bit_depth: 8,
            subsampling_x: true,
            subsampling_y: true,
            full_range: false,
            width: 640,
            height: 360,
        });
        let metadata = CatalogMetadata {
            video_tracks: BTreeMap::from([(
                VIDEO_TRACK_NAME.to_string(),
                VideoTrackInfo::from_config(&config, "Video".to_string()).unwrap(),
            )]),
            ..CatalogMetadata::default()
        };

        // Act
        let catalog = build_catalog("live/test", &metadata).unwrap();

        // Assert
        let video = track_named(&catalog, VIDEO_TRACK_NAME);
        assert_eq!(video.codec.as_deref(), Some("vp09.00.21.08"));
        assert_eq!(video.mime_type.as_deref(), Some("video/vp9"));
        assert_eq!((video.width, video.height), (Some(640), Some(360)));
        let cmaf = track_named(&catalog, &cmaf_track_name(VIDEO_TRACK_NAME));
        let init_segment = general_purpose::STANDARD
            .decode(catalog.init_data(cmaf).unwrap())
            .unwrap();
        assert!(init_segment.windows(4).any(|window| window == b"vp09"));
    }

    #[test]
    fn tracks_without_cmaf_list_no_cmaf_sibling() {
        // Arrange
        let mut metadata = metadata_with_video_and_audio();
        for video in metadata.video_tracks.values_mut() {
            video.cmaf = false;
        }
        for audio in metadata.audio_tracks.values_mut() {
            audio.cmaf = false;
        }

        // Act
        let catalog = build_catalog("live/test", &metadata).unwrap();

        // Assert
        let names: Vec<&str> = catalog
            .tracks
            .iter()
            .map(|track| track.name.as_str())
            .collect();
        assert!(
            !names.iter().any(|name| name.ends_with("_cmaf")),
            "{names:?}"
        );
        assert!(
            catalog
                .init_data(track_named(&catalog, AUDIO_TRACK_NAME))
                .is_some()
        );
    }

    #[test]
    fn catalog_pairs_each_media_track_with_a_cmaf_track_carrying_its_init_segment() {
        // Arrange
        let metadata = metadata_with_video_and_audio();

        // Act
        let catalog = build_catalog("live/test", &metadata).unwrap();

        // Assert
        let video = track_named(&catalog, "video");
        assert_eq!(video.packaging, Packaging::Known(KnownPackaging::Loc));
        assert_eq!(video.init_ref, None);
        let video_cmaf = track_named(&catalog, "video_cmaf");
        assert_eq!(video_cmaf.packaging, Packaging::Known(KnownPackaging::Cmaf));
        assert_eq!(video_cmaf.mime_type.as_deref(), Some("video/mp4"));
        assert_eq!(video_cmaf.codec, video.codec);
        assert_eq!(video_cmaf.max_grp_sap_starting_type, Some(1));
        let video_init_segment = general_purpose::STANDARD.encode(
            Fmp4TrackMuxer::video(metadata.video_tracks[VIDEO_TRACK_NAME].config.clone())
                .init_segment()
                .unwrap(),
        );
        assert_eq!(
            catalog.init_data(video_cmaf),
            Some(video_init_segment.as_str())
        );
        let AudioConfig::Aac(config) = metadata.audio_tracks[AUDIO_TRACK_NAME].config.clone()
        else {
            panic!("the fixture audio is AAC");
        };
        assert_eq!(
            catalog.init_data(track_named(&catalog, "audio")),
            Some(general_purpose::STANDARD.encode(config.to_bytes()).as_str())
        );
        let audio_cmaf = track_named(&catalog, "audio_cmaf");
        assert_eq!(audio_cmaf.packaging, Packaging::Known(KnownPackaging::Cmaf));
        assert_eq!(audio_cmaf.mime_type.as_deref(), Some("audio/mp4"));
        let audio_init_segment = general_purpose::STANDARD.encode(
            Fmp4TrackMuxer::audio(AudioConfig::Aac(config))
                .init_segment()
                .unwrap(),
        );
        assert_eq!(
            catalog.init_data(audio_cmaf),
            Some(audio_init_segment.as_str())
        );
    }

    #[test]
    fn rendition_bitrate_reaches_both_of_its_catalog_tracks() {
        // Arrange: a rendition of a quarter of the source's pixels
        let mut metadata = metadata_with_video_and_audio();
        let mut rendition = metadata.video_tracks[VIDEO_TRACK_NAME].clone();
        rendition.width /= 2;
        rendition.height /= 2;
        rendition.bitrate = Some(1_200_000);
        metadata
            .video_tracks
            .insert("video_480p".to_string(), rendition);

        // Act
        let catalog = build_catalog("live/test", &metadata).unwrap();

        // Assert: the source's unknown bitrate scales the rendition's by pixel count
        assert_eq!(track_named(&catalog, "video_480p").bitrate, Some(1_200_000));
        assert_eq!(
            track_named(&catalog, "video_480p_cmaf").bitrate,
            Some(1_200_000)
        );
        assert_eq!(track_named(&catalog, "video").bitrate, Some(4_800_000));
    }

    #[test]
    fn a_video_without_a_bitrate_scales_the_largest_video_of_its_switching_set() {
        // Arrange: scaled from the 360p instead, the 1080p would list 4.5 Mbps
        let sized = |width, height, bitrate| VideoTrackInfo {
            width,
            height,
            bitrate,
            ..video("video")
        };
        let metadata = CatalogMetadata {
            video_tracks: BTreeMap::from([
                ("video".to_string(), sized(1920, 1080, None)),
                ("video_360p".to_string(), sized(640, 360, Some(500_000))),
                ("video_720p".to_string(), sized(1280, 720, Some(3_000_000))),
            ]),
            ..CatalogMetadata::default()
        };

        // Act
        let catalog = build_catalog("live/test", &metadata).unwrap();

        // Assert: the 720p's 3 Mbps scaled by the 2.25 times its pixels the 1080p has
        assert_eq!(track_named(&catalog, "video").bitrate, Some(6_750_000));
    }

    #[test]
    fn a_reference_video_without_pixels_is_not_scaled_from() {
        // Arrange
        let metadata = CatalogMetadata {
            video_tracks: BTreeMap::from([
                ("video".to_string(), video("video")),
                (
                    "video_empty".to_string(),
                    VideoTrackInfo {
                        width: 0,
                        height: 0,
                        bitrate: Some(1_000_000),
                        ..video("video")
                    },
                ),
            ]),
            ..CatalogMetadata::default()
        };

        // Act
        let catalog = build_catalog("live/test", &metadata).unwrap();

        // Assert: 0.1 bit per pixel of H.264 at the nominal 30 fps
        assert_eq!(track_named(&catalog, "video").bitrate, Some(691_200));
    }

    #[test]
    fn a_video_without_a_known_bitrate_in_its_switching_set_lists_an_estimate() {
        // Arrange
        let mut metadata = metadata_with_video_and_audio();
        let video = metadata.video_tracks.get_mut(VIDEO_TRACK_NAME).unwrap();
        video.width = 1280;
        video.height = 720;

        // Act
        let catalog = build_catalog("live/test", &metadata).unwrap();

        // Assert: 0.1 bit per pixel of H.264 at the nominal 30 fps
        assert_eq!(track_named(&catalog, "video").bitrate, Some(2_764_800));
    }

    #[test]
    fn an_audio_track_lists_a_bitrate_estimated_from_its_codec_and_channels() {
        // Arrange
        let mut metadata = metadata_with_video_and_audio();
        metadata.audio_tracks.insert(
            "screen_audio".to_string(),
            AudioTrackInfo {
                label: "Screen audio".to_string(),
                config: AudioConfig::Opus {
                    sample_rate: 48_000,
                    channels: 2,
                },
                cmaf: false,
                switching_set: "screen".to_string(),
                source: "screen".to_string(),
                delivery: AudioDelivery::Subgroup,
                dred: false,
            },
        );

        // Act
        let catalog = build_catalog("live/test", &metadata).unwrap();

        // Assert
        assert_eq!(
            track_named(&catalog, "audio").bitrate,
            Some(AAC_BITRATE_PER_CHANNEL)
        );
        assert_eq!(
            track_named(&catalog, "screen_audio").bitrate,
            Some(OPUS_BITRATE_PER_CHANNEL * 2)
        );
    }

    #[test]
    fn every_init_ref_names_an_inline_entry_of_its_own() {
        // Arrange: a second rendition adds a second video CMAF sibling
        let mut metadata = metadata_with_video_and_audio();
        let rendition = metadata.video_tracks[VIDEO_TRACK_NAME].clone();
        metadata
            .video_tracks
            .insert("video_480p".to_string(), rendition);

        // Act
        let catalog = build_catalog("live/test", &metadata).unwrap();

        // Assert
        let init_data_list = catalog.init_data_list.as_ref().unwrap();
        assert!(
            init_data_list
                .iter()
                .all(|init_data| init_data.r#type == msf::KnownInitDataType::Inline.into())
        );
        let mut ids: Vec<&str> = init_data_list
            .iter()
            .map(|init_data| init_data.id.as_str())
            .collect();
        ids.sort();
        assert_eq!(
            ids,
            ["audio", "audio_cmaf", "video_480p_cmaf", "video_cmaf"]
        );
        let mut init_refs: Vec<&str> = catalog
            .tracks
            .iter()
            .filter_map(|track| track.init_ref.as_deref())
            .collect();
        init_refs.sort();
        assert_eq!(init_refs, ids);
    }

    #[test]
    fn catalog_carries_pcma_audio_as_loc_only() {
        // Arrange
        let mut metadata = metadata_with_video_and_audio();
        metadata.audio_tracks.insert(
            AUDIO_TRACK_NAME.to_string(),
            AudioTrackInfo {
                label: "Audio".to_string(),
                config: AudioConfig::Pcma {
                    sample_rate: 8_000,
                    channels: 1,
                },
                cmaf: true,
                switching_set: VIDEO_TRACK_NAME.to_string(),
                source: VIDEO_TRACK_NAME.to_string(),
                delivery: AudioDelivery::Subgroup,
                dred: false,
            },
        );

        // Act
        let catalog = build_catalog("live/test", &metadata).unwrap();

        // Assert
        let audio = track_named(&catalog, "audio");
        assert_eq!(audio.codec.as_deref(), Some("pcma"));
        assert_eq!(audio.mime_type.as_deref(), Some("audio/pcma"));
        assert_eq!(audio.sample_rate, Some(8_000));
        assert_eq!(audio.channel_config.as_deref(), Some("mono"));
        assert_eq!(audio.bitrate, Some(64_000));
        assert_eq!(audio.init_ref, None);
        assert!(
            catalog
                .tracks
                .iter()
                .all(|track| track.name != "audio_cmaf")
        );
    }

    #[test]
    fn a_source_under_other_names_brings_its_own_timeline_but_not_the_default_audio() {
        // Arrange
        let mut metadata = metadata_with_video_and_audio();
        let source = "video/profile_1".to_string();
        let video = metadata.video_tracks.remove(VIDEO_TRACK_NAME).unwrap();
        let audio = metadata.audio_tracks.remove(AUDIO_TRACK_NAME).unwrap();
        metadata.video_tracks.insert(
            "video/profile_1".to_string(),
            VideoTrackInfo {
                source: source.clone(),
                ..video
            },
        );
        metadata.audio_tracks.insert(
            "audio/profile_1".to_string(),
            AudioTrackInfo { source, ..audio },
        );

        // Act
        let catalog = build_catalog("onvif/client", &metadata).unwrap();

        // Assert
        let names: Vec<&str> = catalog
            .tracks
            .iter()
            .map(|track| track.name.as_str())
            .collect();
        assert_eq!(
            names,
            [
                "video/profile_1",
                "video/profile_1_cmaf",
                "audio/profile_1",
                "audio/profile_1_cmaf",
                "video/profile_1_timeline"
            ]
        );
    }
    #[tokio::test]
    async fn namespace_is_the_one_the_broadcast_was_made_with() {
        // Act
        let broadcast = unwatched_broadcast("namespace", &["live", "cam"]).await;

        // Assert
        assert_eq!(broadcast.namespace(), ["live", "cam"]);
    }

    #[tokio::test]
    async fn an_offered_chat_is_sent_in_a_catalog() {
        // Arrange
        let mut relay = FakeRelay::spawn("offer-chat");
        let broadcast = relay.broadcast(&["live"]).await;

        // Act
        broadcast.offer_chat().await.unwrap();
        let catalog = relay.newest_catalog().await;

        // Assert
        assert!(
            catalog
                .tracks
                .iter()
                .any(|track| track.name == CHAT_TRACK_NAME),
            "{catalog:?}"
        );
    }

    fn event_timeline(name: &str, event_type: &str) -> Track {
        let mut track = Track::new(name, KnownPackaging::EventTimeline, true);
        track.event_type = Some(event_type.to_string());
        track.label = Some("Events".to_string());
        track.mime_type = Some("application/json".to_string());
        track
    }

    #[tokio::test]
    async fn an_offered_event_timeline_is_sent_in_a_catalog_with_the_fields_given() {
        // Arrange
        let mut relay = FakeRelay::spawn("offer-event-timeline");
        let broadcast = relay.broadcast(&["live"]).await;
        let track = event_timeline("events", "com.example.events.v1");

        // Act
        broadcast
            .offer_event_timeline(track.clone(), 200, Retention::NewestOnly)
            .await
            .unwrap();
        let catalog = relay.newest_catalog().await;

        // Assert
        assert_eq!(catalog.tracks, vec![track]);
    }

    #[tokio::test]
    async fn an_offered_event_timeline_carries_its_publisher_priority_on_its_subgroups() {
        // Arrange
        let mut relay = FakeRelay::spawn("event-timeline-priority");
        let broadcast = relay.broadcast(&["live"]).await;
        broadcast
            .offer_event_timeline(
                event_timeline("events", "com.example.events.v1"),
                200,
                Retention::NewestOnly,
            )
            .await
            .unwrap();

        // Act
        broadcast
            .send_object(
                "events",
                OutgoingObject::plain(
                    moqt::publish::GroupBoundary::Next,
                    bytes::Bytes::from_static(b"[]"),
                ),
            )
            .await
            .unwrap();
        let header = relay.first_subgroup_header("events").await;

        // Assert
        assert_eq!(header.publisher_priority, 200);
    }

    #[tokio::test]
    async fn an_event_timeline_offered_again_replaces_its_entry() {
        // Arrange
        let mut relay = FakeRelay::spawn("event-timeline-replace");
        let broadcast = relay.broadcast(&["live"]).await;
        broadcast
            .offer_event_timeline(
                event_timeline("events", "com.example.events.v1"),
                200,
                Retention::NewestOnly,
            )
            .await
            .unwrap();
        let replacement = event_timeline("events", "com.example.events.v2");

        // Act
        broadcast
            .offer_event_timeline(replacement.clone(), 200, Retention::NewestOnly)
            .await
            .unwrap();
        let catalog = relay.newest_catalog().await;

        // Assert
        assert_eq!(catalog.tracks, vec![replacement]);
    }

    #[tokio::test]
    async fn remove_track_takes_an_offered_event_timeline_out_of_the_catalog_and_ends_it() {
        // Arrange
        let mut relay = FakeRelay::spawn("event-timeline-remove");
        let broadcast = relay.broadcast(&["live"]).await;
        broadcast.offer_chat().await.unwrap();
        broadcast
            .offer_event_timeline(
                event_timeline("events", "com.example.events.v1"),
                200,
                Retention::NewestOnly,
            )
            .await
            .unwrap();

        // Act
        broadcast.remove_track("events").await.unwrap();
        let catalog = relay.newest_catalog().await;

        // Assert
        let names: Vec<&str> = catalog
            .tracks
            .iter()
            .map(|track| track.name.as_str())
            .collect();
        assert_eq!(names, [CHAT_TRACK_NAME]);
        relay.wait_for_request("PUBLISH_DONE live/events").await;
    }

    #[tokio::test]
    async fn a_track_that_is_not_an_event_timeline_is_not_offered() {
        // Arrange
        let broadcast = unwatched_broadcast("not-event-timeline", &["live"]).await;
        let track = Track::new("events", KnownPackaging::Loc, true);

        // Act
        let offered = broadcast
            .offer_event_timeline(track, 200, Retention::NewestOnly)
            .await;

        // Assert
        assert!(offered.is_err());
    }

    fn media_source_on(broadcast: Broadcast, video: &str) -> MediaSource {
        MediaSource::new(
            broadcast,
            MediaSourceConfig {
                video: video.to_string(),
                audio: None,
                label: video.to_string(),
                video_bitrate: None,
                video_framerate: None,
                video_still_frame_repeat: None,
                cmaf: false,
                on_demand: false,
                audio_delivery: AudioDelivery::Subgroup,
                audio_dred: false,
            },
        )
    }

    #[tokio::test]
    async fn a_later_close_fails_once_the_first_close_is_dropped() {
        // Arrange
        let broadcast = unwatched_broadcast("close-dropped", &["live"]).await;
        let first = broadcast.close();
        let second = broadcast.close();

        // Act
        drop(first);
        let result = tokio::time::timeout(std::time::Duration::from_secs(5), second)
            .await
            .expect("the later close returns instead of waiting forever");

        // Assert
        assert!(result.is_err());
    }

    #[tokio::test]
    async fn adding_a_source_with_the_same_video_replaces_the_earlier_one() {
        // Arrange
        let broadcast = unwatched_broadcast("source-replaced", &["live"]).await;
        let first = media_source_on(broadcast.clone(), "video");
        let second = media_source_on(broadcast.clone(), "video");
        let screen = media_source_on(broadcast.clone(), "screen");
        let live = || -> Vec<String> {
            broadcast
                .lifecycle
                .sources
                .lock()
                .unwrap()
                .iter()
                .filter_map(Weak::upgrade)
                .map(|source| source.video.clone())
                .collect()
        };

        // Act: the dropped second source is the entry registered last
        let registered = live();
        drop(second);
        let after_drop = live();

        // Assert: only the newer source and the different video remain registered
        assert_eq!(registered, ["video", "screen"]);
        assert_eq!(after_drop, ["screen"]);
        drop((first, screen));
    }

    #[tokio::test]
    async fn transport_stats_count_the_traffic_of_the_relay_session() {
        // Arrange
        let broadcast = unwatched_broadcast("transport-stats", &["live"]).await;

        // Act
        let stats = broadcast.transport_stats();

        // Assert: the session's handshake was sent
        assert!(stats.sent_packets > 0, "{stats:?}");
        assert!(stats.sent_bytes > 0, "{stats:?}");
    }

    #[tokio::test]
    async fn an_updated_audio_track_is_sent_in_a_catalog() {
        // Arrange
        let mut relay = FakeRelay::spawn("audio-catalog");
        let broadcast = relay.broadcast(&["live"]).await;

        // Act
        broadcast
            .update_audio_catalog("audio_en", aac_audio(VIDEO_TRACK_NAME))
            .await
            .unwrap();
        let catalog = relay.newest_catalog().await;

        // Assert
        assert!(
            catalog.tracks.iter().any(|track| track.name == "audio_en"),
            "{catalog:?}"
        );
    }
}
