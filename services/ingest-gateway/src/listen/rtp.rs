mod receive_task;

use std::{
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
    path::PathBuf,
    time::Duration,
};

use anyhow::{Context, Result, ensure};
use mediapack::{
    MediaEvent, Timestamp,
    rtp::{self, Codec, SessionDescription},
};
use socket2::{Domain, Protocol, Socket, Type};
use tokio::{net::UdpSocket, sync::mpsc, task::JoinSet, time::timeout};

use crate::listen::{
    ingest_publisher::IngestOptions,
    namespace::split_namespace,
    rtp::receive_task::{Arrived, receive_datagrams},
};

/// A keyframe arrives as a burst of several hundred kilobytes within a few
/// milliseconds. The kernel default buffer (208 KiB on Linux) overflows
/// whenever the reader is not scheduled at once, and RTP has no retransmission.
const UDP_RECEIVE_BUFFER: usize = 4 * 1024 * 1024;
/// RTP media packets have no end-of-stream flag, and the demuxer ignores RTCP
/// BYE.
const IDLE_TIMEOUT: Duration = Duration::from_secs(5);
const CHANNEL_CAPACITY: usize = 1_024;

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
    rtp::Demuxer::new(&description)?;
    let (packet_sender, mut packet_receiver) = mpsc::channel(CHANNEL_CAPACITY);
    let mut receive_tasks = JoinSet::new();
    for media in &description.media {
        if let Codec::Unsupported(encoding) = &media.codec {
            tracing::warn!(%encoding, sdp_port = media.port, "RTP stream is not bridged");
            continue;
        }
        let socket = bind(media.port, description.destination_of(media)).await?;
        tracing::info!(listen_port = media.port, media_kind = ?media.kind, "RTP listener started");
        receive_tasks.spawn(receive_datagrams(socket, packet_sender.clone()));
    }
    drop(packet_sender);
    let label = namespace.join("/");
    let mut carried = None;
    loop {
        let (demuxer, first) = match carried.take() {
            Some(carried) => carried,
            None => match packet_receiver.recv().await {
                Some(first) => (rtp::Demuxer::new(&description)?, first),
                None => break,
            },
        };
        tracing::info!(track_namespace = %label, "RTP stream started");
        match publish(
            demuxer,
            first,
            &mut packet_receiver,
            &options,
            namespace.clone(),
        )
        .await
        {
            Ok(restarted_sender) => carried = restarted_sender,
            Err(err) => tracing::warn!(track_namespace = %label, error = ?err, "RTP stream failed"),
        }
    }
    Ok(())
}

pub fn parse_namespace(text: &str) -> Result<Vec<String>> {
    let parts = split_namespace(text);
    ensure!(!parts.is_empty(), "RTP namespace {text:?} is empty");
    Ok(parts)
}

async fn publish(
    demuxer: rtp::Demuxer,
    first: Arrived,
    packet_receiver: &mut mpsc::Receiver<Arrived>,
    options: &IngestOptions,
    namespace: Vec<String>,
) -> Result<Option<(rtp::Demuxer, Arrived)>> {
    let label = namespace.join("/");
    let mut publisher = options
        .publisher(format!("rtp {label}"), None, namespace)
        .await?;
    pump(
        demuxer,
        first,
        packet_receiver,
        &label,
        |event, arrived_at| publisher.push_arrived(event, arrived_at),
    )
    .await
}

async fn pump(
    mut demuxer: rtp::Demuxer,
    first: Arrived,
    packet_receiver: &mut mpsc::Receiver<Arrived>,
    label: &str,
    mut push: impl FnMut(MediaEvent, Timestamp) -> Result<()>,
) -> Result<Option<(rtp::Demuxer, Arrived)>> {
    let mut finished_at = first.at;
    let mut packets = 0_u64;
    let mut discontinuities = 0_u64;
    let mut restarted_sender = None;
    let mut next = Some(first);
    while let Some(arrived) = next {
        finished_at = arrived.at;
        if demuxer.is_new_source(&arrived.datagram) {
            tracing::warn!("RTP sender restarted with a new SSRC; starting a new broadcast");
            restarted_sender = Some((demuxer.for_next_source(), arrived));
            break;
        }
        packets += 1;
        for event in demuxer.push(&arrived.datagram)? {
            push(event, arrived.at)?;
        }
        if demuxer.discontinuities() > discontinuities {
            discontinuities = demuxer.discontinuities();
            tracing::warn!(
                discontinuity_count = discontinuities,
                "RTP packets lost; frames are dropped until the next keyframe"
            );
        }
        next = timeout(IDLE_TIMEOUT, packet_receiver.recv())
            .await
            .ok()
            .flatten();
    }
    for event in demuxer.finish()? {
        push(event, finished_at)?;
    }
    tracing::info!(
        track_namespace = %label,
        packet_count = packets,
        discontinuity_count = discontinuities,
        sender_restarted = restarted_sender.is_some(),
        "RTP stream ended"
    );
    Ok(restarted_sender)
}

async fn bind(port: u16, destination: Option<IpAddr>) -> Result<UdpSocket> {
    let (domain, unspecified) = match destination {
        Some(IpAddr::V6(_)) => (Domain::IPV6, IpAddr::V6(Ipv6Addr::UNSPECIFIED)),
        _ => (Domain::IPV4, IpAddr::V4(Ipv4Addr::UNSPECIFIED)),
    };
    let socket = Socket::new(domain, Type::DGRAM, Some(Protocol::UDP))?;
    socket.set_recv_buffer_size(UDP_RECEIVE_BUFFER)?;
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
    use std::net::{IpAddr, Ipv4Addr};

    use mediapack::{
        mpegts,
        rtp::{Destination, Muxer, MuxerOptions},
    };

    use super::*;

    const FIXTURE_TS: &[u8] = include_bytes!("../../../../crates/mediapack/fixtures/testsrc.ts");

    fn muxed_fixture() -> (Vec<rtp::StreamPacket>, SessionDescription) {
        let mut ts = mpegts::Demuxer::new();
        let mut events = ts.push(FIXTURE_TS).unwrap();
        events.extend(ts.finish().unwrap());
        let mut muxer = Muxer::new(MuxerOptions::default());
        let packets = events
            .iter()
            .flat_map(|event| muxer.push(event).unwrap())
            .collect();
        let destination = Destination {
            address: IpAddr::V4(Ipv4Addr::LOCALHOST),
            video_port: 5_004,
            audio_port: 5_006,
            rtcp_mux: false,
        };
        let description = muxer.session_description(&destination).unwrap();
        (packets, description)
    }

    #[tokio::test]
    async fn pump_publishes_the_first_keyframe_with_its_datagram_s_arrival_time() {
        // Arrange
        let (packets, description) = muxed_fixture();
        let base = Timestamp::from_micros(1_700_000_000_000_000);
        let mut arrived: Vec<Arrived> = packets
            .iter()
            .enumerate()
            .map(|(index, packet)| Arrived {
                at: Timestamp::from_micros(base.micros() + index as u64 * 1_000),
                datagram: packet.data.clone(),
            })
            .collect();
        let mut reference = rtp::Demuxer::new(&description).unwrap();
        let mut expected = None;
        for (index, packet) in packets.iter().enumerate() {
            let events = reference.push(&packet.data).unwrap();
            if events
                .iter()
                .any(|event| matches!(event, MediaEvent::Video(sample) if sample.is_keyframe))
            {
                expected = Some(arrived[index].at);
                break;
            }
        }
        let expected = expected.expect("the fixture has a keyframe");
        let first = arrived.remove(0);
        let (sender, mut packet_receiver) = mpsc::channel(arrived.len() + 1);
        for arrived in arrived {
            sender.send(arrived).await.unwrap();
        }
        drop(sender);
        let demuxer = rtp::Demuxer::new(&description).unwrap();
        let mut published = Vec::new();

        // Act
        let result = pump(demuxer, first, &mut packet_receiver, "test", |event, at| {
            published.push((event, at));
            Ok(())
        })
        .await;

        // Assert
        assert!(result.unwrap().is_none());
        let (first_video, stamp) = published
            .iter()
            .find(|(event, _)| matches!(event, MediaEvent::Video(_)))
            .expect("the keyframe must be published");
        assert!(matches!(first_video, MediaEvent::Video(sample) if sample.is_keyframe));
        assert_eq!(*stamp, expected);
    }

    #[test]
    fn rejects_an_empty_namespace() {
        // Act / Assert
        assert!(parse_namespace("/").is_err());
    }

    #[tokio::test]
    async fn binds_an_ephemeral_port_with_a_large_receive_buffer() {
        // Act
        let socket = bind(0, Some(IpAddr::V4(Ipv4Addr::LOCALHOST)))
            .await
            .unwrap();

        // Assert
        assert_ne!(socket.local_addr().unwrap().port(), 0);
    }
}
