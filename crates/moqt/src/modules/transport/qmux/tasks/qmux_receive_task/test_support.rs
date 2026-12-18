use std::sync::Arc;

use async_trait::async_trait;
use bytes::{Bytes, BytesMut};
use tokio::sync::mpsc;

use super::{IncomingStreams, Receiver};
use crate::modules::transport::{
    qmux::{frame::Frame, message_transport::MessageSource, session_state::SessionState},
    transport_connection::{BoxedReceiveStream, BoxedSendStream},
};

struct NullSource;

#[cfg_attr(not(target_arch = "wasm32"), async_trait)]
#[cfg_attr(target_arch = "wasm32", async_trait(?Send))]
impl MessageSource for NullSource {
    async fn receive(&mut self) -> anyhow::Result<Option<Bytes>> {
        std::future::pending().await
    }
}

/// Drives the receive task's frame handling one record at a time, as `run`
/// does for each message from the source.
pub(crate) struct ReceiverHarness {
    receiver: Receiver<NullSource>,
    _bidirectional: mpsc::UnboundedReceiver<(BoxedSendStream, BoxedReceiveStream)>,
    unidirectional: mpsc::UnboundedReceiver<BoxedReceiveStream>,
    _datagrams: mpsc::Receiver<Bytes>,
}

impl ReceiverHarness {
    pub(crate) fn new(session: Arc<SessionState>) -> Self {
        let (bidirectional_sender, bidirectional) = mpsc::unbounded_channel();
        let (unidirectional_sender, unidirectional) = mpsc::unbounded_channel();
        let (datagram_sender, datagrams) = mpsc::channel(64);
        let receiver = Receiver {
            source: NullSource,
            session: session.clone(),
            incoming: IncomingStreams {
                bidirectional: bidirectional_sender,
                unidirectional: unidirectional_sender,
                datagrams: datagram_sender,
            },
            closed: session.closed(),
            parameters_received: false,
            peer_opened: Default::default(),
            connection_received: 0,
            last_ping_received: None,
        };
        Self {
            receiver,
            _bidirectional: bidirectional,
            unidirectional,
            _datagrams: datagrams,
        }
    }

    /// Feeds one record like `run` does: a protocol error closes the session.
    pub(crate) fn deliver(&mut self, record: Bytes) {
        if let Err(error) = self.receiver.on_message(record) {
            self.receiver.fail(error);
        }
    }

    pub(crate) fn deliver_frame(&mut self, frame: Frame) {
        let mut record = BytesMut::new();
        frame.encode(&mut record);
        self.deliver(record.freeze());
    }

    pub(crate) fn connection_received(&self) -> u64 {
        self.receiver.connection_received
    }

    pub(crate) fn parameters_received(&self) -> bool {
        self.receiver.parameters_received
    }

    pub(crate) fn peer_opened_unidirectional(&self) -> u64 {
        self.receiver.peer_opened.unidirectional
    }

    pub(crate) fn take_unidirectional(&mut self) -> Option<BoxedReceiveStream> {
        self.unidirectional.try_recv().ok()
    }
}
