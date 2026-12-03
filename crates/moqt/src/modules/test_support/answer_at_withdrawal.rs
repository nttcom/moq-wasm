//! A draft-18 client transport that shows the peer's answer on a stream the
//! client opens only as the client resets the stream, as an answer arriving
//! the instant the client withdraws its request, so a test can reach both at
//! once in `tokio::select!`.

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

use super::in_memory_draft18_sessions_wrapping;
use crate::{
    Session,
    modules::transport::{
        application_protocol::NegotiatedProtocol,
        read_error::ReadError,
        transport_addresses::TransportAddresses,
        transport_connection::{
            BoxedConnection, BoxedReceiveStream, BoxedSendStream, DatagramDelivery, TransportClose,
            TransportConnection,
        },
        transport_receive_stream::TransportReceiveStream,
        transport_send_stream::{TransportSendError, TransportSendStream},
        transport_stats::TransportStats,
    },
};

/// Runtime seeds: `tokio::select!` takes either of two ready branches, by
/// the seed.
const SEEDS: u64 = 16;

/// Runs `test` with each seed on its own current-thread runtime with a
/// paused clock, so every order `tokio::select!` can take ready branches in
/// is tried.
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

/// `in_memory_draft18_sessions` with the client's transport an
/// `AnswerAtWithdrawal`, armed. Returns (client, server, armed); clear
/// `armed` for the streams the client opens next to show the peer's answers
/// as they arrive.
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

/// Holds back what the peer sent on a stream until this side resets the
/// stream.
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

/// The client's transport: once `armed`, the peer's answer on a stream the
/// client opens shows only as the client resets the stream.
#[derive(Debug)]
struct AnswerAtWithdrawal {
    inner: BoxedConnection,
    armed: Arc<AtomicBool>,
}

#[async_trait]
impl TransportConnection for AnswerAtWithdrawal {
    async fn closed(&self) -> TransportClose {
        self.inner.closed().await
    }

    fn close(&self, code: u32, reason: &str) {
        self.inner.close(code, reason);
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

    async fn try_open_bi(&self) -> anyhow::Result<Option<(BoxedSendStream, BoxedReceiveStream)>> {
        self.inner.try_open_bi().await
    }

    async fn accept_bi(&self) -> anyhow::Result<(BoxedSendStream, BoxedReceiveStream)> {
        self.inner.accept_bi().await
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
