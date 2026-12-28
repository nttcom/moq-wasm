//! The actor task that owns the player's subscriptions, catalog and choices.

mod audio;
mod catalog;
mod video;
mod video_switch;

use std::{
    sync::{Arc, Mutex},
    time::Duration,
};

use moq_wasm::{Location, Session, Subscription};
use playout::AdaptiveBitrate;
use telemetry_report::carry_scope;
use tokio::{
    sync::{mpsc, watch},
    task::{AbortHandle, JoinSet},
};

use crate::{
    player::{
        ActorCommand, AudioQueue, AudioStep, PlayerOptions, PlayerState, PlayerStatus, Shared,
        VideoQueue, VideoStep,
        gap::{CaptureWatch, VideoSequence},
        order::AudioOrder,
        reader::{Kind, ReaderMessage, ReaderTrack, run_reader},
        splice::RenditionSplice,
        track::Track,
        video_payload::VideoPayload,
    },
    runtime::lock,
};

pub(crate) const NO_PLAYABLE_ERROR: &str = "the catalog lists no track to play (LOC with avc1/avc3 video or opus audio, or the named track)";
const UNDECRYPTABLE_ERROR: &str = "no key in the ring decrypts the catalog";
const MAX_QUEUED_VIDEO_FRAMES: usize = 60;
const ADAPT_INTERVAL_MS: f64 = 500.0;

pub(crate) struct VideoSub {
    pub(crate) track: Track,
    pub(crate) seq: u64,
    pub(crate) subscription: Option<Arc<Subscription>>,
    pub(crate) abort: AbortHandle,
    pub(crate) ended: bool,
    pub(crate) largest: Option<Location>,
    pub(crate) payload: VideoPayload,
}

impl Drop for VideoSub {
    fn drop(&mut self) {
        self.abort.abort();
    }
}

pub(crate) struct AudioSub {
    pub(crate) track: Track,
    pub(crate) seq: u64,
    pub(crate) subscription: Option<Arc<Subscription>>,
    pub(crate) abort: AbortHandle,
    pub(crate) ended: bool,
    pub(crate) order: AudioOrder,
}

impl Drop for AudioSub {
    fn drop(&mut self) {
        self.abort.abort();
    }
}

/// No video subscription, one playing, a switch waiting for its start group,
/// or a hand-over whose outgoing rendition finishes its last groups.
pub(crate) enum VideoState {
    None,
    Single(Box<VideoSub>),
    Waiting {
        playing: Box<VideoSub>,
        incoming: Box<VideoSub>,
        splice: RenditionSplice,
    },
    HandingOver {
        playing: Box<VideoSub>,
        retiring: Box<VideoSub>,
        splice: RenditionSplice,
    },
}

macro_rules! video_parts {
    ($state:expr) => {
        match $state {
            VideoState::None => [None, None],
            VideoState::Single(sub) => [Some(sub), None],
            VideoState::Waiting {
                playing, incoming, ..
            } => [Some(playing), Some(incoming)],
            VideoState::HandingOver {
                playing, retiring, ..
            } => [Some(playing), Some(retiring)],
        }
    };
}

impl VideoState {
    fn take(&mut self) -> Self {
        std::mem::replace(self, Self::None)
    }

    pub(crate) fn playing(&self) -> Option<&VideoSub> {
        video_parts!(self)[0].map(|sub| &**sub)
    }

    pub(crate) fn sub(&self, seq: u64) -> Option<&VideoSub> {
        video_parts!(self)
            .into_iter()
            .flatten()
            .find(|sub| sub.seq == seq)
            .map(|sub| &**sub)
    }

    pub(crate) fn sub_mut(&mut self, seq: u64) -> Option<&mut VideoSub> {
        video_parts!(self)
            .into_iter()
            .flatten()
            .find(|sub| sub.seq == seq)
            .map(|sub| &mut **sub)
    }
}

pub(crate) struct Actor {
    pub(crate) session: Arc<Session>,
    pub(crate) namespace: Vec<String>,
    pub(crate) options: PlayerOptions,
    pub(crate) shared: Arc<Mutex<Shared>>,
    pub(crate) video_queue: Arc<VideoQueue>,
    pub(crate) audio_queue: Arc<AudioQueue>,
    pub(crate) state_sender: watch::Sender<PlayerState>,
    pub(crate) state: PlayerState,
    pub(crate) events_tx: mpsc::UnboundedSender<ReaderMessage>,
    pub(crate) readers: JoinSet<()>,
    pub(crate) catalog_newest_group: Option<u64>,
    pub(crate) tracks: Vec<Track>,
    pub(crate) selected_video: Option<Track>,
    pub(crate) video: VideoState,
    pub(crate) video_seq: u64,
    pub(crate) video_sequence: VideoSequence,
    /// The last `Configure` step queued.
    pub(crate) video_configured: Option<VideoStep>,
    pub(crate) newest_video_group: Option<u64>,
    pub(crate) adaptive: AdaptiveBitrate,
    pub(crate) next_adapt_at_ms: f64,
    pub(crate) audio_current: Option<AudioSub>,
    pub(crate) audio_seq: u64,
    pub(crate) audio_configured: Option<AudioStep>,
    pub(crate) audio_started: bool,
    pub(crate) video_enabled: bool,
    pub(crate) paused: bool,
    pub(crate) last_video_capture: CaptureWatch,
    pub(crate) last_audio_capture: CaptureWatch,
}

/// What the engine reads from its actor.
pub(crate) struct ActorOutputs {
    /// Yields the initial state first.
    pub(crate) state: watch::Receiver<PlayerState>,
    pub(crate) events: mpsc::UnboundedReceiver<ReaderMessage>,
}

impl Actor {
    /// Subscribes the broadcast's catalog; `run` takes it from there.
    pub(crate) fn new(
        session: Arc<Session>,
        namespace: Vec<String>,
        options: PlayerOptions,
        shared: Arc<Mutex<Shared>>,
    ) -> (Self, ActorOutputs) {
        let state = PlayerState {
            status: PlayerStatus::Waiting,
            video_track: None,
            width: None,
            height: None,
            audio_track: None,
            error: None,
        };
        let (state_sender, mut state_receiver) = watch::channel(state.clone());
        state_receiver.mark_changed();
        let (events_tx, events) = mpsc::unbounded_channel();
        let mut actor = Self {
            session,
            namespace,
            options,
            shared,
            video_queue: Arc::new(VideoQueue::new()),
            audio_queue: Arc::new(AudioQueue::new()),
            state_sender,
            state,
            events_tx,
            readers: JoinSet::new(),
            catalog_newest_group: None,
            tracks: Vec::new(),
            selected_video: None,
            video: VideoState::None,
            video_seq: 0,
            video_sequence: VideoSequence::new(),
            video_configured: None,
            newest_video_group: None,
            adaptive: AdaptiveBitrate::new(),
            next_adapt_at_ms: 0.0,
            audio_current: None,
            audio_seq: 0,
            audio_configured: None,
            audio_started: false,
            video_enabled: true,
            paused: false,
            last_video_capture: CaptureWatch::default(),
            last_audio_capture: CaptureWatch::default(),
        };
        let session = actor.session.clone();
        let sender = actor.events_tx.clone();
        let track = actor.reader_track(actor.namespace.clone(), "catalog".to_string());
        // One reader for the actor's life, so its messages need no sequence.
        // The readers keep the session's telemetry scope, as every task
        // spawned here does.
        actor.readers.spawn(carry_scope(Box::pin(run_reader(
            session,
            track,
            Kind::Catalog,
            0,
            sender,
        ))));
        let outputs = ActorOutputs {
            state: state_receiver,
            events,
        };
        (actor, outputs)
    }

    pub(crate) async fn run(
        mut self,
        mut commands: mpsc::UnboundedReceiver<ActorCommand>,
        mut events: mpsc::UnboundedReceiver<ReaderMessage>,
    ) {
        let session = self.session.clone();
        let session_closed = session.closed();
        tokio::pin!(session_closed);
        loop {
            while self.readers.try_join_next().is_some() {}
            let wait = Duration::from_micros(
                self.audio_deadline()
                    .unwrap_or(86_400_000_000_000)
                    .saturating_sub(self.now_micros())
                    .clamp(0, 86_400_000_000) as u64,
            );
            tokio::select! {
                biased;
                _ = &mut session_closed => {
                    self.finish();
                    return;
                }
                command = commands.recv() => match command {
                    Some(ActorCommand::Close(ack)) => {
                        self.finish();
                        let _ = ack.send(());
                        return;
                    }
                    Some(ActorCommand::SetVideoEnabled(enabled)) => self.on_set_video_enabled(enabled),
                    Some(ActorCommand::SetPaused(paused)) => self.on_paused(paused),
                    Some(ActorCommand::SetMaxVideoHeight(height)) => self.on_set_max_video_height(height),
                    None => {
                        self.finish();
                        return;
                    }
                },
                message = events.recv() => match message {
                    Some(message) => self.on_reader_message(message),
                    None => {
                        self.finish();
                        return;
                    }
                },
                _ = tokio::time::sleep(wait) => self.release_audio_due(),
            }
        }
    }

    pub(crate) fn finish(&mut self) {
        self.stop_media(PlayerStatus::Ended, None);
        self.readers.abort_all();
        self.video_queue.close();
        self.audio_queue.close();
        self.state.status = PlayerStatus::Ended;
        self.publish_state();
    }

    fn on_reader_message(&mut self, message: ReaderMessage) {
        match message {
            ReaderMessage::Started {
                kind,
                seq,
                subscription,
            } => match kind {
                Kind::Video => self.on_video_started(seq, subscription),
                Kind::Audio => self.on_audio_started(seq, subscription),
                Kind::Catalog => {}
            },
            ReaderMessage::Object { kind, seq, object } => match kind {
                Kind::Catalog => self.on_catalog_object(object),
                Kind::Video => self.on_video_object(seq, object),
                Kind::Audio => self.on_audio_object(seq, object),
            },
            ReaderMessage::GroupEnded {
                kind,
                seq,
                group_id,
                reset,
            } => match (kind, reset) {
                (Kind::Video, true) => self.on_video_reset(seq, group_id),
                (Kind::Audio, false) => self.on_audio_end_of_group(seq, group_id),
                _ => {}
            },
            ReaderMessage::Ended { kind, seq, reason } => match kind {
                Kind::Catalog => self.on_catalog_ended(reason),
                Kind::Video => self.on_video_ended(seq, reason),
                Kind::Audio => self.on_audio_ended(seq, reason),
            },
            ReaderMessage::EndBeforeFailed { seq } => self.on_end_before_failed(seq),
            ReaderMessage::CatalogUndecryptable => self.on_catalog_undecryptable(),
            ReaderMessage::UndecryptableVideo { seq } => self.on_video_undecryptable(seq),
        }
    }

    pub(crate) fn clear_video_subs(&mut self) {
        self.video = VideoState::None;
    }

    pub(crate) fn clear_audio_subs(&mut self) {
        self.audio_current = None;
    }

    pub(crate) fn start_media_reader(
        &mut self,
        namespace: Vec<String>,
        track_name: String,
        kind: Kind,
        seq: u64,
    ) -> AbortHandle {
        let session = self.session.clone();
        let sender = self.events_tx.clone();
        let track = self.reader_track(namespace, track_name);
        self.readers.spawn(carry_scope(Box::pin(run_reader(
            session, track, kind, seq, sender,
        ))))
    }

    fn reader_track(&self, namespace: Vec<String>, name: String) -> ReaderTrack {
        ReaderTrack {
            namespace,
            name,
            keys: self.options.keys.as_ref().map(|ring| ring.keys()),
            key_added: self.options.keys.as_ref().map(|ring| ring.added()),
        }
    }

    pub(crate) fn now_micros(&self) -> i64 {
        lock(&self.shared).local_now_micros()
    }

    pub(crate) fn publish_state(&mut self) {
        self.state_sender.send_if_modified(|sent| {
            let changed = *sent != self.state;
            if changed {
                sent.clone_from(&self.state);
            }
            changed
        });
    }

    /// Shows why the `media` ("video" or "audio") subscription that plays
    /// ended, until one of that kind starts.
    pub(crate) fn report_media_error(&mut self, media: &str, reason: &str) {
        self.state.error = Some(format!("{media}: {reason}"));
        self.publish_state();
    }

    /// Clears the error `report_media_error` showed for `media`, and no other.
    pub(crate) fn clear_media_error(&mut self, media: &str) {
        let shown = self.state.error.as_deref();
        if shown.is_some_and(|error| error.split_once(": ").is_some_and(|(of, _)| of == media)) {
            self.state.error = None;
            self.publish_state();
        }
    }

    pub(crate) fn set_state_video(&mut self, track: Option<&Track>) {
        self.state.video_track = track.map(|track| track.name.clone());
        self.state.width = track.and_then(|track| track.width);
        self.state.height = track.and_then(|track| track.height);
    }

    pub(crate) fn set_state_audio(&mut self, track: Option<&Track>) {
        self.state.audio_track = track.map(|track| track.name.clone());
    }

    pub(crate) fn record_dropped(&mut self, frames: u32) {
        if frames > 0 {
            let mut shared = lock(&self.shared);
            shared.undecoded_frames = shared.undecoded_frames.saturating_add(frames);
        }
    }

    pub(crate) fn record_video_bytes(&mut self, bytes: usize) {
        let now = self.now_micros();
        let mut shared = lock(&self.shared);
        shared.video_meter.add(bytes as u64, now);
    }

    pub(crate) fn record_audio_bytes(&mut self, bytes: usize) {
        let now = self.now_micros();
        let mut shared = lock(&self.shared);
        shared.audio_meter.add(bytes as u64, now);
    }

    pub(crate) fn request_new_group(
        &self,
        subscription: Option<&Arc<Subscription>>,
        largest_group: Option<u64>,
    ) {
        let Some(subscription) = subscription.cloned() else {
            return;
        };
        tokio::spawn(carry_scope(Box::pin(async move {
            if let Err(error) = subscription.request_new_group(largest_group).await {
                tracing::debug!(
                    error = %format!("{error:#}"),
                    "NEW_GROUP_REQUEST failed"
                );
            }
        })));
    }

    pub(crate) fn end_before_group(
        &self,
        subscription: Option<&Arc<Subscription>>,
        seq: u64,
        group_id: u64,
    ) {
        let Some(subscription) = subscription.cloned() else {
            return;
        };
        let sender = self.events_tx.clone();
        tokio::spawn(carry_scope(Box::pin(async move {
            if let Err(error) = subscription.end_before_group(group_id).await {
                tracing::debug!(
                    error = %format!("{error:#}"),
                    group_id,
                    "end_before_group failed"
                );
                let _ = sender.send(ReaderMessage::EndBeforeFailed { seq });
            }
        })));
    }

    /// Flushes both decoders and resets the playout after a capture-time jump.
    pub(crate) fn reset_for_capture_jump(&mut self) {
        let dropped = self.video_queue.drop_decodes();
        self.record_dropped(dropped);
        self.audio_queue.drop_decodes();
        self.video_queue.push_flush();
        self.audio_queue.push_flush();
        {
            let mut shared = lock(&self.shared);
            shared.playout.reset();
            shared.clear_dtx();
        }
        self.video_sequence.reset_after_flush();
        self.audio_started = true;
        self.reset_audio_order();
    }

    pub(crate) fn clear_audio_dtx(&self) {
        lock(&self.shared).clear_dtx();
    }

    pub(crate) fn handle_capture_jump(&mut self, video: bool, group_id: u64) {
        if video {
            self.last_audio_capture.reset();
        } else {
            self.last_video_capture.reset();
        }
        self.reset_for_capture_jump();
        let subscription = self
            .video
            .playing()
            .and_then(|sub| sub.subscription.clone());
        let largest = if video {
            self.newest_video_group.or(Some(group_id))
        } else {
            self.newest_video_group
        };
        self.request_new_group(subscription.as_ref(), largest);
    }
}

#[cfg(test)]
mod tests;
