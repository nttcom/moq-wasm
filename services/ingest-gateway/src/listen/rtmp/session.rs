use std::{
    collections::{HashMap, VecDeque},
    time::Duration,
};

use anyhow::Result;
use app_registry::{STREAM_KEY_ID_PREFIX, is_stream_key_id};
use auth_token::decode_unverified_payload;
use bytes::Bytes;
use mediapack::{
    MediaEvent, Timestamp, VideoConfig,
    flv::{self, Tag, TagType},
};
use rml_rtmp::sessions::{ServerSession, ServerSessionEvent, ServerSessionResult};
use tokio::time::Instant;

use crate::listen::{
    credential::{Admission, Credential, KeySecret, Refusal},
    ingest_publisher::{IngestOptions, IngestPublisher},
    namespace::split_namespace,
};
use crate::relay_target::PublishError;

pub const IDLE_TIMEOUT: Duration = Duration::from_secs(10);
/// A connection with no accepted publish is closed this long after it was
/// accepted, or after its last stream was unpublished, however much it sends.
pub const PUBLISH_TIMEOUT: Duration = Duration::from_secs(10);

/// `rml_rtmp`'s events carry no message stream ID, so a stream ID that
/// publishes a new key leaves its earlier stream here until the connection ends.
const MAX_STREAMS: usize = 4;

#[derive(Default)]
pub struct RtmpCounters {
    pub audio: u64,
    pub video: u64,
}

pub struct RtmpState {
    pub label: String,
    pub counters: RtmpCounters,
    options: IngestOptions,
    tls: bool,
    /// Set by a refused credential or a stopped publish: the connection ends
    /// once the responses queued so far are sent.
    pub closing: bool,
    /// When the connection ends unless it publishes; not consulted while it
    /// does.
    pub publish_by: Instant,
    /// Keyed by `stream_path`.
    pub streams: HashMap<String, RtmpStream>,
}

pub struct RtmpStream {
    namespace_path: String,
    demuxer: flv::Demuxer,
    publisher: IngestPublisher,
}

impl RtmpState {
    pub fn new(options: &IngestOptions, label: String, tls: bool) -> Self {
        Self {
            label,
            counters: RtmpCounters::default(),
            options: options.clone(),
            tls,
            closing: false,
            publish_by: Instant::now() + PUBLISH_TIMEOUT,
            streams: HashMap::new(),
        }
    }

    /// When a read from or a write to the peer is given up.
    pub fn io_deadline(&self) -> Instant {
        if self.streams.is_empty() {
            self.publish_by
        } else {
            Instant::now() + IDLE_TIMEOUT
        }
    }

    async fn admit(&self, request: StreamRequest) -> Result<Admission, Refusal> {
        if !self.tls && request.credential.stream_key_id().is_some() {
            return Err(Refusal::Plaintext);
        }
        request
            .credential
            .admit(request.namespace, &self.options.stream_keys)
            .await
    }

    async fn start_stream(
        &mut self,
        stream_path: String,
        admission: Admission,
    ) -> Result<(), PublishError> {
        let namespace_path = admission.namespace.join("/");
        let label = format!("rtmp {} {namespace_path}", self.label);
        let publisher = self
            .options
            .publisher(label, admission.namespace, admission.token)
            .await?;
        self.streams.insert(
            stream_path,
            RtmpStream {
                namespace_path,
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
        let Some(stream) = self.streams.get_mut(&stream_path(app_name, stream_key)) else {
            tracing::debug!(remote_address = %label, rtmp_app = %app_name, "RTMP media of a stream not publishing dropped");
            return;
        };
        let namespace_path = stream.namespace_path.as_str();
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
            if let Err(error) = stream.publisher.push(event) {
                tracing::warn!(remote_address = %label, track_namespace = %namespace_path, error = %format!("{error:#}"), "RTMP publish stopped");
                self.closing = true;
                return;
            }
        }
    }
}

pub async fn handle_event(
    session: &mut ServerSession,
    queue: &mut VecDeque<ServerSessionResult>,
    event: ServerSessionEvent,
    state: &mut RtmpState,
) -> Result<()> {
    match event {
        ServerSessionEvent::ConnectionRequested {
            request_id,
            app_name,
        } => {
            tracing::info!(remote_address = %state.label, rtmp_app = %app_name, "RTMP connect requested");
            queue.extend(session.accept_request(request_id)?);
        }
        ServerSessionEvent::PublishStreamRequested {
            request_id,
            app_name,
            stream_key,
            mode,
        } => {
            if state.streams.len() >= MAX_STREAMS {
                tracing::warn!(remote_address = %state.label, rtmp_app = %app_name, "RTMP publish refused: too many streams on the connection");
                queue.extend(session.reject_request(
                    request_id,
                    "NetStream.Publish.Denied",
                    "too many streams on this connection",
                )?);
                return Ok(());
            }
            let request = StreamRequest::parse(&app_name, &stream_key);
            let stream_key_id = request.credential.stream_key_id().map(str::to_owned);
            let admission = match state.admit(request).await {
                Ok(admission) => admission,
                Err(refusal) => {
                    tracing::warn!(remote_address = %state.label, rtmp_app = %app_name, stream_key_id, error = %refusal, "RTMP publish refused");
                    queue.extend(session.reject_request(
                        request_id,
                        "NetStream.Publish.Denied",
                        "the stream key was refused",
                    )?);
                    state.closing = true;
                    return Ok(());
                }
            };
            let namespace_path = admission.namespace.join("/");
            tracing::info!(remote_address = %state.label, rtmp_app = %app_name, track_namespace = %namespace_path, stream_key_id, publish_mode = ?mode, "RTMP publish requested");
            match state
                .start_stream(stream_path(&app_name, &stream_key), admission)
                .await
            {
                Ok(()) => queue.extend(session.accept_request(request_id)?),
                Err(error) => {
                    tracing::warn!(remote_address = %state.label, track_namespace = %namespace_path, error = %format!("{error:#}"), "RTMP publish rejected");
                    let (code, description) = match error {
                        PublishError::Refused(_) => {
                            state.closing = true;
                            ("NetStream.Publish.Denied", "the relay refused the stream")
                        }
                        PublishError::Failed(_) => {
                            ("NetStream.Publish.Failed", "the relay cannot be reached")
                        }
                    };
                    queue.extend(session.reject_request(request_id, code, description)?);
                }
            }
        }
        ServerSessionEvent::PublishStreamFinished {
            app_name,
            stream_key,
        } => {
            if let Some(stream) = state.streams.remove(&stream_path(&app_name, &stream_key)) {
                tracing::info!(remote_address = %state.label, track_namespace = %stream.namespace_path, "RTMP publish finished");
                state.publish_by = Instant::now() + PUBLISH_TIMEOUT;
            }
        }
        ServerSessionEvent::StreamMetadataChanged {
            app_name,
            stream_key: _,
            metadata: _,
        } => {
            tracing::debug!(remote_address = %state.label, rtmp_app = %app_name, "RTMP metadata updated");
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
            tracing::debug!(remote_address = %state.label, rtmp_command = %command_name, "unhandled RTMP event");
        }
        _ => {
            tracing::debug!(remote_address = %state.label, "unhandled RTMP event");
        }
    }

    Ok(())
}

/// Holds the raw stream key; never log it.
fn stream_path(app_name: &str, stream_key: &str) -> String {
    format!("{app_name}/{stream_key}")
}

#[derive(Debug, PartialEq)]
struct StreamRequest {
    namespace: Vec<String>,
    credential: Credential,
}

impl StreamRequest {
    fn parse(app_name: &str, stream_key: &str) -> Self {
        let (prefix, name) = stream_key.rsplit_once('/').unwrap_or(("", stream_key));
        let credential = if name.starts_with(STREAM_KEY_ID_PREFIX) {
            let (key_id, secret) = name.split_once('.').unwrap_or((name, ""));
            if is_stream_key_id(key_id) {
                Credential::StreamKey {
                    key_id: key_id.to_string(),
                    secret: KeySecret::Presented(secret.to_string()),
                }
            } else {
                Credential::MalformedStreamKey
            }
        } else if decode_unverified_payload(name).is_some() {
            Credential::Token(name.to_string())
        } else {
            Credential::None
        };
        Self {
            namespace: split_namespace(&format!("{app_name}/{prefix}")),
            credential,
        }
    }
}

#[cfg(test)]
mod tests {
    use auth_token::sign_token;
    use rml_rtmp::{rml_amf0::Amf0Value, sessions::ServerSessionConfig};

    use super::*;
    use crate::{
        listen::test_options,
        relay_target::{RelayTarget, SessionToken},
        test_support::{CapturedLogs, KEY_ID, KEY_SECRET},
    };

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
        let (logs, _capture) = CapturedLogs::start();
        let (mut session, _) = ServerSession::new(ServerSessionConfig::new()).unwrap();
        let mut queue = VecDeque::new();
        let mut state = RtmpState::new(&test_options(None), "test".to_string(), false);
        let stream_key = "temp-a/live/secret-stream-key";
        let event = ServerSessionEvent::UnhandleableAmf0Command {
            command_name: "releaseStream".to_string(),
            transaction_id: 0.0,
            command_object: Amf0Value::Null,
            additional_values: vec![Amf0Value::Utf8String(stream_key.to_string())],
        };

        // Act
        handle_event(&mut session, &mut queue, event, &mut state)
            .await
            .unwrap();

        // Assert
        let output = logs.text();
        assert!(output.contains("rtmp_command=releaseStream"), "{output}");
        assert!(!output.contains("secret-stream-key"), "{output}");
    }

    fn anonymous_admission() -> Admission {
        Admission {
            namespace: vec!["anon".to_string(), "live".to_string()],
            token: SessionToken::Default,
            passphrase: None,
        }
    }

    #[test]
    fn media_of_a_stream_whose_publish_was_not_accepted_is_dropped() {
        // Arrange
        let mut state = RtmpState::new(&test_options(None), "test".to_string(), false);

        // Act
        state.handle_media_tag("anon/live", "stream", audio_tag());

        // Assert
        assert!(state.streams.is_empty());
    }

    #[tokio::test]
    async fn a_stream_starts_without_a_relay_to_only_demux_it() {
        // Arrange
        let mut state = RtmpState::new(&test_options(None), "test".to_string(), false);

        // Act
        let started = state
            .start_stream(stream_path("anon/live", "stream"), anonymous_admission())
            .await;

        // Assert
        assert!(started.is_ok());
        assert!(state.streams.contains_key("anon/live/stream"));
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
        let mut state = RtmpState::new(&test_options(Some(relay)), "test".to_string(), false);

        // Act
        let started = state
            .start_stream(stream_path("anon/live", "stream"), anonymous_admission())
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
                namespace: vec!["anon".into(), "live".into(), "test".into()],
                credential: Credential::None,
            }
        );
        assert_eq!(
            StreamRequest::parse("anon", "live/test/stream").namespace,
            ["anon", "live", "test"]
        );
    }

    #[test]
    fn a_stream_name_that_is_a_jwt_is_the_token() {
        // Arrange
        let token = sign_token(&serde_json::json!({ "appId": "temp-a" }), "s").unwrap();

        // Act
        let request = StreamRequest::parse("temp-a/live", &format!("test/{token}"));

        // Assert
        assert_eq!(request.namespace, ["temp-a", "live", "test"]);
        assert_eq!(request.credential, Credential::Token(token));
    }

    #[test]
    fn a_stream_name_starting_with_a_key_id_is_a_stream_key() {
        // Act / Assert
        assert_eq!(
            StreamRequest::parse("live", &format!("{KEY_ID}.secret.with.dots")).credential,
            Credential::StreamKey {
                key_id: KEY_ID.to_string(),
                secret: KeySecret::Presented("secret.with.dots".to_string()),
            }
        );
        assert_eq!(
            StreamRequest::parse("live", KEY_ID).credential,
            Credential::StreamKey {
                key_id: KEY_ID.to_string(),
                secret: KeySecret::Presented(String::new()),
            }
        );
    }

    #[test]
    fn a_stream_name_starting_with_sk_but_no_key_id_is_a_malformed_stream_key() {
        // Arrange
        let names = [
            format!("{KEY_ID}-{KEY_SECRET}"),
            format!("{KEY_ID}{KEY_SECRET}"),
            format!("sk_{KEY_SECRET}.{KEY_SECRET}"),
            "sk_0123.secret".to_string(),
        ];

        // Act / Assert
        for name in names {
            assert_eq!(
                StreamRequest::parse("live", &name).credential,
                Credential::MalformedStreamKey,
                "{name}"
            );
        }
    }
}
