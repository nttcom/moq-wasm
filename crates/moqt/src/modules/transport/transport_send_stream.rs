use std::{
    fmt::Debug,
    task::{Context, Poll},
};

use async_trait::async_trait;
use bytes::{Bytes, BytesMut};
use thiserror::Error;

use crate::modules::executor::{MaybeSend, MaybeSync};

#[derive(Debug, Error)]
pub enum TransportSendError {
    #[error("sending stopped by peer{}", (*code).map_or_else(String::new, |code| format!(": error {code}")))]
    Stopped { code: Option<u64> },
    #[error("connection lost: {reason}")]
    ConnectionLost { reason: String },
    #[error("session error: {reason}")]
    SessionError { reason: String },
    #[error("closed stream")]
    ClosedStream,
    #[error("0-RTT rejected")]
    ZeroRttRejected,
    #[error("transport send failed: {source}")]
    Transport {
        #[source]
        source: anyhow::Error,
    },
    /// The message holds a value its draft cannot carry, such as a draft-18
    /// vi64 of 2^62 or more on draft-14, or is longer than its Message Length
    /// allows. Nothing was written, and the session stays usable.
    #[error("message cannot be encoded: {source}")]
    Unencodable {
        #[source]
        source: anyhow::Error,
    },
}

impl TransportSendError {
    pub fn in_chain(error: &anyhow::Error) -> Option<&TransportSendError> {
        error
            .chain()
            .find_map(|cause| cause.downcast_ref::<TransportSendError>())
    }

    pub(crate) fn is_stopped_by_peer(error: &anyhow::Error) -> bool {
        matches!(
            Self::in_chain(error),
            Some(TransportSendError::Stopped { .. })
        )
    }

    /// Whether the connection or its session is gone, rather than one stream.
    pub fn is_connection_lost(&self) -> bool {
        matches!(
            self,
            TransportSendError::ConnectionLost { .. } | TransportSendError::SessionError { .. }
        )
    }
}

/// The kind of failure a browser WebTransport send stream reports, from the
/// structured fields of its error.
#[cfg(any(target_arch = "wasm32", test))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SendFailure {
    Stopped { code: Option<u64> },
    Session,
    Other,
}

/// `stream_error_code` and `source` are `WebTransportError.streamErrorCode`
/// and `.source`. Chromium rejects a write on a stream the peer stopped with
/// a `NetworkError` `DOMException` that has neither, while a lost session is a
/// `WebTransportError` with `source` `"session"`.
#[cfg(any(target_arch = "wasm32", test))]
pub(crate) fn classify_send_failure(
    stream_error_code: Option<u64>,
    source: Option<&str>,
    name: Option<&str>,
) -> SendFailure {
    if source == Some("session") {
        SendFailure::Session
    } else if let Some(code) = stream_error_code {
        SendFailure::Stopped { code: Some(code) }
    } else if source == Some("stream") || name == Some("NetworkError") {
        SendFailure::Stopped { code: None }
    } else {
        SendFailure::Other
    }
}

/// A piece a session received is a slice of a 64 KiB read buffer, which stays
/// allocated as long as the transport holds the piece. Only a piece, or a rest
/// of one, of a quarter of that or more is shared.
pub(crate) const SHARED_PIECE_MIN_LEN: usize = 16 * 1024;

/// The STOP_SENDING code `poll_stopped` returns when this side did not end the
/// stream and the rejection `classify_send_failure` classified is `Stopped`.
/// A code-less stop, as Chromium reports one, is code 0; a rejection after our
/// own `close` or `reset`, or one of a lost session, is not a peer stop.
#[cfg(any(target_arch = "wasm32", test))]
pub(crate) fn stopped_code(ended: bool, failure: SendFailure) -> Option<u64> {
    if ended {
        return None;
    }
    match failure {
        SendFailure::Stopped { code } => Some(code.unwrap_or(0)),
        SendFailure::Session | SendFailure::Other => None,
    }
}

#[cfg_attr(test, mockall::automock)]
#[cfg_attr(not(target_arch = "wasm32"), async_trait)]
#[cfg_attr(target_arch = "wasm32", async_trait(?Send))]
pub(crate) trait TransportSendStream: MaybeSend + MaybeSync + 'static + Debug {
    async fn send(&mut self, buffer: &BytesMut) -> Result<(), TransportSendError>;
    /// Sends the bytes of `chunks` in order. A transport may hold each chunk,
    /// rather than a copy of it, until the peer acknowledges it. Leaves the
    /// contents of `chunks` unspecified.
    async fn send_chunks(&mut self, chunks: &mut [Bytes]) -> Result<(), TransportSendError> {
        let joined = match chunks {
            // Not copied when nothing else holds the chunk.
            [chunk] => BytesMut::from(std::mem::take(chunk)),
            _ => {
                let mut joined = BytesMut::with_capacity(chunks.iter().map(Bytes::len).sum());
                chunks
                    .iter()
                    .for_each(|chunk| joined.extend_from_slice(chunk));
                joined
            }
        };
        self.send(&joined).await
    }
    fn close(&mut self) -> Result<(), TransportSendError>;
    async fn reset(&mut self, error_code: u64) -> Result<(), TransportSendError>;
    fn set_priority(&mut self, priority: i32) -> Result<(), TransportSendError>;
    fn poll_stopped<'a>(&mut self, cx: &mut Context<'a>) -> Poll<Option<u64>>;
    fn is_stopped(&mut self) -> bool;
}

#[cfg(test)]
mod tests {
    use anyhow::Context;

    use super::*;
    use crate::modules::{
        test_support::connection_wrapper::SendStreamWrapper,
        transport::transport_connection::BoxedSendStream,
    };

    /// Keeps the trait's `send_chunks`, as the browser and QMux streams do.
    #[derive(Debug)]
    struct DefaultSendChunks(BoxedSendStream);

    impl SendStreamWrapper for DefaultSendChunks {
        fn inner_mut(&mut self) -> &mut BoxedSendStream {
            &mut self.0
        }
    }

    #[tokio::test]
    async fn a_lone_chunk_nothing_else_holds_is_sent_without_a_copy() {
        // Arrange
        let chunk = BytesMut::zeroed(64).freeze();
        let address = chunk.as_ptr() as usize;
        let mut inner = MockTransportSendStream::new();
        inner
            .expect_send()
            .once()
            .withf(move |buffer| buffer.as_ptr() as usize == address)
            .returning(|_| Ok(()));
        let mut stream = DefaultSendChunks(Box::new(inner));

        // Act / Assert: the mock accepts only the chunk's own memory
        stream.send_chunks(&mut [chunk]).await.unwrap();
    }

    #[test]
    fn detects_stop_sending_through_context_layers() {
        // Arrange
        let stopped = Err::<(), _>(TransportSendError::Stopped { code: Some(0) })
            .context("send subgroup object")
            .unwrap_err();
        let stopped_without_code = Err::<(), _>(TransportSendError::Stopped { code: None })
            .context("send subgroup object")
            .unwrap_err();
        let lost = Err::<(), _>(TransportSendError::ConnectionLost {
            reason: "timeout".into(),
        })
        .context("send subgroup object")
        .unwrap_err();

        // Act / Assert
        assert!(TransportSendError::is_stopped_by_peer(&stopped));
        assert!(TransportSendError::is_stopped_by_peer(
            &stopped_without_code
        ));
        assert!(!TransportSendError::is_stopped_by_peer(&lost));
    }

    #[test]
    fn classifies_web_transport_stream_errors_as_stopped() {
        // Arrange: the browser's fields for a stream the peer stopped
        let coded = (Some(0x1), Some("stream"), Some("WebTransportError"));
        let uncoded = (None, Some("stream"), Some("WebTransportError"));
        let chromium_abort = (None, None, Some("NetworkError"));

        // Act
        let classified = [coded, uncoded, chromium_abort]
            .map(|(code, source, name)| classify_send_failure(code, source, name));

        // Assert
        assert_eq!(
            classified,
            [
                SendFailure::Stopped { code: Some(0x1) },
                SendFailure::Stopped { code: None },
                SendFailure::Stopped { code: None },
            ]
        );
    }

    #[test]
    fn classifies_web_transport_session_errors_as_session() {
        // Arrange: losing the WebTransport session rejects writes too
        let closed = (None, Some("session"), Some("WebTransportError"));

        // Act / Assert
        assert_eq!(
            classify_send_failure(closed.0, closed.1, closed.2),
            SendFailure::Session
        );
    }

    #[test]
    fn reports_a_code_less_stop_sending_as_code_zero() {
        // Arrange: Chromium rejects writer.closed for a peer stop with a
        // NetworkError DOMException that has no streamErrorCode.
        let chromium_stop = classify_send_failure(None, None, Some("NetworkError"));
        let coded_stop =
            classify_send_failure(Some(0x1), Some("stream"), Some("WebTransportError"));

        // Act
        let reported = [
            stopped_code(false, chromium_stop),
            stopped_code(false, coded_stop),
        ];

        // Assert
        assert_eq!(reported, [Some(0), Some(0x1)]);
    }

    #[test]
    fn ignores_the_rejection_of_a_stream_this_side_ended() {
        // Arrange: our own abort rejects writer.closed with the reason we gave
        // it, and a lost session rejects it with a session error.
        let own_abort = classify_send_failure(Some(0x1), Some("stream"), Some("WebTransportError"));
        let lost_session = classify_send_failure(None, Some("session"), Some("WebTransportError"));

        // Act
        let reported = [
            stopped_code(true, own_abort),
            stopped_code(false, lost_session),
        ];

        // Assert
        assert_eq!(reported, [None, None]);
    }

    #[test]
    fn classifies_other_errors_as_transport_failures() {
        // Arrange
        let other = (None, None, Some("TypeError"));

        // Act / Assert
        assert_eq!(
            classify_send_failure(other.0, other.1, other.2),
            SendFailure::Other
        );
    }

    #[test]
    fn finds_the_transport_failure_through_context_layers() {
        // Arrange
        let lost = Err::<(), _>(TransportSendError::ConnectionLost {
            reason: "timed out".into(),
        })
        .context("send subgroup object")
        .unwrap_err();
        let other = anyhow::anyhow!("the current object's payload lacks 3 bytes");

        // Act / Assert
        assert!(matches!(
            TransportSendError::in_chain(&lost),
            Some(TransportSendError::ConnectionLost { .. })
        ));
        assert!(TransportSendError::in_chain(&other).is_none());
    }
}
