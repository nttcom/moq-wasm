use std::sync::Arc;

use async_trait::async_trait;
use bytes::BytesMut;
use tokio::sync::Semaphore;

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
        transport_stats::TransportStats,
    },
};

/// Grants one unidirectional stream open per permit on the wrapped client
/// transport; an open with none waits for the next permit.
#[derive(Debug)]
pub(crate) struct StreamOpenGate {
    permits: Semaphore,
}

impl StreamOpenGate {
    fn new(permits: usize) -> Self {
        Self {
            permits: Semaphore::new(permits),
        }
    }

    /// Takes every permit currently available, so later opens wait.
    pub(crate) async fn drain(&self) {
        let available = self.permits.available_permits();
        if available > 0 {
            self.permits
                .acquire_many(u32::try_from(available).unwrap())
                .await
                .unwrap()
                .forget();
        }
    }

    pub(crate) fn add_permits(&self, permits: usize) {
        self.permits.add_permits(permits);
    }

    async fn acquire(&self) {
        self.permits.acquire().await.unwrap().forget();
    }
}

pub(crate) async fn in_memory_draft18_sessions_gating_open_uni(
    permits: usize,
) -> (Session, Session, Arc<StreamOpenGate>) {
    let gate = Arc::new(StreamOpenGate::new(permits));
    let transport_gate = gate.clone();
    let (client, server) = in_memory_draft18_sessions_wrapping(move |inner| {
        Box::new(GatedOpenUni {
            inner,
            gate: transport_gate,
        })
    })
    .await;
    (client, server, gate)
}

#[derive(Debug)]
struct GatedOpenUni {
    inner: BoxedConnection,
    gate: Arc<StreamOpenGate>,
}

#[async_trait]
impl TransportConnection for GatedOpenUni {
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
        self.inner.accept_bi().await
    }

    async fn open_uni(&self) -> anyhow::Result<BoxedSendStream> {
        self.gate.acquire().await;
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
