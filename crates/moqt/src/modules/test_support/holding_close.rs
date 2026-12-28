use std::{
    fmt,
    future::poll_fn,
    sync::{Arc, Mutex},
    task::{Context, Poll},
};

use async_trait::async_trait;
use bytes::BytesMut;
use tokio::sync::watch;

use super::connection_wrapper::ConnectionWrapper;
use super::in_memory_draft18_sessions_wrapping;
use crate::{
    Session,
    modules::transport::{
        transport_connection::{BoxedConnection, BoxedReceiveStream, BoxedSendStream},
        transport_send_stream::{TransportSendError, TransportSendStream},
    },
};

/// Holds the FIN of request streams the wrapped client accepts until `open`.
pub(crate) struct CloseGate {
    open: watch::Sender<bool>,
    on_close: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    stopped: watch::Sender<Option<u64>>,
}

impl fmt::Debug for CloseGate {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CloseGate").finish_non_exhaustive()
    }
}

impl CloseGate {
    fn new() -> Self {
        Self {
            open: watch::channel(false).0,
            on_close: Mutex::new(None),
            stopped: watch::channel(None).0,
        }
    }

    /// Runs `hook` when the wrapped client ends the next stream, before the
    /// peer can see it.
    pub(crate) fn on_close(&self, hook: impl FnOnce() + Send + 'static) {
        *self.on_close.lock().unwrap() = Some(Box::new(hook));
    }

    /// The STOP_SENDING code of the first held stream the peer stopped.
    pub(crate) async fn stopped(&self) -> Option<u64> {
        let mut stopped = self.stopped.subscribe();
        let _ = stopped.wait_for(Option::is_some).await;
        *stopped.borrow()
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
impl ConnectionWrapper for HoldingClose {
    fn inner(&self) -> &BoxedConnection {
        &self.inner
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
        let hook = self.gate.on_close.lock().unwrap().take();
        if let Some(hook) = hook {
            hook();
        }
        if self.gate.is_open() {
            return inner.close();
        }
        let gate = self.gate.clone();
        tokio::spawn(async move {
            tokio::select! {
                () = gate.wait() => {}
                Some(code) = poll_fn(|cx| inner.poll_stopped(cx)) => {
                    gate.stopped.send_if_modified(|stopped| {
                        let first = stopped.is_none();
                        stopped.get_or_insert(code);
                        first
                    });
                    gate.wait().await;
                }
            }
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
