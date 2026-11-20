#[cfg(feature = "htj2k")]
mod raw_video;
mod receive_task;

use std::{
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
    path::PathBuf,
    time::Duration,
};

use anyhow::{Context, Result, ensure};
use broadcast::Broadcast;
use bytes::Bytes;
use mediapack::rtp::{self, Codec, SessionDescription};
use socket2::{Domain, Protocol, Socket, Type};
use tokio::{net::UdpSocket, sync::mpsc, task::JoinSet, time::timeout};

use crate::listen::{
    ingest_publisher::{IngestOptions, IngestPublisher},
    namespace::split_namespace,
    rtp::receive_task::receive_datagrams,
};

/// A keyframe arrives as a burst of several hundred kilobytes within a few
/// milliseconds. The kernel default buffer (208 KiB on Linux) overflows
/// whenever the reader is not scheduled at once, and RTP has no retransmission.
const UDP_RECEIVE_BUFFER: usize = 4 * 1024 * 1024;
/// RTP carries no end-of-stream signal, so silence this long ends the broadcast.
const IDLE_TIMEOUT: Duration = Duration::from_secs(5);
const CHANNEL_CAPACITY: usize = 1_024;

/// Receives the RTP session described by `sdp_path` and publishes it under
/// `namespace`, one broadcast per run of datagrams from one sender: a gap of
/// `IDLE_TIMEOUT` or a new SSRC starts the next. A session of uncompressed
/// video is encoded to HTJ2K instead (see `raw_video`). Fails when the SDP
/// cannot be read, lists no stream `mediapack::rtp` carries, or a port cannot
/// be bound.
pub async fn run_rtp_listener(
    sdp_path: PathBuf,
    namespace: Vec<String>,
    options: IngestOptions,
) -> Result<()> {
    let text = tokio::fs::read_to_string(&sdp_path)
        .await
        .with_context(|| format!("read SDP {}", sdp_path.display()))?;
    let description = SessionDescription::parse(&text)
        .with_context(|| format!("parse SDP {}", sdp_path.display()))?;
    if description
        .media
        .iter()
        .any(|media| matches!(media.codec, Codec::RawVideo(_)))
    {
        return run_raw_video_session(description, namespace, options).await;
    }
    rtp::Demuxer::new(&description)?;
    let (packet_sender, mut packet_receiver) = mpsc::channel(CHANNEL_CAPACITY);
    let mut receive_tasks = JoinSet::new();
    for media in &description.media {
        if let Codec::Unsupported(encoding) = &media.codec {
            tracing::warn!(%encoding, port = media.port, "RTP stream is not bridged");
            continue;
        }
        let socket = bind(
            media.port,
            description.destination_of(media),
            UDP_RECEIVE_BUFFER,
        )
        .await?;
        tracing::info!(port = media.port, kind = ?media.kind, "RTP listener started");
        receive_tasks.spawn(receive_datagrams(socket, packet_sender.clone()));
    }
    drop(packet_sender);
    let label = namespace.join("/");
    let mut carried = None;
    loop {
        let (first, demuxer) = match carried.take() {
            Some(restart) => restart,
            None => match packet_receiver.recv().await {
                Some(datagram) => (datagram, rtp::Demuxer::new(&description)?),
                None => break,
            },
        };
        tracing::info!(namespace = %label, "RTP stream started");
        match publish(
            first,
            demuxer,
            &mut packet_receiver,
            &options,
            namespace.clone(),
        )
        .await
        {
            Ok(restarted_sender) => carried = restarted_sender,
            Err(err) => tracing::warn!(namespace = %label, ?err, "RTP stream failed"),
        }
    }
    Ok(())
}

pub fn parse_namespace(text: &str) -> Result<Vec<String>> {
    let parts = split_namespace(text);
    ensure!(!parts.is_empty(), "RTP namespace {text:?} is empty");
    Ok(parts)
}

/// Returns the first datagram of a restarted sender that ended this stream,
/// with the demuxer that starts the next stream with it.
async fn publish(
    first: Bytes,
    mut demuxer: rtp::Demuxer,
    packet_receiver: &mut mpsc::Receiver<Bytes>,
    options: &IngestOptions,
    namespace: Vec<String>,
) -> Result<Option<(Bytes, rtp::Demuxer)>> {
    let label = namespace.join("/");
    let (connection, _registration) = options.connect(format!("rtp {label}"));
    let mut publisher =
        IngestPublisher::new(Broadcast::new(connection, namespace), options.transcode);
    let mut packets = 0_u64;
    let mut discontinuities = 0_u64;
    let mut restarted_sender = None;
    let mut next = Some(first);
    while let Some(datagram) = next {
        if demuxer.is_new_source(&datagram) {
            tracing::warn!("RTP sender restarted with a new SSRC; starting a new broadcast");
            restarted_sender = Some((datagram, demuxer.for_next_source()));
            break;
        }
        packets += 1;
        for event in demuxer.push(&datagram)? {
            publisher.push(event)?;
        }
        if demuxer.discontinuities() > discontinuities {
            discontinuities = demuxer.discontinuities();
            tracing::warn!(
                discontinuities,
                "RTP packets lost; frames are dropped until the next keyframe"
            );
        }
        next = timeout(IDLE_TIMEOUT, packet_receiver.recv())
            .await
            .ok()
            .flatten();
    }
    for event in demuxer.finish()? {
        publisher.push(event)?;
    }
    tracing::info!(
        namespace = %label,
        packets,
        discontinuities,
        sender_restarted = restarted_sender.is_some(),
        "RTP stream ended"
    );
    Ok(restarted_sender)
}

#[cfg(feature = "htj2k")]
async fn run_raw_video_session(
    description: SessionDescription,
    namespace: Vec<String>,
    options: IngestOptions,
) -> Result<()> {
    raw_video::run_raw_video_session(description, namespace, options).await
}

#[cfg(not(feature = "htj2k"))]
async fn run_raw_video_session(
    _description: SessionDescription,
    _namespace: Vec<String>,
    _options: IngestOptions,
) -> Result<()> {
    anyhow::bail!("uncompressed RTP video needs ingest-gateway built with the htj2k feature")
}

/// Binds the port on every interface and joins `destination` when it is a
/// multicast group.
async fn bind(port: u16, destination: Option<IpAddr>, receive_buffer: usize) -> Result<UdpSocket> {
    let (domain, unspecified) = match destination {
        Some(IpAddr::V6(_)) => (Domain::IPV6, IpAddr::V6(Ipv6Addr::UNSPECIFIED)),
        _ => (Domain::IPV4, IpAddr::V4(Ipv4Addr::UNSPECIFIED)),
    };
    let socket = Socket::new(domain, Type::DGRAM, Some(Protocol::UDP))?;
    socket
        .set_recv_buffer_size(receive_buffer)
        .with_context(|| format!("set a {receive_buffer}-byte UDP receive buffer"))?;
    socket.set_reuse_address(true)?;
    socket.set_nonblocking(true)?;
    socket
        .bind(&SocketAddr::new(unspecified, port).into())
        .with_context(|| format!("bind UDP port {port}"))?;
    match destination {
        Some(IpAddr::V4(group)) if group.is_multicast() => {
            socket.join_multicast_v4(&group, &Ipv4Addr::UNSPECIFIED)?;
        }
        Some(IpAddr::V6(group)) if group.is_multicast() => {
            socket.join_multicast_v6(&group, 0)?;
        }
        _ => {}
    }
    UdpSocket::from_std(socket.into()).context("register the UDP socket with tokio")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_an_empty_namespace() {
        // Act / Assert
        assert!(parse_namespace("/").is_err());
    }

    #[tokio::test]
    async fn binds_an_ephemeral_port_with_a_large_receive_buffer() {
        // Act
        let socket = bind(0, Some(IpAddr::V4(Ipv4Addr::LOCALHOST)), UDP_RECEIVE_BUFFER)
            .await
            .unwrap();

        // Assert
        assert_ne!(socket.local_addr().unwrap().port(), 0);
    }
}
