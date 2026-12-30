//! The player engine the Swift and Kotlin SDKs drive.

mod actor;
mod gap;
mod order;
mod queue;
mod reader;
mod splice;
mod track;
mod video_payload;

use std::{
    collections::VecDeque,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use playout::{
    AudioChunk, BufferPolicy, CaptureTime, LivePlayout, LocalTime, VideoDue as PlayoutVideoDue,
};
use tokio::{
    sync::{mpsc, oneshot, watch},
    task::JoinHandle,
};

use moq_wasm::e2ee::TrackDecryption;

use crate::{
    e2ee::KeyRing,
    errors::{MoqError, e2ee_error},
    runtime::{RuntimeValue, lock},
    session::Session,
};
use actor::Actor;
use queue::{AudioQueue, VideoQueue};

/// The playout status of the player.
#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum PlayerStatus {
    /// No playable catalog yet: waiting for the broadcast or its catalog.
    Waiting,
    Playing,
    /// The session ended or `close` was called.
    Ended,
}

/// The latest player state; read with `next_state`.
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct PlayerState {
    pub status: PlayerStatus,
    pub video_track: Option<String>,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub audio_track: Option<String>,
    pub error: Option<String>,
}

/// Options of `PlayerEngine::open`.
#[derive(Debug, Clone, uniffi::Record)]
pub struct PlayerOptions {
    /// Video track of the source to play; `None` takes the catalog's first
    /// video. A named track that the catalog lacks is waited for; playback
    /// may still switch to a rendition of its switching set.
    #[uniffi(default = None)]
    pub video: Option<String>,
    /// Its audio track; `None` takes the audio of the video's render group,
    /// else the first audio. A named track that the catalog lacks is waited
    /// for.
    #[uniffi(default = None)]
    pub audio: Option<String>,
    /// At most 10 000 ms; `PlayerEngine::open` refuses more.
    #[uniffi(default = 0)]
    pub minimum_buffer_ms: u32,
    #[uniffi(default = 1000)]
    pub maximum_buffer_ms: u32,
    /// Renditions taller than this are not chosen.
    #[uniffi(default = None)]
    pub max_video_height: Option<u32>,
    /// Decrypts the catalog, video and audio; requires MoQT draft-18. Objects
    /// that cannot be decrypted are discarded.
    #[uniffi(default = None)]
    pub keys: Option<Arc<KeyRing>>,
}

/// One step for the platform's video decoder.
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Enum)]
pub enum VideoStep {
    /// Configure the decoder before decoding a new codec string or size.
    Configure {
        codec: String,
        width: Option<u32>,
        height: Option<u32>,
    },
    /// One H.264 access unit in Annex B form with 4-byte start codes. The
    /// parameter sets from the stream, or from a LOC Video Config extension,
    /// are in band on every keyframe; a publisher that sends Annex B with
    /// SPS/PPS on its keyframes (`crates/broadcast`, `sdk/js`) needs no
    /// conversion. Length-prefixed payloads are converted to Annex B.
    Decode {
        data: Vec<u8>,
        capture_micros: i64,
        keyframe: bool,
    },
    /// Drop the frames that wait to be decoded or shown: the next `Decode` is
    /// a keyframe. Lost objects bring no `Flush`, only a keyframe next, so
    /// what arrived before them is still shown.
    Flush,
}

/// One step for the platform's audio decoder.
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Enum)]
pub enum AudioStep {
    Configure {
        codec: String,
        sample_rate: u32,
        channels: u16,
    },
    Decode {
        data: Vec<u8>,
        capture_micros: i64,
    },
    /// Drop what the decoder has queued.
    Flush,
}

/// The sample rate and channel count `render_audio` renders at.
#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Record)]
pub struct AudioFormat {
    pub sample_rate: u32,
    pub channels: u16,
}

/// When a video frame should be shown, in the platform's monotonic clock.
#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum VideoDue {
    At {
        local_micros: i64,
    },
    /// Decode it, do not show it: its time passed and a newer frame was shown,
    /// or playback is paused.
    Late,
    /// No clock yet: ask again once `warm_at_micros` passed.
    WarmingUp {
        warm_at_micros: i64,
    },
}

/// A snapshot of the player's timing, losses and bitrates.
#[derive(Debug, Clone, PartialEq, uniffi::Record)]
pub struct PlayerStats {
    /// The delay playback holds beyond the fastest arrival; `None` before any
    /// media arrived or the clock started.
    pub buffer_ms: Option<u32>,
    /// The delay the jitter buffer aims for, with the output latency while
    /// audio plays.
    pub target_buffer_ms: u32,
    /// Video position minus audio position: positive means the picture is
    /// ahead of its sound. `None` until both play.
    pub av_offset_ms: Option<i64>,
    /// Times the audio ran out and sound was interrupted.
    pub audio_breaks: u32,
    /// Audio that was made up for missing sound, counted when sound resumed.
    pub concealed_ms: u32,
    /// Video frames that missed their time while audio played, shown or not.
    pub late_video: u32,
    /// Late video frames not shown because a newer one had been.
    pub dropped_video: u32,
    /// Media skipped to catch up with the live edge.
    pub shed_ms: u32,
    /// The video bytes received over the last second.
    pub received_video_kbps: f64,
    /// The audio bytes received over the last second.
    pub received_audio_kbps: f64,
    /// Video frames received and never handed to the decoder: repeated or out
    /// of order, skipped until a keyframe, or discarded from the queue.
    pub undecoded_frames: u32,
}

pub(crate) enum ActorCommand {
    SetVideoEnabled(bool),
    SetPaused(bool),
    SetMaxVideoHeight(Option<u32>),
    Close(oneshot::Sender<()>),
}

const BITRATE_INTERVAL_MICROS: i64 = 1_000_000;

/// Received bytes over the last interval, reported like the browser player's
/// `createBitrateLogger`.
#[derive(Debug)]
pub(crate) struct BitrateMeter {
    bytes: u64,
    last_micros: i64,
    kbps: f64,
}

impl BitrateMeter {
    fn new(now_micros: i64) -> Self {
        Self {
            bytes: 0,
            last_micros: now_micros,
            kbps: 0.0,
        }
    }

    /// The rate of the last interval; 0 once no byte closed one for two.
    pub(crate) fn kbps_at(&self, now_micros: i64) -> f64 {
        if now_micros.saturating_sub(self.last_micros) >= 2 * BITRATE_INTERVAL_MICROS {
            0.0
        } else {
            self.kbps
        }
    }

    pub(crate) fn add(&mut self, bytes: u64, now_micros: i64) {
        self.bytes = self.bytes.saturating_add(bytes);
        let elapsed = now_micros.saturating_sub(self.last_micros);
        if elapsed >= BITRATE_INTERVAL_MICROS {
            self.kbps = (self.bytes as f64 * 8.0) / (elapsed as f64 / 1_000.0);
            self.bytes = 0;
            self.last_micros = now_micros;
        }
    }
}

/// The live state the platform's real-time threads touch through one mutex.
pub(crate) struct Shared {
    pub(crate) playout: LivePlayout,
    origin_instant: Instant,
    origin_local_micros: i64,
    pub(crate) video_meter: BitrateMeter,
    pub(crate) audio_meter: BitrateMeter,
    pub(crate) undecoded_frames: u32,
    dtx_captures: VecDeque<i64>,
}

impl Shared {
    pub(crate) fn new(policy: BufferPolicy, local_now_micros: i64) -> Self {
        Self {
            playout: LivePlayout::new(policy),
            origin_instant: Instant::now(),
            origin_local_micros: local_now_micros,
            video_meter: BitrateMeter::new(local_now_micros),
            audio_meter: BitrateMeter::new(local_now_micros),
            undecoded_frames: 0,
            dtx_captures: VecDeque::new(),
        }
    }

    /// Remembers an Opus DTX packet (1 or 2 bytes).
    pub(crate) fn mark_dtx(&mut self, capture_micros: i64) {
        self.dtx_captures.push_back(capture_micros);
        if self.dtx_captures.len() > 64 {
            self.dtx_captures.pop_front();
        }
    }

    pub(crate) fn clear_dtx(&mut self) {
        self.dtx_captures.clear();
    }

    /// The platform's decoded PCM; silent when its capture time was a DTX
    /// packet.
    pub(crate) fn audio_chunk(
        &mut self,
        capture_micros: i64,
        pcm: Vec<f32>,
        sample_rate: u32,
        channels: u16,
    ) -> AudioChunk {
        let Some(index) = self
            .dtx_captures
            .iter()
            .position(|&capture| capture == capture_micros)
        else {
            return AudioChunk::new(pcm, sample_rate, channels);
        };
        self.dtx_captures.remove(index);
        AudioChunk::silent(
            sample_rate,
            channels,
            pcm.len() / usize::from(channels.max(1)),
        )
    }

    pub(crate) fn local_now_micros(&self) -> i64 {
        let elapsed = i64::try_from(self.origin_instant.elapsed().as_micros()).unwrap_or(i64::MAX);
        self.origin_local_micros.saturating_add(elapsed)
    }

    pub(crate) fn local_now(&self) -> LocalTime {
        LocalTime::from_micros(self.local_now_micros())
    }
}

const MAX_MINIMUM_BUFFER_MS: u32 = 10_000;

/// Follows a broadcast: subscribes its catalog and playable tracks, chooses
/// renditions, and hands the platform the steps to decode and play. The
/// platform decodes, plays and draws.
#[derive(uniffi::Object)]
pub struct PlayerEngine {
    _session: RuntimeValue<Arc<moq_wasm::Session>>,
    shared: Arc<Mutex<Shared>>,
    video_queue: Arc<VideoQueue>,
    audio_queue: Arc<AudioQueue>,
    state: tokio::sync::Mutex<watch::Receiver<PlayerState>>,
    commands: mpsc::UnboundedSender<ActorCommand>,
    task: Mutex<Option<JoinHandle<()>>>,
}

#[uniffi::export]
impl PlayerEngine {
    /// `local_now_micros` is the platform's monotonic clock now, paired once
    /// with an `Instant`.
    #[uniffi::constructor]
    pub fn open(
        session: Arc<Session>,
        namespace: Vec<String>,
        options: PlayerOptions,
        local_now_micros: i64,
    ) -> Result<Arc<Self>, MoqError> {
        if options.minimum_buffer_ms > MAX_MINIMUM_BUFFER_MS {
            return Err(MoqError::invalid_argument(
                "minimum_buffer_ms must be at most 10000",
            ));
        }
        if options.maximum_buffer_ms < options.minimum_buffer_ms {
            return Err(MoqError::invalid_argument(
                "maximum_buffer_ms must be at least minimum_buffer_ms",
            ));
        }
        let rust_session = session.rust_session();
        // Fails here, not in a reader task, on a session that cannot decrypt.
        TrackDecryption::for_track(
            options.keys.as_ref().map(|ring| ring.keys()).as_ref(),
            rust_session.version(),
            namespace.as_slice().into(),
            "catalog".into(),
        )
        .map_err(e2ee_error)?;
        let policy = BufferPolicy {
            minimum: Duration::from_millis(u64::from(options.minimum_buffer_ms)),
            maximum: Duration::from_millis(u64::from(options.maximum_buffer_ms)),
        };
        let shared = Arc::new(Mutex::new(Shared::new(policy, local_now_micros)));
        let (commands_sender, commands_receiver) = mpsc::unbounded_channel();
        let context = session.context();
        let (actor, outputs) =
            context.enter(|| Actor::new(rust_session.clone(), namespace, options, shared.clone()));
        let video_queue = actor.video_queue.clone();
        let audio_queue = actor.audio_queue.clone();
        let task = context
            .handle()
            .spawn(context.scoped(actor.run(commands_receiver, outputs.events)));
        Ok(Arc::new(Self {
            _session: RuntimeValue::new(rust_session, context),
            shared,
            video_queue,
            audio_queue,
            state: tokio::sync::Mutex::new(outputs.state),
            commands: commands_sender,
            task: Mutex::new(Some(task)),
        }))
    }

    /// The next video step, or `None` once the session or engine ended.
    #[uniffi::method(async_runtime = "tokio")]
    pub async fn next_video(&self) -> Option<VideoStep> {
        self.video_queue.next().await
    }

    /// The next audio step, or `None` once the session or engine ended.
    #[uniffi::method(async_runtime = "tokio")]
    pub async fn next_audio(&self) -> Option<AudioStep> {
        self.audio_queue.next().await
    }

    /// The latest state after it changed; a slow reader skips intermediate
    /// states, and reads `Ended` once before `None`.
    #[uniffi::method(async_runtime = "tokio")]
    pub async fn next_state(&self) -> Option<PlayerState> {
        let mut receiver = self.state.lock().await;
        receiver.changed().await.ok()?;
        Some(receiver.borrow_and_update().clone())
    }

    /// Pushes platform-decoded audio PCM. `capture_micros` is the capture
    /// time of its first sample; the PCM of an Opus DTX packet is marked
    /// silent.
    pub fn push_audio(&self, capture_micros: i64, pcm: Vec<f32>, sample_rate: u32, channels: u16) {
        let mut shared = lock(&self.shared);
        let now = shared.local_now();
        let chunk = shared.audio_chunk(capture_micros, pcm, sample_rate, channels);
        shared
            .playout
            .push_audio(CaptureTime::from_micros(capture_micros), chunk, now);
    }

    /// The sample rate and channel count `render_audio` renders at; `None`
    /// before any audio was pushed.
    pub fn audio_format(&self) -> Option<AudioFormat> {
        let shared = lock(&self.shared);
        shared.playout.audio_format().map(|format| AudioFormat {
            sample_rate: format.sample_rate,
            channels: format.channels,
        })
    }

    /// Renders `frames` frames at `audio_format()`, interleaved; `heard_at_micros`
    /// is when the first sample reaches the speaker. Returns no samples while
    /// `audio_format` is `None`.
    pub fn render_audio(&self, frames: u32, heard_at_micros: i64) -> Vec<f32> {
        let mut shared = lock(&self.shared);
        let Some(format) = shared.playout.audio_format() else {
            return Vec::new();
        };
        let mut out = vec![0.0f32; (frames as usize).saturating_mul(format.channels as usize)];
        shared
            .playout
            .render_audio(&mut out, LocalTime::from_micros(heard_at_micros));
        out
    }

    /// The device's output latency, used when the audio target is computed.
    pub fn set_output_latency(&self, latency_ms: u32) {
        let mut shared = lock(&self.shared);
        shared
            .playout
            .set_output_latency(Duration::from_millis(u64::from(latency_ms)));
    }

    /// When the frame captured at `capture_micros` should be shown.
    pub fn video_due(&self, capture_micros: i64) -> VideoDue {
        let mut shared = lock(&self.shared);
        let now = shared.local_now();
        match shared
            .playout
            .video_due(CaptureTime::from_micros(capture_micros), now)
        {
            PlayoutVideoDue::At(local) => VideoDue::At {
                local_micros: local.micros(),
            },
            PlayoutVideoDue::Late => VideoDue::Late,
            PlayoutVideoDue::WarmingUp { warm_at } => VideoDue::WarmingUp {
                warm_at_micros: warm_at.micros(),
            },
        }
    }

    /// Freezes output while paused; on resume playback goes on live.
    pub fn set_paused(&self, paused: bool) {
        let _ = self.commands.send(ActorCommand::SetPaused(paused));
    }

    /// `false` unsubscribes video while the app is in the background; audio
    /// goes on.
    pub fn set_video_enabled(&self, enabled: bool) {
        let _ = self.commands.send(ActorCommand::SetVideoEnabled(enabled));
    }

    /// Sets the height cap of rendition choice; taller renditions are not
    /// chosen.
    pub fn set_max_video_height(&self, height: Option<u32>) {
        let _ = self.commands.send(ActorCommand::SetMaxVideoHeight(height));
    }

    pub fn stats(&self) -> PlayerStats {
        let shared = lock(&self.shared);
        let stats = shared.playout.stats();
        PlayerStats {
            buffer_ms: stats.buffer.map(duration_ms),
            target_buffer_ms: duration_ms(stats.target_buffer),
            av_offset_ms: stats.av_offset.map(|micros| micros / 1_000),
            audio_breaks: stats.audio_breaks,
            concealed_ms: duration_ms(stats.concealed),
            late_video: stats.late_video,
            dropped_video: stats.dropped_video,
            shed_ms: duration_ms(stats.shed),
            received_video_kbps: shared.video_meter.kbps_at(shared.local_now_micros()),
            received_audio_kbps: shared.audio_meter.kbps_at(shared.local_now_micros()),
            undecoded_frames: shared.undecoded_frames,
        }
    }

    /// Stops the engine, unsubscribes its tracks, ends every stream and
    /// reports `Ended`.
    #[uniffi::method(async_runtime = "tokio")]
    pub async fn close(&self) {
        let (sender, receiver) = oneshot::channel();
        if self.commands.send(ActorCommand::Close(sender)).is_ok() {
            let _ = receiver.await;
        }
    }
}

impl Drop for PlayerEngine {
    fn drop(&mut self) {
        if let Some(task) = lock(&self.task).take() {
            task.abort();
        }
    }
}

fn duration_ms(duration: Duration) -> u32 {
    u32::try_from(duration.as_millis()).unwrap_or(u32::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_bitrate_falls_to_zero_once_the_bytes_stop() {
        // Arrange: 125 000 bytes within one second
        let mut meter = BitrateMeter::new(0);
        meter.add(125_000, BITRATE_INTERVAL_MICROS);

        // Act / Assert
        assert_eq!(meter.kbps_at(2 * BITRATE_INTERVAL_MICROS), 1_000.0);
        assert_eq!(meter.kbps_at(3 * BITRATE_INTERVAL_MICROS), 0.0);
    }
}
