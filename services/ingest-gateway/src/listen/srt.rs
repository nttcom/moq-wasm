use anyhow::{Context, Result};
use futures::{FutureExt, StreamExt};
use mediapack::mpegts;
use srt_tokio::{ConnectionRequest, SrtListener, options::ByteCount};
use tokio::task;

use crate::listen::{ingest_publisher::IngestOptions, namespace::split_namespace};

const DEFAULT_NAMESPACE: &str = "anon/srt/live";
/// A keyframe arrives as a burst of several hundred kilobytes in a few
/// milliseconds; srt-tokio's default 64 KiB socket buffer overflows whenever
/// the reader is not scheduled at once, and the lost datagrams are rarely
/// recovered before their delivery time.
const UDP_RECEIVE_BUFFER: ByteCount = ByteCount(4 * 1024 * 1024);
const ACCESS_CONTROL_PREFIX: &str = "#!::";

pub async fn run_srt_listener(addr: String, options: IngestOptions) -> Result<()> {
    let (_listener, mut incoming) = SrtListener::builder()
        .set(|options| options.connect.udp_recv_buffer_size = UDP_RECEIVE_BUFFER)
        .bind(addr.as_str())
        .await
        .with_context(|| format!("bind SRT listener on {addr}"))?;
    tracing::info!(listen_address = %addr, "SRT listener started");
    while let Some(request) = incoming.incoming().next().await {
        task::spawn(handle_request(request, options.clone()));
    }
    Ok(())
}

async fn handle_request(request: ConnectionRequest, options: IngestOptions) {
    // The stream ID may carry a token, so only what it names is logged.
    let stream_id = request.stream_id().map(ToString::to_string);
    let stream = StreamRequest::parse(stream_id.as_deref());
    let remote = request.remote();
    tracing::info!(remote_address = %remote, track_namespace = %stream.namespace.join("/"), "SRT publisher connected");
    if let Err(err) = publish(request, &options, stream).await {
        tracing::warn!(remote_address = %remote, error = ?err, "SRT publisher failed");
    }
}

async fn publish(
    request: ConnectionRequest,
    options: &IngestOptions,
    stream: StreamRequest,
) -> Result<()> {
    let remote = request.remote();
    // Connected before the caller may send, so no media waits for the relay.
    let mut publisher = options
        .publisher(
            format!("srt {remote} {}", stream.namespace.join("/")),
            stream.token,
            stream.namespace,
        )
        .await?;
    let mut socket = request.accept(None).await?;
    let mut demuxer = mpegts::Demuxer::new();
    let mut packets = 0_u64;
    let mut discontinuities = 0_u64;
    while let Some(packet) = socket.next().await {
        let (_, data) = packet?;
        packets += 1;
        for event in demuxer.push(&data)? {
            publisher.push(event)?;
        }
        if demuxer.discontinuities() > discontinuities {
            discontinuities = demuxer.discontinuities();
            tracing::warn!(
                discontinuity_count = discontinuities,
                "transport stream lost packets; frames are dropped until the next keyframe"
            );
        }
    }
    for event in demuxer.finish()? {
        publisher.push(event)?;
    }
    let statistics = socket.statistics().next().now_or_never().flatten();
    tracing::info!(
        remote_address = %remote,
        packet_count = packets,
        discontinuity_count = discontinuities,
        rx_loss = statistics.as_ref().map_or(0, |stats| stats.rx_loss_data),
        rx_dropped = statistics.as_ref().map_or(0, |stats| stats.rx_dropped_data),
        rx_retransmit = statistics.as_ref().map_or(0, |stats| stats.rx_retransmit_data),
        "SRT stream ended"
    );
    Ok(())
}

/// What a caller's stream ID asks to publish: the access control syntax
/// (`#!::r=<namespace>,m=publish,s=<token>`) or a plain namespace path.
#[derive(Debug, PartialEq)]
struct StreamRequest {
    namespace: Vec<String>,
    /// The `s` (session) key, presented to the relay in place of `--auth-token`.
    token: Option<String>,
}

impl StreamRequest {
    fn parse(stream_id: Option<&str>) -> Self {
        let (resource, token) = match stream_id {
            Some(control) if control.starts_with(ACCESS_CONTROL_PREFIX) => {
                let fields: Vec<&str> = control[ACCESS_CONTROL_PREFIX.len()..].split(',').collect();
                let value = |key: &str| fields.iter().find_map(|field| field.strip_prefix(key));
                (value("r="), value("s=").filter(|token| !token.is_empty()))
            }
            Some(plain) => (Some(plain), None),
            None => (None, None),
        };
        let namespace = resource
            .map(split_namespace)
            .filter(|parts| !parts.is_empty())
            .unwrap_or_else(|| split_namespace(DEFAULT_NAMESPACE));
        Self {
            namespace,
            token: token.map(str::to_string),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_srt_access_control_resource() {
        // Act
        let stream = StreamRequest::parse(Some("#!::r=live/camera-1,m=publish"));

        // Assert
        assert_eq!(
            stream,
            StreamRequest {
                namespace: vec!["live".into(), "camera-1".into()],
                token: None,
            }
        );
    }

    #[test]
    fn takes_the_token_from_the_session_key() {
        // Act
        let stream = StreamRequest::parse(Some("#!::r=temp-a/live,m=publish,s=jwt.payload.sig"));

        // Assert
        assert_eq!(stream.namespace, ["temp-a", "live"]);
        assert_eq!(stream.token.as_deref(), Some("jwt.payload.sig"));
    }

    #[test]
    fn accepts_plain_stream_id() {
        // Act
        let stream = StreamRequest::parse(Some("live/camera-2"));

        // Assert
        assert_eq!(stream.namespace, ["live", "camera-2"]);
        assert_eq!(stream.token, None);
    }

    #[test]
    fn falls_back_when_stream_id_is_missing_or_empty() {
        // Act / Assert
        for stream_id in [None, Some(""), Some("#!::m=publish"), Some("#!::r=,s=")] {
            assert_eq!(
                StreamRequest::parse(stream_id),
                StreamRequest {
                    namespace: vec!["anon".into(), "srt".into(), "live".into()],
                    token: None,
                },
                "{stream_id:?}"
            );
        }
    }
}
