use std::collections::{HashMap, VecDeque};

use anyhow::Result;
use auth_token::decode_unverified_payload;
use bytes::Bytes;
use mediapack::{
    MediaEvent, Timestamp, VideoConfig,
    flv::{self, Tag, TagType},
};
use rml_rtmp::sessions::{ServerSession, ServerSessionEvent, ServerSessionResult};

use broadcast::Broadcast;

use crate::listen::{
    ingest_publisher::{IngestConnection, IngestOptions, IngestPublisher},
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

/// Each stream has its own relay connection because its key may carry its own
/// token.
pub struct RtmpStream {
    demuxer: flv::Demuxer,
    publisher: IngestPublisher,
    _relay: IngestConnection,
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

    fn handle_media_tag(&mut self, app_name: &str, stream_key: &str, tag: Tag) {
        let label = self.label.as_str();
        let counter = match tag.tag_type {
            TagType::Audio => &mut self.counters.audio,
            _ => &mut self.counters.video,
        };
        *counter += 1;
        if *counter == 1 || counter.is_multiple_of(1000) {
            tracing::debug!(remote_address = %label, app = %app_name, tag_type = ?tag.tag_type, packets = *counter, "RTMP media packets received");
        }
        let request = StreamRequest::parse(app_name, stream_key);
        let namespace_path = request.namespace_path;
        let options = &self.options;
        let stream = self
            .streams
            .entry(namespace_path.clone())
            .or_insert_with(|| {
                let relay =
                    options.connect(format!("rtmp {label} {namespace_path}"), request.token);
                RtmpStream {
                    demuxer: flv::Demuxer::new(),
                    publisher: IngestPublisher::new(
                        Broadcast::new(relay.connection.clone(), split_namespace(&namespace_path)),
                        options.transcode,
                    ),
                    _relay: relay,
                }
            });
        let events = match stream.demuxer.push_tag(&tag) {
            Ok(events) => events,
            Err(err) => {
                tracing::warn!(remote_address = %label, error = ?err, "failed to parse RTMP media tag");
                return;
            }
        };
        for event in events {
            if let MediaEvent::VideoConfig(VideoConfig::Avc(record)) = &event {
                tracing::info!(remote_address = %label, track_namespace = %namespace_path, codec = %record.codec_string(), "detected video codec");
            }
            if let Err(err) = stream.publisher.push(event) {
                tracing::warn!(remote_address = %label, track_namespace = %namespace_path, error = ?err, "failed to publish RTMP media");
            }
        }
    }
}

pub fn handle_event(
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
            tracing::info!(remote_address = %label, app = %app_name, "RTMP connect requested");
            queue.extend(session.accept_request(request_id)?);
        }
        ServerSessionEvent::PublishStreamRequested {
            request_id,
            app_name,
            stream_key,
            mode,
        } => {
            // The stream key may be a token, so only the namespace it names is logged.
            let namespace_path = StreamRequest::parse(&app_name, &stream_key).namespace_path;
            tracing::info!(remote_address = %label, app = %app_name, track_namespace = %namespace_path, ?mode, "RTMP publish requested");
            queue.extend(session.accept_request(request_id)?);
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
            tracing::debug!(remote_address = %label, app = %app_name, "RTMP metadata updated");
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
        other => {
            tracing::debug!(remote_address = %label, event = ?other, "unhandled RTMP event");
        }
    }

    Ok(())
}

/// What a publish asks for: the namespace is the app name followed by every
/// `/`-separated stream key segment but the last, and that last segment, the
/// stream name, is the token presented to the relay when it is a JWT.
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
    use auth_token::sign_token;

    use super::*;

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
