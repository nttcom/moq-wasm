use bytes::Bytes;
use mediapack::Timestamp;
use tokio::{net::UdpSocket, sync::mpsc};

use crate::listen::wall_clock;

const MAX_DATAGRAM: usize = 65_535;

pub(super) struct Arrived {
    pub(super) at: Timestamp,
    pub(super) datagram: Bytes,
}

pub(super) async fn receive_datagrams(socket: UdpSocket, packet_sender: mpsc::Sender<Arrived>) {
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
        let datagram = Bytes::copy_from_slice(&buffer[..length]);
        if packet_sender.send(Arrived { at, datagram }).await.is_err() {
            break;
        }
    }
}
