use std::sync::{OnceLock, Weak};

use crate::modules::{
    executor,
    moqt::{
        control_plane::constants::TerminationErrorCode,
        data_plane::stream::unacknowledged_streams::{SharedSendStream, UnacknowledgedStreams},
        domains::connection::Connection,
        version::CONTROL_MESSAGE_RESPONSE_TIMEOUT,
    },
    transport::{transport_connection::BoxedSendStream, transport_send_stream::TransportSendError},
};
use bytes::{Bytes, BytesMut};
use tokio::sync::watch;

#[derive(Debug)]
pub struct StreamSender {
    send_stream: SharedSendStream,
    unacknowledged: Option<UnacknowledgedStreams>,
    /// Set by `reset`, which ends the send in progress to take the stream.
    reset_requested: watch::Sender<bool>,
    /// Set on the streams that carry control messages, whose writes have a
    /// deadline on a server. Data streams wait for credit as long as it takes.
    control_of: OnceLock<Weak<Connection>>,
}

impl StreamSender {
    pub(crate) fn new(send_stream: BoxedSendStream) -> Self {
        Self {
            send_stream: SharedSendStream::new(send_stream),
            unacknowledged: None,
            reset_requested: watch::Sender::new(false),
            control_of: OnceLock::new(),
        }
    }

    /// Makes this a control message stream of `connection`: on a server, a
    /// write that does not finish within `CONTROL_MESSAGE_RESPONSE_TIMEOUT`
    /// closes it. A client waits, as its network may come back.
    pub(crate) fn carry_control_messages_of(&self, connection: Weak<Connection>) {
        let _ = self.control_of.set(connection);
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
        self.send_stream.stream.lock().await
    }

    #[cfg(test)]
    pub(crate) fn shared(&self) -> SharedSendStream {
        self.send_stream.clone()
    }

    pub(crate) async fn queue(&self, bytes: BytesMut) -> QueuedMessage {
        QueuedMessage {
            stream: self.send_stream.stream.clone().lock_owned().await,
            bytes,
            reset_requested: self.reset_requested.subscribe(),
            control_of: self.control_of.get().cloned(),
        }
    }

    pub async fn send(&self, bytes: &BytesMut) -> Result<(), TransportSendError> {
        let mut stream = self.send_stream.stream.lock().await;
        write(
            stream.send(bytes),
            self.control_of.get(),
            self.reset_requested.subscribe(),
        )
        .await
    }

    /// `send`, for bytes the transport may hold instead of copying.
    pub(crate) async fn send_chunks(&self, chunks: &mut [Bytes]) -> Result<(), TransportSendError> {
        let mut stream = self.send_stream.stream.lock().await;
        write(
            stream.send_chunks(chunks),
            self.control_of.get(),
            self.reset_requested.subscribe(),
        )
        .await
    }

    pub async fn set_priority(&self, priority: i32) -> Result<(), TransportSendError> {
        self.send_stream.stream.lock().await.set_priority(priority)
    }

    pub async fn close(&self) -> Result<(), TransportSendError> {
        self.send_stream.stream.lock().await.close()?;
        if let Some(unacknowledged) = &self.unacknowledged {
            unacknowledged.hold(self.send_stream.clone());
        }
        Ok(())
    }

    /// Ends a send blocked on flow control, which then fails with
    /// `ClosedStream`, as does every send after a successful reset.
    pub async fn reset(&self, error_code: u64) -> Result<(), TransportSendError> {
        self.reset_requested.send_replace(true);
        let reset = self.send_stream.stream.lock().await.reset(error_code).await;
        // A stream the transport did not reset answers later sends itself.
        if reset.is_err() {
            self.reset_requested.send_replace(false);
        }
        reset
    }

    pub(crate) async fn stopped(&self) -> Option<u64> {
        self.send_stream.stopped().await
    }
}

pub(crate) struct QueuedMessage {
    stream: tokio::sync::OwnedMutexGuard<BoxedSendStream>,
    bytes: BytesMut,
    reset_requested: watch::Receiver<bool>,
    control_of: Option<Weak<Connection>>,
}

async fn send_unless_reset(
    sending: impl Future<Output = Result<(), TransportSendError>>,
    mut reset_requested: watch::Receiver<bool>,
) -> Result<(), TransportSendError> {
    // Biased: a send that does not block is not cut short.
    tokio::select! {
        biased;
        sent = sending => sent,
        Ok(_) = reset_requested.wait_for(|requested| *requested) => {
            Err(TransportSendError::ClosedStream)
        }
    }
}

async fn write(
    sending: impl Future<Output = Result<(), TransportSendError>>,
    control_of: Option<&Weak<Connection>>,
    reset_requested: watch::Receiver<bool>,
) -> Result<(), TransportSendError> {
    let sending = send_unless_reset(sending, reset_requested);
    let Some(connection) = control_of
        .and_then(Weak::upgrade)
        .filter(|connection| connection.is_server())
    else {
        return sending.await;
    };
    let closed = |reason: &str| TransportSendError::ConnectionLost {
        reason: reason.to_string(),
    };
    // A writer that waited for the stream behind one that timed out.
    if connection.closed_locally() {
        return Err(closed("the session is closed"));
    }
    match executor::timeout(CONTROL_MESSAGE_RESPONSE_TIMEOUT, sending).await {
        Ok(sent) => sent,
        Err(()) => {
            tracing::warn!("a control message was not written in time; closing session");
            connection.close(
                TerminationErrorCode::ControlMessageTimeout,
                "control message not written in time",
            );
            Err(closed("control message not written in time"))
        }
    }
}

impl QueuedMessage {
    pub(crate) fn write(self) -> impl Future<Output = Result<(), TransportSendError>> {
        let Self {
            mut stream,
            bytes,
            reset_requested,
            control_of,
        } = self;
        let (result_sender, result_receiver) = tokio::sync::oneshot::channel();
        executor::spawn(async move {
            let sending = stream.send(&bytes);
            let sent = write(sending, control_of.as_ref(), reset_requested).await;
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
    use std::time::Duration;

    use bytes::{Bytes, BytesMut};

    use super::StreamSender;
    use crate::{
        TrackNamespace,
        modules::{
            moqt::version::Version,
            test_support::{
                DRAFTS, stalled_writes::in_memory_sessions_stalling_writes, within,
                written_uni_stream,
            },
            transport::{
                qmux::in_memory::read_to_end, read_error::ReadError,
                transport_send_stream::TransportSendError,
            },
        },
    };

    const LONGER_THAN_THE_DEADLINE: Duration = Duration::from_secs(60);
    /// Longer than the deadline, shorter than the idle timeout.
    const OUTAGE: Duration = Duration::from_secs(20);

    #[tokio::test(start_paused = true)]
    async fn an_unwritable_control_stream_closes_the_session_and_fails_the_waiting_writer() {
        for version in DRAFTS {
            // Arrange
            let (client, server, stalled) = in_memory_sessions_stalling_writes(version).await;
            stalled.send_replace(true);

            // Act: the second GOAWAY waits for the stream behind the first
            let (first, second, close) = tokio::time::timeout(LONGER_THAN_THE_DEADLINE, async {
                tokio::join!(
                    server.go_away(String::new()),
                    server.go_away(String::new()),
                    client.closed(),
                )
            })
            .await
            .unwrap_or_else(|_| panic!("{version:?}: the writes never ended"));

            // Assert: the peer sees CONTROL_MESSAGE_TIMEOUT
            assert!(first.is_err(), "{version:?}");
            assert!(second.is_err(), "{version:?}");
            assert_eq!(close.code, Some(0x11), "{version:?}");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn an_unwritable_request_closes_the_session() {
        for version in [Version::Draft14, Version::Draft18] {
            // Arrange
            let (client, server, stalled) = in_memory_sessions_stalling_writes(version).await;
            stalled.send_replace(true);
            let publisher = server.publisher();

            // Act: draft-18 writes it on a request stream of its own
            let (published, close) = tokio::time::timeout(LONGER_THAN_THE_DEADLINE, async {
                tokio::join!(
                    publisher.publish_namespace(TrackNamespace::from(["ns"])),
                    client.closed(),
                )
            })
            .await
            .unwrap_or_else(|_| panic!("{version:?}: the write never ended"));

            // Assert
            assert!(published.is_err(), "{version:?}");
            assert_eq!(close.code, Some(0x11), "{version:?}");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_client_that_cannot_write_for_a_while_keeps_its_session() {
        for version in DRAFTS {
            // Arrange
            let (client, _server, stalled) = in_memory_sessions_stalling_writes(version).await;
            stalled.send_replace(true);
            let mut write = std::pin::pin!(client.go_away(String::new()));

            // Act
            let ended = tokio::time::timeout(OUTAGE, &mut write).await;
            stalled.send_replace(false);

            // Assert
            assert!(ended.is_err(), "{version:?}: the write gave up: {ended:?}");
            assert!(write.await.is_ok(), "{version:?}");
        }
    }

    #[tokio::test]
    async fn a_reset_ends_a_send_blocked_on_flow_control() {
        for chunked in [false, true] {
            // Arrange: more than the window of a peer that reads nothing
            let mut stream = written_uni_stream("reset-blocked-send", "moqt", "").await;
            let sender = StreamSender::new(stream.sender);
            let payload = BytesMut::zeroed(16 << 20);
            let mut chunks = [Bytes::from(vec![0; 16 << 20])];
            let sending = async {
                if chunked {
                    sender.send_chunks(&mut chunks).await
                } else {
                    sender.send(&payload).await
                }
            };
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
