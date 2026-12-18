mod receive_task;

use std::{
    collections::BTreeSet,
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
    path::PathBuf,
    time::Duration,
};

use anyhow::{Context, Result, ensure};
use mediapack::{
    AudioSample, MediaEvent, Timestamp, VideoSample,
    rtp::{self, Codec, MediaDescription, SessionDescription},
};
use socket2::{Domain, Protocol, Socket, Type};
use tokio::{
    net::UdpSocket,
    sync::mpsc,
    task::JoinSet,
    time::{Instant, sleep_until, timeout_at},
};

use crate::{
    listen::{
        REFUSAL_HOLD,
        ingest_publisher::IngestOptions,
        namespace::split_namespace,
        rtp::receive_task::{Arrived, DatagramKind, SocketKind, receive_datagrams},
    },
    relay_target::{PublishError, SessionToken},
};

/// A keyframe arrives as a burst of several hundred kilobytes within a few
/// milliseconds. The kernel default buffer (208 KiB on Linux) overflows
/// whenever the reader is not scheduled at once, and RTP has no retransmission.
const UDP_RECEIVE_BUFFER: usize = 4 * 1024 * 1024;
/// RTP media packets have no end-of-stream flag, and the demuxer ignores RTCP
/// BYE.
const IDLE_TIMEOUT: Duration = Duration::from_secs(5);
const CHANNEL_CAPACITY: usize = 1_024;
const RETRY_DELAYS: RetryDelays = RetryDelays {
    refusal: REFUSAL_HOLD,
    failure_min: Duration::from_millis(250),
    failure_max: REFUSAL_HOLD,
};

/// How long the listener drops datagrams before its next relay session
/// attempt.
#[derive(Clone, Copy)]
struct RetryDelays {
    /// After the relay refuses the stream's token or namespace.
    refusal: Duration,
    /// After the first relay session that fails to open or fails within
    /// `failure_max` of opening; each further one doubles the delay up to
    /// `failure_max`. A session that ends cleanly or runs longer resets it.
    failure_min: Duration,
    failure_max: Duration,
}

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
    let (packet_sender, packet_receiver) = mpsc::channel(CHANNEL_CAPACITY);
    let mut receive_tasks = JoinSet::new();
    spawn_listeners(&description, &packet_sender, &mut receive_tasks).await?;
    drop(packet_sender);
    serve(
        &description,
        packet_receiver,
        namespace,
        &options,
        RETRY_DELAYS,
    )
    .await
}

async fn serve(
    description: &SessionDescription,
    mut packet_receiver: mpsc::Receiver<Arrived>,
    namespace: Vec<String>,
    options: &IngestOptions,
    retry_delays: RetryDelays,
) -> Result<()> {
    let label = namespace.join("/");
    let mut carried = None;
    let mut failure_delay = retry_delays.failure_min;
    loop {
        let (demuxer, first) = match carried.take() {
            Some(carried) => carried,
            None => {
                let mut demuxer = rtp::Demuxer::new(description)?;
                let Some(first) = next_rtp(&mut demuxer, &mut packet_receiver).await else {
                    break;
                };
                (demuxer, first)
            }
        };
        tracing::info!(track_namespace = %label, "RTP stream started");
        let publisher = options
            .publisher(
                format!("rtp {label}"),
                namespace.clone(),
                SessionToken::Default,
            )
            .await;
        let retry_delay = match publisher {
            Ok(mut publisher) => {
                let opened_at = Instant::now();
                match pump(
                    demuxer,
                    first,
                    &mut packet_receiver,
                    IDLE_TIMEOUT,
                    &label,
                    |event, arrived_at| publisher.push_arrived(event, arrived_at),
                )
                .await
                {
                    Ok(restarted_sender) => {
                        carried = restarted_sender;
                        failure_delay = retry_delays.failure_min;
                        continue;
                    }
                    Err(err) if opened_at.elapsed() >= retry_delays.failure_max => {
                        tracing::warn!(track_namespace = %label, error = ?err, "RTP stream failed");
                        failure_delay = retry_delays.failure_min;
                        continue;
                    }
                    Err(err) => {
                        let retry_delay = failure_delay;
                        failure_delay = (failure_delay * 2).min(retry_delays.failure_max);
                        tracing::warn!(
                            track_namespace = %label,
                            error = ?err,
                            retry_delay_ms = retry_delay.as_millis() as u64,
                            "RTP stream failed soon after its relay session opened; dropping its packets until the retry"
                        );
                        retry_delay
                    }
                }
            }
            Err(PublishError::Refused(err)) => {
                tracing::warn!(
                    track_namespace = %label,
                    error = ?err,
                    retry_delay_ms = retry_delays.refusal.as_millis() as u64,
                    "RTP stream refused by the relay; dropping its packets until the retry"
                );
                retry_delays.refusal
            }
            Err(PublishError::Failed(err)) => {
                let retry_delay = failure_delay;
                failure_delay = (failure_delay * 2).min(retry_delays.failure_max);
                tracing::warn!(
                    track_namespace = %label,
                    error = ?err,
                    retry_delay_ms = retry_delay.as_millis() as u64,
                    "RTP relay session failed to open; dropping its packets until the retry"
                );
                retry_delay
            }
        };
        if !drop_until(Instant::now() + retry_delay, &mut packet_receiver).await {
            break;
        }
    }
    Ok(())
}

/// Returns `false` when every listener stopped before `deadline`.
async fn drop_until(deadline: Instant, packet_receiver: &mut mpsc::Receiver<Arrived>) -> bool {
    timeout_at(deadline, async {
        while packet_receiver.recv().await.is_some() {}
    })
    .await
    .is_err()
}

pub fn parse_namespace(text: &str) -> Result<Vec<String>> {
    let parts = split_namespace(text);
    ensure!(!parts.is_empty(), "RTP namespace {text:?} is empty");
    Ok(parts)
}

fn rtcp_port(media: &MediaDescription) -> u16 {
    media
        .rtcp_port
        .unwrap_or_else(|| media.port.wrapping_add(1))
}

async fn spawn_listeners(
    description: &SessionDescription,
    packet_sender: &mpsc::Sender<Arrived>,
    receive_tasks: &mut JoinSet<()>,
) -> Result<()> {
    let mut used_ports: BTreeSet<u16> = description.media.iter().map(|media| media.port).collect();
    for media in &description.media {
        if let Codec::Unsupported(encoding) = &media.codec {
            tracing::warn!(%encoding, sdp_port = media.port, "RTP stream is not bridged");
            continue;
        }
        let socket = bind(media.port, description.destination_of(media)).await?;
        tracing::info!(listen_port = media.port, media_kind = ?media.kind, "RTP listener started");
        if media.rtcp_mux {
            receive_tasks.spawn(receive_datagrams(
                socket,
                SocketKind::Muxed,
                packet_sender.clone(),
            ));
            continue;
        }
        receive_tasks.spawn(receive_datagrams(
            socket,
            SocketKind::Rtp,
            packet_sender.clone(),
        ));
        let port = rtcp_port(media);
        if !used_ports.insert(port) {
            tracing::warn!(
                listen_port = port,
                media_kind = ?media.kind,
                "RTCP port is already in use; continuing without sender reports"
            );
            continue;
        }
        match bind(port, description.destination_of(media)).await {
            Ok(socket) => {
                tracing::info!(listen_port = port, media_kind = ?media.kind, "RTCP listener started");
                receive_tasks.spawn(receive_datagrams(
                    socket,
                    SocketKind::Rtcp,
                    packet_sender.clone(),
                ));
            }
            Err(err) => tracing::warn!(
                listen_port = port,
                media_kind = ?media.kind,
                error = ?err,
                "RTCP listener failed to bind; continuing without sender reports"
            ),
        }
    }
    Ok(())
}

async fn next_rtp(
    demuxer: &mut rtp::Demuxer,
    packet_receiver: &mut mpsc::Receiver<Arrived>,
) -> Option<Arrived> {
    loop {
        let arrived = packet_receiver.recv().await?;
        match arrived.kind {
            DatagramKind::Rtp => return Some(arrived),
            DatagramKind::Rtcp => {
                if let Err(err) = demuxer.push_rtcp(&arrived.datagram, arrived.at) {
                    tracing::warn!(error = ?err, "ignoring malformed RTCP datagram");
                }
            }
        }
    }
}

async fn pump(
    mut demuxer: rtp::Demuxer,
    first: Arrived,
    packet_receiver: &mut mpsc::Receiver<Arrived>,
    idle_timeout: Duration,
    label: &str,
    mut push: impl FnMut(MediaEvent, Timestamp) -> Result<()>,
) -> Result<Option<(rtp::Demuxer, Arrived)>> {
    let mut finished_at = first.at;
    let mut packets = 0_u64;
    let mut discontinuities = 0_u64;
    let mut restarted_sender = None;
    let mut next = Some(first);
    let mut deadline = Instant::now() + idle_timeout;
    while let Some(arrived) = next.take() {
        match arrived.kind {
            DatagramKind::Rtp => {
                finished_at = arrived.at;
                if demuxer.is_new_source(&arrived.datagram) {
                    tracing::warn!(
                        "RTP sender restarted with a new SSRC; starting a new broadcast"
                    );
                    restarted_sender = Some((demuxer.for_next_source(), arrived));
                    break;
                }
                packets += 1;
                for event in demuxer.push_arrived(&arrived.datagram, arrived.at)? {
                    let at = arrival_of(&demuxer, &event, arrived.at);
                    push(event, at)?;
                }
                deadline = Instant::now() + idle_timeout;
            }
            DatagramKind::Rtcp => match demuxer.push_rtcp(&arrived.datagram, arrived.at) {
                Ok(events) => {
                    for event in events {
                        let at = arrival_of(&demuxer, &event, arrived.at);
                        push(event, at)?;
                    }
                }
                Err(err) => tracing::warn!(error = ?err, "ignoring malformed RTCP datagram"),
            },
        }
        if demuxer.discontinuities() > discontinuities {
            discontinuities = demuxer.discontinuities();
            tracing::warn!(
                discontinuity_count = discontinuities,
                "RTP packets lost; frames are dropped until the next keyframe"
            );
        }
        tokio::select! {
            biased;
            _ = sleep_until(deadline) => break,
            maybe = packet_receiver.recv() => match maybe {
                Some(arrived) => next = Some(arrived),
                None => break,
            },
        }
    }
    for event in demuxer.finish()? {
        let at = arrival_of(&demuxer, &event, finished_at);
        push(event, at)?;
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

/// The writer anchors capture time to the first sample's arrival, so the time a
/// sample was held for its sender report must not count.
fn arrival_of(demuxer: &rtp::Demuxer, event: &MediaEvent, received_at: Timestamp) -> Timestamp {
    match event {
        MediaEvent::Video(VideoSample { pts, .. }) | MediaEvent::Audio(AudioSample { pts, .. }) => {
            demuxer.arrival_of(*pts).unwrap_or(received_at)
        }
        _ => received_at,
    }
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

    use bytes::{BufMut, Bytes, BytesMut};
    use mediapack::{
        mpegts,
        rtp::{Destination, Muxer, MuxerOptions},
    };
    use moqt::{RequestErrorCode, TerminationErrorCode};
    use tokio::time::timeout;

    use super::*;
    use crate::{
        listen::{test_options, wall_clock},
        test_support::{CapturedLogs, Refuse, RefusingRelay, TEST_TIMEOUT},
    };

    const FIXTURE_TS: &[u8] = include_bytes!("../../../../crates/mediapack/fixtures/testsrc.ts");
    const BASE_TIME_US: u64 = 1_700_000_000_000_000;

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

    fn first_packet(packets: &[rtp::StreamPacket], kind: rtp::MediaKind) -> &rtp::StreamPacket {
        packets
            .iter()
            .find(|packet| packet.kind == kind)
            .expect("fixture has the stream")
    }

    fn rtp_ssrc(data: &[u8]) -> u32 {
        u32::from_be_bytes(data[8..12].try_into().unwrap())
    }

    fn rtp_timestamp(data: &[u8]) -> u32 {
        u32::from_be_bytes(data[4..8].try_into().unwrap())
    }

    /// A reduced-size RTCP sender report (RFC 3550 §6.4.1).
    fn sender_report(ssrc: u32, wallclock: Timestamp, rtp_timestamp: u32) -> Bytes {
        const NTP_UNIX_OFFSET_SECONDS: u64 = 2_208_988_800;
        let micros = wallclock.micros();
        let seconds = micros / 1_000_000 + NTP_UNIX_OFFSET_SECONDS;
        let fraction = ((micros % 1_000_000) << 32) / 1_000_000;
        let mut packet = BytesMut::new();
        packet.put_u8(0x80);
        packet.put_u8(200);
        packet.put_u16(6);
        packet.put_u32(ssrc);
        packet.put_u64((seconds << 32) | fraction);
        packet.put_u32(rtp_timestamp);
        packet.put_u32(0);
        packet.put_u32(0);
        packet.freeze()
    }

    fn at(base: Timestamp, offset_us: u64) -> Timestamp {
        Timestamp::from_micros(base.micros() + offset_us)
    }

    /// Video datagrams of the fixture, stamped on arrival.
    fn video_datagrams(packets: &[rtp::StreamPacket]) -> impl Iterator<Item = Arrived> + '_ {
        packets
            .iter()
            .filter(|packet| packet.kind == rtp::MediaKind::Video)
            .map(|packet| Arrived {
                at: wall_clock(),
                datagram: packet.data.clone(),
                kind: DatagramKind::Rtp,
            })
    }

    /// Serves the datagrams sent to the returned sender through the relay.
    fn serve_through(relay: &RefusingRelay, retry_delays: RetryDelays) -> mpsc::Sender<Arrived> {
        let (_, description) = muxed_fixture();
        let (sender, packet_receiver) = mpsc::channel(CHANNEL_CAPACITY);
        let options = test_options(Some(relay.target()));
        tokio::spawn(async move {
            serve(
                &description,
                packet_receiver,
                vec!["anon".to_string(), "rtp".to_string()],
                &options,
                retry_delays,
            )
            .await
        });
        sender
    }

    /// Sends one datagram and waits until the gateway logs the relay's
    /// refusal of it as `outcome`.
    async fn turned_away_once(
        sender: &mpsc::Sender<Arrived>,
        datagram: Arrived,
        relay: &mut RefusingRelay,
        logs: &CapturedLogs,
        outcome: &str,
    ) {
        let logged_before = logs.text().matches(outcome).count();
        sender.send(datagram).await.unwrap();
        let setup = timeout(TEST_TIMEOUT, relay.client_setups.recv()).await;
        assert!(
            matches!(setup, Ok(Some(()))),
            "the stream never reached the relay"
        );
        let logged = async {
            while logs.text().matches(outcome).count() == logged_before {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        };
        timeout(TEST_TIMEOUT, logged)
            .await
            .unwrap_or_else(|_| panic!("the gateway never logged {outcome:?}"));
    }

    #[tokio::test]
    async fn the_hold_for_a_sender_report_does_not_delay_the_first_arrival_time() {
        // Arrange: no report ever comes, and the second datagram ends the hold
        let (packets, description) = muxed_fixture();
        let base = Timestamp::from_micros(BASE_TIME_US);
        let mut arrived = packets
            .iter()
            .filter(|packet| packet.kind == rtp::MediaKind::Video)
            .enumerate()
            .map(|(index, packet)| Arrived {
                at: at(base, index.min(1) as u64 * 1_500_000),
                datagram: packet.data.clone(),
                kind: DatagramKind::Rtp,
            });
        let first = arrived.next().unwrap();
        let (sender, mut packet_receiver) = mpsc::channel(packets.len());
        for arrived in arrived {
            sender.send(arrived).await.unwrap();
        }
        drop(sender);
        let demuxer = rtp::Demuxer::new(&description).unwrap();
        let mut published = Vec::new();

        // Act
        let result = pump(
            demuxer,
            first,
            &mut packet_receiver,
            IDLE_TIMEOUT,
            "test",
            |event, at| {
                if let MediaEvent::Video(sample) = event {
                    published.push((sample.pts, at));
                }
                Ok(())
            },
        )
        .await;

        // Assert
        assert!(result.unwrap().is_none());
        assert_eq!(published.first(), Some(&(Timestamp::ZERO, base)));
    }

    #[tokio::test]
    async fn a_sender_report_moves_the_later_audio_by_its_capture_time() {
        // Arrange: audio starts 2 s after video, and each is followed by its report
        let (packets, description) = muxed_fixture();
        let base = Timestamp::from_micros(BASE_TIME_US);
        let mut arrived = Vec::new();
        for (kind, offset_us) in [
            (rtp::MediaKind::Video, 0),
            (rtp::MediaKind::Audio, 2_000_000),
        ] {
            let at = at(base, offset_us);
            let data = &first_packet(&packets, kind).data;
            let report = sender_report(rtp_ssrc(data), at, rtp_timestamp(data));
            arrived.extend(
                packets
                    .iter()
                    .filter(|packet| packet.kind == kind)
                    .map(|packet| Arrived {
                        at,
                        datagram: packet.data.clone(),
                        kind: DatagramKind::Rtp,
                    }),
            );
            arrived.push(Arrived {
                at,
                datagram: report,
                kind: DatagramKind::Rtcp,
            });
        }
        let first = arrived.remove(0);
        let (sender, mut packet_receiver) = mpsc::channel(arrived.len());
        for arrived in arrived {
            sender.send(arrived).await.unwrap();
        }
        drop(sender);
        let (mut video_pts, mut audio_pts) = (None, None);

        // Act
        let result = pump(
            rtp::Demuxer::new(&description).unwrap(),
            first,
            &mut packet_receiver,
            IDLE_TIMEOUT,
            "test",
            |event, _| {
                match event {
                    MediaEvent::Video(sample) => _ = video_pts.get_or_insert(sample.pts),
                    MediaEvent::Audio(sample) => _ = audio_pts.get_or_insert(sample.pts),
                    _ => {}
                }
                Ok(())
            },
        )
        .await;

        // Assert
        assert!(result.unwrap().is_none());
        assert_eq!(
            audio_pts
                .unwrap()
                .micros()
                .checked_sub(video_pts.unwrap().micros()),
            Some(2_000_000)
        );
    }

    #[tokio::test]
    async fn rtcp_alone_does_not_start_a_stream() {
        // Arrange
        let (_, description) = muxed_fixture();
        let (sender, mut packet_receiver) = mpsc::channel(4);
        let base = Timestamp::from_micros(BASE_TIME_US);
        sender
            .send(Arrived {
                at: base,
                datagram: sender_report(7, base, 0),
                kind: DatagramKind::Rtcp,
            })
            .await
            .unwrap();
        drop(sender);
        let mut demuxer = rtp::Demuxer::new(&description).unwrap();

        // Act
        let first = next_rtp(&mut demuxer, &mut packet_receiver).await;

        // Assert
        assert!(first.is_none());
    }

    #[tokio::test]
    async fn rtcp_datagrams_do_not_keep_a_stream_alive() {
        // Arrange
        let (packets, description) = muxed_fixture();
        let base = Timestamp::from_micros(BASE_TIME_US);
        let video = first_packet(&packets, rtp::MediaKind::Video);
        let first = Arrived {
            at: base,
            datagram: video.data.clone(),
            kind: DatagramKind::Rtp,
        };
        let (sender, mut packet_receiver) = mpsc::channel(64);
        let report = sender_report(7, base, 0);
        let rtcp_sender = tokio::spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_millis(20)).await;
                if sender
                    .send(Arrived {
                        at: base,
                        datagram: report.clone(),
                        kind: DatagramKind::Rtcp,
                    })
                    .await
                    .is_err()
                {
                    break;
                }
            }
        });
        let demuxer = rtp::Demuxer::new(&description).unwrap();

        // Act
        let result = tokio::time::timeout(
            Duration::from_millis(500),
            pump(
                demuxer,
                first,
                &mut packet_receiver,
                Duration::from_millis(100),
                "test",
                |_, _| Ok(()),
            ),
        )
        .await;

        // Assert
        rtcp_sender.abort();
        assert!(
            result
                .expect("RTCP must not reset the idle timeout")
                .unwrap()
                .is_none()
        );
    }

    #[tokio::test]
    async fn rtcp_report_with_another_ssrc_does_not_restart_the_sender() {
        // Arrange
        let (packets, description) = muxed_fixture();
        let base = Timestamp::from_micros(BASE_TIME_US);
        let video = first_packet(&packets, rtp::MediaKind::Video);
        let first = Arrived {
            at: base,
            datagram: video.data.clone(),
            kind: DatagramKind::Rtp,
        };
        let (sender, mut packet_receiver) = mpsc::channel(4);
        sender
            .send(Arrived {
                at: at(base, 1_000),
                datagram: sender_report(0xDEAD_BEEF, at(base, 1_000), 0),
                kind: DatagramKind::Rtcp,
            })
            .await
            .unwrap();
        drop(sender);
        let demuxer = rtp::Demuxer::new(&description).unwrap();

        // Act
        let result = pump(
            demuxer,
            first,
            &mut packet_receiver,
            Duration::from_millis(100),
            "test",
            |_, _| Ok(()),
        )
        .await;

        // Assert
        assert!(result.unwrap().is_none());
    }

    #[tokio::test]
    async fn a_stream_the_relay_refused_reaches_it_again_only_once_the_hold_ends() {
        for (name, refuse) in [
            (
                "rtp-refused-token",
                Refuse::ClientSetup(TerminationErrorCode::Unauthorized),
            ),
            (
                "rtp-refused-namespace",
                Refuse::PublishNamespace(RequestErrorCode::Unauthorized),
            ),
        ] {
            // Arrange
            let (logs, _capture) = CapturedLogs::start();
            let hold = Duration::from_secs(1);
            let mut relay = RefusingRelay::spawn(name, refuse);
            let sender = serve_through(
                &relay,
                RetryDelays {
                    refusal: hold,
                    failure_min: Duration::ZERO,
                    failure_max: Duration::ZERO,
                },
            );
            let (packets, _) = muxed_fixture();
            let mut datagrams = video_datagrams(&packets);
            turned_away_once(
                &sender,
                datagrams.next().unwrap(),
                &mut relay,
                &logs,
                "RTP stream refused by the relay",
            )
            .await;

            // Act
            sender.send(datagrams.next().unwrap()).await.unwrap();
            let during_the_hold = timeout(hold / 2, relay.client_setups.recv()).await;
            tokio::time::sleep(hold).await;
            sender.send(datagrams.next().unwrap()).await.unwrap();
            let after_the_hold = timeout(TEST_TIMEOUT, relay.client_setups.recv()).await;

            // Assert
            assert!(
                during_the_hold.is_err(),
                "{name}: a datagram during the hold reached the relay"
            );
            assert!(
                matches!(after_the_hold, Ok(Some(()))),
                "{name}: a datagram after the hold did not reach the relay"
            );
        }
    }

    #[tokio::test]
    async fn a_relay_session_that_fails_to_open_is_retried_after_a_doubling_capped_delay() {
        for (name, refuse) in [
            (
                "rtp-setup-internal-error",
                Refuse::ClientSetup(TerminationErrorCode::InternalError),
            ),
            (
                "rtp-namespace-internal-error",
                Refuse::PublishNamespace(RequestErrorCode::InternalError),
            ),
            (
                "rtp-namespace-timeout",
                Refuse::PublishNamespace(RequestErrorCode::Timeout),
            ),
        ] {
            // Arrange
            let (logs, _capture) = CapturedLogs::start();
            let first_delay = Duration::from_millis(400);
            let mut relay = RefusingRelay::spawn(name, refuse);
            let sender = serve_through(
                &relay,
                RetryDelays {
                    refusal: REFUSAL_HOLD,
                    failure_min: first_delay,
                    failure_max: first_delay * 3 / 2,
                },
            );
            let (packets, _) = muxed_fixture();
            let mut datagrams = video_datagrams(&packets);
            let failed = "RTP relay session failed to open";
            turned_away_once(
                &sender,
                datagrams.next().unwrap(),
                &mut relay,
                &logs,
                failed,
            )
            .await;

            // Act
            sender.send(datagrams.next().unwrap()).await.unwrap();
            let during_the_first_delay = timeout(first_delay / 2, relay.client_setups.recv()).await;
            tokio::time::sleep(first_delay).await;
            turned_away_once(
                &sender,
                datagrams.next().unwrap(),
                &mut relay,
                &logs,
                failed,
            )
            .await;
            tokio::time::sleep(first_delay * 9 / 8).await;
            sender.send(datagrams.next().unwrap()).await.unwrap();
            let during_the_second_delay =
                timeout(first_delay / 4, relay.client_setups.recv()).await;
            tokio::time::sleep(first_delay / 2).await;
            sender.send(datagrams.next().unwrap()).await.unwrap();
            let after_the_second_delay = timeout(TEST_TIMEOUT, relay.client_setups.recv()).await;

            // Assert
            assert!(
                during_the_first_delay.is_err(),
                "{name}: a datagram during the first delay reached the relay"
            );
            assert!(
                during_the_second_delay.is_err(),
                "{name}: a datagram during the doubled delay reached the relay"
            );
            assert!(
                matches!(after_the_second_delay, Ok(Some(()))),
                "{name}: a datagram after the doubled delay did not reach the relay"
            );
        }
    }

    #[tokio::test]
    async fn a_relay_session_that_ends_cleanly_resets_the_retry_delay() {
        // Arrange: the relay refuses the first session, serves the second, and
        // refuses the third, which a new SSRC opens as the second ends
        let (logs, _capture) = CapturedLogs::start();
        let first_delay = Duration::from_millis(300);
        let mut relay = RefusingRelay::spawn(
            "rtp-delay-reset",
            Refuse::EveryOtherClientSetup(TerminationErrorCode::InternalError),
        );
        let sender = serve_through(
            &relay,
            RetryDelays {
                refusal: REFUSAL_HOLD,
                failure_min: first_delay,
                failure_max: Duration::from_secs(60),
            },
        );
        let (packets, _) = muxed_fixture();
        let mut datagrams = video_datagrams(&packets);
        let failed = "RTP relay session failed to open";
        turned_away_once(
            &sender,
            datagrams.next().unwrap(),
            &mut relay,
            &logs,
            failed,
        )
        .await;
        tokio::time::sleep(first_delay * 4 / 3).await;
        let served = datagrams.next().unwrap();
        let mut restarted = datagrams.next().unwrap();
        let mut data = restarted.datagram.to_vec();
        let ssrc = rtp_ssrc(&data).wrapping_add(1);
        data[8..12].copy_from_slice(&ssrc.to_be_bytes());
        restarted.datagram = Bytes::from(data);

        // Act
        sender.send(served).await.unwrap();
        turned_away_once(&sender, restarted, &mut relay, &logs, failed).await;

        // Assert
        let output = logs.text();
        let retry_delays: Vec<&str> = output
            .split("retry_delay_ms=")
            .skip(1)
            .filter_map(|rest| rest.split_whitespace().next())
            .collect();
        assert_eq!(retry_delays, ["300", "300"], "{output}");
    }

    #[test]
    fn chooses_the_rtcp_port_from_sdp() {
        // Arrange
        let text = "v=0\n\
            m=audio 5006 RTP/AVP 97\n\
            a=rtpmap:97 MPEG4-GENERIC/48000/1\n\
            a=fmtp:97 mode=AAC-hbr;config=1188\n\
            a=rtcp:6000 IN IP4 127.0.0.1\n\
            m=audio 5008 RTP/AVP 9\n\
            a=rtpmap:9 G722/8000\n";
        let description = SessionDescription::parse(text).unwrap();

        // Act
        let ports: Vec<u16> = description.media.iter().map(rtcp_port).collect();

        // Assert
        assert_eq!(ports, [6000, 5009]);
    }

    #[tokio::test]
    async fn continues_without_reports_when_the_rtcp_port_cannot_be_bound() {
        // Arrange: an un-Reused socket occupies the RTCP port
        let occupied = std::net::UdpSocket::bind(("0.0.0.0", 0)).unwrap();
        let port = occupied.local_addr().unwrap().port();
        let text = format!(
            "v=0\nm=audio 0 RTP/AVP 97\n\
             a=rtpmap:97 MPEG4-GENERIC/48000/1\n\
             a=fmtp:97 mode=AAC-hbr;config=1188\n\
             a=rtcp:{port}\n"
        );
        let description = SessionDescription::parse(&text).unwrap();
        let (sender, _receiver) = mpsc::channel(4);
        let mut tasks = JoinSet::new();

        // Act
        spawn_listeners(&description, &sender, &mut tasks)
            .await
            .unwrap();

        // Assert: only the RTP listener is running
        assert_eq!(tasks.len(), 1);
    }

    #[tokio::test]
    async fn continues_without_reports_when_the_rtcp_port_is_another_stream_s_rtp_port() {
        // Arrange: both declared RTP ports are 0 and the RTCP port is also 0
        let text = "v=0\n\
            m=video 0 RTP/AVP 96\n\
            a=rtpmap:96 H264/90000\n\
            a=rtcp:0\n\
            m=audio 0 RTP/AVP 97\n\
            a=rtpmap:97 MPEG4-GENERIC/48000/1\n\
            a=fmtp:97 mode=AAC-hbr;config=1188\n\
            a=rtcp:0\n";
        let description = SessionDescription::parse(text).unwrap();
        let (sender, _receiver) = mpsc::channel(4);
        let mut tasks = JoinSet::new();

        // Act
        spawn_listeners(&description, &sender, &mut tasks)
            .await
            .unwrap();

        // Assert: both RTP listeners are running and no RTCP listener was added
        assert_eq!(tasks.len(), 2);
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
