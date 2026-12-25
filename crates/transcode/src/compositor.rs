use std::path::Path;

use anyhow::{Context, Result, anyhow, bail, ensure};
use gstreamer::{self as gst, prelude::*};
use gstreamer_app::AppSrc;
use mediapack::{AudioConfig, MediaEvent, Timestamp, VideoConfig, VideoSample};
use tokio::sync::mpsc;

use crate::pcm::MAX_TIMELINE_SECONDS;
use crate::pipeline::{
    app_source, bus_error, clock_time, end_of_stream, launch, run_feeder, video_buffer,
};

mod layout;
mod loudness;
mod speaker;

use layout::{Content, FrameSpans, Picture, Source};
pub use loudness::Loudness;
use speaker::Speakers;

/// Yields a `VideoConfig` or `AudioConfig` first, then samples whose
/// timestamps are already on the shared timeline of the composition. A later
/// config event applies to the samples after it.
pub type EventSource = Box<dyn Iterator<Item = Result<MediaEvent>> + Send>;

const INPUT_QUEUE_BYTES: u64 = 4 * 1024 * 1024;
const MAX_FRAME_DURATION: gst::ClockTime = gst::ClockTime::SECOND;
/// Browsers send a screen share's frames only when the screen changes.
const MAX_SCREEN_SHARE_FRAME_DURATION: gst::ClockTime = gst::ClockTime::from_seconds(5);
const OUTPUT_AUDIO_CAPS: &str = "audio/x-raw,format=F32LE,layout=interleaved,rate=48000,channels=2";

/// One participant. An input without video only feeds the audio mix and
/// takes no tile.
#[derive(Default)]
pub struct CompositeInput {
    pub video: Option<EventSource>,
    pub screen_share: Option<EventSource>,
    pub audio: Option<EventSource>,
    /// `Loudness::measure` of the same audio; without it the participant is
    /// never the active speaker.
    pub loudness: Option<Loudness>,
}

const WIDTH: u32 = 1280;
const HEIGHT: u32 = 720;
const FRAMERATE: u32 = 15;
const VIDEO_BITRATE_KBPS: u32 = 2_000;
const AUDIO_BITRATE_KBPS: u64 = 128;

enum Message {
    Error(anyhow::Error),
    EndOfStream,
}

/// Composites the inputs offline into one progressive MP4. Video (H.264), on
/// a black background: a screen share, or else the active speaker's video,
/// large on the left; the other videos that have a frame at each moment in a
/// strip on the right. Audio: mixed into one stereo track (AAC). Dropping the
/// compositor stops the pipeline.
///
/// A later config event may change the resolution or the codec: decodebin3
/// follows the new parameter sets or caps, and the picture rescales to its
/// tile.
pub struct Compositor {
    pipeline: gst::Pipeline,
    message_receiver: mpsc::UnboundedReceiver<Message>,
}

impl Compositor {
    /// Fails when no input carries media. Blocks while it reads each source
    /// up to its first sample; a source without samples is treated as `None`.
    /// Samples 6 hours or more into the timeline are left out.
    pub fn start(mut inputs: Vec<CompositeInput>, output: &Path) -> Result<Self> {
        for input in &mut inputs {
            for events in [&mut input.video, &mut input.screen_share, &mut input.audio] {
                *events = events
                    .take()
                    .map(|events| with_samples(within_timeline(events)))
                    .transpose()?
                    .flatten();
            }
        }
        let speakers = Speakers::detect(
            &inputs
                .iter()
                .map(|input| input.loudness.as_ref())
                .collect::<Vec<_>>(),
        );
        let mut video_sources: Vec<(Source, EventSource)> = Vec::new();
        for (owner, input) in inputs.iter_mut().enumerate() {
            let pictures = [
                (Content::Camera, input.video.take()),
                (Content::ScreenShare, input.screen_share.take()),
            ];
            for (content, events) in pictures {
                if let Some(events) = events {
                    video_sources.push((Source { owner, content }, events));
                }
            }
        }
        let audio_sources: Vec<EventSource> =
            inputs.into_iter().filter_map(|input| input.audio).collect();
        ensure!(
            !video_sources.is_empty() || !audio_sources.is_empty(),
            "no input carries media"
        );
        let pipeline = launch(
            &pipeline_description(video_sources.len(), audio_sources.len()),
            "composite",
        )?;
        pipeline
            .by_name("sink")
            .context("missing filesink")?
            .set_property(
                "location",
                output.to_str().context("output path is not UTF-8")?,
            );
        let frames: Vec<FrameSpans> = video_sources
            .iter()
            .map(|_| FrameSpans::default())
            .collect();
        if !frames.is_empty() {
            let compositor = pipeline.by_name("comp").context("missing compositor")?;
            let pictures = video_sources
                .iter()
                .zip(&frames)
                .map(|((source, _), frames)| Picture {
                    frames: frames.clone(),
                    source: *source,
                })
                .collect();
            layout::install(&compositor, pictures, speakers)?;
        }
        let (message_sender, message_receiver) = mpsc::unbounded_channel();
        forward_bus_messages(&pipeline, message_sender.clone())?;

        let last_frame_duration = gst::ClockTime::SECOND / u64::from(FRAMERATE);
        for (index, ((source, events), frames)) in video_sources.into_iter().zip(frames).enumerate()
        {
            let max_duration = match source.content {
                Content::Camera => MAX_FRAME_DURATION,
                Content::ScreenShare => MAX_SCREEN_SHARE_FRAME_DURATION,
            };
            let source = app_source(&pipeline, &format!("video{index}"))?;
            let message_sender = message_sender.clone();
            spawn_feeder(format!("video{index}"), message_sender, move || {
                feed_video(&source, events, &frames, max_duration, last_frame_duration)
            })?;
        }
        for (index, events) in audio_sources.into_iter().enumerate() {
            let source = app_source(&pipeline, &format!("audio{index}"))?;
            let message_sender = message_sender.clone();
            spawn_feeder(format!("audio{index}"), message_sender, move || {
                feed_audio(&source, events)
            })?;
        }
        pipeline
            .set_state(gst::State::Playing)
            .context("start composite pipeline")?;
        Ok(Self {
            pipeline,
            message_receiver,
        })
    }

    /// Resolves once the output file is complete, or with the first pipeline
    /// or input error.
    pub async fn finished(&mut self) -> Result<()> {
        match self.message_receiver.recv().await {
            Some(Message::EndOfStream) => {
                self.pipeline
                    .set_state(gst::State::Null)
                    .context("close composite output")?;
                Ok(())
            }
            Some(Message::Error(error)) => Err(error),
            None => bail!("composite pipeline stopped reporting"),
        }
    }
}

impl Drop for Compositor {
    fn drop(&mut self) {
        let _ = self.pipeline.set_state(gst::State::Null);
    }
}

fn pipeline_description(video_count: usize, audio_count: usize) -> String {
    let source = source_properties();
    let mut description = String::from("mp4mux name=mux faststart=true ! filesink name=sink ");
    if video_count > 0 {
        description.push_str("compositor name=comp background=black ");
        for index in 0..video_count {
            description.push_str(&format!("sink_{index}::sizing-policy=keep-aspect-ratio "));
        }
        description.push_str(&format!(
            "! video/x-raw,format=I420,width={},height={},framerate={}/1 ! \
             x264enc speed-preset=veryfast bitrate={VIDEO_BITRATE_KBPS} ! h264parse ! queue ! mux. ",
            WIDTH, HEIGHT, FRAMERATE
        ));
        for index in 0..video_count {
            description.push_str(&format!(
                "appsrc name=video{index} {source} ! decodebin3 ! videoconvert ! comp.sink_{index} "
            ));
        }
    }
    if audio_count > 0 {
        description.push_str(&format!(
            "audiomixer name=mix ! {OUTPUT_AUDIO_CAPS} ! audioconvert ! audioresample ! \
             avenc_aac bitrate={} ! aacparse ! queue ! mux. ",
            AUDIO_BITRATE_KBPS * 1_000
        ));
        for index in 0..audio_count {
            description.push_str(&format!(
                "appsrc name=audio{index} {source} ! decodebin3 ! audioconvert ! audioresample ! mix. "
            ));
        }
    }
    description
}

/// `events` without the samples past the timeline limit: the compositor and
/// the loudness meter hold the whole timeline up to the latest sample.
fn within_timeline(events: EventSource) -> EventSource {
    let within = |pts: Timestamp| pts.millis() < MAX_TIMELINE_SECONDS * 1000;
    Box::new(events.filter(move |event| match event {
        Ok(MediaEvent::Video(sample)) => within(sample.pts) && within(sample.dts),
        Ok(MediaEvent::Audio(sample)) => within(sample.pts),
        _ => true,
    }))
}

/// `None` when `events` ends without a sample: decodebin3 exposes no pad for
/// a stream that carries no data, so the end of such a source would never
/// reach the compositor, the mixer or a sink.
pub(crate) fn with_samples(mut events: EventSource) -> Result<Option<EventSource>> {
    let mut read = Vec::new();
    while let Some(event) = events.next() {
        let event = event?;
        let is_sample = matches!(event, MediaEvent::Video(_) | MediaEvent::Audio(_));
        read.push(event);
        if is_sample {
            return Ok(Some(Box::new(read.into_iter().map(Ok).chain(events))));
        }
    }
    Ok(None)
}

pub(crate) fn source_properties() -> String {
    format!("format=time block=true max-bytes={INPUT_QUEUE_BYTES}")
}

/// Each source gets its own thread: compositor and audiomixer wait for a
/// buffer on every pad, so one thread interleaving two sources blocks on the
/// first full queue while the mixer waits for the other.
fn spawn_feeder(
    name: String,
    message_sender: mpsc::UnboundedSender<Message>,
    feed: impl FnOnce() -> Result<()> + Send + 'static,
) -> Result<()> {
    std::thread::Builder::new()
        .name(format!("composite-{name}"))
        .spawn(move || {
            if let Err(error) = run_feeder(feed) {
                let _ = message_sender.send(Message::Error(error.context(format!("feed {name}"))));
            }
        })
        .context("spawn composite feeder")?;
    Ok(())
}

fn feed_video(
    source: &AppSrc,
    events: EventSource,
    frames: &FrameSpans,
    max_duration: gst::ClockTime,
    last_frame_duration: gst::ClockTime,
) -> Result<()> {
    let mut held: Option<VideoSample> = None;
    let mut next_caps = None;
    for event in events {
        match event? {
            MediaEvent::VideoConfig(config) => next_caps = Some(video_caps(&config)),
            MediaEvent::Video(sample) => {
                if let Some(previous) = held.take() {
                    let duration = gst::ClockTime::from_useconds(
                        sample
                            .dts
                            .saturating_sub(previous.dts)
                            .micros()
                            .min(max_duration.useconds()),
                    );
                    push_frame(source, frames, &previous, duration)?;
                }
                if let Some(caps) = next_caps.take() {
                    source.set_caps(Some(&caps));
                }
                ensure!(source.caps().is_some(), "video sample before a VideoConfig");
                held = Some(sample);
            }
            MediaEvent::Streams(_) => {}
            MediaEvent::AudioConfig(_) | MediaEvent::Audio(_) => bail!("audio on a video source"),
        }
    }
    if let Some(last) = held {
        push_frame(source, frames, &last, last_frame_duration)?;
    }
    end_of_stream(source)
}

fn push_frame(
    source: &AppSrc,
    frames: &FrameSpans,
    sample: &VideoSample,
    duration: gst::ClockTime,
) -> Result<()> {
    let pts = clock_time(sample.pts)?;
    frames.record(pts, pts + duration);
    push(source, video_buffer(sample, Some(duration))?)
}

pub(crate) fn feed_audio(source: &AppSrc, events: EventSource) -> Result<()> {
    for event in events {
        match event? {
            MediaEvent::AudioConfig(config) => source.set_caps(Some(&audio_caps(&config))),
            MediaEvent::Audio(sample) => {
                ensure!(
                    source.caps().is_some(),
                    "audio sample before an AudioConfig"
                );
                let mut buffer = gst::Buffer::from_slice(sample.data);
                buffer
                    .get_mut()
                    .ok_or_else(|| anyhow!("fresh buffer is shared"))?
                    .set_pts(clock_time(sample.pts)?);
                push(source, buffer)?;
            }
            MediaEvent::Streams(_) => {}
            MediaEvent::VideoConfig(_) | MediaEvent::Video(_) => bail!("video on an audio source"),
        }
    }
    end_of_stream(source)
}

pub(crate) fn push(source: &AppSrc, buffer: gst::Buffer) -> Result<()> {
    source
        .push_buffer(buffer)
        .map(|_| ())
        .map_err(|error| anyhow!("push sample into pipeline: {error:?}"))
}

pub(crate) fn video_caps(config: &VideoConfig) -> gst::Caps {
    match config {
        VideoConfig::Avc(_) => gst::Caps::builder("video/x-h264")
            .field("stream-format", "byte-stream")
            .field("alignment", "au")
            .build(),
        VideoConfig::Hevc(_) => gst::Caps::builder("video/x-h265")
            .field("stream-format", "byte-stream")
            .field("alignment", "au")
            .build(),
        VideoConfig::Vp8(_) => gst::Caps::new_empty_simple("video/x-vp8"),
        VideoConfig::Vp9(_) => gst::Caps::new_empty_simple("video/x-vp9"),
        VideoConfig::Av1(_) => gst::Caps::builder("video/x-av1")
            .field("stream-format", "obu-stream")
            .field("alignment", "tu")
            .build(),
    }
}

fn audio_caps(config: &AudioConfig) -> gst::Caps {
    let caps = match config {
        AudioConfig::Aac(config) => gst::Caps::builder("audio/mpeg")
            .field("mpegversion", 4i32)
            .field("stream-format", "raw")
            .field("codec_data", gst::Buffer::from_slice(config.to_bytes())),
        AudioConfig::Opus { .. } => {
            gst::Caps::builder("audio/x-opus").field("channel-mapping-family", 0i32)
        }
        AudioConfig::Pcma { .. } => gst::Caps::builder("audio/x-alaw"),
        AudioConfig::Mp3 { .. } => gst::Caps::builder("audio/mpeg")
            .field("mpegversion", 1i32)
            .field("layer", 3i32),
    };
    caps.field("rate", config.sample_rate() as i32)
        .field("channels", i32::from(config.channels()))
        .build()
}

fn forward_bus_messages(
    pipeline: &gst::Pipeline,
    message_sender: mpsc::UnboundedSender<Message>,
) -> Result<()> {
    let bus = pipeline.bus().context("composite pipeline has no bus")?;
    bus.set_sync_handler(move |_, message| {
        match message.view() {
            gst::MessageView::Error(error) => {
                let _ = message_sender.send(Message::Error(bus_error("composite", error)));
            }
            gst::MessageView::Eos(_) => {
                let _ = message_sender.send(Message::EndOfStream);
            }
            _ => {}
        }
        gst::BusSyncReply::Drop
    });
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use mediapack::{Timestamp, loc::VideoCodec, mp4::Mp4Index};

    use super::*;
    use crate::test_support::{
        FIXTURE_AV1_IVF, FIXTURE_VP8_IVF, FIXTURE_VP9_IVF, audio_events, decode_in_software,
        fixture_events, fixture_video_samples, hevc_events, ivf_events, shifted, source,
        transcode_54p,
    };

    const TIMEOUT: Duration = Duration::from_secs(60);

    fn video_events() -> Vec<MediaEvent> {
        fixture_events()
            .into_iter()
            .filter(|event| matches!(event, MediaEvent::VideoConfig(_) | MediaEvent::Video(_)))
            .collect()
    }

    fn video_end(events: &[MediaEvent]) -> Timestamp {
        let last = events
            .iter()
            .filter_map(|event| match event {
                MediaEvent::Video(sample) => Some(sample.pts),
                _ => None,
            })
            .max()
            .unwrap();
        last.saturating_add(Timestamp::from_micros(1_000_000 / u64::from(FRAMERATE)))
    }

    async fn composite(inputs: Vec<CompositeInput>, name: &str) -> Mp4Index {
        let output = output_path(name);
        let mut compositor = Compositor::start(inputs, &output).unwrap();
        tokio::time::timeout(TIMEOUT, compositor.finished())
            .await
            .expect("compositor did not finish")
            .unwrap();
        let index = read_index(&output);
        std::fs::remove_file(output).unwrap();
        index
    }

    fn read_index(path: &Path) -> Mp4Index {
        let file = std::fs::read(path).unwrap();
        let mut position = 0;
        while position + 8 <= file.len() {
            let size =
                u32::from_be_bytes(file[position..position + 4].try_into().unwrap()) as usize;
            if &file[position + 4..position + 8] == b"moov" {
                return Mp4Index::parse(&file[position..position + size], file.len() as u64)
                    .unwrap();
            }
            position += size;
        }
        panic!("{} has no moov", path.display());
    }

    fn output_path(name: &str) -> std::path::PathBuf {
        std::env::temp_dir().join(format!(
            "transcode-compositor-{}-{name}.mp4",
            std::process::id()
        ))
    }

    fn assert_duration(index: &Mp4Index, expected: Timestamp) {
        let duration = index.duration().micros() as i64;
        let expected = expected.micros() as i64;
        assert!(
            (duration - expected).abs() < 150_000,
            "duration {duration} µs, expected about {expected} µs"
        );
    }

    fn assert_output_size(index: &Mp4Index) {
        let sps = index
            .video
            .as_ref()
            .unwrap()
            .sequence_parameter_set()
            .unwrap();
        assert_eq!((sps.width, sps.height), (WIDTH, HEIGHT));
    }

    #[tokio::test]
    async fn composites_two_participants_into_one_mp4() {
        // Arrange: the second participant joins 2 s later; both speak
        decode_in_software();
        let shift = Timestamp::from_millis(2_000);
        let later_video = shifted(video_events(), shift);
        let expected_end = video_end(&later_video);
        let loudness = |shift| {
            Some(Loudness::measure(source(shifted(audio_events(), shift)).unwrap()).unwrap())
        };
        let inputs = vec![
            CompositeInput {
                video: source(video_events()),
                audio: source(audio_events()),
                loudness: loudness(Timestamp::default()),
                ..Default::default()
            },
            CompositeInput {
                video: source(later_video),
                audio: source(shifted(audio_events(), shift)),
                loudness: loudness(shift),
                ..Default::default()
            },
        ];

        // Act
        let index = composite(inputs, "two").await;

        // Assert
        assert_output_size(&index);
        assert!(matches!(index.audio, Some(AudioConfig::Aac(_))));
        assert_duration(&index, expected_end);
    }

    #[tokio::test]
    async fn finishes_across_a_gap_in_the_video() {
        // Arrange: the camera is off for 3 s between two runs of the fixture
        decode_in_software();
        let first = video_events();
        let shift = video_end(&first).saturating_add(Timestamp::from_millis(3_000));
        let second = shifted(
            video_events(),
            shift.saturating_sub(Timestamp::from_micros(1_421_333)),
        );
        let expected_end = video_end(&second);
        let events = first.into_iter().chain(second).collect();
        let inputs = vec![CompositeInput {
            video: source(events),
            ..Default::default()
        }];

        // Act
        let index = composite(inputs, "gap").await;

        // Assert
        assert!(index.audio.is_none());
        assert_duration(&index, expected_end);
    }

    #[tokio::test]
    async fn a_source_failing_midway_fails_the_composition() {
        // Arrange: one participant's source fails after its first frame
        decode_in_software();
        let mut events = video_events();
        let first_frame = events
            .iter()
            .position(|event| matches!(event, MediaEvent::Video(_)))
            .unwrap();
        events.truncate(first_frame + 1);
        let failing: EventSource = Box::new(
            events
                .into_iter()
                .map(Ok)
                .chain(std::iter::once(Err(anyhow!("broken file")))),
        );
        let inputs = vec![CompositeInput {
            video: Some(failing),
            ..Default::default()
        }];

        // Act
        let output = output_path("failing-source");
        let mut compositor = Compositor::start(inputs, &output).unwrap();
        let result = tokio::time::timeout(Duration::from_secs(10), compositor.finished())
            .await
            .expect("compositor did not finish");

        // Assert: the feeder error reaches the compositor
        assert!(result.is_err());
        let _ = std::fs::remove_file(output);
    }

    #[tokio::test]
    async fn composites_a_screen_share_beside_the_cameras() {
        // Arrange: the first participant shares the screen from 1 s on
        decode_in_software();
        let share = shifted(video_events(), Timestamp::from_millis(1_000));
        let expected_end = video_end(&share);
        let inputs = vec![
            CompositeInput {
                video: source(video_events()),
                screen_share: source(share),
                ..Default::default()
            },
            CompositeInput {
                video: source(video_events()),
                ..Default::default()
            },
        ];

        // Act
        let index = composite(inputs, "share").await;

        // Assert
        assert_duration(&index, expected_end);
    }

    #[tokio::test]
    async fn mixes_an_audio_only_participant() {
        // Arrange
        decode_in_software();
        let inputs = vec![
            CompositeInput {
                audio: source(audio_events()),
                ..Default::default()
            },
            CompositeInput {
                video: source(video_events()),
                ..Default::default()
            },
        ];

        // Act
        let index = composite(inputs, "audio-only").await;

        // Assert
        assert_output_size(&index);
        assert!(matches!(index.audio, Some(AudioConfig::Aac(_))));
    }

    #[tokio::test]
    async fn composites_a_room_where_nobody_has_video() {
        // Arrange: both participants keep the camera off; the second speaks 2 s later
        decode_in_software();
        let shift = Timestamp::from_millis(2_000);
        let loudness = |shift| {
            Some(Loudness::measure(source(shifted(audio_events(), shift)).unwrap()).unwrap())
        };
        let inputs = vec![
            CompositeInput {
                audio: source(audio_events()),
                loudness: loudness(Timestamp::default()),
                ..Default::default()
            },
            CompositeInput {
                audio: source(shifted(audio_events(), shift)),
                loudness: loudness(shift),
                ..Default::default()
            },
        ];

        // Act
        let index = composite(inputs, "nobody-has-video").await;

        // Assert: an audio-only file
        assert!(index.video.is_none());
        assert!(matches!(index.audio, Some(AudioConfig::Aac(_))));
    }

    #[tokio::test]
    async fn decodes_vp8_vp9_av1_and_h265_inputs() {
        // Arrange: VideoToolbox cannot open an H.265 picture as small as the fixture's
        decode_in_software();
        let vp8 = ivf_events(VideoCodec::Vp8, FIXTURE_VP8_IVF);
        let vp9 = ivf_events(VideoCodec::Vp9, FIXTURE_VP9_IVF);
        let av1 = ivf_events(VideoCodec::Av1, FIXTURE_AV1_IVF);
        let inputs = [vp8, vp9, av1, hevc_events()]
            .into_iter()
            .map(|events| CompositeInput {
                video: source(events),
                ..Default::default()
            })
            .collect();

        // Act
        let index = composite(inputs, "codecs").await;

        // Assert
        assert_output_size(&index);
    }

    #[tokio::test]
    async fn follows_a_resolution_change_within_one_input() {
        // Arrange: the fixture at 160x90, then the same pictures re-encoded at 96x54
        decode_in_software();
        let first = video_events();
        let smaller = transcode_54p(&fixture_video_samples())
            .await
            .into_iter()
            .map(|output| output.event)
            .collect();
        let smaller = shifted(
            smaller,
            video_end(&first).saturating_sub(Timestamp::from_micros(1_421_333)),
        );
        let expected_end = video_end(&smaller);
        let inputs = vec![CompositeInput {
            video: source(first.into_iter().chain(smaller).collect()),
            ..Default::default()
        }];

        // Act
        let index = composite(inputs, "resize").await;

        // Assert
        assert_duration(&index, expected_end);
    }

    fn config_only(events: Vec<MediaEvent>) -> Vec<MediaEvent> {
        events
            .into_iter()
            .filter(|event| {
                matches!(
                    event,
                    MediaEvent::VideoConfig(_) | MediaEvent::AudioConfig(_)
                )
            })
            .collect()
    }

    #[tokio::test]
    async fn finishes_with_sources_that_hold_no_samples() {
        // Arrange: one participant's audio and another's camera never received a sample
        decode_in_software();
        let inputs = vec![
            CompositeInput {
                video: source(video_events()),
                audio: source(config_only(audio_events())),
                ..Default::default()
            },
            CompositeInput {
                video: source(config_only(video_events())),
                audio: source(audio_events()),
                ..Default::default()
            },
        ];

        // Act
        let index = composite(inputs, "no-samples").await;

        // Assert
        assert!(index.video.is_some());
        assert!(matches!(index.audio, Some(AudioConfig::Aac(_))));
    }

    #[test]
    fn samples_beyond_the_timeline_limit_are_left_out() {
        // Arrange: media placed 56 years into the timeline
        let shift = Timestamp::from_millis(56 * 365 * 24 * 60 * 60 * 1000);
        let inputs = vec![CompositeInput {
            video: source(shifted(video_events(), shift)),
            screen_share: source(shifted(video_events(), shift)),
            audio: source(shifted(audio_events(), shift)),
            loudness: None,
        }];

        // Act
        let started = Compositor::start(inputs, &output_path("beyond-limit"));

        // Assert
        assert!(started.is_err());
    }

    #[test]
    fn rejects_inputs_without_media() {
        // Arrange
        let inputs = vec![CompositeInput::default()];

        // Act / Assert
        assert!(Compositor::start(inputs, &output_path("empty")).is_err());
    }
}
