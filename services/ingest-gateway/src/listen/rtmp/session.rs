use std::collections::{HashMap, VecDeque};

use anyhow::Result;
use auth_token::decode_unverified_payload;
use bytes::Bytes;
use mediapack::{
    MediaEvent, Timestamp, VideoConfig,
    flv::{self, Tag, TagType},
};
use rml_rtmp::sessions::{ServerSession, ServerSessionEvent, ServerSessionResult};

use crate::listen::{
    ingest_publisher::{IngestOptions, IngestPublisher},
    namespace::split_namespace,
};

#[derive(Default)]
pub struct RtmpCounters {
    pub audio: u64,
    pub video: u64,
}

pub struct RtmpState {
    label: String,
    pub counters: RtmpCounters,
    options: IngestOptions,
    pub streams: HashMap<String, RtmpStream>,
}

pub struct RtmpStream {
    demuxer: flv::Demuxer,
    publisher: IngestPublisher,
}

impl RtmpState {
    pub fn new(options: &IngestOptions, label: String) -> Self {
        Self {
            label,
            counters: RtmpCounters::default(),
            options: options.clone(),
            streams: HashMap::new(),
        }
    }

    async fn start_stream(&mut self, request: StreamRequest) -> Result<()> {
        let label = format!("rtmp {} {}", self.label, request.namespace_path);
        let publisher = self
            .options
            .publisher(
                label,
                request.token,
                split_namespace(&request.namespace_path),
            )
            .await?;
        self.streams.insert(
            request.namespace_path,
            RtmpStream {
                demuxer: flv::Demuxer::new(),
                publisher,
            },
        );
        Ok(())
    }

    fn handle_media_tag(&mut self, app_name: &str, stream_key: &str, tag: Tag) {
        let label = self.label.as_str();
        let counter = match tag.tag_type {
            TagType::Audio => &mut self.counters.audio,
            _ => &mut self.counters.video,
        };
        *counter += 1;
        if *counter == 1 || counter.is_multiple_of(1000) {
            tracing::debug!(remote_address = %label, rtmp_app = %app_name, tag_type = ?tag.tag_type, packet_count = *counter, "RTMP media packets received");
        }
        let namespace_path = StreamRequest::parse(app_name, stream_key).namespace_path;
        let Some(stream) = self.streams.get_mut(&namespace_path) else {
            tracing::debug!(remote_address = %label, track_namespace = %namespace_path, "RTMP media of a stream not publishing dropped");
            return;
        };
        let events = match stream.demuxer.push_tag(&tag) {
            Ok(events) => events,
            Err(err) => {
                tracing::warn!(remote_address = %label, error = ?err, "failed to parse RTMP media tag");
                return;
            }
        };
        for event in events {
            if let MediaEvent::VideoConfig(VideoConfig::Avc(record)) = &event {
                tracing::info!(remote_address = %label, track_namespace = %namespace_path, video_codec = %record.codec_string(), "detected video codec");
            }
            if let Err(err) = stream.publisher.push(event) {
                tracing::warn!(remote_address = %label, track_namespace = %namespace_path, error = ?err, "failed to publish RTMP media");
            }
        }
    }
}

pub async fn handle_event(
    session: &mut ServerSession,
    queue: &mut VecDeque<ServerSessionResult>,
    event: ServerSessionEvent,
    label: &str,
    state: &mut RtmpState,
) -> Result<()> {
    match event {
        ServerSessionEvent::ConnectionRequested {
            request_id,
            app_name,
        } => {
            tracing::info!(remote_address = %label, rtmp_app = %app_name, "RTMP connect requested");
            queue.extend(session.accept_request(request_id)?);
        }
        ServerSessionEvent::PublishStreamRequested {
            request_id,
            app_name,
            stream_key,
            mode,
        } => {
            let request = StreamRequest::parse(&app_name, &stream_key);
            let namespace_path = request.namespace_path.clone();
            tracing::info!(remote_address = %label, rtmp_app = %app_name, track_namespace = %namespace_path, publish_mode = ?mode, "RTMP publish requested");
            match state.start_stream(request).await {
                Ok(()) => queue.extend(session.accept_request(request_id)?),
                Err(error) => {
                    tracing::warn!(remote_address = %label, track_namespace = %namespace_path, error = %format!("{error:#}"), "RTMP publish rejected");
                    queue.extend(session.reject_request(
                        request_id,
                        "NetStream.Publish.Failed",
                        "the relay cannot be reached",
                    )?);
                }
            }
        }
        ServerSessionEvent::PublishStreamFinished {
            app_name,
            stream_key,
        } => {
            let namespace_path = StreamRequest::parse(&app_name, &stream_key).namespace_path;
            tracing::info!(remote_address = %label, track_namespace = %namespace_path, "RTMP publish finished");
            state.streams.remove(&namespace_path);
        }
        ServerSessionEvent::StreamMetadataChanged {
            app_name,
            stream_key: _,
            metadata: _,
        } => {
            tracing::debug!(remote_address = %label, rtmp_app = %app_name, "RTMP metadata updated");
        }
        ServerSessionEvent::AudioDataReceived {
            app_name,
            stream_key,
            data,
            timestamp,
        } => {
            let tag = Tag {
                tag_type: TagType::Audio,
                timestamp: Timestamp::from_millis(timestamp.value as u64),
                data: Bytes::copy_from_slice(&data),
            };
            state.handle_media_tag(&app_name, &stream_key, tag);
        }
        ServerSessionEvent::VideoDataReceived {
            app_name,
            stream_key,
            data,
            timestamp,
        } => {
            let tag = Tag {
                tag_type: TagType::Video,
                timestamp: Timestamp::from_millis(timestamp.value as u64),
                data: Bytes::copy_from_slice(&data),
            };
            state.handle_media_tag(&app_name, &stream_key, tag);
        }
        ServerSessionEvent::PlayStreamRequested { request_id, .. } => {
            queue.extend(session.reject_request(
                request_id,
                "NetStream.Play.Failed",
                "playback not supported",
            )?);
        }
        ServerSessionEvent::UnhandleableAmf0Command { command_name, .. } => {
            tracing::debug!(remote_address = %label, rtmp_command = %command_name, "unhandled RTMP event");
        }
        _ => {
            tracing::debug!(remote_address = %label, "unhandled RTMP event");
        }
    }

    Ok(())
}

#[derive(Debug, PartialEq)]
struct StreamRequest {
    namespace_path: String,
    token: Option<String>,
}

impl StreamRequest {
    fn parse(app_name: &str, stream_key: &str) -> Self {
        let (prefix, name) = stream_key.rsplit_once('/').unwrap_or(("", stream_key));
        let namespace_path = if prefix.is_empty() {
            app_name.to_string()
        } else {
            format!("{app_name}/{prefix}")
        };
        let token = decode_unverified_payload(name).map(|_| name.to_string());
        Self {
            namespace_path,
            token,
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{
        io::Write,
        sync::{Arc, Mutex},
    };

    use auth_token::sign_token;
    use rml_rtmp::{rml_amf0::Amf0Value, sessions::ServerSessionConfig};

    use super::*;
    use crate::{listen::rtmp::test_options, relay_target::RelayTarget};

    #[derive(Clone)]
    struct CapturedLogs(Arc<Mutex<Vec<u8>>>);

    impl Write for CapturedLogs {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for CapturedLogs {
        type Writer = Self;

        fn make_writer(&'a self) -> Self::Writer {
            self.clone()
        }
    }

    fn audio_tag() -> Tag {
        Tag {
            tag_type: TagType::Audio,
            timestamp: Timestamp::from_millis(0),
            data: Bytes::from_static(&[0xaf, 0x01, 0x00]),
        }
    }

    #[tokio::test]
    async fn an_unhandleable_amf0_command_does_not_log_the_stream_key() {
        // Arrange
        let logs = CapturedLogs(Arc::new(Mutex::new(Vec::new())));
        let subscriber = tracing_subscriber::fmt()
            .with_max_level(tracing::Level::DEBUG)
            .with_ansi(false)
            .with_writer(logs.clone())
            .finish();
        let _default = telemetry_otlp::testing::set_default(subscriber);
        let (mut session, _) = ServerSession::new(ServerSessionConfig::new()).unwrap();
        let mut queue = VecDeque::new();
        let mut state = RtmpState::new(&test_options(None), "test".to_string());
        let stream_key = "temp-a/live/secret-stream-key";
        let event = ServerSessionEvent::UnhandleableAmf0Command {
            command_name: "releaseStream".to_string(),
            transaction_id: 0.0,
            command_object: Amf0Value::Null,
            additional_values: vec![Amf0Value::Utf8String(stream_key.to_string())],
        };

        // Act
        handle_event(
            &mut session,
            &mut queue,
            event,
            "127.0.0.1:1234",
            &mut state,
        )
        .await
        .unwrap();

        // Assert
        let output = String::from_utf8(logs.0.lock().unwrap().clone()).unwrap();
        assert!(output.contains("rtmp_command=releaseStream"), "{output}");
        assert!(!output.contains("secret-stream-key"), "{output}");
    }

    #[test]
    fn media_of_a_stream_whose_publish_was_not_accepted_is_dropped() {
        // Arrange
        let mut state = RtmpState::new(&test_options(None), "test".to_string());

        // Act
        state.handle_media_tag("anon/live", "stream", audio_tag());

        // Assert
        assert!(state.streams.is_empty());
    }

    #[tokio::test]
    async fn a_stream_starts_without_a_relay_to_only_demux_it() {
        // Arrange
        let mut state = RtmpState::new(&test_options(None), "test".to_string());

        // Act
        let started = state
            .start_stream(StreamRequest::parse("anon/live", "stream"))
            .await;

        // Assert
        assert!(started.is_ok());
        assert!(state.streams.contains_key("anon/live"));
    }

    #[tokio::test]
    async fn a_stream_whose_relay_cannot_be_reached_does_not_start() {
        // Arrange: a URL scheme no transport opens
        let relay = RelayTarget {
            url: "http://127.0.0.1:4433".to_string(),
            auth_token: None,
            verify_certificate: false,
            temporary_apps_url: None,
        };
        let mut state = RtmpState::new(&test_options(Some(relay)), "test".to_string());

        // Act
        let started = state
            .start_stream(StreamRequest::parse("anon/live", "stream"))
            .await;

        // Assert
        assert!(started.is_err());
        assert!(state.streams.is_empty());
    }

    #[test]
    fn the_namespace_is_the_app_and_the_stream_key_without_its_name() {
        // Act / Assert
        assert_eq!(
            StreamRequest::parse("anon/live/test", "stream"),
            StreamRequest {
                namespace_path: "anon/live/test".into(),
                token: None,
            }
        );
        assert_eq!(
            StreamRequest::parse("anon", "live/test/stream").namespace_path,
            "anon/live/test"
        );
    }

    #[test]
    fn a_stream_name_that_is_a_jwt_is_the_token() {
        // Arrange
        let token = sign_token(&serde_json::json!({ "appId": "temp-a" }), "s").unwrap();

        // Act
        let request = StreamRequest::parse("temp-a/live", &format!("test/{token}"));

        // Assert
        assert_eq!(request.namespace_path, "temp-a/live/test");
        assert_eq!(request.token, Some(token));
    }
}
