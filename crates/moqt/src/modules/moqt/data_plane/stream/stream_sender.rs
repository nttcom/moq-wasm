use std::{
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    task::Poll,
};

use crate::modules::{
    executor,
    moqt::data_plane::stream::unacknowledged_streams::{SharedSendStream, UnacknowledgedStreams},
    transport::{transport_connection::BoxedSendStream, transport_send_stream::TransportSendError},
};
use bytes::BytesMut;
use tokio::sync::watch;

#[derive(Debug)]
pub struct StreamSender {
    send_stream: SharedSendStream,
    unacknowledged: Option<UnacknowledgedStreams>,
    /// Set by `reset`, which ends the send in progress to take the stream.
    reset_requested: watch::Sender<bool>,
    /// The bytes `send` has handed to the transport.
    written: AtomicU64,
}

impl StreamSender {
    // `Arc`, not `Rc`: native builds share the stream across threads, while on
    // wasm32 `BoxedSendStream` is not `Send`.
    #[cfg_attr(target_arch = "wasm32", allow(clippy::arc_with_non_send_sync))]
    pub(crate) fn new(send_stream: BoxedSendStream) -> Self {
        Self {
            send_stream: Arc::new(tokio::sync::Mutex::new(send_stream)),
            unacknowledged: None,
            reset_requested: watch::Sender::new(false),
            written: AtomicU64::new(0),
        }
    }

    pub(crate) fn held_until_acknowledged(
        send_stream: BoxedSendStream,
        unacknowledged: &UnacknowledgedStreams,
    ) -> Self {
        Self {
            unacknowledged: Some(unacknowledged.clone()),
            ..Self::new(send_stream)
        }
    }

    #[cfg(test)]
    pub(crate) async fn lock(&self) -> tokio::sync::MutexGuard<'_, BoxedSendStream> {
        self.send_stream.lock().await
    }

    #[cfg(test)]
    pub(crate) fn shared(&self) -> SharedSendStream {
        self.send_stream.clone()
    }

    pub(crate) async fn queue(&self, bytes: BytesMut) -> QueuedMessage {
        QueuedMessage {
            stream: self.send_stream.clone().lock_owned().await,
            bytes,
            reset_requested: self.reset_requested.subscribe(),
        }
    }

    pub async fn send(&self, bytes: &BytesMut) -> Result<(), TransportSendError> {
        let mut stream = self.send_stream.lock().await;
        send_unless_reset(&mut stream, bytes, self.reset_requested.subscribe()).await?;
        self.written
            .fetch_add(bytes.len() as u64, Ordering::Relaxed);
        Ok(())
    }

    pub(crate) fn written(&self) -> u64 {
        self.written.load(Ordering::Relaxed)
    }

    pub async fn set_priority(&self, priority: i32) -> Result<(), TransportSendError> {
        self.send_stream.lock().await.set_priority(priority)
    }

    pub async fn close(&self) -> Result<(), TransportSendError> {
        self.send_stream.lock().await.close()?;
        if let Some(unacknowledged) = &self.unacknowledged {
            unacknowledged.hold(self.send_stream.clone());
        }
        Ok(())
    }

    /// Ends a send blocked on flow control, which then fails with
    /// `ClosedStream`, as does every send after a successful reset.
    pub async fn reset(&self, error_code: u64) -> Result<(), TransportSendError> {
        self.reset_requested.send_replace(true);
        let reset = self.send_stream.lock().await.reset(error_code).await;
        // A stream the transport did not reset answers later sends itself.
        if reset.is_err() {
            self.reset_requested.send_replace(false);
        }
        reset
    }

    pub(crate) async fn stopped(&self) -> Option<u64> {
        loop {
            let mut stream = self.send_stream.lock().await;
            let polled = std::future::poll_fn(|cx| Poll::Ready(stream.poll_stopped(cx))).await;
            drop(stream);
            if let Poll::Ready(code) = polled {
                return code;
            }
            let mut woken = false;
            std::future::poll_fn(|_| {
                if std::mem::replace(&mut woken, true) {
                    Poll::Ready(())
                } else {
                    Poll::Pending
                }
            })
            .await;
        }
    }
}

pub(crate) struct QueuedMessage {
    stream: tokio::sync::OwnedMutexGuard<BoxedSendStream>,
    bytes: BytesMut,
    reset_requested: watch::Receiver<bool>,
}

async fn send_unless_reset(
    stream: &mut BoxedSendStream,
    bytes: &BytesMut,
    mut reset_requested: watch::Receiver<bool>,
) -> Result<(), TransportSendError> {
    // Biased: a send that does not block is not cut short.
    tokio::select! {
        biased;
        sent = stream.send(bytes) => sent,
        Ok(_) = reset_requested.wait_for(|requested| *requested) => {
            Err(TransportSendError::ClosedStream)
        }
    }
}

impl QueuedMessage {
    pub(crate) fn write(self) -> impl Future<Output = Result<(), TransportSendError>> {
        let Self {
            mut stream,
            bytes,
            reset_requested,
        } = self;
        let (result_sender, result_receiver) = tokio::sync::oneshot::channel();
        executor::spawn("Control Message Write", async move {
            let sent = send_unless_reset(&mut stream, &bytes, reset_requested).await;
            let _ = result_sender.send(sent);
        });
        async move {
            result_receiver
                .await
                .unwrap_or(Err(TransportSendError::ClosedStream))
        }
    }
}

#[cfg(test)]
mod tests {
    use bytes::BytesMut;

    use super::StreamSender;
    use crate::modules::{
        test_support::{within, written_uni_stream},
        transport::{
            qmux::in_memory::read_to_end, read_error::ReadError,
            transport_send_stream::TransportSendError,
        },
    };

    #[tokio::test]
    async fn a_reset_ends_a_send_blocked_on_flow_control() {
        // Arrange: more than the window of a peer that reads nothing
        let mut stream = written_uni_stream("reset-blocked-send", "moqt", "").await;
        let sender = StreamSender::new(stream.sender);
        let payload = BytesMut::zeroed(16 << 20);
        let sending = sender.send(&payload);
        tokio::pin!(sending);
        assert!(futures::poll!(&mut sending).is_pending());

        // Act
        let (sent, reset) = within(async { tokio::join!(sending, sender.reset(7)) }).await;

        // Assert
        assert!(matches!(sent, Err(TransportSendError::ClosedStream)));
        reset.unwrap();
        let read = within(read_to_end(&mut stream.receiver)).await;
        assert_eq!(read, Err(ReadError::Reset(7)));
    }

    #[tokio::test]
    async fn a_reset_cuts_no_send_that_flow_control_does_not_block() {
        // Arrange: a queued message holds the stream, so the reset waits for it
        let stream = written_uni_stream("reset-dropped", "moqt", "").await;
        let sender = StreamSender::new(stream.sender);
        let queued = sender.queue(BytesMut::from(&b"queued"[..])).await;
        {
            let reset = sender.reset(7);
            tokio::pin!(reset);
            assert!(futures::poll!(&mut reset).is_pending());
        }

        // Act: the reset was dropped before it ran
        let written = within(queued.write()).await;
        let later = within(sender.send(&BytesMut::from(&b"later"[..]))).await;

        // Assert
        written.unwrap();
        later.unwrap();
    }
}
