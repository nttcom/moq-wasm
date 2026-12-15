use bytes::Bytes;
use mediapack::Timestamp;
use tokio::{net::UdpSocket, sync::mpsc};

use crate::listen::wall_clock;

const MAX_DATAGRAM: usize = 65_535;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum DatagramKind {
    Rtp,
    Rtcp,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum SocketKind {
    Rtp,
    Rtcp,
    /// RTP and RTCP share the socket; RFC 5761 §4 distinguishes them by the second octet.
    Muxed,
}

pub(super) struct Arrived {
    pub(super) at: Timestamp,
    pub(super) datagram: Bytes,
    pub(super) kind: DatagramKind,
}

pub(super) async fn receive_datagrams(
    socket: UdpSocket,
    socket_kind: SocketKind,
    packet_sender: mpsc::Sender<Arrived>,
) {
    let mut buffer = vec![0_u8; MAX_DATAGRAM];
    loop {
        let length = match socket.recv(&mut buffer).await {
            Ok(length) => length,
            Err(err) => {
                tracing::warn!(error = ?err, "RTP socket read failed");
                break;
            }
        };
        let at = wall_clock();
        let datagram = &buffer[..length];
        let kind = match socket_kind {
            SocketKind::Rtp => DatagramKind::Rtp,
            SocketKind::Rtcp => DatagramKind::Rtcp,
            SocketKind::Muxed if is_rtcp(datagram) => DatagramKind::Rtcp,
            SocketKind::Muxed => DatagramKind::Rtp,
        };
        let datagram = Bytes::copy_from_slice(datagram);
        if packet_sender
            .send(Arrived { at, datagram, kind })
            .await
            .is_err()
        {
            break;
        }
    }
}

/// RFC 5761 §4: with muxing the RTCP packet type in the second octet is
/// 192-223, while a valid RTP payload type (outside 64-95) with or without
/// the marker bit never lands there.
fn is_rtcp(datagram: &[u8]) -> bool {
    datagram
        .get(1)
        .is_some_and(|&octet| (192..=223).contains(&octet))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_rtcp_and_rtp_on_a_muxed_socket() {
        // Arrange
        let rtcp_sr = [0x80, 200, 0, 6];
        let rtcp_rr = [0x80, 201, 0, 1];
        let rtp_video = [0x80, 96, 0, 1];
        let rtp_marked_audio = [0x80, 0xE0, 0, 1];

        // Act / Assert
        assert!(is_rtcp(&rtcp_sr));
        assert!(is_rtcp(&rtcp_rr));
        assert!(!is_rtcp(&rtp_video));
        assert!(!is_rtcp(&rtp_marked_audio));
        assert!(!is_rtcp(&[]));
        assert!(!is_rtcp(&[0x80]));
    }
}
