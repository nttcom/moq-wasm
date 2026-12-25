use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

use async_trait::async_trait;
use bytes::BytesMut;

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

/// A (client, server) pair whose client stops being granted stream credit
/// once the returned flag is set: its writes then never finish.
pub(crate) async fn in_memory_sessions_stalling_writes(
    version: Version,
) -> (Session, Session, Arc<AtomicBool>) {
    init_test_tracing();
    let stalled = Arc::new(AtomicBool::new(false));
    let client_stalled = stalled.clone();
    let (client, server) = within(in_memory_sessions_wrapping(version, move |inner| {
        Box::new(StallingConnection {
            inner,
            stalled: client_stalled,
        })
    }))
    .await;
    (client, server, stalled)
}

#[derive(Debug)]
struct StallingConnection {
    inner: BoxedConnection,
    stalled: Arc<AtomicBool>,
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
}

#[derive(Debug)]
struct StallingStream {
    inner: BoxedSendStream,
    stalled: Arc<AtomicBool>,
}

#[async_trait]
impl SendStreamWrapper for StallingStream {
    fn inner_mut(&mut self) -> &mut BoxedSendStream {
        &mut self.inner
    }

    async fn send(&mut self, buffer: &BytesMut) -> Result<(), TransportSendError> {
        if self.stalled.load(Ordering::SeqCst) {
            std::future::pending::<()>().await;
        }
        self.inner.send(buffer).await
    }
}
