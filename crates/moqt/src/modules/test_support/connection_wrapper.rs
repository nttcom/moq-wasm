use std::fmt::Debug;

use async_trait::async_trait;
use bytes::BytesMut;

use crate::modules::transport::{
    application_protocol::NegotiatedProtocol,
    transport_addresses::TransportAddresses,
    transport_connection::{
        BoxedConnection, BoxedReceiveStream, BoxedSendStream, DatagramDelivery, TransportClose,
        TransportConnection,
    },
    transport_stats::TransportStats,
};

/// A test transport around `inner`: it overrides the methods it changes and
/// passes the others through.
#[async_trait]
pub(crate) trait ConnectionWrapper: Send + Sync + Debug {
    fn inner(&self) -> &BoxedConnection;

    async fn closed(&self) -> TransportClose {
        self.inner().closed().await
    }

    fn close(&self, code: u32, reason: &str) {
        self.inner().close(code, reason);
    }

    async fn open_bi(&self) -> anyhow::Result<(BoxedSendStream, BoxedReceiveStream)> {
        self.inner().open_bi().await
    }

    async fn try_open_bi(&self) -> anyhow::Result<Option<(BoxedSendStream, BoxedReceiveStream)>> {
        self.inner().try_open_bi().await
    }

    async fn accept_bi(&self) -> anyhow::Result<(BoxedSendStream, BoxedReceiveStream)> {
        self.inner().accept_bi().await
    }

    async fn open_uni(&self) -> anyhow::Result<BoxedSendStream> {
        self.inner().open_uni().await
    }

    async fn accept_uni(&self) -> anyhow::Result<BoxedReceiveStream> {
        self.inner().accept_uni().await
    }

    fn send_datagram(&self, bytes: BytesMut) -> anyhow::Result<DatagramDelivery> {
        self.inner().send_datagram(bytes)
    }

    async fn receive_datagram(&self) -> anyhow::Result<BytesMut> {
        self.inner().receive_datagram().await
    }

    fn stats(&self) -> TransportStats {
        self.inner().stats()
    }

    fn addresses(&self) -> TransportAddresses {
        self.inner().addresses()
    }

    fn negotiated_protocol(&self) -> NegotiatedProtocol {
        self.inner().negotiated_protocol()
    }
}

#[async_trait]
impl<W: ConnectionWrapper> TransportConnection for W {
    async fn closed(&self) -> TransportClose {
        ConnectionWrapper::closed(self).await
    }

    fn close(&self, code: u32, reason: &str) {
        ConnectionWrapper::close(self, code, reason);
    }

    async fn open_bi(&self) -> anyhow::Result<(BoxedSendStream, BoxedReceiveStream)> {
        ConnectionWrapper::open_bi(self).await
    }

    async fn try_open_bi(&self) -> anyhow::Result<Option<(BoxedSendStream, BoxedReceiveStream)>> {
        ConnectionWrapper::try_open_bi(self).await
    }

    async fn accept_bi(&self) -> anyhow::Result<(BoxedSendStream, BoxedReceiveStream)> {
        ConnectionWrapper::accept_bi(self).await
    }

    async fn open_uni(&self) -> anyhow::Result<BoxedSendStream> {
        ConnectionWrapper::open_uni(self).await
    }

    async fn accept_uni(&self) -> anyhow::Result<BoxedReceiveStream> {
        ConnectionWrapper::accept_uni(self).await
    }

    fn send_datagram(&self, bytes: BytesMut) -> anyhow::Result<DatagramDelivery> {
        ConnectionWrapper::send_datagram(self, bytes)
    }

    async fn receive_datagram(&self) -> anyhow::Result<BytesMut> {
        ConnectionWrapper::receive_datagram(self).await
    }

    fn stats(&self) -> TransportStats {
        ConnectionWrapper::stats(self)
    }

    fn addresses(&self) -> TransportAddresses {
        ConnectionWrapper::addresses(self)
    }

    fn negotiated_protocol(&self) -> NegotiatedProtocol {
        ConnectionWrapper::negotiated_protocol(self)
    }
}
