use std::{
    sync::{Arc, Mutex},
    task::{Context, Poll},
};

use bytes::{Buf, Bytes, BytesMut};
use futures::task::AtomicWaker;
use tokio::io::ReadBuf;

use super::{
    frame::{Frame, ProtocolError, TransportErrorCode},
    session_state::{Command, SessionState},
    stream_id::StreamKind,
};
use crate::modules::transport::{
    read_error::ReadError, transport_receive_stream::TransportReceiveStream,
};

#[cfg(test)]
mod model_based_tests;

pub(crate) struct ReceiveShared {
    state: Mutex<ReceiveState>,
    waker: AtomicWaker,
}

struct ReceiveState {
    /// One buffer for all frames: kept apart, a frame of one byte would take a
    /// queue entry and keep the whole record it came in.
    unread: BytesMut,
    received: u64,
    consumed: u64,
    advertised: u64,
    window: u64,
    final_size: Option<u64>,
    reset_code: Option<u64>,
    connection_lost: bool,
    abandoned: bool,
}

pub(crate) struct Received {
    pub(crate) counted: u64,
    pub(crate) discarded: u64,
    pub(crate) ended: bool,
    pub(crate) freed: bool,
}

impl ReceiveShared {
    pub(crate) fn new(window: u64) -> Self {
        Self {
            state: Mutex::new(ReceiveState {
                unread: BytesMut::new(),
                received: 0,
                consumed: 0,
                advertised: window,
                window,
                final_size: None,
                reset_code: None,
                connection_lost: false,
                abandoned: false,
            }),
            waker: AtomicWaker::new(),
        }
    }

    pub(crate) fn push(
        &self,
        offset: u64,
        data: Bytes,
        fin: bool,
    ) -> Result<Received, ProtocolError> {
        let mut state = self.state.lock().expect("receive stream lock");
        if offset != state.received {
            return Err(ProtocolError::new(
                TransportErrorCode::ProtocolViolation,
                format!(
                    "STREAM data at offset {offset} does not follow the {} bytes received",
                    state.received
                ),
            ));
        }
        let end = offset + data.len() as u64;
        if let Some(final_size) = state.final_size
            && (end > final_size || (fin && end != final_size))
        {
            return Err(ProtocolError::new(
                TransportErrorCode::FinalSizeError,
                "STREAM data beyond the final size",
            ));
        }
        if end > state.advertised {
            return Err(ProtocolError::new(
                TransportErrorCode::FlowControlError,
                format!(
                    "STREAM data up to {end} exceeds the window {}",
                    state.advertised
                ),
            ));
        }
        let counted = data.len() as u64;
        state.received = end;
        if fin {
            state.final_size = Some(end);
        }
        let mut discarded = 0;
        if state.abandoned {
            state.consumed = end;
            discarded = counted;
        } else {
            state.unread.extend_from_slice(&data);
        }
        let ended = state.final_size == Some(end);
        let freed = ended && state.abandoned;
        drop(state);
        self.waker.wake();
        Ok(Received {
            counted,
            discarded,
            ended,
            freed,
        })
    }

    pub(crate) fn reset(
        &self,
        error_code: u64,
        final_size: u64,
    ) -> Result<Received, ProtocolError> {
        let mut state = self.state.lock().expect("receive stream lock");
        if final_size < state.received || state.final_size.is_some_and(|known| known != final_size)
        {
            return Err(ProtocolError::new(
                TransportErrorCode::FinalSizeError,
                "RESET_STREAM final size disagrees with the data received",
            ));
        }
        // RFC 9000 §4.5: the final size is flow-control credit the stream consumed.
        if final_size > state.advertised {
            return Err(ProtocolError::new(
                TransportErrorCode::FlowControlError,
                format!(
                    "RESET_STREAM final size {final_size} exceeds the window {}",
                    state.advertised
                ),
            ));
        }
        let counted = final_size - state.received;
        let discarded = final_size - state.consumed;
        let freed = state.abandoned;
        state.received = final_size;
        state.consumed = final_size;
        state.final_size = Some(final_size);
        if state.reset_code.is_none() {
            state.reset_code = Some(error_code);
        }
        state.unread = BytesMut::new();
        drop(state);
        self.waker.wake();
        Ok(Received {
            counted,
            discarded,
            ended: true,
            freed,
        })
    }

    pub(crate) fn connection_lost(&self) {
        self.state
            .lock()
            .expect("receive stream lock")
            .connection_lost = true;
        self.waker.wake();
    }

    #[cfg(test)]
    pub(crate) fn is_connection_lost(&self) -> bool {
        self.state
            .lock()
            .expect("receive stream lock")
            .connection_lost
    }
}

pub(crate) struct QmuxReceiveStream {
    stream_id: u64,
    session: Arc<SessionState>,
    shared: Arc<ReceiveShared>,
    stop_sent: bool,
}

impl QmuxReceiveStream {
    pub(crate) fn open(session: &Arc<SessionState>, stream_id: u64, window: u64) -> Self {
        Self {
            stream_id,
            shared: session.register_receive_stream(stream_id, window),
            session: session.clone(),
            stop_sent: false,
        }
    }

    fn ended(&self) -> bool {
        let state = self.shared.state.lock().expect("receive stream lock");
        state.reset_code.is_some() || state.final_size == Some(state.received)
    }

    fn send_stop_sending(&mut self, error_code: u64) {
        self.stop_sent = true;
        let _ = self
            .session
            .commands
            .send(Command::Frame(Frame::StopSending {
                stream_id: self.stream_id,
                error_code,
            }));
    }
}

impl std::fmt::Debug for QmuxReceiveStream {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("QmuxReceiveStream")
            .field("stream_id", &self.stream_id)
            .finish()
    }
}

impl TransportReceiveStream for QmuxReceiveStream {
    fn poll_read(
        &mut self,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<Result<(), ReadError>> {
        self.shared.waker.register(cx.waker());
        let mut state = self.shared.state.lock().expect("receive stream lock");
        if let Some(code) = state.reset_code {
            return Poll::Ready(Err(ReadError::Reset(code)));
        }
        if state.unread.is_empty() {
            if state.final_size == Some(state.received) {
                return Poll::Ready(Ok(()));
            }
            if state.connection_lost {
                return Poll::Ready(Err(ReadError::ConnectionLost));
            }
            return Poll::Pending;
        }
        let length = state.unread.len().min(buf.remaining());
        buf.put_slice(&state.unread[..length]);
        state.unread.advance(length);
        if state.unread.is_empty() {
            // An idle stream keeps no buffer.
            state.unread = BytesMut::new();
        }
        state.consumed += length as u64;
        let grant = replenish(&mut state);
        drop(state);
        if let Some(maximum) = grant {
            let _ = self
                .session
                .commands
                .send(Command::Frame(Frame::MaxStreamData {
                    stream_id: self.stream_id,
                    maximum,
                }));
        }
        self.session.consumed(length as u64);
        Poll::Ready(Ok(()))
    }

    fn stop(&mut self, error_code: u64) {
        if !self.stop_sent && !self.ended() {
            self.send_stop_sending(error_code);
        }
    }
}

fn replenish(state: &mut ReceiveState) -> Option<u64> {
    if state.final_size.is_some() || state.advertised - state.consumed > state.window / 2 {
        return None;
    }
    state.advertised = state.consumed + state.window;
    Some(state.advertised)
}

impl Drop for QmuxReceiveStream {
    fn drop(&mut self) {
        let mut state = self.shared.state.lock().expect("receive stream lock");
        state.abandoned = true;
        let discarded = std::mem::take(&mut state.unread).len() as u64;
        state.consumed += discarded;
        let ended = state.reset_code.is_some() || state.final_size == Some(state.received);
        drop(state);
        if discarded > 0 {
            self.session.consumed(discarded);
        }
        if !ended {
            if !self.stop_sent {
                self.send_stop_sending(0);
            }
        } else if !self.session.role.opened_by_me(self.stream_id) {
            self.session
                .release_peer_stream(StreamKind::of(self.stream_id));
        }
    }
}

#[cfg(test)]
mod tests {
    use std::task::Waker;

    use tokio::sync::mpsc;

    use super::*;
    use crate::modules::transport::qmux::{
        stream_id::Role, transport_parameters::TransportParameters,
    };

    #[test]
    fn frames_of_one_byte_wait_in_one_buffer() {
        // Arrange
        const FRAMES: u64 = 100;
        let (commands, _commands) = mpsc::unbounded_channel();
        let parameters = TransportParameters {
            initial_max_data: FRAMES,
            ..TransportParameters::default()
        };
        let session = Arc::new(SessionState::new(Role::Server, parameters, commands));
        let mut stream = QmuxReceiveStream::open(&session, 0, FRAMES);
        let shared = stream.shared.clone();

        // Act
        for offset in 0..FRAMES {
            let data = Bytes::from(vec![offset as u8]);
            shared.push(offset, data, false).unwrap();
        }

        // Assert: one read returns them all
        let mut buffer = [0; 2 * FRAMES as usize];
        let mut read = ReadBuf::new(&mut buffer);
        let polled = stream.poll_read(&mut Context::from_waker(Waker::noop()), &mut read);
        assert!(matches!(polled, Poll::Ready(Ok(()))));
        assert_eq!(read.filled(), Vec::from_iter(0..FRAMES as u8));
    }
}
