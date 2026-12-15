use std::{
    fmt,
    sync::Arc,
    task::{Context, Poll},
};

use async_trait::async_trait;
use bytes::BytesMut;
use tokio::sync::watch;

use super::in_memory_draft18_sessions_wrapping;
use crate::{
    Session,
    modules::{
        moqt::version::draft18::messages::{PUBLISH_DONE, take_message},
        transport::{
            application_protocol::NegotiatedProtocol,
            transport_addresses::TransportAddresses,
            transport_connection::{
                BoxedConnection, BoxedReceiveStream, BoxedSendStream, DatagramDelivery,
                TransportClose, TransportConnection,
            },
            transport_send_stream::{TransportSendError, TransportSendStream},
            transport_stats::TransportStats,
        },
    },
};

#[derive(Clone, Copy)]
pub(crate) enum DeferredSendKind {
    Reset,
    PublishDone,
}

#[derive(Debug)]
pub(crate) struct SendGate {
    open: watch::Sender<bool>,
}

impl SendGate {
    fn new() -> Self {
        Self {
            open: watch::channel(false).0,
        }
    }

    pub(crate) fn open(&self) {
        self.open.send_replace(true);
    }

    async fn wait(&self) {
        let mut open = self.open.subscribe();
        let _ = open.wait_for(|open| *open).await;
    }
}

pub(crate) async fn in_memory_draft18_sessions_deferring(
    kind: DeferredSendKind,
) -> (Session, Session, Arc<SendGate>) {
    let gate = Arc::new(SendGate::new());
    let client_gate = gate.clone();
    let (client, server) = in_memory_draft18_sessions_wrapping(move |inner| {
        Box::new(DeferredSendTransport {
            inner,
            gate: client_gate,
            kind,
        })
    })
    .await;
    (client, server, gate)
}

struct DeferredSendTransport {
    inner: BoxedConnection,
    gate: Arc<SendGate>,
    kind: DeferredSendKind,
}

impl fmt::Debug for DeferredSendTransport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DeferredSendTransport")
            .finish_non_exhaustive()
    }
}

#[async_trait]
impl TransportConnection for DeferredSendTransport {
    async fn closed(&self) -> TransportClose {
        self.inner.closed().await
    }

    fn close(&self, code: u32, reason: &str) {
        self.inner.close(code, reason);
    }

    async fn open_bi(&self) -> anyhow::Result<(BoxedSendStream, BoxedReceiveStream)> {
        let (send, receive) = self.inner.open_bi().await?;
        Ok((
            Box::new(DeferredSendStream {
                inner: Some(send),
                gate: self.gate.clone(),
                kind: self.kind,
            }),
            receive,
        ))
    }

    async fn try_open_bi(&self) -> anyhow::Result<Option<(BoxedSendStream, BoxedReceiveStream)>> {
        Ok(self.inner.try_open_bi().await?.map(|(send, receive)| {
            (
                Box::new(DeferredSendStream {
                    inner: Some(send),
                    gate: self.gate.clone(),
                    kind: self.kind,
                }) as BoxedSendStream,
                receive,
            )
        }))
    }

    async fn accept_bi(&self) -> anyhow::Result<(BoxedSendStream, BoxedReceiveStream)> {
        self.inner.accept_bi().await
    }

    async fn open_uni(&self) -> anyhow::Result<BoxedSendStream> {
        self.inner.open_uni().await
    }

    async fn accept_uni(&self) -> anyhow::Result<BoxedReceiveStream> {
        self.inner.accept_uni().await
    }

    fn send_datagram(&self, bytes: BytesMut) -> anyhow::Result<DatagramDelivery> {
        self.inner.send_datagram(bytes)
    }

    async fn receive_datagram(&self) -> anyhow::Result<BytesMut> {
        self.inner.receive_datagram().await
    }

    fn stats(&self) -> TransportStats {
        self.inner.stats()
    }

    fn addresses(&self) -> TransportAddresses {
        self.inner.addresses()
    }

    fn negotiated_protocol(&self) -> NegotiatedProtocol {
        self.inner.negotiated_protocol()
    }
}

struct DeferredSendStream {
    inner: Option<BoxedSendStream>,
    gate: Arc<SendGate>,
    kind: DeferredSendKind,
}

impl fmt::Debug for DeferredSendStream {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DeferredSendStream").finish_non_exhaustive()
    }
}

fn is_publish_done(buffer: &BytesMut) -> bool {
    let mut copy = buffer.clone();
    matches!(take_message(&mut copy), Ok((PUBLISH_DONE, _)))
}

#[async_trait]
impl TransportSendStream for DeferredSendStream {
    async fn send(&mut self, buffer: &BytesMut) -> Result<(), TransportSendError> {
        if matches!(self.kind, DeferredSendKind::PublishDone) && is_publish_done(buffer) {
            self.gate.wait().await;
        }
        self.inner
            .as_mut()
            .ok_or(TransportSendError::ClosedStream)?
            .send(buffer)
            .await
    }

    fn close(&mut self) -> Result<(), TransportSendError> {
        match self.inner.as_mut() {
            Some(inner) => inner.close(),
            None => Ok(()),
        }
    }

    async fn reset(&mut self, error_code: u64) -> Result<(), TransportSendError> {
        let Some(mut inner) = self.inner.take() else {
            return Ok(());
        };
        if matches!(self.kind, DeferredSendKind::Reset) {
            let gate = self.gate.clone();
            tokio::spawn(async move {
                gate.wait().await;
                if let Err(error) = inner.reset(error_code).await {
                    tracing::debug!(%error, "deferred reset failed");
                }
            });
            return Ok(());
        }
        inner.reset(error_code).await
    }

    fn set_priority(&mut self, priority: i32) -> Result<(), TransportSendError> {
        self.inner
            .as_mut()
            .ok_or(TransportSendError::ClosedStream)?
            .set_priority(priority)
    }

    fn poll_stopped<'a>(&mut self, cx: &mut Context<'a>) -> Poll<Option<u64>> {
        match self.inner.as_mut() {
            Some(inner) => inner.poll_stopped(cx),
            None => Poll::Ready(None),
        }
    }

    fn is_stopped(&mut self) -> bool {
        match self.inner.as_mut() {
            Some(inner) => inner.is_stopped(),
            None => true,
        }
    }
}
