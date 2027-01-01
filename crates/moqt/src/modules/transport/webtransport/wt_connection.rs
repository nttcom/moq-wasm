use crate::modules::transport::transport_connection::{BoxedReceiveStream, BoxedSendStream};
use async_trait::async_trait;
use futures::{FutureExt, future::BoxFuture};
use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    task::{Context, Poll, Waker},
};
use tokio::runtime::Handle;

use super::wt_receive_stream::WtReceiveStream;
use super::wt_send_stream::{CloseState, WtSendStream};
use crate::modules::extensions::mutex::lock_ignoring_poison;
use crate::modules::transport::application_protocol::NegotiatedProtocol;
use crate::modules::transport::stream_allowance::StreamAllowance;
use crate::modules::transport::transport_addresses::TransportAddresses;
use crate::modules::transport::transport_connection::{
    DatagramDelivery, TransportClose, TransportConnection,
};
use crate::modules::transport::transport_send_stream::TransportSendError;
use crate::modules::transport::transport_stats::TransportStats;

type OpeningBi = BoxFuture<
    'static,
    Result<
        (
            web_transport_quinn::SendStream,
            web_transport_quinn::RecvStream,
        ),
        web_transport_quinn::SessionError,
    >,
>;

pub struct WtConnection {
    session: web_transport_quinn::Session,
    /// An open `try_open_bi` left pending. After taking a stream ID it still
    /// writes the stream header, so dropping it then would strand the
    /// stream; the next open resumes it instead.
    opening_bi: std::sync::Mutex<Option<OpeningBi>>,
    close_state: Arc<CloseState>,
    /// `None` on a client, which announces its limits at the handshake.
    stream_allowance: Option<StreamAllowance>,
}

impl std::fmt::Debug for WtConnection {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WtConnection")
            .field("session", &self.session)
            .finish_non_exhaustive()
    }
}

impl WtConnection {
    pub(crate) fn new(
        session: web_transport_quinn::Session,
        stream_allowance: Option<StreamAllowance>,
    ) -> Self {
        let close_state = Arc::new(CloseState {
            session: session.clone(),
            requested: AtomicBool::new(false),
            runtime: Handle::current(),
        });
        Self {
            session,
            stream_allowance,
            opening_bi: std::sync::Mutex::new(None),
            close_state,
        }
    }

    fn send_stream(&self, send: web_transport_quinn::SendStream) -> BoxedSendStream {
        Box::new(WtSendStream::new(send, self.close_state.clone()))
    }

    fn take_opening_bi(&self) -> Option<OpeningBi> {
        lock_ignoring_poison(&self.opening_bi).take()
    }

    fn boxed_bi(
        &self,
        (send, recv): (
            web_transport_quinn::SendStream,
            web_transport_quinn::RecvStream,
        ),
    ) -> (BoxedSendStream, BoxedReceiveStream) {
        (
            self.send_stream(send),
            Box::new(WtReceiveStream { recv_stream: recv }),
        )
    }
}

#[async_trait]
impl TransportConnection for WtConnection {
    async fn closed(&self) -> TransportClose {
        let error = self.session.closed().await;
        tracing::info!(transport_close = %error, "WebTransport connection closed");
        match error {
            web_transport_quinn::SessionError::WebTransportError(
                web_transport_quinn::WebTransportError::Closed(code, reason),
            ) => TransportClose {
                code: Some(code),
                reason,
            },
            other => TransportClose {
                code: None,
                reason: other.to_string(),
            },
        }
    }

    fn close(&self, code: u32, reason: &str) {
        // web-transport-quinn sends the code in a capsule from a task it spawns
        // on the current runtime: without one it closes the QUIC connection with
        // no capsule, and a runtime that ends right after cancels the task.
        // Either way the peer can report the close without a code.
        let _runtime = (!Handle::try_current()
            .is_err_and(|error| error.is_thread_local_destroyed()))
        .then(|| self.close_state.runtime.enter());
        self.close_state.requested.store(true, Ordering::Release);
        self.session.close(code, reason.as_bytes());
        tracing::info!(
            error_code = code,
            error_reason = reason,
            "WebTransport connection close requested"
        );
    }

    async fn open_bi(&self) -> anyhow::Result<(BoxedSendStream, BoxedReceiveStream)> {
        let opened = match self.take_opening_bi() {
            Some(opening) => opening.await?,
            None => self.session.open_bi().await?,
        };
        Ok(self.boxed_bi(opened))
    }

    async fn try_open_bi(&self) -> anyhow::Result<Option<(BoxedSendStream, BoxedReceiveStream)>> {
        let mut opening = self.take_opening_bi().unwrap_or_else(|| {
            let session = self.session.clone();
            async move { session.open_bi().await }.boxed()
        });
        match opening.poll_unpin(&mut Context::from_waker(Waker::noop())) {
            Poll::Ready(opened) => Ok(Some(self.boxed_bi(opened?))),
            Poll::Pending => {
                *lock_ignoring_poison(&self.opening_bi) = Some(opening);
                Ok(None)
            }
        }
    }

    async fn accept_bi(&self) -> anyhow::Result<(BoxedSendStream, BoxedReceiveStream)> {
        let accepted = self.session.accept_bi().await?;
        if let Some(allowance) = &self.stream_allowance {
            allowance.accepted_bi(&self.session);
        }
        Ok(self.boxed_bi(accepted))
    }

    async fn open_uni(&self) -> anyhow::Result<BoxedSendStream> {
        let send = self.session.open_uni().await?;
        Ok(self.send_stream(send))
    }

    async fn accept_uni(&self) -> anyhow::Result<BoxedReceiveStream> {
        let recv = self.session.accept_uni().await?;
        if let Some(allowance) = &self.stream_allowance {
            allowance.accepted_uni(&self.session);
        }
        Ok(Box::new(WtReceiveStream { recv_stream: recv }))
    }

    fn send_datagram(&self, bytes: bytes::BytesMut) -> anyhow::Result<DatagramDelivery> {
        match self.session.send_datagram(bytes.freeze()) {
            Ok(()) => Ok(DatagramDelivery::Sent),
            Err(web_transport_quinn::SessionError::SendDatagramError(
                quinn::SendDatagramError::TooLarge,
            )) => Ok(DatagramDelivery::TooLarge),
            Err(
                error @ (web_transport_quinn::SessionError::ConnectionError(_)
                | web_transport_quinn::SessionError::WebTransportError(_)
                | web_transport_quinn::SessionError::SendDatagramError(
                    quinn::SendDatagramError::ConnectionLost(_),
                )),
            ) => Err(TransportSendError::ConnectionLost {
                reason: error.to_string(),
            }
            .into()),
            Err(error) => Err(error.into()),
        }
    }

    async fn receive_datagram(&self) -> anyhow::Result<bytes::BytesMut> {
        let datagram = self.session.read_datagram().await?;
        Ok(bytes::BytesMut::from(&datagram[..]))
    }

    fn stats(&self) -> TransportStats {
        quinn::Connection::stats(&self.session).into()
    }

    fn addresses(&self) -> TransportAddresses {
        TransportAddresses::from(&*self.session)
    }

    fn negotiated_protocol(&self) -> NegotiatedProtocol {
        NegotiatedProtocol::WebTransport {
            protocol: self.session.protocol().map(str::to_owned),
        }
    }
}
