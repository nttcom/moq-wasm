use std::{
    fmt::Debug,
    task::{Context, Poll},
};

use async_trait::async_trait;
use bytes::BytesMut;

use crate::modules::transport::{
    application_protocol::NegotiatedProtocol,
    transport_addresses::TransportAddresses,
    transport_connection::{
        BoxedConnection, BoxedReceiveStream, BoxedSendStream, DatagramDelivery, TransportClose,
        TransportConnection,
    },
    transport_send_stream::{TransportSendError, TransportSendStream},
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

/// A test send stream around `inner`: it overrides the methods it changes and
/// passes the others through.
#[async_trait]
pub(crate) trait SendStreamWrapper: Send + Sync + Debug + 'static {
    fn inner_mut(&mut self) -> &mut BoxedSendStream;

    async fn send(&mut self, buffer: &BytesMut) -> Result<(), TransportSendError> {
        self.inner_mut().send(buffer).await
    }

    fn close(&mut self) -> Result<(), TransportSendError> {
        self.inner_mut().close()
    }

    async fn reset(&mut self, error_code: u64) -> Result<(), TransportSendError> {
        self.inner_mut().reset(error_code).await
    }

    fn set_priority(&mut self, priority: i32) -> Result<(), TransportSendError> {
        self.inner_mut().set_priority(priority)
    }

    fn poll_stopped<'a>(&mut self, cx: &mut Context<'a>) -> Poll<Option<u64>> {
        self.inner_mut().poll_stopped(cx)
    }

    fn is_stopped(&mut self) -> bool {
        self.inner_mut().is_stopped()
    }
}

#[async_trait]
impl<W: SendStreamWrapper> TransportSendStream for W {
    async fn send(&mut self, buffer: &BytesMut) -> Result<(), TransportSendError> {
        SendStreamWrapper::send(self, buffer).await
    }

    fn close(&mut self) -> Result<(), TransportSendError> {
        SendStreamWrapper::close(self)
    }

    async fn reset(&mut self, error_code: u64) -> Result<(), TransportSendError> {
        SendStreamWrapper::reset(self, error_code).await
    }

    fn set_priority(&mut self, priority: i32) -> Result<(), TransportSendError> {
        SendStreamWrapper::set_priority(self, priority)
    }

    fn poll_stopped<'a>(&mut self, cx: &mut Context<'a>) -> Poll<Option<u64>> {
        SendStreamWrapper::poll_stopped(self, cx)
    }

    fn is_stopped(&mut self) -> bool {
        SendStreamWrapper::is_stopped(self)
    }
}
