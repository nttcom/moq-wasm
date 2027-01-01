use std::{
    future::Future,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    task::{Context, Poll, Waker},
};

use async_trait::async_trait;
use bytes::{Bytes, BytesMut};
use tokio::runtime::Handle;
use web_transport_quinn::generic::poll::SendStream as _;

use crate::modules::transport::{
    transport_send_stream::{TransportSendError, TransportSendStream},
    unwritten_chunks::UnwrittenChunks,
};

/// What a connection and its send streams share about closing it.
#[derive(Debug)]
pub(crate) struct CloseState {
    pub(crate) session: web_transport_quinn::Session,
    /// Set before the close is handed to web-transport-quinn.
    pub(crate) requested: AtomicBool,
    /// The runtime the session was set up on.
    pub(crate) runtime: Handle,
}

#[derive(Debug)]
pub struct WtSendStream {
    /// `None` only once `Drop` has taken it.
    send_stream: Option<web_transport_quinn::SendStream>,
    /// Set once `close` or `reset` ran, so `Drop` does not reset a stream
    /// already finished: quinn still accepts a reset until the FIN is
    /// acknowledged.
    ended: bool,
    /// quinn reports no end of a stream it reset.
    reset: bool,
    close_state: Arc<CloseState>,
}

impl WtSendStream {
    pub(crate) fn new(
        send_stream: web_transport_quinn::SendStream,
        close_state: Arc<CloseState>,
    ) -> Self {
        Self {
            send_stream: Some(send_stream),
            ended: false,
            reset: false,
            close_state,
        }
    }

    fn stream(&mut self) -> &mut web_transport_quinn::SendStream {
        let Some(send_stream) = self.send_stream.as_mut() else {
            unreachable!("only Drop takes the stream");
        };
        send_stream
    }
}

#[async_trait]
impl TransportSendStream for WtSendStream {
    async fn send(&mut self, buffer: &BytesMut) -> Result<(), TransportSendError> {
        self.stream()
            .write_all(buffer)
            .await
            .map_err(webtransport_write_error_to_transport_send_error)
    }

    async fn send_chunks(&mut self, chunks: &mut [Bytes]) -> Result<(), TransportSendError> {
        let mut unwritten = UnwrittenChunks::new(chunks);
        while let Some(rest) = unwritten.rest() {
            let written = self
                .stream()
                .write_chunks(rest)
                .await
                .map_err(webtransport_write_error_to_transport_send_error)?;
            unwritten.advance(written.chunks);
        }
        Ok(())
    }

    fn close(&mut self) -> Result<(), TransportSendError> {
        self.ended = true;
        self.stream()
            .finish()
            .map_err(|_| TransportSendError::ClosedStream)
    }

    async fn reset(&mut self, error_code: u64) -> Result<(), TransportSendError> {
        let error_code =
            u32::try_from(error_code).map_err(|source| TransportSendError::Transport {
                source: source.into(),
            })?;
        self.ended = true;
        self.stream()
            .reset(error_code)
            .map_err(|_| TransportSendError::ClosedStream)?;
        self.reset = true;
        Ok(())
    }

    fn set_priority(&mut self, priority: i32) -> Result<(), TransportSendError> {
        web_transport_quinn::SendStream::set_priority(self.stream(), priority)
            .map_err(|_| TransportSendError::ClosedStream)
    }

    fn poll_stopped(&mut self, cx: &mut Context<'_>) -> Poll<Option<u64>> {
        if self.reset {
            return Poll::Ready(None);
        }
        self.stream().poll_closed(cx).map(|closed| match closed {
            Err(web_transport_quinn::WriteError::Stopped(code)) => Some(u64::from(code)),
            Err(web_transport_quinn::WriteError::InvalidStopped(code)) => Some(code.into_inner()),
            Ok(()) | Err(_) => None,
        })
    }

    fn is_stopped(&mut self) -> bool {
        if self.reset {
            return true;
        }
        let stopped = std::pin::pin!(self.stream().stopped());
        stopped
            .poll(&mut Context::from_waker(Waker::noop()))
            .is_ready()
    }
}

/// A stream dropped before `close` or `reset` is reset with code 0: the
/// quinn stream underneath would finish it, making a partial subgroup look
/// complete to the peer (draft-14 §10.4.3).
///
/// Once the connection's close is requested, the stream is kept open instead
/// until the connection has closed: web-transport-quinn sends the close code
/// later, and a peer that first sees the draft-18 control stream end closes
/// for a PROTOCOL_VIOLATION (§3.3) and reports no code.
impl Drop for WtSendStream {
    fn drop(&mut self) {
        if self.ended {
            return;
        }
        let Some(mut send_stream) = self.send_stream.take() else {
            return;
        };
        if !self.close_state.requested.load(Ordering::Acquire) {
            let _ = send_stream.reset(0);
            return;
        }
        let session = self.close_state.session.clone();
        self.close_state.runtime.spawn(async move {
            session.closed().await;
            drop(send_stream);
        });
    }
}

fn webtransport_write_error_to_transport_send_error(
    error: web_transport_quinn::WriteError,
) -> TransportSendError {
    match error {
        web_transport_quinn::WriteError::Stopped(code) => TransportSendError::Stopped {
            code: Some(u64::from(code)),
        },
        // A peer's quinn RecvStream sends STOP_SENDING(0) without the WebTransport code mapping
        // when dropped, so a code outside the WebTransport range is still a STOP_SENDING.
        web_transport_quinn::WriteError::InvalidStopped(code) => TransportSendError::Stopped {
            code: Some(code.into_inner()),
        },
        web_transport_quinn::WriteError::SessionError(error) => TransportSendError::SessionError {
            reason: error.to_string(),
        },
        web_transport_quinn::WriteError::ClosedStream => TransportSendError::ClosedStream,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::modules::{
        test_support::{WRITTEN, within, written_uni_stream},
        transport::{qmux::in_memory::read_to_end, read_error::ReadError},
    };

    #[test]
    fn stop_sending_outside_webtransport_code_range_is_stopped_by_peer() {
        // Arrange
        let error = web_transport_quinn::WriteError::InvalidStopped(quinn::VarInt::from_u32(0));

        // Act
        let mapped = webtransport_write_error_to_transport_send_error(error);

        // Assert
        assert!(matches!(
            mapped,
            TransportSendError::Stopped { code: Some(0) }
        ));
    }

    #[tokio::test]
    async fn a_stream_dropped_before_close_is_reset() {
        // Arrange
        let mut stream = written_uni_stream("wt-drop-reset", "https", "/moq").await;

        // Act
        drop(stream.sender);

        // Assert: the peer does not take the partial data for a complete stream
        let read = within(read_to_end(&mut stream.receiver)).await;
        assert_eq!(read, Err(ReadError::Reset(0)));
    }

    // One runtime thread: the drop runs before the task that sends the close
    // code does.
    #[tokio::test]
    async fn a_stream_dropped_after_the_connection_close_is_not_reset_ahead_of_it() {
        // Arrange
        let mut stream = written_uni_stream("wt-drop-after-close", "https", "/moq").await;

        // Act
        stream.connections.0.close(3, "bad peer");
        drop(stream.sender);

        // Assert
        let read = within(read_to_end(&mut stream.receiver)).await;
        assert_eq!(read, Err(ReadError::ConnectionLost));
    }

    #[tokio::test]
    async fn a_stream_dropped_after_close_ends_with_fin() {
        // Arrange
        let mut stream = written_uni_stream("wt-close-fin", "https", "/moq").await;

        // Act
        stream.sender.close().unwrap();
        drop(stream.sender);

        // Assert
        let read = within(read_to_end(&mut stream.receiver)).await;
        assert_eq!(read, Ok(WRITTEN.to_vec()));
    }
}
