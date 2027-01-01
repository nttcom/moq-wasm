use std::any::Any;

use crate::modules::transport::transport_connection::{BoxedReceiveStream, BoxedSendStream};
use async_trait::async_trait;
use bytes::BytesMut;
use futures::FutureExt;

use crate::modules::transport::application_protocol::NegotiatedProtocol;
use crate::modules::transport::quic::quic_receive_stream::QUICReceiveStream;
use crate::modules::transport::quic::quic_send_stream::QUICSendStream;
use crate::modules::transport::stream_allowance::StreamAllowance;
use crate::modules::transport::transport_addresses::TransportAddresses;
use crate::modules::transport::transport_connection::{
    DatagramDelivery, TransportClose, TransportConnection,
};
use crate::modules::transport::transport_send_stream::TransportSendError;
use crate::modules::transport::transport_stats::TransportStats;

#[derive(Debug)]
pub struct QUICConnection {
    connection: quinn::Connection,
    /// `None` on a client, which announces its limits at the handshake.
    stream_allowance: Option<StreamAllowance>,
}

impl QUICConnection {
    pub(crate) fn new(
        connection: quinn::Connection,
        stream_allowance: Option<StreamAllowance>,
    ) -> Self {
        Self {
            connection,
            stream_allowance,
        }
    }
}

/// `handshake_data` is what quinn's `Connection` and `Connecting` report under that name.
pub(crate) fn negotiated_alpn(handshake_data: Box<dyn Any>) -> Option<String> {
    let data = handshake_data
        .downcast::<quinn::crypto::rustls::HandshakeData>()
        .ok()?;
    data.protocol
        .map(|alpn| String::from_utf8_lossy(&alpn).into_owned())
}

fn boxed_bi(
    sender: quinn::SendStream,
    receiver: quinn::RecvStream,
) -> (BoxedSendStream, BoxedReceiveStream) {
    (
        Box::new(QUICSendStream::new(sender)),
        Box::new(QUICReceiveStream {
            recv_stream: receiver,
        }),
    )
}

#[async_trait]
impl TransportConnection for QUICConnection {
    async fn closed(&self) -> TransportClose {
        let error = self.connection.closed().await;
        tracing::info!(transport_close = %error, "QUIC connection closed");
        match error {
            quinn::ConnectionError::ApplicationClosed(close) => TransportClose {
                code: u32::try_from(close.error_code.into_inner()).ok(),
                reason: String::from_utf8_lossy(&close.reason).into_owned(),
            },
            other => TransportClose {
                code: None,
                reason: other.to_string(),
            },
        }
    }

    fn close(&self, code: u32, reason: &str) {
        self.connection
            .close(quinn::VarInt::from_u32(code), reason.as_bytes());
        tracing::info!(
            error_code = code,
            error_reason = reason,
            "QUIC connection close requested"
        );
    }

    async fn open_bi(&self) -> anyhow::Result<(BoxedSendStream, BoxedReceiveStream)> {
        let (sender, receiver) = self.connection.open_bi().await?;
        Ok(boxed_bi(sender, receiver))
    }

    async fn try_open_bi(&self) -> anyhow::Result<Option<(BoxedSendStream, BoxedReceiveStream)>> {
        // quinn takes a stream ID only when one is free, so a pending open
        // has done nothing and can be dropped.
        match self.connection.open_bi().now_or_never() {
            Some(opened) => {
                let (sender, receiver) = opened?;
                Ok(Some(boxed_bi(sender, receiver)))
            }
            None => Ok(None),
        }
    }

    async fn accept_bi(&self) -> anyhow::Result<(BoxedSendStream, BoxedReceiveStream)> {
        let (sender, receiver) = self.connection.accept_bi().await?;
        if let Some(allowance) = &self.stream_allowance {
            allowance.accepted_bi(&self.connection);
        }
        Ok(boxed_bi(sender, receiver))
    }

    async fn open_uni(&self) -> anyhow::Result<BoxedSendStream> {
        let send_stream = self.connection.open_uni().await?;
        Ok(Box::new(QUICSendStream::new(send_stream)))
    }

    async fn accept_uni(&self) -> anyhow::Result<BoxedReceiveStream> {
        let recv_stream = self.connection.accept_uni().await?;
        if let Some(allowance) = &self.stream_allowance {
            allowance.accepted_uni(&self.connection);
        }
        Ok(Box::new(QUICReceiveStream { recv_stream }))
    }

    fn send_datagram(&self, bytes: bytes::BytesMut) -> anyhow::Result<DatagramDelivery> {
        match self.connection.send_datagram(bytes.into()) {
            Ok(()) => Ok(DatagramDelivery::Sent),
            Err(quinn::SendDatagramError::TooLarge) => Ok(DatagramDelivery::TooLarge),
            Err(quinn::SendDatagramError::ConnectionLost(error)) => {
                Err(TransportSendError::ConnectionLost {
                    reason: error.to_string(),
                }
                .into())
            }
            Err(error) => Err(error.into()),
        }
    }

    async fn receive_datagram(&self) -> anyhow::Result<bytes::BytesMut> {
        let bytes = self.connection.read_datagram().await?;
        Ok(BytesMut::from(&bytes[..]))
    }

    fn stats(&self) -> TransportStats {
        self.connection.stats().into()
    }

    fn addresses(&self) -> TransportAddresses {
        (&self.connection).into()
    }

    fn negotiated_protocol(&self) -> NegotiatedProtocol {
        NegotiatedProtocol::Quic {
            alpn: self
                .connection
                .handshake_data()
                .and_then(negotiated_alpn)
                .unwrap_or_default(),
        }
    }
}
