use std::task::Poll;

use quinn::{self, RecvStream};
use tokio::io::ReadBuf;

use crate::modules::transport::{
    read_error::ReadError, transport_receive_stream::TransportReceiveStream,
};

#[derive(Debug)]
pub struct QUICReceiveStream {
    pub(crate) recv_stream: RecvStream,
}

impl TransportReceiveStream for QUICReceiveStream {
    fn poll_read(
        &mut self,
        cx: &mut std::task::Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<Result<(), ReadError>> {
        self.recv_stream.poll_read_buf(cx, buf).map_err(read_error)
    }

    fn stop(&mut self, error_code: u64) {
        let Ok(error_code) = quinn::VarInt::try_from(error_code) else {
            tracing::debug!(error_code, "STOP_SENDING code out of range");
            return;
        };
        let _ = self.recv_stream.stop(error_code);
    }
}

fn read_error(error: quinn::ReadError) -> ReadError {
    match error {
        quinn::ReadError::ClosedStream => ReadError::Closed,
        quinn::ReadError::Reset(code) => ReadError::Reset(code.into_inner()),
        quinn::ReadError::ConnectionLost(_) => ReadError::ConnectionLost,
        // Nothing can resume these, so the stream ends like a closed one: a
        // rejected 0-RTT stream has no data, and an ordered read after an
        // unordered one stays out of order.
        error @ (quinn::ReadError::ZeroRttRejected | quinn::ReadError::IllegalOrderedRead) => {
            tracing::debug!(%error, "stream read ended");
            ReadError::Closed
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_reset_carries_the_application_code() {
        // Arrange
        let error = quinn::ReadError::Reset(quinn::VarInt::from_u32(7));

        // Act
        let mapped = read_error(error);

        // Assert
        assert_eq!(mapped, ReadError::Reset(7));
    }

    #[test]
    fn a_rejected_0rtt_stream_ends_the_stream() {
        // Arrange
        let error = quinn::ReadError::ZeroRttRejected;

        // Act
        let mapped = read_error(error);

        // Assert
        assert_eq!(mapped, ReadError::Closed);
    }

    #[test]
    fn an_ordered_read_after_an_unordered_one_ends_the_stream() {
        // Arrange
        let error = quinn::ReadError::IllegalOrderedRead;

        // Act
        let mapped = read_error(error);

        // Assert
        assert_eq!(mapped, ReadError::Closed);
    }
}
