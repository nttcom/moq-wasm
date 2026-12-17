use std::{
    fmt,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    task::{Context, Poll, Waker},
};

use async_trait::async_trait;
use bytes::BytesMut;
use tokio::io::ReadBuf;

use super::connection_wrapper::ConnectionWrapper;
use super::in_memory_draft18_sessions_wrapping;
use crate::{
    Session,
    modules::transport::{
        read_error::ReadError,
        transport_connection::{BoxedConnection, BoxedReceiveStream, BoxedSendStream},
        transport_receive_stream::TransportReceiveStream,
        transport_send_stream::{TransportSendError, TransportSendStream},
    },
};

const SEEDS: u64 = 16;

pub(crate) fn for_each_select_seed<F: Future<Output = ()>>(test: impl Fn(u64) -> F) {
    for seed in 0..SEEDS {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .start_paused(true)
            .rng_seed(tokio::runtime::RngSeed::from_bytes(&seed.to_le_bytes()))
            .build()
            .unwrap()
            .block_on(test(seed));
    }
}

pub(crate) async fn in_memory_draft18_sessions_answering_at_withdrawal()
-> (Session, Session, Arc<AtomicBool>) {
    let armed = Arc::new(AtomicBool::new(false));
    let client_armed = armed.clone();
    let (client, server) = in_memory_draft18_sessions_wrapping(move |inner| {
        Box::new(AnswerAtWithdrawal {
            inner,
            armed: client_armed,
        })
    })
    .await;
    armed.store(true, Ordering::SeqCst);
    (client, server, armed)
}

#[derive(Debug, Default)]
struct Gate {
    open: AtomicBool,
    waker: Mutex<Option<Waker>>,
}

impl Gate {
    fn open(&self) {
        self.open.store(true, Ordering::SeqCst);
        if let Some(waker) = self.waker.lock().unwrap().take() {
            waker.wake();
        }
    }
}

#[derive(Debug)]
struct AnswerAtWithdrawal {
    inner: BoxedConnection,
    armed: Arc<AtomicBool>,
}

#[async_trait]
impl ConnectionWrapper for AnswerAtWithdrawal {
    fn inner(&self) -> &BoxedConnection {
        &self.inner
    }

    async fn open_bi(&self) -> anyhow::Result<(BoxedSendStream, BoxedReceiveStream)> {
        let (send, receive) = self.inner.open_bi().await?;
        if !self.armed.load(Ordering::SeqCst) {
            return Ok((send, receive));
        }
        let gate = Arc::new(Gate::default());
        Ok((
            Box::new(OpensGateOnReset {
                inner: send,
                gate: gate.clone(),
            }),
            Box::new(Gated {
                inner: receive,
                gate,
            }),
        ))
    }
}

struct Gated {
    inner: BoxedReceiveStream,
    gate: Arc<Gate>,
}

impl fmt::Debug for Gated {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Gated").finish_non_exhaustive()
    }
}

impl TransportReceiveStream for Gated {
    fn poll_read<'a, 'b>(
        &mut self,
        cx: &mut Context<'a>,
        buf: &mut ReadBuf<'b>,
    ) -> Poll<Result<(), ReadError>> {
        if !self.gate.open.load(Ordering::SeqCst) {
            *self.gate.waker.lock().unwrap() = Some(cx.waker().clone());
            if !self.gate.open.load(Ordering::SeqCst) {
                return Poll::Pending;
            }
        }
        self.inner.poll_read(cx, buf)
    }

    fn stop(&mut self, error_code: u64) {
        self.inner.stop(error_code);
    }
}

struct OpensGateOnReset {
    inner: BoxedSendStream,
    gate: Arc<Gate>,
}

impl fmt::Debug for OpensGateOnReset {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OpensGateOnReset").finish_non_exhaustive()
    }
}

#[async_trait]
impl TransportSendStream for OpensGateOnReset {
    async fn send(&mut self, buffer: &BytesMut) -> Result<(), TransportSendError> {
        self.inner.send(buffer).await
    }

    fn close(&mut self) -> Result<(), TransportSendError> {
        self.inner.close()
    }

    async fn reset(&mut self, error_code: u64) -> Result<(), TransportSendError> {
        self.gate.open();
        self.inner.reset(error_code).await
    }

    fn set_priority(&mut self, priority: i32) -> Result<(), TransportSendError> {
        self.inner.set_priority(priority)
    }

    fn poll_stopped(&mut self, cx: &mut Context<'_>) -> Poll<Option<u64>> {
        self.inner.poll_stopped(cx)
    }

    fn is_stopped(&mut self) -> bool {
        self.inner.is_stopped()
    }
}
