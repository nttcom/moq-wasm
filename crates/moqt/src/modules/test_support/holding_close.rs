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
    modules::transport::{
        application_protocol::NegotiatedProtocol,
        transport_addresses::TransportAddresses,
        transport_connection::{
            BoxedConnection, BoxedReceiveStream, BoxedSendStream, DatagramDelivery, TransportClose,
            TransportConnection,
        },
        transport_send_stream::{TransportSendError, TransportSendStream},
        transport_stats::TransportStats,
    },
};

/// Holds the FIN of request streams the wrapped client accepts until `open`.
#[derive(Debug)]
pub(crate) struct CloseGate {
    open: watch::Sender<bool>,
}

impl CloseGate {
    fn new() -> Self {
        Self {
            open: watch::channel(false).0,
        }
    }

    pub(crate) fn open(&self) {
        self.open.send_replace(true);
    }

    fn is_open(&self) -> bool {
        *self.open.borrow()
    }

    async fn wait(&self) {
        let mut open = self.open.subscribe();
        let _ = open.wait_for(|open| *open).await;
    }
}

pub(crate) async fn in_memory_draft18_sessions_holding_accepted_close()
-> (Session, Session, Arc<CloseGate>) {
    let gate = Arc::new(CloseGate::new());
    let client_gate = gate.clone();
    let (client, server) = in_memory_draft18_sessions_wrapping(move |inner| {
        Box::new(HoldingClose {
            inner,
            gate: client_gate,
        })
    })
    .await;
    (client, server, gate)
}

#[derive(Debug)]
struct HoldingClose {
    inner: BoxedConnection,
    gate: Arc<CloseGate>,
}

#[async_trait]
impl TransportConnection for HoldingClose {
    async fn closed(&self) -> TransportClose {
        self.inner.closed().await
    }

    fn close(&self, code: u32, reason: &str) {
        self.inner.close(code, reason);
    }

    async fn open_bi(&self) -> anyhow::Result<(BoxedSendStream, BoxedReceiveStream)> {
        self.inner.open_bi().await
    }

    async fn try_open_bi(&self) -> anyhow::Result<Option<(BoxedSendStream, BoxedReceiveStream)>> {
        self.inner.try_open_bi().await
    }

    async fn accept_bi(&self) -> anyhow::Result<(BoxedSendStream, BoxedReceiveStream)> {
        let (send, receive) = self.inner.accept_bi().await?;
        Ok((
            Box::new(HeldCloseSend {
                inner: Some(send),
                gate: self.gate.clone(),
            }),
            receive,
        ))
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

struct HeldCloseSend {
    inner: Option<BoxedSendStream>,
    gate: Arc<CloseGate>,
}

impl fmt::Debug for HeldCloseSend {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HeldCloseSend").finish_non_exhaustive()
    }
}

#[async_trait]
impl TransportSendStream for HeldCloseSend {
    async fn send(&mut self, buffer: &BytesMut) -> Result<(), TransportSendError> {
        self.inner
            .as_mut()
            .ok_or(TransportSendError::ClosedStream)?
            .send(buffer)
            .await
    }

    fn close(&mut self) -> Result<(), TransportSendError> {
        let Some(mut inner) = self.inner.take() else {
            return Ok(());
        };
        if self.gate.is_open() {
            return inner.close();
        }
        let gate = self.gate.clone();
        tokio::spawn(async move {
            gate.wait().await;
            if let Err(error) = inner.close() {
                tracing::debug!(%error, "held stream close failed");
            }
        });
        Ok(())
    }

    async fn reset(&mut self, error_code: u64) -> Result<(), TransportSendError> {
        self.inner
            .as_mut()
            .ok_or(TransportSendError::ClosedStream)?
            .reset(error_code)
            .await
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
