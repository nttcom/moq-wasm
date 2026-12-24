use std::{
    fmt,
    task::{Context, Poll, ready},
};

use bytes::Bytes;
use tokio::io::ReadBuf;

use crate::modules::transport::{
    read_error::ReadError, transport_receive_stream::TransportReceiveStream,
};

/// The receive side of the control stream: the peer's messages as the
/// driver hands them on, and its end when the driver drops the sender.
pub(crate) struct ScriptedReceiveStream {
    from_peer: tokio::sync::mpsc::UnboundedReceiver<Bytes>,
    unread: Bytes,
}

impl ScriptedReceiveStream {
    pub(crate) fn new(from_peer: tokio::sync::mpsc::UnboundedReceiver<Bytes>) -> Self {
        Self {
            from_peer,
            unread: Bytes::new(),
        }
    }
}

impl fmt::Debug for ScriptedReceiveStream {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ScriptedReceiveStream")
            .finish_non_exhaustive()
    }
}

impl TransportReceiveStream for ScriptedReceiveStream {
    fn poll_read<'a, 'b>(
        &mut self,
        cx: &mut Context<'a>,
        buf: &mut ReadBuf<'b>,
    ) -> Poll<Result<(), ReadError>> {
        if self.unread.is_empty() {
            match ready!(self.from_peer.poll_recv(cx)) {
                Some(bytes) => self.unread = bytes,
                None => return Poll::Ready(Ok(())),
            }
        }
        let length = buf.remaining().min(self.unread.len());
        buf.put_slice(&self.unread.split_to(length));
        Poll::Ready(Ok(()))
    }

    fn stop(&mut self, _error_code: u64) {}
}
