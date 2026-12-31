use std::sync::{Arc, LazyLock, Mutex};

use anyhow::{Context, Result, anyhow};
use broadcast::{Broadcast, BroadcastWriter, SourceTracks};
use bytes::Bytes;
use gstreamer as gst;
use gstreamer::{glib, prelude::*, subclass::prelude::*};
use mediapack::{AudioConfig, AudioSample, MediaEvent, Timestamp};
use moqt::{CertificateVerification, ClientConfig, client::Session};
use tokio::runtime::Runtime;

use crate::media_input::{VideoInput, audio_config};

const VIDEO_PAD: &str = "video";
const AUDIO_PAD: &str = "audio";

#[derive(Default)]
struct Settings {
    relay_url: Option<String>,
    namespace: Option<String>,
    auth_token: Option<String>,
    insecure_skip_tls_verify: bool,
}

impl Settings {
    fn namespace(&self) -> Result<Vec<String>> {
        let namespace: Vec<String> = self
            .namespace
            .as_deref()
            .context("the namespace property is required")?
            .split('/')
            .filter(|part| !part.is_empty())
            .map(str::to_owned)
            .collect();
        if namespace.is_empty() {
            return Err(anyhow!("the namespace property must not be empty"));
        }
        Ok(namespace)
    }

    /// The relay URL and the config the session connects to it with.
    fn relay(&self) -> Result<(String, ClientConfig)> {
        let url = self
            .relay_url
            .clone()
            .context("the relay-url property is required")?;
        let config = ClientConfig {
            certificate_verification: CertificateVerification::native_roots_or_disabled(
                !self.insecure_skip_tls_verify,
            ),
            authorization_token: self.auth_token.clone().map(Into::into),
            implementation: concat!(env!("CARGO_PKG_NAME"), "/", env!("CARGO_PKG_VERSION"))
                .to_string(),
            ..ClientConfig::default()
        };
        Ok((url, config))
    }
}

struct Started {
    writer: BroadcastWriter,
    runtime: Runtime,
    video: VideoInput,
}

#[derive(Default)]
struct Pads {
    video: Option<gst::Pad>,
    audio: Option<gst::Pad>,
    ended: Vec<String>,
}

impl Pads {
    fn slot(&mut self, name: &str) -> Option<&mut Option<gst::Pad>> {
        match name {
            VIDEO_PAD => Some(&mut self.video),
            AUDIO_PAD => Some(&mut self.audio),
            _ => None,
        }
    }

    fn all_ended(&self) -> bool {
        [&self.video, &self.audio]
            .into_iter()
            .flatten()
            .all(|pad| self.ended.iter().any(|name| *name == pad.name()))
    }
}

#[derive(Default)]
pub struct MoqtSink {
    settings: Mutex<Settings>,
    started: Mutex<Option<Started>>,
    pads: Mutex<Pads>,
}

#[glib::object_subclass]
impl ObjectSubclass for MoqtSink {
    const NAME: &'static str = "GstMoqtSink";
    type Type = super::MoqtSink;
    type ParentType = gst::Element;
}

impl ObjectImpl for MoqtSink {
    fn properties() -> &'static [glib::ParamSpec] {
        static PROPERTIES: LazyLock<Vec<glib::ParamSpec>> = LazyLock::new(|| {
            vec![
                glib::ParamSpecString::builder("relay-url")
                    .nick("Relay URL")
                    .blurb("MoQT relay URL: moqt://host:port for QUIC or https://host:port for WebTransport")
                    .mutable_ready()
                    .build(),
                glib::ParamSpecString::builder("namespace")
                    .nick("Track namespace")
                    .blurb("Slash-separated MoQT track namespace to publish under, e.g. anon/live/test")
                    .mutable_ready()
                    .build(),
                glib::ParamSpecString::builder("auth-token")
                    .nick("Authorization token")
                    .blurb("JWT presented to the relay in CLIENT_SETUP")
                    .mutable_ready()
                    .build(),
                glib::ParamSpecBoolean::builder("insecure-skip-tls-verify")
                    .nick("Skip TLS verification")
                    .blurb("Skip TLS certificate verification of the relay (INSECURE, local development only)")
                    .mutable_ready()
                    .build(),
            ]
        });
        PROPERTIES.as_ref()
    }

    fn set_property(&self, _id: usize, value: &glib::Value, pspec: &glib::ParamSpec) {
        let mut settings = self.settings.lock().expect("settings lock");
        let checked = "type checked upstream";
        match pspec.name() {
            "relay-url" => settings.relay_url = value.get().expect(checked),
            "namespace" => settings.namespace = value.get().expect(checked),
            "auth-token" => settings.auth_token = value.get().expect(checked),
            "insecure-skip-tls-verify" => {
                settings.insecure_skip_tls_verify = value.get().expect(checked)
            }
            _ => unreachable!("property {} is not declared", pspec.name()),
        }
    }

    fn property(&self, _id: usize, pspec: &glib::ParamSpec) -> glib::Value {
        let settings = self.settings.lock().expect("settings lock");
        match pspec.name() {
            "relay-url" => settings.relay_url.to_value(),
            "namespace" => settings.namespace.to_value(),
            "auth-token" => settings.auth_token.to_value(),
            "insecure-skip-tls-verify" => settings.insecure_skip_tls_verify.to_value(),
            _ => unreachable!("property {} is not declared", pspec.name()),
        }
    }

    fn constructed(&self) {
        self.parent_constructed();
        self.obj().set_element_flags(gst::ElementFlags::SINK);
    }
}

impl GstObjectImpl for MoqtSink {}

impl ElementImpl for MoqtSink {
    fn metadata() -> Option<&'static gst::subclass::ElementMetadata> {
        static METADATA: LazyLock<gst::subclass::ElementMetadata> = LazyLock::new(|| {
            gst::subclass::ElementMetadata::new(
                "MoQT sink",
                "Sink/Network",
                "Publishes H.264 video and AAC or Opus audio into a MoQT relay as LOC and CMAF tracks",
                "NTT Communications",
            )
        });
        Some(&METADATA)
    }

    fn pad_templates() -> &'static [gst::PadTemplate] {
        static TEMPLATES: LazyLock<Vec<gst::PadTemplate>> = LazyLock::new(|| {
            let video = gst::Caps::builder("video/x-h264")
                .field("stream-format", "byte-stream")
                .field("alignment", "au")
                .build();
            let audio = gst::Caps::builder_full()
                .structure(
                    gst::Structure::builder("audio/mpeg")
                        .field("mpegversion", 4i32)
                        .field("stream-format", "raw")
                        .build(),
                )
                .structure(
                    gst::Structure::builder("audio/x-opus")
                        .field("channel-mapping-family", 0i32)
                        .build(),
                )
                .build();
            vec![
                gst::PadTemplate::new(
                    VIDEO_PAD,
                    gst::PadDirection::Sink,
                    gst::PadPresence::Request,
                    &video,
                )
                .expect("static video pad template"),
                gst::PadTemplate::new(
                    AUDIO_PAD,
                    gst::PadDirection::Sink,
                    gst::PadPresence::Request,
                    &audio,
                )
                .expect("static audio pad template"),
            ]
        });
        TEMPLATES.as_ref()
    }

    fn request_new_pad(
        &self,
        templ: &gst::PadTemplate,
        _name: Option<&str>,
        _caps: Option<&gst::Caps>,
    ) -> Option<gst::Pad> {
        let mut pads = self.pads.lock().expect("pads lock");
        let slot = pads.slot(templ.name_template())?;
        if slot.is_some() {
            return None;
        }
        let pad = gst::Pad::builder_from_template(templ)
            .chain_function(|pad, parent, buffer| {
                MoqtSink::catch_panic_pad_function(
                    parent,
                    || Err(gst::FlowError::Error),
                    |sink| sink.sink_chain(pad, buffer),
                )
            })
            .event_function(|pad, parent, event| {
                MoqtSink::catch_panic_pad_function(
                    parent,
                    || false,
                    |sink| sink.sink_event(pad, event),
                )
            })
            .build();
        if self.obj().current_state() > gst::State::Ready {
            let _ = pad.set_active(true);
        }
        self.obj().add_pad(&pad).ok()?;
        *slot = Some(pad.clone());
        Some(pad)
    }

    fn release_pad(&self, pad: &gst::Pad) {
        {
            let mut pads = self.pads.lock().expect("pads lock");
            if let Some(slot) = pads.slot(&pad.name()) {
                *slot = None;
            }
        }
        let _ = pad.set_active(false);
        let _ = self.obj().remove_pad(pad);
    }

    fn change_state(
        &self,
        transition: gst::StateChange,
    ) -> Result<gst::StateChangeSuccess, gst::StateChangeError> {
        if transition == gst::StateChange::ReadyToPaused {
            let config = {
                let settings = self.settings.lock().expect("settings lock");
                settings
                    .relay()
                    .and_then(|relay| Ok((relay, settings.namespace()?)))
            };
            let (relay, namespace) = config.map_err(|err| {
                gst::element_imp_error!(self, gst::ResourceError::Settings, ["{err:#}"]);
                gst::StateChangeError
            })?;
            self.start(relay, namespace).map_err(|err| {
                gst::element_imp_error!(self, gst::ResourceError::OpenWrite, ["{err:#}"]);
                gst::StateChangeError
            })?;
        }
        let success = self.parent_change_state(transition)?;
        match transition {
            gst::StateChange::ReadyToPaused | gst::StateChange::PlayingToPaused => {
                Ok(gst::StateChangeSuccess::NoPreroll)
            }
            gst::StateChange::PausedToReady => {
                self.stop();
                Ok(success)
            }
            _ => Ok(success),
        }
    }
}

impl MoqtSink {
    fn start(&self, (url, config): (String, ClientConfig), namespace: Vec<String>) -> Result<()> {
        let runtime = Runtime::new().context("start the tokio runtime")?;
        let writer = runtime.block_on(async {
            let session = Arc::new(
                Session::connect(&url, &config)
                    .await
                    .context("connect to the relay")?,
            );
            let broadcast = Broadcast::new(&session, namespace);
            broadcast
                .announce()
                .await
                .context("publish the namespace")?;
            tracing::info!(track_namespace = %broadcast.namespace().join("/"), "moqtsink connected");
            anyhow::Ok(BroadcastWriter::run(broadcast, SourceTracks::default()))
        })?;
        *self.started.lock().expect("started lock") = Some(Started {
            writer,
            runtime,
            video: VideoInput::default(),
        });
        Ok(())
    }

    fn stop(&self) {
        if let Some(started) = self.started.lock().expect("started lock").take() {
            started
                .runtime
                .block_on(started.writer.broadcast().session().close());
        }
        self.pads.lock().expect("pads lock").ended.clear();
    }

    fn sink_chain(
        &self,
        pad: &gst::Pad,
        buffer: gst::Buffer,
    ) -> Result<gst::FlowSuccess, gst::FlowError> {
        let Some(pts) = buffer.pts().and_then(|pts| running_time(pad, pts)) else {
            tracing::warn!(pad = %pad.name(), "buffer without a running time dropped");
            return Ok(gst::FlowSuccess::Ok);
        };
        let dts = buffer
            .dts()
            .and_then(|dts| running_time(pad, dts))
            .unwrap_or(pts);
        let map = buffer.map_readable().map_err(|_| gst::FlowError::Error)?;
        let mut started = self.started.lock().expect("started lock");
        let Some(started) = started.as_mut() else {
            return Err(gst::FlowError::Flushing);
        };
        let events = match pad.name().as_str() {
            VIDEO_PAD => started
                .video
                .push(map.as_slice(), pts, dts)
                .map_err(|err| self.stream_error(err))?,
            _ => vec![MediaEvent::Audio(AudioSample {
                data: Bytes::copy_from_slice(map.as_slice()),
                pts,
                audio_level: None,
            })],
        };
        for event in events {
            started
                .writer
                .push(event)
                .map_err(|err| self.stream_error(err))?;
        }
        Ok(gst::FlowSuccess::Ok)
    }

    fn sink_event(&self, pad: &gst::Pad, event: gst::Event) -> bool {
        match event.view() {
            gst::EventView::Caps(caps) if pad.name() == AUDIO_PAD => {
                let published = audio_caps_config(caps.caps())
                    .map_err(|err| self.report_error(gst::StreamError::Format, err))
                    .and_then(|event| {
                        self.publish(event)
                            .map_err(|err| self.report_error(gst::StreamError::Failed, err))
                    });
                return published.is_ok();
            }
            gst::EventView::Eos(_) => {
                let all_ended = {
                    let mut pads = self.pads.lock().expect("pads lock");
                    pads.ended.push(pad.name().to_string());
                    pads.all_ended()
                };
                if all_ended {
                    tracing::info!("all pads reached end of stream");
                    let _ = self
                        .obj()
                        .post_message(gst::message::Eos::builder().src(&*self.obj()).build());
                }
                return true;
            }
            _ => {}
        }
        gst::Pad::event_default(pad, Some(&*self.obj()), event)
    }

    fn publish(&self, event: MediaEvent) -> Result<()> {
        let mut started = self.started.lock().expect("started lock");
        let started = started
            .as_mut()
            .context("audio caps received before the sink started")?;
        started.writer.push(event).map(drop)
    }

    fn stream_error(&self, err: anyhow::Error) -> gst::FlowError {
        self.report_error(gst::StreamError::Failed, err);
        gst::FlowError::Error
    }

    fn report_error(&self, error: gst::StreamError, err: anyhow::Error) {
        gst::element_imp_error!(self, error, ["{err:#}"]);
    }
}

fn audio_caps_config(caps: &gst::CapsRef) -> Result<MediaEvent> {
    let structure = caps.structure(0).context("audio caps are empty")?;
    if structure.name() == "audio/x-opus" {
        let sample_rate = structure
            .get::<i32>("rate")
            .context("Opus caps carry no rate")?;
        let sample_rate = u32::try_from(sample_rate).context("Opus rate is out of range")?;
        let channels = structure
            .get::<i32>("channels")
            .context("Opus caps carry no channels")?;
        let channels = u8::try_from(channels).context("Opus channels are out of range")?;
        return Ok(MediaEvent::AudioConfig(AudioConfig::Opus {
            sample_rate,
            channels,
        }));
    }
    let codec_data = structure
        .get::<gst::Buffer>("codec_data")
        .ok()
        .context("audio caps carry no codec_data (AudioSpecificConfig)")?;
    let codec_data = codec_data
        .map_readable()
        .map_err(|_| anyhow!("map codec_data"))?;
    audio_config(codec_data.as_slice())
}

/// Encoders such as x264enc shift their output timestamps and move the segment
/// start by the same amount, so only the running time puts the video and audio
/// pads on one clock.
fn running_time(pad: &gst::Pad, timestamp: gst::ClockTime) -> Option<Timestamp> {
    let segment = pad.sticky_event::<gst::event::Segment>(0)?;
    let running_time = segment
        .segment()
        .downcast_ref::<gst::ClockTime>()?
        .to_running_time(timestamp)?;
    Some(Timestamp::from_micros(running_time.useconds()))
}

#[cfg(test)]
mod tests {
    use std::sync::Once;

    use super::*;

    fn init_gst() {
        static REGISTER: Once = Once::new();
        REGISTER.call_once(|| {
            gst::init().expect("initialize GStreamer");
            crate::plugin_register_static().expect("register the moqt plugin");
        });
    }

    struct TestSink {
        element: gst::Element,
        bus: gst::Bus,
    }

    impl TestSink {
        fn new() -> Self {
            init_gst();
            let element = gst::ElementFactory::make("moqtsink")
                .build()
                .expect("make moqtsink");
            let bus = gst::Bus::new();
            element.set_bus(Some(&bus));
            Self { element, bus }
        }

        fn with_properties(properties: &[(&str, &str)]) -> Self {
            let sink = Self::new();
            for &(name, value) in properties {
                sink.element.set_property(name, value);
            }
            sink
        }

        fn start(&self) -> Result<gst::StateChangeSuccess, gst::StateChangeError> {
            self.element.set_state(gst::State::Paused)
        }

        fn started_pad(&self, name: &str) -> gst::Pad {
            let pad = self.element.request_pad_simple(name).expect("request pad");
            pad.set_active(true).expect("activate pad");
            pad.send_event(gst::event::StreamStart::new(name));
            pad
        }

        fn errors(&self) -> Vec<glib::Error> {
            self.bus
                .iter()
                .filter_map(|message| match message.view() {
                    gst::MessageView::Error(error) => Some(error.error()),
                    _ => None,
                })
                .collect()
        }

        fn eos_posted(&self) -> bool {
            self.bus.pop_filtered(&[gst::MessageType::Eos]).is_some()
        }
    }

    impl Drop for TestSink {
        fn drop(&mut self) {
            let _ = self.element.set_state(gst::State::Null);
        }
    }

    fn h264_caps(stream_format: &str) -> gst::Caps {
        gst::Caps::builder("video/x-h264")
            .field("stream-format", stream_format)
            .field("alignment", "au")
            .build()
    }

    fn aac_caps(stream_format: &str) -> gst::Caps {
        gst::Caps::builder("audio/mpeg")
            .field("mpegversion", 4i32)
            .field("stream-format", stream_format)
            .build()
    }

    fn opus_caps(family: i32) -> gst::Caps {
        gst::Caps::builder("audio/x-opus")
            .field("channel-mapping-family", family)
            .field("rate", 48_000i32)
            .field("channels", 2i32)
            .build()
    }

    fn is_only_error(errors: &[glib::Error], expected: impl glib::error::ErrorDomain) -> bool {
        matches!(errors, [error] if error.matches(expected))
    }

    #[test]
    fn video_and_audio_pads_can_be_requested_together() {
        // Arrange
        let sink = TestSink::new();

        // Act
        let video = sink.element.request_pad_simple(VIDEO_PAD);
        let audio = sink.element.request_pad_simple(AUDIO_PAD);

        // Assert: exact names let `moqt.video` link
        assert_eq!(video.map(|pad| pad.name()).as_deref(), Some(VIDEO_PAD));
        assert_eq!(audio.map(|pad| pad.name()).as_deref(), Some(AUDIO_PAD));
    }

    #[test]
    fn a_second_request_for_a_taken_pad_is_refused() {
        // Arrange
        let sink = TestSink::new();
        let _video = sink.element.request_pad_simple(VIDEO_PAD).unwrap();
        let template = sink.element.pad_template(VIDEO_PAD).unwrap();

        // Act: as linking to `moqt.` without a pad name does
        let second = sink.element.request_pad(&template, None, None);

        // Assert
        assert!(second.is_none());
    }

    #[test]
    fn a_released_pad_can_be_requested_again() {
        // Arrange
        let sink = TestSink::new();
        let video = sink.element.request_pad_simple(VIDEO_PAD).unwrap();
        sink.element.release_request_pad(&video);

        // Act
        let again = sink.element.request_pad_simple(VIDEO_PAD);

        // Assert
        assert!(again.is_some());
    }

    #[test]
    fn the_video_pad_accepts_only_h264_byte_stream() {
        // Arrange
        let sink = TestSink::new();
        let video = sink.element.request_pad_simple(VIDEO_PAD).unwrap();

        // Act / Assert
        assert!(video.query_accept_caps(&h264_caps("byte-stream")));
        assert!(!video.query_accept_caps(&h264_caps("avc")));
    }

    #[test]
    fn the_audio_pad_accepts_only_raw_aac_and_family_0_opus() {
        // Arrange
        let sink = TestSink::new();
        let audio = sink.element.request_pad_simple(AUDIO_PAD).unwrap();

        // Act / Assert
        assert!(audio.query_accept_caps(&aac_caps("raw")));
        assert!(!audio.query_accept_caps(&aac_caps("adts")));
        assert!(audio.query_accept_caps(&opus_caps(0)));
        assert!(!audio.query_accept_caps(&opus_caps(1)));
    }

    #[test]
    fn audio_caps_config_reads_opus_rate_and_channels() {
        // Arrange
        init_gst();
        let caps = opus_caps(0);

        // Act
        let event = audio_caps_config(&caps).unwrap();

        // Assert
        assert_eq!(
            event,
            MediaEvent::AudioConfig(AudioConfig::Opus {
                sample_rate: 48_000,
                channels: 2,
            })
        );
    }

    #[test]
    fn opus_caps_without_a_rate_fail() {
        // Arrange
        init_gst();
        let caps = gst::Caps::builder("audio/x-opus")
            .field("channel-mapping-family", 0i32)
            .field("channels", 2i32)
            .build();

        // Act
        let result = audio_caps_config(&caps);

        // Assert
        assert!(result.is_err());
    }

    #[test]
    fn properties_default_to_unset_with_tls_verification_on() {
        // Arrange
        let sink = TestSink::new();

        // Act / Assert
        assert_eq!(sink.element.property::<Option<String>>("relay-url"), None);
        assert_eq!(sink.element.property::<Option<String>>("namespace"), None);
        assert_eq!(sink.element.property::<Option<String>>("auth-token"), None);
        assert!(!sink.element.property::<bool>("insecure-skip-tls-verify"));
    }

    #[test]
    fn properties_read_back_the_values_set() {
        // Arrange
        let sink = TestSink::new();
        let element = &sink.element;

        // Act
        element.set_property("relay-url", "https://relay.example.com:443");
        element.set_property("namespace", "anon/live/test");
        element.set_property("auth-token", "header.payload.signature");
        element.set_property("insecure-skip-tls-verify", true);

        // Assert
        assert_eq!(
            element.property::<String>("relay-url"),
            "https://relay.example.com:443"
        );
        assert_eq!(element.property::<String>("namespace"), "anon/live/test");
        assert_eq!(
            element.property::<String>("auth-token"),
            "header.payload.signature"
        );
        assert!(element.property::<bool>("insecure-skip-tls-verify"));
    }

    #[test]
    fn starting_without_a_relay_url_fails_with_a_settings_error() {
        // Arrange
        let sink = TestSink::with_properties(&[("namespace", "anon/live/test")]);

        // Act
        let result = sink.start();

        // Assert
        assert!(result.is_err());
        assert!(is_only_error(&sink.errors(), gst::ResourceError::Settings));
    }

    #[test]
    fn starting_without_a_namespace_fails_with_a_settings_error() {
        // Arrange
        let sink = TestSink::with_properties(&[("relay-url", "https://relay.invalid:4433")]);

        // Act
        let result = sink.start();

        // Assert
        assert!(result.is_err());
        assert!(is_only_error(&sink.errors(), gst::ResourceError::Settings));
    }

    #[test]
    fn starting_with_only_slashes_in_the_namespace_fails_with_a_settings_error() {
        // Arrange
        let sink = TestSink::with_properties(&[
            ("relay-url", "https://relay.invalid:4433"),
            ("namespace", "//"),
        ]);

        // Act
        let result = sink.start();

        // Assert
        assert!(result.is_err());
        assert!(is_only_error(&sink.errors(), gst::ResourceError::Settings));
    }

    #[test]
    fn starting_with_an_unsupported_relay_url_scheme_fails_to_open_the_connection() {
        // Arrange
        let sink = TestSink::with_properties(&[
            ("relay-url", "http://127.0.0.1:4433"),
            ("namespace", "anon/live/test"),
        ]);

        // Act
        let result = sink.start();

        // Assert
        assert!(result.is_err());
        assert!(is_only_error(&sink.errors(), gst::ResourceError::OpenWrite));
    }

    #[test]
    fn audio_caps_without_codec_data_fail_with_a_format_error() {
        // Arrange
        let sink = TestSink::new();
        let audio = sink.started_pad(AUDIO_PAD);

        // Act
        let accepted = audio.send_event(gst::event::Caps::new(&aac_caps("raw")));

        // Assert
        assert!(!accepted);
        assert!(is_only_error(&sink.errors(), gst::StreamError::Format));
    }

    #[test]
    fn eos_is_posted_when_the_only_requested_pad_ends() {
        // Arrange
        let sink = TestSink::new();
        let video = sink.started_pad(VIDEO_PAD);

        // Act
        video.send_event(gst::event::Eos::new());

        // Assert
        assert!(sink.eos_posted());
    }

    #[test]
    fn eos_is_posted_only_after_every_requested_pad_ends() {
        // Arrange
        let sink = TestSink::new();
        let video = sink.started_pad(VIDEO_PAD);
        let audio = sink.started_pad(AUDIO_PAD);

        // Act
        video.send_event(gst::event::Eos::new());
        let posted_after_video = sink.eos_posted();
        audio.send_event(gst::event::Eos::new());
        let posted_after_audio = sink.eos_posted();

        // Assert
        assert!(!posted_after_video);
        assert!(posted_after_audio);
    }

    fn settings_with_relay_url() -> Settings {
        Settings {
            relay_url: Some("https://relay.example.com:443".to_string()),
            ..Settings::default()
        }
    }

    #[test]
    fn the_relay_certificate_is_verified_by_default() {
        // Arrange
        let settings = settings_with_relay_url();

        // Act
        let (_, config) = settings.relay().unwrap();

        // Assert
        assert_eq!(
            config.certificate_verification,
            CertificateVerification::NativeRoots
        );
    }

    #[test]
    fn certificate_verification_is_skipped_when_requested() {
        // Arrange
        let settings = Settings {
            insecure_skip_tls_verify: true,
            ..settings_with_relay_url()
        };

        // Act
        let (_, config) = settings.relay().unwrap();

        // Assert
        assert_eq!(
            config.certificate_verification,
            CertificateVerification::Disabled
        );
    }
}
