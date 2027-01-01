//! A transport that records what this side does to a request stream, and holds
//! a write until the test lets it complete.

use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    task::{Context, Poll},
};

use async_trait::async_trait;
use bytes::BytesMut;
use tokio::{io::ReadBuf, sync::Notify};

use crate::modules::{
    test_support::{
        StallingSendStream,
        connection_wrapper::{ConnectionWrapper, SendStreamWrapper},
    },
    transport::{
        read_error::ReadError,
        transport_connection::{BoxedConnection, BoxedReceiveStream, BoxedSendStream},
        transport_receive_stream::TransportReceiveStream,
        transport_send_stream::TransportSendError,
    },
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum End {
    Fin,
    Reset(u64),
}

#[derive(Debug, Default)]
pub(crate) struct Probe {
    pub(crate) accepted: AtomicBool,
    pub(crate) written: Mutex<Vec<BytesMut>>,
    pub(crate) ends: Mutex<Vec<End>>,
    /// The next write reaches the peer and then waits for `release`.
    pub(crate) hold_next: AtomicBool,
    pub(crate) release: Notify,
    pub(crate) stops: Mutex<Vec<u64>>,
    /// The task dropped the receiving half.
    pub(crate) reader_dropped: AtomicBool,
}

impl Probe {
    fn end(&self, end: End) {
        self.ends.lock().unwrap().push(end);
    }
}

/// `inner`, recording what is done to it in `probe`.
pub(crate) fn recorded_send(inner: BoxedSendStream, probe: &Arc<Probe>) -> BoxedSendStream {
    Box::new(RecordedSend {
        inner,
        probe: probe.clone(),
    })
}

/// A send stream that goes nowhere, for a request the test makes up.
pub(crate) fn unconnected_send_stream(probe: &Arc<Probe>) -> BoxedSendStream {
    recorded_send(Box::new(StallingSendStream::default()), probe)
}

#[derive(Debug)]
pub(crate) struct RecordingTransport {
    pub(crate) inner: BoxedConnection,
    pub(crate) probe: Arc<Probe>,
}

#[async_trait]
impl ConnectionWrapper for RecordingTransport {
    fn inner(&self) -> &BoxedConnection {
        &self.inner
    }

    async fn accept_bi(&self) -> anyhow::Result<(BoxedSendStream, BoxedReceiveStream)> {
        let (send, receive) = self.inner.accept_bi().await?;
        self.probe.accepted.store(true, Ordering::SeqCst);
        Ok((
            recorded_send(send, &self.probe),
            Box::new(RecordedReceive {
                inner: receive,
                probe: self.probe.clone(),
            }),
        ))
    }
}

#[derive(Debug)]
struct RecordedSend {
    inner: BoxedSendStream,
    probe: Arc<Probe>,
}

#[async_trait]
impl SendStreamWrapper for RecordedSend {
    fn inner_mut(&mut self) -> &mut BoxedSendStream {
        &mut self.inner
    }

    async fn send(&mut self, buffer: &BytesMut) -> Result<(), TransportSendError> {
        self.inner.send(buffer).await?;
        self.probe.written.lock().unwrap().push(buffer.clone());
        if self.probe.hold_next.swap(false, Ordering::SeqCst) {
            self.probe.release.notified().await;
            // As a write blocked on flow control, it fails on STOP_SENDING.
            // Polled here, it would take the wake-up the stream task waits for.
            if self.inner.is_stopped() {
                return Err(TransportSendError::Stopped { code: None });
            }
        }
        Ok(())
    }

    fn close(&mut self) -> Result<(), TransportSendError> {
        self.probe.end(End::Fin);
        self.inner.close()
    }

    async fn reset(&mut self, error_code: u64) -> Result<(), TransportSendError> {
        self.probe.end(End::Reset(error_code));
        self.inner.reset(error_code).await
    }
}

#[derive(Debug)]
struct RecordedReceive {
    inner: BoxedReceiveStream,
    probe: Arc<Probe>,
}

impl TransportReceiveStream for RecordedReceive {
    fn poll_read<'a, 'b>(
        &mut self,
        cx: &mut Context<'a>,
        buf: &mut ReadBuf<'b>,
    ) -> Poll<Result<(), ReadError>> {
        self.inner.poll_read(cx, buf)
    }

    fn stop(&mut self, error_code: u64) {
        self.probe.stops.lock().unwrap().push(error_code);
        self.inner.stop(error_code);
    }
}

impl Drop for RecordedReceive {
    fn drop(&mut self) {
        self.probe.reader_dropped.store(true, Ordering::SeqCst);
    }
}
