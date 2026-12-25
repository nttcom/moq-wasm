use async_trait::async_trait;
use bytes::BytesMut;
use tokio::sync::watch;

use super::connection_wrapper::{ConnectionWrapper, SendStreamWrapper};
use super::{init_test_tracing, within};
use crate::{
    Session,
    modules::{
        in_memory_sessions::in_memory_sessions_wrapping,
        moqt::version::Version,
        transport::{
            transport_connection::{BoxedConnection, BoxedReceiveStream, BoxedSendStream},
            transport_send_stream::TransportSendError,
        },
    },
};

/// A (client, server) pair of which neither side is granted stream credit
/// while the returned value is true: a write then waits until it is false.
pub(crate) async fn in_memory_sessions_stalling_writes(
    version: Version,
) -> (Session, Session, watch::Sender<bool>) {
    init_test_tracing();
    let stalled = watch::Sender::new(false);
    let wrap = |inner| stalling_writes(inner, &stalled);
    let (client, server) = within(in_memory_sessions_wrapping(version, wrap, wrap)).await;
    (client, server, stalled)
}

/// `inner` with every stream write waiting while `stalled` is true.
pub(crate) fn stalling_writes(
    inner: BoxedConnection,
    stalled: &watch::Sender<bool>,
) -> BoxedConnection {
    Box::new(StallingConnection {
        inner,
        stalled: stalled.subscribe(),
    })
}

#[derive(Debug)]
struct StallingConnection {
    inner: BoxedConnection,
    stalled: watch::Receiver<bool>,
}

impl StallingConnection {
    fn wrap(&self, inner: BoxedSendStream) -> BoxedSendStream {
        Box::new(StallingStream {
            inner,
            stalled: self.stalled.clone(),
        })
    }
}

#[async_trait]
impl ConnectionWrapper for StallingConnection {
    fn inner(&self) -> &BoxedConnection {
        &self.inner
    }

    async fn open_bi(&self) -> anyhow::Result<(BoxedSendStream, BoxedReceiveStream)> {
        let (send, receive) = self.inner.open_bi().await?;
        Ok((self.wrap(send), receive))
    }

    async fn open_uni(&self) -> anyhow::Result<BoxedSendStream> {
        Ok(self.wrap(self.inner.open_uni().await?))
    }

    async fn accept_bi(&self) -> anyhow::Result<(BoxedSendStream, BoxedReceiveStream)> {
        let (send, receive) = self.inner.accept_bi().await?;
        Ok((self.wrap(send), receive))
    }
}

#[derive(Debug)]
struct StallingStream {
    inner: BoxedSendStream,
    stalled: watch::Receiver<bool>,
}

#[async_trait]
impl SendStreamWrapper for StallingStream {
    fn inner_mut(&mut self) -> &mut BoxedSendStream {
        &mut self.inner
    }

    async fn send(&mut self, buffer: &BytesMut) -> Result<(), TransportSendError> {
        let _ = self.stalled.wait_for(|stalled| !stalled).await;
        self.inner.send(buffer).await
    }
}
